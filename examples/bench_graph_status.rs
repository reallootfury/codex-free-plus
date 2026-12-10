//! Historical graph status throughput; identical checkpoints and reports on every resume.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::inspect_graph::InspectGraph};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main(){
    let root=tempfile::tempdir().unwrap();let state=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());cfg.performance.command_journal=true;
    cfg.performance.command_log_bytes=4096;cfg.performance.command_cache_bytes=1024*1024;
    cfg.output.max_tool_output_tokens=Some(16384);
    std::fs::write(root.path().join("fixture"),"checkpoint text").unwrap();
    let operations:Vec<_>=(0..16).map(|_|json!({"tool":"read_file","args":{"path":"fixture"}})).collect();
    let session=SessionState::new();let mut args=json!({"graph_key":"0123456789abcdef0123456789abcdef","operations":operations});
    let captured=InspectGraph.call(args.clone(),&cfg,&session).await;assert!(!captured.is_error,"{}",captured.joined_text());
    let expected:Value=serde_json::from_str(&captured.joined_text()).unwrap();assert_eq!(expected["complete"],true);assert_eq!(expected["new_nodes"],16);
    args["resume"]=json!(true);args["max_new_nodes"]=json!(0);
    let mut expected=expected;expected["new_nodes"]=json!(0);for node in expected["nodes"].as_array_mut().unwrap(){node["reused"]=json!(true);}
    for _ in 0..128 {
        let result=InspectGraph.call(args.clone(),&cfg,&session).await;assert!(!result.is_error,"{}",result.joined_text());
        let actual:Value=serde_json::from_str(&result.joined_text()).unwrap();assert_eq!(actual,expected);
        std::hint::black_box(actual);
    }
}
