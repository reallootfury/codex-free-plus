use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::analyze_log::AnalyzeLog};
use serde_json::{Value,json};
#[tokio::main(flavor="current_thread")]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let state=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
    cfg.performance.repository_index=true;
    let body="Exception Type: EXC_BAD_ACCESS\n".to_owned()+&"ordinary log output before the next diagnostic\n".repeat(16384)+"src/main.c:1:2: error: missing\n";
    std::fs::write(root.path().join("fixture.log"),body).unwrap();
    let cached=std::env::args().any(|a|a=="--cached");
    let session=SessionState::new();
    for _ in 0..32{
        let r=AnalyzeLog.call(json!({"path":"fixture.log","cache":cached}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(v["first_candidate"]["kind"],"crash");
        assert_eq!(v["diagnostic_counts"]["compiler_error"],1);
    }
}
