//! Unreviewed changed Codex source identities, never implicitly promoted.
use super::{R,Message,archive,enabled,err,label,validate,MAX_ID};
use crate::types::AppConfig;
use rusqlite::{Connection,OptionalExtension,params};
use serde_json::{Value,json};
const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS transcript_source_revisions(
 id INTEGER PRIMARY KEY AUTOINCREMENT,original_id INTEGER NOT NULL,
 conversation TEXT NOT NULL,digest TEXT NOT NULL,role TEXT NOT NULL,
 body TEXT NOT NULL,observed_at TEXT NOT NULL,UNIQUE(original_id,digest)
);
CREATE INDEX IF NOT EXISTS transcript_source_revisions_conversation
 ON transcript_source_revisions(conversation,id);
CREATE TRIGGER IF NOT EXISTS transcript_source_revisions_delete AFTER DELETE ON transcript_messages
 BEGIN DELETE FROM transcript_source_revisions WHERE original_id=OLD.id; END;";
pub(super) fn exists(conn:&Connection)->R<bool>{
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_source_revisions')")
        .map_err(err)?.query_row([],|r|r.get(0)).map_err(err)
}
pub(super) fn digest(role:&str,body:&str)->R<String>{
    Ok(crate::util::sha256_hex(&serde_json::to_vec(&(role,body)).map_err(err)?))
}
pub(super) fn observe(conn:&Connection,conversation:&str,original:i64,m:&Message,now:&str)->R<usize>{
    if !conversation.starts_with("codex-items:"){return Err("Revisions require an authorized Codex follower source".into());}
    if !exists(conn)?{conn.execute_batch(SCHEMA).map_err(err)?;}
    let hash=digest(&m.role,&m.text)?;
    let old:Option<bool>=conn.prepare_cached("SELECT role,body FROM transcript_source_revisions WHERE original_id=?1 AND digest=?2")
        .map_err(err)?.query_row(params![original,hash],|r|Ok(r.get_ref(0)?.as_str()?==m.role&&r.get_ref(1)?.as_str()?==m.text))
        .optional().map_err(err)?;
    if let Some(same)=old{
        if !same{return Err("Stored source revision digest conflict".into());}
        return Ok(0);
    }
    conn.execute("INSERT INTO transcript_source_revisions(original_id,conversation,digest,role,body,observed_at)
        VALUES(?1,?2,?3,?4,?5,?6)",params![original,conversation,hash,m.role,m.text,now]).map_err(err)?;
    if conn.last_insert_rowid()>MAX_ID{return Err("Source revision ID space exhausted".into());}
    Ok(1)
}
pub(super) fn disputed(conn:&Connection,conversation:&str)->R<usize>{
    if !exists(conn)?{return Ok(0);}
    conn.prepare_cached("SELECT count(DISTINCT original_id) FROM transcript_source_revisions WHERE conversation=?1")
        .map_err(err)?.query_row([conversation],|r|r.get(0)).map_err(err)
}
pub(super) fn inspect(cfg:&AppConfig,conversation:&str,after:i64,limit:u32,exact:Option<i64>)->R<Value>{
    enabled(cfg)?;label(conversation)?;
    if !conversation.starts_with("codex-items:")||!(0..=MAX_ID).contains(&after)||!(1..=64).contains(&limit)
        ||exact.is_some_and(|id|!(1..=MAX_ID).contains(&id)||after!=0){
        return Err("Invalid source revision selection".into());
    }
    let mut result=json!({"conversation":conversation,"revisions":[],"next_after_id":null,
        "authority":"unreviewed_source_observations"});
    let Some(conn)=archive::open(cfg,false)?else{
        return if exact.is_some(){Err("Source revision not found".into())}else{Ok(result)};
    };
    let tx=conn.unchecked_transaction().map_err(err)?;
    if !exists(&tx)?{
        return if exact.is_some(){Err("Source revision not found".into())}else{Ok(result)};
    }
    if let Some(id)=exact{
        let (message_id,role,body,hash,time):(String,String,String,String,String)=tx.query_row(
            "SELECT n.message_id,r.role,r.body,r.digest,r.observed_at FROM transcript_source_revisions r
             JOIN transcript_messages n ON n.id=r.original_id AND n.conversation=r.conversation
             WHERE r.conversation=?1 AND r.id=?2",params![conversation,id],
             |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))
            .optional().map_err(err)?.ok_or("Source revision not found")?;
        let message=Message{message_id,role,text:body};
        validate(std::slice::from_ref(&message))?;
        if digest(&message.role,&message.text)?!=hash{return Err("Source revision integrity mismatch".into());}
        return Ok(json!({"conversation":conversation,"revision_id":id,"message_id":message.message_id,
            "role":message.role,"body":message.text,"digest":hash,"observed_at":time,
            "authority":"unreviewed_source_observation"}));
    }
    let mut stmt=tx.prepare_cached("SELECT r.id,n.message_id,r.role,length(CAST(r.body AS BLOB)),r.digest,r.observed_at
        FROM transcript_source_revisions r JOIN transcript_messages n ON n.id=r.original_id AND n.conversation=r.conversation
        WHERE r.conversation=?1 AND r.id>?2 ORDER BY r.id LIMIT ?3").map_err(err)?;
    let mut rows=stmt.query(params![conversation,after,limit+1]).map_err(err)?;
    let mut entries=Vec::new();
    let mut last=after;
    while let Some(row)=rows.next().map_err(err)?{
        if entries.len()==limit as usize{result["next_after_id"]=json!(last);break;}
        last=row.get::<_,i64>(0).map_err(err)?;
        entries.push(json!({"revision_id":last,"message_id":row.get::<_,String>(1).map_err(err)?,
            "role":row.get::<_,String>(2).map_err(err)?,"body_bytes":row.get::<_,usize>(3).map_err(err)?,
            "digest":row.get::<_,String>(4).map_err(err)?,"observed_at":row.get::<_,String>(5).map_err(err)?}));
    }
    result["revisions"]=json!(entries);
    Ok(result)
}
