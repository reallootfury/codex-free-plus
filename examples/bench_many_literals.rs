//! Many exact alternatives over a large file, with both early-hit and absent workloads.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::grep::Grep};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();let positive=std::env::args().any(|a|a=="--positive");
    let rendered=std::env::args().any(|a|a=="--rendered");
    let mut body=vec![b'x';16*1024*1024];
    if positive{body[65531..65539].copy_from_slice(b"MARKER31");}
    std::fs::write(dir.path().join("minified.txt"),body).unwrap();
    let cfg=default_config(dir.path().to_path_buf());let session=SessionState::new();
    let literals:Vec<_>=(0..32).map(|i|format!("MARKER{i:02}")).collect();
    let args=json!({"literals":literals,"filesOnly":!rendered,"workers":1});
    for _ in 0..32{let r=Grep.call(args.clone(),&cfg,&session).await;assert!(!r.is_error,"{}",r.joined_text());let text=r.joined_text();if positive{assert!(text.contains("minified.txt"));if rendered{assert!(text.contains("MARKER31"));}}else{assert_eq!(text,"No matches found.");}std::hint::black_box(text);}
}
