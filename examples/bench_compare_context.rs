//! Synthetic file-comparison workload. Measure through CodSpeed exec only.
use codex_free::{
    config::default_config, exec_sessions::SessionState, tool::Tool,
    tools::project_context::CompareFiles,
};
use serde_json::{Value, json};
use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let check = std::env::args().any(|arg| arg == "--check");
    let dir = tempfile::tempdir().unwrap();
    let cfg = default_config(dir.path().to_path_buf());
    let session = SessionState::new();
    let len = 4 * 1024 * 1024;
    let mut original = vec![b'x'; len];
    for pos in (79..len).step_by(80) {
        original[pos] = b'\n';
    }
    std::fs::write(dir.path().join("original.txt"), &original).unwrap();
    std::fs::write(dir.path().join("equal.txt"), &original).unwrap();
    original[len / 2] = b'Z';
    std::fs::write(dir.path().join("changed.txt"), &original).unwrap();
    for (name, equal) in [("equal.txt", true), ("changed.txt", false)] {
        let mut samples = Vec::new();
        for _ in 0..if check { 1 } else { 60 } {
            let start = Instant::now();
            let result = CompareFiles
                .call(json!({"left":"original.txt","right":name}), &cfg, &session)
                .await;
            if !check {
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            assert!(!result.is_error, "{}", result.joined_text());
            let v: Value = serde_json::from_str(&result.joined_text()).unwrap();
            assert_eq!(v["equal"], equal);
            assert_eq!(v["common_prefix_bytes"], if equal { len } else { len / 2 });
            assert_eq!(
                v["common_suffix_bytes"],
                if equal { 0 } else { len / 2 - 1 }
            );
            if equal {
                assert_eq!(v["left_sha256"], v["right_sha256"]);
            } else {
                assert_ne!(v["left_sha256"], v["right_sha256"]);
                assert_eq!(v["right_change"]["text_preview"], "Z");
            }
        }
        if !samples.is_empty() {
            samples.sort_by(f64::total_cmp);
            println!(
                "{name} median_ms={:.6} p95_ms={:.6}",
                samples[samples.len() / 2],
                samples[(samples.len() * 95).div_ceil(100) - 1]
            );
        }
    }
    println!("comparison checks passed");
}
