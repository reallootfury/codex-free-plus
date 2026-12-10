//! Explicitly indexed source refresh benchmark. Fixture preparation is
//! outside the internal timings; CodSpeed exec totals include setup.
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
    let paths: Vec<String> = (0..128).map(|i| format!("f{i:03}.c")).collect();
    let body = "int fixture(int input) { return input + 1; }\n".repeat(512);
    for path in &paths {
        std::fs::write(dir.path().join(path), &body).unwrap();
    }
    let call = |args| async {
        let result = RepositoryIndex.call(args, &cfg, &session).await;
        assert!(!result.is_error, "{}", result.joined_text());
        serde_json::from_str::<Value>(&result.joined_text()).unwrap()
    };
    assert_eq!(
        call(json!({"action":"refresh","paths":paths})).await["changed"],
        128
    );
    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    for i in 0..if check { 1 } else { 15 } {
        let text = format!("#include \"header{i}.h\"\n{body}");
        for path in &paths {
            std::fs::write(dir.path().join(path), &text).unwrap();
        }
        let start = Instant::now();
        let result = call(json!({"action":"refresh_changed"})).await;
        if !check {
            changed.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        assert_eq!(result["changed"], 128);
        assert!(result["next_offset"].is_null());
        let start = Instant::now();
        let result = call(json!({"action":"refresh_changed"})).await;
        if !check {
            unchanged.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        assert_eq!(result["changed"], 0);
        let result =
            call(json!({"action":"dependents","query":format!("header{i}.h"),"limit":1})).await;
        assert_eq!(result["hits"][0]["path"], "f000.c");
    }
    for (name, mut samples) in [
        ("changed_refresh", changed),
        ("unchanged_refresh", unchanged),
    ] {
        if !samples.is_empty() {
            samples.sort_by(f64::total_cmp);
            println!(
                "{name}_ms={:.6} p95_ms={:.6}",
                samples[samples.len() / 2],
                samples[(samples.len() * 95).div_ceil(100) - 1]
            );
        }
    }
    println!("incremental refresh correctness checks passed");
}
