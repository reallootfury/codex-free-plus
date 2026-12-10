//! Operator-declared revisions and bounded, offline terminology fallback.
use super::{R,archive,enabled,err,label,present,ALTERNATE_PREFIX};
use crate::types::AppConfig;
use rusqlite::{Connection,OptionalExtension,TransactionBehavior,params};
use serde_json::{Value,json};

const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS transcript_supersession(
 old_id INTEGER PRIMARY KEY,new_id INTEGER NOT NULL,declared_at TEXT NOT NULL,CHECK(old_id<>new_id)
);
CREATE INDEX IF NOT EXISTS transcript_supersession_target ON transcript_supersession(new_id);
CREATE TRIGGER IF NOT EXISTS transcript_supersession_delete AFTER DELETE ON transcript_messages
 BEGIN
  DELETE FROM transcript_supersession WHERE old_id=OLD.id;
  DELETE FROM transcript_supersession WHERE new_id=OLD.id;
 END;";

pub(super) fn exists(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_supersession')",[],|r|r.get(0)).map_err(err)
}
// Current evidence excludes both explicitly superseded and disputed
// originals. Exact and historical retrieval remain available.
pub(super) fn current_filter(conn:&Connection)->R<String>{
    let mut filter=String::new();
    if exists(conn)?{filter.push_str(" AND NOT EXISTS(SELECT 1 FROM transcript_supersession s WHERE s.old_id=n.id)");}
    if super::source_revisions::exists(conn)?{filter.push_str(" AND NOT EXISTS(SELECT 1 FROM transcript_source_revisions r WHERE r.original_id=n.id)");}
    Ok(filter)
}
fn row(conn:&Connection,conversation:&str,message:&str)->R<i64>{
    conn.prepare_cached("SELECT id FROM transcript_messages WHERE conversation=?1 AND message_id=?2").map_err(err)?
        .query_row(params![conversation,message],|r|r.get(0)).optional().map_err(err)?
        .ok_or_else(||"Exact transcript message not found".into())
}
pub(super) fn declare(cfg:&AppConfig,old:(&str,&str),new:Option<(&str,&str)>)->R<Value>{
    enabled(cfg)?;
    for (conversation,message) in std::iter::once(old).chain(new){
        label(conversation)?;label(message)?;
        if conversation.starts_with(ALTERNATE_PREFIX){return Err("Archived alternatives cannot be marked as current-project revisions".into());}
    }
    let mut conn=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    if !present(&tx)?{return Err("Exact transcript message not found".into());}
    let old_id=row(&tx,old.0,old.1)?;
    let mut changed=false;
    if let Some(new)=new{
        let new_id=row(&tx,new.0,new.1)?;
        tx.execute_batch(SCHEMA).map_err(err)?;
        let existing:Option<i64>=tx.query_row("SELECT new_id FROM transcript_supersession WHERE old_id=?1",[old_id],|r|r.get(0)).optional().map_err(err)?;
        if let Some(existing)=existing{
            if existing!=new_id{return Err("This message has a different declared replacement; clear that declaration first".into());}
        }else{
            let cycle:bool=tx.query_row("WITH RECURSIVE chain(id) AS (SELECT ?1 UNION
              SELECT s.new_id FROM transcript_supersession s JOIN chain ON s.old_id=chain.id)
              SELECT EXISTS(SELECT 1 FROM chain WHERE id=?2)",params![new_id,old_id],|r|r.get(0)).map_err(err)?;
            if cycle{return Err("Supersession would create a cycle".into());}
            tx.execute("INSERT INTO transcript_supersession VALUES (?1,?2,?3)",
                params![old_id,new_id,chrono::Utc::now().to_rfc3339()]).map_err(err)?;
            changed=true;
        }
    }else if exists(&tx)?{
        changed=tx.execute("DELETE FROM transcript_supersession WHERE old_id=?1",[old_id]).map_err(err)?>0;
    }
    tx.commit().map_err(err)?;
    let address=|(conversation,message_id)|json!({"conversation":conversation,"message_id":message_id});
    Ok(json!({"old":address(old),"replacement":new.map(address),"changed":changed,"authority":"operator_declared"}))
}

// High-confidence domain aliases. Each fallback query requires both
// anchor phrases, not a generic OR; returns no result when nothing fits.
// Terms with technical punctuation or digits never cross this path.
pub(super) fn concept(terms:&[String])->Option<&'static [&'static str]>{
    if terms.iter().any(|s|s.bytes().any(|b|b.is_ascii_digit()||matches!(b,b'/'|b'\\'|b'_'|b':'|b'+'|b'.'|b'#'))){return None;}
    let has=|variants:&[&str]|terms.iter().flat_map(|s|s.split(|c:char|!c.is_alphanumeric())).any(|w|variants.contains(&w));
    if has(&["answer","answers","reply","replies","output","response","responses"])
        &&has(&["break","breaks","drops","interrupted","incomplete","lost","disconnect"])
        &&has(&["safeguard","preserve","save","retain","recover","backup","backing","connection"]){
        Some(&["disconnect recovery","partial-response journal"])
    }else if has(&["elapsed","duration","time","latency"])&&has(&["tail","percentile","worst"]){
        Some(&["p95","latency"])
    }else{None}
}
