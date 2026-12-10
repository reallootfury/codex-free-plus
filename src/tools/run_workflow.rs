//! Explicit ordered/DAG command plans. Each step passes normal exec policy and
//! uses the durable journal. Re-submit the identical plan to resume; never
//! replay a failed or uncertain step. No automatic patching or command inference.
use crate::{
    command_journal::{Admission, Journal},
    exec_sessions::{SessionState, resolve_shell},
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
pub struct RunWorkflow;
pub struct ResumeWorkflow;
fn schema() -> Value {
    json!({"type":"object","properties":{"workflow_key":{"type":"string","pattern":"^[0-9a-f]{32}$"},"steps":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","properties":{"cmd":{"type":"string","maxLength":8192},"workdir":{"type":"string"},"label":{"type":"string","maxLength":120},"depends_on":{"type":"array","maxItems":31,"items":{"type":"integer","minimum":1,"maximum":31},"description":"Earlier one-based steps; omitted means previous step, [] means independent."},"when":{"enum":["success","failure","always"],"description":"Execute only after all dependencies have known terminal results. failure requires at least one known failed dependency."},"verify_files":{"type":"array","maxItems":8,"items":{"type":"string"},"description":"Project-relative required regular output files; verify after a successful exit."}},"required":["cmd"],"additionalProperties":false}},"max_parallel":{"type":"integer","minimum":1,"maximum":2,"description":"Explicit independent stages can run together; default one."},"yield_time_ms":{"type":"integer","minimum":250,"maximum":5000}},"required":["workflow_key","steps"],"additionalProperties":false})
}
#[derive(Clone)]
struct Step {
    deps: Vec<usize>,
    when: String,
    verify: Vec<String>,
}
async fn execute_step(
    index: usize,
    step: &Value,
    spec: &Step,
    key: &str,
    wait: u64,
    cfg: &AppConfig,
    session: &SessionState,
) -> Value {
    let child = Journal::child_key(key, index);
    let receipt=super::exec_command::ExecCommand.call(json!({"cmd":step["cmd"],"workdir":step["workdir"],"recovery_key":child,"yield_time_ms":wait,"max_output_tokens":256}),cfg,session).await;
    let config = cfg.clone();
    let owned = child.clone();
    let status =
        tokio::task::spawn_blocking(move || crate::command_journal::recover(&config, &owned, 0, 0))
            .await;
    let mut result = match status {
        Ok(Ok(v)) => {
            let state = if v["phase"] == "exited" {
                if v["exit_code"] == 0 {
                    "success"
                } else {
                    "failure"
                }
            } else if v["active"] == true {
                "waiting"
            } else {
                "uncertain"
            };
            json!({"step":index+1,"label":step["label"],"recovery_key":child,"phase":v["phase"],"state":state,"exit_code":v["exit_code"],"retained_bytes":v["retained_bytes"]})
        }
        _ => {
            json!({"step":index+1,"recovery_key":child,"state":"uncertain","phase":"unverified","detail":receipt.joined_text().chars().take(500).collect::<String>()})
        }
    };
    if result["state"] == "success" && !spec.verify.is_empty() {
        let mut files = Vec::new();
        for name in &spec.verify {
            let path = crate::safe_path::resolve_safe_path(name, &cfg.work_dir, false);
            let metadata = path
                .ok()
                .and_then(|p| std::fs::symlink_metadata(p).ok())
                .filter(|m| m.is_file());
            if metadata.is_none() {
                result["state"] = json!("uncertain");
                result["phase"] = json!("artifact_verification_failed");
            }
            files.push(json!({"path":name,"bytes":metadata.as_ref().map(|m|m.len()),"exists":metadata.is_some()}));
        }
        result["artifacts"] = json!(files);
    }
    if result["state"] == "failure" {
        let cfg = cfg.clone();
        let child = child.clone();
        // Capture a bounded first page of the log and rank its diagnostics;
        // the complete retained byte stream remains separately recoverable.
        if let Ok(Ok(v)) = tokio::task::spawn_blocking(move || {
            crate::command_journal::recover(&cfg, &child, 0, 16384)
        })
        .await
        {
            if let Some(text) = v["output"].as_str() {
                result["diagnostic_candidate"] = super::analyze_log::first_text_candidate(text);
            }
        }
    }
    result
}
async fn run(
    args: Value,
    cfg: &AppConfig,
    session: &SessionState,
    token: CancellationToken,
    resume: bool,
) -> ToolResult {
    let Some(key) = args.get("workflow_key").and_then(Value::as_str) else {
        return ToolResult::error("workflow_key required");
    };
    let Some(steps) = args
        .get("steps")
        .and_then(Value::as_array)
        .filter(|v| !v.is_empty() && v.len() <= 32)
    else {
        return ToolResult::error("Supply 1..32 steps");
    };
    let mut normalized = Vec::new();
    let mut specs = Vec::new();
    let advanced = steps.iter().any(|s| {
        s.get("depends_on").is_some() || s.get("when").is_some() || s.get("verify_files").is_some()
    });
    let max_parallel = args["max_parallel"].as_u64().unwrap_or(1).clamp(1, 2) as usize;
    // Validate all commands before admitting a plan; no extra shell privileges.
    for (index, step) in steps.iter().enumerate() {
        let Some(cmd) = step
            .get("cmd")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.len() <= 8192)
        else {
            return ToolResult::error("Invalid step command");
        };
        if let Err(e) = crate::exec_policy::assert_exec_allowed(cmd, cfg) {
            return ToolResult::error(e.to_string());
        }
        let cwd = step.get("workdir").and_then(Value::as_str).unwrap_or("");
        if let Err(e) = crate::safe_path::resolve_safe_path(cwd, &cfg.work_dir, true) {
            return ToolResult::error(e);
        }
        let label = step.get("label").and_then(Value::as_str).unwrap_or("");
        if label.len() > 120 {
            return ToolResult::error("Step label exceeds 120 bytes");
        }
        let deps = if let Some(value) = step.get("depends_on") {
            let Some(values) = value.as_array().filter(|a| a.len() <= 31) else {
                return ToolResult::error("Invalid depends_on");
            };
            let mut deps = Vec::new();
            for dep in values {
                let Some(n) = dep.as_u64().filter(|n| *n >= 1 && *n <= index as u64) else {
                    return ToolResult::error("Dependencies must be earlier one-based steps");
                };
                if !deps.contains(&(n as usize - 1)) {
                    deps.push(n as usize - 1)
                }
            }
            deps.sort_unstable();
            deps
        } else if index > 0 {
            vec![index - 1]
        } else {
            Vec::new()
        };
        let when = step["when"].as_str().unwrap_or("success");
        if !matches!(when, "success" | "failure" | "always") || when == "failure" && deps.is_empty()
        {
            return ToolResult::error("Invalid condition or missing failure prerequisite");
        }
        let mut verify = Vec::new();
        if let Some(value) = step.get("verify_files") {
            let Some(values) = value.as_array().filter(|a| a.len() <= 8) else {
                return ToolResult::error("verify_files must be an array of up to eight paths");
            };
            for value in values {
                let Some(name) = value.as_str().filter(|s| !s.is_empty() && s.len() <= 1024) else {
                    return ToolResult::error("Invalid artifact path");
                };
                if let Err(e) = crate::safe_path::resolve_safe_path(name, &cfg.work_dir, false) {
                    return ToolResult::error(e);
                }
                verify.push(name.to_owned());
            }
        }
        let mut item = json!({"cmd":cmd,"workdir":cwd,"label":label});
        if advanced {
            item["depends_on"] = json!(deps);
            item["when"] = json!(when);
            item["verify_files"] = json!(verify);
        }
        normalized.push(item);
        specs.push(Step {
            deps,
            when: when.into(),
            verify,
        });
    }
    let fingerprint = Journal::fingerprint(
        &(if advanced {
            json!({"workflow_v2":normalized,"max_parallel":max_parallel})
        } else {
            json!({"workflow_v1":normalized})
        })
        .to_string(),
        &cfg.work_dir,
        &resolve_shell(cfg.exec.default_shell.as_deref()),
        false,
    );
    let config = cfg.clone();
    let owned = key.to_owned();
    let admission = tokio::task::spawn_blocking(move || {
        Journal::admit_mode(&config, &owned, &fingerprint, resume)
    })
    .await;
    let parent = match admission {
        Ok(Ok(Admission::New(j))) => {
            j.snapshot_started();
            j.append(b"Workflow manifest admitted; resubmit identical steps to resume.");
            j.snapshot_finished(false, false);
            // Re-open the record to obtain its actual retention timestamp.
            drop(j);
            let cfg = cfg.clone();
            let key = key.to_owned();
            let result = tokio::task::spawn_blocking(move || {
                crate::command_journal::workflow_record(&cfg, &key)
            })
            .await;
            match result {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return ToolResult::error(e),
                Err(e) => return ToolResult::error(e.to_string()),
            }
        }
        Ok(Ok(Admission::Existing(r))) => r,
        Ok(Err(e)) => return ToolResult::error(e),
        Err(e) => return ToolResult::error(e.to_string()),
    };
    if parent.phase != "snapshot_complete" || !parent.snapshot {
        return ToolResult::error(
            "Workflow admission incomplete; inspect recovery state before proceeding",
        );
    }
    let wait = args
        .get("yield_time_ms")
        .and_then(Value::as_u64)
        .unwrap_or(1000)
        .clamp(250, 5000);
    static WORKFLOWS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let gate = WORKFLOWS.get_or_init(|| tokio::sync::Semaphore::new(2));
    let _permit = tokio::select! {
        _=token.cancelled()=>return ToolResult::error("Workflow cancelled before execution"),
        p=gate.acquire()=>match p{Ok(p)=>p,Err(e)=>return ToolResult::error(e.to_string())},
    };
    let mut reports: Vec<Option<Value>> = vec![None; normalized.len()];
    let mut phase = "complete";
    // Only the fully completed success-only, artifact-free graph can use
    // bulk recovery. Conditions requiring failure and fresh artifact checks
    // retain the ordinary dependency scheduler. All commands were validated
    // above under the current allowlist and path policy.
    if resume && Journal::is_fresh(&parent,cfg) && specs.iter().all(|s|s.when!="failure" && s.verify.is_empty()) {
        let shell=resolve_shell(cfg.exec.default_shell.as_deref());
        let requests:Result<Vec<_>,String>=normalized.iter().enumerate().map(|(i,s)|{
            let cwd=crate::safe_path::resolve_safe_path(s["workdir"].as_str().unwrap_or(""),&cfg.work_dir,true)?;
            Ok((Journal::child_key(key,i),Journal::fingerprint(s["cmd"].as_str().unwrap(),&cwd,&shell,false)))
        }).collect();
        let requests=match requests {Ok(v)=>v,Err(e)=>return ToolResult::error(e)};
        let config=cfg.clone();
        let worker=token.clone();
        let checked=tokio::task::spawn_blocking(move||crate::command_journal::completed_workflow(&config,&requests,&worker)).await;
        match checked {
            Ok(Ok(Some(sizes))) if Journal::is_fresh(&parent,cfg) && !token.is_cancelled()=>{
                for (i,size) in sizes.into_iter().enumerate(){
                    reports[i]=Some(json!({"step":i+1,"label":normalized[i]["label"],"recovery_key":Journal::child_key(key,i),"phase":"exited","state":"success","exit_code":0,"retained_bytes":size}));
                }
            }
            Ok(Ok(_))=>{},
            Ok(Err(e))=>return ToolResult::error(e),
            Err(e)=>return ToolResult::error(e.to_string()),
        }
    }
    while reports.iter().any(Option::is_none) {
        if token.is_cancelled() {
            phase = "cancelled";
            break;
        }
        // All child keys are created after the parent. Before this deadline
        // an expired child cannot be reclaimed independently of the parent.
        if !Journal::is_fresh(&parent, cfg) {
            phase = "expired";
            break;
        }
        let mut ready = Vec::new();
        for (index, spec) in specs.iter().enumerate() {
            if reports[index].is_some() || !spec.deps.iter().all(|d| reports[*d].is_some()) {
                continue;
            }
            let states = spec
                .deps
                .iter()
                .map(|d| {
                    reports[*d].as_ref().unwrap()["state"]
                        .as_str()
                        .unwrap_or("uncertain")
                })
                .collect::<Vec<_>>();
            if states.iter().any(|s| matches!(*s, "uncertain" | "waiting")) {
                continue;
            }
            let allowed = match spec.when.as_str() {
                "success" => states.iter().all(|s| *s == "success"),
                "failure" => states.contains(&"failure"),
                _ => true,
            };
            if !allowed {
                reports[index] = Some(
                    json!({"step":index+1,"label":normalized[index]["label"],"state":"skipped","phase":"condition_not_met"}),
                );
            } else if ready.len() < max_parallel {
                ready.push(index);
            }
        }
        if ready.is_empty() {
            if reports.iter().all(Option::is_some) {
                break;
            }
            phase = "stopped";
            break;
        }
        let a = ready[0];
        if let Some(&b) = ready.get(1) {
            let (x, y) = tokio::join!(
                execute_step(a, &normalized[a], &specs[a], key, wait, cfg, session),
                execute_step(b, &normalized[b], &specs[b], key, wait, cfg, session)
            );
            reports[a] = Some(x);
            reports[b] = Some(y);
        } else {
            reports[a] =
                Some(execute_step(a, &normalized[a], &specs[a], key, wait, cfg, session).await);
        }
        if reports.iter().flatten().any(|r| r["state"] == "uncertain") {
            phase = "stopped";
            break;
        }
        if reports.iter().flatten().any(|r| r["state"] == "waiting") {
            phase = "waiting";
            break;
        }
        if !advanced && reports.iter().flatten().any(|r| r["state"] == "failure") {
            phase = "stopped";
            break;
        }
    }
    if phase == "complete" && reports.iter().flatten().any(|r| r["state"] == "failure") {
        phase = "failed"
    }
    let reports = reports.into_iter().flatten().collect::<Vec<_>>();
    let mut result=ToolResult::text(json!({"workflow_key":key,"phase":phase,"steps":reports,"hint":"Resume with the same key and identical steps. A failed or uncertain step will not be replayed. Use recover_command with a step recovery_key for its output."}).to_string());
    result.is_error = matches!(phase, "expired" | "stopped" | "cancelled" | "failed");
    result
}
macro_rules! impl_workflow{($name:ident,$tool:literal,$resume:expr)=>{
#[async_trait]
impl Tool for $name{
    fn name(&self)->&'static str{$tool}
    fn description(&self)->String{"Run or resume up to 32 explicit authorized shell commands with durable per-step recovery keys. Optional earlier-step dependencies, success/failure/always conditions, two independent stages per request, and artifact existence verification. Never retry an uncertain or failed step. Resume requires the original plan. No inferred commands or arbitrary tool dispatch.".into()}
    fn input_schema(&self)->Value{schema()}
    fn may_modify_project(&self)->bool{true}
    fn uses_exec_session_state(&self)->bool{true}
    async fn call(&self,args:Value,cfg:&AppConfig,session:&SessionState)->ToolResult{run(args,cfg,session,CancellationToken::new(),$resume).await}
    async fn call_with_context(&self,args:Value,cfg:&AppConfig,session:&SessionState,ctx:&ToolRequestContext)->ToolResult{run(args,cfg,session,ctx.cancellation.child_token(),$resume).await}
}
}}
impl_workflow!(RunWorkflow, "run_workflow", false);
impl_workflow!(ResumeWorkflow, "resume_workflow", true);
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[cfg(unix)]
    async fn dag_failure_branch_artifacts_and_resume() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal = true;
        cfg.exec.mode = crate::types::ExecMode::Unrestricted;
        let session = SessionState::new();
        let args = json!({"workflow_key":"2234567890abcdef1234567890abcdef","max_parallel":2,"steps":[{"cmd":"printf x >> a","depends_on":[],"verify_files":["a"]},{"cmd":"printf y >> b","depends_on":[]},{"cmd":"printf 'a.c:2:3: error: fixture\\n'; exit 2","depends_on":[1,2]},{"cmd":"printf z >> skipped","depends_on":[3]},{"cmd":"printf f >> handled","depends_on":[3],"when":"failure"}]});
        let r = RunWorkflow.call(args.clone(), &cfg, &session).await;
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(v["phase"], "failed", "{v}");
        assert_eq!(
            v["steps"][2]["diagnostic_candidate"]["kind"],
            "compiler_error"
        );
        assert_eq!(v["steps"][3]["state"], "skipped");
        assert_eq!(v["steps"][4]["state"], "success");
        let r = ResumeWorkflow.call(args, &cfg, &session).await;
        assert!(r.is_error);
        assert_eq!(std::fs::read(dir.path().join("a")).unwrap(), b"x");
        assert_eq!(std::fs::read(dir.path().join("b")).unwrap(), b"y");
        assert_eq!(std::fs::read(dir.path().join("handled")).unwrap(), b"f");
        assert!(!dir.path().join("skipped").exists());
        let missing = json!({"workflow_key":"3234567890abcdef1234567890abcdef","steps":[{"cmd":"true","verify_files":["missing"]},{"cmd":"printf nope > bad","when":"failure"}]});
        let r = RunWorkflow.call(missing, &cfg, &session).await;
        assert!(r.is_error);
        assert!(!dir.path().join("bad").exists());
    }
    #[tokio::test]
    #[cfg(unix)]
    async fn workflow_resumes_without_replaying_and_rejects_changed_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal = true;
        cfg.exec.mode = crate::types::ExecMode::Unrestricted;
        let args = json!({"workflow_key":"1234567890abcdef1234567890abcdef","steps":[{"cmd":"printf x >> marker; sleep 0.4"},{"cmd":"printf y >> marker"}],"yield_time_ms":250});
        let session = SessionState::new();
        let first = RunWorkflow.call(args.clone(), &cfg, &session).await;
        assert!(!first.is_error, "{}", first.joined_text());
        for _ in 0..12 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let r = ResumeWorkflow.call(args.clone(), &cfg, &session).await;
            assert!(!r.is_error, "{}", r.joined_text());
            if serde_json::from_str::<Value>(&r.joined_text()).unwrap()["phase"] == "complete" {
                break;
            }
        }
        assert_eq!(std::fs::read(dir.path().join("marker")).unwrap(), b"xy");
        let r = ResumeWorkflow.call(args.clone(), &cfg, &session).await;
        assert!(!r.is_error);
        assert_eq!(std::fs::read(dir.path().join("marker")).unwrap(), b"xy");
        let mut changed = args;
        changed["steps"][0]["cmd"] = json!("printf z >> marker");
        assert!(ResumeWorkflow.call(changed, &cfg, &session).await.is_error);
    }
}
