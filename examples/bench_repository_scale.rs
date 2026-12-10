//! Bounded synthetic repository stress. No real project data is read.
//! Use --check for correctness-only runs and CodSpeed for timings.
use codex_free::{
    config::default_config,
    exec_sessions::SessionState,
    tool::Tool,
    tools::{glob::Glob, grep::Grep},
};
use serde_json::json;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let mut args = std::env::args().skip(1);
    let count: usize = args
        .next()
        .expect("file count (1..1000000)")
        .parse()
        .unwrap();
    assert!((1..=1_000_000).contains(&count));
    let check = args.any(|a| a == "--check");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Keep each directory small. Empty non-source files limit disk use.
    // Every thousandth entry is searchable content.
    for i in 0..count {
        let bucket = root.join(format!("bucket{:05}", i / 1000));
        if i % 1000 == 0 {
            std::fs::create_dir(&bucket).unwrap();
            std::fs::write(bucket.join("source.txt"), "alpha ordinary source\n").unwrap();
        } else {
            std::fs::File::create(bucket.join(format!("asset{i:07}.png"))).unwrap();
        }
    }
    let mut cfg = default_config(root.to_path_buf());
    cfg.output.max_entries = Some(32);
    cfg.performance.literal_index_files = 8192;
    let session = SessionState::new();
    let search = json!({"literals":["unique_scale_marker"],"filesOnly":true,
        "index_literals":true,"cache_inventory":true,"workers":4});
    let glob = json!({"pattern":"**/source.txt"});
    for _ in 0..if check { 1 } else { 3 } {
        let result = Glob.call(glob.clone(), &cfg, &session).await;
        assert!(!result.is_error, "{}", result.joined_text());
        let text = result.joined_text();
        assert!(text.contains("bucket00000/source.txt"), "{text}");
        let sources = count.div_ceil(1000);
        if sources > 32 {
            assert!(
                text.contains(&format!("showing 32 of {sources} matches")),
                "{text}"
            );
        } else {
            assert_eq!(text.lines().count(), sources);
        }
        assert_eq!(
            Grep.call(search.clone(), &cfg, &session)
                .await
                .joined_text(),
            "No matches found."
        );
    }
    std::fs::write(root.join("bucket00000/source.txt"), "unique_scale_marker").unwrap();
    assert_eq!(
        Grep.call(search.clone(), &cfg, &session)
            .await
            .joined_text(),
        "bucket00000/source.txt"
    );
    std::fs::rename(
        root.join("bucket00000/source.txt"),
        root.join("bucket00000/renamed.txt"),
    )
    .unwrap();
    assert_eq!(
        Grep.call(search, &cfg, &session).await.joined_text(),
        "bucket00000/renamed.txt"
    );
    println!(
        "scale correctness passed: {count} files, {} searchable sources",
        count.div_ceil(1000)
    );
}
