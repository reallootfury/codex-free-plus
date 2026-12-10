//! Exact files-only matches in a large, minified (single-line) source file.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::grep::Grep};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    let mut body=vec![b'x';16*1024*1024];
    body[65533..65539].copy_from_slice(b"NEEDLE");
    std::fs::write(dir.path().join("minified.txt"),body).unwrap();
    let cfg=default_config(dir.path().to_path_buf());let session=SessionState::new();
    let positive=std::env::args().any(|a|a=="--positive");
    let args=json!({"literals":[if positive{"NEEDLE"}else{"ABSENT_MARKER"}],"filesOnly":true,"workers":1});
    for _ in 0..32 {
        let r=Grep.call(args.clone(),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let output=r.joined_text();
        if positive{assert!(output.contains("minified.txt"),"{output}");}else{assert_eq!(output,"No matches found.");}
        std::hint::black_box(output);
    }
}
