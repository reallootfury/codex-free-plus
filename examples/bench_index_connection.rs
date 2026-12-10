//! Measure repeated small indexed queries on an already populated database.
//! Timings are reported under CodSpeed exec; fixture overhead is included.
use codex_free::{
    config::default_config, exec_sessions::SessionState, tool::Tool,
    tools::repository_index::RepositoryIndex,
};
use serde_json::{Value, json};
use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let check = std::env::args().any(|x| x == "--check");
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = default_config(dir.path().to_path_buf());
    cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.performance.repository_index = true;
    std::fs::write(dir.path().join("a.c"), "int unique_fixture_symbol;\n").unwrap();
    let session = SessionState::new();
    let call = |args| async {
        let result = RepositoryIndex.call(args, &cfg, &session).await;
        assert!(!result.is_error, "{}", result.joined_text());
        serde_json::from_str::<Value>(&result.joined_text()).unwrap()
    };
    assert_eq!(
        call(json!({"action":"refresh","paths":["a.c"]})).await["changed"],
        1
    );
    let mut samples = Vec::new();
    for _ in 0..if check { 2 } else { 500 } {
        let start = Instant::now();
        let result = call(json!({"action":"search","query":"unique_fixture_symbol"})).await;
        assert_eq!(result["hits"][0]["path"], "a.c");
        assert_eq!(call(json!({"action":"status"})).await["files"], 1);
        if !check {
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    std::fs::write(dir.path().join("a.c"), "int changed_fixture_symbol;\n").unwrap();
    assert_eq!(
        call(json!({"action":"search","query":"unique_fixture_symbol"})).await["hits"],
        json!([])
    );
    assert_eq!(
        call(json!({"action":"refresh_changed"})).await["changed"],
        1
    );
    assert_eq!(
        call(json!({"action":"search","query":"changed_fixture_symbol"})).await["hits"][0]["path"],
        "a.c"
    );
    if !samples.is_empty() {
        samples.sort_by(f64::total_cmp);
        println!(
            "query_status_pair_median_ms={:.6} p95_ms={:.6}",
            samples[samples.len() / 2],
            samples[(samples.len() * 95).div_ceil(100) - 1]
        );
    }
    println!("index connection checks passed");
}
