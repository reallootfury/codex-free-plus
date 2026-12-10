use codex_free::{
    config::default_config, exec_sessions::SessionState, tool::Tool, tools::grep::Grep,
};
use serde_json::json;
use std::time::Instant;
#[tokio::main]
async fn main() {
    let root = tempfile::tempdir().unwrap();
    let text = "int sample_function(int argument) { return argument + 1; }\n".repeat(4000);
    for i in 0..128 {
        std::fs::write(root.path().join(format!("file{i:03}.c")), &text).unwrap();
    }
    let cfg = default_config(root.path().to_path_buf());
    let session = SessionState::new();
    let args = json!({"literals":["unlikely_missing_symbol"],"filesOnly":true});
    let mut indexed = args.clone();
    indexed["index_literals"] = json!(true);
    let mut times = Vec::new();
    for _ in 0..8 {
        let start = Instant::now();
        let r = Grep.call(args.clone(), &cfg, &session).await;
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.joined_text(), "No matches found.");
    }
    times.remove(0);
    times.sort_by(f64::total_cmp);
    println!("unindexed median {:.3} ms", times[3]);
    let start = Instant::now();
    let r = Grep.call(indexed.clone(), &cfg, &session).await;
    println!(
        "cold index {:.3} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(r.joined_text(), "No matches found.");
    let mut times = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        let r = Grep.call(indexed.clone(), &cfg, &session).await;
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.joined_text(), "No matches found.");
    }
    times.sort_by(f64::total_cmp);
    println!("warm index median {:.3} ms", times[3]);
    std::fs::write(root.path().join("file001.c"), "unlikely_missing_symbol").unwrap();
    assert!(
        Grep.call(indexed, &cfg, &session)
            .await
            .joined_text()
            .contains("file001.c")
    );
}
