use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::inspect_batch::InspectBatch};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    for i in 0..512{
        std::fs::write(root.path().join(format!("f{i:04}.txt")),format!("MARKER_{i:04}\n{}","ordinary fixture line\n".repeat(256))).unwrap();
    }
    let cfg=default_config(root.path().to_path_buf());
    let ops:Vec<_>=(0..16).map(|i|json!({"tool":"grep","args":{"pattern":format!("MARKER_{:04}",i*31),"filesOnly":true}})).collect();
    let expected=(0..16).map(|i|format!("--- Operation {}: grep ---\nf{:04}.txt",i+1,i*31)).collect::<Vec<_>>().join("\n\n");
    for _ in 0..8{
        let r=InspectBatch.call(json!({"operations":ops}),&cfg,&SessionState::new()).await;
        assert!(!r.is_error,"{}",r.joined_text());
        assert_eq!(r.joined_text(),expected);
    }
}
