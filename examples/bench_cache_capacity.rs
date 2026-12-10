use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::grep::Grep};
use serde_json::json;
use std::time::Instant;
#[tokio::main]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    let body="int ordinary(int a){return a+1;}\n".repeat(256);
    for i in 0..4096 {std::fs::write(dir.path().join(format!("f{i:04}.c")),&body).unwrap();}
    let mut cfg=default_config(dir.path().to_path_buf());
    cfg.performance.literal_index_files=4096;
    let session=SessionState::new();
    let args=json!({"literals":["ABSENT_FUNCTION_ABC"],"index_literals":true,"filesOnly":true});
    let control=Grep.call(json!({"literals":["ordinary"],"maxResults":1}),&cfg,&session).await;
    assert!(control.joined_text().contains("ordinary"));
    let start=Instant::now();
    assert_eq!(Grep.call(args.clone(),&cfg,&session).await.joined_text(),"No matches found.");
    println!("cold_ms={:.4}",start.elapsed().as_secs_f64()*1000.);
    let mut times=Vec::new();
    for _ in 0..15 {
        let start=Instant::now();
        assert_eq!(Grep.call(args.clone(),&cfg,&session).await.joined_text(),"No matches found.");
        times.push(start.elapsed().as_secs_f64()*1000.);
    }
    times.sort_by(f64::total_cmp);
    println!("warm_ms={:.4} min={:.4} max={:.4}",times[7],times[0],times[14]);
    std::fs::write(dir.path().join("f0000.c"),"ABSENT_FUNCTION_ABC").unwrap();
    assert!(Grep.call(args,&cfg,&session).await.joined_text().contains("f0000.c"));
}
