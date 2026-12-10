//! Exercise one resident process across repeated concurrent indexed searches.
//! This is a direct tool harness (not an HTTP/MCP transport benchmark).
use codex_free::{
    config::default_config, exec_sessions::SessionState, tool::Tool, tools::grep::Grep,
};
use serde_json::json;
use std::sync::Arc;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let check = std::env::args().any(|a| a == "--check");
    let rounds = if check { 4 } else { 1024 };
    let root = tempfile::tempdir().unwrap();
    for i in 0..16 {
        std::fs::write(root.path().join(format!("source{i:02}.txt")),
            format!("MARKER_{i:02}_present\nordinary fixture content\n")).unwrap();
    }
    let cfg = Arc::new(default_config(root.path().to_path_buf()));
    let mut jobs = tokio::task::JoinSet::new();
    for i in 0..16 {
        let cfg = Arc::clone(&cfg);
        jobs.spawn(async move {
            let session = SessionState::new();
            let positive = json!({"literals":[format!("MARKER_{i:02}_present")],
                "index_literals":true,"cache_inventory":true,"filesOnly":true,"workers":1});
            let negative = json!({"literals":["UNIQUE_ABSENT_LITERAL"],
                "index_literals":true,"cache_inventory":true,"filesOnly":true,"workers":1});
            let expected = format!("source{i:02}.txt");
            for r in 0..rounds {
                let (args, want) = if r % 2 == 0 {
                    (&positive, expected.as_str())
                } else {
                    (&negative, "No matches found.")
                };
                let result = Grep.call(args.clone(), &cfg, &session).await;
                assert!(!result.is_error);
                assert_eq!(result.joined_text(), want);
            }
        });
    }
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        while let Some(result) = jobs.join_next().await {
            result.unwrap();
        }
    }).await.expect("resident search soak timed out");
    let (waiting, _, _, _, available) = cfg.scan_scheduler.queue_snapshot();
    assert_eq!(waiting, 0);
    assert_eq!(available, cfg.scan_scheduler.slots());
    std::fs::write(root.path().join("source00.txt"), "MARKER_99_present\nordinary fixture content\n").unwrap();
    let session = SessionState::new();
    let query = |marker:&str| json!({"literals":[marker],"index_literals":true,
        "cache_inventory":true,"filesOnly":true,"workers":1});
    assert_eq!(Grep.call(query("MARKER_00_present"), &cfg, &session).await.joined_text(), "No matches found.");
    assert_eq!(Grep.call(query("MARKER_99_present"), &cfg, &session).await.joined_text(), "source00.txt");
    std::fs::rename(root.path().join("source00.txt"), root.path().join("renamed.txt")).unwrap();
    assert_eq!(Grep.call(query("MARKER_99_present"), &cfg, &session).await.joined_text(), "renamed.txt");
    println!("resident correctness passed: {} searches, all {} permits restored, edit and rename observed",
        rounds * 16, cfg.scan_scheduler.slots());
}
