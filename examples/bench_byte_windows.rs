//! Exact byte-window rendering with valid and lossy UTF-8.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::read_file::ReadFile};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    let content="fn sample() { \"quoted\"; }\n\t// é 中 🦀\n".repeat(8192);
    std::fs::write(dir.path().join("a.txt"),&content).unwrap();
    let mut cfg=default_config(dir.path().to_path_buf());
    cfg.output.max_tool_output_tokens=Some(65536);
    cfg.output.max_file_bytes=Some(256*1024);
    let session=SessionState::new();
    let mut samples=Vec::new();
    let native=std::env::args().any(|a|a=="--native");
    for _ in 0..128 {
        let start=std::time::Instant::now();
        let r=ReadFile.call(json!({"path":"a.txt","byte_offset":0,"byte_limit":131072,"native_async":native}),&cfg,&session).await;
        samples.push(start.elapsed().as_secs_f64()*1000.);
        assert!(!r.is_error,"{}",r.joined_text());
        let mut end=131072;
        while !content.is_char_boundary(end){end-=1;}
        assert!(r.joined_text().starts_with(&content[..end]));
        assert!(r.joined_text().contains(&format!("next byte_offset={end}")));
    }
    samples.sort_by(f64::total_cmp);
    println!("byte page median_ms={:.5} p95_ms={:.5}",samples[64],samples[121]);
}
