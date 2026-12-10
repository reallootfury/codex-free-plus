//! Controlled comparison of opt-in SQLite mapped vs buffered page reads.
use codex_free::{
    config::default_config, exec_sessions::SessionState, tool::Tool,
    tools::repository_index::RepositoryIndex,
};
use serde_json::{Value, json};
use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mapped = std::env::args().any(|arg| arg == "--mapped");
    let check = std::env::args().any(|arg| arg == "--check");
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = default_config(dir.path().to_path_buf());
    cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.performance.repository_index = true;
    cfg.performance.repository_index_mmap_mib = if mapped { 32 } else { 0 };
    let session = SessionState::new();
    let body = "int ordinary_function(int a) { return a + 1; }\n".repeat(768);
    let paths: Vec<_> = (0..192)
        .map(|i| {
            let name = format!("file{i:03}.c");
            std::fs::write(
                dir.path().join(&name),
                format!("{body}\nint unique{i:03};\n"),
            )
            .unwrap();
            name
        })
        .collect();
    let call = |args| async {
        let r = RepositoryIndex.call(args, &cfg, &session).await;
        assert!(!r.is_error, "{}", r.joined_text());
        serde_json::from_str::<Value>(&r.joined_text()).unwrap()
    };
    for batch in paths.chunks(96) {
        assert_eq!(
            call(json!({"action":"refresh","paths":batch})).await["changed"],
            batch.len()
        );
    }
    let status = call(json!({"action":"status"})).await;
    let bytes = status["mmap_bytes"].as_u64().unwrap();
    assert!(if mapped {
        bytes > 0 && bytes <= 32 * 1024 * 1024
    } else {
        bytes == 0
    });
    let mut samples = Vec::new();
    for i in 0..if check { 4 } else { 768 } {
        let n = (i * 67) % paths.len();
        let start = Instant::now();
        let r = call(json!({"action":"search","query":format!("unique{n:03}"),"limit":1})).await;
        assert_eq!(r["hits"][0]["path"], paths[n]);
        if !check {
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    if !samples.is_empty() {
        samples.sort_by(f64::total_cmp);
        println!(
            "mmap_bytes={bytes} query_median_ms={:.6} p95_ms={:.6}",
            samples[samples.len() / 2],
            samples[(samples.len() * 95).div_ceil(100) - 1]
        );
    }
    println!("mapped index correctness checks passed");
}
