//! Bounded numbered source pages, including the formatter and tool admission.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::read_file::ReadFile};
use serde_json::json;
#[tokio::main(flavor="current_thread")]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.output.max_tool_output_tokens=Some(65536);
    cfg.output.max_file_bytes=Some(256*1024);
    cfg.output.max_file_lines=Some(10000);
    let dense=std::env::args().any(|a|a=="--escaped");
    let line=if dense{"fn example() { let s = \"é🚀\"; }\r\n"}else{"let result = compute(input);\n"};
    let body=line.repeat(8000);
    std::fs::write(root.path().join("source.txt"),body).unwrap();
    let session=SessionState::new();
    let args=json!({"path":"source.txt","offset":127,"limit":4000,"count_total":false});
    let first=ReadFile.call(args.clone(),&cfg,&session).await;
    assert!(!first.is_error);
    let expected=first.joined_text();
    assert!(expected.starts_with(&format!("128\t{}",line.trim_end_matches('\n'))));
    assert!(expected.contains("4127\t"));
    for _ in 0..64{
        let result=ReadFile.call(args.clone(),&cfg,&session).await;
        assert!(!result.is_error);assert_eq!(result.joined_text(),expected);
        std::hint::black_box(result);
    }
}
