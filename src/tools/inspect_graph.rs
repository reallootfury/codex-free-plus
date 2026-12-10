//! Explicit historical inspection checkpoints. The graph is not an atomic
//! filesystem snapshot and does not substitute stale output for fresh reads.
use crate::{command_journal::{self,Admission,Journal,Record},exec_sessions::SessionState,
    output_budget::{enforce_tool_result_budget,inspection_config,tool_output_token_budget},
    tool::{Tool,ToolRequestContext},types::{AppConfig,ToolResult}};
use async_trait::async_trait;
use serde_json::{Value,json};
use tokio_util::sync::CancellationToken;

pub struct InspectGraph;
struct Job {tool:Box<dyn Tool>, args:Value, deps:Vec<usize>}
fn select(name:&str)->Option<Box<dyn Tool>>{
    match name {
        "read_files"=>Some(Box::new(super::read_files::ReadFiles)),
        "grep_batch"=>Some(Box::new(super::grep_batch::GrepBatch)),
        _=>super::inspect_batch::select(name),
    }
}
fn node_key(key:&str,generation:u64,index:usize)->String{
    crate::util::sha256_hex(format!("inspection-graph-node-v1:{key}:{generation}:{index}").as_bytes())[..32].to_owned()
}
fn state(record:&Record,active:bool)->&'static str {
    if active {"waiting"}
    else if !record.snapshot || record.omitted!=0 {"uncertain"}
    else if record.phase=="snapshot_complete" {"success"}
    else if record.phase=="snapshot_tool_error" {"failure"}
    else {"uncertain"}
}
fn report(index:usize,job:&Job,key:&str,record:&Record,active:bool,reused:bool)->Value{
    json!({"node":index+1,"tool":job.tool.name(),"recovery_key":key,"state":state(record,active),
        "phase":record.phase,"retained_bytes":record.retained,"omitted_bytes":record.omitted,
        "source_truncated":record.source_truncated,"reused":reused})
}
fn deferred(index:usize,job:&Job,state:&str)->Value{json!({"node":index+1,"tool":job.tool.name(),"state":state})}
fn graph_report(key:&str,started:usize,reports:Vec<Value>)->Value{
    let complete=reports.iter().all(|r|matches!(r["state"].as_str(),Some("success"|"failure"|"skipped")));
    json!({"graph_key":key,"complete":complete,"new_nodes":started,"nodes":reports,
        "scope":"Historical retained text; nodes may observe different filesystem states. Resume identical graph; use recover_command for node text. No automatic retry of uncertain records."})
}

async fn blocking<T:Send+'static>(f:impl FnOnce()->Result<T,String>+Send+'static)->Result<T,String>{
    tokio::task::spawn_blocking(f).await.map_err(|e|e.to_string())?
}

async fn execute(args:Value,cfg:&AppConfig,session:&SessionState,ctx:Option<&ToolRequestContext>,token:CancellationToken)->Result<Value,String>{
    let _guard=token.clone().drop_guard();
    let key=args["graph_key"].as_str().filter(|s|s.len()==32 && s.bytes().all(|b|b.is_ascii_digit()||matches!(b,b'a'..=b'f'))).ok_or("graph_key must be 32 lowercase hex characters")?.to_owned();
    let resume=args.get("resume").map(|v|v.as_bool().ok_or("resume must be a boolean")).transpose()?.unwrap_or(false);
    let max_new=args.get("max_new_nodes").map(|v|v.as_u64().filter(|n|*n<=16).ok_or("max_new_nodes must be an integer from 0 to 16")).transpose()?.unwrap_or(16) as usize;
    let operations=args["operations"].as_array().filter(|ops|!ops.is_empty()&&ops.len()<=16).ok_or("Supply 1 to 16 operations")?;
    let share=tool_output_token_budget(cfg).saturating_sub(48*operations.len() as u64)/operations.len() as u64;
    if share<128 {return Err("Output budget too small; request fewer operations".into());}
    let mut sub=cfg.clone();sub.output.max_tool_output_tokens=Some(share);sub.inspection_snapshots=None;
    let mut jobs=Vec::with_capacity(operations.len());
    let mut normalized=Vec::with_capacity(operations.len());
    for (i,op) in operations.iter().enumerate(){
        let name=op["tool"].as_str().ok_or("tool required")?;
        let tool=select(name).ok_or("Unsupported graph tool; only explicit read-only inspections are permitted")?;
        let params=op.get("args").filter(|v|v.is_object()).ok_or("Each operation needs an args object")?.clone();
        if name=="project_context"&&params["sync_delta"]==true{return Err("Persistent context enrollment requires a separate call".into());}
        if name=="grep"&&params.get("workers").is_some_and(|v|v.as_u64()!=Some(1)){return Err("Graph grep must use workers=1".into());}
        inspection_config(&sub,name,&params)?;
        let mut deps=Vec::new();
        if let Some(value)=op.get("depends_on"){
            let values=value.as_array().filter(|a|a.len()<=15).ok_or("depends_on must be an array of earlier node numbers")?;
            for v in values { let n=v.as_u64().filter(|n|*n>=1&&*n<=i as u64).ok_or("Dependencies must refer to earlier one-based nodes")? as usize-1; if !deps.contains(&n){deps.push(n);} }
            deps.sort_unstable();
        }
        normalized.push(json!({"tool":name,"args":params,"depends_on":deps}));
        jobs.push(Job{tool,args:params,deps});
    }
    let identity=json!({"inspection_graph_v1":normalized,"output_policy":sub.output}).to_string();
    if identity.len()>64*1024{return Err("Graph identity exceeds 64 KiB".into());}
    let fingerprint=Journal::fingerprint(&identity,&cfg.work_dir,&[],false);
    if token.is_cancelled(){return Err("Graph cancelled".into());}
    if resume {
        let count=jobs.len();
        let completed=blocking({let cfg=cfg.clone();let key=key.clone();let fp=fingerprint.clone();let token=token.clone();move||{
            command_journal::completed_snapshot_graph(&cfg,&key,&fp,|generation|{
                (0..count).map(|i|{
                    (node_key(&key,generation,i),Journal::fingerprint(&format!("inspection-graph-v1:{fp}:{generation}:{i}"),&cfg.work_dir,&[],false))
                }).collect()
            },&token)
        }}).await?;
        if let Some(records)=completed{
            let reports=records.iter().enumerate().map(|(i,(child,record))|report(i,&jobs[i],child,record,false,true)).collect();
            return Ok(graph_report(&key,0,reports));
        }
    }
    let parent=blocking({let cfg=cfg.clone();let key=key.clone();let fp=fingerprint.clone();move||{
        match Journal::admit_mode(&cfg,&key,&fp,resume)?{
            Admission::New(j)=>{j.snapshot_started();j.append(b"Inspection graph admitted; resubmit identical operations with resume=true.");j.snapshot_finished(false,false);drop(j);},
            Admission::Existing(_) if !resume=>return Err("Graph already admitted; resubmit identical operations with resume=true".into()),
            Admission::Existing(_)=>{},
        }
        let (r,active)=command_journal::snapshot_status(&cfg,&key,&fp)?.ok_or("Graph checkpoint missing")?;
        if state(&r,active)!="success" || !Journal::is_fresh(&r,&cfg){return Err("Graph checkpoint incomplete or expired; do not replay it automatically".into());}
        Ok(r)
    }}).await?;
    let mut reports:Vec<Value>=Vec::with_capacity(jobs.len());
    let mut started=0;
    for (i,job) in jobs.iter().enumerate(){
        if token.is_cancelled(){return Err("Graph cancelled; retained nodes can be recovered with the same key".into());}
        if !Journal::is_fresh(&parent,cfg){return Err("Graph checkpoint expired".into());}
        if job.deps.iter().any(|&d|matches!(reports[d]["state"].as_str(),Some("failure"|"skipped"))){reports.push(deferred(i,job,"skipped"));continue;}
        if job.deps.iter().any(|&d|reports[d]["state"]!="success"){reports.push(deferred(i,job,"blocked"));continue;}
        let child=node_key(&key,parent.updated,i);
        let fp=Journal::fingerprint(&format!("inspection-graph-v1:{fingerprint}:{}:{i}",parent.updated),&cfg.work_dir,&[],false);
        let existing=blocking({let cfg=cfg.clone();let child=child.clone();let fp=fp.clone();move||command_journal::snapshot_status(&cfg,&child,&fp)}).await?;
        if let Some((record,active))=existing {reports.push(report(i,job,&child,&record,active,true));continue;}
        if started>=max_new {reports.push(deferred(i,job,"deferred"));continue;}
        let admission=blocking({let cfg=cfg.clone();let child=child.clone();let fp=fp.clone();move||Journal::admit(&cfg,&child,&fp)}).await?;
        let j=match admission{
            Admission::New(j)=>j,
            Admission::Existing(_)=>{
                let (r,active)=blocking({let cfg=cfg.clone();let child=child.clone();let fp=fp.clone();move||command_journal::snapshot_status(&cfg,&child,&fp)}).await?.ok_or("Graph node disappeared")?;
                reports.push(report(i,job,&child,&r,active,true));continue;
            }
        };
        if !Journal::is_fresh(&parent,cfg)||token.is_cancelled(){return Err("Graph expired or cancelled before capture; admitted node is uncertain".into());}
        started+=1;
        let j=blocking(move||{j.snapshot_started();Ok(j)}).await?;
        let scoped=inspection_config(&sub,job.tool.name(),&job.args)?;
        let mut result=if let Some(ctx)=ctx {job.tool.call_with_context(job.args.clone(),&scoped,session,ctx).await} else {job.tool.call(job.args.clone(),&scoped,session).await};
        if token.is_cancelled(){return Err("Graph cancelled during node capture; uncertain node will not be replayed".into());}
        enforce_tool_result_budget(&mut result,tool_output_token_budget(&scoped));
        let text=result.joined_text();let truncated=result.audit.truncated.unwrap_or(false);let error=result.is_error;
        let (r,active)=blocking({let cfg=cfg.clone();let child=child.clone();let fp=fp.clone();move||{
            j.append(text.as_bytes());j.snapshot_finished(truncated,error);drop(j);
            command_journal::snapshot_status(&cfg,&child,&fp)?.ok_or("Graph node checkpoint missing".into())
        }}).await?;
        reports.push(report(i,job,&child,&r,active,false));
    }
    Ok(graph_report(&key,started,reports))
}

async fn run(args:Value,cfg:&AppConfig,session:&SessionState,ctx:Option<&ToolRequestContext>,token:CancellationToken)->ToolResult{
    match execute(args,cfg,session,ctx,token).await{Ok(v)=>ToolResult::text(v.to_string()),Err(e)=>ToolResult::error(e)}
}
#[async_trait]
impl Tool for InspectGraph {
    fn name(&self)->&'static str{"inspect_graph"}
    fn description(&self)->String{"Persist up to 16 explicitly allowlisted read-only inspection nodes with dependencies and independent recovery keys. Requires enabled command journal. max_new_nodes bounds fresh work; resume=true reuses historical completed node receipts, never retries uncertain nodes. Recover node text with recover_command. Not an atomic filesystem snapshot. No commands, writes, network, nested batches or arbitrary dispatch.".into()}
    fn input_schema(&self)->Value{json!({"type":"object","properties":{"graph_key":{"type":"string","pattern":"^[0-9a-f]{32}$"},"resume":{"type":"boolean"},"max_new_nodes":{"type":"integer","minimum":0,"maximum":16},"operations":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"object","properties":{"tool":{"enum":["read_file","read_files","grep","grep_batch","glob","tree","list_directory","project_overview","analyze_log","project_context","compare_files"]},"args":{"type":"object"},"depends_on":{"type":"array","maxItems":15,"items":{"type":"integer","minimum":1,"maximum":15}}},"required":["tool","args"],"additionalProperties":false}}},"required":["graph_key","operations"],"additionalProperties":false})}
    async fn call(&self,args:Value,cfg:&AppConfig,session:&SessionState)->ToolResult{run(args,cfg,session,None,CancellationToken::new()).await}
    async fn call_with_context(&self,args:Value,cfg:&AppConfig,session:&SessionState,ctx:&ToolRequestContext)->ToolResult{run(args,cfg,session,Some(ctx),ctx.cancellation.child_token()).await}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    async fn concurrent_resume_admits_each_node_once(){
        let root=tempfile::tempdir().unwrap();let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());cfg.performance.command_journal=true;
        std::fs::write(root.path().join("a"),"text").unwrap();
        let session=SessionState::new();
        let mut args=json!({"graph_key":"1234567890abcdef1234567890abcdef","max_new_nodes":0,"operations":[{"tool":"read_file","args":{"path":"a"}}]});
        assert!(!InspectGraph.call(args.clone(),&cfg,&session).await.is_error);
        args["resume"]=json!(true);args["max_new_nodes"]=json!(1);
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let (a,b)=tokio::join!(InspectGraph.call(args.clone(),&cfg,&session),InspectGraph.call(args.clone(),&cfg,&session));
        assert!(!a.is_error,"{}",a.joined_text());assert!(!b.is_error,"{}",b.joined_text());
        let final_result=InspectGraph.call(args,&cfg,&session).await;
        assert!(!final_result.is_error,"{}",final_result.joined_text());
        let v:Value=serde_json::from_str(&final_result.joined_text()).unwrap();assert_eq!(v["new_nodes"],0,"{v}");assert_eq!(v["complete"],true,"concurrent reports: {} / {}; final: {v}",a.joined_text(),b.joined_text());
        assert_eq!(cfg.scan_scheduler.queue_snapshot().1-before,1);
    }
    #[test]
    fn unfinished_or_corrupt_checkpoint_never_counts_as_success(){
        let root=tempfile::tempdir().unwrap();let state_dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state_dir.path().to_string_lossy().into_owned());cfg.performance.command_journal=true;
        let key="11111111111111111111111111111111";
        let Admission::New(j)=Journal::admit(&cfg,key,"fixture-fingerprint").unwrap() else{panic!("expected fresh admission")};
        j.snapshot_started();j.append(b"partial");
        let (r,active)=command_journal::snapshot_status(&cfg,key,"fixture-fingerprint").unwrap().unwrap();assert_eq!(state(&r,active),"waiting");
        drop(j);
        let (r,active)=command_journal::snapshot_status(&cfg,key,"fixture-fingerprint").unwrap().unwrap();assert_eq!(state(&r,active),"uncertain");
        assert!(matches!(Journal::admit(&cfg,key,"fixture-fingerprint").unwrap(),Admission::Existing(_)));
        assert!(command_journal::snapshot_status(&cfg,key,"wrong-fingerprint").is_err());
        let key2="22222222222222222222222222222222";
        let Admission::New(j)=Journal::admit(&cfg,key2,"fixture-fingerprint").unwrap() else{panic!("expected fresh admission")};
        j.snapshot_started();j.append(b"complete");j.snapshot_finished(false,false);drop(j);
        let (r,active)=command_journal::snapshot_status(&cfg,key2,"fixture-fingerprint").unwrap().unwrap();assert_eq!(state(&r,active),"success");
        let journal=std::fs::read_dir(state_dir.path()).unwrap().find_map(|e|{let e=e.unwrap();e.file_name().to_string_lossy().starts_with("command-journal-").then_some(e.path())}).unwrap();
        let path=journal.join(crate::util::sha256_hex(key2.as_bytes())).join("output.log");
        std::fs::write(path,b"corrupt length").unwrap();assert!(command_journal::snapshot_status(&cfg,key2,"fixture-fingerprint").is_err());
    }
    #[tokio::test]
    async fn bounded_graph_resume_preserves_historical_nodes_and_validates_identity(){
        let root=tempfile::tempdir().unwrap();let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());cfg.performance.command_journal=true;
        std::fs::write(root.path().join("a"),"original").unwrap();
        let session=SessionState::new();let key="abcdefabcdefabcdefabcdefabcdefab";
        let mut args=json!({"graph_key":key,"max_new_nodes":1,"operations":[{"tool":"read_file","args":{"path":"a"}},{"tool":"read_file","args":{"path":"a"},"depends_on":[1]},{"tool":"read_file","args":{"path":"missing"}},{"tool":"read_file","args":{"path":"a"},"depends_on":[3]}]});
        let first=InspectGraph.call(args.clone(),&cfg,&session).await;assert!(!first.is_error,"{}",first.joined_text());
        let v:Value=serde_json::from_str(&first.joined_text()).unwrap();assert_eq!(v["new_nodes"],1);assert_eq!(v["nodes"][1]["state"],"deferred");
        let child=v["nodes"][0]["recovery_key"].as_str().unwrap().to_owned();
        std::fs::write(root.path().join("a"),"changed").unwrap();
        assert!(InspectGraph.call(args.clone(),&cfg,&session).await.is_error);
        args["resume"]=json!(true);args["max_new_nodes"]=json!(16);
        let resumed=InspectGraph.call(args.clone(),&cfg,&session).await;assert!(!resumed.is_error,"{}",resumed.joined_text());
        let v:Value=serde_json::from_str(&resumed.joined_text()).unwrap();assert_eq!(v["complete"],true);assert_eq!(v["new_nodes"],2);assert_eq!(v["nodes"][0]["reused"],true);assert_eq!(v["nodes"][2]["state"],"failure");assert_eq!(v["nodes"][3]["state"],"skipped");
        assert!(command_journal::recover(&cfg,&child,0,4096).unwrap()["output"].as_str().unwrap().contains("original"));
        assert!(command_journal::recover(&cfg,v["nodes"][1]["recovery_key"].as_str().unwrap(),0,4096).unwrap()["output"].as_str().unwrap().contains("changed"));
        let again=InspectGraph.call(args.clone(),&cfg,&session).await;let v:Value=serde_json::from_str(&again.joined_text()).unwrap();assert_eq!(v["new_nodes"],0);
        args["operations"][0]["args"]["path"]=json!("other");assert!(InspectGraph.call(args,&cfg,&session).await.is_error);
        let denied=InspectGraph.call(json!({"graph_key":"00000000000000000000000000000000","operations":[{"tool":"write_file","args":{}}]}),&cfg,&session).await;assert!(denied.is_error);
    }
}
