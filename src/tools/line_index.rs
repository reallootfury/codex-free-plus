//! Bounded process-local checkpoints for repeated line reads of large files.
use std::collections::VecDeque;
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, OnceLock};

const MIN_BYTES: u64 = 1024 * 1024;
const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_FILES: usize = 32;
const MAX_CHECKPOINTS: usize = 8192;
const STRIDE: usize = 4096;
const BUILD_STRIPES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Stamp {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
fn stamp(metadata: &Metadata) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    Some(Stamp {
        device: metadata.dev(),
        inode: metadata.ino(),
        len: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}

#[cfg(not(unix))]
fn stamp(_: &Metadata) -> Option<Stamp> {
    // Do not reuse offsets without a reliable file identity and change stamp.
    None
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct LineIndex {
    stamp: Stamp,
    checkpoints: Vec<(usize, u64)>,
    pub(super) total: usize,
}

impl LineIndex {
    pub(super) fn checkpoint(&self, offset: usize) -> (usize, u64) {
        let next = self.checkpoints.partition_point(|&(line, _)| line <= offset);
        self.checkpoints[next - 1]
    }

    pub(super) fn still_current(&self, file: &File) -> io::Result<bool> {
        Ok(stamp(&file.metadata()?) == Some(self.stamp))
    }
}

type Cache = VecDeque<Arc<LineIndex>>;
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
static BUILD_LOCKS: [Mutex<()>; BUILD_STRIPES] = [const { Mutex::new(()) }; BUILD_STRIPES];

// Optional, operator-selected private cache directory. No file contents or
// names are stored. Fixed slots bound disk usage and avoid cleanup races.
#[cfg(unix)]
mod disk {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    const SLOTS: u64 = 64;
    const MAX_RECORD: u64 = 512 * 1024;
    const MAGIC: &[u8] = b"CF-LINE-INDEX-1\n";

    fn private(metadata: &Metadata) -> bool {
        // SAFETY: geteuid takes no arguments and has no memory side effects.
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
    }

    pub(super) fn directory() -> Option<PathBuf> {
        let path = PathBuf::from(std::env::var_os("CODEX_FREE_LINE_INDEX_DIR")?);
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        (path.is_absolute() && metadata.is_dir() && private(&metadata)).then_some(path)
    }

    fn slot(dir: &Path, key: Stamp) -> PathBuf {
        dir.join(format!("index-v1-{:02}.bin", (key.inode ^ key.device.rotate_left(17)) % SLOTS))
    }

    pub(super) fn load(dir: &Path, key: Stamp) -> Option<LineIndex> {
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(slot(dir, key)).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || !private(&metadata) || metadata.len() > MAX_RECORD {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECORD + 1).read_to_end(&mut bytes).ok()?;
        let bytes = bytes.strip_prefix(MAGIC)?;
        let (digest, body) = bytes.split_at_checked(32)?;
        if ring::digest::digest(&ring::digest::SHA256, body).as_ref() != digest { return None; }
        let entry: LineIndex = serde_json::from_slice(body).ok()?;
        if entry.stamp != key || entry.total == 0 || entry.total as u64 > key.len + 1
            || entry.checkpoints.len() > MAX_CHECKPOINTS
            || entry.checkpoints.first() != Some(&(0, 0))
            || entry.checkpoints.iter().any(|&(line, pos)| line >= entry.total || pos > key.len || pos < line as u64)
            || entry.checkpoints.windows(2).any(|w| w[0].0 >= w[1].0 || w[0].1 >= w[1].1)
        {
            return None;
        }
        Some(entry)
    }

    pub(super) fn save(dir: &Path, entry: &LineIndex) -> io::Result<()> {
        let body = serde_json::to_vec(entry)?;
        if body.len() as u64 + 64 > MAX_RECORD { return Ok(()); }
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(MAGIC)?;
        temp.write_all(ring::digest::digest(&ring::digest::SHA256, &body).as_ref())?;
        temp.write_all(&body)?;
        temp.persist(slot(dir, entry.stamp)).map_err(|e| e.error)?;
        Ok(())
    }
}

fn cached(cache: &Mutex<Cache>, key: Stamp) -> Option<Arc<LineIndex>> {
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    let i = entries.iter().position(|entry| entry.stamp == key)?;
    let entry = entries.remove(i).unwrap();
    entries.push_front(Arc::clone(&entry));
    Some(entry)
}

fn remember_index(cache: &Mutex<Cache>, entry: LineIndex) -> Arc<LineIndex> {
    let key = entry.stamp;
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    // A disk-cache load can race another reader publishing the same stamp.
    // Reuse the live object rather than replacing it with a duplicate.
    if let Some(i) = entries.iter().position(|old| old.stamp == key) {
        let existing = entries.remove(i).unwrap();
        entries.push_front(Arc::clone(&existing));
        return existing;
    }
    let entry = Arc::new(entry);
    entries.retain(|old| old.stamp.device != key.device || old.stamp.inode != key.inode);
    entries.push_front(Arc::clone(&entry));
    entries.truncate(MAX_FILES);
    entry
}

pub(super) fn lookup(file: &mut File, build: bool, cancellation: &tokio_util::sync::CancellationToken) -> io::Result<Option<Arc<LineIndex>>> {
    super::read_file::check_cancelled(cancellation)?;
    let Some(key) = stamp(&file.metadata()?) else {
        return Ok(None);
    };
    if !(MIN_BYTES..=MAX_BYTES).contains(&key.len) {
        return Ok(None);
    }
    let cache = CACHE.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Some(entry) = cached(cache, key) {
        return Ok(Some(entry));
    }
    // Coalesce simultaneous cold reads, including disk-cache loads.
    // Nonbuilding lookups retain their nonwaiting behavior.
    let stripe = (key.inode ^ key.device.rotate_left(17)) as usize % BUILD_STRIPES;
    let _build = if build { Some(loop {
        super::read_file::check_cancelled(cancellation)?;
        match BUILD_LOCKS[stripe].try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(1)),
        }
    }) } else { None };
    if build {
        if stamp(&file.metadata()?) != Some(key) { return Ok(None); }
        if let Some(entry) = cached(cache, key) { return Ok(Some(entry)); }
    }
    #[cfg(unix)]
    let disk_dir = disk::directory();
    #[cfg(unix)]
    if let Some(dir) = &disk_dir
        && let Some(entry) = disk::load(dir, key)
        && stamp(&file.metadata()?) == Some(key)
    {
        return Ok(Some(remember_index(cache, entry)));
    }
    if !build { return Ok(None); }

    // Count newlines per block and retain a sparse checkpoint at a line
    // boundary. Never retain file contents or hold the cache lock during I/O.
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(64 * 1024, (&mut *file).take(key.len));
    let mut checkpoints = vec![(0usize, 0u64)];
    let mut lines = 0usize;
    let mut pos = 0u64;
    loop {
        super::read_file::check_cancelled(cancellation)?;
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        lines = lines.saturating_add(memchr::memchr_iter(b'\n', chunk).count());
        if checkpoints.len() < MAX_CHECKPOINTS
            && lines.saturating_sub(checkpoints.last().unwrap().0) >= STRIDE
            && let Some(last) = memchr::memrchr(b'\n', chunk)
        {
            checkpoints.push((lines, pos + last as u64 + 1));
        }
        let len = chunk.len();
        pos += len as u64;
        reader.consume(len);
    }
    drop(reader);
    file.seek(SeekFrom::Start(0))?;
    if pos != key.len || stamp(&file.metadata()?) != Some(key) {
        return Ok(None);
    }
    let entry = LineIndex {
        stamp: key,
        checkpoints,
        total: lines.saturating_add(1),
    };
    #[cfg(unix)]
    if let Some(dir) = &disk_dir {
        let _ = disk::save(dir, &entry);
    }
    Ok(Some(remember_index(cache, entry)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn disk_index_roundtrip_rejects_changed_stamp_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "a\nb\n").unwrap();
        let key = stamp(&std::fs::metadata(&path).unwrap()).unwrap();
        let entry = LineIndex { stamp: key, checkpoints: vec![(0,0),(1,2)], total: 3 };
        disk::save(dir.path(), &entry).unwrap();
        let loaded = disk::load(dir.path(), key).unwrap();
        assert_eq!(loaded.checkpoint(1), (1,2));
        assert_eq!(loaded.total, 3);
        let mut changed = key;
        changed.changed.1 += 1;
        assert!(disk::load(dir.path(), changed).is_none());
        let cache_file = std::fs::read_dir(dir.path()).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("index-v1-")).unwrap().path();
        let mut bytes = std::fs::read(&cache_file).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(cache_file, bytes).unwrap();
        assert!(disk::load(dir.path(), key).is_none());
    }

    #[test]
    fn persistent_index_survives_process_restart() {
        const CHILD_FILE: &str = "CODEX_FREE_TEST_INDEX_CHILD_FILE";
        const CHILD_MODE: &str = "CODEX_FREE_TEST_INDEX_CHILD_MODE";
        if let Some(path) = std::env::var_os(CHILD_FILE) {
            let mode = std::env::var(CHILD_MODE).unwrap();
            assert!(disk::directory().is_some(), "cache directory must be private");
            let mut file = File::open(path).unwrap();
            let result = lookup(&mut file, mode == "build", &tokio_util::sync::CancellationToken::new()).unwrap();
            if mode == "stale" {
                assert!(result.is_none());
            } else {
                let entry = result.unwrap();
                assert_eq!(entry.total, 110001);
                assert!(entry.checkpoint(90000).0 > 0);
            }
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(cache.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = fixture.path().join("large.txt");
        std::fs::write(&path, "line 12345\n".repeat(110000)).unwrap();
        for mode in ["build", "reuse", "stale"] {
            if mode == "stale" {
                std::fs::write(&path, "line 54321\n".repeat(110001)).unwrap();
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tools::line_index::tests::persistent_index_survives_process_restart"])
                .env(CHILD_FILE, &path)
                .env(CHILD_MODE, mode)
                .env("CODEX_FREE_LINE_INDEX_DIR", cache.path())
                .output().unwrap();
            assert!(output.status.success(), "child {mode}: {} {}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
    }

    #[test]
    fn cancelled_index_never_builds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.log");
        std::fs::write(&path, "x\n".repeat(600_000)).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        assert!(lookup(&mut File::open(path).unwrap(), true, &token).is_err());
    }

    #[test]
    fn concurrent_disk_loads_reuse_live_index_for_same_stamp() {
        let cache = Mutex::new(VecDeque::new());
        let fixture = tempfile::tempdir().unwrap();
        let file = fixture.path().join("same.txt");
        std::fs::write(&file, "a\nb\n").unwrap();
        let key = stamp(&std::fs::metadata(&file).unwrap()).unwrap();
        let entry = || LineIndex {stamp:key,checkpoints:vec![(0,0),(1,2)],total:3};
        let first = remember_index(&cache, entry());
        let second = remember_index(&cache, entry());
        assert!(Arc::ptr_eq(&first, &second), "identical validated stamps must share a live cache entry");
        assert_eq!(cache.lock().unwrap().len(), 1);
    }

    #[test]
    fn concurrent_cold_reads_share_one_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same-file.log");
        std::fs::write(&path, "line 12345\n".repeat(110_000)).unwrap();
        let barrier = std::sync::Barrier::new(8);
        let entries = std::thread::scope(|scope| {
            let tasks = (0..8).map(|_| {
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut file = File::open(path).unwrap();
                    barrier.wait();
                    lookup(&mut file, true, &tokio_util::sync::CancellationToken::new()).unwrap().unwrap()
                })
            }).collect::<Vec<_>>();
            tasks.into_iter().map(|task| task.join().unwrap()).collect::<Vec<_>>()
        });
        for entry in &entries {
            assert_eq!(entry.total, 110001);
            assert!(Arc::ptr_eq(entry, &entries[0]));
        }
    }
}
