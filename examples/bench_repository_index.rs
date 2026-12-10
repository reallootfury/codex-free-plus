//! Reproducible comparison on a generated native-source fixture.
use codex_free::{
    config::default_config,
    exec_sessions::SessionState,
    tool::Tool,
    tools::{grep::Grep, repository_index::RepositoryIndex},
    types::AppConfig,
};
use serde_json::{Value, json};
use std::time::Instant;
async fn measure(tool: &dyn Tool, args: Value, cfg: &AppConfig, session: &SessionState) -> f64 {
    let first = tool.call(args.clone(), cfg, session).await;
    assert!(!first.is_error, "{}", first.joined_text());
    let expected = first.joined_text();
    assert!(expected.contains("f127.c"), "{expected}");
    let mut times = Vec::new();
    for _ in 0..9 {
        let start = Instant::now();
        let r = tool.call(args.clone(), cfg, session).await;
        times.push(start.elapsed().as_secs_f64() * 1000.);
        assert!(
            !r.is_error && r.joined_text() == expected,
            "{}",
            r.joined_text()
        );
    }
    times.sort_by(f64::total_cmp);
    times[4]
}
#[tokio::main]
async fn main() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let mut cfg = default_config(dir.path().to_path_buf());
    cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.performance.repository_index = true;
    cfg.performance.repository_index_mib = 128;
    cfg.ignore.use_gitignore = Some(false);
    let mut paths = Vec::new();
    for i in 0..256 {
        let path = format!("src/f{i:03}.c");
        let mut text = "int fixture_function(int input) { return input + 1; }\n".repeat(1000);
        if i == 127 {
            text.push_str("int needle_symbol_unique;\n")
        }
        std::fs::write(dir.path().join(&path), text).unwrap();
        paths.push(path);
    }
    let session = SessionState::new();
    let start = Instant::now();
    for batch in paths.chunks(128) {
        let r = RepositoryIndex
            .call(json!({"action":"refresh","paths":batch}), &cfg, &session)
            .await;
        assert!(!r.is_error, "{}", r.joined_text());
        let value: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(value["changed"], batch.len());
    }
    println!("cold_index_ms={:.3}", start.elapsed().as_secs_f64() * 1000.);
    let r = RepositoryIndex
        .call(json!({"action":"status"}), &cfg, &session)
        .await;
    println!("index_status={}", r.joined_text());
    let args = json!({"path":"src","literals":["needle_symbol_unique"],"filesOnly":true});
    let serial = measure(&Grep, args.clone(), &cfg, &session).await;
    let mut warm = args;
    warm["index_literals"] = json!(true);
    let literal = measure(&Grep, warm, &cfg, &session).await;
    let fts = measure(
        &RepositoryIndex,
        json!({"action":"search","query":"needle_symbol_unique"}),
        &cfg,
        &session,
    )
    .await;
    println!("grep_serial_ms={serial:.3} warm_literal_ms={literal:.3} sqlite_fts_ms={fts:.3}");
    println!(
        "All queries returned the same expected fixture file; FTS is token based, grep literal based."
    );
}
