//! Compare mixed inspection with one context snapshot and repeated byte pages.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::inspect_batch::InspectBatch};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    let body="abc é\txyz\r\n".repeat(300_000);
    std::fs::write(dir.path().join("a.txt"),body.as_bytes()).unwrap();
    let cfg=default_config(dir.path().to_path_buf());
    let session=SessionState::new();
    let mut ops=vec![json!({"tool":"project_context","args":{"files":[{"path":"a.txt"}],"preview_bytes":0}})];
    for i in 0..15 {
        ops.push(json!({"tool":"read_file","args":{"path":"a.txt","byte_offset":i*64,"byte_limit":32},"depends_on":[1]}));
    }
    for _ in 0..64 {
        let result=InspectBatch.call(json!({"operations":ops,"shared_snapshots":true}),&cfg,&session).await;
        assert!(!result.is_error,"{}",result.joined_text());
        assert_eq!(result.joined_text().matches("showing bytes").count(),15);
    }
    println!("mixed shared read checks passed");
}
