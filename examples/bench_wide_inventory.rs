//! Synthetic large-project scenarios. Run timings via the CodSpeed harness.
use codex_free::{
    config::default_config, exec_sessions::SessionState, ignore_rules::build_ignore,
    tool::Tool, tools::grep::Grep,
};
use serde_json::json;
use std::{hint::black_box, time::Instant};

fn report(mut samples: Vec<f64>) {
    if samples.is_empty() { return; }
    samples.sort_by(f64::total_cmp);
    let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100).saturating_sub(1)];
    println!("samples={} p50_ms={:.6} p95_ms={:.6} p99_ms={:.6}",
        samples.len(), percentile(50), percentile(95), percentile(99));
}

#[tokio::main]
async fn main() {
    let mode = std::env::args().nth(1).expect("mode: serial, pool, inventory, indexed, ignore");
    let check = std::env::args().any(|arg| arg == "--check");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut cfg = default_config(root.to_path_buf());
    cfg.performance.literal_index_files = 8192;
    let rules = (0..256).map(|i| format!("**/generated{i}/\n")).collect::<String>();
    std::fs::write(root.join(".gitignore"), rules).unwrap();
    let mut samples = Vec::new();
    if mode == "ignore" {
        let target = root.join("generated127");
        assert!(build_ignore(&cfg).is_ignored(&target, true));
        for _ in 0..if check { 1 } else { 101 } {
            let start = Instant::now();
            let matcher = black_box(build_ignore(&cfg));
            assert!(matcher.is_ignored(&target, true));
            if !check { samples.push(start.elapsed().as_secs_f64() * 1000.0); }
        }
        std::fs::write(root.join(".gitignore"), "different\n").unwrap();
        assert!(!build_ignore(&cfg).is_ignored(&target, true));
    } else {
        assert!(matches!(mode.as_str(), "serial" | "pool" | "inventory" | "indexed"));
        let src = root.join("src");
        std::fs::create_dir(&src).unwrap();
        let body = "int ordinary_function(int a) { return a + 1; }\n".repeat(128);
        for i in 0..4096 {
            std::fs::write(src.join(format!("f{i:04}.c")), &body).unwrap();
        }
        let session = SessionState::new();
        let args = json!({
            "path": "src", "literals": ["UNIQUE_ABSENT_ABC"], "filesOnly": true,
            "workers": if mode == "serial" { 1 } else { 4 },
            "cache_inventory": mode == "inventory" || mode == "indexed",
            "index_literals": mode == "indexed"
        });
        let expected = "No matches found.";
        let first = Grep.call(args.clone(), &cfg, &session).await;
        assert!(!first.is_error && first.joined_text() == expected);
        for _ in 0..if check { 1 } else { 31 } {
            let start = Instant::now();
            let result = Grep.call(args.clone(), &cfg, &session).await;
            if !check { samples.push(start.elapsed().as_secs_f64() * 1000.0); }
            assert!(!result.is_error && result.joined_text() == expected);
        }
        std::fs::write(src.join("f0000.c"), "UNIQUE_ABSENT_ABC").unwrap();
        assert_eq!(Grep.call(args.clone(), &cfg, &session).await.joined_text(), "src/f0000.c");
        std::fs::rename(src.join("f0000.c"), src.join("renamed.c")).unwrap();
        assert_eq!(Grep.call(args, &cfg, &session).await.joined_text(), "src/renamed.c");
    }
    report(samples);
    println!("{mode}: correctness checks passed");
}
