//! Dense C/C++ include graph refresh fixture. CodSpeed measures the complete
//! command, including fixture setup. Internal timings exclude file creation.
use codex_free::{
    config::default_config, exec_sessions::SessionState, tool::Tool,
    tools::repository_index::RepositoryIndex,
};
use serde_json::{Value, json};
use std::time::Instant;

#[tokio::main]
async fn main() {
    let check = std::env::args().any(|arg| arg == "--check");
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = default_config(dir.path().to_path_buf());
    cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.performance.repository_index = true;
    let session = SessionState::new();
    let paths: Vec<String> = (0..32).map(|i| format!("file{i:02}.c")).collect();
    let body: String = (0..512)
        .map(|i| format!("#include \"header{i:03}.h\"\n"))
        .collect();
    let call = |args| async {
        let result = RepositoryIndex.call(args, &cfg, &session).await;
        assert!(!result.is_error, "{}", result.joined_text());
        serde_json::from_str::<Value>(&result.joined_text()).unwrap()
    };
    let mut samples = Vec::new();
    for i in 0..if check { 2 } else { 8 } {
        let text = format!("{body}// revision {i}\n");
        for path in &paths {
            std::fs::write(dir.path().join(path), &text).unwrap();
        }
        let start = Instant::now();
        let result = call(json!({"action":"refresh","paths":paths})).await;
        if !check {
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        assert_eq!(result["changed"], 32);
        assert_eq!(result["indexed_files"], 32);
        assert_eq!(result["errors"], json!([]));
        let result = call(json!({"action":"dependents","query":"header511.h","limit":32})).await;
        let hits = result["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 32);
        for (hit, path) in hits.iter().zip(&paths) {
            assert_eq!(hit["path"], path.as_str());
            assert_eq!(hit["line"], 512);
        }
    }
    if !samples.is_empty() {
        samples.sort_by(f64::total_cmp);
        println!(
            "dense_refresh_ms={:.6} p95_ms={:.6}",
            samples[samples.len() / 2],
            samples[(samples.len() * 95).div_ceil(100) - 1]
        );
    }
    println!("dense dependency correctness checks passed");
}
