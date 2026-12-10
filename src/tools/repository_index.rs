//! Private, opt-in SQLite source index. Cached results are candidates, never
//! proof of current repository contents. Revalidate hashes on every hit.
use crate::{
    exec_sessions::SessionState,
    output_budget::{approx_bytes_for_tokens, tool_output_token_budget},
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio_util::sync::CancellationToken;
pub struct RepositoryIndex;
type R<T> = Result<T, String>;
const MAX_SOURCE: usize = 512 * 1024;
const MAX_FILES: usize = 20000;
// Keep a very small idle pool. Every checkout still validates the private
// directory, file identity, page quota and SQLite settings. Windows retains
// the original open/close behavior until replacement semantics are tested.
#[cfg(unix)]
#[derive(Clone, PartialEq, Eq)]
struct DbKey {
    path: std::path::PathBuf,
    device: u64,
    inode: u64,
}
#[cfg(unix)]
impl DbKey {
    fn current(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).ok()?;
        meta.is_file().then(|| Self {
            path: path.to_path_buf(),
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
}
#[cfg(unix)]
type IdleConnections = std::collections::VecDeque<(DbKey, Connection, i64)>;
#[cfg(unix)]
static IDLE_CONNECTIONS: std::sync::OnceLock<std::sync::Mutex<IdleConnections>> =
    std::sync::OnceLock::new();
#[cfg(unix)]
fn idle_connections() -> &'static std::sync::Mutex<IdleConnections> {
    IDLE_CONNECTIONS.get_or_init(|| std::sync::Mutex::new(IdleConnections::new()))
}
struct IndexConnection {
    conn: Option<Connection>,
    #[cfg(unix)]
    key: Option<DbKey>,
    #[cfg(unix)]
    initialized_schema: i64,
    #[cfg(unix)]
    pool: &'static std::sync::Mutex<IdleConnections>,
}
impl std::ops::Deref for IndexConnection {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("leased connection")
    }
}
impl std::ops::DerefMut for IndexConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("leased connection")
    }
}
#[cfg(unix)]
impl Drop for IndexConnection {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let Some(conn) = self.conn.take() else {
            return;
        };
        if !conn.is_autocommit() || DbKey::current(&key.path).as_ref() != Some(&key) {
            return;
        }
        let mut idle = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        idle.retain(|(k, _, _)| k.path != key.path);
        idle.push_front((key, conn, self.initialized_schema));
        idle.truncate(2);
    }
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn digest(bytes: &[u8]) -> String {
    crate::util::sha256_hex(bytes)
}

// Explicitly enrolled, workspace-private immutable snapshots. Store only
// bounded blobs; the existing SQLite page quota is the outer hard limit.
const SNAPSHOT_MAX: usize = 1024 * 1024;
const SNAPSHOT_COUNT: u32 = 16;
fn snapshots_enabled(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='context_blobs_v1')",[],|r|r.get(0)).map_err(err)
}
// One validated database lease and one transaction per explicit context call.
// The caller only reports successful storage after commit; dropping the
// transaction rolls back partial writes on cancellation or database failure.
pub(super) struct SnapshotStore(IndexConnection);
pub(super) struct SnapshotTransaction<'a>(rusqlite::Transaction<'a>);
impl SnapshotStore {
    pub(super) fn open(cfg: &AppConfig) -> R<Self> { db(cfg).map(Self) }
    /// A verified, unchanged request does not need a writer reservation.
    /// Use a consistent read transaction; compare full bytes, not just keys.
    pub(super) fn all_present<'a>(&mut self, records: impl Iterator<Item=(&'a str, &'a [u8])>, token: &CancellationToken) -> R<bool> {
        let tx = self.0.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred).map_err(err)?;
        if !snapshots_enabled(&tx)? { return Ok(false); }
        {
            let mut stmt = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM context_blobs_v1 WHERE sha=?1 AND body=?2)").map_err(err)?;
            for (sha,body) in records {
                if token.is_cancelled() || body.len() > SNAPSHOT_MAX { return Ok(false); }
                let same: bool = stmt.query_row(params![sha,body], |r| r.get(0)).map_err(err)?;
                if !same { return Ok(false); }
            }
        }
        if token.is_cancelled() { return Ok(false); }
        tx.commit().map_err(err)?;
        Ok(true)
    }
    pub(super) fn begin(&mut self) -> R<SnapshotTransaction<'_>> {
        let tx = self.0.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS context_blobs_v1(id INTEGER PRIMARY KEY,sha TEXT NOT NULL UNIQUE,body BLOB NOT NULL)").map_err(err)?;
        Ok(SnapshotTransaction(tx))
    }
}
impl SnapshotTransaction<'_> {
    pub(super) fn get(&self, sha: &str) -> R<Option<Vec<u8>>> {
        if sha.len()!=64 || !sha.bytes().all(|b|b.is_ascii_hexdigit()){return Ok(None);}
        let bytes:Option<Vec<u8>>=self.0.prepare_cached("SELECT body FROM context_blobs_v1 WHERE sha=?1 AND length(body)<=?2").map_err(err)?
            .query_row(params![sha,SNAPSHOT_MAX],|r|r.get(0)).optional().map_err(err)?;
        Ok(bytes.filter(|body|digest(body)==sha))
    }
    pub(super) fn put(&self, sha: &str, body: &[u8], token: &CancellationToken) -> R<bool> {
        if body.len()>SNAPSHOT_MAX || token.is_cancelled() || digest(body)!=sha{return Ok(false);}
        let same:bool=self.0.prepare_cached("SELECT EXISTS(SELECT 1 FROM context_blobs_v1 WHERE sha=?1 AND body=?2)").map_err(err)?
            .query_row(params![sha,body],|r|r.get(0)).map_err(err)?;
        if same{return Ok(true);}
        self.0.prepare_cached("DELETE FROM context_blobs_v1 WHERE sha=?1").map_err(err)?.execute([sha]).map_err(err)?;
        self.0.prepare_cached("DELETE FROM context_blobs_v1 WHERE id IN (SELECT id FROM context_blobs_v1 ORDER BY id DESC LIMIT -1 OFFSET ?1)").map_err(err)?.execute([SNAPSHOT_COUNT-1]).map_err(err)?;
        self.0.prepare_cached("INSERT INTO context_blobs_v1(sha,body) VALUES(?1,?2)").map_err(err)?.execute(params![sha,body]).map_err(err)?;
        Ok(true)
    }
    pub(super) fn commit(self, token: &CancellationToken) -> R<()> {
        if token.is_cancelled(){return Err("Snapshot synchronization cancelled".into());}
        self.0.commit().map_err(err)
    }
}

#[cfg(test)]
#[test]
fn snapshot_read_fast_path_coexists_with_reserved_writer_and_checks_bytes() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let mut cfg = crate::config::default_config(root.path().to_path_buf());
    cfg.memory.dir = Some(state.path().to_string_lossy().into_owned());
    cfg.performance.repository_index = true;
    let token = CancellationToken::new();
    let sha = digest(b"original");
    let mut writer = SnapshotStore::open(&cfg).unwrap();
    {
        let tx = writer.begin().unwrap();
        assert!(tx.put(&sha, b"original", &token).unwrap());
        tx.commit(&token).unwrap();
    }
    let mut reader = SnapshotStore::open(&cfg).unwrap();
    let tx = writer.begin().unwrap();
    // A concurrent reserved writer does not prevent a committed read.
    assert!(reader.all_present(std::iter::once((sha.as_str(), b"original".as_slice())), &token).unwrap());
    assert!(!reader.all_present(std::iter::once((sha.as_str(), b"tampered".as_slice())), &token).unwrap());
    drop(tx);
    let tx = writer.begin().unwrap();
    tx.0.execute("UPDATE context_blobs_v1 SET body=?1 WHERE sha=?2",params![b"tampered".as_slice(),&sha]).unwrap();
    tx.commit(&token).unwrap();
    assert!(!reader.all_present(std::iter::once((sha.as_str(), b"original".as_slice())), &token).unwrap());
    let tx = reader.begin().unwrap();
    assert!(tx.put(&sha,b"original",&token).unwrap());
    tx.commit(&token).unwrap();
    assert!(reader.all_present(std::iter::once((sha.as_str(), b"original".as_slice())), &token).unwrap());
    token.cancel();
    assert!(!reader.all_present(std::iter::once((sha.as_str(), b"original".as_slice())), &token).unwrap());
}

#[cfg(test)]
#[test]
fn snapshot_transaction_bounds_integrity_and_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let mut cfg = crate::config::default_config(root.path().to_path_buf());
    cfg.memory.dir = Some(state.path().to_string_lossy().into_owned());
    cfg.performance.repository_index = true;
    let token = CancellationToken::new();
    let mut store = SnapshotStore::open(&cfg).unwrap();
    {
        let tx = store.begin().unwrap();
        assert!(!tx.put(&digest(b"different"), b"x", &token).unwrap());
        let oversize = vec![b'x'; SNAPSHOT_MAX+1];
        assert!(!tx.put(&digest(&oversize), &oversize, &token).unwrap());
        for i in 0..=SNAPSHOT_COUNT {
            let body = i.to_le_bytes();
            assert!(tx.put(&digest(&body), &body, &token).unwrap());
        }
        tx.commit(&token).unwrap();
    }
    {
        let tx = store.begin().unwrap();
        assert!(tx.get(&digest(&0u32.to_le_bytes())).unwrap().is_none());
        let newest = SNAPSHOT_COUNT.to_le_bytes();
        assert_eq!(tx.get(&digest(&newest)).unwrap().as_deref(), Some(newest.as_slice()));
        assert!(tx.put(&digest(b"cancelled"), b"cancelled", &token).unwrap());
        token.cancel();
        assert!(tx.commit(&token).is_err());
    }
    let tx = store.begin().unwrap();
    assert!(tx.get(&digest(b"cancelled")).unwrap().is_none());
    assert!(tx.get(&digest(&1u32.to_le_bytes())).unwrap().is_some());
}

const BINARY_CACHE_RECORD_BYTES: usize = 512 * 1024;
const BINARY_CACHE_RECORDS: u32 = 16;
#[derive(Clone,Copy)]
enum MetadataCache { Binary, Log }
impl MetadataCache {
    fn table(self)->&'static str{match self{Self::Binary=>"binary_analysis_v1",Self::Log=>"log_analysis_v1"}}
    fn enabled(self,conn:&Connection)->R<bool>{
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)").map_err(err)?
            .query_row([self.table()],|r|r.get(0)).map_err(err)
    }
    fn count(self,conn:&Connection)->R<u64>{
        if !self.enabled(conn)?{return Ok(0);}
        conn.query_row(&format!("SELECT count(*) FROM {}",self.table()),[],|r|r.get(0)).map_err(err)
    }
    fn clear(self,conn:&mut Connection,token:&CancellationToken)->R<usize>{
        if token.is_cancelled(){return Err("Cache removal cancelled".into());}
        if !self.enabled(conn)?{return Ok(0);}
        let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
        let count=tx.execute(&format!("DELETE FROM {}",self.table()),[]).map_err(err)?;
        if token.is_cancelled(){return Err("Cache removal cancelled".into());}
        tx.commit().map_err(err)?;
        Ok(count)
    }
}

/// Workspace-private, versioned metadata only. A lookup always follows a
/// fresh read and hash of the caller's authorized binary.
pub(super) fn binary_cache_get(cfg: &AppConfig, key: &str) -> R<Option<Value>> {
    metadata_cache_get(MetadataCache::Binary,cfg,key)
}
pub(super) fn log_cache_get(cfg: &AppConfig,key:&str)->R<Option<Value>>{
    metadata_cache_get(MetadataCache::Log,cfg,key)
}
fn metadata_cache_get(cache:MetadataCache,cfg:&AppConfig,key:&str)->R<Option<Value>>{
    let conn = db(cfg)?;
    if !cache.enabled(&conn)? {return Ok(None);}
    let entry: Option<(String,String)> = conn.prepare_cached(&format!("SELECT payload,checksum FROM {} WHERE cache_key=?1 AND length(CAST(payload AS BLOB))<=?2",cache.table())).map_err(err)?
        .query_row(params![key,BINARY_CACHE_RECORD_BYTES],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
    Ok(entry.and_then(|(payload,checksum)| {
        if digest(payload.as_bytes())!=checksum {return None;}
        serde_json::from_str(&payload).ok()
    }))
}

pub(super) fn binary_cache_put(cfg: &AppConfig, key: &str, value: &Value, token: &CancellationToken) -> R<bool> {
    metadata_cache_put(MetadataCache::Binary,cfg,key,value,token)
}
pub(super) fn log_cache_put(cfg:&AppConfig,key:&str,value:&Value,token:&CancellationToken)->R<bool>{
    metadata_cache_put(MetadataCache::Log,cfg,key,value,token)
}
fn metadata_cache_put(cache:MetadataCache,cfg:&AppConfig,key:&str,value:&Value,token:&CancellationToken)->R<bool>{
    let payload=value.to_string();
    if payload.len()>BINARY_CACHE_RECORD_BYTES || token.is_cancelled(){return Ok(false);}
    let mut conn=db(cfg)?;
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
    let table=cache.table();
    tx.execute_batch(&format!("CREATE TABLE IF NOT EXISTS {table}(id INTEGER PRIMARY KEY,cache_key TEXT UNIQUE NOT NULL,payload TEXT NOT NULL,checksum TEXT NOT NULL);")).map_err(err)?;
    // Evict only our own disposable cached metadata, within the existing DB quota.
    tx.execute(&format!("DELETE FROM {table} WHERE cache_key=?1"),[key]).map_err(err)?;
    tx.execute(&format!("DELETE FROM {table} WHERE id IN (SELECT id FROM {table} ORDER BY id DESC LIMIT -1 OFFSET ?1)"),[BINARY_CACHE_RECORDS-1]).map_err(err)?;
    tx.execute(&format!("INSERT INTO {table}(cache_key,payload,checksum) VALUES(?1,?2,?3)"),params![key,payload,digest(payload.as_bytes())]).map_err(err)?;
    if token.is_cancelled(){return Ok(false);}
    tx.commit().map_err(err)?;
    Ok(true)
}
fn substring_enabled(conn: &Connection) -> R<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='source_tri_meta')")
        .map_err(err)?.query_row([], |r| r.get(0)).map_err(err)
}

// Contentless positional trigrams avoid duplicating the source body. The
// enrollment hash is separate so old binaries modifying the original index
// cannot make outdated postings appear current.
fn put_substring(tx: &rusqlite::Transaction<'_>, id: i64, sha: &str, body: &str) -> R<()> {
    tx.prepare_cached("DELETE FROM source_tri WHERE rowid=?1")
        .map_err(err)?.execute([id]).map_err(err)?;
    tx.prepare_cached("INSERT INTO source_tri(rowid,body) VALUES(?1,?2)")
        .map_err(err)?.execute(params![id,body]).map_err(err)?;
    tx.prepare_cached("INSERT INTO source_tri_meta(file_id,sha) VALUES(?1,?2) ON CONFLICT(file_id) DO UPDATE SET sha=excluded.sha")
        .map_err(err)?.execute(params![id,sha]).map_err(err)?;
    Ok(())
}

fn enroll_substrings(conn: &mut Connection, cfg: &AppConfig, args: &Value, token: &CancellationToken) -> R<Value> {
    let paths = args["paths"].as_array().filter(|p| !p.is_empty() && p.len()<=128)
        .ok_or("Specify 1..128 explicitly indexed paths")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
    tx.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS source_tri USING fts5(body,tokenize='trigram case_sensitive 1',content='',contentless_delete=1);
        CREATE TABLE IF NOT EXISTS source_tri_meta(file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,sha TEXT NOT NULL);").map_err(err)?;
    let mut indexed = 0;
    for path in paths {
        if token.is_cancelled() { return Err("Substring enrollment cancelled; transaction rolled back".into()); }
        let path = path.as_str().filter(|p|p.len()<=1024).ok_or("Invalid indexed path")?;
        let (rel, sha, body) = source(cfg,path)?;
        if rel != path { return Err("Use the exact indexed relative path".into()); }
        let id: i64 = tx.prepare_cached("SELECT id FROM files WHERE path=?1 AND sha=?2")
            .map_err(err)?.query_row(params![path,sha], |r|r.get(0))
            .optional().map_err(err)?.ok_or("Refresh source before enrolling substrings")?;
        put_substring(&tx,id,&sha,&body)?;
        indexed += 1;
    }
    if token.is_cancelled() { return Err("Substring enrollment cancelled; transaction rolled back".into()); }
    tx.commit().map_err(err)?;
    Ok(json!({"indexed":indexed,"scope":"Explicitly enrolled current source files; partial index."}))
}

fn substring_query(conn: &Connection, cfg: &AppConfig, args: &Value, token: &CancellationToken) -> R<Value> {
    let q = args["query"].as_str().filter(|s|s.len()<=256 && s.chars().count()>=3 && !s.contains('\0'))
        .ok_or("Substring query must contain at least 3 Unicode characters, at most 256 bytes, and no NUL")?;
    if !substring_enabled(conn)? { return Err("Enroll indexed paths using index_substrings first".into()); }
    let term = format!("\"{}\"",q.replace('"',"\"\""));
    let limit = args["limit"].as_u64().unwrap_or(30).clamp(1,100) as usize;
    let offset = args["offset"].as_u64().unwrap_or(0).min(MAX_FILES as u64);
    let mut stmt = conn.prepare_cached("SELECT f.path,f.sha FROM source_tri JOIN source_tri_meta m ON m.file_id=source_tri.rowid JOIN files f ON f.id=m.file_id AND f.sha=m.sha WHERE source_tri MATCH ?1 ORDER BY f.path LIMIT ?2 OFFSET ?3").map_err(err)?;
    let mut rows = stmt.query(params![term,limit,offset]).map_err(err)?;
    let mut hits = Vec::new();
    let mut stale = Vec::new();
    let mut scanned = 0;
    while let Some(row) = rows.next().map_err(err)? {
        if token.is_cancelled() { return Err("Substring query cancelled".into()); }
        scanned += 1;
        let path: String = row.get(0).map_err(err)?;
        let sha: String = row.get(1).map_err(err)?;
        if let Ok((rel,current,body)) = source(cfg,&path)
            && rel == path && current == sha
            && let Some(start) = body.find(q) {
            let line = memchr::memchr_iter(b'\n',&body.as_bytes()[..start]).count()+1;
            let preview: String = body[start..].chars().take(512).collect();
            hits.push(json!({"path":path,"sha256":sha,"text":preview,"line":line}));
        } else {
            stale.push(path);
        }
    }
    if token.is_cancelled() { return Err("Substring query cancelled".into()); }
    Ok(json!({"hits":hits,"stale_candidates":stale,"next_offset":if scanned==limit{Some(offset+scanned as u64)}else{None},"scope":"Selected enrolled source only; case-sensitive exact substring; live hash-verified hits, not exhaustive grep. Refresh changed files and enroll new paths."}))
}

// The stored include targets are lexical, not compiler-resolved. Report
// conservative reverse-edge hints only. Never use this to skip build steps.
fn affected_sources(conn: &Connection, cfg: &AppConfig, args: &Value, token: &CancellationToken) -> R<Value> {
    use std::collections::{BTreeSet,VecDeque};
    use std::path::Component;
    let paths = args["paths"].as_array().filter(|p|!p.is_empty() && p.len()<=128)
        .ok_or("Specify 1..128 changed relative paths")?;
    let limit = args["limit"].as_u64().unwrap_or(30).clamp(1,100) as usize;
    let mut seeds = BTreeSet::new();
    for value in paths {
        let name = value.as_str().filter(|p|!p.is_empty() && p.len()<=1024 && !p.contains('\0'))
            .ok_or("Invalid changed path")?;
        let path=Path::new(name);
        if !path.components().all(|c|matches!(c,Component::Normal(_))) || path.file_name().is_none() {
            return Err("Changed paths must be project-relative without parent traversal".into());
        }
        seeds.insert(name.to_owned());
    }
    let mut seen = seeds.clone();
    let mut queue: VecDeque<_> = seeds.iter().cloned().collect();
    let mut affected = BTreeSet::new();
    let mut stale = BTreeSet::new();
    let mut limited = false;
    let mut checked = 0usize;
    let mut stmt = conn.prepare_cached("SELECT DISTINCT f.path,f.sha FROM deps d JOIN files f ON f.id=d.file_id WHERE d.target IN (?1,?2) ORDER BY f.path LIMIT 101").map_err(err)?;
    'walk: while let Some(target) = queue.pop_front() {
        if token.is_cancelled() { return Err("Dependency impact query cancelled".into()); }
        let basename=Path::new(&target).file_name().and_then(|s|s.to_str()).unwrap_or(&target);
        let mut rows=stmt.query(params![target,basename]).map_err(err)?;
        let mut page=0;
        while let Some(row)=rows.next().map_err(err)? {
            if token.is_cancelled() { return Err("Dependency impact query cancelled".into()); }
            page+=1;
            if page>100 { limited=true; break; }
            let path:String=row.get(0).map_err(err)?;
            let sha:String=row.get(1).map_err(err)?;
            if !seen.insert(path.clone()) { continue; }
            if checked>=256 { limited=true; break 'walk; }
            checked+=1;
            if source(cfg,&path).is_ok_and(|(rel,current,_)|rel==path && current==sha) {
                affected.insert(path.clone());
                queue.push_back(path);
                if affected.len()>=limit { limited=true; break 'walk; }
            } else {
                stale.insert(path);
            }
        }
    }
    if token.is_cancelled() { return Err("Dependency impact query cancelled".into()); }
    Ok(json!({"changed":seeds,"affected":affected,"stale_candidates":stale,"limited":limited,"complete":false,
        "scope":"Transitive lexical include/import candidates among selected indexed files; matches raw path and basename, not compiler-resolved dependencies. Never use to omit release builds or tests."}))
}

fn compiler_deps_enabled(conn:&Connection)->R<bool>{
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='compiler_manifest_v1')").map_err(err)?
        .query_row([],|r|r.get(0)).map_err(err)
}

fn import_compiler_deps(conn:&mut Connection,cfg:&AppConfig,args:&Value,token:&CancellationToken)->R<Value>{
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
    let result=import_compiler_deps_inner(&tx,cfg,args,token)?;
    if token.is_cancelled(){return Err("Dependency import cancelled".into());}
    tx.commit().map_err(err)?;
    Ok(result)
}
fn import_compiler_deps_batch(conn:&mut Connection,cfg:&AppConfig,args:&Value,token:&CancellationToken,workers:usize)->R<Value>{
    let records=args["manifests"].as_array().filter(|v|!v.is_empty()&&v.len()<=16).ok_or("Specify 1..16 manifests")?;
    let mut paths=std::collections::HashSet::new();
    for record in records{
        let path=record["path"].as_str().ok_or("Manifest requires path")?;
        if !paths.insert(path){return Err("Duplicate translation unit in batch".into());}
    }
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
    let mut results=Vec::with_capacity(records.len());
    let workers=workers.clamp(1,4).min(records.len());
    let mut lease=super::search_workers::Pool::global().lease();
    let parallel=workers>1 && lease.ensure(workers).is_ok();
    if parallel {
        // Resolve distinct manifests concurrently, without sharing a path
        // cache. Only the owning thread can access the SQLite transaction.
        // Bound staged data to one wave and commit in input order.
        for chunk in records.chunks(workers) {
            if token.is_cancelled(){return Err("Dependency import cancelled".into());}
            let tasks:Vec<_>=chunk.iter().enumerate().map(|(i,record)|{
                let cfg=cfg.clone();let record=record.clone();let token=token.clone();
                lease.submit(i,move || prepare_compiler_import(&cfg,&record,&token))
            }).collect();
            for task in tasks {results.push(store_compiler_import(&tx,task.wait()?,token)?);}
        }
    } else {
        for record in records {results.push(import_compiler_deps_inner(&tx,cfg,record,token)?);}
    }
    if token.is_cancelled(){return Err("Dependency import cancelled".into());}
    tx.commit().map_err(err)?;
    Ok(json!({"imported":results.len(),"manifests":results,"scope":"Atomic explicit import. Recorded compiler graph is advisory."}))
}
fn import_compiler_deps_inner(tx:&rusqlite::Transaction<'_>,cfg:&AppConfig,args:&Value,token:&CancellationToken)->R<Value>{
    store_compiler_import(tx,prepare_compiler_import(cfg,args,token)?,token)
}
struct PreparedCompilerImport {
    relative:String,
    sha:String,
    manifest:String,
    manifest_sha:String,
    dependencies:std::collections::BTreeSet<String>,
    outside:usize,
}
fn prepare_compiler_import(cfg:&AppConfig,args:&Value,token:&CancellationToken)->R<PreparedCompilerImport>{
    let path=args["path"].as_str().ok_or("Specify indexed translation-unit path")?;
    let depfile=args["depfile"].as_str().ok_or("Specify compiler-generated depfile")?;
    let workdir=args["workdir"].as_str().ok_or("Specify compiler working directory (empty for project root)")?;
    if token.is_cancelled(){return Err("Dependency import cancelled".into());}
    let (relative,sha,_)=source(cfg,path)?;
    if relative!=path{return Err("Use the exact indexed translation-unit path".into());}
    let (manifest,bytes)=super::depfile::snapshot(cfg,depfile)?;
    let manifest_sha=digest(&bytes);
    let (mut dependencies,outside)=super::depfile::dependencies(cfg,workdir,&bytes,token)?;
    if !dependencies.remove(path){return Err("Depfile does not list the specified translation unit".into());}
    Ok(PreparedCompilerImport{relative,sha,manifest,manifest_sha,dependencies,outside})
}
fn store_compiler_import(tx:&rusqlite::Transaction<'_>,prepared:PreparedCompilerImport,token:&CancellationToken)->R<Value>{
    if token.is_cancelled(){return Err("Dependency import cancelled".into());}
    let PreparedCompilerImport{relative,sha,manifest,manifest_sha,dependencies,outside}=prepared;
    let path=&relative;
    let id:i64=tx.prepare_cached("SELECT id FROM files WHERE path=?1 AND sha=?2").map_err(err)?
        .query_row(params![path,sha],|r|r.get(0)).optional().map_err(err)?
        .ok_or("Refresh translation unit before importing compiler dependencies")?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS compiler_manifest_v1(file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,source_sha TEXT NOT NULL,depfile TEXT NOT NULL,depfile_sha TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS compiler_deps_v1(file_id INTEGER NOT NULL REFERENCES compiler_manifest_v1(file_id) ON DELETE CASCADE,target TEXT NOT NULL,PRIMARY KEY(file_id,target)) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS compiler_deps_target_v1 ON compiler_deps_v1(target);").map_err(err)?;
    // Preserve the parent row and unchanged edges. The source and manifest
    // have already been read and the prerequisites resolved anew above.
    tx.prepare_cached("INSERT INTO compiler_manifest_v1 VALUES(?1,?2,?3,?4) ON CONFLICT(file_id) DO UPDATE SET source_sha=excluded.source_sha,depfile=excluded.depfile,depfile_sha=excluded.depfile_sha WHERE source_sha<>excluded.source_sha OR depfile<>excluded.depfile OR depfile_sha<>excluded.depfile_sha").map_err(err)?
        .execute(params![id,sha,manifest,manifest_sha]).map_err(err)?;
    let mut previous = {
        let mut stmt=tx.prepare_cached("SELECT target FROM compiler_deps_v1 WHERE file_id=?1 ORDER BY target LIMIT 4097").map_err(err)?;
        let rows=stmt.query_map([id],|r|r.get::<_,String>(0)).map_err(err)?;
        rows.collect::<rusqlite::Result<std::collections::BTreeSet<_>>>().map_err(err)?
    };
    // Valid imported manifests have at most 4096 prerequisites. Repair an
    // oversized existing graph without retaining an unbounded set in RAM.
    if previous.len()>4096 {
        tx.prepare_cached("DELETE FROM compiler_deps_v1 WHERE file_id=?1").map_err(err)?.execute([id]).map_err(err)?;
        previous.clear();
    }
    {
        let mut stmt=tx.prepare_cached("DELETE FROM compiler_deps_v1 WHERE file_id=?1 AND target=?2").map_err(err)?;
        for dep in previous.difference(&dependencies){
            if token.is_cancelled(){return Err("Dependency import cancelled".into());}
            stmt.execute(params![id,dep]).map_err(err)?;
        }
    }
    {
        let mut stmt=tx.prepare_cached("INSERT INTO compiler_deps_v1 VALUES(?1,?2)").map_err(err)?;
        for dep in dependencies.difference(&previous){
            if token.is_cancelled(){return Err("Dependency import cancelled".into());}
            stmt.execute(params![id,dep]).map_err(err)?;
        }
    }
    if token.is_cancelled(){return Err("Dependency import cancelled".into());}
    Ok(json!({"path":relative,"depfile":manifest,"dependencies":dependencies.len(),"outside_or_missing":outside,
        "scope":"One explicit recorded Make-style compiler depfile per indexed translation unit; replaces prior record. No commands executed. Reimport after rebuilding; not a complete build graph."}))
}

fn compiler_affected(conn:&Connection,cfg:&AppConfig,args:&Value,token:&CancellationToken)->R<Value>{
    use std::collections::{BTreeSet,HashSet};
    use std::path::Component;
    let paths=args["paths"].as_array().filter(|p|!p.is_empty()&&p.len()<=128).ok_or("Specify 1..128 changed paths")?;
    let mut seeds=BTreeSet::new();
    for v in paths{
        let p=v.as_str().filter(|p|!p.is_empty()&&p.len()<=1024&&!p.contains('\0')).ok_or("Invalid changed path")?;
        if !Path::new(p).components().all(|c|matches!(c,Component::Normal(_))){return Err("Use project-relative canonical paths".into());}
        seeds.insert(p.to_owned());
    }
    let mut affected=BTreeSet::new();
    let mut stale=BTreeSet::new();
    let mut seen=HashSet::new();
    let mut limited=false;
    let limit=args["limit"].as_u64().unwrap_or(30).clamp(1,100) as usize;
    let imported:u64=if compiler_deps_enabled(conn)?{
        conn.query_row("SELECT count(*) FROM compiler_manifest_v1",[],|r|r.get(0)).map_err(err)?
    }else{0};
    if imported>0{
        let mut stmt=conn.prepare_cached("SELECT f.path,m.source_sha,m.depfile,m.depfile_sha FROM compiler_deps_v1 d JOIN compiler_manifest_v1 m ON d.file_id=m.file_id JOIN files f ON f.id=m.file_id WHERE d.target=?1 ORDER BY f.path LIMIT 257").map_err(err)?;
        'scan:for seed in &seeds{
            let mut rows=stmt.query([seed]).map_err(err)?;
            let mut page=0;
            while let Some(row)=rows.next().map_err(err)?{
                if token.is_cancelled(){return Err("Compiler impact query cancelled".into());}
                page+=1;
                if page>256{limited=true;break;}
                let path:String=row.get(0).map_err(err)?;
                if !seen.insert(path.clone()){continue;}
                if seen.len()>256{limited=true;break 'scan;}
                let sha:String=row.get(1).map_err(err)?;
                let manifest:String=row.get(2).map_err(err)?;
                let manifest_sha:String=row.get(3).map_err(err)?;
                if source(cfg,&path).is_ok_and(|(rel,current,_)|rel==path&&current==sha)
                    && super::depfile::snapshot(cfg,&manifest).is_ok_and(|(rel,bytes)|rel==manifest&&digest(&bytes)==manifest_sha){
                    affected.insert(path);
                    if affected.len()>=limit{limited=true;break 'scan;}
                }else{stale.insert(path);}
            }
        }
    }
    if token.is_cancelled(){return Err("Compiler impact query cancelled".into());}
    Ok(json!({"changed":seeds,"affected":affected,"stale_candidates":stale,"limited":limited,"complete":false,"imported_translation_units":imported,
        "scope":"Exact project-relative prerequisites from explicitly imported compiler depfiles. Source and manifest hashes are checked; no guarantee the manifest reflects current build flags or all translation units. Never use to omit release verification."}))
}
fn db(cfg: &AppConfig) -> R<IndexConnection> {
    db_with_pool(
        cfg,
        #[cfg(unix)]
        idle_connections(),
    )
}
fn db_with_pool(
    cfg: &AppConfig,
    #[cfg(unix)] pool: &'static std::sync::Mutex<IdleConnections>,
) -> R<IndexConnection> {
    if !cfg.performance.repository_index {
        return Err("Repository index disabled by configuration".into());
    }
    let root = cfg.work_dir.canonicalize().map_err(err)?;
    let base = crate::memory::memory_dir(cfg);
    std::fs::create_dir_all(&base).map_err(err)?;
    let dir = base.join(format!(
        "repo-index-v1-{}",
        &digest(root.as_os_str().as_encoded_bytes())[..24]
    ));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(err(e)),
    }
    let meta = std::fs::symlink_metadata(&dir).map_err(err)?;
    if !meta.is_dir() {
        return Err("Index directory must be a real directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err("Index directory must be private (0700)".into());
        }
    }
    let path = dir.join("index.sqlite3");
    if let Ok(m) = std::fs::symlink_metadata(&path) {
        if !m.is_file() {
            return Err("Index database is not a regular file".into());
        }
    }
    #[cfg(unix)]
    let key = DbKey::current(&path);
    #[cfg(unix)]
    let cached = {
        let mut idle = pool.lock().unwrap_or_else(|e| e.into_inner());
        idle.retain(|(k, _, _)| k.path != path || Some(k) == key.as_ref());
        idle.iter()
            .position(|(k, _, _)| Some(k) == key.as_ref())
            .and_then(|i| idle.remove(i).map(|(_, conn, schema)| (conn, schema)))
    };
    #[cfg(not(unix))]
    let cached: Option<(Connection, i64)> = None;
    let (conn, initialized_schema) = match cached {
        Some((conn, schema)) => (conn, Some(schema)),
        None => (Connection::open(&path).map_err(err)?, None),
    };
    conn.busy_timeout(Duration::from_secs(2)).map_err(err)?;
    conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA cache_size=-8192; PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;").map_err(err)?;
    let page: u32 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .map_err(err)?;
    let cap = (cfg.performance.repository_index_mib as u64 * 1024 * 1024 / page as u64)
        .min(u32::MAX as u64);
    conn.pragma_update(None, "max_page_count", cap)
        .map_err(err)?;
    let used: u64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .map_err(err)?;
    if used > cap {
        return Err("Existing repository index exceeds configured page quota".into());
    }
    // Opt-in only; SQLite mappings are unsafe against external truncation
    // or storage I/O faults. Keep Windows on ordinary buffered I/O.
    // Reapply even on a reused connection to honor configuration changes.
    #[cfg(unix)]
    {
        let mib = cfg
            .performance
            .repository_index_mmap_mib
            .min(cfg.performance.repository_index_mib)
            .min(64);
        conn.pragma_update(None, "mmap_size", u64::from(mib) * 1024 * 1024)
            .map_err(err)?;
    }
    // The SQLite schema cookie changes on DDL, including changes made by
    // another connection. Only skip redundant initialization on a reused
    // connection whose main schema has not changed. All directory, identity,
    // quota and security PRAGMA checks above remain mandatory per checkout.
    let schema: i64 = conn.query_row("PRAGMA main.schema_version", [], |r| r.get(0)).map_err(err)?;
    let initialized_schema = if initialized_schema != Some(schema) {
        let tx = conn.unchecked_transaction().map_err(err)?;
        // Fresh connections can also be readers: only perform DDL when
        // an expected schema object is absent. Read the cookie in this
        // transaction so another writer cannot invalidate the observation.
        let present: i64 = tx.query_row("SELECT count(*) FROM main.sqlite_schema WHERE (type='table' AND name IN ('files','source_fts','deps','symbols')) OR (type='index' AND name IN ('deps_target','symbols_name'))", [], |r|r.get(0)).map_err(err)?;
        if present != 6 {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS files(id INTEGER PRIMARY KEY,path TEXT UNIQUE NOT NULL,sha TEXT NOT NULL,bytes INTEGER NOT NULL);
      CREATE VIRTUAL TABLE IF NOT EXISTS source_fts USING fts5(body,tokenize='unicode61');
      CREATE TABLE IF NOT EXISTS deps(file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,target TEXT NOT NULL,line INTEGER NOT NULL);
      CREATE INDEX IF NOT EXISTS deps_target ON deps(target);
      CREATE TABLE IF NOT EXISTS symbols(file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,name TEXT NOT NULL,line INTEGER NOT NULL,column INTEGER NOT NULL);
      CREATE INDEX IF NOT EXISTS symbols_name ON symbols(name);").map_err(err)?;
        }
        let current = tx.query_row("PRAGMA main.schema_version", [], |r| r.get::<_, i64>(0)).map_err(err)?;
        tx.commit().map_err(err)?;
        current
    } else { schema };
    #[cfg(not(unix))]
    let _ = initialized_schema;
    #[cfg(unix)]
    if key.is_some() && DbKey::current(&path) != key {
        return Err("Index database changed during checkout; retry".into());
    }
    Ok(IndexConnection {
        conn: Some(conn),
        #[cfg(unix)]
        key,
        #[cfg(unix)]
        initialized_schema,
        #[cfg(unix)]
        pool,
    })
}
fn source(cfg: &AppConfig, name: &str) -> R<(String, String, String)> {
    let root = cfg.work_dir.canonicalize().map_err(err)?;
    let path = resolve_safe_path(name, &cfg.work_dir, false)?;
    if std::fs::symlink_metadata(&path)
        .map_err(err)?
        .file_type()
        .is_symlink()
    {
        return Err("Symlink source not indexed".into());
    }
    let canonical = path.canonicalize().map_err(err)?;
    let rel = canonical
        .strip_prefix(&root)
        .map_err(err)?
        .to_str()
        .ok_or("Non-UTF8 path")?;
    #[cfg(windows)]
    let rel = rel.replace('\\', "/");
    #[cfg(not(windows))]
    let rel = rel.to_owned();
    if rel.len() > 1024
        || Path::new(&rel)
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    {
        return Err("Hidden or oversized source path excluded".into());
    }
    if !canonical
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| {
            matches!(
                s,
                "c" | "h"
                    | "cpp"
                    | "cc"
                    | "cxx"
                    | "hpp"
                    | "hh"
                    | "m"
                    | "mm"
                    | "rs"
                    | "swift"
                    | "py"
                    | "js"
                    | "ts"
                    | "tsx"
                    | "jsx"
                    | "java"
                    | "sh"
                    | "cmake"
                    | "md"
                    | "txt"
            )
        })
        && canonical.file_name().and_then(|s| s.to_str()) != Some("Makefile")
    {
        return Err("Unsupported source extension".into());
    }
    let matcher = crate::ignore_rules::build_ignore(cfg);
    if matcher.is_ignored(&canonical, false) {
        return Err("Ignored source file".into());
    }
    // Also apply ignore rules to all ancestors, including ignored directories.
    for p in canonical.ancestors().skip(1).take_while(|p| *p != root) {
        if matcher.is_ignored(p, true) {
            return Err("Ignored source directory".into());
        }
    }
    if std::fs::metadata(&canonical).map_err(err)?.len() > MAX_SOURCE as u64 {
        return Err("Source exceeds 512 KiB index limit".into());
    }
    let bytes = super::project_context::read(cfg, &rel)?;
    if bytes.len() > MAX_SOURCE || bytes.contains(&0) {
        return Err("Binary or oversized source".into());
    }
    let sha = digest(&bytes);
    Ok((rel, sha, String::from_utf8(bytes).map_err(err)?))
}

// Optional acceleration for existing v1 databases. Keep migration separate
// from source transactions so SQLITE_FULL cannot roll back their work.
// Read-only calls never require this migration or a writer reservation.
fn ensure_owner_indexes(conn: &mut Connection) -> R<()> {
    let present: i64 = conn.prepare_cached("SELECT count(*) FROM main.sqlite_schema WHERE type='index' AND name IN ('deps_owner_v1','symbols_owner_v1')")
        .map_err(err)?.query_row([], |r| r.get(0)).map_err(err)?;
    if present == 2 { return Ok(()); }
    // Avoid an optional migration in an already nearly full database.
    let pages: u64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).map_err(err)?;
    let max: u64 = conn.query_row("PRAGMA max_page_count", [], |r| r.get(0)).map_err(err)?;
    if pages > max / 2 { return Ok(()); }
    let result = (|| -> rusqlite::Result<()> {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE INDEX IF NOT EXISTS deps_owner_v1 ON deps(file_id); CREATE INDEX IF NOT EXISTS symbols_owner_v1 ON symbols(file_id);")?;
        tx.commit()
    })();
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) && conn.is_autocommit() => {
            tracing::debug!("Optional repository owner indexes exceed available storage; retaining old schema");
            Ok(())
        }
        Err(e) => Err(err(e)),
    }
}

// Consume the exact snapshot already read and hashed by the caller. This
// keeps FTS, dependencies and invalidated symbols in the same transaction.
fn store_source(
    tx: &rusqlite::Transaction<'_>,
    count: &mut i64,
    rel: &str,
    sha: &str,
    body: &str,
) -> R<bool> {
    static INCLUDE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let include = INCLUDE.get_or_init(|| {
        regex::Regex::new(r#"^\s*#\s*(?:include|import)\s*["<]([^">]+)[">]"#).unwrap()
    });
    let old: Option<(i64, String)> = tx
        .prepare_cached("SELECT id,sha FROM files WHERE path=?1")
        .map_err(err)?
        .query_row([rel], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(err)?;
    if old.as_ref().is_some_and(|(_, s)| s == sha) {
        return Ok(false);
    }
    let existed = old.is_some();
    let id = if let Some((id, _)) = old {
        tx.prepare_cached("UPDATE files SET sha=?1,bytes=?2 WHERE id=?3")
            .map_err(err)?
            .execute(params![sha, body.len(), id])
            .map_err(err)?;
        tx.prepare_cached("DELETE FROM source_fts WHERE rowid=?1")
            .map_err(err)?
            .execute([id])
            .map_err(err)?;
        tx.prepare_cached("DELETE FROM symbols WHERE file_id=?1")
            .map_err(err)?
            .execute([id])
            .map_err(err)?;
        id
    } else {
        if *count >= MAX_FILES as i64 {
            return Err("Index file capacity reached".into());
        }
        tx.prepare_cached("INSERT INTO files(path,sha,bytes) VALUES (?1,?2,?3)")
            .map_err(err)?
            .execute(params![rel, sha, body.len()])
            .map_err(err)?;
        *count += 1;
        tx.last_insert_rowid()
    };
    tx.prepare_cached("INSERT INTO source_fts(rowid,body) VALUES (?1,?2)")
        .map_err(err)?
        .execute(params![id, body])
        .map_err(err)?;
    if substring_enabled(tx)? && tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM source_tri_meta WHERE file_id=?1)")
        .map_err(err)?.query_row([id],|r|r.get::<_,bool>(0)).map_err(err)? {
        put_substring(tx,id,sha,body)?;
    }
    // Keep lexical dependency rows when the exact ordered targets and
    // line numbers have not changed. Source text and symbol invalidation
    // above still follow the original transaction contract.
    let dependencies: Vec<_> = body.lines().enumerate()
        .filter(|(_, line)| memchr::memchr(b'#', line.as_bytes()).is_some())
        .filter_map(|(i, line)| include.captures(line).map(|c| (i + 1, c.get(1).unwrap().as_str())))
        .take(1024)
        .filter(|(_, target)| target.len() <= 512)
        .collect();
    if existed {
        let unchanged = {
            let mut stmt = tx.prepare_cached("SELECT line,target FROM deps WHERE file_id=?1 ORDER BY rowid").map_err(err)?;
            let mut rows = stmt.query([id]).map_err(err)?;
            let mut same = true;
            for &(line, target) in &dependencies {
                match rows.next().map_err(err)? {
                    Some(row) if row.get::<_, i64>(0).map_err(err)? == line as i64 && row.get_ref(1).map_err(err)?.as_str().map_err(err)? == target => {},
                    _ => { same = false; break; }
                }
            }
            same && rows.next().map_err(err)?.is_none()
        };
        if unchanged { return Ok(true); }
        tx.prepare_cached("DELETE FROM deps WHERE file_id=?1").map_err(err)?.execute([id]).map_err(err)?;
    }
    // A single prepared statement handles every include in this source.
    // Returning it to the connection cache also reuses it across files.
    let mut dependency_insert = None;
    for (line, target) in dependencies {
            let stmt = match &mut dependency_insert {
                Some(stmt) => stmt,
                None => dependency_insert.insert(
                    tx.prepare_cached("INSERT INTO deps VALUES (?1,?2,?3)")
                        .map_err(err)?,
                ),
            };
            stmt.execute(params![id, target, line]).map_err(err)?;
    }
    Ok(true)
}
// Bulk discovery is explicitly authorized, bounded, deterministic, and
// uses a stricter source policy than manually selected files. Never walk
// symlink directories or silently delete records absent from a page.
fn discover_tree(cfg:&AppConfig, directory:&str, token:&CancellationToken)->R<Vec<String>>{
    use std::path::Component;
    if directory.len()>1024 || Path::new(directory).components().any(|c|!matches!(c,Component::Normal(_)|Component::CurDir)){
        return Err("Specify a project-relative directory without parent traversal".into());
    }
    let root=cfg.work_dir.canonicalize().map_err(err)?;
    let start=resolve_safe_path(directory,&cfg.work_dir,true)?;
    let actual=start.canonicalize().map_err(err)?;
    let relative=start.strip_prefix(&cfg.work_dir).map_err(err)?;
    if actual!=root.join(relative) || !actual.is_dir(){
        return Err("Tree directory must be a real directory within the project".into());
    }
    let excluded=|name:&str|{
        let lower=name.to_ascii_lowercase();
        name.starts_with('.') || matches!(lower.as_str(),"target"|"build"|"dist"|"out"|"node_modules"|"vendor"|"third_party"|"third-party")
        || ["secret","credential","password","private_key","private-key"].iter().any(|p|lower.contains(p))
    };
    if relative.components().any(|c|excluded(&c.as_os_str().to_string_lossy())){
        return Err("Excluded directory cannot be bulk indexed".into());
    }
    let matcher=crate::ignore_rules::build_ignore(cfg);
    if matcher.is_ignored(&start,true){return Err("Ignored directory cannot be bulk indexed".into());}
    let mut pending=vec![(start,0usize)];
    let mut files=Vec::new();
    let mut visited=0usize;
    while let Some((dir,depth))=pending.pop(){
        if token.is_cancelled(){return Err("Tree discovery cancelled".into());}
        if depth>128{return Err("Tree depth exceeds 128; select a smaller directory".into());}
        let relative=dir.strip_prefix(&cfg.work_dir).map_err(err)?;
        if dir.canonicalize().map_err(err)?!=root.join(relative){
            return Err("Directory changed during discovery; retry".into());
        }
        for entry in std::fs::read_dir(&dir).map_err(err)?{
            if token.is_cancelled(){return Err("Tree discovery cancelled".into());}
            visited+=1;
            if visited>100_000{return Err("Tree discovery exceeds 100000 entries; select a smaller directory".into());}
            let entry=entry.map_err(err)?;
            let name=entry.file_name();
            let Some(name)=name.to_str() else{continue};
            if excluded(name){continue;}
            let kind=entry.file_type().map_err(err)?;
            let path=entry.path();
            if kind.is_dir(){
                if !matcher.should_prune(name,&path){pending.push((path,depth+1));}
            }else if kind.is_file() && !matcher.is_ignored(&path,false){
                let eligible=matches!(path.extension().and_then(|s|s.to_str()),Some("c"|"h"|"cpp"|"cc"|"cxx"|"hpp"|"hh"|"m"|"mm"|"rs"|"swift"|"py"|"js"|"ts"|"tsx"|"jsx"|"java"|"sh"|"cmake"))
                    || matches!(name,"Makefile"|"CMakeLists.txt");
                if !eligible || entry.metadata().map_err(err)?.len()>MAX_SOURCE as u64{continue;}
                let relative=path.strip_prefix(&cfg.work_dir).map_err(err)?;
                let Some(name)=relative.to_str() else{continue};
                if name.len()>1024{continue;}
                #[cfg(windows)]
                let name=name.replace('\\',"/");
                #[cfg(not(windows))]
                let name=name.to_owned();
                files.push(name);
                if files.len()>MAX_FILES{return Err("Tree exceeds index capacity; select a smaller directory".into());}
            }
        }
    }
    files.sort_unstable();
    Ok(files)
}

fn refresh_tree(conn:&mut Connection,cfg:&AppConfig,args:&Value,token:&CancellationToken)->R<Value>{
    if args["confirm_index"]!=true{return Err("Bulk indexing stores source locally; confirm_index=true required".into());}
    let dir=args["path"].as_str().ok_or("Specify directory path; empty string means project root")?;
    let after=match args.get("after"){
        None=>"",
        Some(v)=>v.as_str().filter(|p|p.len()<=1024).ok_or("Invalid continuation cursor")?,
    };
    let limit=args["limit"].as_u64().unwrap_or(100).clamp(1,100) as usize;
    let files=discover_tree(cfg,dir,token)?;
    let start=files.partition_point(|p|p.as_str()<=after);
    let end=(start+limit).min(files.len());
    let page=&files[start..end];
    if !page.is_empty() && !token.is_cancelled() { ensure_owner_indexes(conn)?; }
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
    let mut count:i64=tx.query_row("SELECT count(*) FROM files",[],|r|r.get(0)).map_err(err)?;
    let(mut changed,mut unchanged)=(0,0);
    let mut errors=Vec::new();
    for name in page{
        if token.is_cancelled(){return Err("Tree refresh cancelled; transaction rolled back".into());}
        match source(cfg,name){
            Ok((rel,sha,body)) if rel==*name=>{
                if store_source(&tx,&mut count,&rel,&sha,&body)?{changed+=1;}else{unchanged+=1;}
            }
            Ok(_)=>errors.push(json!({"path":name,"error":"Path changed during discovery"})),
            Err(e)=>errors.push(json!({"path":name,"error":e})),
        }
    }
    if token.is_cancelled(){return Err("Tree refresh cancelled; transaction rolled back".into());}
    tx.commit().map_err(err)?;
    Ok(json!({"changed":changed,"unchanged":unchanged,"indexed_files":count,"discovered":files.len(),"errors":errors,
        "next_after":if end<files.len(){page.last()}else{None},
        "scope":"Explicit directory enrollment of eligible source only. Continue with next_after; restart from beginning if files change during pagination. No automatic removal or exhaustive grep guarantee. Exclusions are not a secret detector."}))
}

fn refresh(
    conn: &mut Connection,
    cfg: &AppConfig,
    paths: &[Value],
    token: &CancellationToken,
) -> R<Value> {
    if paths.is_empty() || paths.len() > 128 {
        return Err("Refresh 1..128 explicit files".into());
    }
    if !token.is_cancelled() { ensure_owner_indexes(conn)?; }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)?;
    let mut count: i64 = tx
        .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
        .map_err(err)?;
    let mut changed = 0;
    let mut unchanged = 0;
    let mut errors = Vec::new();
    for path in paths {
        if token.is_cancelled() {
            return Err("Index update cancelled; transaction rolled back".into());
        }
        let Some(name) = path.as_str().filter(|s| s.len() <= 1024) else {
            return Err("Invalid path".into());
        };
        let (rel, sha, body) = match source(cfg, name) {
            Ok(v) => v,
            Err(e) => {
                errors.push(json!({"path":name,"error":e}));
                continue;
            }
        };
        if store_source(&tx, &mut count, &rel, &sha, &body)? {
            changed += 1;
        } else {
            unchanged += 1;
        }
    }
    if token.is_cancelled() {
        return Err("Index update cancelled; transaction rolled back".into());
    }
    tx.commit().map_err(err)?;
    Ok(json!({"changed":changed,"unchanged":unchanged,"indexed_files":count,"errors":errors}))
}

fn refresh_changed(
    conn: &mut Connection,
    offset: u64,
    token: &CancellationToken,
    mut read_source: impl FnMut(&str) -> R<(String, String, String)>,
) -> R<Value> {
    if token.is_cancelled() {
        return Err("Index refresh cancelled".into());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(err)?;
    let mut count: i64 = tx
        .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
        .map_err(err)?;
    // Snapshot bounded metadata and release the read transaction before
    // filesystem work. Reserve no SQLite writer while hashing sources.
    let page = {
        let mut stmt = tx
            .prepare_cached("SELECT path,sha FROM files ORDER BY path LIMIT 256 OFFSET ?1")
            .map_err(err)?;
        let rows = stmt
            .query_map([offset], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(err)?
    };
    tx.commit().map_err(err)?;
    let mut missing = Vec::new();
    let mut scanned = 0u64;
    let mut staged=Vec::new();
    let mut staged_bytes=0usize;
    for (path, old_sha) in &page {
        if token.is_cancelled() {
            return Err("Index refresh cancelled; transaction rolled back".into());
        }
        // Do not inspect a file we cannot include in this page's receipt.
        // Stop before reading a file that could exceed the staging budget.
        if staged.len() >= 128 || missing.len() >= 128 || staged_bytes>8*1024*1024-MAX_SOURCE {
            break;
        }
        match read_source(path) {
            Ok((rel, sha, body)) if &rel == path => {
                if token.is_cancelled() {
                    return Err("Index refresh cancelled; transaction rolled back".into());
                }
                if &sha != old_sha {
                    staged_bytes+=body.len();
                    staged.push((rel,sha,body));
                }
            }
            // A retargeted path must not implicitly index a different file.
            _ => missing.push(path.clone()),
        }
        scanned += 1;
    }
    if token.is_cancelled() {
        return Err("Index refresh cancelled; transaction rolled back".into());
    }
    let mut changed=0;
    if !staged.is_empty(){
        ensure_owner_indexes(conn)?;
        let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
        let current_count:i64=tx.query_row("SELECT count(*) FROM files",[],|r|r.get(0)).map_err(err)?;
        let current_page={let mut stmt=tx.prepare_cached("SELECT path,sha FROM files ORDER BY path LIMIT 256 OFFSET ?1").map_err(err)?;
            let rows=stmt.query_map([offset],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(err)?};
        if current_count!=count||current_page!=page{return Err("Index changed during refresh; retry from offset zero".into());}
        for (rel,sha,body) in staged{
            if token.is_cancelled(){return Err("Index refresh cancelled; transaction rolled back".into());}
            if store_source(&tx,&mut count,&rel,&sha,&body)?{changed+=1;}
        }
        if token.is_cancelled(){return Err("Index refresh cancelled; transaction rolled back".into());}
        tx.commit().map_err(err)?;
    }
    let mut result = if changed == 0 {
        json!({"changed":0})
    } else {
        json!({"changed":changed,"unchanged":0,"indexed_files":count,"errors":[]})
    };
    result["missing_or_unreadable"] = json!(missing);
    result["next_offset"] = json!((offset + scanned < count as u64).then_some(offset + scanned));
    Ok(result)
}
fn query(conn: &Connection, cfg: &AppConfig, args: &Value, token: &CancellationToken) -> R<Value> {
    let q = args["query"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 256)
        .ok_or("query must be 1..256 bytes")?;
    let mode = args["action"].as_str().unwrap_or("search");
    let limit = args["limit"].as_u64().unwrap_or(30).clamp(1, 100) as usize;
    let offset = args["offset"].as_u64().unwrap_or(0).min(20000);
    // Quote the FTS phrase; do not interpret caller text as query syntax.
    let term = format!("\"{}\"", q.replace('"', "\"\""));
    let (sql, param) = match mode {
        "search" => (
            "SELECT f.path,f.sha,snippet(source_fts,0,'[',']',' ... ',16),0 FROM source_fts JOIN files f ON f.id=source_fts.rowid WHERE source_fts MATCH ?1 ORDER BY rank,f.path LIMIT ?2 OFFSET ?3",
            term,
        ),
        "dependents" => (
            "SELECT f.path,f.sha,d.target,d.line FROM deps d JOIN files f ON f.id=d.file_id WHERE d.target=?1 ORDER BY f.path,d.line LIMIT ?2 OFFSET ?3",
            q.to_owned(),
        ),
        "symbols" => (
            "SELECT f.path,f.sha,s.name,s.line FROM symbols s JOIN files f ON f.id=s.file_id WHERE s.name=?1 ORDER BY f.path,s.line LIMIT ?2 OFFSET ?3",
            q.to_owned(),
        ),
        _ => return Err("Unsupported query mode".into()),
    };
    let mut statement = conn.prepare_cached(sql).map_err(err)?;
    let mut rows = statement
        .query(params![param, limit, offset])
        .map_err(err)?;
    let mut hits = Vec::new();
    let mut stale = Vec::new();
    let mut scanned = 0;
    let mut verified = std::collections::HashMap::new();
    while let Some(row) = rows.next().map_err(err)? {
        if token.is_cancelled() {
            return Err("Index query cancelled".into());
        }
        scanned += 1;
        let path: String = row.get(0).map_err(err)?;
        let sha: String = row.get(1).map_err(err)?;
        let valid = *verified
            .entry((path.clone(), sha.clone()))
            .or_insert_with(|| source(cfg, &path).is_ok_and(|(rel, current, _)| rel == path && current == sha));
        if valid {
            let snippet: String = row.get(2).map_err(err)?;
            let line: u64 = row.get(3).map_err(err)?;
            hits.push(json!({"path":path,"sha256":sha,"text":snippet.chars().take(512).collect::<String>(),"line":if line>0{Some(line)}else{None}}));
        } else {
            stale.push(path);
        }
    }
    Ok(
        json!({"hits":hits,"stale_candidates":stale,"next_offset":if scanned==limit{Some(offset+scanned as u64)}else{None},"scope":"Selected indexed source only. Hash-verified candidates; newly added/changed files may be absent until refreshed. FTS phrase matching is token based, not exact substring grep."}),
    )
}
#[cfg(test)]
fn run_sync(args: Value, cfg: &AppConfig, token: &CancellationToken) -> R<Value> {
    run_sync_with_workers(args,cfg,token,1)
}
fn run_sync_with_workers(args: Value, cfg: &AppConfig, token: &CancellationToken, workers:usize) -> R<Value> {
    let mut conn = db(cfg)?;
    match args["action"].as_str() {
        Some("clear_context_snapshots")=>{
            if token.is_cancelled(){return Err("Snapshot clear cancelled".into());}
            let removed=if snapshots_enabled(&conn)?{
                let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
                let n=tx.execute("DELETE FROM context_blobs_v1",[]).map_err(err)?;
                if token.is_cancelled(){return Err("Snapshot clear cancelled".into());}
                tx.commit().map_err(err)?;
                n
            }else{0};
            Ok(json!({"removed":removed,"scope":"Cached context only; not secure erasure."}))
        }
        Some("refresh_tree") => refresh_tree(&mut conn,cfg,&args,token),
        Some("import_compiler_deps") => import_compiler_deps(&mut conn,cfg,&args,token),
        Some("import_compiler_deps_batch") => import_compiler_deps_batch(&mut conn,cfg,&args,token,workers),
        Some("compiler_affected") => compiler_affected(&conn,cfg,&args,token),
        Some("clear_binary_cache" | "clear_log_cache") => {
            let cache=if args["action"]=="clear_binary_cache"{MetadataCache::Binary}else{MetadataCache::Log};
            let removed=cache.clear(&mut conn,token)?;
            Ok(json!({"removed":removed,"scope":"Only the selected cached metadata removed; SQLite free pages may retain data. No project files changed."}))
        }
        Some("index_substrings") => enroll_substrings(&mut conn,cfg,&args,token),
        Some("substring") => substring_query(&conn,cfg,&args,token),
        Some("affected") => affected_sources(&conn,cfg,&args,token),
        Some("refresh") => refresh(
            &mut conn,
            cfg,
            args["paths"].as_array().ok_or("paths required")?,
            token,
        ),
        Some("search" | "dependents" | "symbols") => query(&conn, cfg, &args, token),
        Some("delta") => {
            let path = args["path"].as_str().ok_or("path required")?;
            let expected = args["known_sha256"]
                .as_str()
                .ok_or("known_sha256 required")?;
            let (relative, new_sha, new_text) = source(cfg, path)?;
            let cached:Option<(String,String)>=conn.query_row("SELECT f.sha,fts.body FROM files f JOIN source_fts fts ON f.id=fts.rowid WHERE f.path=?1",[&relative],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
            let Some((old_sha, old_text)) = cached else {
                return Err("No cached source; refresh this file first".into());
            };
            if old_sha != expected || digest(old_text.as_bytes()) != old_sha {
                return Err("Cached snapshot does not match known_sha256".into());
            }
            let old = old_text.as_bytes();
            let new = new_text.as_bytes();
            let (prefix, suffix) = super::project_context::matching_edges(old, new);
            let replacement = &new[prefix..new.len() - suffix];
            let available = replacement.len() <= 16384;
            use base64::Engine;
            Ok(
                json!({"path":relative,"old_sha256":old_sha,"new_sha256":new_sha,"unchanged":old_sha==new_sha,"offset":prefix,"remove_bytes":old.len()-prefix-suffix,"replacement_base64":available.then(||base64::engine::general_purpose::STANDARD.encode(replacement)),"delta_available":available,"scope":"Single byte-range replacement against exactly the cached SHA-256; not a minimal diff. If too large, read current source. Refresh only after receiving the delta."}),
            )
        }
        Some("refresh_changed") => {
            let offset = args["offset"].as_u64().unwrap_or(0).min(MAX_FILES as u64);
            refresh_changed(&mut conn, offset, token, |path| source(cfg, path))
        }
        Some("remove") => {
            let paths = args["paths"]
                .as_array()
                .filter(|p| !p.is_empty() && p.len() <= 128)
                .ok_or("Specify 1..128 indexed relative paths")?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(err)?;
            let mut removed = 0;
            for path in paths {
                if token.is_cancelled() {
                    return Err("Removal cancelled; transaction rolled back".into());
                }
                let name = path.as_str().ok_or("Invalid indexed path")?;
                let id: Option<i64> = tx
                    .query_row("SELECT id FROM files WHERE path=?1", [name], |r| r.get(0))
                    .optional()
                    .map_err(err)?;
                if let Some(id) = id {
                    if substring_enabled(&tx)? {
                        tx.prepare_cached("DELETE FROM source_tri WHERE rowid=?1").map_err(err)?.execute([id]).map_err(err)?;
                    }
                    tx.execute("DELETE FROM source_fts WHERE rowid=?1", [id])
                        .map_err(err)?;
                    tx.execute("DELETE FROM files WHERE id=?1", [id])
                        .map_err(err)?;
                    removed += 1;
                }
            }
            tx.commit().map_err(err)?;
            Ok(
                json!({"removed":removed,"scope":"Only cached records removed; no source files changed. SQLite free pages may retain previously indexed data."}),
            )
        }
        Some("status") => {
            let files: u64 = conn
                .prepare_cached("SELECT count(*) FROM files")
                .map_err(err)?
                .query_row([], |r| r.get(0))
                .map_err(err)?;
            let pages: u64 = conn
                .query_row("PRAGMA page_count", [], |r| r.get(0))
                .map_err(err)?;
            let size: u64 = conn
                .query_row("PRAGMA page_size", [], |r| r.get(0))
                .map_err(err)?;
            let mapped: u64 = conn
                .query_row("PRAGMA mmap_size", [], |r| r.get(0))
                .optional()
                .map_err(err)?
                .unwrap_or(0);
            let substring_files: u64 = if substring_enabled(&conn)? {
                conn.query_row("SELECT count(*) FROM source_tri_meta m JOIN files f ON f.id=m.file_id AND f.sha=m.sha",[],|r|r.get(0)).map_err(err)?
            } else {0};
            let binary_cache_records=MetadataCache::Binary.count(&conn)?;
            let log_cache_records=MetadataCache::Log.count(&conn)?;
            let (context_snapshots,context_snapshot_bytes):(u64,u64)=if snapshots_enabled(&conn)?{
                conn.query_row("SELECT count(*),coalesce(sum(length(body)),0) FROM context_blobs_v1",[],|r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?
            }else{(0,0)};
            let compiler_manifests:u64=if compiler_deps_enabled(&conn)?{
                conn.query_row("SELECT count(*) FROM compiler_manifest_v1",[],|r|r.get(0)).map_err(err)?
            }else{0};
            Ok(
                json!({"files":files,"database_bytes":pages*size,"quota_mib":cfg.performance.repository_index_mib,"mmap_bytes":mapped,"substring_files":substring_files,"binary_cache_records":binary_cache_records,"log_cache_records":log_cache_records,"compiler_manifests":compiler_manifests,"context_snapshots":context_snapshots,"context_snapshot_bytes":context_snapshot_bytes}),
            )
        }
        _ => Err("Invalid action".into()),
    }
}
/// Watcher updates never introduce a new path into the persistent source store.
pub(super) async fn reconcile_page(cfg:&AppConfig,offset:u64,token:CancellationToken)->R<Value>{
    let permit=cfg.scan_scheduler.acquire(1,&token).await?;
    let cfg=cfg.clone();
    tokio::task::spawn_blocking(move||{
        let _permit=permit;
        let mut conn=db(&cfg)?;
        refresh_changed(&mut conn,offset,&token,|path|source(&cfg,path))
    }).await.map_err(err)?
}

pub(super) async fn refresh_known(
    cfg: &AppConfig,
    paths: Vec<String>,
    token: CancellationToken,
) -> R<Value> {
    if !cfg.performance.repository_index {
        return Ok(json!({"disabled":true}));
    }
    let permit = cfg.scan_scheduler.acquire(1, &token).await?;
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut conn = db(&cfg)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(err)?;
        let mut count: i64 = tx
            .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
            .map_err(err)?;
        let mut known = 0;
        let mut changed = 0;
        let mut unchanged = 0;
        let mut errors = Vec::new();
        for path in paths.into_iter().take(16) {
            if token.is_cancelled() {
                return Err("Watcher index refresh cancelled".into());
            }
            if tx
                .query_row("SELECT 1 FROM files WHERE path=?1", [&path], |r| {
                    r.get::<_, i64>(0)
                })
                .optional()
                .map_err(err)?
                .is_some()
            {
                known += 1;
                match source(&cfg, &path) {
                    Ok((rel, sha, body)) if rel == path => {
                        if store_source(&tx, &mut count, &rel, &sha, &body)? {
                            changed += 1;
                        } else {
                            unchanged += 1;
                        }
                    }
                    Ok(_) => errors.push(json!({"path":path,"error":"Source path retargeted"})),
                    Err(error) => errors.push(json!({"path":path,"error":error})),
                }
            }
        }
        if token.is_cancelled() {
            return Err("Watcher index refresh cancelled".into());
        }
        tx.commit().map_err(err)?;
        if known == 0 {
            Ok(json!({"changed":0,"known_paths":0}))
        } else {
            Ok(json!({"changed":changed,"unchanged":unchanged,"indexed_files":count,"errors":errors}))
        }
    })
    .await
    .map_err(err)?
}
/// Ingest semantic symbol records only after the source row has been refreshed
/// to the exact same hash. Existing JSON index remains backward compatible.
pub(super) fn sync_symbols(
    cfg: &AppConfig,
    path: &str,
    sha: &str,
    symbols: &[(String, u64, u64)],
) -> R<()> {
    if !cfg.performance.repository_index {
        return Ok(());
    }
    let mut conn = db(cfg)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)?;
    let id: Option<i64> = tx
        .query_row(
            "SELECT id FROM files WHERE path=?1 AND sha=?2",
            params![path, sha],
            |r| r.get(0),
        )
        .optional()
        .map_err(err)?;
    if let Some(id) = id {
        tx.execute("DELETE FROM symbols WHERE file_id=?1", [id])
            .map_err(err)?;
        for (name, line, col) in symbols.iter().take(2048) {
            tx.execute(
                "INSERT INTO symbols VALUES (?1,?2,?3,?4)",
                params![id, name, line, col],
            )
            .map_err(err)?;
        }
    }
    tx.commit().map_err(err)
}
async fn run(args: Value, cfg: &AppConfig, token: CancellationToken) -> ToolResult {
    let _guard = token.clone().drop_guard();
    let workers=if args["action"]=="import_compiler_deps_batch" {
        args["manifests"].as_array().map_or(1,|a|a.len().clamp(1,4)).min(cfg.scan_scheduler.slots())
    }else{1};
    let permit = match cfg.scan_scheduler.acquire(workers, &token).await {
        Ok(p) => p,
        Err(e) => return ToolResult::error(e),
    };
    let cfg = cfg.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let v = run_sync_with_workers(args, &cfg, &token, workers)?;
        let text = v.to_string();
        if text.len() > approx_bytes_for_tokens(tool_output_token_budget(&cfg)) {
            return Err("Index result exceeds output budget; request a smaller page".into());
        }
        Ok::<_, String>(text)
    })
    .await;
    match result {
        Ok(Ok(v)) => ToolResult::text(v),
        Ok(Err(e)) => ToolResult::error(e),
        Err(e) => ToolResult::error(e.to_string()),
    }
}
#[async_trait]
impl Tool for RepositoryIndex {
    fn name(&self) -> &'static str {
        "repository_index"
    }
    fn description(&self) -> String {
        "Opt-in private persistent SQLite source index with explicit file or confirmed paginated directory enrollment (refresh_tree), phrase and substring search, lexical and compiler depfile impact, semantic symbols, changed-file refresh and binary cache management. Verifies returned candidates against current hashes. No implicit whole-project indexing or automatic test omission.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"action":{"enum":["refresh","refresh_tree","refresh_changed","search","dependents","symbols","status","remove","delta","index_substrings","substring","affected","clear_binary_cache","clear_log_cache","clear_context_snapshots","import_compiler_deps","import_compiler_deps_batch","compiler_affected"]},"manifests":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"object","properties":{"path":{"type":"string"},"depfile":{"type":"string"},"workdir":{"type":"string"}},"required":["path","depfile","workdir"]}},"paths":{"type":"array","minItems":1,"maxItems":128,"items":{"type":"string"}},"path":{"type":"string","description":"Source path for delta or depfile import; explicit project-relative directory for refresh_tree (empty for root)"},"confirm_index":{"type":"boolean","description":"Explicitly acknowledge local source storage for refresh_tree"},"after":{"type":"string","description":"Exact next_after cursor from preceding refresh_tree page"},"depfile":{"type":"string","description":"Explicit project-relative GCC/Clang Make-style depfile; one recorded manifest per translation unit"},"workdir":{"type":"string","description":"Compiler's project-relative working directory; empty for project root"},"known_sha256":{"type":"string","description":"Exact cached baseline hash for delta"},"query":{"type":"string"},"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":100}},"required":["action"]})
    }
    async fn call(&self, args: Value, cfg: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, cfg, CancellationToken::new()).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        cfg: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, cfg, ctx.cancellation.child_token()).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parallel_compiler_import_preserves_order_and_rolls_back_late_failure() {
        let root=tempfile::tempdir().unwrap();let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());cfg.performance.repository_index=true;
        let token=CancellationToken::new();
        for h in ["a.h","b.h"]{std::fs::write(root.path().join(h),"// header").unwrap();}
        let paths=(0..5).map(|i|format!("file{i}.c")).collect::<Vec<_>>();
        let records=paths.iter().map(|p|json!({"path":p,"depfile":format!("{p}.d"),"workdir":""})).collect::<Vec<_>>();
        for p in &paths{std::fs::write(root.path().join(p),"int x;").unwrap();std::fs::write(root.path().join(format!("{p}.d")),format!("x.o: {p} a.h\n")).unwrap();}
        run_sync(json!({"action":"refresh","paths":paths}),&cfg,&token).unwrap();
        let args=json!({"action":"import_compiler_deps_batch","manifests":records});
        let serial=run_sync_with_workers(args.clone(),&cfg,&token,1).unwrap();
        let parallel=run_sync_with_workers(args.clone(),&cfg,&token,4).unwrap();
        assert_eq!(serial,parallel);
        assert_eq!(parallel["manifests"].as_array().unwrap().iter().map(|v|v["path"].as_str().unwrap()).collect::<Vec<_>>(),paths.iter().map(String::as_str).collect::<Vec<_>>());
        for p in &paths {std::fs::write(root.path().join(format!("{p}.d")),format!("x.o: {p} b.h\n")).unwrap();}
        let mut bad=args.clone();bad["manifests"][4]["depfile"]=json!("missing.d");
        assert!(run_sync_with_workers(bad,&cfg,&token,4).is_err());
        let conn=db(&cfg).unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM compiler_deps_v1 WHERE target='a.h'",[],|r|r.get::<_,i64>(0)).unwrap(),5);
        assert_eq!(conn.query_row("SELECT count(*) FROM compiler_deps_v1 WHERE target='b.h'",[],|r|r.get::<_,i64>(0)).unwrap(),0);drop(conn);
        assert_eq!(run_sync_with_workers(args.clone(),&cfg,&token,4).unwrap()["imported"],5);
        assert_eq!(run_sync(json!({"action":"compiler_affected","paths":["b.h"]}),&cfg,&token).unwrap()["affected"],json!(paths));
        token.cancel();assert!(run_sync_with_workers(args,&cfg,&token,4).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn compiler_reimport_rechecks_symlink_and_missing_paths_with_same_manifest() {
        let root=tempfile::tempdir().unwrap();let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());cfg.performance.repository_index=true;
        let token=CancellationToken::new();
        for p in ["a.c","a.h","b.h"]{std::fs::write(root.path().join(p),"int x;").unwrap();}
        let link=root.path().join("link.h");std::os::unix::fs::symlink("a.h",&link).unwrap();
        std::fs::write(root.path().join("a.d"),"a.o: a.c link.h missing.h\n").unwrap();
        run_sync(json!({"action":"refresh","paths":["a.c"]}),&cfg,&token).unwrap();
        let args=json!({"action":"import_compiler_deps","path":"a.c","depfile":"a.d","workdir":""});
        let first=run_sync(args.clone(),&cfg,&token).unwrap();assert_eq!(first["dependencies"],1);assert_eq!(first["outside_or_missing"],1);
        std::fs::remove_file(&link).unwrap();std::os::unix::fs::symlink("b.h",&link).unwrap();std::fs::write(root.path().join("missing.h"),"int y;").unwrap();
        let next=run_sync(args,&cfg,&token).unwrap();assert_eq!(next["dependencies"],2);assert_eq!(next["outside_or_missing"],0);
        let conn=db(&cfg).unwrap();let mut stmt=conn.prepare("SELECT target FROM compiler_deps_v1 ORDER BY target").unwrap();
        let actual=stmt.query_map([],|r|r.get::<_,String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();assert_eq!(actual,vec!["b.h","missing.h"]);
    }
    #[test]
    fn owner_indexes_upgrade_existing_schema_without_read_side_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        let mut conn=db(&cfg).unwrap();
        let owner_count=|c:&Connection|c.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('deps_owner_v1','symbols_owner_v1')",[],|r|r.get::<_,i64>(0)).unwrap();
        assert_eq!(owner_count(&conn),0);
        let pages:u64=conn.query_row("PRAGMA page_count",[],|r|r.get(0)).unwrap();
        let cap:u64=conn.query_row("PRAGMA max_page_count",[],|r|r.get(0)).unwrap();
        conn.pragma_update(None,"max_page_count",pages).unwrap();
        ensure_owner_indexes(&mut conn).unwrap();
        assert_eq!(owner_count(&conn),0);
        conn.pragma_update(None,"max_page_count",cap).unwrap();
        ensure_owner_indexes(&mut conn).unwrap();
        assert_eq!(owner_count(&conn),2);
        for (table,index) in [("deps","deps_owner_v1"),("symbols","symbols_owner_v1")] {
            let plan:String=conn.query_row(&format!("EXPLAIN QUERY PLAN DELETE FROM {table} WHERE file_id=1"),[],|r|r.get(3)).unwrap();
            assert!(plan.contains(index),"{plan}");
        }
        conn.execute_batch("DROP INDEX deps_owner_v1; DROP INDEX symbols_owner_v1;").unwrap();
        drop(conn);
        let token=CancellationToken::new();
        run_sync(json!({"action":"status"}),&cfg,&token).unwrap();
        let conn=db(&cfg).unwrap();assert_eq!(owner_count(&conn),0);drop(conn);
        std::fs::write(dir.path().join("a.c"),"#include \"a.h\"\n").unwrap();
        run_sync(json!({"action":"refresh","paths":["a.c"]}),&cfg,&token).unwrap();
        let conn=db(&cfg).unwrap();assert_eq!(owner_count(&conn),2);
        assert_eq!(conn.query_row("SELECT count(*) FROM deps",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }
    #[test]
    fn dependency_preservation_checks_exact_targets_lines_and_invalidates_symbols() {
        let dir=tempfile::tempdir().unwrap();let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());cfg.performance.repository_index=true;
        let mut conn=db(&cfg).unwrap();let token=CancellationToken::new();
        let a=dir.path().join("a.c");let b=dir.path().join("b.c");
        let body="\u{2003}# include \"alpha.h\"\r\n# import <β.h>\nint old;\n";
        std::fs::write(&a,body).unwrap();std::fs::write(&b,"#include \"other.h\"\n").unwrap();
        refresh(&mut conn,&cfg,&[json!("a.c"),json!("b.c")],&token).unwrap();
        let deps=|c:&Connection|{let mut s=c.prepare("SELECT d.rowid,d.line,d.target FROM deps d JOIN files f ON f.id=d.file_id WHERE f.path='a.c' ORDER BY d.rowid").unwrap();s.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?))).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()};
        let old=deps(&conn);assert_eq!(old.len(),2);
        conn.execute("INSERT INTO symbols SELECT id,'old',3,1 FROM files WHERE path='a.c'",[]).unwrap();
        std::fs::write(&a,body.replace("int old;","int new; ")).unwrap();
        assert_eq!(refresh(&mut conn,&cfg,&[json!("a.c")],&token).unwrap()["changed"],1);
        assert_eq!(deps(&conn),old);
        assert_eq!(conn.query_row("SELECT count(*) FROM symbols",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        std::fs::write(&a,"\n# include \"alpha.h\"\n# import <gamma.h>\n").unwrap();
        refresh(&mut conn,&cfg,&[json!("a.c")],&token).unwrap();
        assert_eq!(deps(&conn).into_iter().map(|(_,l,t)|(l,t)).collect::<Vec<_>>(),vec![(2,"alpha.h".into()),(3,"gamma.h".into())]);
        std::fs::write(&a,"int no_dependencies;\n").unwrap();
        refresh(&mut conn,&cfg,&[json!("a.c")],&token).unwrap();assert!(deps(&conn).is_empty());
        assert_eq!(conn.query_row("SELECT count(*) FROM deps",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }
    #[test]
    fn compiler_batch_is_atomic(){
        let root=tempfile::tempdir().unwrap();
        let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        let token=CancellationToken::new();
        for name in ["a.c","b.c","a.h"]{std::fs::write(root.path().join(name),"int a;").unwrap();}
        std::fs::write(root.path().join("a.d"),"a.o: a.c a.h\n").unwrap();
        std::fs::write(root.path().join("b.d"),"b.o: b.c a.h\n").unwrap();
        run_sync(json!({"action":"refresh","paths":["a.c","b.c"]}),&cfg,&token).unwrap();
        let a=json!({"path":"a.c","depfile":"a.d","workdir":""});
        let b=json!({"path":"b.c","depfile":"b.d","workdir":""});
        let bad=json!({"path":"b.c","depfile":"missing.d","workdir":""});
        let batch=|second:Value|json!({"action":"import_compiler_deps_batch","manifests":[a.clone(),second]});
        assert!(run_sync(batch(bad),&cfg,&token).is_err());
        assert_eq!(run_sync(json!({"action":"status"}),&cfg,&token).unwrap()["compiler_manifests"],0);
        assert_eq!(run_sync(batch(b),&cfg,&token).unwrap()["imported"],2);
        assert_eq!(run_sync(json!({"action":"compiler_affected","paths":["a.h"]}),&cfg,&token).unwrap()["affected"],json!(["a.c","b.c"]));
    }
    #[test]
    fn tree_refresh_pages_only_eligible_source_and_requires_consent() {
        let root=tempfile::tempdir().unwrap();
        let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        for d in ["src","src/ignored","src/.hidden","src/target"]{std::fs::create_dir_all(root.path().join(d)).unwrap();}
        std::fs::write(root.path().join(".gitignore"),"src/ignored/\n").unwrap();
        for p in ["src/a.rs","src/b.rs","src/c.rs","src/ignored/ignored.rs","src/.hidden/hidden.rs","src/target/generated.rs","src/secrets.py","outside.rs","src/note.txt"] {
            std::fs::write(root.path().join(p),"const TREEMARKER: i32=1;").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path().join("outside.rs"),root.path().join("src/link.rs")).unwrap();
        let token=CancellationToken::new();
        let run=|a|run_sync(a,&cfg,&token).unwrap();
        assert!(run_sync(json!({"action":"refresh_tree","path":"src"}),&cfg,&token).is_err());
        let a=run(json!({"action":"refresh_tree","path":"src","confirm_index":true,"limit":2}));
        assert_eq!(a["changed"],2);
        assert_eq!(a["discovered"],3);
        assert_eq!(a["next_after"],"src/b.rs");
        let b=run(json!({"action":"refresh_tree","path":"src","confirm_index":true,"limit":2,"after":a["next_after"]}));
        assert_eq!(b["changed"],1);
        assert!(b["next_after"].is_null());
        assert_eq!(run(json!({"action":"status"}))["files"],3);
        token.cancel();
        assert!(run_sync(json!({"action":"refresh_tree","path":"src","confirm_index":true}),&cfg,&token).is_err());
    }
    #[test]
    fn compiler_dependencies_use_resolved_paths_and_reject_stale_manifests() {
        let root=tempfile::tempdir().unwrap();
        let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        for dir in ["src","include","other","build"]{std::fs::create_dir(root.path().join(dir)).unwrap();}
        for name in ["src/main.c","include/a b.h","other/a b.h"]{std::fs::write(root.path().join(name),"int x;").unwrap();}
        let depfile=root.path().join("build/main.d");
        std::fs::write(&depfile,"main.o: ../src/main.c \\\n ../include/a\\ b.h /not-in-project/header.h\n../include/a\\ b.h:\n").unwrap();
        let token=CancellationToken::new();
        let run=|a|run_sync(a,&cfg,&token).unwrap();
        run(json!({"action":"refresh","paths":["src/main.c"]}));
        let import=json!({"action":"import_compiler_deps","path":"src/main.c","depfile":"build/main.d","workdir":"build"});
        let v=run(import.clone());
        assert_eq!(v["dependencies"],1);
        assert_eq!(v["outside_or_missing"],1);
        let query=|path:&str|run(json!({"action":"compiler_affected","paths":[path]}));
        assert_eq!(query("include/a b.h")["affected"],json!(["src/main.c"]));
        assert_eq!(query("other/a b.h")["affected"],json!([]));
        assert_eq!(query("include/a b.h")["complete"],false);
        std::fs::write(&depfile,"main.o: ../src/main.c ../other/a\\ b.h\n").unwrap();
        let stale=query("include/a b.h");
        assert_eq!(stale["affected"],json!([]));
        assert_eq!(stale["stale_candidates"],json!(["src/main.c"]));
        run(import.clone());
        assert_eq!(query("other/a b.h")["affected"],json!(["src/main.c"]));
        std::fs::write(root.path().join("src/main.c"),"int y;").unwrap();
        assert_eq!(query("other/a b.h")["affected"],json!([]));
        assert!(run_sync(import.clone(),&cfg,&token).is_err());
        run(json!({"action":"refresh","paths":["src/main.c"]}));
        std::fs::write(&depfile,"main.o: ../src/main.c $(shell echo bad)\n").unwrap();
        assert!(run_sync(import,&cfg,&token).is_err());
        assert!(run_sync(json!({"action":"compiler_affected","paths":["../outside.h"]}),&cfg,&token).is_err());
    }
    #[test]
    fn binary_cache_is_bounded_corruption_tolerant_and_clearable() {
        let root=tempfile::tempdir().unwrap();
        let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        let token=CancellationToken::new();
        std::fs::write(root.path().join("a.rs"),"const MARKER: u32=1;").unwrap();
        run_sync(json!({"action":"refresh","paths":["a.rs"]}),&cfg,&token).unwrap();
        for i in 0..17 {
            assert!(binary_cache_put(&cfg,&format!("key{i}"),&json!({"value":i}),&token).unwrap());
        }
        assert!(binary_cache_get(&cfg,"key0").unwrap().is_none());
        assert_eq!(binary_cache_get(&cfg,"key16").unwrap(),Some(json!({"value":16})));
        {
            let conn=db(&cfg).unwrap();
            conn.execute("UPDATE binary_analysis_v1 SET payload='{}' WHERE cache_key='key16'",[]).unwrap();
        }
        assert!(binary_cache_get(&cfg,"key16").unwrap().is_none());
        assert!(!binary_cache_put(&cfg,"oversized",&json!("x".repeat(BINARY_CACHE_RECORD_BYTES)),&token).unwrap());
        assert_eq!(run_sync(json!({"action":"status"}),&cfg,&token).unwrap()["binary_cache_records"],16);
        assert_eq!(run_sync(json!({"action":"clear_binary_cache"}),&cfg,&token).unwrap()["removed"],16);
        assert!(binary_cache_get(&cfg,"key15").unwrap().is_none());
        assert_eq!(run_sync(json!({"action":"status"}),&cfg,&token).unwrap()["files"],1);
    }
    #[test]
    fn affected_sources_follow_reverse_edges_but_reject_stale_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        for (name,body) in [("a.h","#include \"b.h\""),("b.h","#include \"a.h\""),("main.c","#include \"b.h\""),("other.c","int unrelated;")] {
            std::fs::write(dir.path().join(name),body).unwrap();
        }
        let token = CancellationToken::new();
        let run = |a| run_sync(a, &cfg, &token).unwrap();
        run(json!({"action":"refresh","paths":["a.h","b.h","main.c","other.c"]}));
        let args = json!({"action":"affected","paths":["a.h"]});
        let result = run(args.clone());
        assert_eq!(result["affected"],json!(["b.h","main.c"]));
        assert_eq!(result["complete"],false);
        assert_eq!(run(json!({"action":"affected","paths":["a.h"],"limit":1}))["limited"],true);
        std::fs::write(dir.path().join("b.h"),"// removed include").unwrap();
        let stale = run(args);
        assert_eq!(stale["affected"],json!([]));
        assert_eq!(stale["stale_candidates"],json!(["b.h"]));
        assert!(run_sync(json!({"action":"affected","paths":["../outside.h"]}),&cfg,&token).is_err());
    }
    #[test]
    fn substring_index_is_explicit_current_and_transactional() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        std::fs::write(dir.path().join("a.rs"), "prefixAlphaBetaSuffix\nabc中日本語xyz\ncall(\"foo\")").unwrap();
        std::fs::write(dir.path().join("b.rs"), "prefixAlphaBetaSuffix").unwrap();
        let token = CancellationToken::new();
        let run = |a| run_sync(a, &cfg, &token).unwrap();
        run(json!({"action":"refresh","paths":["a.rs","b.rs"]}));
        assert!(run_sync(json!({"action":"index_substrings","paths":["a.rs","missing.rs"]}),&cfg,&token).is_err());
        assert!(!substring_enabled(&db(&cfg).unwrap()).unwrap());
        assert_eq!(run(json!({"action":"index_substrings","paths":["a.rs"]}))["indexed"], 1);
        let search = |q: &str| run(json!({"action":"substring","query":q}));
        assert_eq!(search("AlphaBeta")["hits"][0]["path"], "a.rs");
        assert_eq!(search("AlphaBeta")["hits"].as_array().unwrap().len(), 1);
        assert_eq!(search("alphabeta")["hits"],json!([]));
        assert_eq!(search("日本語")["hits"][0]["path"],"a.rs");
        assert_eq!(search("l(\"foo")["hits"][0]["path"],"a.rs");
        assert!(run_sync(json!({"action":"substring","query":"ab"}), &cfg, &token).is_err());
        std::fs::write(dir.path().join("a.rs"), "prefixOtherBetaSuffix").unwrap();
        assert_eq!(search("AlphaBeta")["hits"],json!([]));
        run(json!({"action":"refresh_changed"}));
        assert_eq!(search("OtherBeta")["hits"][0]["path"],"a.rs");
        run(json!({"action":"remove","paths":["a.rs"]}));
        assert_eq!(search("OtherBeta")["hits"],json!([]));
        run(json!({"action":"refresh","paths":["a.rs"]}));
        assert_eq!(search("OtherBeta")["hits"],json!([]));
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(run_sync(json!({"action":"index_substrings","paths":["b.rs"]}),&cfg,&cancelled).is_err());
        assert_eq!(search("AlphaBeta")["hits"],json!([]));
    }
    #[cfg(unix)]
    #[test]
    fn mapped_index_is_opt_in_bounded_and_reconfigured_on_checkout() {
        static TEST_POOL: std::sync::OnceLock<std::sync::Mutex<IdleConnections>> =
            std::sync::OnceLock::new();
        let pool = TEST_POOL.get_or_init(|| std::sync::Mutex::new(IdleConnections::new()));
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        let actual = |c: &Connection| {
            c.query_row("PRAGMA mmap_size", [], |r| r.get::<_, u64>(0))
                .optional()
                .unwrap()
                .unwrap_or(0)
        };
        let c = db_with_pool(&cfg, pool).unwrap();
        assert_eq!(actual(&c), 0);
        drop(c);
        cfg.performance.repository_index_mmap_mib = 16;
        assert!(cfg.performance.validate().is_ok());
        let c = db_with_pool(&cfg, pool).unwrap();
        let n = actual(&c);
        assert!(n <= 16 * 1024 * 1024);
        #[cfg(target_os = "macos")]
        assert!(n > 0, "bundled SQLite should support mapping on macOS");
        drop(c);
        cfg.performance.repository_index_mmap_mib = 0;
        assert_eq!(actual(&db_with_pool(&cfg, pool).unwrap()), 0);
        cfg.performance.repository_index_mmap_mib = 65;
        assert!(cfg.performance.validate().is_err());
    }
    #[cfg(unix)]
    #[test]
    fn index_connection_reuse_rejects_replaced_database() {
        static TEST_POOL: std::sync::OnceLock<std::sync::Mutex<IdleConnections>> =
            std::sync::OnceLock::new();
        let pool = TEST_POOL.get_or_init(|| std::sync::Mutex::new(IdleConnections::new()));
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        drop(db_with_pool(&cfg, pool).unwrap());
        let conn = db_with_pool(&cfg, pool).unwrap();
        let path = std::path::PathBuf::from(conn.path().unwrap());
        conn.execute_batch("CREATE TEMP TABLE connection_marker(v INTEGER);")
            .unwrap();
        drop(conn);
        let conn = db_with_pool(&cfg, pool).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM connection_marker", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(conn);
        std::fs::rename(&path, path.with_extension("old")).unwrap();
        let fresh = db_with_pool(&cfg, pool).unwrap();
        assert!(
            fresh
                .query_row("SELECT count(*) FROM connection_marker", [], |r| r
                    .get::<_, i64>(0))
                .is_err()
        );
        assert_eq!(
            fresh
                .query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    #[cfg(unix)]
    #[test]
    fn checkout_with_reserved_writer_and_schema_change() {
        static TEST_POOL: std::sync::OnceLock<std::sync::Mutex<IdleConnections>> = std::sync::OnceLock::new();
        let pool=TEST_POOL.get_or_init(||std::sync::Mutex::new(IdleConnections::new()));
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        let first=db_with_pool(&cfg,pool).unwrap();
        let path=first.path().unwrap().to_owned();
        drop(first);
        drop(db_with_pool(&cfg,pool).unwrap());
        let writer=Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO files(path,sha,bytes) VALUES('uncommitted','x',1);").unwrap();
        let reader=db_with_pool(&cfg,pool).unwrap();
        assert_eq!(reader.query_row("SELECT count(*) FROM files",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        let fresh_reader=db_with_pool(&cfg,pool).unwrap();
        assert_eq!(fresh_reader.query_row("SELECT count(*) FROM files",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        drop(fresh_reader);drop(reader);
        writer.execute_batch("ROLLBACK; DROP INDEX symbols_name;").unwrap();
        let repaired=db_with_pool(&cfg,pool).unwrap();
        assert_eq!(repaired.query_row("SELECT count(*) FROM sqlite_schema WHERE name='symbols_name'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }
    #[cfg(unix)]
    #[test]
    fn source_preserves_literal_backslash_in_unix_filename() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(dir.path().to_path_buf());
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.c"), "int wrong;").unwrap();
        std::fs::write(dir.path().join("src\\a.c"), "int correct;").unwrap();
        let (path, sha, body) = source(&cfg, "src\\a.c").unwrap();
        assert_eq!(path, "src\\a.c");
        assert_eq!(body, "int correct;");
        assert_eq!(sha, digest(b"int correct;"));
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn watcher_does_not_enroll_retargeted_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        let token = CancellationToken::new();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::create_dir(dir.path().join("other")).unwrap();
        std::fs::write(dir.path().join("src/a.c"), "int original;").unwrap();
        std::fs::write(dir.path().join("other/a.c"), "int different;").unwrap();
        run_sync(
            json!({"action":"refresh","paths":["src/a.c"]}),
            &cfg,
            &token,
        )
        .unwrap();
        std::fs::rename(dir.path().join("src"), dir.path().join("old")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("other"), dir.path().join("src")).unwrap();
        refresh_known(
            &cfg,
            vec!["src/a.c".into(), "other/a.c".into()],
            token.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            run_sync(json!({"action":"status"}), &cfg, &token).unwrap()["files"],
            1
        );
        assert_eq!(
            run_sync(json!({"action":"search","query":"different"}), &cfg, &token).unwrap()["hits"],
            json!([])
        );
    }
    #[cfg(unix)]
    #[test]
    fn changed_refresh_does_not_enroll_retargeted_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        let token = CancellationToken::new();
        let mut conn = db(&cfg).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::create_dir(dir.path().join("other")).unwrap();
        std::fs::write(dir.path().join("src/a.c"), "int original;").unwrap();
        std::fs::write(dir.path().join("other/a.c"), "int different;").unwrap();
        refresh(&mut conn, &cfg, &[json!("src/a.c")], &token).unwrap();
        std::fs::rename(dir.path().join("src"), dir.path().join("old")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("other"), dir.path().join("src")).unwrap();
        let result = refresh_changed(&mut conn, 0, &token, |path| source(&cfg, path)).unwrap();
        assert_eq!(result["changed"], 0);
        assert_eq!(result["missing_or_unreadable"], json!(["src/a.c"]));
        let count: i64 = conn
            .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            query(
                &conn,
                &cfg,
                &json!({"action":"search","query":"different"}),
                &token
            )
            .unwrap()["hits"],
            json!([])
        );
    }
    #[test]
    fn changed_refresh_reads_once_and_rolls_back_on_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        let token = CancellationToken::new();
        let mut conn = db(&cfg).unwrap();
        for path in ["a.c", "b.c"] {
            std::fs::write(dir.path().join(path), "int old;").unwrap();
        }
        refresh(&mut conn, &cfg, &[json!("a.c"), json!("b.c")], &token).unwrap();
        for path in ["a.c", "b.c"] {
            std::fs::write(dir.path().join(path), "#include \"new.h\"\nint changed;").unwrap();
        }
        let cancelled = CancellationToken::new();
        let mut reads = 0;
        let result = refresh_changed(&mut conn, 0, &cancelled, |path| {
            reads += 1;
            let snapshot = source(&cfg, path);
            if reads == 2 {
                cancelled.cancel();
            }
            snapshot
        });
        assert!(result.is_err());
        let stored: String = conn
            .query_row("SELECT sha FROM files WHERE path='a.c'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, digest(b"int old;"));
        reads = 0;
        let result = refresh_changed(&mut conn, 0, &token, |path| {
            reads += 1;
            source(&cfg, path)
        })
        .unwrap();
        assert_eq!(reads, 2);
        assert_eq!(result["changed"], 2);
        assert_eq!(result["next_offset"], Value::Null);
        assert_eq!(
            query(
                &conn,
                &cfg,
                &json!({"action":"dependents","query":"new.h"}),
                &token
            )
            .unwrap()["hits"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn unchanged_refresh_coexists_with_reserved_writer_and_changed_refresh_detects_conflict(){
        let dir=tempfile::tempdir().unwrap();let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());cfg.performance.repository_index=true;
        let token=CancellationToken::new();let mut conn=db(&cfg).unwrap();
        std::fs::write(dir.path().join("a.c"),"int old;").unwrap();refresh(&mut conn,&cfg,&[json!("a.c")],&token).unwrap();
        let writer=Connection::open(conn.path().unwrap()).unwrap();writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let result=refresh_changed(&mut conn,0,&token,|path|source(&cfg,path)).unwrap();assert_eq!(result["changed"],0);
        writer.execute_batch("ROLLBACK;").unwrap();
        std::fs::write(dir.path().join("a.c"),"int changed;").unwrap();
        let result=refresh_changed(&mut conn,0,&token,|path|{
            let snapshot=source(&cfg,path)?;
            writer.execute("UPDATE files SET sha='external' WHERE path='a.c'",[]).map_err(err)?;
            Ok(snapshot)
        });
        assert!(result.unwrap_err().contains("Index changed during refresh"));
        assert_eq!(conn.query_row("SELECT sha FROM files WHERE path='a.c'",[],|r|r.get::<_,String>(0)).unwrap(),"external");
    }
    #[test]
    fn changed_refresh_pages_missing_paths_without_skipping() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        let token = CancellationToken::new();
        let mut conn = db(&cfg).unwrap();
        let paths: Vec<Value> = (0..129)
            .map(|i| {
                let path = format!("f{i:03}.c");
                std::fs::write(dir.path().join(&path), "int old;").unwrap();
                json!(path)
            })
            .collect();
        for batch in paths.chunks(128) {
            refresh(&mut conn, &cfg, batch, &token).unwrap();
        }
        for path in &paths {
            std::fs::remove_file(dir.path().join(path.as_str().unwrap())).unwrap();
        }
        let first = refresh_changed(&mut conn, 0, &token, |path| source(&cfg, path)).unwrap();
        assert_eq!(
            first["missing_or_unreadable"].as_array().unwrap().len(),
            128
        );
        assert_eq!(first["next_offset"], 128);
        let second = refresh_changed(&mut conn, 128, &token, |path| source(&cfg, path)).unwrap();
        assert_eq!(second["missing_or_unreadable"], json!(["f128.c"]));
        assert_eq!(second["next_offset"], Value::Null);
    }
    #[test]
    fn sqlite_persistence_stale_hits_and_changed_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        std::fs::write(
            dir.path().join("main.c"),
            "#include \"sample.h\"\nint alpha;",
        )
        .unwrap();
        std::fs::write(dir.path().join(".secret.txt"), "alpha").unwrap();
        let token = CancellationToken::new();
        let run = |a| run_sync(a, &cfg, &token).unwrap();
        assert_eq!(
            run(json!({"action":"refresh","paths":["main.c",".secret.txt"]}))["changed"],
            1
        );
        assert_eq!(
            run(json!({"action":"search","query":"alpha"}))["hits"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            run(json!({"action":"dependents","query":"sample.h"}))["hits"][0]["line"],
            1
        );
        let (_, sha, _) = source(&cfg, "main.c").unwrap();
        sync_symbols(&cfg, "main.c", &sha, &[("alpha".into(), 2, 5)]).unwrap();
        assert_eq!(
            run(json!({"action":"symbols","query":"alpha"}))["hits"][0]["line"],
            2
        );
        std::fs::write(
            dir.path().join("main.c"),
            "#include \"sample.h\"\nint bravo;",
        )
        .unwrap();
        let delta = run(json!({"action":"delta","path":"main.c","known_sha256":sha}));
        let mut original = b"#include \"sample.h\"\nint alpha;".to_vec();
        use base64::Engine;
        let start = delta["offset"].as_u64().unwrap() as usize;
        let remove = delta["remove_bytes"].as_u64().unwrap() as usize;
        original.splice(
            start..start + remove,
            base64::engine::general_purpose::STANDARD
                .decode(delta["replacement_base64"].as_str().unwrap())
                .unwrap(),
        );
        assert_eq!(original, b"#include \"sample.h\"\nint bravo;");
        assert_eq!(
            run(json!({"action":"search","query":"alpha"}))["hits"],
            json!([])
        );
        assert_eq!(run(json!({"action":"refresh_changed"}))["changed"], 1);
        assert_eq!(
            run(json!({"action":"search","query":"bravo"}))["hits"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            run(json!({"action":"symbols","query":"alpha"}))["hits"],
            json!([])
        );
        assert_eq!(
            run(json!({"action":"refresh","paths":["main.c"]}))["unchanged"],
            1
        );
        assert_eq!(
            run(json!({"action":"remove","paths":["main.c"]}))["removed"],
            1
        );
        assert_eq!(
            run(json!({"action":"search","query":"bravo"}))["hits"],
            json!([])
        );
        assert!(dir.path().join("main.c").exists());
    }
}
