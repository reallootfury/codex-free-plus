//! Explicit immutable named checkpoint revisions in the existing private
//! archive. No transcript capture or automatic retention of deleted notes.
use crate::{memory::{MAX_HANDOFF_BYTES,valid_handoff_keys},memory_archive,context_snapshots,context_index,
    output_accounting::json_payload_bytes,output_budget::tool_output_token_budget,types::AppConfig};
#[cfg(test)]
use crate::output_accounting::utf16_units;
use rusqlite::{Connection,OptionalExtension,TransactionBehavior,params};
use serde::Serialize;
use serde_json::{Value,json};

type R<T>=Result<T,String>;
const MAX_ID:i64=9_007_199_254_740_991;
// Additive, lazy schema: legacy archive version 1 readers/writers continue
// to operate on their own tables, sharing the same database quota.
const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS checkpoint_history(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task TEXT NOT NULL, summary TEXT NOT NULL,
    archive_keys TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS checkpoint_task_id ON checkpoint_history(task,id DESC);
CREATE TABLE IF NOT EXISTS checkpoint_heads(task TEXT PRIMARY KEY,id INTEGER NOT NULL UNIQUE);
";
fn err(e:impl std::fmt::Display)->String{e.to_string()}
pub(crate) fn ensure_schema(conn:&Connection)->R<()>{
    conn.execute_batch(SCHEMA).map_err(err)
}
fn task_name(v:&Value)->R<&str>{
    let task=v.as_str().ok_or("Checkpoint task must be a string")?;
    if task.is_empty()||task.len()>128||task.trim()!=task||task.contains('\0'){
        return Err("Checkpoint task must be 1..128 UTF-8 bytes, trimmed and without NUL".into());
    }
    Ok(task)
}
fn id(v:&Value,allow_zero:bool)->R<i64>{
    v.as_i64().filter(|n|*n>=i64::from(!allow_zero)&&*n<=MAX_ID)
        .ok_or_else(||"Invalid checkpoint ID".into())
}
fn has_schema(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='checkpoint_history')",[],|r|r.get(0)).map_err(err)
}
fn latest(conn:&Connection,task:&str)->R<i64>{
    Ok(conn.query_row("SELECT id FROM checkpoint_heads WHERE task=?1",[task],|r|r.get(0)).optional().map_err(err)?.unwrap_or(0))
}
fn links(args:&Value)->R<Vec<String>>{
    let mut keys=match args.get("archive_keys"){
        None=>Vec::new(),
        Some(v)=>serde_json::from_value::<Vec<String>>(v.clone()).map_err(err)?,
    };
    if !valid_handoff_keys(&keys){return Err("Invalid archive_keys: up to eight exact keys, each 1..256 UTF-8 bytes".into());}
    keys.sort_unstable();keys.dedup();
    Ok(keys)
}

pub(crate) fn save(cfg:&AppConfig,args:&Value,now:&str)->R<String>{
    if args.get("build_index").is_some(){return context_index::build(cfg,args);}
    if args.get("drop_index").is_some(){return context_index::drop_index(cfg,args);}
    let obj=args.as_object().ok_or("Expected checkpoint object")?;
    if obj.keys().any(|k|!matches!(k.as_str(),"scope"|"task"|"handoff"|"expected_id"|"archive_keys"|"notes"|"delete_task"|"snapshot_evidence")){
        return Err("Unexpected named checkpoint argument".into());
    }
    let task=task_name(&args["task"])?;
    let expected=id(&args["expected_id"],true)?;
    if args.get("delete_task").is_some_and(|v|v.as_bool()!=Some(true)){
        return Err("delete_task must be true when present".into());
    }
    let deleting=args["delete_task"].as_bool()==Some(true);
    let freeze=match args.get("snapshot_evidence"){None=>false,Some(v)=>v.as_bool().ok_or("snapshot_evidence must be boolean")?};
    if deleting&&(expected==0||["handoff","archive_keys","notes","snapshot_evidence"].iter().any(|k|args.get(k).is_some())){
        return Err("Deleting a task requires its current nonzero expected_id and no handoff, archive_keys or notes".into());
    }
    let summary=if deleting{""}else{args["handoff"].as_str().ok_or("A named checkpoint requires handoff")?};
    if !deleting&&(summary.trim().is_empty()||summary.len()>MAX_HANDOFF_BYTES||summary.contains('\0')){
        return Err("Named handoff must be nonempty, at most 4096 UTF-8 bytes and without NUL".into());
    }
    let keys=links(args)?;
    let encoded=serde_json::to_string(&keys).map_err(err)?;
    let notes=match args.get("notes"){Some(v)=>memory_archive::validate_batch(v)?,None=>Default::default()};
    let mut conn=memory_archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    ensure_schema(&tx)?;
    let previous=latest(&tx,task)?;
    if previous!=expected{
        return Err(format!("Checkpoint conflict for task {task:?}: expected {expected}, current {previous}. Recover latest before retrying; nothing changed."));
    }
    if deleting{
        tx.execute("DELETE FROM checkpoint_heads WHERE task=?1",[task]).map_err(err)?;
        let count=tx.execute("DELETE FROM checkpoint_history WHERE task=?1",[task]).map_err(err)?;
        tx.commit().map_err(err)?;
        return Ok(json!({"task":task,"deleted_revisions":count}).to_string());
    }
    if freeze{context_snapshots::ensure(&tx)?;}
    // Notes and the handoff advance together or not at all. Validate all
    // linked keys inside this very transaction, including newly saved ones.
    for (&key,&value) in &notes{memory_archive::mutate_note(&tx,key,value,now)?;}
    for key in &keys{
        let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM archive_notes WHERE key=?1)",[key],|r|r.get(0)).map_err(err)?;
        if !exists{return Err(format!("Linked archive key {key:?} does not exist; checkpoint and notes unchanged."));}
    }
    if previous!=0&&notes.is_empty(){
        let same:bool=tx.query_row("SELECT summary=?2 AND archive_keys=?3 FROM checkpoint_history WHERE id=?1 AND task=?4",params![previous,summary,encoded,task],|r|r.get(0)).map_err(err)?;
        let previous_frozen=context_snapshots::frozen(&tx,previous)?;
        if same&&previous_frozen==freeze&&(!freeze||context_snapshots::unchanged(&tx,previous,&keys)?){
            tx.commit().map_err(err)?;
            return Ok(json!({"task":task,"id":previous,"unchanged":true}).to_string());
        }
    }
    tx.execute("INSERT INTO checkpoint_history(task,summary,archive_keys,updated_at) VALUES(?1,?2,?3,?4)",params![task,summary,encoded,now]).map_err(err)?;
    let current=tx.last_insert_rowid();
    if current>MAX_ID{return Err("Checkpoint ID space exhausted".into());}
    context_index::index_new(&tx,current,task,summary)?;
    if freeze{context_snapshots::capture(&tx,current,&keys)?;}
    tx.execute("INSERT INTO checkpoint_heads(task,id) VALUES(?1,?2) ON CONFLICT(task) DO UPDATE SET id=excluded.id",params![task,current]).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(json!({"task":task,"id":current,"previous_id":previous,"archived_notes":notes.len(),"snapshot_evidence":freeze}).to_string())
}

#[derive(Serialize)]
struct Wire<'a>{
    id:i64,
    task:&'a str,
    updated_at:&'a str,
    bytes:u64,
    #[serde(skip_serializing_if="Option::is_none")]
    summary:Option<&'a str>,
    #[serde(skip_serializing_if="Option::is_none")]
    archive_keys:Option<Vec<String>>,
}
fn page(cfg:&AppConfig,conn:&Connection,task:Option<&str>,limit:u64,keys_only:bool,before:Option<i64>,exact:Option<i64>)->R<(String,bool)>{
    let columns="h.id,h.task,h.updated_at,length(CAST(h.summary AS BLOB)),CASE WHEN ?1 THEN '' ELSE h.summary END,CASE WHEN ?1 THEN '[]' ELSE h.archive_keys END";
    let (sql,values):(String,Vec<rusqlite::types::Value>)=if let Some(exact)=exact{
        (format!("SELECT {columns} FROM checkpoint_history h WHERE h.task=?2 AND h.id=?3"),
            vec![i64::from(keys_only).into(),task.unwrap_or_default().to_owned().into(),exact.into()])
    }else if let Some(task)=task{
        (format!("SELECT {columns} FROM checkpoint_history h WHERE h.task=?2 AND h.id<?3 ORDER BY h.id DESC LIMIT ?4"),
            vec![i64::from(keys_only).into(),task.to_owned().into(),before.unwrap_or(MAX_ID+1).into(),((limit+1) as i64).into()])
    }else{
        (format!("SELECT {columns} FROM checkpoint_heads c JOIN checkpoint_history h ON h.id=c.id AND h.task=c.task WHERE c.id<?2 ORDER BY c.id DESC LIMIT ?3"),
            vec![i64::from(keys_only).into(),before.unwrap_or(MAX_ID+1).into(),((limit+1) as i64).into()])
    };
    let mut stmt=conn.prepare(&sql).map_err(err)?;
    let mut rows=stmt.query(rusqlite::params_from_iter(values)).map_err(err)?;
    let mut text=String::from("{\"scope\":\"checkpoints\",\"checkpoints\":[");
    let mut units=json_payload_bytes(&text);
    let budget=memory_archive::page_budget(cfg);
    let mut count=0;
    let mut last=0;
    let mut more=false;
    while let Some(row)=rows.next().map_err(err)?{
        if count==limit{more=true;break;}
        let id:i64=row.get(0).map_err(err)?;
        let task=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        let time=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
        let bytes:u64=row.get(3).map_err(err)?;
        let summary=row.get_ref(4).map_err(err)?.as_str().map_err(err)?;
        let links=row.get_ref(5).map_err(err)?.as_str().map_err(err)?;
        if task.len()>128||time.len()>128||bytes>MAX_HANDOFF_BYTES as u64||summary.len()>MAX_HANDOFF_BYTES||links.len()>13000{
            return Err("Oversized stored checkpoint".into());
        }
        let keys:Vec<String>=serde_json::from_str(links).map_err(err)?;
        if !valid_handoff_keys(&keys){return Err("Invalid stored checkpoint links".into());}
        let entry=serde_json::to_string(&Wire{id,task,updated_at:time,bytes,summary:(!keys_only).then_some(summary),archive_keys:(!keys_only).then_some(keys)}).map_err(err)?;
        let extra=json_payload_bytes(&entry)+u64::from(count>0);
        // Reserve enough for any supported numeric cursor and closing JSON.
        if units.saturating_add(extra).saturating_add(36)>budget{
            if count==0{return Err("Checkpoint exceeds output budget; use keys_only or a larger permitted budget".into());}
            more=true;break;
        }
        if count>0{text.push(',');}
        text.push_str(&entry);units+=extra;count+=1;last=id;
    }
    text.push_str(&format!("],\"next_before_id\":{}}}",if more{last.to_string()}else{"null".into()}));
    if json_payload_bytes(&text)>budget{return Err("Output budget too small for checkpoint page".into());}
    Ok((text,more))
}

pub(crate) fn recall(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    if args.get("queries").is_some(){return memory_archive::recall_checkpoint_batch(cfg,args);}
    if args.get("summary_only").is_some()||args.get("evidence_key").is_some(){
        let conn=memory_archive::open(cfg,false)?;
        let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
        let result=recall_chunk_in(cfg,args,tx.as_deref())?;
        if let Some(tx)=tx{tx.commit().map_err(err)?;}
        return Ok(result);
    }
    if args.get("terms").is_some(){return recall_ranked(cfg,args);}
    let obj=args.as_object().ok_or("Expected checkpoint query object")?;
    if obj.keys().any(|k|!matches!(k.as_str(),"scope"|"task"|"before_id"|"checkpoint_id"|"limit"|"keys_only"|"include_evidence"|"output_tokens")){
        return Err("Unexpected checkpoint recall argument".into());
    }
    let task=args.get("task").map(task_name).transpose()?;
    let before=args.get("before_id").map(|v|id(v,false)).transpose()?;
    let exact=args.get("checkpoint_id").map(|v|id(v,false)).transpose()?;
    if exact.is_some()&&(task.is_none()||before.is_some()){return Err("checkpoint_id requires task and cannot combine with before_id".into());}
    let limit=match args.get("limit"){None=>if task.is_some(){1}else{8},Some(v)=>v.as_u64().filter(|n|(1..=64).contains(n)).ok_or("Checkpoint limit must be 1..64")?};
    let keys_only=match args.get("keys_only"){None=>task.is_none(),Some(v)=>v.as_bool().ok_or("keys_only must be boolean")?};
    let include_evidence=match args.get("include_evidence"){None=>false,Some(v)=>v.as_bool().ok_or("include_evidence must be boolean")?};
    if include_evidence&&(task.is_none()||limit!=1||keys_only){
        return Err("include_evidence requires one named checkpoint (limit=1, keys_only=false)".into());
    }
    let empty=||{
        let text="{\"scope\":\"checkpoints\",\"checkpoints\":[],\"next_before_id\":null}".to_owned();
        if json_payload_bytes(&text)>memory_archive::page_budget(cfg){Err("Output budget too small for checkpoint page".into())}else{Ok((text,false))}
    };
    let Some(conn)=memory_archive::open(cfg,false)? else{return empty();};
    let tx=conn.unchecked_transaction().map_err(err)?;
    if !has_schema(&tx)?{return empty();}
    let out=if include_evidence{
        // Keep the summary intact even if linked evidence will not fit.
        // Both pages share a single read transaction and output ceiling.
        let ceiling=tool_output_token_budget(cfg);
        if ceiling<=32{return Err("Output budget too small for linked evidence".into());}
        let mut bounded=cfg.clone();
        bounded.output.max_tool_output_tokens=Some(ceiling-32);
        let (mut text,mut more)=page(&bounded,&tx,task,limit,keys_only,before,exact)?;
        let data:Value=serde_json::from_str(&text).map_err(err)?;
        let keys:Vec<&str>=data["checkpoints"].get(0).and_then(|r|r["archive_keys"].as_array())
            .map(|v|v.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let remaining=memory_archive::page_budget(cfg).saturating_sub(json_payload_bytes(&text)+80)/4;
        bounded.output.max_tool_output_tokens=Some(remaining.min(2048).max(1));
        let revision=data["checkpoints"].get(0).and_then(|r|r["id"].as_i64());
        let frozen=revision.map(|id|context_snapshots::frozen(&tx,id)).transpose()?.unwrap_or(false);
        let evidence=if frozen{context_snapshots::page(&bounded,&tx,revision.unwrap())}else{memory_archive::linked_page(&bounded,&tx,&keys)};
        text.pop();
        // Only frozen responses need extra mode metadata; legacy responses
        // keep their shape. Reserve room for this above before paging.
        if frozen{text.push_str(",\"linked_evidence_mode\":\"frozen\"");}
        match evidence{
            Ok((evidence,clipped))=>{
                text.push_str(",\"linked_evidence\":");text.push_str(&evidence);
                more|=clipped;
            }
            Err(_)=>{
                text.push_str(",\"linked_evidence_unavailable\":true");
                more=true;
            }
        }
        text.push('}');
        if json_payload_bytes(&text)>memory_archive::page_budget(cfg){return Err("Output budget too small for linked checkpoint response".into());}
        (text,more)
    }else{page(cfg,&tx,task,limit,keys_only,before,exact)?};
    tx.commit().map_err(err)?;
    Ok(out)
}

pub(crate) fn recall_chunk_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>)->R<(String,bool)>{
    if args.get("terms").is_some(){return recall_ranked_in(cfg,args,conn);}
    if args.get("summary_only").is_some(){return recall_summary_in(cfg,args,conn);}
    recall_frozen_value_in(cfg,args,conn)
}
fn recall_frozen_value_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>)->R<(String,bool)>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"task"|"checkpoint_id"|"evidence_key"|"value_offset"|"value_sha256"|"output_tokens"))){
        return Err("Frozen value paging requires task, checkpoint_id and evidence_key without other filters".into());
    }
    let task=task_name(&args["task"])?;
    let revision=id(&args["checkpoint_id"],false)?;
    let key=args["evidence_key"].as_str().ok_or("evidence_key must be a string")?;
    if key.is_empty()||key.len()>256||key.trim()!=key||key.contains('\0'){return Err("Invalid evidence_key".into());}
    let conn=conn.ok_or("Frozen checkpoint not found")?;
    if !has_schema(conn)?||!context_snapshots::frozen(conn,revision)?{
        return Err("Checkpoint has no frozen evidence".into());
    }
    let owned:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM checkpoint_history WHERE id=?1 AND task=?2)",params![revision,task],|r|r.get(0)).map_err(err)?;
    if !owned{return Err("Frozen checkpoint not found for this task".into());}
    let (value,time)=context_snapshots::value(conn,revision,key)?.ok_or("Frozen evidence not found (possibly explicitly deleted)")?;
    memory_archive::value_chunk(cfg,key,&value,&time,args,Some(revision))
}

fn recall_summary_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>)->R<(String,bool)>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"task"|"checkpoint_id"|"summary_only"|"value_offset"|"value_sha256"|"output_tokens")))
        ||args["summary_only"]!=true{return Err("summary_only=true requires task and checkpoint_id without other filters".into());}
    let task=task_name(&args["task"])?;
    let revision=id(&args["checkpoint_id"],false)?;
    let conn=conn.ok_or("Checkpoint not found")?;
    if !has_schema(conn)?{return Err("Checkpoint not found".into());}
    let mut stmt=conn.prepare_cached("SELECT summary,updated_at FROM checkpoint_history WHERE task=?1 AND id=?2").map_err(err)?;
    let (summary,time):(String,String)=stmt.query_row(
        params![task,revision],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?.ok_or("Checkpoint not found for this task")?;
    if summary.len()>MAX_HANDOFF_BYTES{return Err("Oversized stored checkpoint summary".into());}
    memory_archive::value_chunk(cfg,task,&summary,&time,args,Some(revision))
}

fn recall_ranked(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    let query=historical_query(args)?;
    let conn=memory_archive::open(cfg,false)?;
    let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let result=render_ranked(cfg,tx.as_deref(),query)?;
    if let Some(tx)=tx{tx.commit().map_err(err)?;}
    Ok(result)
}
type HistoricalQuery=(Vec<String>,usize,Option<(u32,i64)>);
fn historical_query(args:&Value)->R<HistoricalQuery>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"terms"|"limit"|"before_score"|"before_id"|"output_tokens"))){
        return Err("Historical relevance search accepts terms, limit, paired before_score/before_id and output_tokens only".into());
    }
    let terms=memory_archive::parse_terms(&args["terms"])?;
    let limit=match args.get("limit"){None=>8,Some(v)=>v.as_u64().filter(|n|(1..=64).contains(n)).ok_or("History search limit must be 1..64")? as usize};
    let before=match (args.get("before_score"),args.get("before_id")){
        (None,None)=>None,
        (Some(score),Some(revision))=>Some((score.as_u64().filter(|n|(1..=40).contains(n)).ok_or("Invalid history score cursor")? as u32,id(revision,false)?)),
        _=>return Err("History cursor requires both before_score and before_id".into()),
    };
    Ok((terms,limit,before))
}
fn recall_ranked_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>)->R<(String,bool)>{
    render_ranked(cfg,conn,historical_query(args)?)
}
fn render_ranked(cfg:&AppConfig,conn:Option<&Connection>,(terms,limit,before):HistoricalQuery)->R<(String,bool)>{
    let budget=memory_archive::page_budget(cfg);
    let (matches,more,last)=ranked(conn,&terms,CheckpointOrder::HistoricalPage{before},limit,budget.saturating_sub(160))?;
    historical_page(matches,more,last,budget)
}
pub(crate) fn render_historical_batch_page(cfg:&AppConfig,conn:Option<&Connection>,selection:RankSelection)->R<(String,bool)>{
    let budget=memory_archive::page_budget(cfg);
    let (matches,more,last)=selection.render(conn,budget.saturating_sub(160))?;
    historical_page(matches,more,last,budget)
}
fn historical_page(matches:String,more:bool,last:Option<(u32,i64)>,budget:u64)->R<(String,bool)>{
    if more&&last.is_none(){return Err("Output budget too small for history match; increase permitted output budget".into());}
    let next=if more{last.map(|(score,id)|json!({"before_score":score,"before_id":id}))}else{None};
    let text=format!("{{\"scope\":\"checkpoints\",\"matches\":{matches},\"next_cursor\":{}}}",serde_json::to_string(&next).map_err(err)?);
    if json_payload_bytes(&text)>budget{return Err("Output budget too small for history search".into());}
    Ok((text,more))
}

// Fuse fully validated ranked batches. Indexed batches are fused only when
// substantial term overlap and a dense shared posting justify a union scan.
// Sparse indexed and mixed exact/ranked requests keep the ordinary path.
// Each lane has its own cursor and bounded heap; all share one row snapshot.
pub(crate) fn batch_historical_rank(conn:Option<&Connection>,queries:&[Value])->R<Option<Vec<RankSelection>>>{
    let Some(conn)=conn.filter(|_|queries.len()>1)else{return Ok(None);};
    if !has_schema(conn)?{return Ok(None);}
    let indexed=context_index::ready(conn)?;
    let queries=queries.iter().map(historical_query).collect::<R<Vec<_>>>()?;
    let mut unique=Vec::<&str>::new();
    let lanes=queries.iter().map(|(terms,_,_)|terms.iter().map(|term|{
        unique.iter().position(|&old|old==term).unwrap_or_else(||{
            unique.push(term);unique.len()-1
        })
    }).collect::<Vec<_>>()).collect::<Vec<_>>();
    let candidates=if indexed{
        let total=lanes.iter().map(Vec::len).sum::<usize>();
        if unique.len()*4>total*3{return Ok(None);}
        let shared=unique.iter().enumerate().filter_map(|(i,&term)|lanes.iter().all(|lane|lane.contains(&i)).then_some(term)).collect::<Vec<_>>();
        if shared.is_empty(){return Ok(None);}
        let mut dense=false;
        for gram in context_index::candidates(conn,&shared)?{
            if conn.query_row("SELECT EXISTS(SELECT 1 FROM checkpoint_index_grams WHERE gram=?1 LIMIT 1 OFFSET 16)",[gram],|row|row.get::<_,bool>(0)).map_err(err)?{dense=true;break;}
        }
        if !dense{return Ok(None);}
        context_index::candidates(conn,&unique)?
    }else{Vec::new()};
    let finders=unique.iter().map(|term|memchr::memmem::Finder::new(term.as_bytes())).collect::<Vec<_>>();
    let mut weights=vec![0u32;finders.len()];
    let mut selections=queries.iter().map(|(_,limit,_)|RankSelection::new(*limit,false)).collect::<Vec<_>>();
    let sql=if indexed{
        let placeholders=std::iter::repeat_n("?",candidates.len()).collect::<Vec<_>>().join(",");
        format!("SELECT h.id,h.task,h.summary FROM (SELECT DISTINCT id FROM checkpoint_index_grams WHERE gram IN ({placeholders})) g JOIN checkpoint_history h ON h.id=g.id")
    }else{"SELECT id,task,summary FROM checkpoint_history".into()};
    let mut stmt=conn.prepare_cached(&sql).map_err(err)?;
    let mut rows=stmt.query(rusqlite::params_from_iter(candidates)).map_err(err)?;
    let mut task_scratch=String::new();
    let mut summary_scratch=String::new();
    while let Some(row)=rows.next().map_err(err)?{
        let id:i64=row.get(0).map_err(err)?;
        let task=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        let summary=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
        if task.len()>128||summary.len()>MAX_HANDOFF_BYTES{return Err("Oversized stored checkpoint".into());}
        let task=rank_fold(task,&mut task_scratch);
        let summary=rank_fold(summary,&mut summary_scratch);
        for (weight,finder) in weights.iter_mut().zip(&finders){
            *weight=4*u32::from(finder.find(task.as_bytes()).is_some())+u32::from(finder.find(summary.as_bytes()).is_some());
        }
        for ((lane,(_,limit,before)),selection) in lanes.iter().zip(&queries).zip(&mut selections){
            let score=lane.iter().map(|&i|weights[i]).sum::<u32>();
            if score!=0&&!before.is_some_and(|b|(score,id)>=b){selection.admit((0,score,id),*limit);}
        }
    }
    Ok(Some(selections))
}

/// Bounded metadata discovery only. No task body enters a new conversation
/// before the client identifies the intended task.
pub(crate) fn startup_index(cfg:&AppConfig)->Option<String>{
    if cfg.memory.archive_mib==Some(0)||!crate::memory::memory_dir(cfg).is_dir(){return None;}
    let mut bounded=cfg.clone();
    bounded.output.max_tool_output_tokens=Some(tool_output_token_budget(cfg).min(512));
    let (text,_)=recall(&bounded,&json!({"scope":"checkpoints","limit":8,"keys_only":true})).ok()?;
    let parsed:Value=serde_json::from_str(&text).ok()?;
    (!parsed["checkpoints"].as_array()?.is_empty()).then_some(text)
}

/// Rank only current task heads, not their entire historical ledger.
/// Keep a bounded top-k heap and return metadata, never unrelated bodies.
/// Rust Unicode folding matches the archive's existing literal semantics.
pub(crate) fn relevant_heads(conn:Option<&Connection>,terms:&[String],limit:usize,budget:u64)->R<(String,bool)>{
    let (text,more,_)=ranked(conn,terms,CheckpointOrder::Context{heads:true},limit,budget)?;
    Ok((text,more))
}
pub(crate) fn relevant_joint(conn:Option<&Connection>,terms:&[String],limit:usize)->R<(RankSelection,RankSelection)>{
    let (history,heads)=collect_ranked(conn,terms,CheckpointOrder::Context{heads:false},limit,true)?;
    Ok((heads.expect("joint head selection"),history))
}

pub(crate) type ContextRank = (RankSelection, Option<RankSelection>);

// Unindexed context batches share a single original-record scan. The
// read transaction belongs to the caller; retain only bounded top-k
// selections, never a second copy of checkpoint bodies. A ready index
// keeps the existing selective lookup path for each query.
pub(crate) fn batch_rank(conn:Option<&Connection>, queries:&[(Vec<String>,bool)], limit:usize)->R<Option<Vec<ContextRank>>>{
    let Some(conn)=conn.filter(|_|queries.len()>1)else{return Ok(None);};
    if !has_schema(conn)? || context_index::ready(conn)?{return Ok(None);}
    let include_history=queries.iter().any(|(_,history)|*history);
    let mut unique=Vec::<&str>::new();
    let lanes=queries.iter().map(|(terms,_)|terms.iter().map(|term|{
        unique.iter().position(|&old|old==term).unwrap_or_else(||{
            unique.push(term);unique.len()-1
        })
    }).collect::<Vec<_>>()).collect::<Vec<_>>();
    let finders=unique.iter().map(|term|memchr::memmem::Finder::new(term.as_bytes())).collect::<Vec<_>>();
    let mut weights=vec![0u32;finders.len()];
    let mut selections=queries.iter().map(|(_,history)|(RankSelection::new(limit,true),
        history.then(||RankSelection::new(limit,true)))).collect::<Vec<_>>();
    let sql=if include_history{
        "SELECT h.id,h.task,h.summary,c.id IS NOT NULL FROM checkpoint_history h LEFT JOIN checkpoint_heads c ON h.id=c.id AND h.task=c.task"
    }else{
        "SELECT h.id,h.task,h.summary,1 FROM checkpoint_history h JOIN checkpoint_heads c ON h.id=c.id AND h.task=c.task"
    };
    let mut stmt=conn.prepare_cached(sql).map_err(err)?;
    let mut rows=stmt.query([]).map_err(err)?;
    let mut task_scratch=String::new();
    let mut summary_scratch=String::new();
    while let Some(row)=rows.next().map_err(err)?{
        let id:i64=row.get(0).map_err(err)?;
        let task=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        let summary=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
        if task.len()>128||summary.len()>MAX_HANDOFF_BYTES{return Err("Oversized stored checkpoint".into());}
        let head:bool=row.get(3).map_err(err)?;
        let task=rank_fold(task,&mut task_scratch);
        let summary=rank_fold(summary,&mut summary_scratch);
        for (weight,finder) in weights.iter_mut().zip(&finders){
            *weight=4*u32::from(finder.find(task.as_bytes()).is_some())+u32::from(finder.find(summary.as_bytes()).is_some());
        }
        for (lane,(heads,history)) in lanes.iter().zip(&mut selections){
            if !head&&history.is_none(){continue;}
            let (score,coverage)=lane.iter().fold((0,0),|(score,coverage),&i|{
                (score+weights[i],coverage+u32::from(weights[i]!=0))
            });
            if score==0{continue;}
            let candidate=(coverage,score,id);
            if head{heads.admit(candidate,limit);}
            if let Some(history)=history{history.admit(candidate,limit);}
        }
    }
    Ok(Some(selections))
}
enum CheckpointOrder {
    Context { heads: bool },
    HistoricalPage { before: Option<(u32, i64)> },
}

// Reuse bounded ASCII buffers across candidate rows. Unicode must retain
// str::to_lowercase semantics (including context-dependent case folding).
fn rank_fold<'a>(text:&'a str,scratch:&'a mut String)->std::borrow::Cow<'a,str>{
    if text.is_ascii(){
        scratch.clear();
        scratch.push_str(text);
        scratch.make_ascii_lowercase();
        std::borrow::Cow::Borrowed(scratch)
    }else{
        std::borrow::Cow::Owned(text.to_lowercase())
    }
}

type RankKey=(u32,u32,i64);
pub(crate) struct RankSelection{
    top:std::collections::BinaryHeap<std::cmp::Reverse<RankKey>>,
    matched:usize,
    coverage:bool,
}
impl RankSelection{
    fn new(limit:usize,coverage:bool)->Self{
        Self{top:std::collections::BinaryHeap::with_capacity(limit),matched:0,coverage}
    }
    fn admit(&mut self,candidate:RankKey,limit:usize){
        self.matched+=1;
        if self.top.len()<limit{self.top.push(std::cmp::Reverse(candidate));}
        else if self.top.peek().is_some_and(|v|candidate>v.0){
            *self.top.peek_mut().expect("nonempty heap")=std::cmp::Reverse(candidate);
        }
    }
    pub(crate) fn render_context(self,conn:Option<&Connection>,budget:u64)->R<(String,bool)>{
        let (text,more,_)=self.render(conn,budget)?;
        Ok((text,more))
    }
    fn render(self,conn:Option<&Connection>,budget:u64)->R<(String,bool,Option<(u32,i64)>)>{
        if self.top.is_empty(){return Ok(("[]".into(),false,None));}
        let conn=conn.ok_or("Missing checkpoint snapshot")?;
        let mut selected=self.top.into_iter().map(|r|r.0).collect::<Vec<_>>();
        selected.sort_unstable_by(|a,b|b.cmp(a));
        let mut text=String::from("[");
        let mut units=1u64;
        let mut count=0usize;
        let mut last=None;
        let mut stmt=conn.prepare_cached("SELECT task,updated_at,length(CAST(summary AS BLOB)) FROM checkpoint_history WHERE id=?1").map_err(err)?;
        for (coverage,score,id) in selected{
            let (task,time,bytes):(String,String,u64)=stmt.query_row([id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(err)?;
            if task.len()>128||time.len()>128||bytes>MAX_HANDOFF_BYTES as u64{return Err("Oversized stored checkpoint".into());}
            let mut item=json!({"id":id,"task":task,"updated_at":time,"bytes":bytes,"score":score});
            if self.coverage { item["matched_terms"] = json!(coverage); }
            let item = item.to_string();
            let extra=json_payload_bytes(&item)+u64::from(count>0);
            if units.saturating_add(extra).saturating_add(1)>budget{break;}
            if count>0{text.push(',');}
            text.push_str(&item);units+=extra;count+=1;last=Some((score,id));
        }
        text.push(']');
        Ok((text,count<self.matched,last))
    }
}
fn ranked(conn:Option<&Connection>,terms:&[String],order:CheckpointOrder,limit:usize,budget:u64)->R<(String,bool,Option<(u32,i64)>)>{
    collect_ranked(conn,terms,order,limit,false)?.0.render(conn,budget)
}
fn collect_ranked(conn:Option<&Connection>,terms:&[String],order:CheckpointOrder,limit:usize,joint:bool)->R<(RankSelection,Option<RankSelection>)>{
    let (heads, prioritize_coverage, before) = match order {
        CheckpointOrder::Context { heads } => (heads, true, None),
        CheckpointOrder::HistoricalPage { before } => (false, false, before),
    };
    let mut selection=RankSelection::new(limit,prioritize_coverage);
    let mut head_selection=joint.then(||RankSelection::new(limit,true));
    let Some(conn)=conn else{return Ok((selection,head_selection));};
    if !has_schema(conn)?{return Ok((selection,head_selection));}
    {
        let join=if joint{" LEFT JOIN checkpoint_heads c ON h.id=c.id AND h.task=c.task"}
            else if heads{" JOIN checkpoint_heads c ON h.id=c.id AND h.task=c.task"}else{""};
        let columns=if joint{"h.id,h.task,h.summary,c.id IS NOT NULL"}else{"h.id,h.task,h.summary"};
        // The derived index is optional. A failed index readiness/probe
        // must not hide original checkpoint history. The full scan uses
        // the same literal predicate, score and cursor as the indexed path.
        let candidates=match context_index::ready(conn).and_then(|ready|{
            if ready{context_index::candidates(conn,terms).map(Some)}else{Ok(None)}
        }){
            Ok(candidates)=>candidates,
            Err(_)=>{
                tracing::debug!("Checkpoint index unavailable; scanning original records");
                None
            }
        };
        let indexed=candidates.is_some();
        let candidates=candidates.unwrap_or_default();
        if indexed&&candidates.is_empty(){return Ok((selection,head_selection));}
        let sql=if indexed{
            let placeholders=std::iter::repeat_n("?",candidates.len()).collect::<Vec<_>>().join(",");
            format!("SELECT {columns} FROM (SELECT DISTINCT id FROM checkpoint_index_grams WHERE gram IN ({placeholders})) g JOIN checkpoint_history h ON h.id=g.id{join}")
        }else{format!("SELECT {columns} FROM checkpoint_history h{join}")};
        let mut stmt=conn.prepare_cached(&sql).map_err(err)?;
        let mut rows=stmt.query(rusqlite::params_from_iter(candidates)).map_err(err)?;
        let finders=terms.iter().map(|term|memchr::memmem::Finder::new(term.as_bytes())).collect::<Vec<_>>();
        let mut task_scratch=String::new();
        let mut summary_scratch=String::new();
        while let Some(row)=rows.next().map_err(err)?{
            let id:i64=row.get(0).map_err(err)?;
            let task=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
            let summary=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
            if task.len()>128||summary.len()>MAX_HANDOFF_BYTES{return Err("Oversized stored checkpoint".into());}
            let task=rank_fold(task,&mut task_scratch);
            let summary=rank_fold(summary,&mut summary_scratch);
            let (score, coverage) = finders.iter().fold((0, 0), |(score, coverage), finder| {
                let weight = 4*u32::from(finder.find(task.as_bytes()).is_some()) + u32::from(finder.find(summary.as_bytes()).is_some());
                (score + weight, coverage + u32::from(weight != 0))
            });
            if score==0||before.is_some_and(|b|(score,id)>=b){continue;}
            // A well-named task remains a useful tie-break between records
            // covering the same amount of the current goal. Keep explicit
            // history pages compatible with their existing score cursor.
            let candidate=(if prioritize_coverage { coverage } else { 0 },score,id);
            selection.admit(candidate,limit);
            if let Some(heads)=head_selection.as_mut(){
                if row.get::<_,bool>(3).map_err(err)?{heads.admit((coverage,score,id),limit);}
            }
        }
    }
    Ok((selection,head_selection))
}

#[cfg(test)]
mod tests{
    use super::*;
    fn fixture()->(tempfile::TempDir,AppConfig){
        let root=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
        (root,cfg)
    }
    fn saved(cfg:&AppConfig,args:Value)->i64{
        serde_json::from_str::<Value>(&save(cfg,&args,"now").unwrap()).unwrap()["id"].as_i64().unwrap()
    }
    fn read(cfg:&AppConfig,args:Value)->Value{
        serde_json::from_str(&recall(cfg,&args).unwrap().0).unwrap()
    }

    #[test]
    fn batch_rank_matches_independent_current_and_historical_queries(){
        let(_root,cfg)=fixture();
        let old=saved(&cfg,json!({"task":"renderer-ÉTÉ","expected_id":0,"handoff":"old renderer ABI Καλημέρα"}));
        saved(&cfg,json!({"task":"renderer-ÉTÉ","expected_id":old,"handoff":"new graphics build"}));
        for i in 0..12{
            saved(&cfg,json!({"task":format!("task-{i}"),"expected_id":0,"handoff":format!("renderer ABI marker-{i} ÉTÉ Καλημέρα")}));
        }
        let queries=vec![(vec!["renderer".into(),"abi".into()],true),
            (vec!["été".into(),"καλημέρα".into()],false),
            (vec!["abi".into(),"marker-5".into()],true),
            (vec!["no-match".into()],false)];
        let check=|conn:&Connection,queries:&[(Vec<String>,bool)]|{
            for limit in [1,4,8]{
                let ranks=batch_rank(Some(conn),queries,limit).unwrap().unwrap();
                for ((terms,history),(heads,previous)) in queries.iter().zip(ranks){
                    assert_eq!(heads.render_context(Some(conn),4096).unwrap(),relevant_heads(Some(conn),terms,limit,4096).unwrap());
                    if *history{
                        let (_,expected)=relevant_joint(Some(conn),terms,limit).unwrap();
                        assert_eq!(previous.unwrap().render_context(Some(conn),4096).unwrap(),expected.render_context(Some(conn),4096).unwrap());
                    }else{assert!(previous.is_none());}
                }
            }
        };
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        check(&conn,&queries);
        check(&conn,&queries.iter().map(|(terms,_)|(terms.clone(),false)).collect::<Vec<_>>());
        drop(conn);
        save(&cfg,&json!({"build_index":true}),"now").unwrap();
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        assert!(batch_rank(Some(&conn),&queries,8).unwrap().is_none(),"ready selective index stays in use");
    }
    #[test]
    fn ranked_checkpoint_batch_matches_independent_pages_and_chunks(){
        let (_root,mut cfg)=fixture();
        cfg.output.max_tool_output_tokens=Some(4096);
        let old=saved(&cfg,json!({"task":"renderer","expected_id":0,"handoff":"old ABI ÉTÉ"}));
        saved(&cfg,json!({"task":"renderer","expected_id":old,"handoff":"new ABI"}));
        saved(&cfg,json!({"task":"other","expected_id":0,"handoff":"ABI ÉTÉ"}));
        let q=json!({"terms":["abi"],"limit":1});
        let first=read(&cfg,q.clone());
        let second=json!({"terms":["abi"],"limit":1,"before_score":first["next_cursor"]["before_score"],"before_id":first["next_cursor"]["before_id"]});
        let unicode=json!({"terms":["ÉTÉ"],"limit":4});
        let missing=json!({"terms":["missing"],"limit":4});
        let queries=vec![q,second,unicode,missing];
        let expected=queries.iter().map(|q|read(&cfg,q.clone())).collect::<Vec<_>>();
        let args=json!({"scope":"checkpoints","queries":queries});
        assert_eq!(read(&cfg,args.clone())["pages"],json!(expected));
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        let tx=conn.unchecked_transaction().unwrap();
        for budget in [128,256,4096]{
            let mut bounded=cfg.clone();bounded.output.max_tool_output_tokens=Some(budget);
            let ranks=batch_historical_rank(Some(&tx),&queries).unwrap().expect("unindexed queries share one scan");
            assert_eq!(ranks.len(),queries.len());
            for (rank,query) in ranks.into_iter().zip(&queries){
                assert_eq!(render_historical_batch_page(&bounded,Some(&tx),rank),recall_ranked_in(&bounded,query,Some(&tx)));
            }
        }
        tx.commit().unwrap();drop(conn);
        let mixed=json!({"scope":"checkpoints","queries":[queries[0],{"task":"renderer","checkpoint_id":old,"summary_only":true}]});
        let result=read(&cfg,mixed);
        assert_eq!(result["pages"][0],expected[0]);
        assert_eq!(result["pages"][1]["value"],"old ABI ÉTÉ");
        assert!(recall(&cfg,&json!({"queries":[{"terms":["abi"],"before_id":old}]})).is_err());
        assert!(recall(&cfg,&json!({"queries":[{"terms":["abi"],"summary_only":true}]})).is_err());
        save(&cfg,&json!({"build_index":true}),"now").unwrap();
        assert_eq!(read(&cfg,args.clone())["pages"],json!(expected));
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        assert!(batch_historical_rank(Some(&conn),&queries).unwrap().is_none(),"ready index stays selective");
        drop(conn);
        let conn=memory_archive::open(&cfg,true).unwrap().unwrap();
        conn.execute_batch("DROP TABLE checkpoint_index_pending").unwrap();drop(conn);
        assert_eq!(read(&cfg,args)["pages"],json!(expected));
    }
    #[test]
    fn overlapping_indexed_history_batch_matches_sparse_and_unindexed_pages(){
        let (_root,mut cfg)=fixture();
        cfg.output.max_tool_output_tokens=Some(4096);
        for i in 0..32{
            saved(&cfg,json!({"task":format!("renderer-{i:02}"),"expected_id":0,"handoff":format!("Common ABI ÉTÉ marker-{i:02}")}));
        }
        let first=json!({"terms":["common","abi","ÉTÉ","marker-01"],"limit":2});
        let cursor=read(&cfg,first.clone())["next_cursor"].clone();
        let queries=vec![first,json!({"terms":["common","abi","ÉTÉ","marker-02"],"limit":3}),json!({"terms":["common","abi","ÉTÉ","marker-01"],"limit":4,"before_score":cursor["before_score"],"before_id":cursor["before_id"]}),json!({"terms":["common","abi","ÉTÉ","missing"],"limit":4})];
        let args=json!({"scope":"checkpoints","queries":queries});
        let expected=read(&cfg,args.clone());
        save(&cfg,&json!({"build_index":true}),"now").unwrap();
        assert_eq!(read(&cfg,args.clone()),expected);
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        let tx=conn.unchecked_transaction().unwrap();
        for budget in [128,256,4096]{
            let mut bounded=cfg.clone();bounded.output.max_tool_output_tokens=Some(budget);
            let ranks=batch_historical_rank(Some(&tx),&queries).unwrap().expect("overlapping dense indexed queries fuse");
            assert_eq!(ranks.len(),queries.len());
            for (rank,q) in ranks.into_iter().zip(&queries){
                assert_eq!(render_historical_batch_page(&bounded,Some(&tx),rank),recall_ranked_in(&bounded,q,Some(&tx)));
            }
        }
        let sparse=vec![json!({"terms":["marker-01"]}),json!({"terms":["marker-02"]})];
        assert!(batch_historical_rank(Some(&tx),&sparse).unwrap().is_none());
        tx.commit().unwrap();drop(conn);
        let conn=memory_archive::open(&cfg,true).unwrap().unwrap();
        conn.execute("INSERT INTO checkpoint_index_pending(id) VALUES(1)",[]).unwrap();drop(conn);
        assert_eq!(read(&cfg,args),expected);
    }
    #[test]
    fn batched_checkpoint_chunks_recover_summary_and_frozen_evidence(){
        let(_root,mut cfg)=fixture();
        let summary="historical summary é 🚀 \"\\\n".repeat(80);
        let evidence="frozen evidence 中 \u{0002}\t".repeat(100);
        let revision=saved(&cfg,json!({"task":"renderer","expected_id":0,"handoff":summary,
            "archive_keys":["abi"],"notes":[{"key":"abi","value":evidence}],"snapshot_evidence":true}));
        memory_archive::remember(&cfg,"abi","current value","later").unwrap();
        cfg.output.max_tool_output_tokens=Some(256);
        let mut queries=vec![json!({"task":"renderer","checkpoint_id":revision,"summary_only":true,"value_offset":0}),
            json!({"task":"renderer","checkpoint_id":revision,"evidence_key":"abi","value_offset":0})];
        let mut restored=std::collections::BTreeMap::<String,String>::new();
        for _ in 0..128{
            let (text,more)=recall(&cfg,&json!({"queries":queries})).unwrap();
            assert!(json_payload_bytes(&text)+14<=1024);
            let body:Value=serde_json::from_str(&text).unwrap();
            let pages=body["pages"].as_array().unwrap();
            assert_eq!(pages.len(),queries.len());
            let mut next=Vec::new();
            for (page,mut query) in pages.iter().zip(queries){
                assert_eq!(page["checkpoint_id"],revision);
                let target=restored.entry(page["key"].as_str().unwrap().into()).or_default();
                assert_eq!(page["value_offset"],target.len());
                target.push_str(page["value"].as_str().unwrap());
                if !page["next_value_offset"].is_null(){
                    query["value_offset"]=page["next_value_offset"].clone();
                    query["value_sha256"]=page["value_sha256"].clone();
                    next.push(query);
                }
            }
            assert_eq!(more,!next.is_empty());
            if next.is_empty(){break;}
            queries=next;
        }
        assert_eq!(restored["renderer"],summary);
        assert_eq!(restored["abi"],evidence);
        assert!(recall(&cfg,&json!({"queries":[{"task":"other","checkpoint_id":revision,"evidence_key":"abi"}]})).is_err());
        assert!(recall(&cfg,&json!({"queries":[{"task":"renderer","checkpoint_id":revision,"summary_only":true,"evidence_key":"abi"}]})).is_err());
        memory_archive::remember(&cfg,"abi","","later").unwrap();
        assert!(recall(&cfg,&json!({"queries":[{"task":"renderer","checkpoint_id":revision,"evidence_key":"abi"}]})).is_err());
    }
    #[test]
    fn rank_fold_matches_reference_for_reused_ascii_and_unicode_buffers(){
        let mut scratch=String::new();
        for text in ["","long ASCII UPPERCASE","tiny","İ ÉTÉ ΟΣ","another ASCII row","κόσμος","a\0B"]{
            assert_eq!(rank_fold(text,&mut scratch),text.to_lowercase());
        }
    }
    #[test]
    fn unavailable_derived_checkpoint_index_preserves_original_recall(){
        let (_root,cfg)=fixture();
        saved(&cfg,json!({"task":"renderer","expected_id":0,"handoff":"Verified allocator recovery."}));
        saved(&cfg,json!({"task":"other","expected_id":0,"handoff":"Unrelated source update."}));
        let args=json!({"scope":"checkpoints","terms":["allocator"],"limit":1});
        let expected=read(&cfg,args.clone());
        save(&cfg,&json!({"build_index":true}),"now").unwrap();
        assert_eq!(read(&cfg,args.clone()),expected);
        let conn=memory_archive::open(&cfg,true).unwrap().unwrap();
        conn.execute_batch("DROP TABLE checkpoint_index_pending").unwrap();
        drop(conn);
        assert_eq!(read(&cfg,args),expected);
        let page=memory_archive::recall_context(&cfg,&json!({"scope":"context","terms":["allocator"]})).unwrap().0;
        let parsed:Value=serde_json::from_str(&page).unwrap();
        assert_eq!(parsed["task_matches"][0]["task"],"renderer");
    }
    #[test]
    fn adaptive_trigram_filter_matches_scan_for_common_suffixes_and_unicode(){
        let(_root,cfg)=fixture();
        for i in 0..96{
            let text=format!("marker-{i:04} common suffix ÉTÉ Καλημέρα {}","verified".repeat(4));
            saved(&cfg,json!({"task":format!("task-{i:04}"),"expected_id":0,"handoff":text}));
        }
        let queries=[json!({"terms":["marker-0042 common"],"limit":8}),
            json!({"terms":["marker-0031 common suffix","marker-0075 common suffix","ZZZZ"]}),
            json!({"terms":["ÉTÉ ΚΑΛΗΜΈΡΑ"],"limit":8}),json!({"terms":["marker","common"],"limit":8}),
            json!({"terms":["absent ΩΩΩ"]}),json!({"terms":["0042 common suffix ÉTÉ"],"limit":1})];
        let expected=queries.iter().map(|q|read(&cfg,q.clone())).collect::<Vec<_>>();
        save(&cfg,&json!({"build_index":true}),"now").unwrap();
        for (q,expected) in queries.iter().zip(expected){assert_eq!(read(&cfg,q.clone()),expected,"{q}");}
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        let terms=vec!["marker-0042 common".to_string()];
        let grams=context_index::candidates(&conn,&terms).unwrap();
        assert_eq!(grams.len(),1);
        let n:u64=conn.query_row("SELECT count(*) FROM checkpoint_index_grams WHERE gram=?1",[grams[0]],|r|r.get(0)).unwrap();
        assert!(n<96,"selected {grams:?} with {n} postings");
    }
    #[test]
    fn context_keeps_checkpoint_evidence_covering_the_goal_ahead_of_title_only_hits() {
        let (_root, cfg) = fixture();
        let old = saved(&cfg, json!({"task":"decision-archive","expected_id":0,
            "handoff":"The renderer allocator required a separate staging block."}));
        saved(&cfg, json!({"task":"decision-archive","expected_id":old,
            "handoff":"A later documentation change is pending."}));
        let current = saved(&cfg, json!({"task":"validation-receipt","expected_id":0,
            "handoff":"The renderer allocator passed the new validation check."}));
        for n in 0..12 {
            saved(&cfg, json!({"task":format!("renderer-noise-{n:02}"),"expected_id":0,
                "handoff":"Routine standalone maintenance report."}));
        }
        let terms = json!(["renderer","allocator"]);
        let args = json!({"scope":"context","include_history":true,"terms":terms});
        let (page, more) = memory_archive::recall_context(&cfg,&args).unwrap();
        let context: Value = serde_json::from_str(&page).unwrap();
        assert!(more);
        assert_eq!(context["task_matches"][0]["id"],current);
        assert_eq!(context["history_matches"][1]["id"],old);
        assert_eq!(context["task_matches"][0]["matched_terms"],2);
        assert_eq!(context["history_matches"][1]["score"],2);
        assert!(context["history_matches"][1].get("summary").is_none());
        // Explicit history pagination retains its existing score/ID order.
        let direct=read(&cfg,json!({"scope":"checkpoints","terms":terms,"limit":1}));
        assert_eq!(direct["matches"][0]["task"],"renderer-noise-11");
        assert_eq!(direct["next_cursor"]["before_score"],4);
        let next=read(&cfg,json!({"scope":"checkpoints","terms":terms,"limit":1,
            "before_score":direct["next_cursor"]["before_score"],"before_id":direct["next_cursor"]["before_id"]}));
        assert_eq!(next["matches"][0]["task"],"renderer-noise-10");
        save(&cfg,&json!({"build_index":true}),"now").unwrap();
        assert_eq!(memory_archive::recall_context(&cfg,&args).unwrap().0,page);
    }

    #[test]
    fn joint_checkpoint_selection_matches_independent_lanes_across_budgets(){
        let(_root,cfg)=fixture();
        let first=saved(&cfg,json!({"task":"renderer-ÉTÉ","expected_id":0,"handoff":"old ABI allocator"}));
        saved(&cfg,json!({"task":"renderer-ÉTÉ","expected_id":first,"handoff":"new build"}));
        for n in 0..12{
            saved(&cfg,json!({"task":format!("allocator-{n:02}"),"expected_id":0,
                "handoff":if n%2==0{"ABI renderer ÉTÉ"}else{"renderer allocator"}}));
        }
        for mode in 0..3{
            if mode==1{save(&cfg,&json!({"build_index":true}),"now").unwrap();}
            if mode==2{
                let conn=memory_archive::open(&cfg,true).unwrap().unwrap();
                conn.execute_batch("DROP TABLE checkpoint_index_pending").unwrap();
            }
            let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
            let tx=conn.unchecked_transaction().unwrap();
            for query in [json!(["allocator","abi"]),json!(["été"]),json!(["absent"]),json!(["old abi"])]{
                let terms=memory_archive::parse_terms(&query).unwrap();
                for limit in [1,4,8,16]{
                    for budget in [2,128,512,2048]{
                        let(heads,history)=relevant_joint(Some(&tx),&terms,limit).unwrap();
                        let expected_head=ranked(Some(&tx),&terms,CheckpointOrder::Context{heads:true},limit,budget).unwrap();
                        let expected_history=ranked(Some(&tx),&terms,CheckpointOrder::Context{heads:false},limit,budget).unwrap();
                        assert_eq!(heads.render_context(Some(&tx),budget).unwrap(),(expected_head.0,expected_head.1));
                        assert_eq!(history.render_context(Some(&tx),budget).unwrap(),(expected_history.0,expected_history.1));
                    }
                }
            }
            tx.commit().unwrap();
        }
    }
    #[test]
    fn historical_index_preserves_rank_and_cursor_and_old_writer_fallback(){
        let(_root,cfg)=fixture();
        let first=saved(&cfg,json!({"task":"renderer-ÉTÉ","expected_id":0,"handoff":"original ABI marker 🚀"}));
        let second=saved(&cfg,json!({"task":"renderer-ÉTÉ","expected_id":first,"handoff":"new build no old marker"}));
        let other=saved(&cfg,json!({"task":"audio","expected_id":0,"handoff":"renderer ABI marker 🚀"}));
        let args=json!({"terms":["ÉTÉ","ABI","marker 🚀"],"limit":1});
        let scan=read(&cfg,args.clone());
        assert_eq!(scan["matches"][0]["id"],first);
        assert!(scan["matches"][0].get("summary").is_none());
        let cursor=scan["next_cursor"].clone();
        let next=read(&cfg,json!({"terms":args["terms"],"limit":1,"before_score":cursor["before_score"],"before_id":cursor["before_id"]}));
        assert_eq!(next["matches"][0]["id"],second);
        let cursor2=next["next_cursor"].clone();
        assert_eq!(read(&cfg,json!({"terms":args["terms"],"before_score":cursor2["before_score"],"before_id":cursor2["before_id"]}))["matches"][0]["id"],other);
        let heads=memory_archive::recall_context(&cfg,&json!({"terms":["ABI"]})).unwrap().0;
        save(&cfg,&json!({"build_index":true}),"now").unwrap();
        assert_eq!(read(&cfg,args.clone()),scan);
        assert_eq!(memory_archive::recall_context(&cfg,&json!({"terms":["ABI"]})).unwrap().0,heads);
        let indexed=saved(&cfg,json!({"task":"new","expected_id":0,"handoff":"new ABI marker"}));
        let mut conn=memory_archive::open(&cfg,true).unwrap().unwrap();
        assert!(context_index::ready(&conn).unwrap());
        // Model a writer predating the optional index: the ordinary
        // trigger records a pending ID without requiring new writer code.
        let tx=conn.transaction().unwrap();
        tx.execute("INSERT INTO checkpoint_history(task,summary,archive_keys,updated_at) VALUES('legacy','legacy unique ZXQ','[]','now')",[]).unwrap();
        let legacy=tx.last_insert_rowid();
        tx.execute("INSERT INTO checkpoint_heads(task,id) VALUES('legacy',?1)",[legacy]).unwrap();
        tx.commit().unwrap();
        assert!(!context_index::ready(&conn).unwrap());
        drop(conn);
        let legacy_query=json!({"terms":["ZXQ"]});
        let legacy_scan=read(&cfg,legacy_query.clone());
        assert_eq!(legacy_scan["matches"][0]["id"],legacy);
        save(&cfg,&json!({"build_index":true}),"now").unwrap();
        assert_eq!(read(&cfg,legacy_query.clone()),legacy_scan);
        // Explicit task deletion purges derived postings as well.
        save(&cfg,&json!({"task":"new","expected_id":indexed,"delete_task":true}),"now").unwrap();
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        assert!(context_index::ready(&conn).unwrap());
        assert_eq!(conn.query_row("SELECT count(*) FROM checkpoint_index_grams WHERE id=?1",[indexed],|r|r.get::<_,i64>(0)).unwrap(),0);
        drop(conn);
        save(&cfg,&json!({"drop_index":true}),"now").unwrap();
        assert_eq!(read(&cfg,args),scan);
        assert_eq!(read(&cfg,legacy_query),legacy_scan);
        assert!(recall(&cfg,&json!({"terms":["ABI"],"before_id":first})).is_err());
    }
    #[test]
    fn index_quota_failure_keeps_original_history_searchable(){
        let(_root,mut cfg)=fixture();
        cfg.memory.archive_mib=Some(1);
        let mut rng=0x123456789abcdefu64;
        for i in 0..32{
            let text=(0..3800).map(|_|{rng^=rng<<13;rng^=rng>>7;rng^=rng<<17;(b'a'+(rng%26) as u8) as char}).collect::<String>();
            saved(&cfg,json!({"task":format!("task-{i:02}"),"expected_id":0,"handoff":format!("unique marker {text}")}));
        }
        let before=read(&cfg,json!({"terms":["unique marker"],"limit":8}));
        let failure=save(&cfg,&json!({"build_index":true}),"now").unwrap_err();
        assert!(failure.to_lowercase().contains("full"),"{failure}");
        assert_eq!(read(&cfg,json!({"terms":["unique marker"],"limit":8})),before);
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        assert!(!context_index::exists(&conn).unwrap());
        assert_eq!(conn.query_row("PRAGMA integrity_check",[],|r|r.get::<_,String>(0)).unwrap(),"ok");
        assert_eq!(conn.query_row("SELECT count(*) FROM checkpoint_history",[],|r|r.get::<_,i64>(0)).unwrap(),32);
    }
    #[test]
    fn oversized_summary_is_recovered_without_loss_and_with_exact_task(){
        let(_root,mut cfg)=fixture();
        let value="quoted \"\\ 🚀é\u{0001}\n".repeat(190);
        let first=saved(&cfg,json!({"task":"summary","expected_id":0,"handoff":value}));
        saved(&cfg,json!({"task":"summary","expected_id":first,"handoff":"new revision"}));
        cfg.output.max_tool_output_tokens=Some(128);
        assert!(recall(&cfg,&json!({"task":"summary","checkpoint_id":first})).is_err());
        let mut args=json!({"task":"summary","checkpoint_id":first,"summary_only":true,"value_offset":0});
        let mut recovered=String::new();
        loop{
            let (text,more)=recall(&cfg,&args).unwrap();
            assert!(json_payload_bytes(&text)+14<=512);
            let chunk:Value=serde_json::from_str(&text).unwrap();
            assert_eq!(chunk["value_offset"],recovered.len());
            recovered.push_str(chunk["value"].as_str().unwrap());
            if !more{assert!(chunk["next_value_offset"].is_null());break;}
            args["value_offset"]=chunk["next_value_offset"].clone();
            args["value_sha256"]=chunk["value_sha256"].clone();
        }
        assert_eq!(recovered,value);
        assert!(recall(&cfg,&json!({"task":"wrong","checkpoint_id":first,"summary_only":true})).is_err());
    }
    #[test]
    fn frozen_evidence_survives_updates_deduplicates_and_respects_deletion(){
        let(_root,cfg)=fixture();
        let original="initial renderer evidence 🚀";
        let first=saved(&cfg,json!({"task":"renderer","expected_id":0,"handoff":"original checkpoint",
            "snapshot_evidence":true,"archive_keys":["abi","copy"],
            "notes":[{"key":"abi","value":original},{"key":"copy","value":original}]}));
        let second=saved(&cfg,json!({"task":"renderer","expected_id":first,"handoff":"next checkpoint",
            "snapshot_evidence":true,"archive_keys":["abi","copy"]}));
        let duplicate=saved(&cfg,json!({"task":"renderer","expected_id":second,"handoff":"next checkpoint",
            "snapshot_evidence":true,"archive_keys":["abi","copy"]}));
        assert_eq!(duplicate,second);
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM checkpoint_snapshot_blobs",[],|r|r.get::<_,i64>(0)).unwrap(),1);
        assert_eq!(conn.query_row("SELECT count(*) FROM checkpoint_snapshot_links",[],|r|r.get::<_,i64>(0)).unwrap(),4);
        drop(conn);
        memory_archive::remember(&cfg,"abi","revised renderer evidence","later").unwrap();
        let third=saved(&cfg,json!({"task":"renderer","expected_id":second,"handoff":"next checkpoint",
            "snapshot_evidence":true,"archive_keys":["abi","copy"]}));
        assert!(third>second);
        let legacy=saved(&cfg,json!({"task":"legacy","expected_id":0,"handoff":"live links","archive_keys":["abi"]}));
        for revision in [first,second]{
            let page=read(&cfg,json!({"task":"renderer","checkpoint_id":revision,"include_evidence":true}));
            assert_eq!(page["linked_evidence_mode"],"frozen");
            assert_eq!(page["linked_evidence"]["notes"][0]["value"],original);
            assert_eq!(page["linked_evidence"]["notes"][0]["updated_at"],"now");
        }
        let latest=read(&cfg,json!({"task":"renderer","checkpoint_id":third,"include_evidence":true}));
        assert_eq!(latest["linked_evidence"]["notes"][0]["value"],"revised renderer evidence");
        assert_eq!(latest["linked_evidence"]["notes"][0]["updated_at"],"later");
        let live=read(&cfg,json!({"task":"legacy","checkpoint_id":legacy,"include_evidence":true}));
        assert_eq!(live["linked_evidence"]["notes"][0]["value"],"revised renderer evidence");
        assert!(live.get("linked_evidence_mode").is_none());
        memory_archive::remember(&cfg,"abi","","delete").unwrap();
        memory_archive::remember(&cfg,"abi","new identity","recreate").unwrap();
        for revision in [first,second,third]{
            let page=read(&cfg,json!({"task":"renderer","checkpoint_id":revision,"include_evidence":true}));
            let notes=page["linked_evidence"]["notes"].as_array().unwrap();
            assert_eq!(notes.len(),1);
            assert_eq!(notes[0]["key"],"copy");
            assert_eq!(notes[0]["value"],original);
            assert!(recall(&cfg,&json!({"task":"renderer","checkpoint_id":revision,"evidence_key":"abi"})).is_err());
        }
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM checkpoint_snapshot_blobs",[],|r|r.get::<_,i64>(0)).unwrap(),1);
        drop(conn);
        assert!(save(&cfg,&json!({"task":"renderer","expected_id":second,"delete_task":true}),"now").is_err());
        save(&cfg,&json!({"task":"renderer","expected_id":third,"delete_task":true}),"now").unwrap();
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        for table in ["checkpoint_snapshot_blobs","checkpoint_snapshot_links","checkpoint_snapshot_revisions"]{
            assert_eq!(conn.query_row(&format!("SELECT count(*) FROM {table}"),[],|r|r.get::<_,i64>(0)).unwrap(),0);
        }
        assert_eq!(conn.query_row("SELECT value FROM archive_notes WHERE key='copy'",[],|r|r.get::<_,String>(0)).unwrap(),original);
        assert_eq!(conn.query_row("PRAGMA integrity_check",[],|r|r.get::<_,String>(0)).unwrap(),"ok");
    }
    #[test]
    fn frozen_value_is_lossless_at_tiny_budget_and_rejects_wrong_task(){
        let(_root,mut cfg)=fixture();
        let value="\u{0001}🚀é\\\"\n".repeat(170);
        let first=saved(&cfg,json!({"task":"renderer","expected_id":0,"handoff":"frozen escaped value",
            "snapshot_evidence":true,"archive_keys":["large"],"notes":[{"key":"large","value":value}]}));
        memory_archive::remember(&cfg,"large","current value","later").unwrap();
        cfg.output.max_tool_output_tokens=Some(128);
        let mut args=json!({"task":"renderer","checkpoint_id":first,"evidence_key":"large","value_offset":0});
        let mut recovered=String::new();
        loop{
            let (text,more)=recall(&cfg,&args).unwrap();
            assert!(utf16_units(&text)<=512);
            let page:Value=serde_json::from_str(&text).unwrap();
            assert_eq!(page["value_offset"],recovered.len());
            assert_eq!(page["total_bytes"],value.len());
            recovered.push_str(page["value"].as_str().unwrap());
            if !more{assert!(page["next_value_offset"].is_null());break;}
            assert_eq!(page["next_value_offset"],recovered.len());
            args["value_offset"]=page["next_value_offset"].clone();
            args["value_sha256"]=page["value_sha256"].clone();
        }
        assert_eq!(recovered,value);
        assert!(recall(&cfg,&json!({"task":"other","checkpoint_id":first,"evidence_key":"large"})).is_err());
        assert!(recall(&cfg,&json!({"task":"renderer","checkpoint_id":first,"evidence_key":"large","value_offset":1,"value_sha256":"wrong"})).is_err());
        assert!(recall(&cfg,&json!({"task":"renderer","checkpoint_id":first,"evidence_key":"large","value_offset":2,"value_sha256":crate::util::sha256_hex(value.as_bytes())})).is_err());
    }
    #[test]
    fn frozen_snapshot_quota_failure_does_not_publish_partial_revision(){
        let(_root,mut cfg)=fixture();cfg.memory.archive_mib=Some(1);
        let base=saved(&cfg,json!({"task":"renderer","expected_id":0,"handoff":"base"}));
        let mut rng=0xabcdef123456789u64;
        let mut expected=base;
        let mut failure=false;
        for i in 0..150{
            // Repeated characters have a tiny FTS index but still require
            // distinct snapshot bodies. Vary one byte per body position.
            let value=(0..8192).map(|_|{rng^=rng<<13;rng^=rng>>7;rng^=rng<<17;(b'a'+(rng%3) as u8) as char}).collect::<String>();
            let result=save(&cfg,&json!({"task":"renderer","expected_id":expected,"handoff":format!("revision-{i}"),
                "snapshot_evidence":true,"archive_keys":["evidence"],"notes":[{"key":"evidence","value":value}]}),"now");
            match result{
                Ok(v)=>expected=serde_json::from_str::<Value>(&v).unwrap()["id"].as_i64().unwrap(),
                Err(e)=>{assert!(e.to_lowercase().contains("full"),"{e}");failure=true;break;}
            }
        }
        assert!(failure);
        let latest=read(&cfg,json!({"task":"renderer","include_evidence":true}));
        assert_eq!(latest["checkpoints"][0]["id"],expected);
        let conn=memory_archive::open(&cfg,false).unwrap().unwrap();
        assert_eq!(conn.query_row("PRAGMA integrity_check",[],|r|r.get::<_,String>(0)).unwrap(),"ok");
        assert_eq!(conn.query_row("SELECT count(*) FROM checkpoint_snapshot_links l LEFT JOIN checkpoint_history h ON h.id=l.revision WHERE h.id IS NULL",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        assert_eq!(conn.query_row("SELECT count(*) FROM checkpoint_snapshot_blobs b WHERE NOT EXISTS(SELECT 1 FROM checkpoint_snapshot_links l WHERE l.blob_id=b.id)",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    }
    #[test]
    fn concurrent_named_writers_cannot_lose_updates(){
        let(_root,cfg)=fixture();
        let base=saved(&cfg,json!({"task":"renderer","expected_id":0,"handoff":"base"}));
        let results=std::thread::scope(|s|{
            let a=s.spawn(||save(&cfg,&json!({"task":"renderer","expected_id":base,"handoff":"a","notes":[{"key":"a","value":"a evidence"}]}),"a"));
            let b=s.spawn(||save(&cfg,&json!({"task":"renderer","expected_id":base,"handoff":"b","notes":[{"key":"b","value":"b evidence"}]}),"b"));
            (a.join().unwrap(),b.join().unwrap())
        });
        assert_ne!(results.0.is_ok(),results.1.is_ok());
        let history=read(&cfg,json!({"task":"renderer","limit":8}));
        assert_eq!(history["checkpoints"].as_array().unwrap().len(),2);
        let latest=history["checkpoints"][0]["summary"].as_str().unwrap();
        let notes:Value=serde_json::from_str(&memory_archive::recall(&cfg,&json!({"keys":["a","b"]})).unwrap().0).unwrap();
        assert_eq!(notes["notes"].as_array().unwrap().len(),1);
        assert_eq!(notes["notes"][0]["key"],latest);
    }
    #[test]
    fn quota_failure_keeps_prior_checkpoint_and_rolls_back_evidence(){
        let(_root,mut cfg)=fixture();cfg.memory.archive_mib=Some(1);
        let base=saved(&cfg,json!({"task":"renderer","expected_id":0,"handoff":"base","notes":[{"key":"keep","value":"original"}]}));
        let mut rng=0x123456789abcdefu64;
        let mut notes=vec![json!({"key":"keep","value":"changed"})];
        for i in 0..63{
            let body=(0..8192).map(|_|{rng^=rng<<13;rng^=rng>>7;rng^=rng<<17;(b'a'+(rng%26) as u8) as char}).collect::<String>();
            notes.push(json!({"key":format!("fill-{i:02}"),"value":body}));
        }
        let failure=save(&cfg,&json!({"task":"renderer","expected_id":base,"handoff":"uncommitted","notes":notes}),"later").unwrap_err();
        assert!(failure.to_lowercase().contains("full"),"{failure}");
        assert_eq!(read(&cfg,json!({"task":"renderer"}))["checkpoints"][0]["id"],base);
        let notes:Value=serde_json::from_str(&memory_archive::recall(&cfg,&json!({"limit":8})).unwrap().0).unwrap();
        assert_eq!(notes["notes"].as_array().unwrap().len(),1);
        assert_eq!(notes["notes"][0]["value"],"original");
    }
    #[test]
    fn history_budget_and_linked_evidence_are_bounded(){
        let(_root,mut cfg)=fixture();
        let a=saved(&cfg,json!({"task":"é","expected_id":0,"handoff":"a".repeat(280)}));
        let b=saved(&cfg,json!({"task":"é","expected_id":a,"handoff":"b".repeat(280)}));
        let c=saved(&cfg,json!({"task":"é","expected_id":b,"handoff":"c".repeat(280)}));
        cfg.output.max_tool_output_tokens=Some(128);
        let first=read(&cfg,json!({"task":"é","limit":64}));
        assert_eq!(first["checkpoints"].as_array().unwrap().len(),1);
        assert_eq!(first["next_before_id"],c);
        let second=read(&cfg,json!({"task":"é","limit":64,"before_id":c}));
        assert_eq!(second["checkpoints"][0]["id"],b);
        assert_eq!(second["next_before_id"],b);
        assert_eq!(read(&cfg,json!({"task":"é","before_id":b}))["checkpoints"][0]["id"],a);
        let linked=saved(&cfg,json!({"task":"linked","expected_id":0,"handoff":"recover me","archive_keys":["large"],"notes":[{"key":"large","value":"x".repeat(8192)}]}));
        let (text,more)=recall(&cfg,&json!({"task":"linked","include_evidence":true})).unwrap();
        assert!(more&&utf16_units(&text)<=512);
        let body:Value=serde_json::from_str(&text).unwrap();
        assert_eq!(body["checkpoints"][0]["id"],linked);
        assert_eq!(body["linked_evidence_unavailable"],true);
        cfg.output.max_tool_output_tokens=Some(4096);
        // Increase available space while respecting the separate evidence cap.
        memory_archive::remember(&cfg,"large","short linked evidence","new").unwrap();
        let body=read(&cfg,json!({"task":"linked","include_evidence":true}));
        assert_eq!(body["linked_evidence"]["notes"][0]["value"],"short linked evidence");
        for bad in [json!({"include_evidence":true}),json!({"task":"linked","include_evidence":true,"limit":2}),json!({"task":"linked","include_evidence":true,"keys_only":true}),json!({"checkpoint_id":linked})]{
            assert!(recall(&cfg,&bad).is_err(),"{bad}");
        }
    }
}
