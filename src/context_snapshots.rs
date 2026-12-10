//! Explicit frozen evidence for named checkpoints. Values are deduplicated
//! within a project. Deletion triggers preserve the operator's ability to
//! remove archived data even when an older archive-v1 writer performs it.
use crate::{memory_archive,types::AppConfig};
use rusqlite::{Connection,OptionalExtension,Transaction,params};
use sha2::{Digest,Sha256};

type R<T>=Result<T,String>;
fn err(e:impl std::fmt::Display)->String{e.to_string()}
const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS checkpoint_snapshot_revisions(id INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS checkpoint_snapshot_blobs(
    id INTEGER PRIMARY KEY,digest BLOB NOT NULL UNIQUE,value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS checkpoint_snapshot_links(
    revision INTEGER NOT NULL,key TEXT NOT NULL,blob_id INTEGER NOT NULL,updated_at TEXT NOT NULL,
    PRIMARY KEY(revision,key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS checkpoint_snapshot_by_key ON checkpoint_snapshot_links(key);
CREATE INDEX IF NOT EXISTS checkpoint_snapshot_by_blob ON checkpoint_snapshot_links(blob_id);
CREATE TRIGGER IF NOT EXISTS checkpoint_snapshot_gc AFTER DELETE ON checkpoint_snapshot_links BEGIN
    DELETE FROM checkpoint_snapshot_blobs WHERE id=old.blob_id
        AND NOT EXISTS(SELECT 1 FROM checkpoint_snapshot_links WHERE blob_id=old.blob_id);
END;
CREATE TRIGGER IF NOT EXISTS checkpoint_snapshot_delete_history AFTER DELETE ON checkpoint_history BEGIN
    DELETE FROM checkpoint_snapshot_links WHERE revision=old.id;
    DELETE FROM checkpoint_snapshot_revisions WHERE id=old.id;
END;
CREATE TRIGGER IF NOT EXISTS checkpoint_snapshot_delete_note AFTER DELETE ON archive_notes BEGIN
    DELETE FROM checkpoint_snapshot_links WHERE key=old.key;
END;
";

pub(crate) fn exists(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='checkpoint_snapshot_revisions')",[],|r|r.get(0)).map_err(err)
}
pub(crate) fn ensure(tx:&Transaction<'_>)->R<()>{
    tx.execute_batch(SCHEMA).map_err(err)
}
pub(crate) fn frozen(conn:&Connection,id:i64)->R<bool>{
    if !exists(conn)?{return Ok(false);}
    conn.query_row("SELECT EXISTS(SELECT 1 FROM checkpoint_snapshot_revisions WHERE id=?1)",[id],|r|r.get(0)).map_err(err)
}
pub(crate) fn unchanged(tx:&Transaction<'_>,id:i64,keys:&[String])->R<bool>{
    for key in keys{
        let same:bool=tx.prepare_cached("SELECT EXISTS(
            SELECT 1 FROM checkpoint_snapshot_links l
            JOIN checkpoint_snapshot_blobs b ON b.id=l.blob_id
            JOIN archive_notes n ON n.key=l.key
            WHERE l.revision=?1 AND l.key=?2 AND n.value=b.value AND n.updated_at=l.updated_at
        )").map_err(err)?.query_row(params![id,key],|r|r.get(0)).map_err(err)?;
        if !same{return Ok(false);}
    }
    Ok(true)
}
pub(crate) fn capture(tx:&Transaction<'_>,id:i64,keys:&[String])->R<()>{
    tx.execute("INSERT INTO checkpoint_snapshot_revisions(id) VALUES(?1)",[id]).map_err(err)?;
    for key in keys{
        let (value,time):(String,String)=tx.prepare_cached("SELECT value,updated_at FROM archive_notes WHERE key=?1")
            .map_err(err)?.query_row([key],|r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?;
        if value.len()>8192||value.contains('\0')||time.len()>128{
            return Err("Invalid archived value for evidence snapshot".into());
        }
        let digest=Sha256::digest(value.as_bytes());
        tx.prepare_cached("INSERT INTO checkpoint_snapshot_blobs(digest,value) VALUES(?1,?2) ON CONFLICT(digest) DO NOTHING")
            .map_err(err)?.execute(params![&digest[..],value]).map_err(err)?;
        let (blob,same):(i64,bool)=tx.prepare_cached("SELECT id,value=?2 FROM checkpoint_snapshot_blobs WHERE digest=?1")
            .map_err(err)?.query_row(params![&digest[..],value],|r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?;
        if !same{return Err("Evidence digest collision; no checkpoint saved".into());}
        tx.prepare_cached("INSERT INTO checkpoint_snapshot_links(revision,key,blob_id,updated_at) VALUES(?1,?2,?3,?4)")
            .map_err(err)?.execute(params![id,key,blob,time]).map_err(err)?;
    }
    Ok(())
}
pub(crate) fn page(cfg:&AppConfig,conn:&Connection,id:i64)->R<(String,bool)>{
    memory_archive::snapshot_page(cfg,conn,id)
}
pub(crate) fn value(conn:&Connection,id:i64,key:&str)->R<Option<(String,String)>>{
    conn.query_row("SELECT b.value,l.updated_at FROM checkpoint_snapshot_links l
        JOIN checkpoint_snapshot_blobs b ON b.id=l.blob_id WHERE l.revision=?1 AND l.key=?2",
        params![id,key],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)
}
