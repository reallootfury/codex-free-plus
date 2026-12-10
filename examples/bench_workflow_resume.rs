//! Repeated completed workflow recovery; commands must never replay.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::run_workflow::{RunWorkflow,ResumeWorkflow}};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main() {
    let dir=tempfile::tempdir().unwrap();
    let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.performance.command_journal=true;
    cfg.performance.command_log_bytes=4096;
    cfg.exec.mode=codex_free::types::ExecMode::Unrestricted;
    let session=SessionState::new();
    let args=json!({"workflow_key":"1234567890abcdef1234567890abcdef","steps":(0..16).map(|_|json!({"cmd":"printf x >> marker"})).collect::<Vec<_>>(),"yield_time_ms":250});
    let first=RunWorkflow.call(args.clone(),&cfg,&session).await;
    assert!(!first.is_error,"{}",first.joined_text());
    let mut expected:Value=serde_json::from_str(&first.joined_text()).unwrap();
    for _ in 0..32 {
        if expected["phase"]=="complete" {break;}
        let r=ResumeWorkflow.call(args.clone(),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        expected=serde_json::from_str(&r.joined_text()).unwrap();
    }
    assert_eq!(expected["phase"],"complete");
    let mut times=Vec::new();
    for _ in 0..128 {
        let start=std::time::Instant::now();
        let r=ResumeWorkflow.call(args.clone(),&cfg,&session).await;
        times.push(start.elapsed().as_secs_f64()*1000.);
        assert!(!r.is_error,"{}",r.joined_text());
        assert_eq!(serde_json::from_str::<Value>(&r.joined_text()).unwrap(),expected);
    }
    assert_eq!(std::fs::read(dir.path().join("marker")).unwrap(),b"xxxxxxxxxxxxxxxx");
    times.sort_by(f64::total_cmp);
    println!("resume median_ms={:.4} p95_ms={:.4}",times[64],times[121]);
}
