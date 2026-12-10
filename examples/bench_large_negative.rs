use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::grep::Grep};
use serde_json::json;
use std::{hint::black_box,time::Instant};

#[tokio::main]
async fn main() {
    let root=tempfile::TempDir::new().unwrap();
    let path=root.path().join("sample.log");
    let data="ordinary source or log line 1234567890\n".repeat(1_000_000);
    std::fs::write(&path,&data).unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.performance.literal_index_file_bytes=1024*1024;
    let session=SessionState::new();
    println!("fixture: {} bytes",data.len());
    let control=Grep.call(json!({"literals":["ordinary"],"maxResults":1}),&cfg,&session).await;
    assert!(control.joined_text().contains("sample.log:1:"));
    for (mode,args) in [
        ("reference_line_scanner",json!({"pattern":"(?:NOT_PRESENT_123456)"})),
        ("streaming_literal",json!({"literals":["NOT_PRESENT_123456"]})),
        ("warm_large_negative_memo",json!({"literals":["NOT_PRESENT_123456"],"index_literals":true})),
    ] {
        let start=Instant::now();
        let first=Grep.call(args.clone(),&cfg,&session).await;
        assert_eq!(first.joined_text(),"No matches found.");
        println!("{mode} first_ms={:.5}",start.elapsed().as_secs_f64()*1000.);
        let mut times=Vec::new();
        for _ in 0..31 {
            let start=Instant::now();
            let result=Grep.call(args.clone(),&cfg,&session).await;
            times.push(start.elapsed().as_secs_f64()*1000.);
            assert_eq!(result.joined_text(),"No matches found.");
            black_box(result);
        }
        times.sort_by(f64::total_cmp);
        println!("{mode} median_ms={:.5} min={:.5} max={:.5}",times[15],times[0],times[30]);
    }
    // Exact-size rewrite must invalidate the memo, not conceal the new hit.
    let mut data=data.into_bytes();
    data[65530..65548].copy_from_slice(b"NOT_PRESENT_123456");
    std::fs::write(&path,&data).unwrap();
    let result=Grep.call(json!({"literals":["NOT_PRESENT_123456"],"index_literals":true}),&cfg,&session).await;
    assert!(result.joined_text().contains("NOT_PRESENT_123456"));
    println!("same-size change verified");
}
