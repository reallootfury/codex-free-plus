//! Exact serialized-budget clipping of escape-heavy, valid UTF-8 byte pages.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::read_file::ReadFile};
use serde_json::json;
#[tokio::main(flavor="current_thread")]
async fn main(){
    let root=tempfile::tempdir().unwrap();let mut cfg=default_config(root.path().to_path_buf());
    cfg.output.max_tool_output_tokens=Some(65536);cfg.output.max_file_bytes=Some(256*1024);
    let body="quoted \"text\"\t🦀é漢\n\u{0001}\u{0002}".repeat(20000);std::fs::write(root.path().join("source.txt"),&body).unwrap();
    let session=SessionState::new();let args=json!({"path":"source.txt","byte_offset":0,"byte_limit":262144});
    let first=ReadFile.call(args.clone(),&cfg,&session).await;assert!(!first.is_error,"{}",first.joined_text());
    let expected=first.joined_text();let (prefix,_)=expected.rsplit_once("\n\n(showing bytes").unwrap();
    assert!(body.starts_with(prefix));assert!(prefix.len()<262144);assert!(prefix.len()>32768);
    for _ in 0..256{let r=ReadFile.call(args.clone(),&cfg,&session).await;assert!(!r.is_error);assert_eq!(r.joined_text(),expected);std::hint::black_box(r);}
}
