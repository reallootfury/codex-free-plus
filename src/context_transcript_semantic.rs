//! Optional on-device Apple sentence embeddings. Inputs go only to a
//! fixed bundled helper over stdio, never to an HTTP model service.
use super::{R,SCHEMA,archive,enabled,err,present,policy};
use crate::{output_accounting::json_payload_bytes,types::AppConfig};
use rusqlite::{Connection,OptionalExtension,TransactionBehavior,params};
use serde::Deserialize;
use serde_json::{Value,json};
use sha2::{Digest,Sha256};
use std::{collections::BTreeSet,path::PathBuf,process::Stdio,sync::{Arc,Mutex,mpsc},time::{Duration,Instant}};
use tokio::{io::{AsyncBufReadExt,AsyncReadExt,AsyncWriteExt,BufReader},process::{Child,ChildStdin,ChildStdout,Command},sync::oneshot,time::timeout};

const CHUNK:usize=640;
const CHUNK_OVERLAP: usize = 128;
const MAX_INPUTS: usize = 48;
// Normal source prefetch stays at 512 KiB. One extended browser row up to
// 2 MiB may be admitted alone; helper requests retain 48 * 640 byte excerpts.
const MAX_SOURCE_BYTES:usize=512*1024;
// Older writers compare the stored revision with the real model revision.
// Reserving this bit prevents them from appending sampled vectors to this layout.
const OVERLAPPING_LAYOUT: u32 = 1 << 31;
const PARAGRAPH_LAYOUT: u32 = 1 << 30;
const COMPACT_LAYOUT:u32=1 << 29;
const PARAGRAPH_MASK:u32=OVERLAPPING_LAYOUT|PARAGRAPH_LAYOUT;
const LAYOUT_MASK:u32=PARAGRAPH_MASK|COMPACT_LAYOUT;
const RESPONSE_LIMIT:u64=4*1024*1024;
// Keep at most one local model helper alive in this process. Do not queue
// blocked embedding callers (each holds a request and possibly a thread).
static MODEL_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
type ModelPermit = Arc<tokio::sync::SemaphorePermit<'static>>;
fn model_permit()->R<ModelPermit>{
    MODEL_GATE.try_acquire().map(Arc::new).map_err(|_|"Local embedding model is busy; retry after the current lookup or index batch".into())
}
const MODEL_IDLE: Duration = Duration::from_secs(15);
const MODEL_RETRY: Duration = Duration::from_secs(3);
const BGE_REVISION:u32=61001;
const BGE_DIMENSIONS:usize=384;
// Development calibration (calibrate_bge.py): 0.50 recovered 15/16
// top-three matches versus 6/16 at 0.65, with 6/6 unrelated negatives
// empty at either cutoff. This is a retrieval floor, not confidence.
const BGE_THRESHOLD:f32=0.50;
const INDEX_SCHEMA:&str="
CREATE TABLE transcript_semantic_meta(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 model_revision INTEGER NOT NULL,dimensions INTEGER NOT NULL,cursor INTEGER NOT NULL
);
CREATE TABLE transcript_semantic_vectors(
 id INTEGER NOT NULL, offset INTEGER NOT NULL, len INTEGER NOT NULL,
 vector BLOB NOT NULL, PRIMARY KEY(id,offset)
) WITHOUT ROWID;
CREATE TABLE transcript_semantic_dirty(id INTEGER PRIMARY KEY);
CREATE TRIGGER transcript_semantic_delete AFTER DELETE ON transcript_messages
 BEGIN DELETE FROM transcript_semantic_vectors WHERE id=OLD.id;
       DELETE FROM transcript_semantic_dirty WHERE id=OLD.id; END;
CREATE TRIGGER transcript_semantic_update AFTER UPDATE ON transcript_messages
 BEGIN DELETE FROM transcript_semantic_vectors WHERE id=OLD.id;
       DELETE FROM transcript_semantic_dirty WHERE id=OLD.id;
       INSERT OR IGNORE INTO transcript_semantic_dirty SELECT NEW.id
       WHERE NEW.id<=(SELECT cursor FROM transcript_semantic_meta WHERE singleton=1)
         AND NEW.conversation NOT GLOB 'export-alternates:*'; END;";
const DROP_SCHEMA:&str="
DROP TRIGGER IF EXISTS transcript_semantic_delete;
DROP TRIGGER IF EXISTS transcript_semantic_update;
DROP TABLE IF EXISTS transcript_semantic_vectors;
DROP TABLE IF EXISTS transcript_semantic_dirty;
DROP TABLE IF EXISTS transcript_semantic_meta;";

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Identity{revision:u32,dimensions:usize}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Meta{identity:Identity,cursor:i64,overlapping:bool,paragraph:bool,compact:bool}
impl Meta{
    fn coverage(self)->&'static str{
        if self.paragraph{"paragraph_overlapping"}else if self.overlapping{"overlapping"}else{"legacy_sampled"}
    }
    fn current(self)->bool{
        self.paragraph && self.compact==compact_model(self.identity)
    }
    fn encoding(self)->&'static str{if self.compact{"int8_normalized"}else{"float32_le"}}
}
fn compact_model(identity:Identity)->bool{
    // Enable only for the evaluated 384-dimensional BGE model.
    identity.revision==BGE_REVISION&&identity.dimensions==BGE_DIMENSIONS
}
fn can_compact(m:Meta)->bool{m.paragraph&&!m.compact&&compact_model(m.identity)}
#[derive(Deserialize)]
struct Response{revision:u32,dimensions:usize,vectors:Vec<Vec<f32>>}
type Embeddings = (Identity, Vec<Vec<f32>>);
type QueryCacheKey = [u8;32];
struct Embedder {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    // One query vector belongs to this exact helper lifetime. No raw
    // goal text or archived response is retained.
    cached_query: Option<(QueryCacheKey,Embeddings)>,
}
struct ModelRequest {
    // Keep the gate held until work has settled even if the caller cancels.
    _permit: ModelPermit,
    texts: Vec<String>,
    query: Option<QueryCacheKey>,
    reply: oneshot::Sender<R<Embeddings>>,
}
static MODEL_WORKER: Mutex<Option<mpsc::SyncSender<ModelRequest>>> = Mutex::new(None);
fn bge_home()->R<Option<PathBuf>>{
    let Some(raw)=std::env::var_os("CODEX_FREE_BGE_HOME")else{return Ok(None);};
    let root=PathBuf::from(raw);
    if !root.is_absolute()||!std::fs::symlink_metadata(&root).is_ok_and(|m|m.is_dir()&&!m.file_type().is_symlink()){
        return Err("CODEX_FREE_BGE_HOME must select an existing trusted absolute installation directory".into());
    }
    Ok(Some(root))
}
fn model_name(identity:Identity)->&'static str{
    if identity.revision==BGE_REVISION&&identity.dimensions==BGE_DIMENSIONS{"bge-small-en-v1.5-onnx-int8"}
    else{"apple-nlembedding-en"}
}
impl Embedder{
    fn launch()->R<Self>{
        let mut command=if let Some(root)=bge_home()?{
            let path=root.join(if cfg!(windows){"venv/Scripts/python.exe"}else{"venv/bin/python"});
            if !path.is_file(){return Err("Local BGE isolated Python runtime is missing".into());}
            let mut c=Command::new(path);
            c.args(["-I","-B","-c",include_str!("../packaging/local_bge_embed.py")]).arg(&root)
                .current_dir(&root).env_clear();
            for name in ["SystemRoot","WINDIR","TMPDIR","TMP","TEMP"]{
                if let Some(value)=std::env::var_os(name){c.env(name,value);}
            }
            c
        }else{
            if !cfg!(target_os="macos"){return Err("Local Apple sentence embeddings require the macOS build".into());}
            let mut path:PathBuf=std::env::current_exe().map_err(err)?;
            path.set_file_name("codex-free-nl-embed");
            if !std::fs::symlink_metadata(&path).is_ok_and(|m|m.is_file()){
                return Err("Apple sentence embedding helper is missing; use the bundled macOS release".into());
            }
            Command::new(path)
        };
        Self::spawn(&mut command)
    }
    fn spawn(command: &mut Command) -> R<Self> {
        let mut child=command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .env_remove("DYLD_INSERT_LIBRARIES").env_remove("DYLD_LIBRARY_PATH")
            .kill_on_drop(true).spawn().map_err(|_|"Could not launch local sentence embedding helper")?;
        let input=child.stdin.take().ok_or("Missing embedding helper stdin")?;
        let output=BufReader::new(child.stdout.take().ok_or("Missing embedding helper stdout")?);
        Ok(Self{child,input,output,cached_query:None})
    }
    async fn close(mut self) {
        let _ = self.child.start_kill();
        let _ = timeout(Duration::from_millis(500), self.child.wait()).await;
    }
    async fn encode(&mut self,texts:&[String],query:Option<QueryCacheKey>)->R<Embeddings>{
        if let Some((key,embedding))=&self.cached_query {
            if query==Some(*key){return Ok(embedding.clone());}
        }
        let mut request=serde_json::to_vec(&json!({"texts":texts,"query":query.is_some()})).map_err(err)?;
        request.push(b'\n');
        if request.len()>256*1024{return Err("Embedding input exceeds its byte limit".into());}
        let expected=texts.len();
        let response=timeout(Duration::from_secs(30),async{
            self.input.write_all(&request).await.map_err(|_|"Local embedding helper closed stdin")?;
            self.input.flush().await.map_err(err)?;
            let mut data=Vec::new();
            let n=(&mut self.output).take(RESPONSE_LIMIT+1).read_until(b'\n',&mut data).await.map_err(err)?;
            if n==0||n as u64>RESPONSE_LIMIT||data.last()!=Some(&b'\n'){
                return Err("Local embedding helper returned an incomplete or oversized response".to_owned());
            }
            serde_json::from_slice::<Response>(&data).map_err(|_|"Invalid local embedding response".to_owned())
        }).await.map_err(|_|"Local embedding helper timed out")??;
        let identity=Identity{revision:response.revision,dimensions:response.dimensions};
        if !(16..=2048).contains(&identity.dimensions)||identity.revision==0||identity.revision & LAYOUT_MASK != 0||response.vectors.len()!=expected{
            return Err("Unexpected local embedding identity or result count".into());
        }
        let vectors=response.vectors.into_iter().map(|mut v|{
            if v.len()!=identity.dimensions||v.iter().any(|x|!x.is_finite()){return Err("Invalid local embedding coordinates".into());}
            let norm=v.iter().map(|&x|f64::from(x)*f64::from(x)).sum::<f64>().sqrt();
            if norm<1e-12||!norm.is_finite(){return Err("Degenerate local embedding".into());}
            v.iter_mut().for_each(|x|*x=(f64::from(*x)/norm) as f32);
            Ok(v)
        }).collect::<R<Vec<_>>>()?;
        let embedding=(identity,vectors);
        if let Some(key)=query{
            self.cached_query=Some((key,embedding.clone()));
        }else if self.cached_query.as_ref().is_some_and(|(_,previous)|previous.0!=identity){
            self.cached_query=None;
        }
        Ok(embedding)
    }
}

fn serve_model_requests(
    receiver: mpsc::Receiver<ModelRequest>,
    idle: Duration,
    launch: impl Fn() -> R<Embedder>,
    under_pressure: impl Fn() -> bool,
) {
    let Ok(runtime) = runtime() else { return; };
    let mut model = None::<Embedder>;
    let mut retry_at = Instant::now();
    loop {
        let next = if model.is_some() {
            receiver.recv_timeout(idle)
        } else {
            receiver.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        let request = match next {
            Ok(request) => request,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(model) = model.take() { runtime.block_on(model.close()); }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let ModelRequest { _permit, texts, query, reply } = request;
        if reply.is_closed() { continue; }
        let result = if Instant::now() < retry_at {
            Err("Local embedding model recently failed; retry shortly".into())
        } else {
            let result = runtime.block_on(async {
                if let Some(cached) = &mut model {
                    if cached.child.try_wait().map_err(err)?.is_some() { model = None; }
                }
                if model.is_none() { model = Some(launch()?); }
                model.as_mut().expect("model initialized").encode(&texts, query).await
            });
            if result.is_err() {
                if let Some(model) = model.take() { runtime.block_on(model.close()); }
                retry_at = Instant::now() + MODEL_RETRY;
            }
            result
        };
        if under_pressure() {
            if let Some(model) = model.take() { runtime.block_on(model.close()); }
        }
        drop(_permit);
        let _ = reply.send(result);
    }
    if let Some(model) = model { runtime.block_on(model.close()); }
}

fn model_request(permit: &ModelPermit, texts: &[&str], query: Option<QueryCacheKey>) -> R<oneshot::Receiver<R<Embeddings>>> {
    let (reply, result) = oneshot::channel();
    let mut worker = MODEL_WORKER.lock().map_err(|_| "Local embedding worker unavailable")?;
    if worker.is_none() {
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("codex-free-embeddings".into())
            .spawn(move || serve_model_requests(receiver, MODEL_IDLE, Embedder::launch, crate::resource_pressure::critical)).map_err(err)?;
        *worker = Some(sender);
    }
    let request = ModelRequest { _permit: Arc::clone(permit), texts: texts.iter().map(|text| (*text).to_owned()).collect(), query, reply };
    match worker.as_ref().expect("worker initialized").try_send(request) {
        Ok(()) => Ok(result),
        Err(mpsc::TrySendError::Full(_)) => Err("Local embedding worker busy".into()),
        Err(mpsc::TrySendError::Disconnected(_)) => {
            *worker = None;
            Err("Local embedding worker stopped; retry".into())
        }
    }
}
fn meta(c:&Connection)->R<Option<Meta>>{
    let exists:bool=c.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_semantic_meta')")
        .map_err(err)?.query_row([],|r|r.get(0)).map_err(err)?;
    if !exists{return Ok(None);}
    let state=c.prepare_cached("SELECT model_revision,dimensions,cursor FROM transcript_semantic_meta WHERE singleton=1")
        .map_err(err)?.query_row([],|r|{
            let saved: u32 = r.get(0)?;
            Ok(Meta { identity: Identity { revision: saved & !LAYOUT_MASK, dimensions: r.get(1)? },
                cursor: r.get(2)?, overlapping: saved & OVERLAPPING_LAYOUT != 0,paragraph:saved & PARAGRAPH_LAYOUT !=0,
                compact:saved & COMPACT_LAYOUT !=0 })
        })
        .optional().map_err(err)?;
    if state.is_some_and(|m|m.cursor<0||m.identity.revision==0||!(16..=2048).contains(&m.identity.dimensions)||(m.paragraph&&!m.overlapping)||(m.compact&&(!m.paragraph||!compact_model(m.identity)))){
        return Err("Invalid saved local embedding index metadata".into());
    }
    Ok(state)
}
fn pending(c:&Connection,cursor:i64)->R<bool>{
    c.prepare_cached("SELECT EXISTS(SELECT 1 FROM transcript_semantic_dirty)
        OR EXISTS(SELECT 1 FROM transcript_messages WHERE id>?1 AND conversation NOT GLOB 'export-alternates:*')")
        .map_err(err)?.query_row([cursor],|r|r.get(0)).map_err(err)
}
fn next_chunk(body:&str,start:usize)->(usize,usize){
    let end=body.floor_char_boundary((start+CHUNK).min(body.len()));
    // Isolate substantive newline-delimited paragraphs rather than
    // diluting a short fact with unrelated text before/after it. Coalesce
    // very short lines to avoid a vector per line of source code.
    let midline=start>0&&body.as_bytes()[start-1]!=b'\n';
    if let Some(relative)=body.as_bytes()[start..end].iter().enumerate()
        .find_map(|(i,&b)|(b==b'\n'&&(midline||i>=48)).then_some(i)){
        let boundary=start+relative+1;
        return (boundary,boundary);
    }
    let next=if end==body.len(){end}else{body.ceil_char_boundary(end-CHUNK_OVERLAP)};
    (end,next)
}
fn chunk_iter(body:&str,last_offset:i64)->impl Iterator<Item=(usize,&str)> {
    // The saved offset denotes the last successfully committed chunk, not
    // an arbitrary byte cursor. Its next window is deterministic.
    let mut start=if last_offset<0{0}else{next_chunk(body,last_offset as usize).1};
    std::iter::from_fn(move||{
        while start<body.len(){
            let offset=start;
            let (end,next)=next_chunk(body,start);
            start=next;
            let part=&body[offset..end];
            if !part.trim().is_empty(){return Some((offset,part));}
        }
        None
    })
}
#[cfg(test)]
fn chunks(body:&str)->Vec<(usize,&str)>{chunk_iter(body,-1).collect()}
struct Source{ id:i64, body:String, dirty:bool, last_offset:i64 }

struct Planned<'a> {
    source: &'a Source,
    chunks: Vec<(usize, &'a str)>,
    complete: bool,
}

fn plan(rows: &[Source]) -> Vec<Planned<'_>> {
    let mut remaining = MAX_INPUTS;
    let mut work = Vec::new();
    for source in rows {
        let mut chunks = chunk_iter(&source.body,source.last_offset);
        let selected: Vec<_> = chunks.by_ref().take(remaining).collect();
        remaining -= selected.len();
        let complete = chunks.next().is_none();
        work.push(Planned { source, chunks: selected, complete });
        if remaining == 0 {
            break;
        }
    }
    work
}

// Return false if there is an unread row beyond the byte budget. In that
// case do not advance to newer IDs: a later batch must retry that row.
fn collect_sources(rows:&mut rusqlite::Rows<'_>,dirty:bool,result:&mut Vec<Source>,bytes:&mut usize)->R<bool>{
    while let Some(row)=rows.next().map_err(err)?{
        let body=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        let last_offset:i64=row.get(2).map_err(err)?;
        if body.len()>super::MAX_WEB_TEXT||body.contains('\0')||last_offset< -1||
            (last_offset>=0&&(last_offset as u64>=body.len() as u64||!body.is_char_boundary(last_offset as usize))){
            return Err("Invalid stored transcript for embedding index".into());
        }
        // Admit one oversized (but valid) browser row alone. Otherwise
        // it would permanently block the indexing cursor at this row.
        if !result.is_empty()&&bytes.saturating_add(body.len())>MAX_SOURCE_BYTES{return Ok(false);}
        *bytes+=body.len();
        result.push(Source{id:row.get(0).map_err(err)?,body:body.to_owned(),dirty,last_offset});
    }
    Ok(true)
}

fn batch(cfg:&AppConfig,limit:u32)->R<(Option<Meta>,Vec<Source>)>{
    let Some(c)=archive::open(cfg,false)?else{return Ok((None,Vec::new()));};
    let tx=c.unchecked_transaction().map_err(err)?;
    let state=meta(&tx)?;
    if !present(&tx)?{return Ok((state,Vec::new()));}
    let mut result=Vec::new();
    let mut bytes=0usize;
    let mut dirty_complete=true;
    let overlapping = state.filter(|m| m.current());
    let offset = "COALESCE((SELECT max(e.offset) FROM transcript_semantic_vectors e WHERE e.id=n.id),-1)";
    if overlapping.is_some(){
        let mut q=tx.prepare_cached(&format!("SELECT n.id,n.body,{offset} FROM transcript_semantic_dirty d
           JOIN transcript_messages n ON n.id=d.id WHERE n.conversation NOT GLOB 'export-alternates:*'
           ORDER BY n.id LIMIT ?1")).map_err(err)?;
        dirty_complete=collect_sources(&mut q.query([limit]).map_err(err)?,true,&mut result,&mut bytes)?;
    }
    if dirty_complete&&result.len()<limit as usize{
        let checkpoint = if overlapping.is_some() { offset } else { "-1" };
        let mut q=tx.prepare_cached(&format!("SELECT n.id,n.body,{checkpoint} FROM transcript_messages n WHERE n.id>?1
            AND n.conversation NOT GLOB 'export-alternates:*' ORDER BY n.id LIMIT ?2")).map_err(err)?;
        let mut rest=q.query(params![overlapping.map_or(0,|m|m.cursor),limit as usize-result.len()]).map_err(err)?;
        collect_sources(&mut rest,false,&mut result,&mut bytes)?;
    }
    tx.commit().map_err(err)?;
    Ok((state,result))
}
async fn index(cfg:&AppConfig,limit:u32,pages:u32)->R<Value>{
    enabled(cfg)?;
    if !(1..=16).contains(&limit)||!(1..=64).contains(&pages){return Err("Invalid local embedding batch bounds".into());}
    let permit=model_permit()?;
    let (identity,_)=model_request(&permit,&[],None)?.await.map_err(err)??;
    let mut indexed=0usize;
    let mut chunks_written=0usize;
    for _ in 0..pages{
        let (expected,rows)=batch(cfg,limit)?;
        if expected.is_some_and(|m|m.identity!=identity){return Err("Local model revision changed; drop and rebuild the semantic index".into());}
        if expected.is_some_and(|m| m.current())&&rows.is_empty(){break;}
        let work = plan(&rows);
        let input = work.iter().flat_map(|item| item.chunks.iter().map(|(_, text)| *text)).collect::<Vec<_>>();
        let (returned,vectors)=model_request(&permit,&input,None)?.await.map_err(err)??;
        if identity!=returned{return Err("Local embedding model changed during the batch".into());}
        let mut encoded=vectors.into_iter();
        let mut c=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
        let tx=c.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
        if !present(&tx)?{tx.execute_batch(SCHEMA).map_err(err)?;}
        if meta(&tx)?!=expected{return Err("Semantic index checkpoint changed concurrently".into());}
        let overlapping = expected.filter(|m| m.current());
        if overlapping.is_none(){
            if expected.is_some() {
                tx.execute_batch(DROP_SCHEMA).map_err(err)?;
            }
            tx.execute_batch(INDEX_SCHEMA).map_err(err)?;
            tx.execute("INSERT INTO transcript_semantic_meta VALUES(1,?1,?2,0)",
                params![identity.revision | PARAGRAPH_MASK | if compact_model(identity){COMPACT_LAYOUT}else{0}, identity.dimensions]).map_err(err)?;
        }
        let mut cursor=overlapping.map_or(0,|m|m.cursor);
        for item in work {
            let row = item.source;
            let current: Option<(String, i64)> = tx.prepare_cached("SELECT n.body,COALESCE((SELECT max(e.offset)
                FROM transcript_semantic_vectors e WHERE e.id=n.id),-1) FROM transcript_messages n
                WHERE n.id=?1 AND n.conversation NOT GLOB 'export-alternates:*'")
                .map_err(err)?.query_row([row.id],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
            if !current.as_ref().is_some_and(|(body, offset)| body == &row.body && *offset == row.last_offset) {
                return Err("Transcript or chunk checkpoint changed while indexing; retry the batch".into());
            }
            for (offset,text) in item.chunks {
                let vector=encoded.next().ok_or("Missing chunk embedding")?;
                let bytes=if compact_model(identity){quantize(&vector)?}else{vector.into_iter().flat_map(f32::to_le_bytes).collect::<Vec<_>>()};
                tx.prepare_cached("INSERT INTO transcript_semantic_vectors VALUES(?1,?2,?3,?4)")
                    .map_err(err)?.execute(params![row.id,offset,text.len(),bytes]).map_err(err)?;
                chunks_written+=1;
            }
            if item.complete {
                tx.execute("DELETE FROM transcript_semantic_dirty WHERE id=?1",[row.id]).map_err(err)?;
                if !row.dirty{cursor=cursor.max(row.id);}
                indexed += 1;
            }
        }
        tx.execute("UPDATE transcript_semantic_meta SET cursor=?1 WHERE singleton=1",[cursor]).map_err(err)?;
        tx.commit().map_err(err)?;
        if !pending(&c, cursor)? { break; }
    }
    let mut r=status(cfg)?;
    r["indexed_in_run"]=json!(indexed);r["chunks_in_run"]=json!(chunks_written);
    Ok(r)
}
fn runtime()->R<tokio::runtime::Runtime>{tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(err)}
fn query_cache_key(cfg:&AppConfig,goal:&str)->QueryCacheKey{
    let mut digest=Sha256::new();
    digest.update(cfg.work_dir.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(cfg.memory.dir.as_deref().unwrap_or("").as_bytes());
    digest.update([0]);
    digest.update(goal.as_bytes());
    digest.finalize().into()
}
fn query_embedding(cfg:&AppConfig,permit: &ModelPermit, goal: &str)->R<Embeddings>{
    model_request(permit,&[goal],Some(query_cache_key(cfg,goal)))?.blocking_recv().map_err(err)?
}
pub(super) fn build(cfg:&AppConfig,limit:u32,pages:u32)->R<Value>{runtime()?.block_on(index(cfg,limit,pages))}
pub(super) async fn maintain(cfg:&AppConfig)->R<Option<bool>>{
    if cfg.memory.transcripts_enabled!=Some(true)||(!cfg!(target_os="macos")&&bge_home()?.is_none()){return Ok(None);}
    let state=status(cfg)?;
    if state["exists"]!=true{return Ok(None);}
    if state["requires_rebuild"]==true{return Ok(Some(false));}
    if state["ready"]==true{return Ok(Some(true));}
    if crate::resource_pressure::critical(){return Ok(Some(false));}
    Ok(Some(index(cfg,8,1).await?["ready"]==true))
}
pub(super) fn status(cfg:&AppConfig)->R<Value>{
    let Some(c)=archive::open(cfg,false)?else{return Ok(json!({"exists":false,"ready":false}));};
    let Some(m)=meta(&c)?else{return Ok(json!({"exists":false,"ready":false}));};
    Ok(json!({"exists":true,"ready":m.current()&&!pending(&c,m.cursor)?,"cursor":m.cursor,
        "requires_rebuild":!m.current(),"chunk_coverage":m.coverage(),"vector_encoding":m.encoding(),
        "can_compact_without_embedding":can_compact(m),
        "model":model_name(m.identity),"revision":m.identity.revision,"dimensions":m.identity.dimensions}))
}
// The existing paragraph layout already contains the correct excerpts.
// Convert only the numerical representation, under one atomic SQLite
// transaction. Small keyset pages bound Rust allocations independently
// of archive size. SQLite's rollback journal can grow with the index.
pub(super) fn compact_index(cfg:&AppConfig)->R<Value>{
    enabled(cfg)?;
    let mut c=archive::open(cfg,false)?.ok_or("Semantic index is not enabled")?;
    let m=meta(&c)?.ok_or("Semantic index is not enabled")?;
    if m.compact{return Ok(json!({"converted_vectors":0,"already_compact":true,"embedding_calls":0}));}
    if !can_compact(m){return Err("Only paragraph-aware BGE float32 indexes can be compacted without re-embedding".into());}
    // Reopen under the ordinary archive writer quota and security policy.
    drop(c);
    c=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=c.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    if meta(&tx)?!=Some(m){return Err("Semantic index changed; retry compaction".into());}
    let (count,old_bytes,new_bytes)=compact_vectors(&tx,m.identity.dimensions)?;
    tx.execute("UPDATE transcript_semantic_meta SET model_revision=?1 WHERE singleton=1",
        [m.identity.revision|LAYOUT_MASK]).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(json!({"converted_vectors":count,"embedding_calls":0,"old_vector_bytes":old_bytes,
        "new_vector_bytes":new_bytes,"cursor":m.cursor,"transcripts_removed":0,"vector_encoding":"int8_normalized"}))
}
fn compact_vectors(tx:&rusqlite::Transaction<'_>,dimensions:usize)->R<(u64,u64,u64)>{
    let mut after:Option<(i64,i64)>=None;
    let mut count=0u64;
    loop{
        let page={
            let sql=if after.is_some(){
                "SELECT id,offset,vector FROM transcript_semantic_vectors WHERE (id,offset)>(?1,?2) ORDER BY id,offset LIMIT 128"
            }else{"SELECT id,offset,vector FROM transcript_semantic_vectors ORDER BY id,offset LIMIT 128"};
            let mut stmt=tx.prepare_cached(sql).map_err(err)?;
            let mut rows=if let Some((id,offset))=after{stmt.query(params![id,offset])}else{stmt.query([])}.map_err(err)?;
            let mut page=Vec::new();
            while let Some(row)=rows.next().map_err(err)?{
                let id:i64=row.get(0).map_err(err)?;
                let offset:i64=row.get(1).map_err(err)?;
                let bytes=row.get_ref(2).map_err(err)?.as_blob().map_err(err)?;
                if id<=0||offset<0||bytes.len()!=4*dimensions{return Err("Invalid existing semantic vector".into());}
                let vector=bytes.chunks_exact(4).map(|b|f32::from_le_bytes(b.try_into().expect("four-byte coordinate"))).collect::<Vec<_>>();
                let norm=vector.iter().map(|&x|f64::from(x)*f64::from(x)).sum::<f64>();
                if !norm.is_finite()||(norm-1.0).abs()>0.01{return Err("Invalid existing semantic vector normalization".into());}
                page.push((id,offset,quantize(&vector)?));
            }
            page
        };
        if page.is_empty(){break;}
        let mut update=tx.prepare_cached("UPDATE transcript_semantic_vectors SET vector=?3 WHERE id=?1 AND offset=?2").map_err(err)?;
        for (id,offset,bytes) in page{
            if update.execute(params![id,offset,bytes]).map_err(err)?!=1{return Err("Semantic vector disappeared during compaction".into());}
            after=Some((id,offset));count+=1;
        }
    }
    Ok((count,count*dimensions as u64*4,count*dimensions as u64))
}
pub(super) fn drop_index(cfg:&AppConfig)->R<Value>{
    if status(cfg)?["exists"]!=true{return Ok(json!({"dropped":false}));}
    let mut c=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=c.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    tx.execute_batch(DROP_SCHEMA).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(json!({"dropped":true,"transcripts_removed":0}))
}
fn score(bytes:&[u8],q:&[f32])->R<f32>{
    if bytes.len()!=4*q.len(){return Err("Invalid stored embedding length".into());}
    let mut sum=0f32;
    for (b,&x) in bytes.chunks_exact(4).zip(q){
        let y=f32::from_le_bytes(b.try_into().expect("four-byte vector chunk"));
        if !y.is_finite(){return Err("Invalid stored vector coordinate".into());}
        sum+=x*y;
    }
    Ok(sum.clamp(-1.,1.))
}
fn quantize(vector:&[f32])->R<Vec<u8>>{
    let peak=vector.iter().copied().map(f32::abs).fold(0.0,f32::max);
    if peak<=0.0||!peak.is_finite()||vector.iter().any(|x|!x.is_finite()){
        return Err("Invalid embedding for quantization".into());
    }
    Ok(vector.iter().map(|&x|((x/peak*127.0).round().clamp(-127.,127.) as i8) as u8).collect())
}
// Cosine against the normalized float query. Recover the norm directly
// from the integer coordinates, without allocating a decoded vector or
// storing per-vector floating-point scale metadata.
fn compact_score(bytes:&[u8],q:&[f32])->R<f32>{
    if bytes.len()!=q.len(){return Err("Invalid compact embedding length".into());}
    let mut dot=0f32;
    let mut norm=0i32;
    let mut peak=0i32;
    for (&byte,&x) in bytes.iter().zip(q){
        let y=byte as i8 as i32;
        if y== -128{return Err("Invalid compact embedding coordinate".into());}
        peak=peak.max(y.abs());
        norm+=y*y;
        dot+=x*y as f32;
    }
    if peak!=127{return Err("Invalid compact embedding normalization".into());}
    Ok((dot/(norm as f32).sqrt()).clamp(-1.,1.))
}
#[derive(Clone, Copy)]
struct Hit{ id:i64,offset:usize,len:usize,score:f32 }
impl Hit {
    fn precedes(self, other: Self) -> bool {
        self.score > other.score || (self.score == other.score
            && (self.id > other.id || (self.id == other.id && self.offset < other.offset)))
    }
}

fn retain_conversation_hit(
    candidates: &mut Vec<(String, Hit)>, source: &str, hit: Hit, limit: usize,
) {
    let source = if let Some(index) = candidates.iter().position(|(known, _)| known == source) {
        if !hit.precedes(candidates[index].1) { return; }
        candidates.remove(index).0
    } else {
        if candidates.len() == limit && !hit.precedes(candidates[limit - 1].1) { return; }
        source.to_owned()
    };
    let index = candidates.partition_point(|(_, previous)| previous.precedes(hit));
    candidates.insert(index, (source, hit));
    candidates.truncate(limit);
}

// Reserve repeated cutoff slots for distinct sources with near-tied
// scores. This is a diversity heuristic, not a confidence threshold.
// Never admit a result below the caller's similarity floor (rank_vectors
// filters those before building either shortlist).
const DIVERSITY_MARGIN: f32 = 0.03;

// Keep the strongest scores, every represented source, and survivor order.
fn diversify_cutoff(
    conn: &Connection, hits: &mut Vec<Hit>, candidates: &[(String, Hit)],
) -> R<()> {
    let Some(last) = hits.last() else { return Ok(()); };
    let cutoff = last.score;
    let floor = cutoff - DIVERSITY_MARGIN;
    if !candidates.iter().any(|(_, hit)| hit.score >= floor && last.precedes(*hit)) {
        return Ok(());
    }
    let mut stmt = conn.prepare_cached("SELECT conversation FROM transcript_messages WHERE id=?1").map_err(err)?;
    let sources = hits.iter().map(|hit| stmt.query_row([hit.id], |row| row.get::<_, String>(0)))
        .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
    let mut seen = BTreeSet::new();
    let mut replaceable = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        if !seen.insert(source.as_str()) && hits[index].score == cutoff {
            replaceable.push(index);
        }
    }
    let mut added = Vec::new();
    for (source, hit) in candidates {
        if hit.score <= cutoff && hit.score >= floor && seen.insert(source.as_str()) {
            let Some(index) = replaceable.pop() else { break; };
            hits.remove(index);
            added.push(*hit);
        }
    }
    hits.extend(added);
    Ok(())
}

// Stream rows directly from SQLite. Only the best distinct messages are
// retained, independent of archive size; ties do not depend on scan order.
// Unscoped hybrid can additionally project the conversation and keep a
// bounded source shortlist from the same filtered, read-only scan.
fn rank_vectors(rows:&mut rusqlite::Rows<'_>,q:&[f32],threshold:f32,limit:usize,compact:bool,
    diversity:Option<&Connection>,mut assistant:Option<(&Connection,&mut Option<Hit>)>)->R<(Vec<Hit>,usize,bool)>{
    let mut hits=Vec::<Hit>::with_capacity(limit+1);
    let mut sources = Vec::new();
    let mut scanned=0usize;
    let mut clipped=false;
    while let Some(row)=rows.next().map_err(err)?{
        scanned+=1;
        let id:i64=row.get(0).map_err(err)?;
        let bytes=row.get_ref(3).map_err(err)?.as_blob().map_err(err)?;
        let similarity=if compact{compact_score(bytes,q)?}else{score(bytes,q)?};
        if similarity<threshold{continue;}
        let offset:usize=row.get(1).map_err(err)?;
        // Complete unscoped automatic and hybrid scans may retain one additional
        // strong assistant candidate. Score each vector only once; the
        // optional role column is read only for competitive candidates.
        if similarity>=AUTOMATIC_STRONG_SCORE && let Some((conn,best))=assistant.as_mut(){
            let hit=Hit{id,offset,len:row.get(2).map_err(err)?,score:similarity};
            let role_col=4+usize::from(diversity.is_some());
            if best.is_none_or(|old|hit.precedes(old)) && row.get::<_,bool>(role_col).map_err(err)?{
                let conversation=row.get_ref(role_col+1).map_err(err)?.as_str().map_err(err)?;
                let message=row.get_ref(role_col+2).map_err(err)?.as_str().map_err(err)?;
                if !super::browser_revision_ambiguity(conn,conversation,message)?{
                    **best=Some(hit);
                }
            }
        }
        if diversity.is_some() && (hits.len() < limit || similarity >= hits[limit - 1].score - DIVERSITY_MARGIN) {
            let source = row.get_ref(4).map_err(err)?.as_str().map_err(err)?;
            let hit = Hit { id, offset, len: row.get(2).map_err(err)?, score: similarity };
            retain_conversation_hit(&mut sources, source, hit, limit);
        }
        if let Some(index)=hits.iter().position(|h|h.id==id){
            let existing=&hits[index];
            if existing.score>similarity||(existing.score==similarity&&existing.offset<=offset){continue;}
            hits.remove(index);
        }else if hits.len()==limit{
            // A distinct above-threshold message did not fit, even if
            // it displaces another candidate. Further chunks of a
            // retained message do not count as extra candidates.
            clipped=true;
            if !hits.last().is_some_and(|h|similarity>h.score||(similarity==h.score&&id>h.id)){continue;}
        }
        // Keep the bounded top list sorted by insertion rather than
        // sorting the whole list for each improved chunk.
        let index=hits.partition_point(|h|h.score>similarity||(h.score==similarity&&h.id>id));
        hits.insert(index,Hit{id,offset,len:row.get(2).map_err(err)?,score:similarity});
        hits.truncate(limit);
    }
    if let Some(conn) = diversity.filter(|_| clipped) {
        diversify_cutoff(conn, &mut hits, &sources)?;
    }
    Ok((hits,scanned,clipped))
}

enum RecallMode { Explicit, Automatic, Hybrid }

pub(crate) fn recall(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    recall_impl(cfg,args,RecallMode::Explicit)
}
pub(super) fn recall_for_hybrid(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    recall_impl(cfg,args,RecallMode::Hybrid)
}

// Automatic fallback must never turn a normal continuation into an
// unbounded model/index scan. Larger archives use a disclosed recent
// window, while explicit recall still covers the complete eligible index.
const AUTOMATIC_SCAN_CAP:usize=8192;
const AUTOMATIC_RECENT_KEY_SLACK:usize=4096;
const AUTOMATIC_OLDER_MESSAGES:usize=32;
const AUTOMATIC_OLDER_CHUNKS_PER_MESSAGE:usize=32;
const AUTOMATIC_STRONG_SCORE:f32=0.65;

fn recent_boundary(conn:&Connection,cursor:i64,limit:usize)->R<Option<(i64,i64)>>{
    let mut stmt=conn.prepare_cached("SELECT id,offset FROM transcript_semantic_vectors WHERE id<=?1 ORDER BY id DESC,offset DESC LIMIT 2 OFFSET ?2").map_err(err)?;
    let mut rows=stmt.query(params![cursor,limit-1]).map_err(err)?;
    boundary_with_lookahead(&mut rows)
}

fn boundary_with_lookahead(rows:&mut rusqlite::Rows<'_>)->R<Option<(i64,i64)>>{
    let first=rows.next().map_err(err)?.map(|row|Ok::<_,String>((row.get::<_,i64>(0).map_err(err)?,row.get::<_,i64>(1).map_err(err)?))).transpose()?;
    Ok(if rows.next().map_err(err)?.is_some(){first}else{None})
}

fn automatic_boundary(conn:&Connection,eligible:&str,conversation:Option<&str>,
    cursor:i64,limit:usize,revisions_present:bool)->R<Option<(i64,i64)>>{
    let ordinary=recent_boundary(conn,cursor,limit)?;
    if ordinary.is_none() { return Ok(None); }
    let may_exclude=conversation.is_some() || revisions_present ||
        conn.query_row("SELECT EXISTS(SELECT 1 FROM transcript_semantic_dirty)",[],|r|r.get::<_,bool>(0)).map_err(err)?;
    if !may_exclude { return Ok(ordinary); }

    // Current-revision or dirty records can occupy raw keys without
    // consuming any scores. Recover those slots within a fixed metadata
    // horizon. Keep reporting partial coverage when earlier keys exist
    // beyond the horizon, even if it did not supply a full eligible page.
    let horizon=recent_boundary(conn,cursor,limit+AUTOMATIC_RECENT_KEY_SLACK)?;
    let lower=if horizon.is_some(){" AND (e.id,e.offset)>=(?3,?4)"}else{""};
    let sql=format!("SELECT e.id,e.offset {eligible}{lower}
        ORDER BY e.id DESC,e.offset DESC LIMIT 2 OFFSET ?5");
    let mut stmt=conn.prepare_cached(&sql).map_err(err)?;
    let (id,offset)=horizon.unzip();
    let mut rows=stmt.query(params![conversation,cursor,id,offset,limit-1]).map_err(err)?;
    Ok(boundary_with_lookahead(&mut rows)?.or(horizon))
}

// Reserve a small, query-directed lane for older evidence. FTS supplies
// candidate IDs only; embedding scores still decide whether to admit them.
// A per-message cap prevents one enormous transcript from consuming the
// entire lane. The recent lane keeps every unused scoring slot.
fn rank_older_candidates(conn:&Connection,goal:&str,conversation:Option<&str>,before_id:i64,revisions:&str,
    q:&[f32],threshold:f32,compact:bool)->R<(Vec<Hit>,usize)>{
    let Ok(terms)=crate::context_goal::terms(goal)else{return Ok((Vec::new(),0));};
    let scope=if conversation.is_some(){"n.conversation=?2"}else{"?2 IS NULL AND n.conversation NOT GLOB 'export-alternates:*'"};
    let sql=format!("SELECT n.id FROM transcript_fts JOIN transcript_messages n ON n.id=transcript_fts.rowid
        WHERE transcript_fts MATCH ?1 AND {scope}{revisions} AND n.id<?3
        AND NOT EXISTS(SELECT 1 FROM transcript_semantic_dirty d WHERE d.id=n.id)
        AND EXISTS(SELECT 1 FROM transcript_semantic_vectors e WHERE e.id=n.id)
        ORDER BY transcript_fts.rank ASC,n.id DESC LIMIT ?4");
    let mut stmt=conn.prepare_cached(&sql).map_err(err)?;
    let ids=stmt.query_map(params![super::transcript_rank::fts_phrase(&terms," OR "),conversation,before_id,AUTOMATIC_OLDER_MESSAGES],|r|r.get::<_,i64>(0)).map_err(err)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
    drop(stmt);
    let mut stmt=conn.prepare_cached("SELECT id,offset,len,vector FROM transcript_semantic_vectors WHERE id=?1 ORDER BY offset LIMIT ?2").map_err(err)?;
    let mut large=conn.prepare_cached("SELECT offset FROM transcript_semantic_vectors WHERE id=?1 ORDER BY offset LIMIT 1 OFFSET ?2").map_err(err)?;
    let mut body_stmt=conn.prepare_cached("SELECT body FROM transcript_messages WHERE id=?1").map_err(err)?;
    let mut near=conn.prepare_cached("SELECT offset FROM transcript_semantic_vectors WHERE id=?1 AND offset<=?2 ORDER BY offset DESC LIMIT 1").map_err(err)?;
    let mut selected=conn.prepare_cached("SELECT * FROM (SELECT id,offset,len,vector FROM transcript_semantic_vectors WHERE id=?1 ORDER BY offset LIMIT 8) UNION ALL SELECT * FROM (SELECT id,offset,len,vector FROM transcript_semantic_vectors WHERE id=?1 AND offset>=?2 ORDER BY offset LIMIT ?3)").map_err(err)?;
    let windows=super::transcript_rank::EvidenceWindows::new(&terms,Some(goal))?;
    let mut hits=Vec::new();let mut scanned=0;
    for id in ids{
        // For long older records, find a joint lexical span in original
        // coordinates. Preserve the first eight chunks and spend the other
        // slots on a late passage, not merely the first 32 offsets.
        let mut late=None;
        if let Some(boundary)=large.query_row(params![id,AUTOMATIC_OLDER_CHUNKS_PER_MESSAGE],|r|r.get::<_,usize>(0)).optional().map_err(err)?{
            let mut source=body_stmt.query([id]).map_err(err)?;
            if let Some(row)=source.next().map_err(err)?{
                let body=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
                if body.len()<=super::MAX_WEB_TEXT{
                    if let Some((start,_))=windows.best_span(body,CHUNK) {
                        if start>=boundary {
                            let offset=near.query_row(params![id,start],|r|r.get::<_,usize>(0)).optional().map_err(err)?;
                            // Boundary is the first excluded chunk. The
                            // lanes cannot overlap even on short paragraphs.
                            late=offset.filter(|v|*v>=boundary);
                        }
                    }
                }
            }
        }
        let mut rows=if let Some(offset)=late{
            selected.query(params![id,offset,AUTOMATIC_OLDER_CHUNKS_PER_MESSAGE-8])
        }else{stmt.query(params![id,AUTOMATIC_OLDER_CHUNKS_PER_MESSAGE])}.map_err(err)?;
        let (best,count,_)=rank_vectors(&mut rows,q,threshold,1,compact,None,None)?;
        hits.extend(best);scanned+=count;
    }
    Ok((hits,scanned))
}
// Scores below the strong floor are admitted only as a single, separated
// candidate for the calibrated BGE backend. This is not answer confidence.
fn automatic_bge_candidates(hits:&mut Vec<Hit>){
    let Some(first)=hits.first() else{return;};
    if first.score>=AUTOMATIC_STRONG_SCORE{
        hits.retain(|hit|hit.score>=AUTOMATIC_STRONG_SCORE);
    }else if first.score>=BGE_THRESHOLD && first.score-hits.get(1).map_or(BGE_THRESHOLD,|hit|hit.score)>=0.03{
        hits.truncate(1);
    }else{hits.clear();}
}
pub(super) fn recall_automatic(cfg:&AppConfig,goal:&str)->R<(String,bool)>{
    if cfg.memory.automatic_semantic_recall!=Some(true)||crate::resource_pressure::critical(){
        return Err("Automatic semantic recall disabled or under memory pressure".into());
    }
    recall_impl(cfg,&json!({"scope":"semantic","goal":goal,"limit":2}),RecallMode::Automatic)
}
fn recall_impl(cfg:&AppConfig,args:&Value,mode:RecallMode)->R<(String,bool)>{
    recall_impl_with(cfg,args,mode,|permit,goal|query_embedding(cfg,permit,goal))
}
fn recall_impl_with(cfg:&AppConfig,args:&Value,mode:RecallMode,
    embed:impl FnOnce(&ModelPermit,&str)->R<Embeddings>)->R<(String,bool)>{
    enabled(cfg)?;
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"goal"|"conversation"|"limit"|"minimum_similarity"|"output_tokens"))){
        return Err("Semantic recall accepts only goal, exact optional conversation, threshold, limit and output budget".into());
    }
    let goal=args["goal"].as_str().filter(|s|!s.trim().is_empty()&&s.len()<=4096&&!s.contains('\0'))
        .ok_or("Semantic goal must contain 1..4096 UTF-8 bytes without NUL")?;
    let conversation=super::optional_label(args,"conversation")?;
    if conversation.is_some_and(|id|id.starts_with("export-alternates:")){
        return Err("Semantic lookup does not index alternate-branch archives".into());
    }
    let limit=args.get("limit").map(|v|v.as_u64().filter(|n|(1..=16).contains(n)).ok_or("Semantic limit must be 1..16"))
        .transpose()?.unwrap_or(5) as usize;
    let automatic=matches!(mode,RecallMode::Automatic);
    let diverse=matches!(mode,RecallMode::Hybrid)&&conversation.is_none()&&limit>1;
    let requested_threshold=args.get("minimum_similarity").map(|v|v.as_f64().filter(|x|(0.0..=1.0).contains(x))
        .ok_or("Minimum similarity must be between 0 and 1")).transpose()?;
    let c=archive::open(cfg,false)?.ok_or("Semantic index is not enabled")?;
    let expected=meta(&c)?.ok_or("Semantic index is not enabled; explicitly build it first")?;
    if automatic {
        if !expected.current(){return Err("Automatic recall requires the current index layout".into());}
        let nonempty:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM transcript_semantic_vectors)",[],|r|r.get(0)).map_err(err)?;
        if !nonempty{return Err("Automatic semantic index is empty".into());}
    }
    drop(c);
    let bge=model_name(expected.identity)=="bge-small-en-v1.5-onnx-int8";
    if bge!=bge_home()?.is_some(){return Err("Configured embedding backend does not match the saved index; explicitly rebuild derived vectors to switch models".into());}
    let threshold=requested_threshold.map(|v|v as f32).unwrap_or(if bge{BGE_THRESHOLD}else if automatic{AUTOMATIC_STRONG_SCORE}else{0.45});
    let permit = model_permit()?;
    let (identity,mut vectors)=embed(&permit,goal)?;
    if identity!=expected.identity{return Err("Local model changed; rebuild the semantic index".into());}
    let q=vectors.pop().ok_or("Missing query embedding")?;
    let c=archive::open(cfg,false)?.ok_or("Semantic archive unavailable")?;
    let tx=c.unchecked_transaction().map_err(err)?;
    let current=meta(&tx)?.ok_or("Semantic index no longer exists")?;
    if current.identity!=identity || current.overlapping!=expected.overlapping||current.paragraph!=expected.paragraph||current.compact!=expected.compact{return Err("Semantic index changed during lookup".into());}
    let filtered=if conversation.is_some(){"n.conversation=?1"}else{"?1 IS NULL"};
    let revisions=policy::current_filter(&tx)?;
    let join=if automatic{"CROSS JOIN"}else{"JOIN"};
    let eligible=format!("FROM transcript_semantic_vectors e {join} transcript_messages n ON n.id=e.id
        WHERE {filtered}{revisions} AND e.id<=?2
        AND NOT EXISTS(SELECT 1 FROM transcript_semantic_dirty d WHERE d.id=e.id)");
    // Seek on the composite index instead of sorting or materializing
    // vectors. The metadata preflight and scoring share one snapshot.
    let cutoff=|limit|automatic_boundary(&tx,&eligible,conversation,current.cursor,limit,!revisions.is_empty());
    let mut boundary=if automatic{cutoff(AUTOMATIC_SCAN_CAP)?}else{None};
    let partial=boundary.is_some();
    // The margin between candidates in a partial window is not global
    // evidence of separation. Require the existing strong floor instead.
    let threshold=if partial{threshold.max(AUTOMATIC_STRONG_SCORE)}else{threshold};
    let (older_hits,older_scanned)=if let Some((id,_))=boundary{
        rank_older_candidates(&tx,goal,conversation,id,&revisions,&q,threshold,current.compact)?
    }else{(Vec::new(),0)};
    let recent_budget=AUTOMATIC_SCAN_CAP-older_scanned;
    if older_scanned!=0{boundary=cutoff(recent_budget)?;}
    let reserve_assistant=(automatic||diverse)&&!partial&&conversation.is_none()&&limit>1;
    let sources=if diverse{",n.conversation"}else{""};
    let roles=if reserve_assistant{",n.role='assistant',n.conversation,n.message_id"}else{""};
    let mut sql=format!("SELECT e.id,e.offset,e.len,e.vector{sources}{roles} {eligible}");
    if partial{sql.push_str(" AND (e.id,e.offset)>=(?3,?4)");}
    if automatic{sql.push_str(&format!(" LIMIT {}",recent_budget+1));}
    let mut stmt=tx.prepare_cached(&sql).map_err(err)?;
    let mut rows=if let Some((id,offset))=boundary{stmt.query(params![conversation,current.cursor,id,offset])}else{stmt.query(params![conversation,current.cursor])}.map_err(err)?;
    let mut best_assistant=None;
    let (mut hits,recent_scanned,mut clipped)=rank_vectors(&mut rows,&q,threshold,limit,current.compact,
        if diverse{Some(&tx)}else{None},reserve_assistant.then_some((&tx,&mut best_assistant)))?;
    let scanned=recent_scanned+older_scanned;
    if automatic&&scanned>AUTOMATIC_SCAN_CAP{return Err("Automatic semantic scan cap exceeded".into());}
    if !older_hits.is_empty(){
        hits.extend(older_hits);
        hits.sort_unstable_by(|a,b|b.score.total_cmp(&a.score).then_with(||b.id.cmp(&a.id)).then_with(||a.offset.cmp(&b.offset)));
        clipped|=hits.len()>limit;hits.truncate(limit);
    }
    if automatic&&bge&&!partial&&requested_threshold.is_none(){automatic_bge_candidates(&mut hits);}
    drop(rows);drop(stmt);
    let mut rescued=None;
    // If the strongest assistant is absent from a full top page, the
    // page was crowded out by higher-scoring user turns. Keep the best
    // user evidence and reserve one answer-shaped candidate. This
    // changes automatic and unscoped hybrid ranking, not similarity or
    // the threshold. Hybrid already admits diverse sources, so rescue
    // only when its entire retained semantic page consists of user turns.
    if let Some(hit)=best_assistant.filter(|h|hits.len()==limit&&!hits.iter().any(|old|old.id==h.id)){
        let (conversation,message):(String,String)=tx.query_row(
            "SELECT conversation,message_id FROM transcript_messages WHERE id=?1",[hit.id],
            |r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?;
        let mut question_only=true;
        if diverse {
            let mut role=tx.prepare_cached("SELECT role='user' FROM transcript_messages WHERE id=?1").map_err(err)?;
            for old in &hits {
                if !role.query_row([old.id],|r|r.get::<_,bool>(0)).map_err(err)? {
                    question_only=false;
                    break;
                }
            }
        }
        if question_only&&!super::browser_revision_ambiguity(&tx,&conversation,&message)?{
            hits.pop();
            hits.insert(0,hit);
            rescued=Some(hit.id);
            clipped=true;
        }
    }
    let lag=!current.current() || pending(&tx,current.cursor)?;
    let mut items=Vec::new();
    let ceiling=archive::page_budget(cfg);
    for hit in hits{
        let mut stmt=tx.prepare_cached("SELECT conversation,message_id,role,body FROM transcript_messages WHERE id=?1").map_err(err)?;
        let mut rows=stmt.query([hit.id]).map_err(err)?;
        let row=rows.next().map_err(err)?.ok_or("Missing original transcript")?;
        let conversation=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
        let id=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        let role=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
        let body=row.get_ref(3).map_err(err)?.as_str().map_err(err)?;
        super::label(conversation)?;super::label(id)?;
        if !matches!(role,"user"|"assistant")||body.len()>super::text_limit(conversation)||body.contains('\0'){
            return Err("Invalid original transcript in semantic index".into());
        }
        let end=hit.offset.checked_add(hit.len).ok_or("Invalid stored excerpt offset")?;
        let excerpt=body.get(hit.offset..end).ok_or("Invalid stored excerpt boundaries")?;
        if excerpt.len()>CHUNK{return Err("Invalid stored excerpt length".into());}
        let mut item=json!({"conversation":conversation,"message_id":id,"role":role,
            "excerpt":excerpt,"excerpt_offset":hit.offset,"match_kind":"local_sentence_embedding","score":hit.score});
        if rescued==Some(hit.id){item["assistant_candidate_rescue"]=json!(true);}
        if super::browser_revision_ambiguity(&tx,conversation,id)?{
            item["browser_revision_order_unverified"]=json!(true);
        }
        items.push(item);
    }
    tx.commit().map_err(err)?;
    let mut output_clipped=false;
    let mut report=json!({"scope":"semantic","messages":items,"embedding_revision":identity.revision,"embedding_model":model_name(identity),
        "chunk_coverage":current.coverage(),"vector_encoding":current.encoding(),
        "index_pending":lag,"scanned_chunks":scanned,"candidate_limit_reached":clipped,
        "candidate_scope_incomplete":partial,"scan_scope":if older_scanned>0{"recent_and_lexical_candidates"}else if partial{"recent_index_window"}else{"eligible_index"},
        "older_candidate_chunks":older_scanned,
        "evidence_status":"retrieved_candidates_not_verified_answers",
        "output_truncated":false,"minimum_similarity":threshold});
    loop{
        let result=report.to_string();
        if json_payload_bytes(&result)<=ceiling{return Ok((result,clipped||output_clipped||partial));}
        if report["messages"].as_array_mut().expect("array assigned above").pop().is_none(){return Err("Semantic response exceeds output budget".into());}
        output_clipped=true;
        report["output_truncated"]=json!(true);
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    static RECALL_FIXTURE_LOCK: Mutex<()> = Mutex::new(());
    #[test]
    fn automatic_bge_rejects_ambiguous_weaker_candidates(){
        let hit=|id,score|Hit{id,offset:0,len:1,score};
        let mut strong=vec![hit(1,0.70),hit(2,0.61)];
        automatic_bge_candidates(&mut strong);assert_eq!(strong.len(),1);
        let mut separated=vec![hit(1,0.61),hit(2,0.54)];
        automatic_bge_candidates(&mut separated);assert_eq!(separated.len(),1);assert_eq!(separated[0].id,1);
        let mut ambiguous=vec![hit(1,0.61),hit(2,0.60)];
        automatic_bge_candidates(&mut ambiguous);assert!(ambiguous.is_empty());
        let mut weak=vec![hit(1,0.51)];
        automatic_bge_candidates(&mut weak);assert!(weak.is_empty());
        let mut both=vec![hit(1,0.72),hit(2,0.67)];
        automatic_bge_candidates(&mut both);assert_eq!(both.len(),2);
    }
    #[test]
    fn automatic_semantic_reserves_a_strong_assistant_behind_question_echoes(){
        let _guard=RECALL_FIXTURE_LOCK.lock().unwrap();
        let(_root,cfg)=super::super::tests::fixture();
        let body="The foreground event loop was blocked by synchronous file writes.";
        super::super::import(&cfg,"answer",&[super::super::Message{
            message_id:"answer".into(),role:"assistant".into(),text:body.into()}],"earlier").unwrap();
        let question="Why did the interface stop responding?";
        super::super::import(&cfg,"questions",&(0..16).map(|i|super::super::Message{
            message_id:format!("q{i}"),role:"user".into(),text:question.into()
        }).collect::<Vec<_>>(),"later").unwrap();
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute_batch(INDEX_SCHEMA).unwrap();
        let bge=bge_home().unwrap().is_some();
        let identity=if bge{Identity{revision:BGE_REVISION,dimensions:BGE_DIMENSIONS}}else{Identity{revision:1,dimensions:16}};
        let layout=if bge{LAYOUT_MASK}else{PARAGRAPH_MASK};
        c.execute("INSERT INTO transcript_semantic_meta VALUES(1,?1,?2,17)",params![identity.revision|layout,identity.dimensions]).unwrap();
        let mut query=vec![0.;identity.dimensions];query[0]=1.;
        let encode=|vector:&[f32]|if bge{quantize(vector).unwrap()}else{vector.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>()};
        let mut answer=query.clone();answer[0]=0.8;answer[1]=0.6;
        c.execute("INSERT INTO transcript_semantic_vectors VALUES(1,0,?1,?2)",params![body.len(),encode(&answer)]).unwrap();
        for id in 2..=17{
            c.execute("INSERT INTO transcript_semantic_vectors VALUES(?1,0,?2,?3)",params![id,question.len(),encode(&query)]).unwrap();
        }
        let args=json!({"goal":question,"limit":2});
        let run=|mode|->Value{
            let (page,_)=recall_impl_with(&cfg,&args,mode,|_,_|Ok((identity,vec![query.clone()]))).unwrap();
            serde_json::from_str(&page).unwrap()
        };
        let automatic=run(RecallMode::Automatic);
        assert_eq!(automatic["scanned_chunks"],17);
        assert_eq!(automatic["messages"][0]["excerpt"],body,"{automatic}");
        assert_eq!(automatic["messages"][0]["assistant_candidate_rescue"],true);
        assert_eq!(automatic["messages"][1]["role"],"user");
        let hybrid=run(RecallMode::Hybrid);
        assert_eq!(hybrid["scanned_chunks"],17);
        assert_eq!(hybrid["messages"][0]["excerpt"],body,"{hybrid}");
        assert_eq!(hybrid["messages"][0]["assistant_candidate_rescue"],true);
        assert_eq!(hybrid["messages"][1]["role"],"user");
        assert!(run(RecallMode::Explicit)["messages"].as_array().unwrap().iter().all(|r|r["role"]=="user"));
        answer[0]=0.6;answer[1]=0.8;
        c.execute("UPDATE transcript_semantic_vectors SET vector=?1 WHERE id=1",[encode(&answer)]).unwrap();
        assert!(run(RecallMode::Automatic)["messages"].as_array().unwrap().iter().all(|r|r["role"]=="user"),
            "do not relax the strong semantic floor");
        assert!(run(RecallMode::Hybrid)["messages"].as_array().unwrap().iter().all(|r|r["role"]=="user"),
            "hybrid must also preserve the strong rescue floor");
        c.execute("UPDATE transcript_semantic_vectors SET vector=?1 WHERE id=1",[encode(&query)]).unwrap();
        c.execute("INSERT INTO transcript_semantic_dirty VALUES(1)",[]).unwrap();
        assert!(run(RecallMode::Automatic)["messages"].as_array().unwrap().iter().all(|r|r["role"]=="user"),
            "dirty derived vectors cannot recover evidence");
        assert!(run(RecallMode::Hybrid)["messages"].as_array().unwrap().iter().all(|r|r["role"]=="user"),
            "hybrid must not rescue dirty derived vectors");

        // A stronger but ambiguous browser revision must not prevent
        // recovery of the clean answer behind the question-only page.
        c.execute("DELETE FROM transcript_semantic_dirty WHERE id=1",[]).unwrap();
        answer[0]=0.8;answer[1]=0.6;
        c.execute("UPDATE transcript_semantic_vectors SET vector=?1 WHERE id=1",[encode(&answer)]).unwrap();
        let chat="web-visible:01234567-89ab-cdef-0123-456789abcdef";
        let prefix="abcdef01-2345-6789-abcd-ef0123456789";
        let revisions=[super::super::Message{message_id:format!("{prefix}-{}","a".repeat(64)),role:"assistant".into(),text:"First competing revision.".into()},
            super::super::Message{message_id:format!("{prefix}-{}","b".repeat(64)),role:"assistant".into(),text:"Second competing revision.".into()}];
        super::super::import(&cfg,chat,&revisions,"later").unwrap();
        let mut competing=query.clone();competing[0]=0.9;competing[1]=(1.0f32-0.9*0.9).sqrt();
        for (i,revision) in revisions.iter().enumerate(){
            c.execute("INSERT INTO transcript_semantic_vectors VALUES(?1,0,?2,?3)",params![18+i,revision.text.len(),encode(&competing)]).unwrap();
        }
        c.execute("UPDATE transcript_semantic_meta SET cursor=19",[]).unwrap();
        let recovered=run(RecallMode::Automatic);
        assert_eq!(recovered["messages"][0]["excerpt"],body,"{recovered}");
        assert_eq!(recovered["messages"][0]["assistant_candidate_rescue"],true);
    }
    #[test]
    fn automatic_recall_preflight_and_bounded_scoring(){
        let _guard = RECALL_FIXTURE_LOCK.lock().unwrap();
        let(_root,mut cfg)=super::super::tests::fixture();
        cfg.memory.automatic_semantic_recall=Some(true);
        let args=json!({"goal":"synthetic investigation","limit":2,"minimum_similarity":0.65});
        let never=|_:&ModelPermit,_:&str|->R<Embeddings>{panic!("model started without a supported bounded index")};
        assert!(recall_impl_with(&cfg,&args,RecallMode::Automatic,never).is_err());
        let text="Historical synthetic evidence.";
        super::super::import(&cfg,"old",&[super::super::Message{message_id:"m".into(),role:"assistant".into(),text:text.into()}],"now").unwrap();
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute_batch(INDEX_SCHEMA).unwrap();
        let bge=bge_home().unwrap().is_some();
        let identity=if bge{Identity{revision:BGE_REVISION,dimensions:BGE_DIMENSIONS}}else{Identity{revision:1,dimensions:16}};
        let layout=if bge{LAYOUT_MASK}else{PARAGRAPH_MASK};
        c.execute("INSERT INTO transcript_semantic_meta VALUES(1,?1,?2,1)",params![identity.revision|layout,identity.dimensions]).unwrap();
        assert!(recall_impl_with(&cfg,&args,RecallMode::Automatic,never).is_err(),"empty index must not launch model");
        let mut query=vec![0.;identity.dimensions];query[0]=1.;
        let vector=if bge{quantize(&query).unwrap()}else{query.iter().flat_map(|v|v.to_le_bytes()).collect()};
        c.execute("INSERT INTO transcript_semantic_vectors VALUES(1,0,?1,?2)",params![text.len(),vector]).unwrap();
        let (page,more)=recall_impl_with(&cfg,&args,RecallMode::Automatic,|_,goal|{
            assert_eq!(goal,"synthetic investigation");Ok((identity,vec![query.clone()]))
        }).unwrap();
        let page:Value=serde_json::from_str(&page).unwrap();
        assert!(!more);assert_eq!(page["scanned_chunks"],1);
        assert_eq!(page["messages"][0]["excerpt"],text);
        assert_eq!(page["messages"][0]["match_kind"],"local_sentence_embedding");
        let recent="Recent synthetic evidence.";
        super::super::import(&cfg,"middle",&[super::super::Message{message_id:"m".into(),role:"assistant".into(),text:"x".repeat(AUTOMATIC_SCAN_CAP)}],"now").unwrap();
        super::super::import(&cfg,"recent",&[super::super::Message{message_id:"m".into(),role:"assistant".into(),text:recent.into()}],"now").unwrap();
        let mut other=vec![0.;identity.dimensions];other[1]=1.;
        let other=if bge{quantize(&other).unwrap()}else{other.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>()};
        c.execute("WITH RECURSIVE offsets(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM offsets WHERE n+1<?1) INSERT INTO transcript_semantic_vectors SELECT 2,n,1,?2 FROM offsets",params![AUTOMATIC_SCAN_CAP,other]).unwrap();
        c.execute("INSERT INTO transcript_semantic_vectors VALUES(3,0,?1,?2)",params![recent.len(),vector]).unwrap();
        c.execute("UPDATE transcript_semantic_meta SET cursor=3",[]).unwrap();
        let (page,more)=recall_impl_with(&cfg,&args,RecallMode::Automatic,|_,_|Ok((identity,vec![query.clone()]))).unwrap();
        let page:Value=serde_json::from_str(&page).unwrap();
        assert!(more);assert!(page["candidate_scope_incomplete"]==true);assert_eq!(page["scanned_chunks"],AUTOMATIC_SCAN_CAP);
        assert_eq!(page["messages"][0]["excerpt"],recent);
        assert!(page["messages"].as_array().unwrap().iter().any(|r|r["excerpt"]==text),"older relevant evidence should remain eligible for bounded automatic recall");
        assert_eq!(page["scan_scope"],"recent_and_lexical_candidates");
        assert_eq!(page["older_candidate_chunks"],1);
        let (page,_)=recall_impl_with(&cfg,&args,RecallMode::Explicit,|_,_|Ok((identity,vec![query.clone()]))).unwrap();
        let page:Value=serde_json::from_str(&page).unwrap();
        assert_eq!(page["scanned_chunks"],AUTOMATIC_SCAN_CAP+2);assert!(page["messages"].as_array().unwrap().iter().any(|r|r["excerpt"]==text));
        let unrelated=json!({"goal":"unmatched nebula", "limit":2,"minimum_similarity":0.65});
        let (page,_)=recall_impl_with(&cfg,&unrelated,RecallMode::Automatic,|_,_|Ok((identity,vec![query.clone()]))).unwrap();
        let page:Value=serde_json::from_str(&page).unwrap();
        assert_eq!(page["older_candidate_chunks"],0);assert_eq!(page["scan_scope"],"recent_index_window");
        assert_eq!(page["scanned_chunks"],AUTOMATIC_SCAN_CAP);
        c.execute("INSERT INTO transcript_semantic_dirty VALUES(1)",[]).unwrap();
        let (page,_)=recall_impl_with(&cfg,&args,RecallMode::Automatic,|_,_|Ok((identity,vec![query]))).unwrap();
        let page:Value=serde_json::from_str(&page).unwrap();
        assert_eq!(page["older_candidate_chunks"],0);
        assert!(!page["messages"].as_array().unwrap().iter().any(|r|r["excerpt"]==text));
    }
    #[test]
    fn automatic_recent_window_recovers_slots_used_by_excluded_vectors() {
        let _guard=RECALL_FIXTURE_LOCK.lock().unwrap();
        let (_root,cfg)=super::super::tests::fixture();
        let old="The pixels were kept intact past the fence.";
        let latest="Current unrelated schedule.";
        let raw_cap=AUTOMATIC_SCAN_CAP+AUTOMATIC_RECENT_KEY_SLACK;
        for (source,id,body) in [
            ("older","kept",old.to_owned()),
            ("obsolete","gone","x".repeat(raw_cap+2)),
            ("dirty","unbuilt","y".to_owned()),
            ("newer","current",latest.to_owned()),
        ] {
            super::super::import(&cfg,source,&[super::super::Message{
                message_id:id.into(),role:"assistant".into(),text:body,
            }],"now").unwrap();
        }
        policy::declare(&cfg,("obsolete","gone"),Some(("newer","current"))).unwrap();
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute_batch(INDEX_SCHEMA).unwrap();
        let compact=bge_home().unwrap().is_some();
        let identity=if compact{Identity{revision:BGE_REVISION,dimensions:BGE_DIMENSIONS}}
            else{Identity{revision:1,dimensions:16}};
        let layout=if compact{LAYOUT_MASK}else{PARAGRAPH_MASK};
        c.execute("INSERT INTO transcript_semantic_meta VALUES(1,?1,?2,4)",
            params![identity.revision|layout,identity.dimensions]).unwrap();
        let mut query=vec![0f32;identity.dimensions];
        query[0]=1.;
        let mut other=vec![0f32;identity.dimensions];
        other[1]=1.;
        let encode=|v:&[f32]|if compact{quantize(v).unwrap()}
            else{v.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>()};
        c.execute("INSERT INTO transcript_semantic_vectors VALUES(1,0,?1,?2),(3,0,1,?2),(4,0,?3,?4)",
            params![old.len(),encode(&query),latest.len(),encode(&other)]).unwrap();
        c.execute("INSERT INTO transcript_semantic_dirty VALUES(3)",[]).unwrap();
        let stale=|first,stop|c.execute("WITH RECURSIVE offsets(n) AS (
            SELECT ?1 UNION ALL SELECT n+1 FROM offsets WHERE n+1<?2)
            INSERT INTO transcript_semantic_vectors SELECT 2,n,1,?3 FROM offsets",
            params![first,stop,encode(&query)]).unwrap();
        stale(0,AUTOMATIC_SCAN_CAP);

        let lookup=|scope| {
            let mut args=json!({"goal":"recover render state","limit":2,"minimum_similarity":0.65});
            if let Some(source)=scope{args["conversation"]=json!(source);}
            let (page,more)=recall_impl_with(&cfg,&args,RecallMode::Automatic,
                |_,_|Ok((identity,vec![query.clone()]))).unwrap();
            (serde_json::from_str::<Value>(&page).unwrap(),more)
        };
        let (page,more)=lookup(None);
        assert!(!more);
        assert_eq!(page["scan_scope"],"eligible_index");
        assert_eq!(page["candidate_scope_incomplete"],false);
        assert_eq!(page["scanned_chunks"],2);
        assert_eq!(page["messages"].as_array().unwrap().len(),1);
        assert_eq!(page["messages"][0]["excerpt"],old);
        assert_eq!(lookup(Some("older")).0["scanned_chunks"],1);

        stale(AUTOMATIC_SCAN_CAP,raw_cap+1);
        let (page,more)=lookup(None);
        assert!(more);
        assert_eq!(page["scan_scope"],"recent_index_window");
        assert_eq!(page["candidate_scope_incomplete"],true);
        assert_eq!(page["scanned_chunks"],1);
        assert_eq!(page["messages"],json!([]));
    }
    #[test]
    fn unscoped_hybrid_keeps_older_equal_scores_across_conversations() {
        let _guard = RECALL_FIXTURE_LOCK.lock().unwrap();
        let (_root, cfg) = super::super::tests::fixture();
        let text = "The process held its original bytes until the fence fired.";
        let import = |source, count| {
            let rows = (0..count).map(|i| super::super::Message {
                message_id: format!("m{i}"), role: "assistant".into(), text: text.into(),
            }).collect::<Vec<_>>();
            super::super::import(&cfg, source, &rows, "now").unwrap();
        };
        for source in ["earlier", "middle", "weaker", "dirty", "superseded", "stronger"] {
            import(source, 1);
        }
        import("newer", 32);
        import("past-cursor", 1);
        policy::declare(&cfg, ("superseded", "m0"), Some(("stronger", "m0"))).unwrap();

        let c = archive::open(&cfg, true).unwrap().unwrap();
        c.execute_batch(INDEX_SCHEMA).unwrap();
        let compact = bge_home().unwrap().is_some();
        let identity = if compact {
            Identity { revision: BGE_REVISION, dimensions: BGE_DIMENSIONS }
        } else {
            Identity { revision: 1, dimensions: 16 }
        };
        let layout = if compact { LAYOUT_MASK } else { PARAGRAPH_MASK };
        c.execute("INSERT INTO transcript_semantic_meta SELECT 1,?1,?2,MAX(id)-1 FROM transcript_messages",
            params![identity.revision | layout, identity.dimensions]).unwrap();
        let mut query = vec![0f32; identity.dimensions];
        query[0] = 1.;
        let vector = |x, y| {
            let mut coordinates = query.clone();
            coordinates[0] = x;
            coordinates[1] = y;
            if compact { quantize(&coordinates).unwrap() }
            else { coordinates.iter().flat_map(|v| v.to_le_bytes()).collect() }
        };
        let tied = vector(0.8, 0.6);
        c.execute("INSERT INTO transcript_semantic_vectors
            SELECT id,0,?1,CASE conversation WHEN 'weaker' THEN ?2 WHEN 'stronger' THEN ?3 ELSE ?4 END
            FROM transcript_messages", params![text.len(), vector(0.6, 0.8), vector(1., 0.), tied]).unwrap();
        c.execute("INSERT INTO transcript_semantic_vectors
            SELECT id,1,?1,?2 FROM transcript_messages WHERE conversation='newer' AND message_id='m31'",
            params![text.len()-1, tied]).unwrap();
        c.execute("INSERT INTO transcript_semantic_dirty SELECT id FROM transcript_messages WHERE conversation='dirty'", []).unwrap();

        let run = |mode, source| {
            let mut args = json!({"goal":"intact snapshot before synchronization",
                "minimum_similarity":0.5,"limit":4});
            if let Some(source) = source { args["conversation"] = json!(source); }
            let (page, clipped) = recall_impl_with(&cfg, &args, mode,
                |_, _| Ok((identity, vec![query.clone()]))).unwrap();
            assert!(clipped);
            serde_json::from_str::<Value>(&page).unwrap()
        };
        let sources = |page: &Value| page["messages"].as_array().unwrap().iter()
            .map(|row| row["conversation"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        let hybrid = run(RecallMode::Hybrid, None);
        assert_eq!(sources(&hybrid), ["stronger", "newer", "middle", "earlier"]);
        assert_eq!(hybrid["scanned_chunks"], 37);
        assert_eq!(hybrid["messages"][1]["message_id"], "m31");
        assert_eq!(hybrid["messages"][1]["excerpt_offset"], 0);
        assert_eq!(hybrid["messages"][1]["score"], hybrid["messages"][3]["score"]);
        assert!(hybrid["candidate_limit_reached"].as_bool().unwrap());

        for mode in [RecallMode::Explicit, RecallMode::Automatic] {
            let ordinary = run(mode, None);
            assert_eq!(sources(&ordinary), ["stronger", "newer", "newer", "newer"]);
            assert_eq!(ordinary["scanned_chunks"], hybrid["scanned_chunks"]);
        }
        let scoped = run(RecallMode::Hybrid, Some("newer"));
        assert_eq!(sources(&scoped), ["newer"; 4]);
        assert_eq!(scoped["scanned_chunks"], 33);

        // A small similarity difference should not let 32 near-duplicate
        // messages hide another eligible source. A much weaker source
        // must still stay out, and scoped/explicit ranking stays unchanged.
        c.execute("UPDATE transcript_semantic_vectors SET vector=?1 WHERE id=2",
            [vector(0.78, (1.0f32-0.78*0.78).sqrt())]).unwrap();
        let near = run(RecallMode::Hybrid, None);
        assert_eq!(sources(&near), ["stronger", "newer", "earlier", "middle"]);
        assert_eq!(near["scanned_chunks"], 37);
        assert_eq!(sources(&run(RecallMode::Explicit, None)), ["stronger", "newer", "newer", "newer"]);
        assert_eq!(sources(&run(RecallMode::Hybrid, Some("newer"))), ["newer"; 4]);
    }
    #[cfg(unix)]
    #[test]
    fn local_helper_reuses_one_project_query_and_keeps_failure_backoff() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        static TEST_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (_root,first_project)=super::super::tests::fixture();
        let (_other_root,other_project)=super::super::tests::fixture();
        let calls=first_project.work_dir.join("model-call-count");
        let calls_in_worker=calls.clone();
        let launches = Arc::new(AtomicUsize::new(0));
        let launches_in_worker = Arc::clone(&launches);
        let pressure=Arc::new(AtomicBool::new(false));
        let worker_pressure=Arc::clone(&pressure);
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            serve_model_requests(receiver, MODEL_IDLE, || {
                launches_in_worker.fetch_add(1, Ordering::Relaxed);
                let mut command = Command::new("/bin/sh");
                let response = json!({"revision": 1, "dimensions": 16,
                    "vectors": [[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]]}).to_string();
                command.args(["-c", r#"while IFS= read -r line; do
                    printf '1\n' >> "$2"
                    case "$line" in
                        *synthetic-invalid*) printf 'invalid\n' ;;
                        *) printf '%s\n' "$1" ;;
                    esac
                done"#, "embedding-fixture", &response]).arg(&calls_in_worker);
                Embedder::spawn(&mut command)
            }, || worker_pressure.load(Ordering::Relaxed));
        });
        let encode = |text: &str, query: Option<&AppConfig>| {
            let (reply, result) = oneshot::channel();
            let _permit = Arc::new(TEST_GATE.try_acquire().unwrap());
            let query=query.map(|cfg|query_cache_key(cfg,text));
            assert!(sender.send(ModelRequest { _permit, texts: vec![text.into()], query, reply }).is_ok());
            result.blocking_recv().unwrap()
        };
        let count=||std::fs::read_to_string(&calls).unwrap().lines().count();
        let same="synthetic one";
        let first=encode(same,Some(&first_project)).unwrap();
        assert_eq!(first.1[0][0],1.0);
        assert_eq!(encode(same,Some(&first_project)).unwrap(),first);
        assert_eq!(count(),1,"exact repeat reuses the validated vector");
        assert_eq!(encode(same,Some(&other_project)).unwrap(),first);
        assert_eq!(count(),2,"a different project does not share cached queries");
        assert_eq!(encode(same,None).unwrap(),first);
        assert_eq!(count(),3,"document embeddings are always fresh");
        assert_eq!(launches.load(Ordering::Relaxed), 1);
        pressure.store(true,Ordering::Relaxed);
        assert_eq!(encode(same,Some(&other_project)).unwrap(),first);
        assert_eq!(count(),3);
        pressure.store(false,Ordering::Relaxed);
        assert_eq!(encode(same,Some(&other_project)).unwrap(),first);
        assert_eq!(count(),4,"a closed helper drops its query cache");
        assert_eq!(launches.load(Ordering::Relaxed), 2);
        assert!(encode("synthetic-invalid",Some(&other_project)).unwrap_err().contains("Invalid local embedding response"));
        assert!(encode(same,Some(&other_project)).unwrap_err().contains("recently failed"));
        assert_eq!(count(),5);
        assert_eq!(launches.load(Ordering::Relaxed), 2);
        drop(sender);
        worker.join().unwrap();
    }
    #[test]
    fn retrieval_backend_identity_and_threshold_are_separate(){
        assert_eq!(model_name(Identity{revision:1,dimensions:512}),"apple-nlembedding-en");
        assert_eq!(model_name(Identity{revision:BGE_REVISION,dimensions:BGE_DIMENSIONS}),"bge-small-en-v1.5-onnx-int8");
        assert_ne!(BGE_REVISION,1);
        assert!(BGE_THRESHOLD>0.45);
    }
    #[test]
    fn embedding_chunks_are_bounded_original_utf8_slices(){
        let body=format!("{} middle {} tail", "é🚀".repeat(300),"文".repeat(400));
        let slices=chunks(&body);
        assert!(slices.len()>3);
        let mut covered=vec![false;body.len()];
        for (offset,text) in slices{
            assert!(text.len()<=CHUNK);
            assert_eq!(&body[offset..offset+text.len()],text);
            covered[offset..offset+text.len()].fill(true);
        }
        assert!(covered.into_iter().all(|v|v));
        assert!(chunks("  \n").is_empty());
    }
    #[test]
    fn maximum_message_has_no_unsampled_nonwhitespace_bytes(){
        let body="abcdefé🚀".repeat(super::super::MAX_TEXT/12);
        let mut covered=vec![false;body.len()];
        for (offset,text) in chunks(&body){covered[offset..offset+text.len()].fill(true);}
        assert!(covered.into_iter().all(|v|v));
    }
    #[test]
    fn planning_resumes_a_long_message_across_bounded_requests() {
        let mut rows = [
            Source { id: 1, body: "é🚀".repeat(40_000), dirty: false, last_offset: -1 },
            Source { id: 2, body: "later message".to_owned(), dirty: false, last_offset: -1 },
        ];
        let original = chunks(&rows[0].body).into_iter().map(|(offset, _)| offset).collect::<Vec<_>>();
        let mut restored = Vec::new();
        loop {
            let pages = plan(&rows);
            assert!(pages.iter().map(|entry| entry.chunks.len()).sum::<usize>() <= MAX_INPUTS);
            assert_eq!(pages[0].source.id, 1);
            restored.extend(pages[0].chunks.iter().map(|(offset, _)| *offset));
            if pages[0].complete {
                break;
            }
            assert_eq!(pages.len(), 1);
            rows[0].last_offset = *restored.last().unwrap() as i64;
        }
        assert_eq!(restored, original);
    }
    #[test]
    fn source_prefetch_is_byte_bounded_and_does_not_skip_remaining_rows(){
        let c=Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE source(id INTEGER PRIMARY KEY,body TEXT,offset INTEGER)").unwrap();
        let body="a".repeat(super::super::MAX_TEXT);
        for id in 1..=3{c.execute("INSERT INTO source VALUES(?1,?2,-1)",params![id,&body]).unwrap();}
        let mut stmt=c.prepare("SELECT id,body,offset FROM source WHERE id>?1 ORDER BY id").unwrap();
        let mut result=Vec::new();let mut bytes=0;
        assert!(!collect_sources(&mut stmt.query([0]).unwrap(),true,&mut result,&mut bytes).unwrap());
        assert_eq!(bytes,MAX_SOURCE_BYTES);
        assert_eq!(result.iter().map(|r|r.id).collect::<Vec<_>>(),vec![1,2]);
        let after=result.last().unwrap().id;
        result.clear();bytes=0;
        assert!(collect_sources(&mut stmt.query([after]).unwrap(),true,&mut result,&mut bytes).unwrap());
        assert_eq!(result.iter().map(|r|r.id).collect::<Vec<_>>(),vec![3]);
    }
    #[test]
    fn largest_browser_source_fits_existing_prefetch_budget(){
        let c=Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE source(id INTEGER PRIMARY KEY,body TEXT,offset INTEGER)").unwrap();
        let body="a".repeat(super::super::MAX_WEB_TEXT);
        c.execute("INSERT INTO source VALUES(1,?1,-1),(2,'next',-1)",[&body]).unwrap();
        let mut stmt=c.prepare("SELECT id,body,offset FROM source WHERE id>?1 ORDER BY id").unwrap();
        let mut result=Vec::new();let mut bytes=0;
        assert!(!collect_sources(&mut stmt.query([0]).unwrap(),false,&mut result,&mut bytes).unwrap());
        assert_eq!(bytes,super::super::MAX_WEB_TEXT);
        assert_eq!(result.len(),1);
        assert_eq!(result[0].body.len(),super::super::MAX_WEB_TEXT);
        result.clear();bytes=0;
        assert!(collect_sources(&mut stmt.query([1]).unwrap(),false,&mut result,&mut bytes).unwrap());
        assert_eq!(result[0].body,"next");
    }
    #[test]
    fn resume_matches_full_chunk_sequence_even_across_whitespace_and_utf8(){
        let body=format!("{}{}{}", "é🚀".repeat(350)," ".repeat(4000),"文".repeat(400));
        let all=chunks(&body);
        for (i,(offset,_)) in all.iter().enumerate(){
            assert_eq!(chunk_iter(&body,*offset as i64).collect::<Vec<_>>(),all[i+1..]);
        }
    }
    #[test]
    fn paragraph_layout_isolates_buried_fact_and_resumes_without_gaps(){
        let fact="The transaction receipt was stored only in volatile memory, so restarting repeated a payment.";
        let body=format!("{}\n{}\n{}", "unrelated exhibition text ".repeat(87),fact,"other details ".repeat(180));
        let all=chunks(&body);
        assert!(all.iter().any(|(_,part)|part.trim()==fact));
        let mut covered=vec![false;body.len()];
        for (offset,part) in &all{covered[*offset..*offset+part.len()].fill(true);}
        assert!(covered.into_iter().all(|v|v));
        for (i,(offset,_)) in all.iter().enumerate(){assert_eq!(chunk_iter(&body,*offset as i64).collect::<Vec<_>>(),all[i+1..]);}
    }
    #[test]
    fn layout_version_distinguishes_old_vectors_from_new_offsets(){
        let c=Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE transcript_semantic_meta(singleton INTEGER,model_revision INTEGER,dimensions INTEGER,cursor INTEGER)").unwrap();
        c.execute("INSERT INTO transcript_semantic_meta VALUES(1,?1,384,7)",[BGE_REVISION|OVERLAPPING_LAYOUT]).unwrap();
        let old=meta(&c).unwrap().unwrap();
        assert!(old.overlapping&&!old.paragraph);
        assert_eq!(old.coverage(),"overlapping");
        c.execute("UPDATE transcript_semantic_meta SET model_revision=?1",[BGE_REVISION|LAYOUT_MASK]).unwrap();
        let new=meta(&c).unwrap().unwrap();
        assert!(new.paragraph);
        assert_eq!(old.identity,new.identity);
        assert_eq!(new.coverage(),"paragraph_overlapping");
    }
    #[test]
    #[ignore = "small explicit CodSpeed fixture; not part of ordinary tests"]
    fn benchmark_semantic_resume_planning(){
        let body="abcdefé🚀 ".repeat(super::super::MAX_TEXT/13);
        let last=chunks(&body)[260].0 as i64;
        let legacy=std::env::var_os("CODEX_FREE_BENCH_LEGACY_WINDOWS").is_some();
        for _ in 0..2000 {
            let body=std::hint::black_box(body.as_str());
            let last=std::hint::black_box(last);
            let selected:Vec<_>=if legacy{
                chunks(body).into_iter().filter(|(offset,_)|*offset as i64>last).take(MAX_INPUTS).collect()
            }else{chunk_iter(body,last).take(MAX_INPUTS).collect()};
            assert_eq!(selected.len(),MAX_INPUTS);
            std::hint::black_box(selected);
        }
    }
    #[test]
    fn normalized_dot_product_rejects_invalid_stored_coordinates(){
        let bytes=[0.6f32,0.8].into_iter().flat_map(f32::to_le_bytes).collect::<Vec<_>>();
        assert!((score(&bytes,&[0.6,0.8]).unwrap()-1.).abs()<1e-6);
        assert!(score(&bytes[..6],&[0.6,0.8]).is_err());
        assert!(score(&f32::NAN.to_le_bytes(),&[1.]).is_err());
    }
    #[test]
    fn full_history_ranking_finds_oldest_match_past_previous_limit(){
        let c=Connection::open_in_memory().unwrap();
        let mut stmt=c.prepare("WITH RECURSIVE seq(id) AS (SELECT 17000 UNION ALL SELECT id-1 FROM seq WHERE id>1) SELECT id,0,1,CASE WHEN id=1 THEN X'0000803F' ELSE X'00000000' END FROM seq").unwrap();
        let (hits,scanned,clipped)=rank_vectors(&mut stmt.query([]).unwrap(),&[1.],0.5,3,false,None,None).unwrap();
        assert_eq!(scanned,17000);
        assert!(!clipped);
        assert_eq!(hits.len(),1);
        assert_eq!(hits[0].id,1);
    }
    #[test]
    fn ranking_distinct_messages_and_ties_is_order_independent(){
        let c=Connection::open_in_memory().unwrap();
        let mut stmt=c.prepare("SELECT 1,0,1,X'0000803F' UNION ALL SELECT 2,9,1,X'0000803F' UNION ALL SELECT 2,0,1,X'0000803F'").unwrap();
        let (hits,scanned,clipped)=rank_vectors(&mut stmt.query([]).unwrap(),&[1.],0.5,1,false,None,None).unwrap();
        assert_eq!(scanned,3);
        assert_eq!((hits[0].id,hits[0].offset),(2,0));
        assert!(clipped);
        let (hits,_,clipped)=rank_vectors(&mut stmt.query([]).unwrap(),&[1.],0.5,2,false,None,None).unwrap();
        assert_eq!(hits.len(),2);
        assert!(!clipped,"multiple chunks of one message are not additional candidate messages");
    }
    #[test]
    fn compact_vectors_preserve_direction_and_reject_corrupt_data(){
        let v=(0..384).map(|i|((i*31%97) as f32-48.)/48.).collect::<Vec<_>>();
        let norm=v.iter().map(|x|x*x).sum::<f32>().sqrt();
        let q=v.iter().map(|x|x/norm).collect::<Vec<_>>();
        let packed=quantize(&q).unwrap();
        assert_eq!(packed.len(),384);
        assert!(compact_score(&packed,&q).unwrap()>0.999);
        assert!(compact_score(&packed,&q.iter().map(|x|-x).collect::<Vec<_>>()).unwrap()< -0.999);
        assert!(compact_score(&packed[..383],&q).is_err());
        assert!(compact_score(&vec![0;384],&q).is_err());
        assert!(compact_score(&vec![128;384],&q).is_err());
        assert!(quantize(&[0.0,0.0]).is_err());
    }
    #[test]
    fn compact_existing_vectors_is_atomic_across_keyset_pages(){
        let (_root,cfg)=super::super::tests::fixture();
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute_batch(super::super::SCHEMA).unwrap();
        c.execute_batch(INDEX_SCHEMA).unwrap();
        c.execute("INSERT INTO transcript_semantic_meta VALUES(1,?1,384,1)",[BGE_REVISION|PARAGRAPH_MASK]).unwrap();
        let vector=(0..384).flat_map(|i|if i==0{1f32}else{0f32}.to_le_bytes()).collect::<Vec<_>>();
        for offset in 0..257{
            c.execute("INSERT INTO transcript_semantic_vectors VALUES(1,?1,1,?2)",params![offset,&vector]).unwrap();
        }
        c.execute("UPDATE transcript_semantic_vectors SET vector=X'00' WHERE offset=256",[]).unwrap();
        assert!(compact_index(&cfg).is_err());
        assert!(!meta(&c).unwrap().unwrap().compact);
        assert_eq!(c.query_row("SELECT count(*) FROM transcript_semantic_vectors WHERE length(vector)=1536",[],|r|r.get::<_,u32>(0)).unwrap(),256);
        c.execute("UPDATE transcript_semantic_vectors SET vector=?1 WHERE offset=256",[&vector]).unwrap();
        let result=compact_index(&cfg).unwrap();
        assert_eq!(result["converted_vectors"],257);
        assert_eq!(result["embedding_calls"],0);
        assert_eq!(result["old_vector_bytes"],257*1536);
        assert_eq!(result["new_vector_bytes"],257*384);
        assert!(meta(&c).unwrap().unwrap().compact);
        assert_eq!(meta(&c).unwrap().unwrap().cursor,1);
        assert_eq!(c.query_row("SELECT count(*) FROM transcript_semantic_vectors WHERE length(vector)=384",[],|r|r.get::<_,u32>(0)).unwrap(),257);
        assert_eq!(compact_index(&cfg).unwrap()["already_compact"],true);
    }
    #[test]
    fn older_candidate_scores_joint_evidence_beyond_leading_chunks(){
        let (_root,cfg)=super::super::tests::fixture();
        let text=format!("{}\nThe synthetic investigation established a durable recovery mechanism.","ordinary unrelated filler line. ".repeat(1000));
        super::super::import(&cfg,"old",&[super::super::Message{message_id:"m".into(),role:"assistant".into(),text:text.clone()}],"now").unwrap();
        let c=archive::open(&cfg,true).unwrap().unwrap();c.execute_batch(INDEX_SCHEMA).unwrap();
        let mut query=vec![0.;16];query[0]=1.;
        let mut unrelated=vec![0f32;16];unrelated[1]=1.;
        let strong=query.iter().flat_map(|v:&f32|v.to_le_bytes()).collect::<Vec<_>>();
        let weak=unrelated.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>();
        let indexed=chunks(&text);
        let target=indexed.iter().position(|(_,part)|part.contains("synthetic investigation")).unwrap();
        assert!(target>=AUTOMATIC_OLDER_CHUNKS_PER_MESSAGE);
        for (i,(offset,part)) in indexed.iter().enumerate(){
            c.execute("INSERT INTO transcript_semantic_vectors VALUES(1,?1,?2,?3)",params![offset,part.len(),if i==target{&strong}else{&weak}]).unwrap();
        }
        let (hits,scanned)=rank_older_candidates(&c,"synthetic investigation",None,2,"",&query,0.65,false).unwrap();
        assert!(scanned<=AUTOMATIC_OLDER_CHUNKS_PER_MESSAGE);
        assert_eq!(hits.len(),1,"joint evidence late in an older message must be scored");
        assert_eq!(hits[0].offset,indexed[target].0);
    }
}
