//! Large escaped notes with a small response budget. The public recall
//! workload is identical before and after lazy row materialization.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.archive_mib=Some(64);
    // Candidate 36 budgets the actual escaped MCP structured mirror too.
    // This ceiling fits exactly one row; the older 2304 ceiling cannot.
    cfg.output.max_tool_output_tokens=Some(2560);
    let session=SessionState::new();
    let body="verified renderer \"ABI\" \\ path\n".repeat(220);
    let notes=(0..64).map(|i|json!({"key":format!("record-{i:03}"),"value":body})).collect::<Vec<_>>();
    let saved=Remember.call(json!({"scope":"archive","notes":notes}),&cfg,&session).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    for i in 0..512{
        let offset=i%32;
        let result=Recall.call(json!({"scope":"archive","offset":offset,"limit":64}),&cfg,&session).await;
        assert!(!result.is_error,"{}",result.joined_text());
        let value:Value=serde_json::from_str(&result.joined_text()).unwrap();
        let rows=value["notes"].as_array().unwrap();
        assert_eq!(rows.len(),1);
        assert_eq!(rows[0]["key"],format!("record-{offset:03}"));
        assert_eq!(rows[0]["value"],body);
        assert_eq!(value["next_offset"],offset+1);
        std::hint::black_box(value);
    }
}
