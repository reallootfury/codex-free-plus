//! Scoped context deltas and file comparison. Hashes are computed from the
//! bytes returned by the same file read, not from an earlier metadata scan.
use crate::{
    exec_sessions::SessionState,
    output_budget::{approx_bytes_for_tokens, tool_output_token_budget},
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::io::Read;
use tokio_util::sync::CancellationToken;
pub struct ProjectContext;
pub struct CompareFiles;
const MAX_BYTES: u64 = 4 * 1024 * 1024;
// An opt-in batch can retain the first observed bytes for a file. This
// deliberately never serves ordinary independent reads or index validation.
pub(super) struct Snapshot {
    bytes: Vec<u8>,
    digest: std::sync::OnceLock<String>,
    is_text: std::sync::OnceLock<bool>,
    lines: std::sync::OnceLock<(usize,Vec<(usize,usize)>)>,
}
impl Snapshot {
    fn digest(&self)->&str {self.digest.get_or_init(||hash(&self.bytes))}
    fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, digest: Default::default(), is_text: Default::default(), lines:Default::default() }
    }
    pub(super) fn bytes(&self)->&[u8]{&self.bytes}
    // Immutable batch snapshot: lazily count once, then seek by sparse
    // checkpoints without another full scan or any file-copy allocation.
    // At most 65 entries for the existing 4 MiB snapshot limit.
    pub(super) fn line_window(&self,offset:usize,count_total:bool)->(&[u8],(usize,u64),Option<usize>){
        let index=if count_total&&self.bytes.len()>=64*1024{Some(self.lines.get_or_init(||{
            let mut checkpoints=vec![(0,0)];let mut total=0usize;let mut pos=0usize;
            for chunk in self.bytes.chunks(64*1024){
                let count=memchr::memchr_iter(b'\n',chunk).count();
                total+=count;
                if count>0{checkpoints.push((total,pos+memchr::memrchr(b'\n',chunk).unwrap()+1));}
                pos+=chunk.len();
            }
            (total+1,checkpoints)
        }))}else{self.lines.get()};
        let Some((total,checkpoints))=index else{return (&self.bytes,(0,0),None);};
        let next=checkpoints.partition_point(|&(line,_)|line<=offset);
        let (line,pos)=checkpoints[next-1];
        (&self.bytes[pos..],(line,pos as u64),Some(*total))
    }
    fn preview(&self, max: usize) -> Option<&str> {
        // Validate the entire immutable snapshot once. In subsequent calls,
        // inspect only the bounded prefix, retaining full-file binary detection.
        if !*self.is_text.get_or_init(|| is_text(&self.bytes)) { return None; }
        let mut end = self.bytes.len().min(max);
        while end < self.bytes.len() && self.bytes[end] & 0xc0 == 0x80 { end -= 1; }
        std::str::from_utf8(&self.bytes[..end]).ok()
    }
}
pub(crate) struct SharedSnapshots {
    root: std::path::PathBuf,
    entries: std::sync::Mutex<(usize,std::collections::HashMap<std::path::PathBuf,std::sync::Arc<Snapshot>>)>,
    reads: [std::sync::Mutex<()>; 16],
}
impl std::fmt::Debug for SharedSnapshots {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.debug_struct("SharedSnapshots").finish_non_exhaustive()
    }
}
impl SharedSnapshots {
    pub(crate) fn new(root:std::path::PathBuf)->Self{
        Self{root,entries:Default::default(),reads:Default::default()}
    }
    pub(super) fn contains(&self,cfg:&AppConfig,name:&str)->bool {
        if self.root!=cfg.work_dir{return false;}
        resolve_safe_path(name,&cfg.work_dir,false).is_ok_and(|path|self.entries.lock().unwrap_or_else(|e|e.into_inner()).1.contains_key(&path))
    }
}
// Only reuse bytes already enrolled by context/comparison. A small byte
// page must not force a whole-file read, nor bypass normal path validation.
pub(super) fn with_retained_snapshot<T>(cfg:&AppConfig,path:&std::path::Path,f:impl FnOnce(&Snapshot)->T)->Option<T>{
    let cache=cfg.inspection_snapshots.as_ref().filter(|c|c.root==cfg.work_dir)?;
    let snapshot=cache.entries.lock().unwrap_or_else(|e|e.into_inner()).1.get(path).cloned()?;
    Some(f(&snapshot))
}
fn read_context(cfg:&AppConfig,name:&str)->Result<std::sync::Arc<Snapshot>,String>{
    use std::sync::Arc;
    let fresh=||read(cfg,name).map(|bytes|Arc::new(Snapshot::new(bytes)));
    let Some(cache)=cfg.inspection_snapshots.as_ref().filter(|c|c.root==cfg.work_dir) else{return fresh()};
    let path=resolve_safe_path(name,&cfg.work_dir,false)?;
    let lookup = || cache.entries.lock().unwrap_or_else(|e|e.into_inner()).1.get(&path).cloned();
    if let Some(snapshot)=lookup(){return Ok(snapshot);}
    // Serialize first reads of the same path, but do not hold the global
    // cache lock during disk I/O. Distinct stripes can read concurrently.
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    let stripe = hasher.finish() as usize % cache.reads.len();
    let _read = cache.reads[stripe].lock().unwrap_or_else(|e|e.into_inner());
    if let Some(snapshot)=lookup(){return Ok(snapshot);}
    let snapshot=Arc::new(Snapshot::new(read(cfg,name)?));
    let mut entries=cache.entries.lock().unwrap_or_else(|e|e.into_inner());
    if entries.1.len()<32 && entries.0.saturating_add(snapshot.bytes.len())<=8*1024*1024{
        entries.0+=snapshot.bytes.len();
        entries.1.insert(path,snapshot.clone());
    }
    Ok(snapshot)
}
pub(super) fn read(cfg: &AppConfig, name: &str) -> Result<Vec<u8>, String> {
    let path = resolve_safe_path(name, &cfg.work_dir, false)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    let before = file.metadata().map_err(|e| e.to_string())?;
    if !before.is_file() || before.len() > MAX_BYTES {
        return Err("Expected regular file no larger than 4 MiB".into());
    }
    // Metadata already provides a validated upper bound. Reserve the
    // expected size plus a one-byte growth sentinel, rather than doubling
    // capacity repeatedly while reading a large snapshot.
    let expected = before.len() + 1;
    let mut bytes = Vec::with_capacity(expected as usize);
    (&file)
        .take(expected)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let after = file.metadata().map_err(|e| e.to_string())?;
    if bytes.len() as u64 != before.len()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err("File changed during read; retry".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.ctime() != after.ctime() || before.ctime_nsec() != after.ctime_nsec() {
            return Err("File changed during read; retry".into());
        }
    }
    Ok(bytes)
}
fn hash(bytes: &[u8]) -> String {
    crate::util::sha256_hex(bytes)
}
fn is_text(bytes: &[u8]) -> bool {
    memchr::memchr(0, bytes).is_none() && std::str::from_utf8(bytes).is_ok()
}
fn text_prefix(bytes: &[u8], max: usize) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    if memchr::memchr(0, bytes).is_some() {
        return None;
    }
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1
    }
    Some(&text[..end])
}
fn context(cfg: &AppConfig, args: &Value, token: &CancellationToken) -> Result<Value, String> {
    let files = args["files"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 32)
        .ok_or("Supply 1..32 file objects")?;
    let budget = approx_bytes_for_tokens(tool_output_token_budget(cfg));
    // JSON escaping can expand the preview up to sixfold. Reserve metadata
    // space first and enforce a final serialized bound below.
    let per = budget.saturating_sub(files.len() * 256 + 256) / files.len() / 6;
    let max = args["preview_bytes"].as_u64().unwrap_or(4096).min(16384) as usize;
    let mut results = Vec::new();
    let sync=args["sync_delta"]==true;
    if sync && !cfg.performance.repository_index{
        return Err("sync_delta requires the enabled private repository index".into());
    }
    // Validate the complete list before opening a writer. Stage a bounded
    // prefix of fresh file reads and hashes outside the SQLite reservation.
    // Larger requests retain the existing streaming behavior for the tail.
    let names: Vec<&str> = files.iter().map(|item| {
        item["path"].as_str().filter(|s| s.len() <= 1024)
            .ok_or("Each file needs a bounded path")
    }).collect::<Result<_,_>>()?;
    let mut staged = std::collections::VecDeque::new();
    if sync {
        const STAGED_BYTES: usize = 8 * 1024 * 1024;
        let mut retained = 0usize;
        for name in &names {
            if token.is_cancelled() { return Err("Context inspection cancelled".into()); }
            // Any single read is at most MAX_BYTES, even if the file grew.
            if retained > STAGED_BYTES - MAX_BYTES as usize { break; }
            let snapshot = read_context(cfg, name);
            if let Ok(s) = &snapshot {
                retained += s.bytes.len();
                s.digest();
            }
            staged.push_back(snapshot);
        }
    }
    if token.is_cancelled() { return Err("Context inspection cancelled".into()); }
    let mut store = if sync { super::repository_index::SnapshotStore::open(cfg).ok() } else { None };
    let warm_verified = sync && staged.len() == files.len() && files.iter().zip(&staged).all(|(item,s)| {
        s.as_ref().is_ok_and(|s| item["known_sha256"].as_str() == Some(s.digest()))
    }) && store.as_mut().is_some_and(|store| {
        store.all_present(staged.iter().filter_map(|s| s.as_ref().ok().map(|s| (s.digest(),s.bytes.as_slice()))),token).unwrap_or(false)
    });
    let mut transaction = if warm_verified { None } else { store.as_mut().and_then(|s| s.begin().ok()) };
    let mut storage_failed = false;
    for (item, name) in files.iter().zip(names) {
        if token.is_cancelled() {
            return Err("Context inspection cancelled".into());
        }
        match staged.pop_front().unwrap_or_else(|| read_context(cfg, name)) {
            Ok(snapshot) => {
                let bytes = &snapshot.bytes;
                let digest = snapshot.digest();
                let unchanged = item["known_sha256"].as_str() == Some(digest);
                let preview = if unchanged {
                    None
                } else {
                    snapshot.preview(max.min(per))
                };
                let mut result=json!({"path":name,"sha256":digest,"bytes":bytes.len(),"unchanged":unchanged,"preview":preview,"preview_truncated":!unchanged&&preview.is_some_and(|s|s.len()<bytes.len()),"binary_or_invalid_utf8":!unchanged&&preview.is_none()});
                if sync {
                    if !unchanged && let Some(known)=item["known_sha256"].as_str()
                        && let Some(tx)=transaction.as_ref()
                        && let Ok(Some(old))=tx.get(known){
                        let (prefix,suffix)=matching_edges(&old,&bytes);
                        let replacement=&bytes[prefix..bytes.len()-suffix];
                        // Return complete deltas only. The caller needs its
                        // own full baseline, not merely a previous preview.
                        if replacement.len()<=max.min(per){
                            use base64::Engine;
                            result["delta"]=json!({"base_sha256":known,"offset":prefix,"remove_bytes":old.len()-prefix-suffix,
                                "insert_base64":base64::engine::general_purpose::STANDARD.encode(replacement),"complete":true});
                            result["preview"]=Value::Null;
                            result["preview_truncated"]=json!(false);
                        }
                    }
                    let stored = if warm_verified { true } else if let Some(tx) = transaction.as_ref() {
                        match tx.put(digest, bytes, token) {
                            Ok(stored) => stored,
                            Err(_) => { storage_failed = true; transaction = None; false }
                        }
                    } else { false };
                    result["snapshot_stored"]=json!(stored);
                }
                results.push(result);
            }
            Err(e) => results.push(json!({"path":name,"error":e})),
        }
    }
    if sync {
        let committed = warm_verified || (!storage_failed && transaction.take().is_some_and(|tx| tx.commit(token).is_ok()));
        if !committed {
            for result in &mut results {
                if result.get("snapshot_stored").is_some() { result["snapshot_stored"] = json!(false); }
            }
        }
    }
    Ok(
        json!({"files":results,"scope":"Explicit file context; unchanged hashes omit source. Preview is from byte zero. Use read_file for complete source or continuation."}),
    )
}
// Compare fixed-size slices first, allowing the platform's optimized
// memcmp implementation to skip long equal runs. Only inspect individual
// bytes inside the first mismatching block.
pub(super) fn matching_edges(left: &[u8], right: &[u8]) -> (usize, usize) {
    const BLOCK: usize = 4096;
    let n = left.len().min(right.len());
    let mut prefix = 0;
    for (a, b) in left[..n].chunks(BLOCK).zip(right[..n].chunks(BLOCK)) {
        if a == b {
            prefix += a.len();
        } else {
            prefix += a.iter().zip(b).take_while(|(a, b)| a == b).count();
            break;
        }
    }
    let remaining = n - prefix;
    let mut suffix = 0;
    for (a, b) in left[left.len() - remaining..]
        .rchunks(BLOCK)
        .zip(right[right.len() - remaining..].rchunks(BLOCK))
    {
        if a == b {
            suffix += a.len();
        } else {
            suffix += a
                .iter()
                .rev()
                .zip(b.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            break;
        }
    }
    (prefix, suffix)
}
fn compare(cfg: &AppConfig, args: &Value) -> Result<Value, String> {
    let a = args["left"].as_str().ok_or("left path required")?;
    let b = args["right"].as_str().ok_or("right path required")?;
    let left = read_context(cfg, a)?;
    let right = read_context(cfg, b)?;
    let x = &left.bytes;
    let y = &right.bytes;
    let (common, tail) = if std::sync::Arc::ptr_eq(&left,&right){(x.len(),0)}else{matching_edges(x,y)};
    let equal = common == x.len() && common == y.len();
    let left_hash = left.digest();
    // Both snapshots have been read and compared byte-for-byte. Identical
    // bytes necessarily have identical SHA-256; no second hash is needed.
    let right_hash = if equal { left_hash } else { right.digest() };
    let mut result = json!({"left":a,"right":b,"left_sha256":left_hash,"right_sha256":right_hash,"left_bytes":x.len(),"right_bytes":y.len(),"equal":equal,"common_prefix_bytes":common,"common_suffix_bytes":tail});
    if !equal {
        let preview = args["preview_bytes"].as_u64().unwrap_or(1024).min(8192) as usize;
        let line_at_first_change = 1 + memchr::memchr_iter(b'\n', &x[..common]).count();
        let side = |bytes: &[u8]| -> Value {
            let changed = &bytes[common..bytes.len() - tail];
            // Binary-safe preview. UTF-8 text begins at a complete boundary only.
            let shown = changed.len().min(preview);
            use base64::Engine;
            json!({"offset":common,"length":changed.len(),"preview_base64":base64::engine::general_purpose::STANDARD.encode(&changed[..shown]),"text_preview":text_prefix(changed,preview),"truncated":shown<changed.len(),"line_at_first_change":line_at_first_change})
        };
        result["left_change"] = side(&x);
        result["right_change"] = side(&y);
    }
    result["scope"] = json!(
        "Common byte prefix and suffix delimit the changed region, not a minimal edit script."
    );
    Ok(result)
}
async fn run(
    args: Value,
    cfg: &AppConfig,
    token: CancellationToken,
    comparison: bool,
) -> ToolResult {
    let _guard = token.clone().drop_guard();
    let permit = match cfg.scan_scheduler.acquire(1, &token).await {
        Ok(p) => p,
        Err(e) => return ToolResult::error(e),
    };
    let cfg = cfg.clone();
    let worker = token.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        run_sync(&args, &cfg, &worker, comparison)
    })
    .await;
    if token.is_cancelled() {
        return ToolResult::error("Inspection cancelled");
    }
    match result {
        Ok(v) => v,
        Err(e) => ToolResult::error(e.to_string()),
    }
}

fn run_sync(args: &Value, cfg: &AppConfig, token: &CancellationToken, comparison: bool) -> ToolResult {
    if token.is_cancelled() { return ToolResult::error("Inspection cancelled"); }
    let value = if comparison { compare(cfg, args) } else { context(cfg, args, token) };
    match value {
        Ok(v) => {
            let serialized = v.to_string();
            if serialized.len() > approx_bytes_for_tokens(tool_output_token_budget(cfg)) {
                ToolResult::error("Result exceeds output budget; request fewer files or a smaller preview")
            } else { ToolResult::text(serialized) }
        }
        Err(e) => ToolResult::error(e),
    }
}

/// Only group operations on the same explicit path. Distinct paths remain
/// independently schedulable; never use this for persistent enrollment.
pub(super) fn shared_group_key<'a>(name: &str, args: &'a Value) -> Option<&'a str> {
    match name {
        "project_context" if args["sync_delta"] != true => {
            let files = args["files"].as_array()?;
            if files.len() != 1 { return None; }
            files[0]["path"].as_str()
        }
        "compare_files" => {
            let left = args["left"].as_str()?;
            (args["right"].as_str() == Some(left)).then_some(left)
        }
        "read_file" if args.get("native_async").is_none_or(|v|v.as_bool()==Some(false)) => args["path"].as_str(),
        _ => None,
    }
}

pub(super) async fn run_shared_group(ops: Vec<(&'static str, Value)>, cfg: &AppConfig, token: CancellationToken) -> Vec<ToolResult> {
    let _guard = token.clone().drop_guard();
    let n = ops.len();
    let permit = match cfg.scan_scheduler.acquire(1, &token).await {
        Ok(p) => p,
        Err(e) => return (0..n).map(|_| ToolResult::error(&e)).collect(),
    };
    let cfg = cfg.clone();
    let worker = token.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        ops.into_iter().map(|(name,args)| {
            match crate::output_budget::inspection_config(&cfg, name, &args) {
                Ok(scoped) if name=="read_file" => super::read_file::read_file_sync(&args,&scoped,&worker),
                Ok(scoped) => run_sync(&args, &scoped, &worker, name == "compare_files"),
                Err(e) => ToolResult::error(e),
            }
        }).collect::<Vec<_>>()
    }).await;
    if token.is_cancelled() { return (0..n).map(|_| ToolResult::error("Inspection cancelled")).collect(); }
    result.unwrap_or_else(|e| (0..n).map(|_| ToolResult::error(e.to_string())).collect())
}
#[async_trait]
impl Tool for ProjectContext {
    fn name(&self) -> &'static str {
        "project_context"
    }
    fn description(&self) -> String {
        "Retrieve bounded context deltas for up to 32 explicit project files. Provide known_sha256 to omit unchanged source. Optional sync_delta=true stores current snapshots up to 1 MiB in the enabled private repository index and returns complete byte replacements when a verified baseline exists and the change fits. Caller must possess the full baseline. Never executes commands.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"files":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","properties":{"path":{"type":"string"},"known_sha256":{"type":"string"}},"required":["path"]}},"preview_bytes":{"type":"integer","minimum":0,"maximum":16384},"sync_delta":{"type":"boolean","description":"Explicitly retain bounded raw snapshots in the enabled private index for exact incremental byte deltas. Caller must possess full baseline."}},"required":["files"]})
    }
    async fn call(&self, args: Value, cfg: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, cfg, CancellationToken::new(), false).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        cfg: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, cfg, ctx.cancellation.child_token(), false).await
    }
}
#[async_trait]
impl Tool for CompareFiles {
    fn name(&self) -> &'static str {
        "compare_files"
    }
    fn description(&self) -> String {
        "Compare two scoped files up to 4 MiB using SHA-256, first differing byte, common suffix, line position and bounded raw/text previews. Not a minimal diff or Git revision comparison.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"left":{"type":"string"},"right":{"type":"string"},"preview_bytes":{"type":"integer","minimum":0,"maximum":8192}},"required":["left","right"]})
    }
    async fn call(&self, args: Value, cfg: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, cfg, CancellationToken::new(), true).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        cfg: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, cfg, ctx.cancellation.child_token(), true).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_read_pages_use_first_snapshot_but_independent_reads_are_fresh() {
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        let path=dir.path().join("a");
        std::fs::write(&path,b"old\nvalue").unwrap();
        cfg.inspection_snapshots=Some(std::sync::Arc::new(SharedSnapshots::new(cfg.work_dir.clone())));
        assert_eq!(read_context(&cfg,"a").unwrap().bytes,b"old\nvalue");
        std::fs::write(&path,b"new\nvalue").unwrap();
        let token=CancellationToken::new();
        let args=json!({"path":"a","byte_offset":0,"byte_limit":3});
        let retained=super::super::read_file::read_file_sync(&args,&cfg,&token);
        assert!(!retained.is_error);
        assert!(retained.joined_text().starts_with("old\n"));
        cfg.inspection_snapshots=None;
        let fresh=super::super::read_file::read_file_sync(&args,&cfg,&token);
        assert!(!fresh.is_error);
        assert!(fresh.joined_text().starts_with("new\n"));
        token.cancel();
        assert!(super::super::read_file::read_file_sync(&args,&cfg,&token).is_error);
    }
    #[test]
    fn cached_previews_match_full_validation_at_every_boundary() {
        for bytes in [b"".to_vec(), "é中🦀abc".as_bytes().to_vec(), b"valid\0tail".to_vec(), vec![b'a', b'b', 0xff]] {
            let snapshot = Snapshot::new(bytes.clone());
            for max in 0..=bytes.len()+1 {
                assert_eq!(snapshot.preview(max), text_prefix(&bytes, max));
            }
        }
    }
    #[test]
    fn simultaneous_snapshot_reads_share_identity_and_obey_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        for name in ["a", "b", "c"] { std::fs::write(dir.path().join(name), vec![b'x';4*1024*1024]).unwrap(); }
        let shared = std::sync::Arc::new(SharedSnapshots::new(cfg.work_dir.clone()));
        cfg.inspection_snapshots = Some(shared.clone());
        let barrier = std::sync::Barrier::new(6);
        let snapshots = std::thread::scope(|scope| {
            let threads: Vec<_> = ["a", "a", "b", "b", "c", "c"].into_iter().map(|name| {
                let cfg = &cfg;
                let barrier = &barrier;
                scope.spawn(move || { barrier.wait(); read_context(cfg, name).unwrap() })
            }).collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect::<Vec<_>>()
        });
        let entries = shared.entries.lock().unwrap();
        assert_eq!(entries.0, 8*1024*1024);
        assert_eq!(entries.1.len(), 2);
        for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
            if entries.1.contains_key(&cfg.work_dir.join(name)) {
                assert!(std::sync::Arc::ptr_eq(&snapshots[2*i], &snapshots[2*i+1]));
            }
        }
    }
    #[test]
    fn malformed_context_batch_rolls_back_enrollment() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(state.path().to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        std::fs::write(dir.path().join("a"), "initial").unwrap();
        let token = CancellationToken::new();
        assert!(context(&cfg, &json!({"files":[{"path":"a"},{}],"sync_delta":true}), &token).is_err());
        let mut store = super::super::repository_index::SnapshotStore::open(&cfg).unwrap();
        let tx = store.begin().unwrap();
        assert!(tx.get(&hash(b"initial")).unwrap().is_none());
    }
    #[test]
    fn shared_snapshots_are_bounded_and_request_local(){
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a"),"before").unwrap();
        cfg.inspection_snapshots=Some(std::sync::Arc::new(SharedSnapshots::new(cfg.work_dir.clone())));
        let first=read_context(&cfg,"a").unwrap();
        std::fs::write(dir.path().join("a"),"after!").unwrap();
        let second=read_context(&cfg,"a").unwrap();
        assert!(std::sync::Arc::ptr_eq(&first,&second));
        assert_eq!(read(&cfg,"a").unwrap(),b"after!");
        assert_eq!(second.bytes,b"before");
        assert!(read_context(&cfg,"../outside").is_err());
        cfg.inspection_snapshots=None;
        assert_eq!(read_context(&cfg,"a").unwrap().bytes,b"after!");
    }
    #[test]
    fn snapshot_delta_reconstructs_current_bytes_and_deduplicates(){
        use base64::Engine;
        let dir=tempfile::tempdir().unwrap();
        let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
        let old=b"first\nold text\nlast\n";
        std::fs::write(dir.path().join("a"),old).unwrap();
        std::fs::write(dir.path().join("copy"),old).unwrap();
        let token=CancellationToken::new();
        let args=json!({"files":[{"path":"a"},{"path":"copy"}],"sync_delta":true});
        assert!(context(&cfg,&args,&token).is_err());
        cfg.performance.repository_index=true;
        let first=context(&cfg,&args,&token).unwrap();
        assert_eq!(first["files"][0]["snapshot_stored"],true);
        assert_eq!(first["files"][0]["sha256"],first["files"][1]["sha256"]);
        let sha=first["files"][0]["sha256"].as_str().unwrap();
        let new=b"first\nnew longer text\nlast\n";
        std::fs::write(dir.path().join("a"),new).unwrap();
        let changed=context(&cfg,&json!({"files":[{"path":"a","known_sha256":sha}],"sync_delta":true}),&token).unwrap();
        let d=&changed["files"][0]["delta"];
        assert_eq!(d["complete"],true);
        let offset=d["offset"].as_u64().unwrap() as usize;
        let remove=d["remove_bytes"].as_u64().unwrap() as usize;
        let insert=base64::engine::general_purpose::STANDARD.decode(d["insert_base64"].as_str().unwrap()).unwrap();
        let mut rebuilt=old.to_vec(); rebuilt.splice(offset..offset+remove,insert);
        assert_eq!(rebuilt,new);
        assert_eq!(changed["files"][0]["sha256"],hash(&rebuilt));
        assert!(changed["files"][0]["preview"].is_null());
    }
    #[test]
    fn hashes_match_independent_sha256_vectors_and_boundaries() {
        use sha2::{Digest, Sha256};
        assert_eq!(
            hash(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hash(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        for len in [1, 55, 56, 63, 64, 65, 4095, 4096, 4097, 4 * 1024 * 1024] {
            let data: Vec<_> = (0..len).map(|i| (i * 17 + i / 13) as u8).collect();
            assert_eq!(
                hash(&data),
                format!("{:x}", Sha256::digest(&data)),
                "length {len}"
            );
        }
    }

    #[test]
    fn comparison_ranges_match_bytewise_reference() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(dir.path().to_path_buf());
        let args = json!({"left":"a","right":"b","preview_bytes":32});
        let original: Vec<u8> = (0..8193).map(|i| (i * 17 + i / 13) as u8).collect();
        let mut pairs = vec![
            (vec![], vec![]),
            (vec![], vec![1]),
            (vec![1], vec![]),
            (original.clone(), original.clone()),
            (original.clone(), original[..4097].to_vec()),
        ];
        for offset in [0, 1, 63, 64, 4095, 4096, 4097, 8192] {
            let mut changed = original.clone();
            changed[offset] ^= 0xff;
            pairs.push((original.clone(), changed));
        }
        let mut inserted = original.clone();
        inserted.splice(4096..4096, [1, 2, 3]);
        pairs.push((original.clone(), inserted));
        for (left, right) in pairs {
            std::fs::write(dir.path().join("a"), &left).unwrap();
            std::fs::write(dir.path().join("b"), &right).unwrap();
            let expected_prefix = left.iter().zip(&right).take_while(|(a, b)| a == b).count();
            let expected_suffix = left[expected_prefix..]
                .iter()
                .rev()
                .zip(right[expected_prefix..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let result = compare(&cfg, &args).unwrap();
            assert_eq!(result["common_prefix_bytes"], expected_prefix);
            assert_eq!(result["common_suffix_bytes"], expected_suffix);
            assert_eq!(result["equal"], left == right);
            if left != right {
                assert_eq!(
                    result["left_change"]["length"],
                    left.len() - expected_prefix - expected_suffix
                );
                assert_eq!(
                    result["right_change"]["length"],
                    right.len() - expected_prefix - expected_suffix
                );
            }
        }
    }
    #[test]
    fn deltas_and_comparison_detect_same_size_edits() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a"), "first\nabc\nend").unwrap();
        std::fs::write(dir.path().join("b"), "first\nxyz\nend").unwrap();
        let digest = hash(b"first\nabc\nend");
        let token = CancellationToken::new();
        let args = json!({"files":[{"path":"a","known_sha256":digest}]});
        assert_eq!(
            context(&cfg, &args, &token).unwrap()["files"][0]["unchanged"],
            true
        );
        let result = compare(&cfg, &json!({"left":"a","right":"b"})).unwrap();
        assert_eq!(result["common_prefix_bytes"], 6);
        assert_eq!(result["left_change"]["text_preview"], "abc");
        std::fs::write(dir.path().join("a"), "first\nxyz\nend").unwrap();
        assert_eq!(
            context(&cfg, &args, &token).unwrap()["files"][0]["unchanged"],
            false
        );
        assert_eq!(
            compare(&cfg, &json!({"left":"a","right":"b"})).unwrap()["equal"],
            true
        );
        assert!(read(&cfg, "../outside").is_err());
    }
}
