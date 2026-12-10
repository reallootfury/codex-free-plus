//! A hot source subtree repeatedly inspected between unrelated wide scans.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::grep::Grep};
use serde_json::json;
#[tokio::main]
async fn main() {
    let dir = tempfile::tempdir().unwrap();
    let body = "int ordinary_function(int a){return a+1;}\n".repeat(2048);
    for (folder,count) in [("hot",48),("scan",256)] {
        std::fs::create_dir(dir.path().join(folder)).unwrap();
        for i in 0..count {std::fs::write(dir.path().join(folder).join(format!("f{i:04}.c")),&body).unwrap();}
    }
    let mut cfg=default_config(dir.path().to_path_buf());
    cfg.performance.literal_index_files=128;
    let session=SessionState::new();
    let query=|path:&str|json!({"path":path,"literals":["ABSENT_FUNCTION_ABC"],"index_literals":true,"filesOnly":true,"workers":1});
    for _ in 0..2 {assert_eq!(Grep.call(query("hot"),&cfg,&session).await.joined_text(),"No matches found.");}
    let mut times=Vec::new();
    for _ in 0..8 {
        assert_eq!(Grep.call(query("scan"),&cfg,&session).await.joined_text(),"No matches found.");
        let start=std::time::Instant::now();
        assert_eq!(Grep.call(query("hot"),&cfg,&session).await.joined_text(),"No matches found.");
        times.push(start.elapsed().as_secs_f64()*1000.);
    }
    times.sort_by(f64::total_cmp);
    println!("hot after scan median_ms={:.4} max_ms={:.4}",times[4],times[7]);
    std::fs::write(dir.path().join("hot/f0000.c"),"ABSENT_FUNCTION_ABC").unwrap();
    assert_eq!(Grep.call(query("hot"),&cfg,&session).await.joined_text(),"hot/f0000.c");
}
