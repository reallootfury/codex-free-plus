//! Explicit, project-scoped long-term notes. Only explicitly linked,
//! budgeted checkpoint evidence enters startup instructions; never silently
//! retain deleted working-memory notes.
use crate::{memory::{Memory, load_memory, memory_dir, memory_enabled}, output_accounting::json_payload_bytes, output_budget::tool_output_token_budget, types::AppConfig};
#[cfg(test)]
use crate::output_accounting::utf16_units;
use rusqlite::{Connection,OpenFlags,OptionalExtension,params};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sha2::{Digest,Sha256};
use std::{path::{Path,PathBuf},time::Duration};

const DEFAULT_MIB:usize=64;
const MAX_MIB:usize=4096;
const MAX_KEY:usize=256;
const MAX_VALUE:usize=8192;
const MAX_QUERY:usize=1024;
// The MCP server mirrors successful recall text as {"content":"..."}.
// Account for the second JSON escape and 14 framing bytes at generation
// time, so the server's generic finalizer never cuts a JSON page in half.
pub(crate) fn page_budget(cfg:&AppConfig)->u64{
    tool_output_token_budget(cfg).saturating_mul(4).saturating_sub(14)
}

/// Read-only diagnostics, with no note bodies, index construction, or
/// filesystem creation. Page statistics describe the main database, not
/// rollback journals, backups, or the actual amount of future note text.
pub(crate) fn status(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"output_tokens"))){
        return Err("Memory status accepts scope and output_tokens only".into());
    }
    let enabled=memory_enabled(cfg);
    let mib=cfg.memory.archive_mib.unwrap_or(DEFAULT_MIB);
    if mib>MAX_MIB{return Err("memory.archiveMib must be 0..4096".into());}
    let memory=crate::memory::load_memory(cfg);
    let working_bytes=memory.notes.iter().fold(0usize,|n,(k,v)|n.saturating_add(k.len()).saturating_add(v.value.len()));
    let mut result=serde_json::json!({
        "scope":"status","memory_enabled":enabled,
        "transcripts_enabled":enabled&&mib>0&&cfg.memory.transcripts_enabled==Some(true),
        "working":{"recoverable_notes":memory.notes.len(),"payload_bytes":working_bytes,
            "quota_bytes":crate::memory::memory_max_bytes(cfg),"has_plan":memory.plan.is_some(),"has_handoff":memory.handoff.is_some()},
        "archive":{"enabled":enabled&&mib>0,"exists":false,"quota_bytes":mib as u64*1048576}
    });
    if enabled&&mib>0&&cfg.memory.transcripts_enabled==Some(true){
        result["transcript_messages"]=serde_json::json!(0);
    }
    if enabled&&mib>0{
        if let Some(conn)=open(cfg,false)?{
            let tx=conn.unchecked_transaction().map_err(err)?;
            let page_size:u64=tx.query_row("PRAGMA page_size",[],|r|r.get(0)).map_err(err)?;
            let pages:u64=tx.query_row("PRAGMA page_count",[],|r|r.get(0)).map_err(err)?;
            let free:u64=tx.query_row("PRAGMA freelist_count",[],|r|r.get(0)).map_err(err)?;
            let count=|table:&str|->R<u64>{
                let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",[table],|r|r.get(0)).map_err(err)?;
                if !exists{return Ok(0);}
                // Every caller below supplies a fixed internal table name.
                tx.query_row(&format!("SELECT count(*) FROM {table}"),[],|r|r.get(0)).map_err(err)
            };
            if cfg.memory.transcripts_enabled==Some(true){
                result["transcript_messages"]=serde_json::json!(count("transcript_messages")?);
            }
            let physical=pages.saturating_mul(page_size);
            let reusable=free.saturating_mul(page_size);
            let quota=mib as u64*1048576;
            let indexed=crate::context_index::exists(&tx)?;
            let pending=if indexed{crate::context_index::pending(&tx)?}else{0};
            result["archive"]=serde_json::json!({
                "enabled":true,"exists":true,"quota_bytes":quota,"database_bytes":physical,
                "reusable_page_bytes":reusable,"allocated_page_bytes":physical.saturating_sub(reusable),
                "growth_bytes":quota.saturating_sub(physical),"over_quota":physical>quota,
                "notes":count("archive_notes")?,"tasks":count("checkpoint_heads")?,
                "revisions":count("checkpoint_history")?,"frozen_revisions":count("checkpoint_snapshot_revisions")?,
                "unique_frozen_values":count("checkpoint_snapshot_blobs")?,"frozen_links":count("checkpoint_snapshot_links")?,
                "history_index":if !indexed{"absent"}else if pending==0{"ready"}else{"pending"},
                "pending_revisions":pending
            });
            tx.commit().map_err(err)?;
        }
    }
    let text=result.to_string();
    if json_payload_bytes(&text)>page_budget(cfg){return Err("Output budget too small for memory status; request a larger permitted budget".into());}
    Ok((text,false))
}
const SCHEMA:&str="CREATE TABLE archive_notes(id INTEGER PRIMARY KEY,key TEXT NOT NULL UNIQUE,value TEXT NOT NULL,updated_at TEXT NOT NULL,key_fold TEXT NOT NULL,value_fold TEXT NOT NULL);
CREATE VIRTUAL TABLE archive_fts USING fts5(key_fold,value_fold,content='archive_notes',content_rowid='id',tokenize='trigram case_sensitive 1');
PRAGMA user_version=1;";
type R<T>=Result<T,String>;
fn err(e:impl std::fmt::Display)->String{e.to_string()}
pub(crate) fn configured_quota_mib(cfg:&AppConfig)->R<usize>{
    let mib=cfg.memory.archive_mib.unwrap_or(DEFAULT_MIB);
    if mib>MAX_MIB{return Err("memory.archiveMib must be 0..4096".into());}
    Ok(mib)
}
fn quota(cfg:&AppConfig)->R<usize>{
    if !memory_enabled(cfg){return Err("Persistent memory is disabled".into());}
    let mib=configured_quota_mib(cfg)?;
    if mib==0{return Err("Context archive disabled (memory.archiveMib=0)".into());}
    Ok(mib)
}
fn location(cfg:&AppConfig)->R<PathBuf>{
    let root=cfg.work_dir.canonicalize().map_err(err)?;
    let digest=Sha256::digest(root.as_os_str().as_encoded_bytes());
    let hex=digest[..16].iter().map(|b|format!("{b:02x}")).collect::<String>();
    Ok(memory_dir(cfg).join(format!("context-archive-v1-{hex}")))
}
/// Local CLI metadata only. Never open SQLite or create the archive directory.
pub(crate) fn locate(cfg: &AppConfig) -> R<Value> {
    let dir = location(cfg)?;
    let dir = if dir.is_absolute() { dir } else { std::env::current_dir().map_err(err)?.join(dir) };
    let exists = match std::fs::symlink_metadata(&dir) {
        Ok(metadata) => { check_metadata(&metadata, true)?; true }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(err(error)),
    };
    let directory = dir.to_str().ok_or("Archive directory is not valid UTF-8")?;
    Ok(serde_json::json!({"directory": directory, "exists": exists}))
}
fn check_private(path:&Path,directory:bool)->R<()>{
    check_metadata(&std::fs::symlink_metadata(path).map_err(err)?,directory)
}
fn check_metadata(m:&std::fs::Metadata,directory:bool)->R<()>{
    if (directory&&!m.is_dir())||(!directory&&!m.is_file()){return Err("Archive state must be a real directory or regular file".into());}
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.uid()!=unsafe{libc::geteuid()}||m.mode()&0o077!=0||(!directory&&m.nlink()!=1){
            return Err("Archive state must be private and owned by this user".into());
        }
    }
    Ok(())
}
pub(crate) fn open(cfg:&AppConfig,write:bool)->R<Option<Connection>>{
    let mib=quota(cfg)?;
    open_private_database(cfg,write,"notes.sqlite3",mib,SCHEMA,1)
}
// A separately quota-bounded source queue shares the same private path and
// SQLite safety checks, but not the archive database or transaction.
pub(crate) fn open_private_database(cfg:&AppConfig,write:bool,filename:&str,mib:usize,schema:&str,version_expected:i64)->R<Option<Connection>>{
    let dir=location(cfg)?;
    if write{
        std::fs::create_dir_all(memory_dir(cfg)).map_err(err)?;
        let mut builder=std::fs::DirBuilder::new();
        #[cfg(unix)]
        {use std::os::unix::fs::DirBuilderExt;builder.mode(0o700);}
        match builder.create(&dir){Ok(())=>{},Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{},Err(e)=>return Err(err(e))}
    }else{
        match std::fs::symlink_metadata(&dir){Ok(_)=>{},Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(None),Err(e)=>return Err(err(e))}
    }
    check_private(&dir,true)?;
    // SQLite NOFOLLOW also rejects symlinked ancestors (notably macOS
    // /var -> /private/var). Resolve the operator-selected parent after
    // checking the private leaf, then keep NOFOLLOW for database opens.
    let dir=dir.canonicalize().map_err(err)?;
    check_private(&dir,true)?;
    let path=dir.join(filename);
    match std::fs::symlink_metadata(&path){
        Ok(_)=>{},
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{
            if !write{return Ok(None);}
            let mut options=std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {use std::os::unix::fs::OpenOptionsExt;options.mode(0o600).custom_flags(libc::O_NOFOLLOW);}
            match options.open(&path){Ok(_)=>{},Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{},Err(e)=>return Err(err(e))}
        }
        Err(e)=>return Err(err(e)),
    }
    check_private(&path,false)?;
    for suffix in ["-journal","-wal","-shm"]{
        let sidecar=dir.join(format!("{filename}{suffix}"));
        match std::fs::symlink_metadata(&sidecar){Ok(m)=>check_metadata(&m,false)?,Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},Err(e)=>return Err(err(e))}
    }
    // Open existing storage without following the final symlink. Read calls
    // may recover a hot journal, but never create a database or schema.
    let mut conn=Connection::open_with_flags(&path,OpenFlags::SQLITE_OPEN_READ_WRITE|OpenFlags::SQLITE_OPEN_NOFOLLOW).map_err(err)?;
    conn.busy_timeout(Duration::from_secs(2)).map_err(err)?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA cache_size=-2048; PRAGMA temp_store=MEMORY;").map_err(err)?;
    if write{
        conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;").map_err(err)?;
        let size:u64=conn.query_row("PRAGMA page_size",[],|r|r.get(0)).map_err(err)?;
        let pages=mib as u64*1024*1024/size;
        conn.pragma_update(None,"max_page_count",pages).map_err(err)?;
        let used:u64=conn.query_row("PRAGMA page_count",[],|r|r.get(0)).map_err(err)?;
        if used>pages{return Err("Existing archive exceeds configured quota; increase memory.archiveMib before writing".into());}
        // Established databases need no separate write transaction merely
        // to check the schema. Recheck under the gate for first-use races.
        let version:i64=conn.query_row("PRAGMA user_version",[],|r|r.get(0)).map_err(err)?;
        if version==0{
            let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
            let version:i64=tx.query_row("PRAGMA user_version",[],|r|r.get(0)).map_err(err)?;
            if version==0{
                let count:i64=tx.query_row("SELECT count(*) FROM sqlite_schema",[],|r|r.get(0)).map_err(err)?;
                if count!=0{return Err("Unrecognized archive schema; no write performed".into());}
                tx.execute_batch(schema).map_err(err)?;
            }else if version!=version_expected{return Err("Unsupported archive schema version".into());}
            tx.commit().map_err(err)?;
        }else if version!=version_expected{return Err("Unsupported archive schema version".into());}
    }else{
        let version:i64=conn.query_row("PRAGMA user_version",[],|r|r.get(0)).map_err(err)?;
        if version!=version_expected{return Err("Archive is uninitialized or has an unsupported schema".into());}
        conn.pragma_update(None,"query_only",true).map_err(err)?;
    }
    Ok(Some(conn))
}
fn validate_note<'a>(key:&'a str,value:&str)->R<&'a str>{
    let key=key.trim();
    if key.is_empty()||key.len()>MAX_KEY||key.contains('\0'){return Err("Archive key must be 1..256 UTF-8 bytes without NUL".into());}
    if value.len()>MAX_VALUE||value.contains('\0'){return Err("Archive value must be at most 8192 UTF-8 bytes without NUL".into());}
    Ok(key)
}
pub(crate) fn remember(cfg:&AppConfig,key:&str,value:&str,now:&str)->R<String>{
    let key=validate_note(key,value)?;
    let deleting=value.trim().is_empty();
    let Some(mut conn)=open(cfg,!deleting)? else{return Err("No archived note with that key".into())};
    // A delete must open a writable database, with the same quota/security checks.
    if deleting{drop(conn);conn=open(cfg,true)?.ok_or("Archive unavailable")?;}
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
    mutate_note(&tx,key,value,now)?;
    tx.commit().map_err(err)?;
    Ok(if deleting{format!("Removed archived note {key:?}.")}else{format!("Archived {key:?}. Retrieve via recall with scope=archive; not included in the startup prompt.")})
}
pub(crate) fn mutate_note(tx:&rusqlite::Transaction<'_>,key:&str,value:&str,now:&str)->R<()>{
    let deleting=value.trim().is_empty();
    // A checkpoint can contain 64 mutations. Reuse compiled statements
    // within its existing connection instead of compiling SQL for each note.
    let old:Option<(i64,String,String)>=tx.prepare_cached("SELECT id,key_fold,value_fold FROM archive_notes WHERE key=?1").map_err(err)?
        .query_row([key],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(err)?;
    if deleting{
        let Some((id,k,v))=old else{return Err("No archived note with that key".into())};
        tx.prepare_cached("INSERT INTO archive_fts(archive_fts,rowid,key_fold,value_fold) VALUES('delete',?1,?2,?3)").map_err(err)?.execute(params![id,k,v]).map_err(err)?;
        tx.prepare_cached("DELETE FROM archive_notes WHERE id=?1").map_err(err)?.execute([id]).map_err(err)?;
    }else{
        let k=key.to_lowercase();let v=value.to_lowercase();
        if let Some((id,old_k,old_v))=old{
            if old_k!=k||old_v!=v{
                tx.prepare_cached("INSERT INTO archive_fts(archive_fts,rowid,key_fold,value_fold) VALUES('delete',?1,?2,?3)").map_err(err)?.execute(params![id,old_k,old_v]).map_err(err)?;
                tx.prepare_cached("INSERT INTO archive_fts(rowid,key_fold,value_fold) VALUES(?1,?2,?3)").map_err(err)?.execute(params![id,k,v]).map_err(err)?;
            }
            tx.prepare_cached("UPDATE archive_notes SET value=?1,updated_at=?2,key_fold=?3,value_fold=?4 WHERE id=?5").map_err(err)?.execute(params![value,now,k,v,id]).map_err(err)?;
        }else{
            tx.prepare_cached("INSERT INTO archive_notes(key,value,updated_at,key_fold,value_fold) VALUES(?1,?2,?3,?4,?5)").map_err(err)?.execute(params![key,value,now,k,v]).map_err(err)?;
            tx.prepare_cached("INSERT INTO archive_fts(rowid,key_fold,value_fold) VALUES(?1,?2,?3)").map_err(err)?.execute(params![tx.last_insert_rowid(),k,v]).map_err(err)?;
        }
    }
    Ok(())
}
pub(crate) fn validate_batch(raw:&Value)->R<std::collections::BTreeMap<&str,&str>>{
    let list=raw.as_array().ok_or("notes must be an array")?;
    if !(1..=64).contains(&list.len()){return Err("Archive batch must contain 1..64 notes".into());}
    let mut notes=std::collections::BTreeMap::new();
    // Validate every entry before opening storage. Batch writes are upserts
    // only; intentional deletion retains the explicit single-key interface.
    for note in list{
        let obj=note.as_object().ok_or("Each archive note must be an object")?;
        if obj.len()!=2{return Err("Each archive note requires exactly key and value".into());}
        let key=note["key"].as_str().ok_or("Archive key must be a string")?;
        let value=note["value"].as_str().ok_or("Archive value must be a string")?;
        let key=validate_note(key,value)?;
        if value.trim().is_empty(){return Err("Batch archive values must be nonempty; delete notes individually".into());}
        if notes.insert(key,value).is_some(){return Err("Duplicate archive key in batch".into());}
    }
    Ok(notes)
}
pub(crate) fn remember_batch(cfg:&AppConfig,raw:&Value,now:&str)->R<String>{
    let notes=validate_batch(raw)?;
    let mut conn=open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
    for (&key,&value) in &notes{
        mutate_note(&tx,key,value,now)?;
    }
    tx.commit().map_err(err)?;
    Ok(format!("Archived {} notes atomically. Retrieve via recall with scope=archive; not included in the startup prompt.",notes.len()))
}

/// Explicit reconciliation: all destination preconditions are checked in
/// the write transaction. Equal content is an idempotent no-op, including
/// a replay after a lost success receipt. Never deletes or follows a peer.
pub(crate) fn remember_checked_batch(cfg:&AppConfig,raw:&Value,expected:&Value,now:&str)->R<String>{
    let notes=validate_batch(raw)?;
    let expected=expected.as_object().ok_or("expected_values must be an object")?;
    if expected.len()!=notes.len(){return Err("expected_values must cover every normalized note key exactly".into());}
    for &key in notes.keys(){
        let hash=expected.get(key).and_then(Value::as_str).ok_or("Missing or invalid expected value hash")?;
        if hash!="none"&&(hash.len()!=64||!hash.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))){
            return Err("Expected value must be none or a lowercase SHA-256 digest".into());
        }
    }
    let mut conn=open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(err)?;
    let mut changed=Vec::with_capacity(notes.len());
    {
        let mut stmt=tx.prepare_cached("SELECT value FROM archive_notes WHERE key=?1").map_err(err)?;
        for (&key,&value) in &notes{
            let mut rows=stmt.query([key]).map_err(err)?;
            let old=rows.next().map_err(err)?.map(|r|r.get_ref(0).map_err(err)?.as_str().map_err(err)).transpose()?;
            if old==Some(value){continue;}
            if old.is_some_and(|v|v.len()>MAX_VALUE){return Err("Archive contains an oversized record".into());}
            let matches=match old{
                None=>expected[key]=="none",
                Some(v)=>expected[key]==crate::util::sha256_hex(v.as_bytes()),
            };
            if !matches{return Err(format!("Archive value conflict for {key:?}; recover destination hash before retrying; no notes changed."));}
            changed.push((key,value));
        }
    }
    for &(key,value) in &changed{mutate_note(&tx,key,value,now)?;}
    tx.commit().map_err(err)?;
    Ok(serde_json::json!({"scope":"archive","updated":changed.len(),"unchanged":notes.len()-changed.len()}).to_string())
}

/// Bounded metadata-only key inventory for explicit peer comparison.
/// Each cursor page is a new snapshot; guarded imports remain authoritative.
pub(crate) fn manifest(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    if args.get("known_values").is_some(){
        let known=parse_known_values(args)?;
        let conn=open(cfg,false)?;
        return compare_manifest_page(cfg,conn.as_ref(),known);
    }
    let (after,keys,limit)=parse_manifest(args)?;
    let conn=open(cfg,false)?;
    manifest_page(cfg,conn.as_ref(),after,keys,limit)
}

// A comparison is deliberately all-or-error: omitting a difference because
// of pagination could make a caller incorrectly treat a peer as synchronized.
fn parse_known_values(args:&Value)->R<std::collections::BTreeMap<&str,&str>>{
    if args["manifest"]!=true||args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"manifest"|"known_values"|"output_tokens"))){
        return Err("known_values requires manifest=true without other page filters".into());
    }
    let raw=args["known_values"].as_object().ok_or("known_values must be an object")?;
    if !(1..=64).contains(&raw.len()){return Err("known_values must contain 1..64 exact keys".into());}
    let mut known=std::collections::BTreeMap::new();
    for (key,hash) in raw{
        if validate_note(key,"")?!=key{return Err("known_values keys must be normalized exact keys".into());}
        let hash=hash.as_str().ok_or("known_values must contain string hashes")?;
        if hash!="none"&&(hash.len()!=64||!hash.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))){
            return Err("known_values must contain none or lowercase SHA-256 digests".into());
        }
        known.insert(key.as_str(),hash);
    }
    Ok(known)
}

fn compare_manifest_page(cfg:&AppConfig,conn:Option<&Connection>,mut known:std::collections::BTreeMap<&str,&str>)->R<(String,bool)>{
    // One indexed SELECT sees all selected existing values in one snapshot.
    // Consume observed keys; remaining keys are absent. Equal values never
    // allocate an entry in the response map.
    let compared=known.len();
    let mut differences=std::collections::BTreeMap::new();
    if let Some(conn)=conn{
        let placeholders=std::iter::repeat_n("?",known.len()).collect::<Vec<_>>().join(",");
        let sql=format!("SELECT key,value,updated_at FROM archive_notes WHERE key IN ({placeholders})");
        let mut stmt=conn.prepare_cached(&sql).map_err(err)?;
        let mut rows=stmt.query(rusqlite::params_from_iter(known.keys().copied())).map_err(err)?;
        while let Some(row)=rows.next().map_err(err)?{
            let key=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
            let value=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
            let time=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
            if validate_note(key,value)?!=key||time.len()>128{return Err("Invalid stored archive record".into());}
            let (key,expected)=known.remove_entry(key).ok_or("Unexpected archive comparison key")?;
            let hash=crate::util::sha256_hex(value.as_bytes());
            if hash!=expected{differences.insert(key,hash);}
        }
    }
    for (key,expected) in known{
        if expected!="none"{differences.insert(key,"none".to_owned());}
    }
    let text=serde_json::json!({"scope":"archive","compared":compared,"unchanged":compared-differences.len(),"differences":differences}).to_string();
    if json_payload_bytes(&text)>page_budget(cfg){
        return Err("Archive comparison exceeds output budget; retry with fewer known_values or a larger permitted budget".into());
    }
    Ok((text,false))
}

fn parse_manifest(args:&Value)->R<(&str,Option<Vec<&str>>,u64)>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"manifest"|"keys"|"after_key"|"limit"|"output_tokens"))){
        return Err("Archive manifest accepts keys, after_key and limit only".into());
    }
    if args["manifest"]!=true{return Err("manifest must be true".into());}
    let after=match args.get("after_key"){None=>"",Some(v)=>v.as_str().ok_or("Invalid archive continuation key")?};
    if after.len()>MAX_KEY||after.contains('\0'){return Err("Invalid archive continuation key".into());}
    let keys=args.get("keys").map(parse_exact_keys).transpose()?;
    let limit=match args.get("limit"){None=>keys.as_ref().map_or(32,|k|k.len() as u64),Some(v)=>v.as_u64().filter(|n|(1..=64).contains(n)).ok_or("Archive limit must be 1..64")?};
    Ok((after,keys,limit))
}

fn manifest_page(cfg:&AppConfig,conn:Option<&Connection>,after:&str,keys:Option<Vec<&str>>,limit:u64)->R<(String,bool)>{
    let budget=page_budget(cfg);
    let mut notes=Vec::new();
    let mut used=0u64;
    if let Some(conn)=conn{
        let mut values:Vec<rusqlite::types::Value>=vec![after.to_owned().into(),(limit as i64+1).into()];
        let sql=if let Some(keys)=keys{
            let placeholders=(3..keys.len()+3).map(|i|format!("?{i}")).collect::<Vec<_>>().join(",");
            values.extend(keys.iter().map(|k|rusqlite::types::Value::Text((*k).to_owned())));
            format!("SELECT key,value,updated_at FROM archive_notes WHERE key>?1 AND key IN ({placeholders}) ORDER BY key LIMIT ?2")
        }else{
            "SELECT key,value,updated_at FROM archive_notes WHERE key>?1 ORDER BY key LIMIT ?2".into()
        };
        let mut stmt=conn.prepare_cached(&sql).map_err(err)?;
        let mut rows=stmt.query(rusqlite::params_from_iter(values)).map_err(err)?;
        while let Some(row)=rows.next().map_err(err)?{
            let key=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
            let value=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
            let time=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
            if validate_note(key,value)?!=key||time.len()>128{return Err("Invalid stored archive record".into());}
            let text=serde_json::json!({"key":key,"bytes":value.len(),"updated_at":time,"value_sha256":crate::util::sha256_hex(value.as_bytes())}).to_string();
            used=used.saturating_add(json_payload_bytes(&text));
            notes.push(ArchiveRow{key:key.into(),text});
            if used>budget{break;}
        }
    }
    render_cursor_page(cfg,&notes,limit)
}

fn parse_exact_keys(raw:&Value)->R<Vec<&str>>{
    let list=raw.as_array().ok_or("keys must be an array")?;
    if !(1..=64).contains(&list.len()){return Err("Archive keys must contain 1..64 items".into());}
    let mut keys=Vec::with_capacity(list.len());
    for item in list{
        let key=item.as_str().ok_or("Archive keys must be strings")?;
        if key.is_empty()||key.len()>MAX_KEY||key.contains('\0'){return Err("Invalid exact archive key".into());}
        keys.push(key);
    }
    keys.sort_unstable();keys.dedup();
    Ok(keys)
}
struct ArchiveRow {
    key: String,
    text: String,
}
const ARCHIVE_COLUMNS:&str="n.key,CASE WHEN ?1 THEN '' ELSE n.value END,length(CAST(n.value AS BLOB)),n.updated_at";
#[derive(serde::Serialize)]
struct WireNote<'a> {
    bytes: u64,
    key: &'a str,
    updated_at: &'a str,
    #[serde(skip_serializing_if="Option::is_none")]
    value: Option<&'a str>,
    #[serde(skip_serializing_if="Option::is_none")]
    value_omitted: Option<bool>,
}

fn archive_note<'a>(row: &'a rusqlite::Row<'_>) -> R<WireNote<'a>> {
    let key = row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
    let value = row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
    let bytes = row.get(2).map_err(err)?;
    let updated_at = row.get_ref(3).map_err(err)?.as_str().map_err(err)?;
    if key.len() > MAX_KEY || bytes > MAX_VALUE as u64 || value.len() > MAX_VALUE || updated_at.len() > 128 {
        return Err("Archive contains an oversized record".into());
    }
    Ok(WireNote { key, bytes, updated_at, value: Some(value), value_omitted: None })
}

fn serialize_archive_note(row: &rusqlite::Row<'_>, keys_only: bool) -> R<ArchiveRow> {
    let mut note = archive_note(row)?;
    if keys_only { note.value = None; }
    let text = serde_json::to_string(&note).map_err(err)?;
    Ok(ArchiveRow { key: note.key.to_owned(), text })
}

fn read_rows(conn:&Connection,sql:&str,params:impl rusqlite::Params,keys_only:bool,budget:u64)->R<Vec<ArchiveRow>>{
    let mut stmt=conn.prepare_cached(sql).map_err(err)?;
    let mut rows=stmt.query(params).map_err(err)?;
    let mut notes=Vec::new();
    let mut units=0u64;
    while let Some(row)=rows.next().map_err(err)?{
        let note = serialize_archive_note(row,keys_only)?;
        units=units.saturating_add(json_payload_bytes(&note.text));
        notes.push(note);
        // Keep the first overflowing row as lookahead. No subsequent row can
        // fit in this ordered page; the renderer still computes exact framing
        // and returns the last emitted continuation, not the lookahead.
        if units>budget{break;}
    }
    Ok(notes)
}

fn visit_ranked_archive_rows(
    conn: &Connection, terms: &[String], keys_only: bool, limit: u64, offset: u64,
    mut visit: impl FnMut(&rusqlite::Row<'_>) -> R<bool>,
) -> R<()> {
    let phrases: Vec<_> = terms.iter().map(|term| format!("\"{}\"", term.replace('"', "\"\""))).collect();
    let broad = phrases.join(" OR ");
    let sql = format!("SELECT {ARCHIVE_COLUMNS} FROM archive_fts JOIN archive_notes n ON n.id=archive_fts.rowid
        WHERE archive_fts MATCH ?2 ORDER BY bm25(archive_fts,4.0,1.0), n.key LIMIT ?3 OFFSET ?4");
    let mut statement = conn.prepare_cached(&sql).map_err(err)?;
    let mut lane = |phrase: &str, size: u64, skip: u64| -> R<(u64, bool)> {
        let mut rows = statement.query(params![keys_only, phrase, size, skip]).map_err(err)?;
        let mut visited = 0;
        while let Some(row) = rows.next().map_err(err)? {
            visited += 1;
            if !visit(row)? { return Ok((visited, false)); }
        }
        Ok((visited, true))
    };
    if phrases.len() == 1 {
        lane(&broad, limit, offset)?;
        return Ok(());
    }

    // Query all of the requested terms first, so repeats of a single word
    // cannot crowd joint evidence out of the page. Within each lane, retain
    // the index's weighted relevance. Count only the rows the cursor skips.
    let complete = phrases.join(" AND ");
    let skipped_complete: u64 = if offset == 0 { 0 } else {
        conn.prepare_cached("SELECT count(*) FROM (SELECT 1 FROM archive_fts WHERE archive_fts MATCH ?1 LIMIT ?2)")
            .map_err(err)?.query_row(params![complete, offset], |row| row.get(0)).map_err(err)?
    };
    let (completed, continue_page) = if skipped_complete == offset {
        lane(&complete, limit, offset)?
    } else { (0, true) };
    if continue_page && completed < limit {
        let partial = if skipped_complete == 0 && completed == 0 { broad }
            else { format!("({broad}) NOT ({complete})") };
        lane(&partial, limit - completed, offset - skipped_complete)?;
    }
    Ok(())
}

/// In a combined search, retain an address for matches that exceed this
/// source's share, so one large note cannot obscure other results.
fn ranked_context_archive(
    cfg: &AppConfig, conn: Option<&Connection>, terms: &[String], limit: u64, keys_only: bool,
) -> R<(String, bool)> {
    let Some(conn) = conn else { return render_page(cfg, &[], 0, limit) };
    let mut text = String::from("{\"scope\":\"archive\",\"offset\":0,\"notes\":[");
    let budget = page_budget(cfg);
    // An offset of up to 32 is shorter than the terminal null.
    let mut used = json_payload_bytes(&text) + json_payload_bytes("],\"next_offset\":null}");
    let value_prefix = json_payload_bytes(",\"value\":\"\"");
    let mut count = 0;
    let mut more = false;
    let mut omitted = false;
    visit_ranked_archive_rows(conn,terms,keys_only,limit+1,0,|row| {
        if count == limit {
            more = true;
            return Ok(false);
        }
        let mut note = archive_note(row)?;
        let value = note.value.take().filter(|_| !keys_only);
        let separator = u64::from(count > 0);
        let mut encoded = serde_json::to_string(&note).map_err(err)?;
        if let Some(value) = value {
            let metadata = json_payload_bytes(&encoded);
            let value_bytes = value.chars().map(crate::output_accounting::nested_json_char_bytes).sum::<u64>();
            if used + separator + metadata + value_prefix + value_bytes <= budget {
                note.value = Some(value);
            } else {
                note.value_omitted = Some(true);
            }
            encoded = serde_json::to_string(&note).map_err(err)?;
        }
        let extra = json_payload_bytes(&encoded) + separator;
        if used + extra > budget {
            more = true;
            return Ok(false);
        }
        if count > 0 { text.push(','); }
        text.push_str(&encoded);
        used += extra;
        count += 1;
        omitted |= note.value_omitted.is_some();
        Ok(true)
    })?;
    let cursor = if more { count.to_string() } else { "null".into() };
    text.push_str(&format!("],\"next_offset\":{cursor}}}"));
    if json_payload_bytes(&text) > budget {
        return Err("Output budget is too small for archive context".into());
    }
    Ok((text, more || omitted))
}
fn render_page(cfg:&AppConfig,rows:&[ArchiveRow],offset:u64,limit:u64)->R<(String,bool)>{
    let mut text=format!("{{\"scope\":\"archive\",\"offset\":{offset},\"notes\":[");
    let mut units=json_payload_bytes(&text);
    let footer=format!("],\"next_offset\":{}}}",offset.saturating_add(limit));
    let reserve=json_payload_bytes(&footer).max(json_payload_bytes("],\"next_offset\":null}"));
    let budget=page_budget(cfg);
    let mut count=0usize;
    for row in rows.iter().take(limit as usize){
        let note = &row.text;
        let extra=json_payload_bytes(note)+u64::from(count>0);
        if units.saturating_add(extra).saturating_add(reserve)>budget{
            if count==0{return Err("Archive note exceeds output budget; use keys_only, value paging, or a larger permitted output budget".into());}
            break;
        }
        if count>0{text.push(',');}
        text.push_str(note);units+=extra;count+=1;
    }
    let more=count<rows.len();
    let next=if more{offset.saturating_add(count as u64).to_string()}else{"null".into()};
    text.push_str(&format!("],\"next_offset\":{next}}}"));
    if json_payload_bytes(&text)>budget{return Err("Output budget is too small for an archive page".into());}
    Ok((text,more))
}

fn read_exact_rows(conn:&Connection,keys:&[&str],keys_only:bool,budget:u64,limit:u64,offset:u64)->R<Vec<ArchiveRow>>{
    if keys.is_empty(){return Ok(Vec::new());}
    let placeholders=std::iter::repeat_n("?",keys.len()).collect::<Vec<_>>().join(",");
    let sql=format!("SELECT {ARCHIVE_COLUMNS} FROM archive_notes n WHERE n.key IN ({placeholders}) ORDER BY n.key LIMIT ? OFFSET ?");
    let mut values:Vec<rusqlite::types::Value>=Vec::with_capacity(keys.len()+3);
    values.push(i64::from(keys_only).into());
    values.extend(keys.iter().map(|k|rusqlite::types::Value::Text((*k).to_owned())));
    values.push((limit as i64+1).into());
    values.push((offset as i64).into());
    read_rows(conn,&sql,rusqlite::params_from_iter(values),keys_only,budget)
}

/// Fetch linked evidence in the caller's existing read snapshot. The
/// checkpoint and note values cannot observe different concurrent commits.
pub(crate) fn linked_page(cfg:&AppConfig,conn:&Connection,keys:&[&str])->R<(String,bool)>{
    let limit=keys.len().max(1) as u64;
    let rows=read_exact_rows(conn,keys,false,page_budget(cfg),limit,0)?;
    render_page(cfg,&rows,0,limit)
}

pub(crate) fn snapshot_page(cfg:&AppConfig,conn:&Connection,id:i64)->R<(String,bool)>{
    let rows=read_rows(conn,"SELECT l.key,b.value,length(CAST(b.value AS BLOB)),l.updated_at FROM checkpoint_snapshot_links l
        JOIN checkpoint_snapshot_blobs b ON b.id=l.blob_id WHERE l.revision=?1 ORDER BY l.key LIMIT 9",
        [id],false,page_budget(cfg))?;
    render_page(cfg,&rows,0,8)
}

/// Lossless, UTF-8-aligned value paging for notes whose escaped JSON cannot
/// fit in a normal page. Bind continuation to a content hash so editing a
/// live note between reads cannot silently combine two different versions.
pub(crate) fn value_chunk(cfg:&AppConfig,key:&str,value:&str,time:&str,args:&Value,revision:Option<i64>)->R<(String,bool)>{
    validate_note(key,value)?;
    value_chunk_in(cfg,key,value,time,args,revision)
}
// Transcript callers validate their larger, separately bounded text and
// identity before using the same lossless response format.
pub(crate) fn value_chunk_in(cfg:&AppConfig,key:&str,value:&str,time:&str,args:&Value,revision:Option<i64>)->R<(String,bool)>{
    if time.len()>128{return Err("Invalid stored timestamp".into());}
    let start=match args.get("value_offset"){
        None=>0,
        Some(v)=>v.as_u64().and_then(|n|usize::try_from(n).ok()).ok_or("Invalid value_offset")?,
    };
    let expected=match args.get("value_sha256"){
        None=>None,
        Some(v)=>Some(v.as_str().ok_or("value_sha256 must be a string")?),
    };
    // Reject missing and malformed continuation digests before hashing
    // potentially large values. A well-formed stale digest takes precedence
    // over cursor geometry, which may have changed with the stored value.
    if (start>0&&expected.is_none())||expected.is_some_and(|v|v.len()!=64||!v.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))){
        return Err("Value version mismatch or missing value_sha256; restart at value_offset=0".into());
    }
    let digest=crate::util::sha256_hex(value.as_bytes());
    if expected.is_some_and(|v|v!=digest){
        return Err("Value version mismatch or missing value_sha256; restart at value_offset=0".into());
    }
    if start>value.len()||!value.is_char_boundary(start){return Err("value_offset must be a UTF-8 byte boundary within the stored value".into());}
    let ceiling=page_budget(cfg);
    let render=|end:usize|{
        let mut obj=serde_json::json!({"key":key,"updated_at":time,"total_bytes":value.len(),
            "value_sha256":digest,"value_offset":start,"value":&value[start..end],
            "next_value_offset":(end<value.len()).then_some(end)});
        if let Some(revision)=revision{obj["checkpoint_id"]=revision.into();}
        obj.to_string()
    };
    // Count the second JSON escaping directly, rather than repeatedly
    // allocating/serializing candidate prefixes. Only complete UTF-8
    // characters advance the cursor. Larger transcript values may have a
    // numeric cursor longer than the final four-byte null.
    let cursor_bytes=|end:usize|->u64{
        if end==value.len(){4}else{end.checked_ilog10().unwrap_or(0) as u64+1}
    };
    let empty=render(start);
    let empty_bytes=json_payload_bytes(&empty);
    if empty_bytes>ceiling{
        // For large values the terminal null may fit when a six-digit
        // continuation does not (only possible very near the end).
        if value.len()-start<=cursor_bytes(start).saturating_sub(4) as usize{
            let full=render(value.len());
            if json_payload_bytes(&full)<=ceiling{return Ok((full,false));}
        }
        return Err("Output budget too small for value chunk metadata".into());
    }
    if start==value.len(){return Ok((empty,false));}
    let base=empty_bytes-cursor_bytes(start);
    let mut payload=0u64;
    let mut end=start;
    for (i,c) in value[start..].char_indices(){
        payload+=crate::output_accounting::nested_json_char_bytes(c);
        let next=start+i+c.len_utf8();
        if base+payload+cursor_bytes(next)>ceiling{
            // Only the terminal null can decrease the otherwise monotone
            // cost. It cannot recover more than the numeric cursor's excess.
            let gain=cursor_bytes(next).saturating_sub(4);
            if next<value.len()&&(value.len()-next) as u64<=gain{
                let rest=value[next..].chars().map(crate::output_accounting::nested_json_char_bytes).sum::<u64>();
                if base+payload+rest+4<=ceiling{end=value.len();}
            }
            break;
        }
        end=next;
    }
    if start<value.len()&&end==start{return Err("Output budget too small for value chunk; request a larger permitted budget".into());}
    let text=render(end);
    if json_payload_bytes(&text)>ceiling{return Err("Output budget too small for value chunk".into());}
    Ok((text,end<value.len()))
}

pub(crate) fn recall_value(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    let conn=open(cfg,false)?;
    recall_value_in(cfg,args,conn.as_ref())
}
fn recall_value_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>)->R<(String,bool)>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"key"|"value_offset"|"value_sha256"|"output_tokens"))){
        return Err("Value paging requires exact key without search/page filters".into());
    }
    let key=args["key"].as_str().ok_or("Value paging requires key")?;
    if validate_note(key,"")?!=key{return Err("Invalid exact archive key".into());}
    let conn=conn.ok_or("Archived value not found")?;
    let mut stmt=conn.prepare_cached("SELECT value,updated_at FROM archive_notes WHERE key=?1").map_err(err)?;
    let (value,time):(String,String)=stmt.query_row([key],|r|Ok((r.get(0)?,r.get(1)?)))
        .optional().map_err(err)?.ok_or("Archived value not found")?;
    value_chunk(cfg,key,&value,&time,args,None)
}

// Reserve the exact serialized cursor for the last accepted row. Advancing
// from the last returned key (not the lookahead row) also handles clipping
// by the output budget without silently losing notes.
fn render_cursor_page(cfg:&AppConfig,rows:&[ArchiveRow],limit:u64)->R<(String,bool)>{
    let mut text = String::from("{\"scope\":\"archive\",\"notes\":[");
    let mut units = json_payload_bytes(&text);
    let budget = page_budget(cfg);
    let mut footer = String::from("],\"next_after_key\":null}");
    let mut count = 0usize;
    for row in rows.iter().take(limit as usize) {
        let next = if count + 1 < rows.len() {
            serde_json::to_string(&row.key).map_err(err)?
        } else { "null".into() };
        let candidate_footer = format!("],\"next_after_key\":{next}}}");
        let extra = json_payload_bytes(&row.text) + u64::from(count > 0);
        if units.saturating_add(extra).saturating_add(json_payload_bytes(&candidate_footer)) > budget {
            if count == 0 {
                return Err("Archive note exceeds output budget; use keys_only, value paging, or a larger permitted output budget".into());
            }
            break;
        }
        if count > 0 { text.push(','); }
        text.push_str(&row.text);
        units += extra;
        count += 1;
        footer = candidate_footer;
    }
    text.push_str(&footer);
    if json_payload_bytes(&text) > budget {
        return Err("Output budget is too small for an archive page".into());
    }
    Ok((text,count < rows.len()))
}

pub(crate) fn parse_terms(raw:&Value)->R<Vec<String>>{
    let list=raw.as_array().ok_or("terms must be an array")?;
    if !(1..=8).contains(&list.len()){return Err("Archive terms must contain 1..8 literals".into());}
    let mut terms=Vec::with_capacity(list.len());
    for term in list{
        let term=term.as_str().ok_or("Archive terms must be strings")?.trim().to_lowercase();
        if term.len()>128||term.contains('\0')||term.chars().take(3).count()<3{
            return Err("Each archive term must contain at least 3 Unicode characters and at most 128 UTF-8 bytes without NUL".into());
        }
        terms.push(term);
    }
    terms.sort_unstable();terms.dedup();
    Ok(terms)
}

pub(crate) fn recall(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    let conn=open(cfg,false)?;
    let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let result=recall_in(cfg,args,tx.as_deref())?;
    if let Some(tx)=tx{tx.commit().map_err(err)?;}
    Ok(result)
}

// The caller owns a single snapshot across all pages, including the dense
// prefix probe and FTS fallback. None denotes an absent archive.
fn recall_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>)->R<(String,bool)>{
    for name in ["query","key","after_key"]{if args.get(name).is_some_and(|v|!v.is_string()){return Err(format!("{name} must be a string"));}}
    for name in ["offset","limit"]{if args.get(name).is_some_and(|v|v.as_u64().is_none()){return Err(format!("{name} must be a nonnegative integer"));}}
    if args.get("keys_only").is_some_and(|v|!v.is_boolean()){return Err("keys_only must be a boolean".into());}
    let terms=if let Some(raw)=args.get("terms"){
        if ["query","key","keys","after_key"].iter().any(|k|args.get(k).is_some()){
            return Err("terms cannot be combined with query, key, keys or after_key".into());
        }
        Some(parse_terms(raw)?)
    }else{None};
    let raw=args["query"].as_str().unwrap_or("");
    if raw.len()>MAX_QUERY||raw.contains('\0'){return Err("Archive query too long or contains NUL".into());}
    let query=raw.to_lowercase();
    if query.len()>MAX_QUERY||query.contains('\0'){return Err("Archive query too long or contains NUL".into());}
    let exact=args["key"].as_str();
    if exact.is_some_and(|k|k.is_empty()||k.len()>MAX_KEY||k.contains('\0')){return Err("Invalid exact archive key".into());}
    if exact.is_some()&&!query.is_empty(){return Err("Use either exact key or query, not both".into());}
    let after_key=args["after_key"].as_str();
    if let Some(after)=after_key {
        if after.len()>MAX_KEY||after.contains('\0'){return Err("Invalid archive continuation key".into());}
        if ["query","key","keys","offset"].iter().any(|k|args.get(k).is_some()){
            return Err("after_key is for unfiltered archive browsing; do not combine with query, key, keys or offset".into());
        }
    }
    let keys=if let Some(raw)=args.get("keys"){
        if args.get("key").is_some()||args.get("query").is_some(){return Err("Use keys without key or query".into());}
        Some(parse_exact_keys(raw)?)
    }else{None};
    let offset=args["offset"].as_u64().unwrap_or(0);
    if offset>i64::MAX as u64{return Err("Invalid archive offset".into());}
    let limit=args["limit"].as_u64().unwrap_or_else(||keys.as_ref().map_or(8,|k|k.len() as u64));
    if !(1..=64).contains(&limit){return Err("Archive limit must be 1..64".into());}
    let keys_only=args["keys_only"].as_bool().unwrap_or(false);
    let budget=page_budget(cfg);
    let Some(tx)=conn else{
        return if after_key.is_some(){render_cursor_page(cfg,&[],limit)}else{render_page(cfg,&[],offset,limit)}
    };
    let columns=ARCHIVE_COLUMNS;
    let filter="(?2='' OR instr(n.key_fold,?2)>0 OR instr(n.value_fold,?2)>0)";
    let end="ORDER BY n.key LIMIT ?4 OFFSET ?5";
    let rows=if let Some(terms)=terms{
        let mut notes = Vec::new();
        let mut used = 0u64;
        visit_ranked_archive_rows(tx,&terms,keys_only,limit+1,offset,|row| {
            let note = serialize_archive_note(row, keys_only)?;
            used = used.saturating_add(json_payload_bytes(&note.text));
            notes.push(note);
            Ok(used <= budget)
        })?;
        notes
    }else if let Some(after)=after_key{
        // A strict range on the unique key index seeks directly to the
        // requested position instead of walking every preceding record.
        let sql=format!("SELECT {columns} FROM archive_notes n WHERE n.key>?2 ORDER BY n.key LIMIT ?3");
        read_rows(&tx,&sql,params![keys_only,after,limit+1],keys_only,budget)?
    }else if let Some(keys)=keys{
        // The unique key index resolves all requested keys in one snapshot.
        // Bind every key; only the bounded number of placeholders enters SQL.
        read_exact_rows(&tx,&keys,keys_only,budget,limit,offset)?
    }else if exact.is_some(){
        let sql=format!("SELECT {columns} FROM archive_notes n WHERE n.key=?3 {end}");
        read_rows(&tx,&sql,params![keys_only,query,exact,limit+1,offset as i64],keys_only,budget)?
    }else if query.chars().take(3).count()<3{
        let sql=format!("SELECT {columns} FROM archive_notes n WHERE {filter} {end}");
        read_rows(&tx,&sql,params![keys_only,query,exact,limit+1,offset as i64],keys_only,budget)?
    }else{
        let need=offset.saturating_add(limit+1);
        let mut prefix=Vec::new();
        if need<=64{
            // Dense matches already stop quickly in key order. Probe at
            // most 128 records and reuse the page if it is complete.
            let cap=need.saturating_mul(4).clamp(16,128);
            let sql=format!("SELECT {columns} FROM (SELECT * FROM archive_notes ORDER BY key LIMIT ?6) n WHERE {filter} {end}");
            prefix=read_rows(&tx,&sql,params![keys_only,query,exact,limit+1,offset as i64,cap],keys_only,budget)?;
        }
        if prefix.len()>limit as usize||prefix.iter().map(|r|json_payload_bytes(&r.text)).fold(0,u64::saturating_add)>budget{prefix}else{
            // Phrase quote every character, including FTS operators.
            // The case-sensitive trigram index contains Rust-lowercased
            // strings; the exact predicate retains literal semantics.
            let phrase=format!("\"{}\"",query.replace('"',"\"\""));
            let sql=format!("SELECT {columns} FROM archive_fts JOIN archive_notes n ON n.id=archive_fts.rowid WHERE archive_fts MATCH ?6 AND {filter} {end}");
            read_rows(&tx,&sql,params![keys_only,query,exact,limit+1,offset as i64,phrase],keys_only,budget)?
        }
    };
    if after_key.is_some(){render_cursor_page(cfg,&rows,limit)}else{render_page(cfg,&rows,offset,limit)}
}

/// Multiple independent archive searches in one read snapshot. Give each
/// subpage a fair share of the remaining ceiling; never omit a subquery.
pub(crate) fn recall_batch(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    batch_in(cfg,args,"archive")
}
pub(crate) fn recall_checkpoint_batch(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    batch_in(cfg,args,"checkpoints")
}
pub(crate) fn recall_transcript_batch(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    batch_in(cfg,args,"transcript")
}
fn batch_in(cfg:&AppConfig,args:&Value,scope:&str)->R<(String,bool)>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"queries"|"output_tokens"))){
        return Err(format!("{scope} queries cannot be combined with other filters"));
    }
    let queries=args["queries"].as_array().ok_or("queries must be an array")?;
    if !(1..=16).contains(&queries.len()){return Err(format!("{scope} queries must contain 1..16 searches"));}
    for q in queries{
        if q.as_object().is_none_or(|o|o.keys().any(|k|match scope{
            "context"=>!matches!(k.as_str(),"goal"|"terms"|"limit"|"keys_only"|"include_working"|"include_history"|"include_transcripts"|"transcript_ranked"|"transcript_coverage_ranked"|"transcript_current_only"|"transcript_concept_fallback"|"transcript_stem_fallback"),
            "checkpoints"=>!matches!(k.as_str(),"task"|"checkpoint_id"|"summary_only"|"evidence_key"|"value_offset"|"value_sha256"|"terms"|"limit"|"before_score"|"before_id"),
            "transcript"=>!matches!(k.as_str(),"conversation"|"message_id"|"goal"|"terms"|"query"|"before_message"|"after_message_id"|"limit"|"keys_only"|"value_offset"|"value_sha256"|"capture_status"|"ranked"|"coverage_ranked"|"current_only"|"concept_fallback"|"stem_fallback"|"source_order"|"after_sequence"|"after_ordinal"),
            _=>!matches!(k.as_str(),"query"|"key"|"keys"|"terms"|"offset"|"after_key"|"limit"|"keys_only"|"value_offset"|"value_sha256"|"manifest"|"known_values"),
        })){
            return Err(format!("Each {scope} query must contain only its page filters"));
        }
    }
    let all_working = scope == "context" && queries.iter().all(|q| q["include_working"] == true);
    let conn = context_archive(cfg, all_working)?;
    let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let working = (scope == "context" && queries.iter().any(|q| q["include_working"] == true))
        .then(|| load_memory(cfg));
    let working = working.as_ref().map(|memory|{
        let mut snapshot=WorkingSnapshot::new(memory,queries.iter().filter(|q|q["include_working"]==true).take(2).count()>1);
        snapshot.prepare_repeated(queries);
        snapshot
    });
    // This is an optional acceleration. On malformed filters or a
    // failed index/scan probe, the ordinary subquery path retains its
    // exact validation, error order and selective indexed behavior.
    let mut checkpoint_ranks=if scope=="context"&&queries.len()>1{
        let parsed=queries.iter().map(|q|{
            let history=match q.get("include_history"){None=>false,Some(v)=>v.as_bool()?};
            Some((context_terms(q).ok()?,history))
        }).collect::<Option<Vec<_>>>();
        parsed.and_then(|q|crate::context_checkpoints::batch_rank(tx.as_deref(),&q,8).ok().flatten()).map(Vec::into_iter)
    }else{None};
    let mut historical_ranks=if scope=="checkpoints"&&queries.iter().all(|q|q.get("terms").is_some()){
        crate::context_checkpoints::batch_historical_rank(tx.as_deref(),queries).ok().flatten().map(Vec::into_iter)
    }else{None};
    let ceiling=page_budget(cfg);
    let mut text=format!("{{\"scope\":\"{scope}\",\"pages\":[");
    let mut units=json_payload_bytes(&text);
    let mut bounded=cfg.clone();
    let mut more=false;
    for (i,q) in queries.iter().enumerate(){
        // Reserve closing JSON and all remaining separators before dividing
        // the remaining budget. A subpage may be clipped but not discarded.
        let available=ceiling.saturating_sub(units).saturating_sub((queries.len()-i+2) as u64);
        let share=available/((queries.len()-i) as u64)/4;
        if share==0{return Err(format!("Output budget too small for {scope} batch; request fewer searches"));}
        bounded.output.max_tool_output_tokens=Some(share);
        let (page,clipped)=match scope{
            "context"=>context_in(&bounded,q,tx.as_deref(),working.as_ref(),checkpoint_ranks.as_mut().and_then(|r|r.next())),
            "checkpoints"=>match historical_ranks.as_mut().and_then(|r|r.next()){
                Some(selection)=>crate::context_checkpoints::render_historical_batch_page(&bounded,tx.as_deref(),selection),
                None=>crate::context_checkpoints::recall_chunk_in(&bounded,q,tx.as_deref()),
            },
            "transcript"=>crate::context_transcripts::recall_in(&bounded,q,tx.as_deref()),
            _ if q.get("known_values").is_some()=>parse_known_values(q).and_then(|known|compare_manifest_page(&bounded,tx.as_deref(),known)),
            _ if q.get("manifest").is_some()=>parse_manifest(q).and_then(|(after,keys,limit)|manifest_page(&bounded,tx.as_deref(),after,keys,limit)),
            _ if q.get("value_offset").is_some()||q.get("value_sha256").is_some()=>recall_value_in(&bounded,q,tx.as_deref()),
            _=>recall_in(&bounded,q,tx.as_deref()),
        }
            .map_err(|e|format!("{scope} query {}: {e}",i+1))?;
        if i>0{text.push(',');units+=1;}
        units=units.saturating_add(json_payload_bytes(&page));
        text.push_str(&page);more|=clipped;
    }
    text.push_str("]}");
    if json_payload_bytes(&text)>ceiling{return Err(format!("{scope} batch exceeds output budget"));}
    if let Some(tx)=tx{tx.commit().map_err(err)?;}
    Ok((text,more))
}

/// Recover relevant current task heads and ranked archive knowledge from
/// one project snapshot. The caller supplies terms from the current goal;
/// neither raw chat messages nor unrelated checkpoint bodies are collected.
pub(crate) fn recall_context(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    if args.get("queries").is_some(){return batch_in(cfg,args,"context");}
    let include_working = args["include_working"] == true;
    let conn = context_archive(cfg, include_working)?;
    let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let working = include_working.then(|| load_memory(cfg));
    let working = working.as_ref().map(|memory|WorkingSnapshot::new(memory,false));
    let result=context_in(cfg,args,tx.as_deref(),working.as_ref(),None)?;
    if let Some(tx)=tx{tx.commit().map_err(err)?;}
    Ok(result)
}

fn context_archive(cfg: &AppConfig, include_working: bool) -> R<Option<Connection>> {
    if include_working && memory_enabled(cfg) && cfg.memory.archive_mib == Some(0) {
        return Ok(None);
    }
    open(cfg, false)
}

// A batch already owns one immutable memory snapshot. Reuse its
// lowercase strings instead of allocating them for each of up to
// sixteen independent queries. Bound the extra storage; large or
// single-query snapshots retain the original lazy per-note path.
struct WorkingSnapshot<'a>{
    memory:&'a Memory,
    folded:Option<FoldedWorking>,
    // Two bits per note: 0 absent, 1 key hit, 2 value-only hit.
    // At most 16 columns * 4096 notes / 4 = 16 KiB temporary
    // classification data, released with the read snapshot.
    repeated:std::collections::BTreeMap<String,Vec<u8>>,
}
// Two endpoints per row; the preceding row's end is this key's start.
// The original notes remain immutable for the lifetime of this arena.
// Keep key/value folds separate (contextual Unicode lowercase must not
// see characters from the next field).
struct FoldedWorking{
    text:String,
    ends:Vec<(usize,usize)>,
}
impl FoldedWorking{
    fn new(memory:&Memory,bytes:usize)->Option<Self>{
        let mut result=Self{text:String::with_capacity(bytes),ends:Vec::with_capacity(memory.notes.len())};
        for (key,note) in &memory.notes{
            result.append(key);
            let key_end=result.text.len();
            result.append(&note.value);
            let end=result.text.len();
            if end>256*1024{return None;}
            result.ends.push((key_end,end));
        }
        Some(result)
    }
    fn append(&mut self,part:&str){
        if part.is_ascii(){
            let start=self.text.len();
            self.text.push_str(part);
            self.text[start..].make_ascii_lowercase();
        }else{
            self.text.push_str(&part.to_lowercase());
        }
    }
    fn len(&self)->usize{self.ends.len()}
    fn row(&self,index:usize)->(&str,&str){
        let start=if index==0{0}else{self.ends[index-1].1};
        let (mid,end)=self.ends[index];
        (&self.text[start..mid],&self.text[mid..end])
    }
}
#[derive(serde::Serialize)]
struct WorkingWireNote<'a>{
    bytes:usize,
    key:&'a str,
    matched_terms:usize,
    updated_at:&'a str,
    #[serde(skip_serializing_if="Option::is_none")]
    value:Option<&'a str>,
    #[serde(skip_serializing_if="Option::is_none")]
    value_omitted:Option<bool>,
}
impl<'a> WorkingSnapshot<'a>{
    fn new(memory:&'a Memory,shared:bool)->Self{
        let folded=if shared&&memory.notes.len()<=4096{
            memory.notes.iter().try_fold(0usize,|sum,(key,note)|
                sum.checked_add(key.len())?.checked_add(note.value.len()).filter(|n|*n<=256*1024))
                .and_then(|bytes|FoldedWorking::new(memory,bytes))
        }else{None};
        Self{memory,folded,repeated:Default::default()}
    }
    fn prepare_repeated(&mut self,queries:&[Value]){
        let Some(folded)=self.folded.as_ref().filter(|rows|rows.len()>=64)else{return;};
        if queries.len()<3{return;}
        let mut counts=std::collections::BTreeMap::<String,usize>::new();
        for q in queries.iter().filter(|q|q["include_working"]==true){
            // This is only an optional cache hint. Actual subquery
            // validation and error reporting still occur in context_in.
            let terms=if let Some(goal)=q.get("goal"){
                goal.as_str().and_then(|goal|crate::context_goal::terms(goal).ok())
            }else{parse_terms(&q["terms"]).ok()};
            for term in terms.into_iter().flatten(){*counts.entry(term).or_default()+=1;}
        }
        let mut common=counts.into_iter().filter(|(_,count)|*count>=3).collect::<Vec<_>>();
        common.sort_unstable_by(|(a,ac),(b,bc)|bc.cmp(ac).then_with(||a.cmp(b)));
        for (term,_) in common.into_iter().take(16){
            let finder=memchr::memmem::Finder::new(term.as_bytes());
            let mut column=vec![0u8;folded.len().div_ceil(4)];
            for i in 0..folded.len(){
                let (key,value)=folded.row(i);
                let class=if finder.find(key.as_bytes()).is_some(){1}
                    else if finder.find(value.as_bytes()).is_some(){2}else{0};
                column[i/4]|=class<<((i%4)*2);
            }
            self.repeated.insert(term,column);
        }
    }
}
fn working_matches(snapshot: &WorkingSnapshot<'_>, terms: &[String], limit: usize, keys_only: bool, budget: u64) -> R<(String, bool)> {
    // Reuse the same prepared literal matcher across every note in the
    // snapshot. All terms and strings are valid UTF-8; byte-substring
    // containment is identical to str::contains for these literals.
    let mut finders=Vec::with_capacity(terms.len());
    let mut columns=Vec::new();
    for term in terms{
        if let Some(column)=snapshot.repeated.get(term){columns.push(column.as_slice());}
        else{finders.push(memchr::memmem::Finder::new(term.as_bytes()));}
    }
    let mut matches = Vec::new();
    let mut match_count=0usize;
    for (index,(key, note)) in snapshot.memory.notes.iter().enumerate() {
        let mut key_count = 0usize;
        let mut value_count = 0usize;
        for column in &columns{
            match (column[index/4]>>((index%4)*2))&3{
                1=>key_count+=1,2=>value_count+=1,_=>{}
            }
        }
        if !finders.is_empty(){
            let cached=snapshot.folded.as_ref().map(|rows|rows.row(index));
            let key_fold = cached.map_or_else(||std::borrow::Cow::Owned(key.to_lowercase()),
                |pair|std::borrow::Cow::Borrowed(pair.0));
            let mut value_fold = cached.map(|pair|std::borrow::Cow::Borrowed(pair.1));
            for finder in &finders {
                if finder.find(key_fold.as_bytes()).is_some() {
                    key_count += 1;
                } else if finder.find(value_fold.get_or_insert_with(||std::borrow::Cow::Owned(note.value.to_lowercase())).as_bytes()).is_some() {
                    value_count += 1;
                }
            }
        }
        if key_count + value_count > 0 {
            match_count+=1;
            let item=(key_count + value_count, key_count, key, note);
            if limit==1{
                // Notes iterate in key order. Equal scores retain the
                // earlier key, exactly matching the full rank order.
                if let Some(best)=matches.first_mut(){
                    let (score,keys,_,_):&(usize,usize,&String,&crate::memory::MemoryNote)=best;
                    if (item.0,item.1)>(*score,*keys){*best=item;}
                }else{matches.push(item);}
            }else{matches.push(item);}
        }
    }
    let rank=|a:&(usize,usize,&String,&crate::memory::MemoryNote),b:&(usize,usize,&String,&crate::memory::MemoryNote)|
        b.0.cmp(&a.0).then_with(||b.1.cmp(&a.1)).then_with(||a.2.cmp(b.2));
    // Select the requested prefix before sorting. The rank is total
    // because keys are unique; the omitted count is independent.
    if matches.len()>limit{
        matches.select_nth_unstable_by(limit,rank);
        matches.truncate(limit);
    }
    matches.sort_unstable_by(rank);
    let mut text = String::from("{\"notes\":[");
    let footer = json_payload_bytes("],\"more_matches\":false}");
    let mut used = json_payload_bytes(&text) + footer;
    let mut emitted = 0usize;
    let mut values_omitted = false;
    for (count, _, key, note) in matches.iter().take(limit) {
        let mut row=WorkingWireNote{key,bytes:note.value.len(),updated_at:&note.updated_at,
            matched_terms:*count,value:None,value_omitted:None};
        let separator = u64::from(emitted > 0);
        let mut encoded=serde_json::to_string(&row).map_err(err)?;
        let mut extra=json_payload_bytes(&encoded)+separator;
        if !keys_only {
            let value_prefix = json_payload_bytes(",\"value\":\"\"");
            let value_size = note.value.chars().map(crate::output_accounting::nested_json_char_bytes).sum::<u64>();
            if used.saturating_add(extra).saturating_add(value_prefix).saturating_add(value_size) <= budget {
                row.value=Some(&note.value);
            } else {
                row.value_omitted=Some(true);
            }
            encoded=serde_json::to_string(&row).map_err(err)?;
            extra=json_payload_bytes(&encoded)+separator;
        }
        if used.saturating_add(extra) > budget {
            break;
        }
        if emitted > 0 {
            text.push(',');
        }
        text.push_str(&encoded);
        used += extra;
        emitted += 1;
        values_omitted |= row.value_omitted==Some(true);
    }
    let more = emitted < match_count;
    text.push_str(&format!("],\"more_matches\":{more}}}"));
    if json_payload_bytes(&text) > budget {
        return Err("Output budget too small for working context".into());
    }
    Ok((text, more || values_omitted))
}

fn context_terms(args:&Value)->R<Vec<String>>{
    if let Some(goal)=args.get("goal"){
        if args.get("terms").is_some(){return Err("Use goal or explicit terms, not both".into());}
        crate::context_goal::terms(goal.as_str().ok_or("goal must be a string")?)
    }else{parse_terms(&args["terms"])}
}

fn context_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>,working:Option<&WorkingSnapshot<'_>>,prepared:Option<crate::context_checkpoints::ContextRank>)->R<(String,bool)>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"terms"|"goal"|"include_working"|"include_history"|"include_transcripts"|"transcript_ranked"|"transcript_coverage_ranked"|"transcript_current_only"|"transcript_concept_fallback"|"transcript_stem_fallback"|"limit"|"keys_only"|"output_tokens"))){
        return Err("Unexpected context relevance search argument".into());
    }
    let goal=args.get("goal");
    let terms=context_terms(args)?;
    let history=match args.get("include_history"){None=>false,Some(v)=>v.as_bool().ok_or("include_history must be boolean")?};
    let transcripts=match args.get("include_transcripts"){None=>false,Some(v)=>v.as_bool().ok_or("include_transcripts must be boolean")?};
    let transcript_ranked=match args.get("transcript_ranked"){None=>false,Some(v)=>v.as_bool().ok_or("transcript_ranked must be boolean")?};
    if transcript_ranked&&!transcripts{return Err("transcript_ranked requires include_transcripts=true".into());}
    let flag=|key:&str|->R<bool>{args.get(key).map(|v|v.as_bool().ok_or_else(||format!("{key} must be boolean"))).transpose().map(|v|v.unwrap_or(false))};
    let include_working = flag("include_working")?;
    let current_only=flag("transcript_current_only")?;
    let concept_fallback=flag("transcript_concept_fallback")?;
    let coverage=flag("transcript_coverage_ranked")?;
    let stem=flag("transcript_stem_fallback")?;
    if (current_only||concept_fallback||coverage||stem)&&!transcript_ranked{return Err("Transcript policy requires transcript_ranked=true".into());}
    let limit=match args.get("limit"){None=>8,Some(v)=>v.as_u64().filter(|n|(1..=32).contains(n)).ok_or("Context archive limit must be 1..32")?};
    let keys_only=match args.get("keys_only"){None=>false,Some(v)=>v.as_bool().ok_or("keys_only must be boolean")?};
    let ceiling=page_budget(cfg);
    let mut text=String::from("{\"scope\":\"context\"");
    if goal.is_some(){text.push_str(",\"search_terms\":");text.push_str(&serde_json::to_string(&terms).map_err(err)?);}
    let head_budget=(if goal.is_some(){ceiling.saturating_sub(json_payload_bytes(&text))}else{ceiling}/4).min(2048);
    let (heads,head_more,history_rank)=if let Some((heads,previous))=prepared{
        let (text,more)=heads.render_context(conn,head_budget)?;
        (text,more,previous)
    }else if history{
        let (heads,previous)=crate::context_checkpoints::relevant_joint(conn,&terms,8)?;
        let (text,more)=heads.render_context(conn,head_budget)?;
        (text,more,Some(previous))
    }else{
        let (text,more)=crate::context_checkpoints::relevant_heads(conn,&terms,8,head_budget)?;
        (text,more,None)
    };
    text.push_str(&format!(",\"task_matches\":{heads},\"more_task_matches\":{head_more}"));
    let mut history_more=false;
    if let Some(history_rank)=history_rank{
        let history_budget=(ceiling.saturating_sub(json_payload_bytes(&text))/3).min(2048);
        let (matches,more)=history_rank.render_context(conn,history_budget)?;
        text.push_str(&format!(",\"history_matches\":{matches},\"more_history_matches\":{more}"));
        history_more=more;
    }
    let mut transcripts_more=false;
    if transcripts{
        text.push_str(",\"transcript\":");
        let share=ceiling.saturating_sub(json_payload_bytes(&text)+16)/8;
        if share==0{return Err("Output budget too small for transcript context".into());}
        let mut bounded=cfg.clone();bounded.output.max_tool_output_tokens=Some(share);
        let mut query=serde_json::json!({"terms":terms,"limit":limit.min(8),"keys_only":keys_only,"ranked":transcript_ranked,
            "current_only":current_only,"concept_fallback":concept_fallback,"coverage_ranked":coverage,"stem_fallback":stem});
        if let Some(goal)=goal.filter(|_|coverage||stem){
            query.as_object_mut().expect("static query object").remove("terms");
            query["goal"]=goal.clone();
        }
        let (page,more)=crate::context_transcripts::recall_in(&bounded,&query,conn)?;
        text.push_str(&page);transcripts_more=more;
    }
    text.push_str(",\"archive\":");
    let remaining=ceiling.saturating_sub(json_payload_bytes(&text)+1);
    let reserve = if include_working { (remaining / 3).min(2048) } else { 0 };
    let remaining = remaining.saturating_sub(reserve) / 4;
    if remaining==0{return Err("Output budget too small for context relevance search".into());}
    let mut bounded=cfg.clone();bounded.output.max_tool_output_tokens=Some(remaining);
    let (archive,more)=ranked_context_archive(&bounded,conn,&terms,limit,keys_only)?;
    text.push_str(&archive);
    let mut working_more = false;
    if include_working {
        let memory = working.ok_or("Working context snapshot unavailable")?;
        text.push_str(",\"working\":");
        let available = ceiling.saturating_sub(json_payload_bytes(&text) + 1);
        let (page, more) = working_matches(memory, &terms, limit as usize, keys_only, available)?;
        text.push_str(&page);
        working_more = more;
    }
    text.push('}');
    if json_payload_bytes(&text)>ceiling{return Err("Context search exceeds output budget".into());}
    Ok((text,head_more||history_more||transcripts_more||working_more||more))
}

#[cfg(test)]
mod tests{
    use super::*;
    fn fixture()->(tempfile::TempDir,AppConfig){
        let root=tempfile::tempdir().unwrap();
        let work=root.path().join("work");std::fs::create_dir(&work).unwrap();
        let mut cfg=crate::config::default_config(work);
        cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
        (root,cfg)
    }
    fn result(cfg:&AppConfig,args:Value)->Value{
        serde_json::from_str(&recall(cfg,&args).unwrap().0).unwrap()
    }
    fn keys(cfg:&AppConfig,args:Value)->Vec<String>{
        result(cfg,args)["notes"].as_array().unwrap().iter().map(|n|n["key"].as_str().unwrap().into()).collect()
    }
    #[test]
    fn uppercase_goal_recovers_evidence_not_instruction_boilerplate(){
        let (_root,cfg)=fixture();
        let boilerplate="please continue the same previous prompt before implement all substantial optimizations everything";
        remember(&cfg,"instructions",boilerplate,"now").unwrap();
        remember(&cfg,"thermal-evidence","thermal throttling","now").unwrap();
        assert!(crate::memory::remember(&cfg,"instructions",boilerplate,"now").ok);
        assert!(crate::memory::remember(&cfg,"thermal-evidence","thermal throttling","now").ok);
        for goal in [format!("{boilerplate} thermal throttling"),format!("{boilerplate} thermal throttling").to_ascii_uppercase()]{
            let args=json!({"goal":goal,"include_working":true,"limit":1});
            let (body,_)=recall_context(&cfg,&args).unwrap();
            let page:Value=serde_json::from_str(&body).unwrap();
            assert_eq!(page["search_terms"],json!(["thermal","throttling"]));
            assert_eq!(page["archive"]["notes"][0]["key"],"thermal-evidence");
            assert_eq!(page["working"]["notes"][0]["key"],"thermal-evidence");
        }
    }
    #[test]
    fn goal_context_finds_historical_knowledge_and_batches_in_input_order(){
        let(_root,mut cfg)=fixture();
        let save=|args:Value|serde_json::from_str::<Value>(&crate::context_checkpoints::save(&cfg,&args,"now").unwrap()).unwrap()["id"].as_i64().unwrap();
        let old=save(json!({"task":"renderer","expected_id":0,"handoff":"verified SceGxm shader ABI at src/render.rs"}));
        save(json!({"task":"renderer","expected_id":old,"handoff":"new milestone awaiting device test"}));
        save(json!({"task":"audio","expected_id":0,"handoff":"SDL2 buffer underrun"}));
        remember(&cfg,"shader-abi","SceGxm shader ABI at src/render.rs","now").unwrap();
        remember(&cfg,"audio-fix","SDL2 buffer underrun","now").unwrap();
        let goal=json!({"goal":"Please find \"shader ABI\" in src/render.rs","include_history":true,"limit":2});
        let scan=recall_context(&cfg,&goal).unwrap().0;
        let body:Value=serde_json::from_str(&scan).unwrap();
        assert!(body["search_terms"].as_array().unwrap().contains(&json!("shader abi")));
        assert_eq!(body["history_matches"][0]["id"],old);
        assert_eq!(body["archive"]["notes"][0]["key"],"shader-abi");
        assert!(body["task_matches"].as_array().unwrap().is_empty());
        assert!(!scan.contains("verified SceGxm"));
        crate::context_checkpoints::save(&cfg,&json!({"build_index":true}),"now").unwrap();
        assert_eq!(recall_context(&cfg,&goal).unwrap().0,scan);
        let queries=json!([goal,{"terms":["SDL2"],"limit":2,"keys_only":true}]);
        let (text,more)=recall_context(&cfg,&json!({"queries":queries})).unwrap();
        assert!(!more);
        let pages:Value=serde_json::from_str(&text).unwrap();
        for (i,q) in queries.as_array().unwrap().iter().enumerate(){
            let expected:Value=serde_json::from_str(&recall_context(&cfg,q).unwrap().0).unwrap();
            assert_eq!(pages["pages"][i],expected);
        }
        let missing=recall_context(&cfg,&json!({"terms":["notpresent-xyz"],"include_history":true})).unwrap().0;
        let missing:Value=serde_json::from_str(&missing).unwrap();
        assert!(missing["history_matches"].as_array().unwrap().is_empty());
        assert!(missing["task_matches"].as_array().unwrap().is_empty());
        for bad in [json!({"goal":"ABI","terms":["ABI"]}),json!({"goal":123}),json!({"terms":["ABI"],"include_history":"yes"}),
            json!({"queries":[]}),json!({"queries":[{"key":"shader-abi"}]}),json!({"queries":[{"terms":["ABI"]}],"goal":"ABI"})]{
            assert!(recall_context(&cfg,&bad).is_err(),"{bad}");
        }
        cfg.output.max_tool_output_tokens=Some(512);
        let (text,_)=recall_context(&cfg,&json!({"queries":[{"terms":["ABI"],"keys_only":true},{"terms":["SDL2"],"keys_only":true}]})).unwrap();
        assert!(json_payload_bytes(&text)+14<=2048);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["pages"].as_array().unwrap().len(),2);
    }

    #[test]
    fn context_can_discover_working_notes_without_an_archive() {
        let (_root, mut cfg) = fixture();
        for (key, value) in [
            ("audio", "Renderer diagnostics"),
            ("renderer-abi", "Verified renderer ABI for the new pipeline"),
            ("source", "Renderer ABI discovery"),
        ] {
            assert!(crate::memory::remember(&cfg, key, value, "today").ok);
        }
        let base = json!({"terms": ["renderer", "ABI"], "keys_only": true, "limit": 2});
        let read = |cfg: &AppConfig, args: &Value| {
            let (page, more) = recall_context(cfg, args).unwrap();
            (serde_json::from_str::<Value>(&page).unwrap(), more)
        };
        assert!(read(&cfg, &base).0.get("working").is_none());

        cfg.memory.archive_mib = Some(0);
        let mut working = base;
        working["include_working"] = json!(true);
        let (page, more) = read(&cfg, &working);
        assert!(more);
        assert_eq!(page["working"]["notes"][0]["key"], "renderer-abi");
        assert_eq!(page["working"]["notes"][0]["matched_terms"], 2);
        assert!(page["working"]["notes"][0].get("value").is_none());
        assert_eq!(page["working"]["notes"][1]["key"], "source");
        assert_eq!(page["working"]["more_matches"], true);
        assert!(!location(&cfg).unwrap().exists());

        let (batch, _) = read(&cfg, &json!({"queries": [working.clone(), working]}));
        assert_eq!(batch["pages"], json!([page.clone(), page]));
    }

    #[test]
    fn working_batch_folded_snapshot_matches_independent_queries(){
        use crate::memory::MemoryNote;
        let (_root,cfg)=fixture();
        let mut memory=load_memory(&cfg);
        for (key,value) in [("Renderer","Mixed CASE Renderer"),("ÉTÉ","ΟΣ final sigma"),("other","İSTANBUL and renderer \"quoted\"\n"),
            ("case","ÉTÉ Renderer"),("long","long content")]{
            memory.notes.insert(key.into(),MemoryNote{value:value.into(),updated_at:"now".into()});
        }
        memory.notes.get_mut("long").unwrap().value="a".repeat(2000);
        let single=WorkingSnapshot::new(&memory,false);
        let batch=WorkingSnapshot::new(&memory,true);
        assert!(single.folded.is_none()&&batch.folded.is_some());
        let arena=batch.folded.as_ref().unwrap();
        for (i,(key,note)) in memory.notes.iter().enumerate(){
            let (folded_key,folded_value)=arena.row(i);
            assert_eq!(folded_key,key.to_lowercase());
            assert_eq!(folded_value,note.value.to_lowercase());
        }
        for terms in [vec!["renderer","case"],vec!["été","ος"],vec!["i\u{307}stanbul","quoted"],vec!["absent"]]{
            let terms=terms.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let (one,_)=working_matches(&batch,&terms,1,false,65536).unwrap();
            let (all,_)=working_matches(&batch,&terms,32,false,65536).unwrap();
            let one:Value=serde_json::from_str(&one).unwrap();
            let all:Value=serde_json::from_str(&all).unwrap();
            let records=all["notes"].as_array().unwrap();
            assert_eq!(one["notes"].as_array().unwrap().first(),records.first());
            assert_eq!(one["more_matches"],records.len()>1);
            for budget in [128,512,4096,65536]{
                for limit in [1,2,32]{
                    for keys in [false,true]{
                        assert_eq!(working_matches(&single,&terms,limit,keys,budget),
                            working_matches(&batch,&terms,limit,keys,budget));
                    }
                }
            }
        }
        drop(batch);drop(single);
        memory.notes.get_mut("long").unwrap().value="Z".repeat(256*1024+1);
        assert!(WorkingSnapshot::new(&memory,true).folded.is_none());
    }
    #[test]
    fn repeated_working_term_columns_preserve_rank_and_unicode_boundaries(){
        use crate::memory::MemoryNote;
        let(_root,cfg)=fixture();
        let mut memory=load_memory(&cfg);
        for i in 0..137{
            let key=format!("{}-{i:03}",if i%3==0{"Renderer"}else{"Other"});
            let value=format!("{} ÉTÉ ΛΟΓΟΣ marker{i:03}",if i%5==0{"renderer"}else{"pipeline"});
            memory.notes.insert(key,MemoryNote{value,updated_at:"now".into()});
        }
        let single=WorkingSnapshot::new(&memory,false);
        let mut batch=WorkingSnapshot::new(&memory,true);
        let queries=[json!({"include_working":true,"terms":["RENDERER","ÉTÉ","λογος","marker001"]}),
            json!({"include_working":true,"terms":["renderer","été","λογος","marker002"]}),
            json!({"include_working":true,"goal":"Renderer ÉTÉ ΛΟΓΟΣ marker003"}),
            json!({"include_working":false,"terms":["pipeline"]}),
            json!({"include_working":true,"terms":["renderer","été","λογος","marker004"]})];
        batch.prepare_repeated(&queries);
        assert_eq!(batch.repeated.len(),3);
        assert_eq!(batch.repeated["renderer"].len(),137usize.div_ceil(4));
        let index=memory.notes.keys().position(|key| key=="Renderer-000").unwrap();
        assert_eq!((batch.repeated["renderer"][index/4]>>((index%4)*2))&3,1,"key wins over value");
        for terms in [vec!["renderer","été","λογος"],vec!["renderer","marker003"],vec!["absent"],vec!["été"]]{
            let terms=terms.into_iter().map(str::to_owned).collect::<Vec<_>>();
            for budget in [128,512,4096,65536]{
                for limit in [1,2,32]{
                    for keys in [false,true]{
                        assert_eq!(working_matches(&single,&terms,limit,keys,budget),
                            working_matches(&batch,&terms,limit,keys,budget));
                    }
                }
            }
        }
    }
    #[test]
    fn working_ranked_prefix_and_wire_budget_match_reference(){
        use crate::memory::MemoryNote;
        let(_root,cfg)=fixture();
        let mut memory=load_memory(&cfg);
        for i in 0..64{
            let key=format!("{}-{i:02}",if i%3==0{"Renderer"}else{"Other"});
            let value=format!("{} é ΟΣ \n \"quoted\" {}",if i%2==0{"renderer case"}else{"case"},if i%7==0{"x".repeat(300)}else{"short".into()});
            memory.notes.insert(key,MemoryNote{value,updated_at:"now".into()});
        }
        let terms=vec!["renderer".into(),"case".into()];
        let mut expected=memory.notes.iter().map(|(key,note)|{
            let k=key.to_lowercase();
            let v=note.value.to_lowercase();
            let keys=terms.iter().filter(|t:&&String|k.contains(t.as_str())).count();
            let hits=terms.iter().filter(|t:&&String|k.contains(t.as_str())||v.contains(t.as_str())).count();
            (hits,keys,key,note)
        }).collect::<Vec<_>>();
        expected.sort_by(|a,b|b.0.cmp(&a.0).then_with(||b.1.cmp(&a.1)).then_with(||a.2.cmp(b.2)));
        let snapshot=WorkingSnapshot::new(&memory,true);
        for limit in [1,2,8,16,32,64]{
            for keys_only in [false,true]{
                for budget in [128,512,1024,8192,65536]{
                    let mut reference=String::from("{\"notes\":[");
                    let mut used=json_payload_bytes(&reference)+json_payload_bytes("],\"more_matches\":false}");
                    let mut count=0;
                    let mut omitted=false;
                    for (score,_,key,note) in expected.iter().take(limit){
                        let mut row=json!({"key":key,"bytes":note.value.len(),"updated_at":note.updated_at,"matched_terms":score});
                        let separator=u64::from(count>0);
                        if !keys_only{
                            let mut full=row.clone();
                            full["value"]=json!(note.value);
                            if used+json_payload_bytes(&full.to_string())+separator<=budget{row=full;}
                            else{row["value_omitted"]=json!(true);}
                        }
                        let encoded=row.to_string();
                        let cost=json_payload_bytes(&encoded)+separator;
                        if used+cost>budget{break;}
                        if count>0{reference.push(',');}
                        reference.push_str(&encoded);
                        used+=cost;count+=1;omitted|=row["value_omitted"]==true;
                    }
                    let more=count<expected.len();
                    reference.push_str(&format!("],\"more_matches\":{more}}}"));
                    let(actual,flag)=working_matches(&snapshot,&terms,limit,keys_only,budget).unwrap();
                    assert_eq!(serde_json::from_str::<Value>(&actual).unwrap(),serde_json::from_str::<Value>(&reference).unwrap(),
                        "limit={limit} keys_only={keys_only} budget={budget}");
                    assert_eq!(flag,more||omitted);
                }
            }
        }
    }
    #[test]
    fn context_keeps_working_note_identity_when_its_value_exceeds_output_budget() {
        let (_root, mut cfg) = fixture();
        assert!(crate::memory::remember(&cfg, "renderer-note", &"🚀\n".repeat(600), "today").ok);
        cfg.output.max_tool_output_tokens = Some(180);
        let (text, more) = recall_context(&cfg, &json!({
            "terms": ["renderer"], "include_working": true
        })).unwrap();
        let page: Value = serde_json::from_str(&text).unwrap();
        assert!(more && json_payload_bytes(&text) <= page_budget(&cfg));
        assert_eq!(page["working"]["notes"][0]["key"], "renderer-note");
        assert_eq!(page["working"]["notes"][0]["bytes"], 3000);
        assert_eq!(page["working"]["notes"][0]["value_omitted"], true);
        assert_eq!(page["working"]["more_matches"], false);
    }
    #[test]
    fn status_reports_capacity_without_creating_or_disclosing_records(){
        let(_root,mut cfg)=fixture();
        let read=|cfg:&AppConfig|serde_json::from_str::<Value>(&status(cfg,&json!({"scope":"status"})).unwrap().0).unwrap();
        let empty=read(&cfg);
        assert_eq!(empty["archive"]["exists"],false);
        assert!(!memory_dir(&cfg).exists());
        remember(&cfg,"private-key","private archive value","now").unwrap();
        let args=json!({"task":"renderer","expected_id":0,"handoff":"private summary","snapshot_evidence":true,"archive_keys":["private-key"]});
        crate::context_checkpoints::save(&cfg,&args,"now").unwrap();
        crate::context_checkpoints::save(&cfg,&json!({"build_index":true}),"now").unwrap();
        let stats=read(&cfg);
        assert_eq!(stats["archive"]["notes"],1);
        assert_eq!(stats["archive"]["tasks"],1);
        assert_eq!(stats["archive"]["revisions"],1);
        assert_eq!(stats["archive"]["frozen_links"],1);
        assert_eq!(stats["archive"]["unique_frozen_values"],1);
        assert_eq!(stats["archive"]["history_index"],"ready");
        assert_eq!(stats["archive"]["quota_bytes"],64*1048576);
        let bytes=stats["archive"]["database_bytes"].as_u64().unwrap();
        assert_eq!(bytes,stats["archive"]["allocated_page_bytes"].as_u64().unwrap()+stats["archive"]["reusable_page_bytes"].as_u64().unwrap());
        assert!(!stats.to_string().contains("private"));
        cfg.memory.enabled=Some(false);
        let disabled=read(&cfg);
        assert_eq!(disabled["memory_enabled"],false);
        assert_eq!(disabled["archive"]["enabled"],false);
        assert_eq!(disabled["archive"]["exists"],false);
    }
    #[test]
    fn batched_searches_match_individual_pages_and_share_a_budget(){
        let(_root,mut cfg)=fixture();
        for (key,value) in [("a","verified renderer ABI"),("b","verified audio ABI"),("c","renderer Metal"),("d","unrelated")]{remember(&cfg,key,value,"now").unwrap();}
        let queries=json!([{"terms":["ABI"],"limit":1},{"query":"renderer","limit":8},{"key":"missing"},{"keys":["a","d"],"keys_only":true},{"after_key":"a","limit":1}]);
        let (text,more)=recall_batch(&cfg,&json!({"queries":queries})).unwrap();
        assert!(more);
        let pages:Value=serde_json::from_str(&text).unwrap();
        for (i,q) in queries.as_array().unwrap().iter().enumerate(){assert_eq!(pages["pages"][i],result(&cfg,q.clone()));}
        cfg.output.max_tool_output_tokens=Some(128);
        let (text,_)=recall_batch(&cfg,&json!({"queries":[{"key":"a","keys_only":true},{"key":"b","keys_only":true}]})).unwrap();
        assert!(utf16_units(&text)<=512);
        for bad in [json!({"queries":[]}),json!({"queries":[{"queries":[]}]}),json!({"queries":[{"terms":["ab"]}]}),
            json!({"queries":[{"key":"a"}],"query":"b"}),json!({"queries":vec![json!({});17]})]{
            assert!(recall_batch(&cfg,&bad).is_err(),"{bad}");
        }
    }

    #[test]
    fn context_keeps_other_sources_when_an_archive_value_is_oversized() {
        let (_root, mut cfg) = fixture();
        assert!(crate::memory::remember(&cfg, "renderer-working", "verified working result", "now").ok);
        let huge = format!("renderer {}", "\"\\\n".repeat(2400));
        remember(&cfg, "renderer-albatross", &huge, "now").unwrap();
        remember(&cfg, "renderer-zebra", "compact verification result", "now").unwrap();
        cfg.output.max_tool_output_tokens = Some(300);

        let args = json!({"terms":["renderer"],"include_working":true});
        let (text, more) = recall_context(&cfg, &args).unwrap();
        let page: Value = serde_json::from_str(&text).unwrap();
        let notes = page["archive"]["notes"].as_array().unwrap();
        let large = notes.iter().find(|note| note["key"] == "renderer-albatross").unwrap();
        assert_eq!(large["value_omitted"], true);
        assert_eq!(large["bytes"], huge.len());
        assert!(large.get("value").is_none());
        assert!(notes.iter().any(|note| note["value"] == "compact verification result"));
        assert_eq!(page["working"]["notes"][0]["value"], "verified working result");
        assert!(more);
        assert_eq!(page["archive"]["next_offset"], Value::Null);
        assert!(json_payload_bytes(&text) <= page_budget(&cfg));

        let exact = recall_value(&cfg, &json!({"key":"renderer-albatross","value_offset":0})).unwrap();
        let first: Value = serde_json::from_str(&exact.0).unwrap();
        assert!(exact.1);
        assert!(huge.starts_with(first["value"].as_str().unwrap()));
        assert_eq!(first["value_sha256"], crate::util::sha256_hex(huge.as_bytes()));
    }
    #[test]
    fn live_value_chunks_reassemble_and_cannot_mix_versions(){
        let(_root,mut cfg)=fixture();
        let original="\u{0002}é🚀\\\"\n".repeat(200);
        remember(&cfg,"long",&original,"now").unwrap();
        cfg.output.max_tool_output_tokens=Some(128);
        let mut args=json!({"key":"long","value_offset":0});
        let mut restored=String::new();
        loop{
            let (text,more)=recall_value(&cfg,&args).unwrap();
            assert!(utf16_units(&text)<=512);
            let chunk:Value=serde_json::from_str(&text).unwrap();
            assert_eq!(chunk["value_offset"],restored.len());
            restored.push_str(chunk["value"].as_str().unwrap());
            if !more{assert!(chunk["next_value_offset"].is_null());break;}
            args["value_offset"]=chunk["next_value_offset"].clone();
            args["value_sha256"]=chunk["value_sha256"].clone();
        }
        assert_eq!(restored,original);
        remember(&cfg,"long",&format!("changed{original}"),"later").unwrap();
        assert!(recall_value(&cfg,&args).is_err());
        assert!(recall_value(&cfg,&json!({"key":"long","value_offset":3})).is_err());
    }
    #[test]
    fn stale_value_cursor_checks_version_before_changed_utf8_geometry(){
        let(_root,cfg)=fixture();
        let old="abc";
        let current="é";
        let old_hash=crate::util::sha256_hex(old.as_bytes());
        let current_hash=crate::util::sha256_hex(current.as_bytes());
        for offset in [1,3] {
            let stale=value_chunk_in(&cfg,"fixture",current,"now",&json!({"value_offset":offset,"value_sha256":old_hash}),None).unwrap_err();
            assert!(stale.contains("version mismatch"),"{stale}");
            let invalid=value_chunk_in(&cfg,"fixture",current,"now",&json!({"value_offset":offset,"value_sha256":current_hash}),None).unwrap_err();
            assert!(invalid.contains("UTF-8 byte boundary"),"{invalid}");
        }
        for bad in [json!({"value_offset":1}),json!({"value_offset":1,"value_sha256":"bad"})]{
            let err=value_chunk_in(&cfg,"fixture",current,"now",&bad,None).unwrap_err();
            assert!(err.contains("version mismatch"),"{err}");
        }
    }
    #[test]
    fn value_chunk_matches_reference_at_utf8_and_cursor_boundaries(){
        let(_root,mut cfg)=fixture();
        let alphabet=(1..32).filter_map(char::from_u32).collect::<String>()+"\\\"abcé中🚀";
        let long="a".repeat(1001)+&alphabet.repeat(125);
        assert!(long.len()<=MAX_VALUE);
        for value in ["",alphabet.as_str(),long.as_str()]{
            let digest=crate::util::sha256_hex(value.as_bytes());
            let mut starts=vec![0,value.len()];
            for n in [1,8,9,10,98,99,100,998,999,1000,1001,value.len().saturating_sub(5)]{
                if n<=value.len()&&value.is_char_boundary(n){starts.push(n);}
            }
            for start in starts{
                for budget in [1,32,64,70,96,128,129,256,1024,8192]{
                    cfg.output.max_tool_output_tokens=Some(budget);
                    let args=json!({"value_offset":start,"value_sha256":digest});
                    for revision in [None,Some(9007199254740991)]{
                        let key="key\\\"é";
                        let time="time\\\"\n";
                        let render=|end|{
                            let mut obj=json!({"key":key,"updated_at":time,"total_bytes":value.len(),"value_sha256":digest,
                                "value_offset":start,"value":&value[start..end],"next_value_offset":(end<value.len()).then_some(end)});
                            if let Some(id)=revision{obj["checkpoint_id"]=json!(id);}
                            obj.to_string()
                        };
                        // Independent reference: actual serialization plus
                        // actual second-level JSON serialization length.
                        let fits=|end|serde_json::to_vec(&json!({"content":render(end)})).unwrap().len() as u64<=budget*4;
                        let mut ends=value[start..].char_indices().map(|(i,_)|start+i).collect::<Vec<_>>();
                        ends.push(value.len());
                        let count=ends.partition_point(|&end|fits(end));
                        let expected=if count==0||ends[count-1]==start&&start!=value.len(){None}
                            else{let end=ends[count-1];Some((render(end),end<value.len()))};
                        assert_eq!(value_chunk(&cfg,key,value,time,&args,revision).ok(),expected,"start={start} budget={budget} revision={revision:?}");
                    }
                }
            }
        }
    }
    #[test]
    fn large_value_terminal_null_cursor_matches_actual_serialization(){
        let(_root,mut cfg)=fixture();
        for value in ["x".repeat(10001),"x".repeat(100001),format!("{}é🚀","x".repeat(100001))]{
            let digest=crate::util::sha256_hex(value.as_bytes());
            for start in value.len()-8..=value.len(){
                if !value.is_char_boundary(start){continue;}
                let args=json!({"value_offset":start,"value_sha256":digest});
                let render=|end:usize|json!({"key":"fixture","updated_at":"now","total_bytes":value.len(),
                    "value_sha256":digest,"value_offset":start,"value":&value[start..end],
                    "next_value_offset":(end<value.len()).then_some(end)}).to_string();
                let full_tokens=(serde_json::to_vec(&json!({"content":render(value.len())})).unwrap().len() as u64).div_ceil(4);
                for budget in full_tokens.saturating_sub(3)..=full_tokens+2{
                    cfg.output.max_tool_output_tokens=Some(budget);
                    let expected=(start..=value.len()).filter(|end|value.is_char_boundary(*end))
                        .filter(|end|serde_json::to_vec(&json!({"content":render(*end)})).unwrap().len() as u64<=budget*4)
                        .last().filter(|end|*end>start||start==value.len())
                        .map(|end|(render(end),end<value.len()));
                    assert_eq!(value_chunk_in(&cfg,"fixture",&value,"now",&args,None).ok(),expected,"len={} start={start} budget={budget}",value.len());
                }
            }
        }
    }
    #[test]
    fn batched_archive_chunks_recover_exact_values_and_reject_stale_members(){
        let(_root,mut cfg)=fixture();
        let a="one é🚀\"\\\n\u{0001}".repeat(180);
        let b="two 中\t\r".repeat(150);
        remember(&cfg,"a",&a,"now").unwrap();
        remember(&cfg,"b",&b,"now").unwrap();
        cfg.output.max_tool_output_tokens=Some(256);
        let first=json!({"queries":[{"key":"a","value_offset":0},{"key":"b","value_offset":0}]});
        let mut args=first.clone();
        let mut restored=std::collections::BTreeMap::<String,String>::new();
        for _ in 0..128{
            let (text,more)=recall_batch(&cfg,&args).unwrap();
            assert!(serde_json::to_vec(&json!({"content":text})).unwrap().len()<=1024);
            let pages:Value=serde_json::from_str(&text).unwrap();
            let mut next=Vec::new();
            for page in pages["pages"].as_array().unwrap(){
                let key=page["key"].as_str().unwrap();
                let target=restored.entry(key.into()).or_default();
                assert_eq!(page["value_offset"],target.len());
                target.push_str(page["value"].as_str().unwrap());
                if !page["next_value_offset"].is_null(){
                    next.push(json!({"key":key,"value_offset":page["next_value_offset"],"value_sha256":page["value_sha256"]}));
                }
            }
            assert_eq!(more,!next.is_empty());
            if next.is_empty(){break;}
            args=json!({"queries":next});
        }
        assert_eq!(restored["a"],a);
        assert_eq!(restored["b"],b);
        let (text,_)=recall_batch(&cfg,&first).unwrap();
        let first_page:Value=serde_json::from_str(&text).unwrap();
        let old=&first_page["pages"][0];
        remember(&cfg,"a","replacement","later").unwrap();
        assert!(recall_batch(&cfg,&json!({"queries":[{"key":"b","value_offset":0},{"key":"a","value_offset":old["next_value_offset"],"value_sha256":old["value_sha256"]}]})).is_err());
        assert!(recall_batch(&cfg,&json!({"queries":[{"key":"b","value_offset":0,"terms":["two"]}]})).is_err());
        assert!(recall_batch(&cfg,&json!({"queries":[{"key":"missing","value_offset":0}]})).is_err());
        let (text,_)=recall_batch(&cfg,&json!({"queries":[{"key":"a","value_offset":0},{"key":"b","keys_only":true}]})).unwrap();
        let pages:Value=serde_json::from_str(&text).unwrap();
        assert_eq!(pages["pages"][0]["value"],"replacement");
        assert_eq!(pages["pages"][1]["notes"][0]["key"],"b");
    }
    #[test]
    fn unified_context_ranks_task_names_and_current_summaries_without_leaking_bodies(){
        let(_root,cfg)=fixture();
        let save=|task:&str,summary:&str|crate::context_checkpoints::save(&cfg,&json!({"task":task,"expected_id":0,"handoff":summary}),"now").unwrap();
        save("renderer-ÉTÉ","strong ABI match");
        save("other-task","renderer ABI ÉTÉ");
        save("unrelated-task","secret unrelated summary");
        for i in 0..10{save(&format!("recent-{i}"),"different task");}
        remember(&cfg,"renderer-abi","verified ABI and renderer","now").unwrap();
        remember(&cfg,"other","unrelated output","now").unwrap();
        let (text,more)=recall_context(&cfg,&json!({"terms":["RENDERER","ÉTÉ","ABI"]})).unwrap();
        assert!(!more);
        let body:Value=serde_json::from_str(&text).unwrap();
        assert_eq!(body["task_matches"].as_array().unwrap().len(),2);
        assert_eq!(body["task_matches"][0]["task"],"renderer-ÉTÉ");
        assert_eq!(body["task_matches"][1]["task"],"other-task");
        assert!(body["task_matches"][0].get("summary").is_none());
        assert!(!text.contains("secret unrelated summary"));
        assert_eq!(body["archive"]["notes"][0]["key"],"renderer-abi");
        assert_eq!(body["archive"]["notes"].as_array().unwrap().len(),1);
    }
    #[test]
    fn ranked_terms_are_literal_deduplicated_and_paged(){
        let(_root,cfg)=fixture();
        for (k,v) in [("renderer-abi","verified renderer ABI and Metal"),("other","Metal output"),("unicode","ÉTÉ diagnostics"),("literal","quote\" OR wildcard*"),("unrelated","network")]{remember(&cfg,k,v,"now").unwrap();}
        let query=json!({"terms":["ABI","metal","ABI"],"limit":1});
        let first=result(&cfg,query);
        assert_eq!(first["notes"][0]["key"],"renderer-abi");
        assert_eq!(first["next_offset"],1);
        let second=result(&cfg,json!({"terms":["metal","abi"],"limit":1,"offset":1}));
        assert_eq!(second["notes"][0]["key"],"other");
        assert!(second["next_offset"].is_null());
        assert_eq!(keys(&cfg,json!({"terms":["été"]})),vec!["unicode"]);
        assert_eq!(keys(&cfg,json!({"terms":["quote\" OR"]})),vec!["literal"]);
        assert!(keys(&cfg,json!({"terms":["absent"]})).is_empty());
        for bad in [json!({"terms":[]}),json!({"terms":["ab"]}),json!({"terms":["a".repeat(129)]}),
            json!({"terms":["abc"],"query":""}),json!({"terms":["abc"],"after_key":""}),json!({"terms":["a\0b"]})]{
            assert!(recall(&cfg,&bad).is_err(),"{bad}");
        }
        remember(&cfg,"renderer-abi","","later").unwrap();
        assert_eq!(keys(&cfg,json!({"terms":["metal","abi"]})),vec!["other"]);
    }

    #[test]
    fn archived_joint_evidence_ranks_before_repeated_single_terms() {
        let (_root, cfg) = fixture();
        let original = "Prior observations across the unrelated runs. ".repeat(155)
            + "The scheduler and allocator both needed a reset before every run.";
        remember(&cfg, "older-verified-receipt", &original, "earlier").unwrap();
        for i in 0..96 {
            let repeated = if i % 2 == 0 { "scheduler " } else { "allocator " };
            remember(&cfg, &format!("latest-{i:03}"), &repeated.repeat(18), "later").unwrap();
        }
        let query = json!({"terms":["scheduler","allocator"],"limit":3,"keys_only":true});
        let first = result(&cfg,query.clone());
        assert_eq!(first["notes"][0]["key"], "older-verified-receipt");
        let (combined, _) = recall_context(&cfg, &query).unwrap();
        let combined: Value = serde_json::from_str(&combined).unwrap();
        assert_eq!(combined["archive"], first);
        assert_eq!(first["next_offset"], 3);

        let mut seen = std::collections::BTreeSet::new();
        let mut page = first;
        loop {
            for row in page["notes"].as_array().unwrap() {
                assert!(seen.insert(row["key"].as_str().unwrap().to_owned()));
            }
            let Some(offset) = page["next_offset"].as_u64() else { break; };
            let mut args = query.clone();
            args["offset"] = json!(offset);
            args["limit"] = json!(17);
            page = result(&cfg, args);
        }
        assert_eq!(seen.len(), 97);
    }

    #[test]
    fn archive_offsets_cross_from_complete_hits_to_partial_hits() {
        let (_root, cfg) = fixture();
        for (key, value) in [("both-a", "Renderer queue completed"), ("both-b", "Renderer queue scheduled"),
                ("partial-a", "Queue only"), ("partial-b", "Renderer only"), ("absent", "point cloud")] {
            remember(&cfg,key,value,"now").unwrap();
        }
        let all = keys(&cfg, json!({"terms":["renderer","queue"],"keys_only":true}));
        assert_eq!(all.len(), 4);
        assert!(all[..2].iter().all(|key| key.starts_with("both-")));
        assert!(all[2..].iter().all(|key| key.starts_with("partial-")));
        for offset in 0..=all.len() {
            let single = keys(&cfg,json!({"terms":["renderer","queue"],"keys_only":true,"limit":1,"offset":offset}));
            assert_eq!(single, all.iter().skip(offset).take(1).cloned().collect::<Vec<_>>());
        }
    }
    #[test]
    fn lazy_archive_pages_keep_exact_continuation_for_all_searches(){
        let(_root,mut cfg)=fixture();
        for i in 0..64{remember(&cfg,&format!("note-{i:02}"),&format!("renderer {}","x".repeat(280)),"now").unwrap();}
        cfg.output.max_tool_output_tokens=Some(128);
        for args in [json!({"limit":64}),json!({"query":"renderer","limit":64}),
            json!({"query":"renderer","limit":8}),json!({"terms":["renderer"],"limit":64}),
            json!({"keys":["note-00","note-01","note-02"],"limit":3})]{
            let page=result(&cfg,args);
            assert_eq!(page["notes"].as_array().unwrap().len(),1);
            assert_eq!(page["notes"][0]["key"],"note-00");
            assert_eq!(page["next_offset"],1);
        }
    }
    #[test]
    fn cursor_seeks_sorted_keys_and_resumes_after_deleted_boundary(){
        let(_root,cfg)=fixture();
        assert_eq!(result(&cfg,json!({"after_key":""}))["next_after_key"],Value::Null);
        for key in ["z","a","b","é","中","quote\""]{
            remember(&cfg,key,"note","now").unwrap();
        }
        let first=result(&cfg,json!({"after_key":"","limit":2}));
        assert_eq!(first["notes"][0]["key"],"a");
        assert_eq!(first["notes"][1]["key"],"b");
        assert_eq!(first["next_after_key"],"b");
        remember(&cfg,"b","","later").unwrap();
        remember(&cfg,"aa","inserted before cursor","later").unwrap();
        let next=result(&cfg,json!({"after_key":first["next_after_key"],"limit":2}));
        assert_eq!(next["notes"][0]["key"],"quote\"");
        assert_eq!(next["notes"][1]["key"],"z");
        assert_eq!(next["next_after_key"],"z");
        let last=result(&cfg,json!({"after_key":"z","limit":2}));
        assert_eq!(last["notes"][0]["key"],"é");
        assert_eq!(last["notes"][1]["key"],"中");
        assert_eq!(last["next_after_key"],Value::Null);
        assert!(keys(&cfg,json!({"after_key":"中"})).is_empty());
        for bad in [json!({"after_key":1}),json!({"after_key":"x".repeat(257)}),json!({"after_key":"a\0b"}),
            json!({"after_key":"","offset":0}),json!({"after_key":"","query":""}),
            json!({"after_key":"","key":"a"}),json!({"after_key":"","keys":["a"]})]{
            assert!(recall(&cfg,&bad).is_err(),"{bad}");
        }
    }
    #[test]
    fn cursor_budget_returns_last_emitted_key_not_lookahead(){
        let(_root,mut cfg)=fixture();
        let names=["a\"","b","c"];
        for key in names{
            remember(&cfg,key,&"x".repeat(280),"now").unwrap();
        }
        cfg.output.max_tool_output_tokens=Some(128);
        let mut after=String::new();
        let mut seen=Vec::new();
        loop{
            let(text,more)=recall(&cfg,&json!({"after_key":after,"limit":3})).unwrap();
            assert!(crate::output_budget::approx_token_count(&text)<=128);
            let page:Value=serde_json::from_str(&text).unwrap();
            let notes=page["notes"].as_array().unwrap();
            assert_eq!(notes.len(),1);
            seen.push(notes[0]["key"].as_str().unwrap().to_owned());
            if !more{assert!(page["next_after_key"].is_null());break;}
            after=page["next_after_key"].as_str().unwrap().to_owned();
            assert_eq!(&after,seen.last().unwrap());
        }
        assert_eq!(seen,names);
    }
    #[test]
    fn batch_exact_keys_are_bounded_sorted_and_paged(){
        let(_root,mut cfg)=fixture();
        for key in ["a","b","c","Z","quote' OR 1=1 --","é"]{
            remember(&cfg,key,&format!("value {key}"),"now").unwrap();
        }
        let requested=json!(["c","a","missing","Z","a","quote' OR 1=1 --","é","z"]);
        let page=result(&cfg,json!({"keys":requested,"limit":2}));
        assert_eq!(page["next_offset"],2);
        assert_eq!(page["notes"][0]["key"],"Z");
        assert_eq!(page["notes"][1]["key"],"a");
        assert_eq!(keys(&cfg,json!({"keys":requested,"offset":2,"keys_only":true})),vec!["c","quote' OR 1=1 --","é"]);
        assert_eq!(keys(&cfg,json!({"keys":requested})),vec!["Z","a","c","quote' OR 1=1 --","é"]);
        assert!(keys(&cfg,json!({"keys":["missing"]})).is_empty());
        for bad in [json!({"keys":[]}),json!({"keys":[3]}),json!({"keys":[""]}),json!({"keys":["a"],"key":"a"}),json!({"keys":["a"],"query":""}),json!({"keys":vec!["a";65]})]{
            assert!(recall(&cfg,&bad).is_err(),"{bad}");
        }
        remember(&cfg,"huge",&"x".repeat(8192),"now").unwrap();
        cfg.output.max_tool_output_tokens=Some(128);
        let page=result(&cfg,json!({"keys":["a","huge"]}));
        assert_eq!(page["notes"].as_array().unwrap().len(),1);
        assert_eq!(page["next_offset"],1);
        assert!(recall(&cfg,&json!({"keys":["a","huge"],"offset":1})).is_err());
        assert_eq!(keys(&cfg,json!({"keys":["a","huge"],"offset":1,"keys_only":true})),vec!["huge"]);
    }
    #[test]
    fn selected_manifest_is_sorted_deduplicated_and_resumable(){
        let (_root,cfg)=fixture();
        for key in ["a","b","c","d"]{remember(&cfg,key,key,"now").unwrap();}
        let selected=json!(["d","a","d","missing","c"]);
        let args=json!({"manifest":true,"keys":selected,"limit":2});
        let first:Value=serde_json::from_str(&manifest(&cfg,&args).unwrap().0).unwrap();
        assert_eq!(first["notes"].as_array().unwrap().iter().map(|n|n["key"].as_str().unwrap()).collect::<Vec<_>>(),vec!["a","c"]);
        assert_eq!(first["next_after_key"],"c");
        assert!(first["notes"][0].get("value").is_none());
        assert_eq!(first["notes"][0]["value_sha256"],crate::util::sha256_hex(b"a"));
        let last:Value=serde_json::from_str(&manifest(&cfg,&json!({"manifest":true,"keys":selected,"after_key":"c","limit":2})).unwrap().0).unwrap();
        assert_eq!(last["notes"].as_array().unwrap().len(),1);
        assert_eq!(last["notes"][0]["key"],"d");
        assert!(last["next_after_key"].is_null());
        for bad in [json!([]),json!([null]),json!([""]),json!(["x\0"]),json!(["a".repeat(257)]),json!(vec!["a";65])]{
            assert!(manifest(&cfg,&json!({"manifest":true,"keys":bad})).is_err());
        }
        let missing:Value=serde_json::from_str(&manifest(&cfg,&json!({"manifest":true,"keys":["missing"]})).unwrap().0).unwrap();
        assert_eq!(missing["notes"],json!([]));
        assert!(missing["next_after_key"].is_null());
    }
    #[test]
    fn manifest_batch_preserves_independent_pages_and_scope_validation(){
        let (_root,cfg)=fixture();
        let queries=json!([{"manifest":true,"keys":["c","a","missing","a"],"limit":1},{"manifest":true,"after_key":"a","limit":2},{"manifest":true,"keys":["missing"]}]);
        let empty:Value=serde_json::from_str(&recall_batch(&cfg,&json!({"queries":queries})).unwrap().0).unwrap();
        assert_eq!(empty["pages"].as_array().unwrap().len(),3);
        assert!(empty["pages"].as_array().unwrap().iter().all(|p|p["notes"]==json!([])));
        for (key,value) in [("a","ÉTÉ"),("b","second"),("c","third")]{remember(&cfg,key,value,"now").unwrap();}
        let (text,more)=recall_batch(&cfg,&json!({"queries":queries})).unwrap();
        let batch:Value=serde_json::from_str(&text).unwrap();
        assert!(more);
        for (i,q) in queries.as_array().unwrap().iter().enumerate(){
            let single:Value=serde_json::from_str(&manifest(&cfg,q).unwrap().0).unwrap();
            assert_eq!(batch["pages"][i],single);
        }
        let mixed:Value=serde_json::from_str(&recall_batch(&cfg,&json!({"queries":[{"manifest":true,"keys":["a"]},{"key":"b","value_offset":0}]})).unwrap().0).unwrap();
        assert_eq!(mixed["pages"][0]["notes"][0]["value_sha256"],crate::util::sha256_hex("ÉTÉ".as_bytes()));
        assert_eq!(mixed["pages"][1]["value"],"second");
        for bad in [json!({"manifest":false}),json!({"manifest":true,"query":"a"}),json!({"manifest":true,"keys":[]}),json!({"manifest":true,"value_offset":0})]{
            assert!(recall_batch(&cfg,&json!({"queries":[{"manifest":true},bad]})).is_err());
        }
        for scope in ["context","checkpoints","transcript"]{
            assert!(batch_in(&cfg,&json!({"queries":[{"manifest":true}]}),scope).is_err());
        }
    }
    #[test]
    fn archive_manifest_and_checked_transfer_preserve_conflicts_and_replays(){
        let (_root,mut src)=fixture();
        let (_peer,dst)=fixture();
        let value="ÉTÉ\\\"\n".repeat(1000);
        remember(&src,"a",&value,"source").unwrap();
        remember(&src,"b","second","source").unwrap();
        remember(&dst,"b","local edit","destination").unwrap();
        let parse=|cfg:&AppConfig,args:Value|->Value{serde_json::from_str(&manifest(cfg,&args).unwrap().0).unwrap()};
        src.output.max_tool_output_tokens=Some(128);
        let first=parse(&src,json!({"manifest":true,"limit":1}));
        assert_eq!(first["notes"][0]["key"],"a");
        assert_eq!(first["notes"][0]["bytes"],value.len());
        assert_eq!(first["notes"][0]["value_sha256"],crate::util::sha256_hex(value.as_bytes()));
        assert!(first["notes"][0].get("value").is_none());
        let second=parse(&src,json!({"manifest":true,"after_key":first["next_after_key"]}));
        assert_eq!(second["notes"][0]["key"],"b");
        assert!(second["next_after_key"].is_null());
        let notes=json!([{"key":"a","value":value},{"key":"b","value":"second"}]);
        assert!(remember_checked_batch(&dst,&notes,&json!({"a":"none","b":"none"}),"new").is_err());
        assert_eq!(keys(&dst,json!({})),vec!["b"]);
        let local=parse(&dst,json!({"manifest":true}));
        let guards=json!({"a":"none","b":local["notes"][0]["value_sha256"]});
        let receipt:Value=serde_json::from_str(&remember_checked_batch(&dst,&notes,&guards,"new").unwrap()).unwrap();
        assert_eq!(receipt["updated"],2);
        let replay:Value=serde_json::from_str(&remember_checked_batch(&dst,&notes,&guards,"replay").unwrap()).unwrap();
        assert_eq!(replay["unchanged"],2);
        let peer=parse(&dst,json!({"manifest":true}));
        assert_eq!(peer["notes"][0]["updated_at"],"new");
        assert_eq!(peer["notes"][0]["value_sha256"],first["notes"][0]["value_sha256"]);
        assert_eq!(peer["notes"][1]["value_sha256"],second["notes"][0]["value_sha256"]);
        remember(&dst,"b","newer destination","later").unwrap();
        assert!(remember_checked_batch(&dst,&notes,&guards,"retry").is_err());
        assert_eq!(result(&dst,json!({"key":"b"}))["notes"][0]["value"],"newer destination");
        for bad in [json!({}),json!({"a":"none","b":"bad"}),json!({"a":"none","x":"none"})]{
            assert!(remember_checked_batch(&dst,&notes,&bad,"bad").is_err());
        }
        let conn=open(&dst,true).unwrap().unwrap();
        conn.execute("INSERT INTO archive_fts(archive_fts,rank) VALUES('integrity-check',1)",[]).unwrap();
    }
    #[test]
    fn batch_upserts_are_validated_atomic_and_searchable(){
        let(_root,mut cfg)=fixture();
        remember(&cfg,"existing","old marker","now").unwrap();
        for bad in [json!([]),json!([{"key":"new","value":"valid"},{"key":"bad","value":""}]),json!([{"key":"dup","value":"x"},{"key":" dup ","value":"y"}]),json!([{"key":"x","value":"x","extra":1}]),json!(vec![json!({"key":"x","value":"x"});65])]{
            assert!(remember_batch(&cfg,&bad,"later").is_err(),"{bad}");
            assert_eq!(keys(&cfg,json!({})),vec!["existing"]);
        }
        remember_batch(&cfg,&json!([{"key":"existing","value":"new marker"},{"key":" second ","value":"new marker"}]),"later").unwrap();
        assert!(keys(&cfg,json!({"query":"old marker"})).is_empty());
        assert_eq!(keys(&cfg,json!({"query":"new marker"})),vec!["existing","second"]);
        let conn=open(&cfg,true).unwrap().unwrap();
        conn.execute("INSERT INTO archive_fts(archive_fts,rank) VALUES('integrity-check',1)",[]).unwrap();
        drop(conn);
        cfg.memory.archive_mib=Some(1);
        let mut rng=0x0123456789abcdefu64;
        let mut many=vec![json!({"key":"existing","value":"must roll back"})];
        for i in 0..63{
            let value=(0..8192).map(|_|{rng^=rng<<13;rng^=rng>>7;rng^=rng<<17;(b'a'+(rng%26) as u8) as char}).collect::<String>();
            many.push(json!({"key":format!("large-{i:02}"),"value":value}));
        }
        let error=remember_batch(&cfg,&json!(many),"later").unwrap_err();
        assert!(error.to_lowercase().contains("full"),"{error}");
        assert_eq!(keys(&cfg,json!({"query":"new marker"})),vec!["existing","second"]);
        assert_eq!(keys(&cfg,json!({})),vec!["existing","second"]);
        let conn=open(&cfg,true).unwrap().unwrap();
        conn.execute("INSERT INTO archive_fts(archive_fts,rank) VALUES('integrity-check',1)",[]).unwrap();
    }
    #[test]
    fn persistence_scope_and_explicit_deletion(){
        let(root,mut cfg)=fixture();
        assert!(keys(&cfg,json!({})).is_empty());assert!(!memory_dir(&cfg).exists());
        assert!(crate::memory::remember(&cfg,"same","working note","now").ok);
        remember(&cfg,"same","archived unique marker","now").unwrap();
        assert_eq!(crate::memory::load_memory(&cfg).notes["same"].value,"working note");
        assert_eq!(result(&cfg,json!({"key":"same"}))["notes"][0]["value"],"archived unique marker");
        let mut other=cfg.clone();other.work_dir=root.path().join("other");std::fs::create_dir(&other.work_dir).unwrap();
        assert!(keys(&other,json!({})).is_empty());
        assert!(crate::memory::remember(&cfg,"same","","now").ok);
        assert_eq!(keys(&cfg,json!({"query":"unique marker"})),vec!["same"]);
        cfg.memory.archive_mib=Some(0);assert!(recall(&cfg,&json!({})).is_err());assert!(remember(&cfg,"same","new","now").is_err());
        cfg.memory.archive_mib=None;cfg.memory.enabled=Some(false);
        assert!(recall(&cfg,&json!({})).is_err());assert!(remember(&cfg,"same","","now").is_err());
        cfg.memory.enabled=Some(true);
        remember(&cfg,"same","replacement marker","later").unwrap();
        assert!(keys(&cfg,json!({"query":"unique marker"})).is_empty());
        assert_eq!(keys(&cfg,json!({"query":"REPLACEMENT MARKER"})),vec!["same"]);
        remember(&cfg,"same","","later").unwrap();
        assert!(keys(&cfg,json!({"query":"replacement marker"})).is_empty());
        remember(&cfg,"different","new record","later").unwrap();
        assert!(keys(&cfg,json!({"query":"replacement marker"})).is_empty());
        assert!(remember(&cfg,"same","","later").is_err());
        assert!(remember(&cfg,"bad\0key","value","now").is_err());
        assert!(remember(&cfg,"oversized",&"x".repeat(MAX_VALUE+1),"now").is_err());
        let conn=open(&cfg,true).unwrap().unwrap();
        conn.execute("INSERT INTO archive_fts(archive_fts,rank) VALUES('integrity-check',1)",[]).unwrap();
    }
    #[test]
    fn substring_pages_match_independent_unicode_reference(){
        let(_root,cfg)=fixture();
        let mut records=std::collections::BTreeMap::new();
        for i in 0..40{
            let key=format!("entry-{i:03}");let value=format!("common build note {i}");
            remember(&cfg,&key,&value,"now").unwrap();records.insert(key,value);
        }
        for (key,value) in [("z-é","ENGINEÉΣ"),("z-sigma","AΣA"),("z-i","İstanbul"),("z-quote","literal \"AND\" OR *"),("z-emoji","é中🦀🚀"),("z-control","a\nb\tc"),("z-spaces","A   B"),("z-punct","punctuation :: [] ^ ?"),("z-percent","a%_b") ]{
            remember(&cfg,key,value,"now").unwrap();records.insert(key.into(),value.into());
        }
        for query in ["","e","é","Σ","ENGINEÉΣ","ς","AΣA","i\u{307}","İST","é中🦀","🦀🚀","\"AND\"","OR *","a\nb","b\tc","   ",":: [","%_b","common build","entry","missing string","\" OR * \""]{
            let q=query.to_lowercase();
            let expected=records.iter().filter(|(k,v)|k.to_lowercase().contains(&q)||v.to_lowercase().contains(&q)).map(|(k,_)|k.clone()).collect::<Vec<_>>();
            for offset in [0usize,1,16,37,70]{
                let v=result(&cfg,json!({"query":query,"offset":offset,"limit":3,"keys_only":true}));
                let notes=v["notes"].as_array().unwrap();
                let actual=notes.iter().map(|n|n["key"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
                assert_eq!(actual,expected.iter().skip(offset).take(3).cloned().collect::<Vec<_>>(),"{query:?} at {offset}");
                assert!(notes.iter().all(|n|n.get("value").is_none()));
                assert_eq!(v["next_offset"],if offset+3<expected.len(){json!(offset+3)}else{Value::Null});
            }
        }
        assert!(keys(&cfg,json!({"key":"Z-é"})).is_empty());
        assert_eq!(keys(&cfg,json!({"key":"z-é"})),vec!["z-é"]);
        assert!(recall(&cfg,&json!({"query":"x","key":"z-é"})).is_err());
        assert!(recall(&cfg,&json!({"query":"\0"})).is_err());
    }
    #[test]
    fn context_budget_preserves_json_and_advancing_page(){
        let(_root,mut cfg)=fixture();
        for i in 0..10{remember(&cfg,&format!("k{i}"),&"\"🦀".repeat(38),"now").unwrap();}
        remember(&cfg,"huge",&"x".repeat(8192),"now").unwrap();
        cfg.output.max_tool_output_tokens=Some(128);
        assert!(recall(&cfg,&json!({"key":"huge"})).is_err());
        assert_eq!(keys(&cfg,json!({"key":"huge","keys_only":true})),vec!["huge"]);
        let mut offset=0u64;let mut seen=Vec::new();
        loop{
            let(text,more)=recall(&cfg,&json!({"query":"k","offset":offset,"limit":8})).unwrap();
            assert!(crate::output_budget::approx_token_count(&text)<=128);
            let v:Value=serde_json::from_str(&text).unwrap();seen.extend(v["notes"].as_array().unwrap().iter().map(|n|n["key"].as_str().unwrap().to_owned()));
            if !more{assert!(v["next_offset"].is_null());break;}
            let next=v["next_offset"].as_u64().unwrap();assert!(next>offset);offset=next;
        }
        assert_eq!(seen,(0..10).map(|i|format!("k{i}")).collect::<Vec<_>>());
    }
    #[test]
    fn quota_exhaustion_rolls_back_note_and_index(){
        let(_root,mut cfg)=fixture();cfg.memory.archive_mib=Some(1);
        remember(&cfg,"seed","valuable existing note","now").unwrap();
        let mut rng=0x0123456789abcdefu64;let mut failure=None;
        for i in 0..100{
            let value=(0..8192).map(|_|{rng^=rng<<13;rng^=rng>>7;rng^=rng<<17;(b'a'+(rng%26) as u8) as char}).collect::<String>();
            let key=format!("fill-{i}");
            if let Err(e)=remember(&cfg,&key,&value,"now"){failure=Some((key,e));break;}
        }
        let(key,error)=failure.expect("1 MiB archive must reject further rows");
        assert!(error.to_lowercase().contains("full"),"{error}");
        assert!(keys(&cfg,json!({"key":key})).is_empty());
        assert_eq!(keys(&cfg,json!({"query":"valuable existing note"})),vec!["seed"]);
        let conn=open(&cfg,true).unwrap().unwrap();
        conn.execute("INSERT INTO archive_fts(archive_fts,rank) VALUES('integrity-check',1)",[]).unwrap();
        assert!(std::fs::metadata(location(&cfg).unwrap().join("notes.sqlite3")).unwrap().len()<=1024*1024);
    }
    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_archive_database_and_public_permissions(){
        use std::os::unix::fs::{symlink,PermissionsExt};
        let(root,cfg)=fixture();remember(&cfg,"seed","value","now").unwrap();
        let path=location(&cfg).unwrap().join("notes.sqlite3");
        let actual=root.path().join("outside.sqlite3");std::fs::rename(&path,&actual).unwrap();symlink(&actual,&path).unwrap();
        assert!(recall(&cfg,&json!({})).is_err());assert!(remember(&cfg,"seed","changed","now").is_err());
        std::fs::remove_file(&path).unwrap();std::fs::rename(&actual,&path).unwrap();
        std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(recall(&cfg,&json!({})).is_err());assert!(remember(&cfg,"seed","changed","now").is_err());
        std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(result(&cfg,json!({"key":"seed"}))["notes"][0]["value"],"value");
    }
    #[test]
    fn concurrent_writers_preserve_distinct_keys(){
        let(_root,cfg)=fixture();remember(&cfg,"seed","value","now").unwrap();
        std::thread::scope(|s|{for i in 0..8{let cfg=&cfg;s.spawn(move||remember(cfg,&format!("writer-{i}"),"shared text","now").unwrap());}});
        assert_eq!(keys(&cfg,json!({"query":"shared text","limit":64})).len(),8);
    }
}
