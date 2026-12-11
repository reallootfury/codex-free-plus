//! Optional literal candidate index. Ordinary SQLite tables/triggers keep
//! deletion safe even with older writers and trusted_schema=OFF. Pending
//! IDs force scan fallback until synchronized; never return stale matches.
use crate::{memory_archive,types::AppConfig};
use rusqlite::{Connection,Transaction,TransactionBehavior,params};
use serde_json::{Value,json};
use std::collections::BTreeSet;
type R<T>=Result<T,String>;
fn err(e:impl std::fmt::Display)->String{e.to_string()}
const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS checkpoint_index_pending(id INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS checkpoint_index_grams(gram TEXT NOT NULL,id INTEGER NOT NULL,PRIMARY KEY(gram,id)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS checkpoint_index_by_id ON checkpoint_index_grams(id);
CREATE TRIGGER IF NOT EXISTS checkpoint_index_insert AFTER INSERT ON checkpoint_history BEGIN
    INSERT OR IGNORE INTO checkpoint_index_pending(id) VALUES(new.id);
END;
CREATE TRIGGER IF NOT EXISTS checkpoint_index_delete AFTER DELETE ON checkpoint_history BEGIN
    DELETE FROM checkpoint_index_grams WHERE id=old.id;
    DELETE FROM checkpoint_index_pending WHERE id=old.id;
END;
CREATE TRIGGER IF NOT EXISTS checkpoint_index_update AFTER UPDATE ON checkpoint_history BEGIN
    DELETE FROM checkpoint_index_grams WHERE id=old.id;
    DELETE FROM checkpoint_index_pending WHERE id=old.id;
    INSERT OR IGNORE INTO checkpoint_index_pending(id) VALUES(new.id);
END;
";
pub(crate) fn exists(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='checkpoint_index_grams')",[],|r|r.get(0)).map_err(err)
}
pub(crate) fn pending(conn:&Connection)->R<u64>{
    conn.query_row("SELECT count(*) FROM checkpoint_index_pending",[],|r|r.get(0)).map_err(err)
}
pub(crate) fn ready(conn:&Connection)->R<bool>{
    if !exists(conn)?{return Ok(false);}
    conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM checkpoint_index_pending)",[],|r|r.get(0)).map_err(err)
}
fn grams(text:&str)->impl Iterator<Item=&str>{
    let mut ends=text.char_indices().map(|(i,_)|i).collect::<Vec<_>>();
    ends.push(text.len());
    let n=ends.len().saturating_sub(3);
    (0..n).map(move |i|&text[ends[i]..ends[i+3]])
}
fn populate(tx:&Transaction<'_>,id:i64,task:&str,summary:&str)->R<()>{
    if task.len()>128||summary.len()>crate::memory::MAX_HANDOFF_BYTES||task.contains('\0')||summary.contains('\0'){
        return Err("Invalid checkpoint for indexing".into());
    }
    let task=task.to_lowercase();
    let summary=summary.to_lowercase();
    let set=grams(&task).chain(grams(&summary)).collect::<BTreeSet<_>>();
    let mut insert=tx.prepare_cached("INSERT INTO checkpoint_index_grams(gram,id) VALUES(?1,?2)").map_err(err)?;
    for gram in set{insert.execute(params![gram,id]).map_err(err)?;}
    tx.execute("DELETE FROM checkpoint_index_pending WHERE id=?1",[id]).map_err(err)?;
    Ok(())
}
pub(crate) fn index_new(tx:&Transaction<'_>,id:i64,task:&str,summary:&str)->R<()>{
    if exists(tx)?{populate(tx,id,task,summary)?;}
    Ok(())
}
/// Existing revisions are backfilled explicitly. Rebuild is atomic and
/// quota-bound. A failed rebuild leaves the previous state untouched.
pub(crate) fn build(cfg:&AppConfig,args:&Value)->R<String>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"build_index")))
        ||args["build_index"]!=true{return Err("build_index=true requires checkpoints scope without other arguments".into());}
    let mut conn=memory_archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    crate::context_checkpoints::ensure_schema(&tx)?;
    tx.execute_batch(SCHEMA).map_err(err)?;
    // Existing valid postings are retained. Initial population or old
    // writers leave pending IDs; explicitly repair only those revisions.
    tx.execute("INSERT OR IGNORE INTO checkpoint_index_pending(id) SELECT id FROM checkpoint_history WHERE NOT EXISTS(SELECT 1 FROM checkpoint_index_grams g WHERE g.id=checkpoint_history.id)",[]).map_err(err)?;
    let mut count=0u64;
    // Bounded batches, no full-history materialization in memory.
    loop{
        let rows={
            let mut stmt=tx.prepare_cached("SELECT h.id,h.task,h.summary FROM checkpoint_index_pending p JOIN checkpoint_history h ON h.id=p.id ORDER BY p.id LIMIT 128").map_err(err)?;
            let rows=stmt.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).map_err(err)?;
            rows.collect::<Result<Vec<_>,_>>().map_err(err)?
        };
        if rows.is_empty(){break;}
        for (id,task,summary) in rows{
            tx.execute("DELETE FROM checkpoint_index_grams WHERE id=?1",[id]).map_err(err)?;
            populate(&tx,id,&task,&summary)?;
            count+=1;
        }
    }
    if pending(&tx)?!=0{return Err("Orphaned checkpoint index pending entries".into());}
    tx.commit().map_err(err)?;
    Ok(json!({"indexed_revisions":count,"index_ready":true}).to_string())
}
/// Remove only the derived index, never the original history or evidence.
pub(crate) fn drop_index(cfg:&AppConfig,args:&Value)->R<String>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"drop_index")))
        ||args["drop_index"]!=true{return Err("drop_index=true requires checkpoints scope without other arguments".into());}
    if memory_archive::open(cfg,false)?.is_none(){return Ok(json!({"index_removed":false}).to_string());}
    let mut conn=memory_archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let existed=exists(&tx)?;
    if existed{
        tx.execute_batch("DROP TRIGGER IF EXISTS checkpoint_index_insert;
            DROP TRIGGER IF EXISTS checkpoint_index_delete;
            DROP TRIGGER IF EXISTS checkpoint_index_update;
            DROP TABLE checkpoint_index_grams;
            DROP TABLE checkpoint_index_pending;").map_err(err)?;
    }
    tx.commit().map_err(err)?;
    Ok(json!({"index_removed":existed}).to_string())
}
/// Select a necessary trigram using bounded posting probes. Common
/// suffixes must not force a full candidate scan for selective phrases.
/// No statistics are persisted; probes and ranking share one snapshot.
pub(crate) fn candidates<'a>(conn:&Connection,terms:&'a[impl AsRef<str>])->R<Vec<&'a str>>{
    let mut stmt=conn.prepare_cached("SELECT count(*) FROM (SELECT 1 FROM checkpoint_index_grams WHERE gram=?1 LIMIT 17)").map_err(err)?;
    let mut out=Vec::with_capacity(terms.len());
    for term in terms{
        let grams=grams(term.as_ref()).collect::<Vec<_>>();
        let Some(&last)=grams.last() else{continue;};
        let mut best=last;
        let mut count:u64=stmt.query_row([last],|r|r.get(0)).map_err(err)?;
        if count>4{
            // At most nine additional evenly spaced probes. A bounded
            // count distinguishes rare grams without walking dense lists.
            for k in [4,2,6,0,8,1,3,5,7]{
                let gram=grams[(grams.len()-1)*k/8];
                if gram==last{continue;}
                let n:u64=stmt.query_row([gram],|r|r.get(0)).map_err(err)?;
                if n<count{best=gram;count=n;}
                if count<=4{break;}
            }
        }
        if count!=0{out.push(best);}
    }
    out.sort_unstable();out.dedup();Ok(out)
}
