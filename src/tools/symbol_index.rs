//! Explicitly refreshed, persistent project-local clangd symbol snapshots.
//! Search verifies each candidate file's source hash. Header/build dependency
//! changes still require refresh; this is not a full compiler index.
use crate::{
    exec_sessions::SessionState,
    memory::{memory_dir, memory_enabled},
    output_budget::{enforce_tool_result_budget, tool_output_token_budget},
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub struct SymbolIndex;
const MAX_FILES: usize = 128;
const MAX_SYMBOLS: usize = 2048;
const MAX_INDEX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SOURCE: u64 = 2 * 1024 * 1024;
#[derive(Clone, Serialize, Deserialize)]
struct Symbol {
    name: String,
    kind: u64,
    line: u64,
    column: u64,
    container: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct FileEntry {
    sha256: String,
    symbols: Vec<Symbol>,
    truncated: bool,
}
#[derive(Default, Serialize, Deserialize)]
struct Index {
    files: BTreeMap<String, FileEntry>,
}
fn state_path(config: &AppConfig) -> Result<PathBuf, String> {
    let root = config.work_dir.canonicalize().map_err(|e| e.to_string())?;
    let digest = crate::util::sha256_hex(root.as_os_str().as_encoded_bytes());
    Ok(memory_dir(config).join(format!("symbols-v1-{}.json", &digest[..24])))
}
fn source(config: &AppConfig, name: &str) -> Result<(String, String), String> {
    let path = resolve_safe_path(name, &config.work_dir, false)?;
    let root = config.work_dir.canonicalize().map_err(|e| e.to_string())?;
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "Outside project")?
        .to_str()
        .ok_or("Non-UTF8 file name")?
        .replace('\\', "/");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_SOURCE {
        return Err("Not a regular source file within 2 MiB".into());
    }
    let mut data = Vec::new();
    file.take(MAX_SOURCE + 1)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > MAX_SOURCE {
        return Err("Source exceeds index limit".into());
    }
    Ok((relative, crate::util::sha256_hex(&data)))
}
fn flatten(
    items: &Value,
    container: &str,
    out: &mut Vec<Symbol>,
    truncated: &mut bool,
    depth: usize,
) {
    if depth > 32 {
        *truncated = true;
        return;
    }
    let Some(items) = items.as_array() else {
        return;
    };
    for item in items {
        if out.len() >= MAX_SYMBOLS {
            *truncated = true;
            return;
        }
        let Some(name) = item["name"].as_str().filter(|s| s.len() <= 512) else {
            continue;
        };
        let range = item
            .get("selectionRange")
            .or_else(|| item.get("range"))
            .or_else(|| item.get("location").and_then(|v| v.get("range")));
        let Some(range) = range else { continue };
        let (Some(line), Some(column)) = (
            range["start"]["line"].as_u64(),
            range["start"]["character"].as_u64(),
        ) else {
            continue;
        };
        let kind = item["kind"].as_u64().unwrap_or(0);
        out.push(Symbol {
            name: name.into(),
            kind,
            line: line.saturating_add(1),
            column: column.saturating_add(1),
            container: container.into(),
        });
        flatten(&item["children"], name, out, truncated, depth + 1);
    }
}
fn read_snapshot(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_INDEX_BYTES {
        return Err("Symbol snapshot exceeds size limit".into());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_INDEX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_INDEX_BYTES {
        return Err("Symbol snapshot exceeds size limit".into());
    }
    Ok(Some(bytes))
}
fn decode_index(bytes: &[u8]) -> Result<Index, String> {
    let index: Index =
        serde_json::from_slice(bytes).map_err(|e| format!("Corrupt symbol snapshot: {e}"))?;
    if index.files.len() > MAX_FILES || index.files.values().any(|e| e.symbols.len() > MAX_SYMBOLS)
    {
        return Err("Symbol snapshot exceeds record limits".into());
    }
    Ok(index)
}
fn load(path: &Path) -> Result<Index, String> {
    match read_snapshot(path)? {
        Some(bytes) => decode_index(&bytes),
        None => Ok(Index::default()),
    }
}

// Read the actual bounded file on every query. A cache hit requires exact
// byte equality, not timestamps, inode identity or a probabilistic hash.
// One resident snapshot across projects; mutations and refreshes continue
// to use the uncached decoder under the existing writer lock.
struct SearchSnapshot {
    bytes: Vec<u8>,
    index: Index,
    lower_names: Vec<Vec<Box<str>>>,
}
impl SearchSnapshot {
    fn new(bytes: Vec<u8>, index: Index) -> Self {
        let lower_names = index.files.values().map(|entry|
            entry.symbols.iter().map(|s|s.name.to_lowercase().into_boxed_str()).collect()
        ).collect();
        Self { bytes, index, lower_names }
    }
}
type SearchCache = std::sync::Mutex<Option<(PathBuf, std::sync::Arc<SearchSnapshot>)>>;
static SEARCH_CACHE: SearchCache = std::sync::Mutex::new(None);
fn load_search_snapshot(path: &Path, cache: &SearchCache) -> Result<std::sync::Arc<SearchSnapshot>, String> {
    use std::sync::Arc;
    let bytes = match read_snapshot(path) {
        Ok(Some(bytes)) => bytes,
        result => {
            let mut slot=cache.lock().unwrap_or_else(|e|e.into_inner());
            if slot.as_ref().is_some_and(|(p,_)|p==path) { *slot=None; }
            return result.map(|_|Arc::new(SearchSnapshot::new(Vec::new(),Index::default())));
        }
    };
    {
        let mut slot=cache.lock().unwrap_or_else(|e|e.into_inner());
        if let Some((p,snapshot))=slot.as_ref() {
            if p==path && snapshot.bytes==bytes { return Ok(Arc::clone(snapshot)); }
            if p==path { *slot=None; }
        }
    }
    let index=decode_index(&bytes)?;
    let snapshot=Arc::new(SearchSnapshot::new(bytes,index));
    *cache.lock().unwrap_or_else(|e|e.into_inner())=Some((path.to_path_buf(),Arc::clone(&snapshot)));
    Ok(snapshot)
}
fn merge(path: &Path, entries: BTreeMap<String, FileEntry>) -> Result<usize, String> {
    let dir = path.parent().ok_or("Invalid state directory")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let lock = path.with_extension("lock");
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let guard = opts.open(lock).map_err(|e| e.to_string())?;
    if !guard.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Invalid symbol index lock".into());
    }
    guard
        .try_lock()
        .map_err(|_| "Symbol index busy; retry refresh")?;
    let mut index = load(path)?;
    index.files.extend(entries);
    if index.files.len() > MAX_FILES {
        return Err("Symbol index exceeds 128-file capacity".into());
    }
    let bytes = serde_json::to_vec(&index).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_INDEX_BYTES {
        return Err("Symbol index exceeds 4 MiB capacity".into());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    tmp.write_all(&bytes).map_err(|e| e.to_string())?;
    tmp.as_file().sync_all().map_err(|e| e.to_string())?;
    tmp.persist(path).map_err(|e| e.to_string())?;
    Ok(index.files.len())
}
fn search(config: &AppConfig, args: &Value, token: &CancellationToken) -> Result<Value, String> {
    let snapshot = load_search_snapshot(&state_path(config)?, &SEARCH_CACHE)?;
    let index = &snapshot.index;
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err("limit must be 1..200".into());
    }
    let mut matches = Vec::new();
    let mut total = 0u64;
    let mut stale = Vec::new();
    let mut truncated_files = Vec::new();
    let finder = memchr::memmem::Finder::new(query.as_bytes());
    for ((name, entry), lower_names) in index.files.iter().zip(&snapshot.lower_names) {
        if token.is_cancelled() {
            return Err("Symbol search cancelled".into());
        }
        if entry.truncated {
            truncated_files.push(name);
        }
        let mut selected = entry.symbols.iter().zip(lower_names).filter(|(_,name)|finder.find(name.as_bytes()).is_some()).peekable();
        if selected.peek().is_none() {
            continue;
        }
        if !source(config, name).is_ok_and(|(_, hash)| hash == entry.sha256) {
            stale.push(name);
            continue;
        }
        for (symbol, _) in selected {
            if total >= offset && matches.len() < limit as usize {
                matches.push(json!({"path":name,"symbol":symbol}));
            }
            total += 1;
        }
    }
    let next = offset.saturating_add(matches.len() as u64);
    Ok(
        json!({"matches":matches,"total_current_matches":total,"next_offset":if next<total{Some(next)}else{None},"indexed_files":index.files.len(),"stale_candidate_files":stale,"truncated_files":truncated_files,"scope":"Stored clangd document symbols. Source hashes validated for matching files; header/build changes and unindexed/new files require explicit refresh. Not an exhaustive symbol or call graph."}),
    )
}
async fn refresh(
    config: &AppConfig,
    args: &Value,
    token: &CancellationToken,
) -> Result<Value, String> {
    refresh_selected(config,args,token,false).await
}
async fn refresh_selected(config:&AppConfig,args:&Value,token:&CancellationToken,known_only:bool)->Result<Value,String>{
    let paths = args
        .get("paths")
        .and_then(Value::as_array)
        .ok_or("paths required for refresh")?;
    if paths.is_empty() || paths.len() > 16 {
        return Err("Refresh 1..16 explicitly selected files".into());
    }
    let mut entries = BTreeMap::new();
    let mut status = Vec::new();
    for path in paths {
        if token.is_cancelled() {
            return Err("Symbol refresh cancelled".into());
        }
        let name = path.as_str().ok_or("Each path must be a string")?;
        let (relative, hash) = match source(config, name) {
            Ok(v) => v,
            Err(e) => {
                status.push(json!({"path":name,"error":e}));
                continue;
            }
        };
        if known_only && relative!=name {
            status.push(json!({"path":name,"error":"Source path retargeted"}));continue;
        }
        let _permit = config.scan_scheduler.acquire(2, token).await?;
        let result = tokio::select! {
            _=token.cancelled()=>return Err("Symbol refresh cancelled".into()),
            r=tokio::time::timeout(Duration::from_secs(25),super::code_navigate::navigate(json!({"path":relative,"queries":[{"kind":"symbols"}]}),config))=>r,
        };
        let value = match result {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                status.push(json!({"path":relative,"error":e}));
                continue;
            }
            Err(_) => {
                status.push(json!({"path":relative,"error":"language server timed out"}));
                continue;
            }
        };
        let symbols = &value["results"][0]["result"];
        if !symbols.is_array() {
            status.push(json!({"path":relative,"error":"language server did not return symbols"}));
            continue;
        }
        if !source(config, &relative).is_ok_and(|(after_path, after)| after_path==relative && after == hash) {
            status.push(json!({"path":relative,"error":"Source changed during indexing"}));
            continue;
        }
        let mut out = Vec::new();
        let mut truncated = false;
        flatten(symbols, "", &mut out, &mut truncated, 0);
        status.push(json!({"path":relative,"symbols":out.len(),"truncated":truncated}));
        entries.insert(
            relative,
            FileEntry {
                sha256: hash,
                symbols: out,
                truncated,
            },
        );
    }
    if token.is_cancelled() {
        return Err("Symbol refresh cancelled".into());
    }
    let count = if entries.is_empty() {
        load(&state_path(config)?)?.files.len()
    } else {
        let count = merge(&state_path(config)?, entries.clone())?;
        if config.performance.repository_index {
            let cfg = config.clone();
            let sync = tokio::task::spawn_blocking(move || {
                let mut failures = Vec::new();
                for (path, entry) in entries {
                    let symbols = entry
                        .symbols
                        .into_iter()
                        .map(|s| (s.name, s.line, s.column))
                        .collect::<Vec<_>>();
                    if let Err(e) =
                        super::repository_index::sync_symbols(&cfg, &path, &entry.sha256, &symbols)
                    {
                        failures.push(json!({"path":path,"sqlite_mirror_error":e}));
                    }
                }
                failures
            })
            .await
            .map_err(|e| e.to_string())?;
            status.extend(sync);
        }
        count
    };
    Ok(
        json!({"indexed_files":count,"refresh":status,"scope":"Explicit persistent source-hash-validated symbol snapshots; refresh after header/build changes."}),
    )
}
pub(super) async fn reconcile_known(config:&AppConfig,token:&CancellationToken)->Result<Value,String>{
    if !memory_enabled(config){return Ok(json!({"disabled":true}));}
    let cfg=config.clone();let worker=token.clone();let permit=config.scan_scheduler.acquire(1,token).await?;
    let (changed,missing)=tokio::task::spawn_blocking(move||->Result<(Vec<String>,Vec<String>),String>{
        let _permit=permit;let index=load(&state_path(&cfg)?)?;let mut changed=Vec::new();let mut missing=Vec::new();
        let matcher=crate::ignore_rules::build_ignore(&cfg);
        for (name,entry) in index.files {
            if worker.is_cancelled(){return Err("Symbol reconciliation cancelled".into());}
            let path=cfg.work_dir.join(&name);
            if matcher.is_ignored(&path,false)||path.ancestors().skip(1).take_while(|p|*p!=cfg.work_dir).any(|p|matcher.is_ignored(p,true)){missing.push(name);continue;}
            match source(&cfg,&name){Ok((relative,hash)) if relative==name=>{if hash!=entry.sha256{changed.push(name);}},_=>missing.push(name)}
        }
        Ok((changed,missing))
    }).await.map_err(|e|e.to_string())??;
    let mut v=if changed.is_empty(){json!({"refresh":[]})}else{refresh_selected(config,&json!({"paths":changed.iter().take(16).collect::<Vec<_>>()}),token,true).await?};
    v["remaining_changed_files"]=json!(changed.len().saturating_sub(16));v["unreadable_or_deleted_files"]=json!(missing);Ok(v)
}

pub(super) async fn refresh_known(
    config: &AppConfig,
    paths: Vec<String>,
    token: &CancellationToken,
) -> Result<Value, String> {
    if !memory_enabled(config) {
        return Ok(json!({"disabled":true}));
    }
    let cfg = config.clone();
    let worker = token.clone();
    let permit = config.scan_scheduler.acquire(1, token).await?;
    let changed = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
        let _permit = permit;
        let index = load(&state_path(&cfg)?)?;
        let mut changed = Vec::new();
        for path in paths.into_iter().take(16) {
            if worker.is_cancelled() {
                return Err("Watcher symbol refresh cancelled".into());
            }
            if let Some(entry) = index.files.get(&path) {
                if source(&cfg, &path).is_ok_and(|(relative, sha)| relative==path && sha != entry.sha256) {
                    changed.push(path)
                }
            }
        }
        Ok(changed)
    })
    .await
    .map_err(|e| e.to_string())??;
    if changed.is_empty() {
        Ok(json!({"refresh":[]}))
    } else {
        refresh_selected(config, &json!({"paths":changed}), token,true).await
    }
}
async fn run(args: Value, config: &AppConfig, token: CancellationToken) -> ToolResult {
    let _guard = token.clone().drop_guard();
    if !memory_enabled(config) {
        return ToolResult::error("Persistent symbol index requires project memory enabled");
    }
    let result = match args.get("action").and_then(Value::as_str) {
        Some("refresh") => refresh(config, &args, &token).await,
        Some("refresh_changed") => {
            // Validate all previously indexed files, not only files matching
            // the old query. Refresh a bounded batch without holding scan permits.
            let cfg = config.clone();
            let worker = token.clone();
            let permit = match config.scan_scheduler.acquire(1, &token).await {
                Ok(p) => p,
                Err(e) => return ToolResult::error(e),
            };
            let changed = tokio::task::spawn_blocking(
                move || -> Result<(Vec<String>, Vec<String>), String> {
                    let _permit = permit;
                    let index = load(&state_path(&cfg)?)?;
                    let mut changed = Vec::new();
                    let mut missing = Vec::new();
                    for (name, entry) in index.files {
                        if worker.is_cancelled() {
                            return Err("Symbol refresh cancelled".into());
                        }
                        match source(&cfg, &name) {
                            Ok((_, hash)) if hash != entry.sha256 => changed.push(name),
                            Ok(_) => {}
                            Err(_) => missing.push(name),
                        }
                    }
                    Ok((changed, missing))
                },
            )
            .await;
            match changed {
                Ok(Ok((changed, missing))) => {
                    let pending = changed.len().saturating_sub(16);
                    let mut value = if changed.is_empty() {
                        Ok(json!({"refresh":[]}))
                    } else {
                        refresh(
                            config,
                            &json!({"paths":changed.iter().take(16).collect::<Vec<_>>()}),
                            &token,
                        )
                        .await
                    };
                    if let Ok(v) = &mut value {
                        v["remaining_changed_files"] = json!(pending);
                        v["unreadable_or_deleted_files"] = json!(missing);
                        v["scope"] = json!(
                            "Refresh known changed source files only. New files and changed dependencies require explicit refresh."
                        )
                    }
                    value
                }
                Ok(Err(e)) => Err(e),
                Err(e) => Err(e.to_string()),
            }
        }
        Some("search") => {
            let permit = match config.scan_scheduler.acquire(1, &token).await {
                Ok(p) => p,
                Err(e) => return ToolResult::error(e),
            };
            let cfg = config.clone();
            let token = token.clone();
            match tokio::task::spawn_blocking(move || {
                let _permit = permit;
                search(&cfg, &args, &token)
            })
            .await
            {
                Ok(r) => r,
                Err(e) => Err(e.to_string()),
            }
        }
        _ => Err("action must be refresh, refresh_changed or search".into()),
    };
    match result {
        Ok(v) => {
            let mut r = ToolResult::text(serde_json::to_string(&v).unwrap());
            enforce_tool_result_budget(&mut r, tool_output_token_budget(config));
            r
        }
        Err(e) => ToolResult::error(e),
    }
}
#[async_trait]
impl Tool for SymbolIndex {
    fn name(&self) -> &'static str {
        "symbol_index"
    }
    fn description(&self) -> String {
        "Persist document-symbol snapshots using enabled language servers for selected files. Refresh up to 16 files per call; refresh_changed detects and refreshes changed indexed sources. Search names across up to 128 indexed files, verifying candidate source hashes. New files and dependency/build changes require explicit refresh. No automatic edits or exhaustive call graph.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"action":{"enum":["refresh","refresh_changed","search"]},"paths":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"string"}},"query":{"type":"string"},"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":200}},"required":["action"],"additionalProperties":false})
    }
    async fn call(&self, args: Value, config: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, config, CancellationToken::new()).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        config: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, config, ctx.cancellation.child_token()).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parsed_cache_revalidates_exact_bytes_replacement_and_deletion() {
        let root=tempfile::tempdir().unwrap();
        let path=root.path().join("symbols.json");
        let other=root.path().join("other.json");
        let cache:SearchCache=std::sync::Mutex::new(None);
        let body=|name:&str|serde_json::to_vec(&json!({"files":{"a.c":{"sha256":"fixture","truncated":false,"symbols":[{"name":name,"kind":1,"line":1,"column":1,"container":""}]}}})).unwrap();
        let a=body("Alpha");let b=body("Bravo");assert_eq!(a.len(),b.len());
        std::fs::write(&path,&a).unwrap();
        let first=load_search_snapshot(&path,&cache).unwrap();
        let same=load_search_snapshot(&path,&cache).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first,&same));
        assert_eq!(&*same.lower_names[0][0],"alpha");
        // Same-size atomic replacement must invalidate even if timestamps are reused.
        let mut tmp=tempfile::NamedTempFile::new_in(root.path()).unwrap();tmp.write_all(&b).unwrap();tmp.persist(&path).unwrap();
        let changed=load_search_snapshot(&path,&cache).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first,&changed));assert_eq!(&*changed.lower_names[0][0],"bravo");
        assert_eq!(&*first.lower_names[0][0],"alpha");
        std::fs::write(&other,&b).unwrap();let other_snapshot=load_search_snapshot(&other,&cache).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&changed,&other_snapshot));assert_eq!(cache.lock().unwrap().as_ref().unwrap().0,other);
        let current=load_search_snapshot(&path,&cache).unwrap();assert_eq!(&*current.lower_names[0][0],"bravo");
        std::fs::write(&path,vec![b'!';b.len()]).unwrap();assert!(load_search_snapshot(&path,&cache).is_err());assert!(cache.lock().unwrap().is_none());
        std::fs::write(&path,&a).unwrap();load_search_snapshot(&path,&cache).unwrap();
        std::fs::remove_file(&path).unwrap();assert!(load_search_snapshot(&path,&cache).unwrap().index.files.is_empty());assert!(cache.lock().unwrap().is_none());
        #[cfg(unix)]
        {std::os::unix::fs::symlink(&other,&path).unwrap();assert!(load_search_snapshot(&path,&cache).is_err());}
    }
    #[test]
    fn cached_symbol_search_preserves_unicode_pagination_and_source_validation() {
        let root=tempfile::tempdir().unwrap();let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
        std::fs::write(root.path().join("a.c"),"int a;").unwrap();let(name,sha256)=source(&cfg,"a.c").unwrap();
        let names=["EngineÉΣ","ENGINEÉΣx","İstanbul","Foo","FOO","foo","","é中🦀","Σ","ΑΣ","AΣA"];
        let symbols=names.iter().enumerate().map(|(i,n)|Symbol{name:(*n).into(),kind:1,line:i as u64+1,column:1,container:String::new()}).collect();
        merge(&state_path(&cfg).unwrap(),BTreeMap::from([(name,FileEntry{sha256,symbols,truncated:true})])).unwrap();
        let token=CancellationToken::new();
        for q in ["", "engineéς", "σ", "ς", "İ", "i\u{307}","FOO","é中","🦀","absent"] {
            let lower=q.to_lowercase();let expected=names.iter().filter(|n|n.to_lowercase().contains(&lower)).copied().collect::<Vec<_>>();
            for offset in [0,1,3,99] {
                let v=search(&cfg,&json!({"query":q,"offset":offset,"limit":2}),&token).unwrap();
                let actual=v["matches"].as_array().unwrap().iter().map(|m|m["symbol"]["name"].as_str().unwrap()).collect::<Vec<_>>();
                assert_eq!(actual,expected.iter().skip(offset).take(2).copied().collect::<Vec<_>>());
                assert_eq!(v["total_current_matches"],expected.len());
                assert_eq!(v["truncated_files"],json!(["a.c"]));
            }
        }
        std::fs::write(root.path().join("a.c"),"int b;").unwrap();let v=search(&cfg,&json!({"query":"FOO"}),&token).unwrap();
        assert_eq!(v["total_current_matches"],0);assert_eq!(v["stale_candidate_files"],json!(["a.c"]));
        token.cancel();assert!(search(&cfg,&json!({"query":"FOO"}),&token).is_err());
    }
    #[test]
    fn snapshot_persists_and_rejects_changed_files() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir = Some(root.path().join("state").to_string_lossy().into_owned());
        std::fs::write(root.path().join("a.c"), "int hello;").unwrap();
        let (name, hash) = source(&cfg, "a.c").unwrap();
        let symbols = vec![Symbol {
            name: "hello".into(),
            kind: 13,
            line: 1,
            column: 5,
            container: "".into(),
        }];
        let entry = FileEntry {
            sha256: hash,
            symbols,
            truncated: false,
        };
        let path = state_path(&cfg).unwrap();
        assert_eq!(merge(&path, BTreeMap::from([(name, entry)])).unwrap(), 1);
        let token = CancellationToken::new();
        let v = search(&cfg, &json!({"query":"hello"}), &token).unwrap();
        assert_eq!(v["total_current_matches"], 1);
        std::fs::write(root.path().join("a.c"), "int other;").unwrap();
        let v = search(&cfg, &json!({"query":"hello"}), &token).unwrap();
        assert_eq!(v["total_current_matches"], 0);
        assert_eq!(v["stale_candidate_files"][0], "a.c");
    }
    #[tokio::test]
    #[ignore = "requires installed clangd"]
    async fn real_symbol_refresh_and_search() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir = Some(root.path().join("state").to_string_lossy().into_owned());
        cfg.allowed_commands.push("clangd".into());
        std::fs::write(
            root.path().join("a.c"),
            "int sample_function(void) { return 1; }\n",
        )
        .unwrap();
        let token = CancellationToken::new();
        let value = refresh(&cfg, &json!({"paths":["a.c"]}), &token)
            .await
            .unwrap();
        assert_eq!(value["indexed_files"], 1, "{value}");
        let v = search(&cfg, &json!({"query":"sample_function"}), &token).unwrap();
        assert_eq!(v["total_current_matches"], 1, "{v}");
        std::fs::write(
            root.path().join("a.c"),
            "int changed_function(void) { return 2; }\n",
        )
        .unwrap();
        let result = run(
            json!({"action":"refresh_changed"}),
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.joined_text());
        let v = search(&cfg, &json!({"query":"changed_function"}), &token).unwrap();
        assert_eq!(v["total_current_matches"], 1, "{v}");
    }
}
