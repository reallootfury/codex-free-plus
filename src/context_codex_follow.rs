//! Bounded automatic synchronization from a single explicitly authorized
//! Codex app-server thread; no turn starts, browser access, or file scraping.
use super::{R,SCHEMA,archive,backfill,err,insert_observations,label,present,source_revisions};
use crate::types::AppConfig;
use rusqlite::{Connection,OptionalExtension,TransactionBehavior,params};
use serde::{Deserialize,Serialize};
use serde_json::{Value,json};
use std::{collections::{BTreeMap,BTreeSet},io::Write,path::Path,time::Duration};

const MAX_SWEEP_PAGES:usize=1024;
// Timestamps are only mutation hints (seconds), not exact revisions.
// Even an unchanged/missing marker must eventually get a bounded audit.
const FULL_RECHECK_SECONDS:i64=86400;
const SCHEMA_FOLLOW:&str="
CREATE TABLE IF NOT EXISTS transcript_follow_progress(
 conversation TEXT PRIMARY KEY, revision TEXT NOT NULL, snapshot TEXT NOT NULL
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS transcript_follow_delete AFTER DELETE ON transcript_messages
 BEGIN DELETE FROM transcript_follow_progress WHERE conversation=OLD.conversation; END;";
const RETIRED:&str="CREATE TABLE IF NOT EXISTS transcript_follow_retired(conversation TEXT PRIMARY KEY) WITHOUT ROWID;";

/// Observation counts for a complete pass through the selected supported
/// source. Not unique global message counts or an atomic host snapshot.
#[derive(Debug,Default,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
struct SweepCoverage{
    pages:u64,
    terminal_turns:u64,
    visible_records:u64,
    ignored_items:u64,
    nontext_parts:u64,
    non_success_turns:u64,
}
impl SweepCoverage{
    fn valid(&self)->bool{
        self.pages<=MAX_SWEEP_PAGES as u64+1
            &&self.terminal_turns<=self.pages*backfill::PAGE_TURNS as u64
            &&self.visible_records<=self.pages*super::MAX_MESSAGES as u64
            &&self.ignored_items<=self.terminal_turns*super::MAX_MESSAGES as u64
            &&self.nontext_parts<=self.terminal_turns*super::MAX_MESSAGES as u64*64
            &&self.non_success_turns<=self.terminal_turns
    }
    fn observe(&mut self,page:&backfill::Page)->R<()>{
        if !self.valid()||page.skipped_active!=0{return Err("Invalid full-sweep coverage observation".into());}
        self.pages+=1;
        self.terminal_turns+=page.turns as u64;
        self.visible_records+=page.messages.len() as u64;
        self.ignored_items+=page.ignored_items as u64;
        self.nontext_parts+=page.nontext_parts as u64;
        self.non_success_turns+=page.non_success as u64;
        if !self.valid(){return Err("Full-sweep coverage exceeds bounded source limits".into());}
        Ok(())
    }
}
#[derive(Debug,Default,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
struct State{
    /// Last completed sweep's head. Only advanced after reaching the prior
    /// boundary (or end of source), never after a partially read sweep.
    head:Option<String>,
    cursor:Option<String>,
    scan_head:Option<String>,
    visited:BTreeSet<String>,
    blocked_active:bool,
    anchor_missing:bool,
    #[serde(default)]
    source_updated_at:Option<i64>,
    #[serde(default)]
    last_full_sweep_at:Option<i64>,
    #[serde(default)]
    reconciling:bool,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pending_full_coverage:Option<SweepCoverage>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    last_full_coverage:Option<SweepCoverage>,
}
struct Saved{revision:String,state:State}

fn exists(conn:&Connection)->R<bool>{
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_follow_progress')")
        .map_err(err)?.query_row([],|r|r.get(0)).map_err(err)
}
fn load(conn:&Connection,conversation:&str)->R<Option<Saved>>{
    if !exists(conn)?{return Ok(None);}
    let raw:Option<(String,String)>=conn.prepare_cached("SELECT revision,snapshot FROM transcript_follow_progress WHERE conversation=?1")
        .map_err(err)?.query_row([conversation],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
    raw.map(|(revision,raw)|{
        if revision.len()!=64||raw.len()>80*1024{return Err("Invalid saved follow checkpoint".into());}
        let state:State=serde_json::from_str(&raw).map_err(|_|"Invalid saved follow checkpoint")?;
        backfill::cursor_value(&json!(state.cursor))?;
        for id in state.head.iter().chain(state.scan_head.iter()){label(id)?;}
        if state.visited.len()>MAX_SWEEP_PAGES
            ||state.visited.iter().any(|id|id.len()!=64||!id.bytes().all(|b|b.is_ascii_hexdigit())){
            return Err("Invalid saved cursor history".into());
        }
        if state.cursor.is_some()!=state.scan_head.is_some()||
            state.cursor.as_deref().is_some_and(|c|!state.visited.contains(&crate::util::sha256_hex(c.as_bytes()))){
            return Err("Inconsistent follow checkpoint".into());
        }
        if state.pending_full_coverage.as_ref().is_some_and(|s|!s.valid()||state.head.is_some()||
                s.pages!=state.visited.len() as u64||
                (state.cursor.is_none()&&!state.blocked_active))
            ||state.last_full_coverage.as_ref().is_some_and(|s|!s.valid()||s.pages==0){
            return Err("Invalid saved full-sweep coverage".into());
        }
        Ok(Saved{revision,state})
    }).transpose()
}
pub(super) fn status(conn:&Connection,conversation:&str)->R<Option<Value>>{
    if !conversation.starts_with("codex-items:"){return Ok(None);}
    if retired(conn,conversation)?{return Ok(Some(json!({"retired":true}))); }
    let disputed=source_revisions::disputed(conn,conversation)?;
    Ok(load(conn,conversation)?.map(|s|json!({"last_completed_head":s.state.head,
        "disputed_messages":disputed,
        "sweep_in_progress":s.state.cursor.is_some(),"blocked_on_active":s.state.blocked_active,
        "previous_anchor_missing":s.state.anchor_missing,
        "source_updated_at":s.state.source_updated_at,
        "last_full_sweep_at":s.state.last_full_sweep_at,
        "last_full_coverage":s.state.last_full_coverage,
        "pending_full_coverage":s.state.pending_full_coverage,
        "coverage_scope":"observed_selected_supported_source_pages_not_host_completeness",
        "reconciling_history":s.state.reconciling})))
}
pub(super) fn delete_progress(conn:&Connection,conversation:&str)->R<()>{
    if conversation.starts_with("codex-items:"){
        if exists(conn)?{
            conn.execute("DELETE FROM transcript_follow_progress WHERE conversation=?1",[conversation]).map_err(err)?;
        }
        conn.execute_batch(RETIRED).map_err(err)?;
        conn.execute("INSERT OR IGNORE INTO transcript_follow_retired VALUES(?1)",[conversation]).map_err(err)?;
    }
    Ok(())
}
fn retired(conn:&Connection,conversation:&str)->R<bool>{
    let has:bool=conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_follow_retired')")
        .map_err(err)?.query_row([],|r|r.get(0)).map_err(err)?;
    if !has{return Ok(false);}
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM transcript_follow_retired WHERE conversation=?1)")
        .map_err(err)?.query_row([conversation],|r|r.get(0)).map_err(err)
}
fn newest(result:&Value)->R<Option<(&str,bool)>>{
    let rows=result["data"].as_array().ok_or("Follow probe missing turn metadata")?;
    if rows.len()>1{return Err("Unexpected follow probe size".into());}
    let cursor=backfill::cursor_value(result.get("nextCursor").ok_or("Follow probe missing cursor")?)?;
    if rows.is_empty()&&cursor.is_some(){return Err("Empty follow probe returned continuation".into());}
    rows.first().map(|r|{
        let id=label(r["id"].as_str().ok_or("Follow probe missing turn ID")?)?;
        let active=match r["status"].as_str(){
            Some("inProgress")=>true,Some("completed"|"failed"|"interrupted")=>false,
            _=>return Err("Unknown follow probe turn status".into()),
        };
        Ok((id,active))
    }).transpose()
}
fn mutation_hint(thread:&Value)->R<Option<i64>>{
    match thread.get("updatedAt"){
        None|Some(Value::Null)=>Ok(None),
        Some(v)=>v.as_i64().filter(|n|*n>=0).map(Some).ok_or_else(||"Invalid thread updatedAt metadata".into()),
    }
}
fn reconciliation_due(state:&State,updated:Option<i64>,same_head:bool,now:i64)->bool{
    state.last_full_sweep_at.is_none_or(|last|now<last||now.saturating_sub(last)>=FULL_RECHECK_SECONDS)
        ||same_head&&updated.is_some()&&updated!=state.source_updated_at
}
fn apply_page(mut state: State, fetched: backfill::FetchedPage) -> R<(State, backfill::Page, bool)> {
    let full=state.head.is_none();
    // A legacy checkpoint in the middle of a sweep has no trustworthy
    // counters for earlier pages. Do not synthesize them from local rows.
    if full&&state.cursor.is_none()&&state.scan_head.is_none()&&state.pending_full_coverage.is_none(){
        state.pending_full_coverage=Some(SweepCoverage::default());
    }
    let backfill::FetchedPage { mut page, first, anchor_found } = fetched;
    state.blocked_active=page.skipped_active>0;
    if state.blocked_active{return Ok((state,page,true));}
    if full{
        if let Some(coverage)=state.pending_full_coverage.as_mut(){coverage.observe(&page)?;}
    }
    if state.scan_head.is_none(){state.scan_head=first;}
    if let Some(next)=page.next.take(){
        let digest=crate::util::sha256_hex(next.as_bytes());
        if state.visited.len()>=MAX_SWEEP_PAGES||!state.visited.insert(digest){
            return Err("Repeated or excessive follow pagination; cursor not advanced".into());
        }
        state.cursor=Some(next);
        Ok((state,page,false))
    }else{
        state.anchor_missing=state.head.is_some()&&!anchor_found;
        state.head=state.scan_head.take().or_else(||if anchor_found{state.head.take()}else{None});
        state.cursor=None;
        state.visited.clear();
        if full{state.last_full_coverage=state.pending_full_coverage.take();}
        Ok((state,page,true))
    }
}
fn save(conn:&mut Connection,conversation:&str,expected:Option<&str>,state:State,page:&backfill::Page,reenroll:bool)->R<(Saved,usize,usize)>{
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    if !present(&tx)?{tx.execute_batch(SCHEMA).map_err(err)?;}
    if !exists(&tx)?{tx.execute_batch(SCHEMA_FOLLOW).map_err(err)?;}
    let old=load(&tx,conversation)?;
    if old.as_ref().map(|s|s.revision.as_str())!=expected{
        return Err("Follow checkpoint changed or was deleted; stopped without importing the page".into());
    }
    if retired(&tx,conversation)?{
        if !reenroll{return Err("Follow selection was retired; stopped without reimporting deleted history".into());}
        tx.execute("DELETE FROM transcript_follow_retired WHERE conversation=?1",[conversation]).map_err(err)?;
    }
    let now=chrono::Utc::now().to_rfc3339();
    let (n,revised)=insert_observations(&tx,conversation,&page.messages,&now,true)?;
    if let Some(old)=old.filter(|old|old.state==state){
        tx.commit().map_err(err)?;
        return Ok((old,n,revised));
    }
    let mut nonce=[0u8;32];
    getrandom::getrandom(&mut nonce).map_err(err)?;
    let revision=crate::util::sha256_hex(&nonce);
    let raw=serde_json::to_string(&state).map_err(err)?;
    tx.execute("INSERT INTO transcript_follow_progress VALUES(?1,?2,?3)
        ON CONFLICT(conversation) DO UPDATE SET revision=excluded.revision,snapshot=excluded.snapshot",
        params![conversation,revision,raw]).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok((Saved{revision,state},n,revised))
}

async fn poll(client:&mut backfill::Client,cfg:&AppConfig,thread:&str,conversation:&str,max_pages:u32,
    observed:&mut Option<String>,first:bool,restart:bool,discovered:bool)->R<Value>{
    let snapshot=archive::open(cfg,false)?;
    let mut disputed=snapshot.as_ref().map(|c|source_revisions::disputed(c,conversation)).transpose()?.unwrap_or(0);
    let retired_before=snapshot.as_ref().map(|c|retired(c,conversation)).transpose()?.unwrap_or(false);
    if retired_before&&!restart{
        if discovered{return Ok(json!({"conversation":conversation,"retired":true,"body_pages":0,"inserted":0}));}
        return Err("Follow selection was retired; use an explicit thread with --restart-sweep to re-enroll it".into());
    }
    drop(snapshot);
    let meta=client.request("thread/read",json!({"threadId":thread,"includeTurns":false})).await?;
    if let Err(error)=backfill::authorize(&meta["thread"],thread,&cfg.work_dir){
        // The listing and read are separate snapshots. A discovered
        // thread can move out of scope between them. Do not read its
        // body or stop other authorized threads. Malformed identities,
        // transport failures and explicitly requested threads remain
        // fatal. No foreign metadata is emitted in the receipt.
        if discovered&&meta["thread"]["id"].as_str()==Some(thread)
            &&meta["thread"]["ephemeral"].is_boolean()&&meta["thread"]["cwd"].is_string(){
            return Ok(json!({"conversation":conversation,"authorization_failed":true,"body_pages":0,"inserted":0}));
        }
        return Err(error);
    }
    let saved=archive::open(cfg,false)?.as_ref().map(|c|load(c,conversation)).transpose()?.flatten();
    let actual=saved.as_ref().map(|s|s.revision.as_str());
    if !first&&observed.as_deref()!=actual{
        return Err("Follow checkpoint changed or was deleted; stopped before reading more messages".into());
    }
    *observed=actual.map(str::to_owned);
    let had_saved=saved.is_some();
    let mut state=if restart{State::default()}else{saved.map(|s|s.state).unwrap_or_default()};
    let paginated = backfill::paginated_history(&meta["thread"]);
    let updated=mutation_hint(&meta["thread"])?;
    let now=chrono::Utc::now().timestamp();
    if had_saved&&!restart&&state.cursor.is_none()&&!state.blocked_active{
        let info=client.request("thread/turns/list",json!({"threadId":thread,"limit":1,"sortDirection":"desc","itemsView":"notLoaded"})).await?;
        let head=newest(&info)?;
        let same=head.map(|(id,_)|id)==state.head.as_deref();
        if state.last_full_coverage.is_none()||reconciliation_due(&state,updated,same,now){
            // Revisit the whole available source, without deleting or
            // altering immutable archived records. Save each page with
            // the usual CAS checkpoint, so a restart resumes this audit.
            state.head=None;
            state.reconciling=true;
        }else if !head.is_some_and(|(_,active)|active)&&same{
            return Ok(json!({"conversation":conversation,"idle":true,"body_pages":0,"inserted":0,
                "anchor_missing":state.anchor_missing,"reconciled_history":false,
                "disputed_messages":disputed,"new_source_revisions":0,
                "last_full_coverage":state.last_full_coverage,
                "coverage_scope":"observed_selected_supported_source_pages_not_host_completeness",
                "last_full_sweep_at":state.last_full_sweep_at}));
        }
    }
    if state.cursor.is_none()&&!state.blocked_active{
        // Keep the marker from the beginning of the sweep, not the
        // last page. A source mutation during it can trigger another.
        state.source_updated_at=updated;
    }
    let mut conn=None;
    let mut inserted=0usize;
    let mut revised=0usize;
    let mut fetched=0;
    let mut reconciled=false;
    for _ in 0..max_pages{
        let result = client.history_page(thread, state.cursor.as_deref(), "desc", paginated, state.head.as_deref()).await?;
        fetched+=1;
        let full=state.head.is_none();
        let (mut next,page,stop)=apply_page(state,result)?;
        if full&&stop&&!next.blocked_active&&next.cursor.is_none(){
            next.last_full_sweep_at=Some(chrono::Utc::now().timestamp());
            reconciled=next.reconciling;
            next.reconciling=false;
        }
        if conn.is_none(){conn=archive::open(cfg,true)?;}
        let (saved,n,r)=save(conn.as_mut().ok_or("Archive unavailable")?,conversation,observed.as_deref(),next,&page,retired_before&&restart&&fetched==1)?;
        *observed=Some(saved.revision);
        state=saved.state;
        inserted+=n;
        revised+=r;
        if stop{break;}
    }
    if let Some(c)=conn.as_ref(){disputed=source_revisions::disputed(c,conversation)?;}
    Ok(json!({"conversation":conversation,"idle":false,"body_pages":fetched,"inserted":inserted,
        "new_source_revisions":revised,"disputed_messages":disputed,
        "sweep_in_progress":state.cursor.is_some(),"blocked_on_active":state.blocked_active,
        "anchor_missing":state.anchor_missing,"reconciling_history":state.reconciling,
        "reconciled_history":reconciled,"last_full_sweep_at":state.last_full_sweep_at,
        "last_full_coverage":state.last_full_coverage,"pending_full_coverage":state.pending_full_coverage,
        "coverage_scope":"observed_selected_supported_source_pages_not_host_completeness",
        "coverage":"selected_persisted_supported_visible_text_only"}))
}

#[cfg(test)]
mod tests{
    use super::*;
    fn plan_page(state: State, result: Value) -> R<(State, backfill::Page, bool)> {
        let fetched = backfill::decode_full_page(&result, state.head.as_deref())?;
        apply_page(state, fetched)
    }
    fn turn(id:&str,status:&str)->Value{
        json!({"id":id,"status":status,"itemsView":"full","items":[
            {"type":"agentMessage","id":format!("{id}-msg"),"phase":"final_answer","text":format!("text {id}")}
        ]})
    }
    #[test]
    fn mutation_hint_and_periodic_recheck_are_bounded_and_legacy_safe(){
        let state=State{head:Some("old".into()),source_updated_at:Some(100),last_full_sweep_at:Some(200),..State::default()};
        assert!(!reconciliation_due(&state,Some(100),true,201));
        assert!(reconciliation_due(&state,Some(101),true,201));
        assert!(!reconciliation_due(&state,Some(101),false,201));
        assert!(reconciliation_due(&state,None,true,200+FULL_RECHECK_SECONDS));
        assert!(reconciliation_due(&state,None,false,199));
        let legacy:State=serde_json::from_value(json!({"head":"old","cursor":null,"scan_head":null,"visited":[],
            "blocked_active":false,"anchor_missing":false})).unwrap();
        assert!(reconciliation_due(&legacy,None,true,200));
        assert_eq!(mutation_hint(&json!({})).unwrap(),None);
        assert!(mutation_hint(&json!({"updatedAt":"100"})).is_err());
    }
    #[test]
    fn follow_advances_only_after_persisted_anchor_and_rejects_repeated_cursors(){
        let initial=State{head:Some("old".into()),..State::default()};
        let (progress,page,stop)=plan_page(initial,json!({"data":[turn("new","completed"),turn("other","completed")],"nextCursor":"next"})).unwrap();
        assert!(!stop);assert_eq!(page.messages.len(),2);assert_eq!(progress.head.as_deref(),Some("old"));
        assert_eq!(progress.scan_head.as_deref(),Some("new"));
        let repeated:State=serde_json::from_value(serde_json::to_value(&progress).unwrap()).unwrap();
        assert!(plan_page(repeated,json!({"data":[turn("other","completed")],"nextCursor":"next"})).err().unwrap().contains("Repeated"));
        let (done,page,stop)=plan_page(progress,json!({"data":[turn("old","completed"),turn("unread","completed")],"nextCursor":"older"})).unwrap();
        assert!(stop);assert_eq!(page.messages.len(),0);assert_eq!(done.head.as_deref(),Some("new"));assert!(done.cursor.is_none());
    }
    #[test]
    fn full_sweep_coverage_survives_restart_and_does_not_double_count_blocked_pages(){
        let mut first=turn("a","completed");
        first["items"].as_array_mut().unwrap().push(json!({"type":"commandExecution","id":"ignored","aggregatedOutput":"not captured"}));
        let (state,_,stop)=plan_page(State::default(),json!({"data":[first],"nextCursor":"older"})).unwrap();
        assert!(!stop);
        let partial=serde_json::to_value(&state).unwrap();
        assert_eq!(partial["pending_full_coverage"]["pages"],1);
        assert_eq!(partial["pending_full_coverage"]["visible_records"],1);
        assert_eq!(partial["pending_full_coverage"]["ignored_items"],1);
        let state:State=serde_json::from_value(partial).unwrap();
        let (blocked,_,stop)=plan_page(state,json!({"data":[turn("b","completed"),turn("c","inProgress")],"nextCursor":null})).unwrap();
        assert!(stop&&blocked.blocked_active);
        assert_eq!(serde_json::to_value(&blocked).unwrap()["pending_full_coverage"]["pages"],1);
        let (complete,_,stop)=plan_page(blocked,json!({"data":[turn("b","completed"),turn("c","interrupted")],"nextCursor":null})).unwrap();
        assert!(stop&&!complete.blocked_active);
        let receipt=serde_json::to_value(&complete).unwrap();
        assert_eq!(receipt["last_full_coverage"],json!({"pages":2,"terminal_turns":3,"visible_records":3,"ignored_items":1,"nontext_parts":0,"non_success_turns":1}));
        assert!(receipt["pending_full_coverage"].is_null());
        let (increment,_,_)=plan_page(complete,json!({"data":[turn("new","completed"),turn("a","completed")],"nextCursor":null})).unwrap();
        assert_eq!(serde_json::to_value(increment).unwrap()["last_full_coverage"],receipt["last_full_coverage"]);
    }
    #[test]
    fn legacy_partial_full_sweep_does_not_claim_complete_coverage(){
        let legacy=State{cursor:Some("older".into()),scan_head:Some("head".into()),visited:BTreeSet::from([crate::util::sha256_hex(b"older")]),..State::default()};
        let (complete,_,stop)=plan_page(legacy,json!({"data":[turn("older-turn","completed")],"nextCursor":null})).unwrap();
        assert!(stop);
        assert!(serde_json::to_value(complete).unwrap()["last_full_coverage"].is_null());
        let (empty,_,stop)=plan_page(State::default(),json!({"data":[],"nextCursor":null})).unwrap();
        assert!(stop);
        assert_eq!(serde_json::to_value(empty).unwrap()["last_full_coverage"]["terminal_turns"],0);
    }
    #[test]
    fn follow_checkpoint_cannot_resurrect_deleted_history(){
        let(_root,cfg)=super::super::tests::fixture();
        let conversation="codex-items:fixture";
        let mut conn=archive::open(&cfg,true).unwrap().unwrap();
        let (state,page,_)=plan_page(State::default(),json!({"data":[turn("first","completed")],"nextCursor":null})).unwrap();
        let (saved,n,_)=save(&mut conn,conversation,None,state,&page,false).unwrap();
        assert_eq!(n,1);
        assert_eq!(super::super::delete(&cfg,conversation).unwrap()["deleted"],1);
        assert_eq!(status(&conn,conversation).unwrap().unwrap()["retired"],true);
        let (state,page,_)=plan_page(State::default(),json!({"data":[turn("second","completed")],"nextCursor":null})).unwrap();
        let state_copy=serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert!(save(&mut conn,conversation,Some(&saved.revision),state_copy,&page,false).is_err());
        assert!(save(&mut conn,conversation,None,State::default(),&page,false).is_err());
        assert_eq!(save(&mut conn,conversation,None,state,&page,true).unwrap().1,1);
    }
    #[test]
    fn project_discovery_excludes_foreign_ephemeral_and_agent_threads(){
        let root=Path::new("/authorized/project");
        let data=json!({"data":[
            {"id":"same","cwd":root,"ephemeral":false,"source":"appServer"},
            {"id":"other","cwd":"/wrong","ephemeral":false,"source":"cli"},
            {"id":"temporary","cwd":root,"ephemeral":true,"source":"cli"},
            {"id":"agent","cwd":root,"ephemeral":false,"source":{"subAgent":"review"}}
        ],"nextCursor":"opaque"});
        let (ids,more,skipped)=discover(&data,root,4).unwrap();
        assert_eq!(ids,["same"]);assert_eq!(more.as_deref(),Some("opaque"));assert_eq!(skipped,3);
        assert!(discover(&data,root,3).is_err());
    }
    #[test]
    fn older_discovery_walk_is_bounded_rejects_cycles_and_restarts_after_exhaustion(){
        let mut sweep=DiscoverySweep::default();
        assert_eq!(sweep.start("head-next").unwrap(),"head-next");
        assert!(!sweep.advance(Some("older".into())).unwrap());
        assert_eq!(sweep.start("new-head-next").unwrap(),"older");
        assert!(sweep.advance(Some("head-next".into())).is_err());
        assert!(sweep.advance(None).unwrap());
        assert_eq!(sweep.start("new-head-next").unwrap(),"new-head-next");
    }
}
fn discover(result:&Value,canonical:&Path,limit:u32)->R<(Vec<String>,Option<String>,usize)>{
    let data=result["data"].as_array().ok_or("Project discovery missing thread list")?;
    if data.len()>limit as usize{return Err("Project discovery exceeded its requested limit".into());}
    let more=backfill::cursor_value(result.get("nextCursor").ok_or("Project discovery missing cursor")?)?;
    if data.is_empty()&&more.is_some(){return Err("Empty project discovery page returned a cursor".into());}
    let mut selected=Vec::new();
    let mut seen=BTreeSet::new();
    for row in data{
        let Some(cwd)=row["cwd"].as_str().map(Path::new)else{continue;};
        if cwd!=canonical||row["ephemeral"]!=false
            ||!matches!(row["source"].as_str(),Some("cli"|"vscode"|"exec"|"appServer")){continue;}
        let id=label(row["id"].as_str().ok_or("Eligible project thread is missing an ID")?)?;
        label(&format!("codex-items:{id}"))?;
        if !seen.insert(id){return Err("Duplicate eligible project thread".into());}
        selected.push(id.to_owned());
    }
    let skipped=data.len()-selected.len();
    Ok((selected,more,skipped))
}
#[derive(Clone,Debug,Default,PartialEq,Eq,Serialize,Deserialize)]
struct DiscoverySweep{next:Option<String>,visited:BTreeSet<String>}
const DISCOVERY_SCHEMA:&str="CREATE TABLE IF NOT EXISTS transcript_project_discovery(
 scope TEXT PRIMARY KEY, snapshot TEXT NOT NULL
) WITHOUT ROWID;";
impl DiscoverySweep{
    fn start(&mut self,head:&str)->R<String>{
        let cursor=self.next.take().unwrap_or_else(||head.to_owned());
        if self.visited.len()==MAX_SWEEP_PAGES||!self.visited.insert(crate::util::sha256_hex(cursor.as_bytes())){
            return Err("Repeated or excessive project discovery pagination".into());
        }
        Ok(cursor)
    }
    fn advance(&mut self,next:Option<String>)->R<bool>{
        if let Some(c)=next.as_deref(){
            if self.visited.contains(&crate::util::sha256_hex(c.as_bytes())){
                return Err("Project history discovery repeated a cursor".into());
            }
            self.next=next;
            return Ok(false);
        }
        *self=Self::default();
        Ok(true)
    }
}
fn discovery_state(c:&Connection,key:&str)->R<Option<DiscoverySweep>>{
    let exists:bool=c.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_project_discovery')")
        .map_err(err)?.query_row([],|r|r.get(0)).map_err(err)?;
    if !exists{return Ok(None);}
    let state:Option<String>=c.prepare_cached("SELECT snapshot FROM transcript_project_discovery WHERE scope=?1")
        .map_err(err)?.query_row([key],|r|r.get(0)).optional().map_err(err)?;
    state.map(|s|{
        if s.len()>80*1024{return Err("Invalid stored project discovery cursor state".into());}
        let state:DiscoverySweep=serde_json::from_str(&s).map_err(|_|"Invalid stored project discovery state")?;
        backfill::cursor_value(&json!(state.next))?;
        if state.visited.len()>MAX_SWEEP_PAGES||
            state.visited.iter().any(|h|h.len()!=64||!h.bytes().all(|b|b.is_ascii_hexdigit())){
            return Err("Invalid project discovery history".into());
        }
        Ok(state)
    }).transpose()
}
struct DiscoveryLane{
    archived:bool,
    key:Option<String>,
    saved:Option<DiscoverySweep>,
    next:DiscoverySweep,
}
fn save_discoveries(cfg:&AppConfig,lanes:&[DiscoveryLane])->R<()>{
    let mut changes=lanes.iter().filter_map(|lane|{
        let key=lane.key.as_deref()?;
        let next=lane.next.next.is_some().then_some(&lane.next);
        (lane.saved.as_ref()!=next).then_some((key,lane.saved.as_ref(),next))
    }).peekable();
    if changes.peek().is_none(){return Ok(());}
    let mut c=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=c.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    tx.execute_batch(DISCOVERY_SCHEMA).map_err(err)?;
    for (key,expected,new) in changes{
        if discovery_state(&tx,key)?.as_ref()!=expected{return Err("Project discovery checkpoint changed concurrently".into());}
        if let Some(new)=new{
            tx.execute("INSERT INTO transcript_project_discovery VALUES(?1,?2) ON CONFLICT(scope)
                DO UPDATE SET snapshot=excluded.snapshot",params![key,serde_json::to_string(new).map_err(err)?]).map_err(err)?;
        }else{
            tx.execute("DELETE FROM transcript_project_discovery WHERE scope=?1",[key]).map_err(err)?;
        }
    }
    tx.commit().map_err(err)?;
    Ok(())
}
pub(super) fn run(cfg:&AppConfig,thread:Option<&str>,project:bool,sweep_older:bool,archived_only:bool,include_archived:bool,restart_discovery:bool,thread_limit:u32,binary:&Path,
    interval:u32,max_pages:u32,polls:u32,restart:bool)->R<()>{
    super::enabled(cfg)?;
    if project==thread.is_some()||project&&restart||(sweep_older||archived_only||include_archived)&&!project||archived_only&&include_archived{
        return Err("Select an exact thread or project, with at most one archived selection mode".into());
    }
    let archived_filters=if include_archived{vec![false,true]}else{vec![archived_only]};
    let window=thread_limit*(archived_filters.len() as u32)*if sweep_older{2}else{1};
    if window>64{return Err("Combined active and archived older sweeps require --thread-limit at most 16".into());}
    let per_thread=max_pages.min((64/window).max(1));
    if let Some(id)=thread{label(id)?;label(&format!("codex-items:{id}"))?;}
    let path=cfg.work_dir.canonicalize().map_err(|_|"Project directory unavailable")?;
    let canonical=path.to_str().ok_or("Project path is not UTF-8")?;
    let runtime=tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(err)?;
    runtime.block_on(async{
        let mut client=backfill::Client::spawn(binary,&cfg.work_dir)?;
        let result=async{
            client.initialize().await?;
            let mut observed=None;
            let mut projects=BTreeMap::<String,Option<String>>::new();
            let mut lanes=Vec::new();
            for archived in archived_filters{
                let key=if sweep_older{
                    let trusted=binary.canonicalize().map_err(|_|"Trusted Codex executable unavailable")?;
                    // Preserve previously enrolled standalone listing cursors.
                    let namespace=if archived{"codex-project-discovery-archived-v1"}else{"codex-project-discovery-v1"};
                    let identity=serde_json::to_vec(&(namespace,trusted,thread_limit)).map_err(err)?;
                    Some(crate::util::sha256_hex(&identity))
                }else{None};
                let saved=if let Some(key)=key.as_deref(){
                    archive::open(cfg,false)?.as_ref().map(|c|discovery_state(c,key)).transpose()?.flatten()
                }else{None};
                let next=if restart_discovery{DiscoverySweep::default()}else{saved.clone().unwrap_or_default()};
                lanes.push(DiscoveryLane{archived,key,saved,next});
            }
            let mut first=true;
            let mut remaining=polls;
            let mut reconnects=0u32;
            loop{
                // Discovery positions are not published until the full
                // selected poll succeeds. Rewind only those positions on
                // disconnect; committed per-thread pages remain durable.
                let discovery_before=lanes.iter().map(|lane|lane.next.clone()).collect::<Vec<_>>();
                let attempt=tokio::select!{
                    value=async{
                        if let Some(thread)=thread{
                            let conversation=format!("codex-items:{thread}");
                            return poll(&mut client,cfg,thread,&conversation,max_pages,&mut observed,first,first&&restart,false).await;
                        }
                        let mut selected=Vec::new();
                        let mut seen=BTreeSet::new();
                        let mut reports=Vec::new();
                        let mut skipped=0usize;
                        let mut older_added=0;
                        let mut more_threads=false;
                        let mut discovery_pass_finished=sweep_older;
                        for lane in &mut lanes{
                            let mut request=json!({"cwd":canonical,"currentAccountOnly":true,"archived":lane.archived,
                                "sourceKinds":["cli","vscode","exec","appServer"],"sortKey":"updated_at","sortDirection":"desc",
                                "useStateDbOnly":true,"limit":thread_limit});
                            let result=client.request("thread/list",request.clone()).await?;
                            let (head,more,mut ignored)=discover(&result,&path,thread_limit)?;
                            selected.extend(head.into_iter().filter(|id|seen.insert(id.clone())));
                            let mut added=0;
                            let mut finished=false;
                            if sweep_older{
                                if let Some(cursor)=more.as_deref(){
                                    request["cursor"]=json!(lane.next.start(cursor)?);
                                    let older=client.request("thread/list",request).await?;
                                    let (ids,next,skipped)=discover(&older,&path,thread_limit)?;
                                    finished=lane.next.advance(next)?;
                                    ignored+=skipped;
                                    selected.extend(ids.into_iter().filter(|id|{
                                        let fresh=seen.insert(id.clone());
                                        added+=usize::from(fresh);
                                        fresh
                                    }));
                                }else{lane.next=DiscoverySweep::default();finished=true;}
                            }
                            more_threads|=more.is_some();
                            discovery_pass_finished&=finished;
                            skipped+=ignored;
                            older_added+=added;
                            reports.push(json!({"archived":lane.archived,"more_project_threads":more.is_some(),
                                "older_threads_in_poll":added,"skipped_metadata_rows":ignored,"discovery_pass_finished":finished}));
                        }
                        projects.retain(|id,_|seen.contains(id));
                        let mut receipts=Vec::new();
                        for id in selected{
                            let first=!projects.contains_key(&id);
                            let scope=format!("codex-items:{id}");
                            let mut observed=projects.remove(&id).unwrap_or_default();
                            let attempt=poll(&mut client,cfg,&id,&scope,per_thread,&mut observed,first,false,true).await;
                            // A new thread failing before checkpoint load is
                            // still unobserved. Preserve established CAS
                            // observations, including pages saved mid-poll.
                            if !first||observed.is_some()||attempt.is_ok(){projects.insert(id.clone(),observed);}
                            let receipt=attempt?;
                            if receipt["authorization_failed"]==true{
                                // Retry authorization on a later discovery
                                // with a freshly loaded checkpoint.
                                projects.remove(&id);
                            }
                            receipts.push(receipt);
                        }
                        // Publish both listing checkpoints together, after all
                        // selected thread writes completed. Interruptions replay.
                        save_discoveries(cfg,&lanes)?;
                        for lane in &mut lanes{
                            lane.saved=lane.next.next.is_some().then(||lane.next.clone());
                        }
                        let denied=receipts.iter().filter(|r|r["authorization_failed"]==true).count();
                        let retired=receipts.iter().filter(|r|r["retired"]==true).count();
                        let unresolved=receipts.iter().filter(|r|["authorization_failed","sweep_in_progress","blocked_on_active","anchor_missing"]
                            .iter().any(|k|r[*k]==true)).count();
                        let caught_up=!receipts.is_empty()&&unresolved==0&&retired==0;
                        Ok(json!({"threads":receipts,"more_project_threads":more_threads,"skipped_metadata_rows":skipped,
                            "authorization_failed_threads":denied,"retired_threads":retired,
                            "unresolved_selected_threads":unresolved,"all_selected_threads_caught_up":caught_up,
                            "archived_only":archived_only,"include_archived":include_archived,"discovery":reports,
                            "older_threads_in_poll":older_added,"discovery_pass_finished":discovery_pass_finished,
                            "coverage":if sweep_older{"bounded_recent_and_rotating_eligible_project_threads"}else{"bounded_recent_project_threads_only"}}))
                    }=>value,
                    signal=tokio::signal::ctrl_c()=>{signal.map_err(err)?;break;},
                };
                let mut result=match attempt{
                    Ok(value)=>value,
                    Err(_error) if client.transport_failed()&&reconnects<3&&!(first&&restart)=>{
                        reconnects+=1;
                        for (lane,before) in lanes.iter_mut().zip(discovery_before){lane.next=before;}
                        if observed.is_some(){first=false;}
                        client.stop().await;
                        eprintln!("Read-only Codex follower reconnecting after transport failure (attempt {reconnects}/3)");
                        tokio::select!{
                            ()=tokio::time::sleep(Duration::from_secs(1u64<<(reconnects-1)))=>{},
                            signal=tokio::signal::ctrl_c()=>{signal.map_err(err)?;break;},
                        }
                        client=backfill::Client::spawn(binary,&cfg.work_dir)?;
                        client.initialize().await?;
                        continue;
                    }
                    Err(error)=>return Err(error),
                };
                result["transport_reconnects"]=json!(reconnects);
                reconnects=0;
                match super::stem::maintain(cfg){
                    Ok(Some(ready))=>result["stem_index_ready"]=json!(ready),
                    Ok(None)=>{},
                    Err(_)=>{result["stem_index_ready"]=json!(false);tracing::warn!("Optional transcript stem index maintenance deferred");}
                }
                match super::semantic::maintain(cfg).await{
                    Ok(Some(ready))=>result["semantic_index_ready"]=json!(ready),
                    Ok(None)=>{},
                    Err(_)=>{result["semantic_index_ready"]=json!(false);tracing::warn!("Optional local embedding maintenance deferred");}
                }
                let mut out=std::io::stdout().lock();
                serde_json::to_writer(&mut out,&result).map_err(err)?;
                out.write_all(b"\n").and_then(|_|out.flush()).map_err(err)?;
                drop(out);
                if polls>0{remaining-=1;if remaining==0{break;}}
                first=false;
                tokio::select!{
                    ()=tokio::time::sleep(Duration::from_secs(interval.into()))=>{},
                    signal=tokio::signal::ctrl_c()=>{signal.map_err(err)?;break;},
                }
            }
            Ok(())
        }.await;
        client.stop().await;
        result
    })
}
