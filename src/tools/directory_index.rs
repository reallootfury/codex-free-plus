//! Bounded incremental directory inventory. Names and entry kinds only;
//! file contents and ignore decisions are always evaluated separately.
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokio_util::sync::CancellationToken;

const MAX_DIRS: usize = 128;
const MAX_ENTRIES: usize = 65_536;
const MAX_NAME_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
fn stamp(metadata: &Metadata) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    metadata.is_dir().then(|| Stamp {
        device: metadata.dev(), inode: metadata.ino(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}
#[cfg(not(unix))]
fn stamp(_: &Metadata) -> Option<Stamp> { None }

pub(super) struct Entry {
    pub(super) name: OsString,
    pub(super) kind: fs::FileType,
}

struct Inventory {
    path: PathBuf,
    stamp: Stamp,
    entries: Option<Arc<Vec<Entry>>>,
    bytes: usize,
}
#[derive(Default)]
struct Cache {
    inventories: VecDeque<Inventory>,
    bytes: usize,
}
impl Cache {
    fn insert(&mut self, inventory: Inventory) {
        if let Some(i) = self.inventories.iter().position(|entry| entry.path == inventory.path) {
            self.bytes -= self.inventories.remove(i).unwrap().bytes;
        }
        self.bytes += inventory.bytes;
        self.inventories.push_front(inventory);
        while self.inventories.len() > MAX_DIRS || self.bytes > MAX_CACHE_BYTES {
            self.bytes -= self.inventories.pop_back().unwrap().bytes;
        }
    }
    fn invalidate(&mut self, root: &Path, paths: &[PathBuf], gap: bool) {
        self.inventories.retain(|entry| {
            !entry.path.starts_with(root) || (!gap && !paths.iter().any(|path| {
                path.starts_with(root) && (entry.path.starts_with(path) || path.parent() == Some(entry.path.as_path()))
            }))
        });
        self.bytes = self.inventories.iter().map(|entry| entry.bytes).sum();
    }
}
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

// Native watcher hints only evict cached names. Every subsequent lookup
// still validates filesystem metadata; events never authorize a cache hit.
pub(super) fn invalidate(root: &Path, paths: &[PathBuf], gap: bool) {
    if let Some(cache) = CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).invalidate(root, paths, gap);
    }
}

/// None means the directory is too large, changed during enumeration, or
/// cannot safely be cached. The caller then uses its ordinary streaming walk.
pub(super) fn entries(path: &Path, cancellation: &CancellationToken) -> io::Result<Option<Arc<Vec<Entry>>>> {
    if cancellation.is_cancelled() { return Ok(None); }
    let Some(key) = stamp(&fs::symlink_metadata(path)?) else { return Ok(None); };
    let cache = CACHE.get_or_init(|| Mutex::new(Cache::default()));
    {
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = cache.inventories.iter().position(|entry| entry.path == path && entry.stamp == key) {
            let entry = cache.inventories.remove(i).unwrap();
            let data = entry.entries.clone();
            cache.inventories.push_front(entry);
            return Ok(data);
        }
    }
    let mut entries = Vec::new();
    let mut name_bytes = 0usize;
    for entry in fs::read_dir(path)? {
        if cancellation.is_cancelled() { return Ok(None); }
        let entry = entry?;
        let name = entry.file_name();
        name_bytes = name_bytes.saturating_add(name.capacity());
        if entries.len() >= MAX_ENTRIES || name_bytes > MAX_NAME_BYTES {
            // Remember only the oversize decision, never a partial inventory.
            // Subsequent calls go straight to the streaming walk until changed.
            if !cancellation.is_cancelled() && stamp(&fs::symlink_metadata(path)?) == Some(key) {
                cache.lock().unwrap_or_else(|e| e.into_inner()).insert(Inventory {
                    path: path.to_path_buf(), stamp: key, entries: None,
                    bytes: path.as_os_str().len() + std::mem::size_of::<Inventory>(),
                });
            }
            return Ok(None);
        }
        entries.push(Entry { name, kind: entry.file_type()? });
    }
    if stamp(&fs::symlink_metadata(path)?) != Some(key) { return Ok(None); }
    let bytes = name_bytes + entries.capacity() * std::mem::size_of::<Entry>()
        + path.as_os_str().len() + std::mem::size_of::<Inventory>();
    let entries = Arc::new(entries);
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(Inventory { path: path.to_path_buf(), stamp: key, entries: Some(Arc::clone(&entries)), bytes });
    Ok(Some(entries))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn watcher_invalidation_is_project_scoped_and_accounts_for_bytes() {
        let mut cache = Cache::default();
        let key = Stamp { device: 1, inode: 1, modified: (0,0), changed: (0,0) };
        for path in ["/project", "/project/src", "/project/src/sub", "/project/docs", "/other"] {
            cache.insert(Inventory { path:path.into(), stamp:key, entries:None, bytes:10 });
        }
        cache.invalidate(Path::new("/project"), &[PathBuf::from("/project/src")], false);
        assert_eq!(cache.bytes, 20);
        assert!(cache.inventories.iter().any(|x| x.path == Path::new("/project/docs")));
        assert!(cache.inventories.iter().any(|x| x.path == Path::new("/other")));
        cache.invalidate(Path::new("/project"), &[], true);
        assert_eq!(cache.bytes, 10);
        assert_eq!(cache.inventories[0].path, Path::new("/other"));
    }
    #[test]
    fn cache_eviction_and_replacement_account_for_bytes() {
        let mut cache = Cache::default();
        let key = Stamp { device: 1, inode: 1, modified: (0, 0), changed: (0, 0) };
        let inventory = |path: &str, bytes| Inventory {
            path: PathBuf::from(path), stamp: key, entries: None, bytes,
        };
        cache.insert(inventory("a", MAX_CACHE_BYTES / 2));
        cache.insert(inventory("b", MAX_CACHE_BYTES / 2));
        cache.insert(inventory("c", 1));
        assert_eq!(cache.inventories.len(), 2);
        assert_eq!(cache.bytes, MAX_CACHE_BYTES / 2 + 1);
        assert!(!cache.inventories.iter().any(|i| i.path == Path::new("a")));
        cache.insert(inventory("b", 10));
        assert_eq!(cache.bytes, 11);
        assert_eq!(cache.inventories.len(), 2);
    }
    #[test]
    fn inventory_reuses_wide_directory_and_refreshes_after_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let token = CancellationToken::new();
        for i in 0..4096 {
            fs::write(dir.path().join(format!("f{i:04}.c")), "").unwrap();
        }
        let first = entries(dir.path(), &token).unwrap().expect("wide directory should be cached");
        assert_eq!(first.len(), 4096);
        let second = entries(dir.path(), &token).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        fs::rename(dir.path().join("f0000.c"), dir.path().join("renamed.c")).unwrap();
        let refreshed = entries(dir.path(), &token).unwrap().unwrap();
        assert_eq!(refreshed.len(), 4096);
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert!(refreshed.iter().any(|entry| entry.name == "renamed.c"));
        assert!(!refreshed.iter().any(|entry| entry.name == "f0000.c"));
        token.cancel();
        assert!(entries(dir.path(), &token).unwrap().is_none());
    }
    #[test]
    fn inventory_reuses_unchanged_directory_and_invalidates_added_removed_entries() {
        let dir = tempfile::tempdir().unwrap();
        let token = CancellationToken::new();
        fs::write(dir.path().join("a"), "old").unwrap();
        let a = entries(dir.path(), &token).unwrap().unwrap();
        let b = entries(dir.path(), &token).unwrap().unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        fs::write(dir.path().join("b"), "new").unwrap();
        let c = entries(dir.path(), &token).unwrap().unwrap();
        assert_eq!(c.len(), 2);
        assert!(!Arc::ptr_eq(&a, &c));
        fs::rename(dir.path().join("a"), dir.path().join("c")).unwrap();
        let d = entries(dir.path(), &token).unwrap().unwrap();
        assert!(d.iter().any(|e| e.name == "c"));
        assert!(!d.iter().any(|e| e.name == "a"));
    }
}
