use codex_free::{
    config::default_config, exec_sessions::SessionState, tool::Tool, tools::grep::Grep,
};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Instant};
async fn bench(
    name: &str,
    args: Value,
    cfg: &codex_free::types::AppConfig,
    session: &SessionState,
) -> String {
    let warm = Grep.call(args.clone(), cfg, session).await;
    assert!(!warm.is_error, "{}", warm.joined_text());
    let expected = warm.joined_text();
    let mut times = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        let r = Grep.call(args.clone(), cfg, session).await;
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.joined_text(), expected);
    }
    times.sort_by(f64::total_cmp);
    println!("{name}: median {:.3} ms", times[3]);
    expected
}
#[tokio::main]
async fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut cfg = default_config(root);
    cfg.output.max_tool_output_tokens = Some(65536);
    cfg.ignore.custom_patterns = Some(vec!["**/*.pre-*.bak".into()]);
    let session = SessionState::new();
    let args = json!({"path":"src","literals":["__codex_free_nonexistent_benchmark_72b1__"],"filesOnly":true});
    let baseline = bench("actual_src_unindexed", args.clone(), &cfg, &session).await;
    let mut index = args;
    index["index_literals"] = json!(true);
    let start = Instant::now();
    let result = Grep.call(index.clone(), &cfg, &session).await;
    println!(
        "actual_src_cold_index: {:.3} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(result.joined_text(), baseline);
    assert_eq!(
        bench("actual_src_warm_index", index, &cfg, &session).await,
        baseline
    );
    let args = json!({"path":"src","pattern":"async fn","context":1,"maxResults":500});
    let expected = bench("actual_src_serial", args.clone(), &cfg, &session).await;
    let mut parallel = args;
    parallel["workers"] = json!(8);
    assert_eq!(
        bench("actual_src_prefilter", parallel.clone(), &cfg, &session).await,
        expected
    );
    parallel["parallel_render"] = json!(true);
    assert_eq!(
        bench("actual_src_parallel_render", parallel, &cfg, &session).await,
        expected
    );
}
