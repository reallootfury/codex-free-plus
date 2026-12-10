//! Incremental trigram membership index for case-sensitive ASCII literals.
//! Only negative answers can skip a scan; positive answers are verified by grep.
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::Metadata,
    io::Read,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};
use tokio_util::sync::CancellationToken;

const WORDS: usize = 1024;
const LARGE_NEGATIVE_ENTRIES: usize = 256;
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}
#[cfg(unix)]
fn stamp(meta: &Metadata) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    meta.is_file().then(|| Stamp {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
    })
}
#[cfg(not(unix))]
fn stamp(_: &Metadata) -> Option<Stamp> {
    None
}
struct Entry {
    stamp: Stamp,
    bits: Membership,
}
// Store sparse membership as sorted 16-bit positions. Dense files retain
// the original constant-time bitset. Both encode exactly the same hashed
// trigram positions; collisions still only produce false positives.
enum Membership {
    Sparse(Box<[u16]>),
    Dense(Box<[u64; WORDS]>),
}
impl Membership {
    fn from_dense(bits: Box<[u64; WORDS]>) -> Self {
        let count: usize = bits.iter().map(|w| w.count_ones() as usize).sum();
        if count > 1024 {
            return Self::Dense(bits);
        }
        let mut positions = Vec::with_capacity(count);
        for (i, &word) in bits.iter().enumerate() {
            let mut remaining = word;
            while remaining != 0 {
                positions.push((i * 64 + remaining.trailing_zeros() as usize) as u16);
                remaining &= remaining - 1;
            }
        }
        Self::Sparse(positions.into_boxed_slice())
    }
    fn has(&self, bit: usize) -> bool {
        match self {
            Self::Sparse(positions) => positions.binary_search(&(bit as u16)).is_ok(),
            Self::Dense(bits) => bits[bit / 64] & (1u64 << (bit % 64)) != 0,
        }
    }
    #[cfg(test)]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Sparse(positions) => std::mem::size_of_val(positions.as_ref()),
            Self::Dense(bits) => std::mem::size_of_val(bits.as_ref()),
        }
    }
}
type Identity = (u64, u64);
// Hash lookup avoids scanning thousands of cache entries on every file.
// Segmented LRU: a second access promotes an entry, while one-pass scans
// evict probationary entries first. All entries still count against one cap.
#[derive(Default)]
struct Cache {
    entries: HashMap<Identity, (Arc<Entry>, u64, bool)>,
    order: BTreeMap<u64, Identity>,
    protected: BTreeMap<u64, Identity>,
    generation: u64,
}
impl Cache {
    fn generation(&mut self) -> u64 {
        if self.generation == u64::MAX {
            self.entries.clear();
            self.order.clear();
            self.protected.clear();
            self.generation = 0;
        }
        self.generation += 1;
        self.generation
    }
    fn trim(&mut self, capacity: usize) {
        // Leave room for incoming files even after repeated accesses.
        let protected_limit = capacity.saturating_mul(3) / 4;
        while self.protected.len() > protected_limit {
            let (generation, identity) = self.protected.pop_first().unwrap();
            if let Some(entry) = self.entries.get_mut(&identity) { entry.2 = false; }
            self.order.insert(generation, identity);
        }
        while self.entries.len() > capacity {
            if let Some((_, identity)) = self.order.pop_first() {
                self.entries.remove(&identity);
            } else { break; }
        }
    }
    fn get(&mut self, key: Stamp, capacity: usize) -> Option<Arc<Entry>> {
        self.trim(capacity);
        let identity = (key.dev, key.ino);
        let (entry, previous, protected) = self.entries.get(&identity)?;
        if entry.stamp != key { return None; }
        let entry = Arc::clone(entry);
        let previous = *previous;
        let protected = *protected;
        let generation = self.generation();
        if protected { self.protected.remove(&previous); } else { self.order.remove(&previous); }
        self.protected.insert(generation, identity);
        self.entries.insert(identity, (Arc::clone(&entry), generation, true));
        self.trim(capacity);
        Some(entry)
    }
    fn insert(&mut self, entry: Arc<Entry>, capacity: usize) {
        let identity = (entry.stamp.dev, entry.stamp.ino);
        let generation = self.generation();
        if let Some((_, previous, protected)) = self.entries.insert(identity, (entry, generation, false)) {
            if protected { self.protected.remove(&previous); } else { self.order.remove(&previous); }
        }
        self.order.insert(generation, identity);
        self.trim(capacity);
    }
}
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
type NegativeCache = VecDeque<(Stamp, Vec<String>)>;
static LARGE_NEGATIVES: OnceLock<Mutex<NegativeCache>> = OnceLock::new();

// Reclaim retained cache memory once per pressure-limited request, rather
// than probing or resizing on every visited file. Active Arc leases remain
// valid until their readers finish.
pub(super) fn reclaim(capacity:usize) {
    if let Some(cache)=CACHE.get(){
        let mut entries=cache.lock().unwrap_or_else(|e|e.into_inner());
        entries.trim(capacity);
        if entries.entries.capacity()>capacity.saturating_mul(2){entries.entries.shrink_to_fit();}
    }
    if let Some(cache)=LARGE_NEGATIVES.get(){
        let mut entries=cache.lock().unwrap_or_else(|e|e.into_inner());
        entries.truncate(capacity.min(LARGE_NEGATIVE_ENTRIES));
        if entries.capacity()>capacity.saturating_mul(2){entries.shrink_to_fit();}
    }
}

fn bit(trigram: &[u8]) -> usize {
    let value = (trigram[0] as u32) << 16 | (trigram[1] as u32) << 8 | trigram[2] as u32;
    (value.wrapping_mul(0x9e3779b1) >> 16) as usize
}
fn contains(bits: &Membership, literal: &str) -> bool {
    literal.as_bytes().windows(3).all(|gram| {
        let b = bit(gram);
        bits.has(b)
    })
}
fn current(path: &Path) -> Option<Stamp> {
    stamp(&std::fs::symlink_metadata(path).ok()?)
}
fn build(path: &Path, key: Stamp, token: &CancellationToken) -> Option<Entry> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).ok()?;
    if stamp(&file.metadata().ok()?) != Some(key) {
        return None;
    }
    let mut bits = Box::new([0u64; WORDS]);
    // The complete file is never allocated. Keep the last two bytes so
    // each trigram crossing a short read or chunk boundary is processed.
    let chunk = key.len.clamp(1, 64 * 1024) as usize;
    let mut bytes = vec![0u8; chunk + 2];
    // Membership is a union: a byte-identical window cannot add any bits.
    // Compare the entire window, including the two carried boundary bytes.
    // Keep a second bounded buffer only for files spanning several chunks.
    let mut previous = (key.len > chunk as u64).then(|| vec![0u8; chunk + 2]);
    let mut previous_len = 0usize;
    let mut reader = (&file).take(key.len.checked_add(1)?);
    let mut carried = 0;
    let mut total = 0u64;
    loop {
        if token.is_cancelled() { return None; }
        let n = match reader.read(&mut bytes[carried..carried + chunk]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if n == 0 { break; }
        total = total.checked_add(n as u64)?;
        if total > key.len { return None; }
        let end = carried + n;
        let duplicate = previous.as_ref().is_some_and(|p| previous_len == end && p[..end] == bytes[..end]);
        if !duplicate {
            for (i, gram) in bytes[..end].windows(3).enumerate() {
                if i % 16384 == 0 && token.is_cancelled() { return None; }
                let b = bit(gram);
                bits[b / 64] |= 1u64 << (b % 64);
            }
        }
        carried = end.min(2);
        if let Some(p) = previous.as_mut() {
            std::mem::swap(p, &mut bytes);
            bytes[..carried].copy_from_slice(&p[end-carried..end]);
            previous_len = end;
        } else {
            bytes.copy_within(end - carried..end, 0);
        }
    }
    if token.is_cancelled() || total != key.len
        || stamp(&file.metadata().ok()?) != Some(key) || current(path) != Some(key) {
        return None;
    }
    Some(Entry { stamp: key, bits: Membership::from_dense(bits) })
}

pub(super) fn eligible(literals: &[String]) -> bool {
    !literals.is_empty() && literals.iter().all(|s| s.is_ascii() && s.len() >= 3)
}

// For explicitly indexed large-file queries, cache only complete negative
// scans. Unlike the trigram index, this requires no full-file allocation.
// Any I/O failure, cancellation, metadata change or possible hit falls back
// to canonical grep. The cache is memory-only and bounded independently.
fn scan_large_negative(path: &Path, key: Stamp, literals: &[String], token: &CancellationToken) -> Option<()> {
    use memchr::memmem::Finder;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).ok()?;
    if stamp(&file.metadata().ok()?) != Some(key) { return None; }
    let finders = literals.iter().map(|s| Finder::new(s.as_bytes())).collect::<Vec<_>>();
    let overlap = literals.iter().map(|s| s.len()).max()?.saturating_sub(1);
    let mut buffer = vec![0; 64 * 1024 + overlap];
    let mut reader = (&file).take(key.len.checked_add(1)?);
    let mut carried = 0;
    let mut total = 0u64;
    loop {
        if token.is_cancelled() { return None; }
        let n = reader.read(&mut buffer[carried..]).ok()?;
        if n == 0 { break; }
        total = total.checked_add(n as u64)?;
        if total > key.len { return None; }
        let end = carried + n;
        if finders.iter().any(|f| f.find(&buffer[..end]).is_some()) { return None; }
        carried = overlap.min(end);
        buffer.copy_within(end - carried..end, 0);
    }
    if token.is_cancelled() || total != key.len || stamp(&file.metadata().ok()?) != Some(key)
        || current(path) != Some(key) { return None; }
    Some(())
}

fn large_file_might_match(path: &Path, key: Stamp, literals: &[String], token: &CancellationToken, capacity: usize) -> bool {
    if literals.len() > 8 || literals.iter().map(|s| s.len()).sum::<usize>() > 2048 {
        return true;
    }
    let capacity = capacity.min(LARGE_NEGATIVE_ENTRIES);
    if capacity == 0 || token.is_cancelled() { return true; }
    let cache = LARGE_NEGATIVES.get_or_init(|| Mutex::new(VecDeque::new()));
    let hit = {
        let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        entries.iter().position(|(s, query)| *s == key && query == literals).map(|i| {
            let entry = entries.remove(i).unwrap();
            entries.push_front(entry);
        }).is_some()
    };
    if hit { return token.is_cancelled() || current(path) != Some(key); }
    if scan_large_negative(path, key, literals, token).is_none() { return true; }
    {
        let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(s, query)| !(*s == key && query == literals)
            && !(s.dev == key.dev && s.ino == key.ino && *s != key));
        entries.push_front((key, literals.to_vec()));
        entries.truncate(capacity);
    }
    token.is_cancelled() || current(path) != Some(key)
}

pub(super) fn might_match(path: &Path, literals: &[String], token: &CancellationToken, tuning:&crate::types::PerformanceTuning) -> bool {
    if token.is_cancelled() || !eligible(literals) || tuning.literal_index_files==0 {
        return true;
    }
    let Some(key) = current(path) else {
        return true;
    };
    if key.len > tuning.literal_index_file_bytes {
        return large_file_might_match(path, key, literals, token, tuning.literal_index_files);
    }
    let cache = CACHE.get_or_init(|| Mutex::new(Cache::default()));
    let hit = {
        let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(key, tuning.literal_index_files)
    };
    let entry = match hit {
        Some(entry) => entry,
        None => {
            let Some(entry) = build(path, key, token) else {
                return true;
            };
            let entry = Arc::new(entry);
            let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
            entries.insert(Arc::clone(&entry), tuning.literal_index_files);
            entry
        }
    };
    if literals.iter().any(|s| contains(&entry.bits, s)) {
        return true;
    }
    // Recheck after the negative test, including replacement of the inode.
    current(path) != Some(key)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn sparse_and_dense_membership_preserve_every_bit() {
        let mut sparse = Box::new([0; WORDS]);
        for b in [0, 63, 64, 4096, 32768, 65535] {
            sparse[b / 64] |= 1u64 << (b % 64);
        }
        let compressed = Membership::from_dense(sparse.clone());
        assert!(matches!(compressed, Membership::Sparse(_)));
        assert_eq!(compressed.heap_bytes(), 12);
        for b in 0..WORDS * 64 {
            assert_eq!(compressed.has(b), sparse[b / 64] & (1u64 << (b % 64)) != 0);
        }
        let dense = Box::new([0xaaaaaaaaaaaaaaaau64; WORDS]);
        let compressed = Membership::from_dense(dense.clone());
        assert!(matches!(compressed, Membership::Dense(_)));
        assert_eq!(compressed.heap_bytes(), 8192);
        for b in 0..WORDS * 64 {
            assert_eq!(compressed.has(b), dense[b / 64] & (1u64 << (b % 64)) != 0);
        }
    }
    #[test]
    fn cache_lru_replaces_stale_identity_and_trims() {
        let mut cache = Cache::default();
        let key = |ino, len| Stamp {dev:1,ino,len,mtime:(0,0),ctime:(0,0)};
        let entry = |stamp| Arc::new(Entry {stamp,bits:Membership::Sparse(Box::new([]))});
        cache.insert(entry(key(1,1)),2);
        cache.insert(entry(key(2,1)),2);
        assert!(cache.get(key(1,1),2).is_some());
        cache.insert(entry(key(3,1)),2);
        assert!(cache.get(key(2,1),2).is_none());
        cache.insert(entry(key(1,2)),2);
        assert!(cache.get(key(1,1),2).is_none());
        assert!(cache.get(key(1,2),1).is_some());
        assert_eq!(cache.entries.len(),1);
        assert_eq!(cache.order.len()+cache.protected.len(),1);
    }
    #[test]
    fn repeated_entries_survive_one_pass_scan_and_capacity_shrink() {
        let mut cache = Cache::default();
        let key = |ino| Stamp {dev:1,ino,len:1,mtime:(0,0),ctime:(0,0)};
        let entry = |stamp| Arc::new(Entry {stamp,bits:Membership::Sparse(Box::new([]))});
        for i in 0..6 { cache.insert(entry(key(i)),8); }
        for i in 0..6 { assert!(cache.get(key(i),8).is_some()); }
        for i in 6..100 { cache.insert(entry(key(i)),8); }
        assert_eq!(cache.entries.len(),8);
        for i in 0..6 { assert!(cache.get(key(i),8).is_some()); }
        let changed = Stamp {len:2,..key(0)};
        assert!(cache.get(changed,8).is_none());
        cache.insert(entry(changed),8);
        assert!(cache.get(key(0),8).is_none());
        assert!(cache.get(changed,8).is_some());
        cache.trim(3);
        assert_eq!(cache.entries.len(),3);
        assert_eq!(cache.order.len()+cache.protected.len(),3);
        cache.trim(0);
        assert!(cache.entries.is_empty() && cache.order.is_empty() && cache.protected.is_empty());
    }
    #[test]
    fn negative_index_revalidates_same_size_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha beta\n").unwrap();
        let token = CancellationToken::new();
        let tuning=crate::types::PerformanceTuning::default();
        assert!(!might_match(&path, &["zebra".into()], &token,&tuning));
        assert!(might_match(&path, &["alpha".into()], &token,&tuning));
        std::fs::write(&path, "zebra beta\n").unwrap();
        assert!(might_match(&path, &["zebra".into()], &token,&tuning));
        assert!(!might_match(&path, &["alpha".into()], &token,&tuning));
    }
    #[test]
    fn every_present_ascii_trigram_is_retained() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.txt");
        let bytes = (0..4096)
            .map(|i| ((i * 17 + i / 31) % 95 + 32) as u8)
            .collect::<Vec<_>>();
        std::fs::write(&path, &bytes).unwrap();
        let token = CancellationToken::new();
        let key = current(&path).unwrap();
        let entry = build(&path, key, &token).unwrap();
        for gram in bytes.windows(3) {
            assert!(contains(&entry.bits, std::str::from_utf8(gram).unwrap()))
        }
    }
    #[test]
    fn membership_matches_full_reference_across_chunk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunks.txt");
        let token = CancellationToken::new();
        for len in [0, 1, 2, 3, 65535, 65536, 65537, 65538, 131079] {
            let mut bytes = vec![b'x'; len];
            if len >= 65538 {
                bytes[65534..65538].copy_from_slice(b"ABCD");
            }
            std::fs::write(&path, &bytes).unwrap();
            let entry = build(&path, current(&path).unwrap(), &token).unwrap();
            let mut expected = [false; WORDS * 64];
            for gram in bytes.windows(3) { expected[bit(gram)] = true; }
            for (i, present) in expected.into_iter().enumerate() {
                assert_eq!(entry.bits.has(i), present, "length {len}, bit {i}");
            }
        }
    }
    #[test]
    fn duplicate_windows_preserve_every_boundary_and_changed_trigram() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repeated.txt");
        let token = CancellationToken::new();
        let mut chunk = vec![b'x'; 64 * 1024];
        chunk[..6].copy_from_slice(b"START!");
        let end=chunk.len();
        chunk[end-6..].copy_from_slice(b"FINISH");
        let mut bytes = chunk.repeat(6);
        // Same payload after different carry bytes must not be skipped.
        bytes[2*65536-2..2*65536].copy_from_slice(b"AB");
        bytes[4*65536+127..4*65536+130].copy_from_slice(b"\xffYZ");
        bytes.extend_from_slice(b"tail\0Z");
        std::fs::write(&path, &bytes).unwrap();
        let entry = build(&path, current(&path).unwrap(), &token).unwrap();
        let mut expected = [false; WORDS * 64];
        for gram in bytes.windows(3) { expected[bit(gram)] = true; }
        for (i, present) in expected.into_iter().enumerate() {
            assert_eq!(entry.bits.has(i), present, "bit {i}");
        }
        token.cancel();
        assert!(build(&path, current(&path).unwrap(), &token).is_none());
    }
    #[test]
    fn large_negative_revalidates_and_preserves_boundary_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        let mut bytes = vec![b'x'; 200_000];
        std::fs::write(&path, &bytes).unwrap();
        let token = CancellationToken::new();
        let mut tuning = crate::types::PerformanceTuning::default();
        tuning.literal_index_file_bytes = 1024;
        let query = ["NEEDLE".into(), "OTHER".into()];
        assert!(!might_match(&path, &query, &token, &tuning));
        assert!(!might_match(&path, &query, &token, &tuning));
        bytes[65533..65539].copy_from_slice(b"NEEDLE");
        std::fs::write(&path, &bytes).unwrap();
        assert!(might_match(&path, &query, &token, &tuning));
        token.cancel();
        assert!(might_match(&path, &query, &token, &tuning));
    }
}
