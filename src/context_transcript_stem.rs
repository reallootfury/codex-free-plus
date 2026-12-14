//! Opt-in, fully local English word-form index over authorized transcripts.
//! Original bodies remain in the transcript store; FTS stores postings.
use super::{R,archive,enabled,err,present,SCHEMA};
use crate::types::AppConfig;
use rusqlite::{Connection,TransactionBehavior,params};
use serde_json::{Value,json};

const INDEX_SCHEMA:&str="
CREATE VIRTUAL TABLE transcript_word_fts USING fts5(body_fold,
 content='',contentless_delete=1,tokenize='porter unicode61 remove_diacritics 0');
CREATE TABLE transcript_word_pending(id INTEGER PRIMARY KEY);
CREATE TABLE transcript_word_progress(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 cutoff INTEGER NOT NULL, cursor INTEGER NOT NULL
);
INSERT INTO transcript_word_progress VALUES(1,(SELECT COALESCE(MAX(id),0) FROM transcript_messages),0);
CREATE TRIGGER transcript_word_insert AFTER INSERT ON transcript_messages
 WHEN NEW.conversation NOT GLOB 'export-alternates:*'
 BEGIN INSERT OR IGNORE INTO transcript_word_pending VALUES(NEW.id); END;
CREATE TRIGGER transcript_word_delete AFTER DELETE ON transcript_messages
 WHEN OLD.conversation NOT GLOB 'export-alternates:*'
 BEGIN INSERT OR IGNORE INTO transcript_word_pending VALUES(OLD.id); END;
CREATE TRIGGER transcript_word_update AFTER UPDATE ON transcript_messages
 BEGIN INSERT OR IGNORE INTO transcript_word_pending VALUES(OLD.id);
       INSERT OR IGNORE INTO transcript_word_pending VALUES(NEW.id); END;";
const DROP_SCHEMA:&str="
DROP TRIGGER IF EXISTS transcript_word_insert;
DROP TRIGGER IF EXISTS transcript_word_delete;
DROP TRIGGER IF EXISTS transcript_word_update;
DROP TABLE IF EXISTS transcript_word_fts;
DROP TABLE IF EXISTS transcript_word_pending;
DROP TABLE IF EXISTS transcript_word_progress;";
const PAGE_BYTES:usize=8*1024*1024;

fn progress(c:&Connection)->R<Option<(i64,i64)>>{
    let exists:bool=c.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_word_progress')")
        .map_err(err)?.query_row([],|r|r.get(0)).map_err(err)?;
    if !exists{return Ok(None);}
    let (cursor,cutoff):(i64,i64)=c.prepare_cached("SELECT cursor,cutoff FROM transcript_word_progress WHERE singleton=1")
        .map_err(err)?.query_row([],|r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?;
    if cursor<0||cutoff<cursor{return Err("Invalid transcript stem index checkpoint".into());}
    Ok(Some((cursor,cutoff)))
}
fn pending(c:&Connection)->R<bool>{
    c.prepare_cached("SELECT EXISTS(SELECT 1 FROM transcript_word_pending)")
        .map_err(err)?.query_row([],|r|r.get(0)).map_err(err)
}
pub(super) fn status(cfg:&AppConfig)->R<Value>{
    let conn=archive::open(cfg,false)?;
    let state=conn.as_ref().map(progress).transpose()?.flatten();
    let dirty=if state.is_some(){pending(conn.as_ref().ok_or("Missing archive connection")?)?}else{false};
    Ok(json!({"exists":state.is_some(),"ready":state.is_some_and(|(cursor,cutoff)|cursor==cutoff)&&!dirty,
        "pending_updates":dirty,
        "through_row_id":state.map(|(cursor,_)|cursor),"initial_cutoff":state.map(|(_,cutoff)|cutoff)}))
}
pub(super) fn drop_index(cfg:&AppConfig)->R<Value>{
    let before=status(cfg)?;
    if before["exists"]!=true{return Ok(json!({"dropped":false}));}
    let mut conn=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    tx.execute_batch(DROP_SCHEMA).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(json!({"dropped":true,"originals_removed":0}))
}
pub(super) fn build(cfg:&AppConfig,limit:u32)->R<Value>{
    enabled(cfg)?;
    if !(1..=256).contains(&limit){return Err("Stem index page limit must be 1..256".into());}
    let mut conn=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    if !present(&tx)?{tx.execute_batch(SCHEMA).map_err(err)?;}
    if progress(&tx)?.is_none(){tx.execute_batch(INDEX_SCHEMA).map_err(err)?;}
    let (start,cutoff)=progress(&tx)?.ok_or("Missing transcript stem index checkpoint")?;
    let mut cursor=start;
    let mut count=0;
    if start<cutoff{
        let mut bytes=0usize;
        let mut stmt=tx.prepare_cached("SELECT id,length(CAST(body_fold AS BLOB)) FROM transcript_messages
            WHERE id>?1 AND id<=?2 AND conversation NOT GLOB 'export-alternates:*' ORDER BY id LIMIT ?3").map_err(err)?;
        let mut rows=stmt.query(params![start,cutoff,limit+1]).map_err(err)?;
        let mut clipped=false;
        while let Some(row)=rows.next().map_err(err)?{
            let len:usize=row.get(1).map_err(err)?;
            if count==limit||bytes.saturating_add(len)>PAGE_BYTES{
                if count==0{return Err("Stored folded transcript record exceeds the stem index page limit".into());}
                clipped=true;break;
            }
            cursor=row.get(0).map_err(err)?;
            bytes+=len;count+=1;
        }
        drop(rows);
        drop(stmt);
        if count>0{
            tx.execute("INSERT INTO transcript_word_fts(rowid,body_fold)
                SELECT id,body_fold FROM transcript_messages WHERE id>?1 AND id<=?2
                AND conversation NOT GLOB 'export-alternates:*' ORDER BY id",params![start,cursor]).map_err(err)?;
        }
        if !clipped{cursor=cutoff;}
        tx.execute("UPDATE transcript_word_progress SET cursor=?1 WHERE singleton=1",[cursor]).map_err(err)?;
    }else if pending(&tx)?{
        // Ordinary triggers keep dirty IDs only. This works with
        // trusted_schema=OFF and older writers. Recall excludes these
        // IDs until their postings agree with the real store again.
        let mut stmt=tx.prepare_cached("SELECT p.id,COALESCE(length(CAST(n.body_fold AS BLOB)),0)
          FROM transcript_word_pending p LEFT JOIN transcript_messages n ON n.id=p.id ORDER BY p.id LIMIT ?1").map_err(err)?;
        let mut rows=stmt.query([limit]).map_err(err)?;
        let mut bytes=0usize;
        let mut ids=Vec::<i64>::new();
        while let Some(row)=rows.next().map_err(err)?{
            let len:usize=row.get(1).map_err(err)?;
            if bytes.saturating_add(len)>PAGE_BYTES{
                if ids.is_empty(){return Err("Stored folded transcript record exceeds the stem index page limit".into());}
                break;
            }
            bytes+=len;
            ids.push(row.get(0).map_err(err)?);
        }
        drop(rows);
        drop(stmt);
        let mut remove=tx.prepare_cached("DELETE FROM transcript_word_fts WHERE rowid=?1").map_err(err)?;
        let mut add=tx.prepare_cached("INSERT INTO transcript_word_fts(rowid,body_fold)
            SELECT id,body_fold FROM transcript_messages WHERE id=?1 AND conversation NOT GLOB 'export-alternates:*'").map_err(err)?;
        let mut clean=tx.prepare_cached("DELETE FROM transcript_word_pending WHERE id=?1").map_err(err)?;
        for id in ids{
            remove.execute([id]).map_err(err)?;
            count+=add.execute([id]).map_err(err)? as u32;
            clean.execute([id]).map_err(err)?;
        }
    }
    let remaining=pending(&tx)?;
    tx.commit().map_err(err)?;
    Ok(json!({"indexed":count,"through_row_id":cursor,"initial_cutoff":cutoff,"pending_updates":remaining,"ready":cursor==cutoff&&!remaining}))
}
pub(super) fn build_pages(cfg:&AppConfig,limit:u32,pages:u32)->R<Value>{
    let mut output=Value::Null;
    let mut indexed=0u64;
    for _ in 0..pages{
        output=build(cfg,limit)?;
        indexed+=output["indexed"].as_u64().ok_or("Missing index receipt count")?;
        if output["ready"]==true{break;}
    }
    output["indexed"]=json!(indexed);
    Ok(output)
}
pub(super) fn maintain(cfg:&AppConfig)->R<Option<bool>>{
    if cfg.memory.transcripts_enabled!=Some(true){return Ok(None);}
    let s=status(cfg)?;
    if s["exists"]!=true{return Ok(None);}
    if s["ready"]==true{return Ok(Some(true));}
    Ok(Some(build(cfg,64)?["ready"]==true))
}

pub(super) fn suitable(terms:&[String],goal:Option<&str>)->bool{
    !terms.is_empty()&&!goal.is_some_and(|s|s.contains(['"','`']))&&terms.iter().all(|t|
        t.len()>=3&&t.len()<=40&&t.bytes().all(|b|b.is_ascii_alphabetic()))
}
pub(super) fn candidates(conn:&Connection,terms:&[String],conversation:Option<&str>,
    scope:&str,revisions:&str,limit:u64)->R<(Option<Vec<i64>>,bool)>{
    if !progress(conn)?.is_some_and(|(cursor,cutoff)|cursor==cutoff){return Ok((None,false));}
    let phrase=super::transcript_rank::fts_phrase(terms," AND ");
    let exact_sql=format!("SELECT EXISTS(SELECT 1 FROM transcript_fts JOIN transcript_messages n
         ON n.id=transcript_fts.rowid WHERE transcript_fts MATCH ?1 AND {scope}{revisions})");
    let exact:bool=conn.prepare_cached(&exact_sql).map_err(err)?
        .query_row(params![phrase,conversation],|r|r.get(0)).map_err(err)?;
    if exact{return Ok((None,false));}
    let dirty=pending(conn)?;
    // The index was fully built before these recorded updates. Keep
    // unchanged postings searchable without exposing a stale match
    // from an edited record or inventing coverage for a new one.
    let fresh=if dirty{
        " AND NOT EXISTS(SELECT 1 FROM transcript_word_pending p WHERE p.id=n.id)"
    }else{""};
    let sql=format!("SELECT n.id FROM transcript_word_fts JOIN transcript_messages n
        ON n.id=transcript_word_fts.rowid WHERE transcript_word_fts MATCH ?1 AND {scope}{revisions}{fresh}
        ORDER BY transcript_word_fts.rank ASC,n.id DESC LIMIT ?3");
    let mut stmt=conn.prepare_cached(&sql).map_err(err)?;
    let results=stmt.query_map(params![phrase,conversation,limit+1],|r|r.get(0)).map_err(err)?
        .collect::<rusqlite::Result<Vec<i64>>>().map_err(err)?;
    Ok(((!results.is_empty()).then_some(results),dirty))
}
