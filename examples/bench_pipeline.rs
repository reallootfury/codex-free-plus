use codex_free::{config::default_config, ignore_rules::build_ignore, output_budget::{fill_text_mirror_with_budget,enforce_tool_result_budget}, types::ToolResult};
use std::{hint::black_box,time::Instant};
use tempfile::TempDir;
fn bench(name: &str, mut task: impl FnMut()) {
    task();
    if std::env::args().any(|arg| arg == "--train") {
        for _ in 0..700 { task(); }
        return;
    }
    let mut times = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        for _ in 0..100 { task(); }
        times.push(start.elapsed().as_secs_f64()*10.0);
    }
    times.sort_by(f64::total_cmp);
    println!("{name}: median {:.4} ms/call",times[3]);
}
fn main() {
    let root = TempDir::new().unwrap();
    let mut cfg = default_config(root.path().to_path_buf());
    cfg.ignore.use_gitignore = Some(false);
    cfg.ignore.custom_patterns = Some((0..50).map(|i|format!("**/generated{i}/")).collect());
    bench("ignore_matcher", || { let matcher=build_ignore(&cfg); assert!(matcher.is_ignored(&root.path().join("generated25"),true)); black_box(matcher); });
    let payload="source text with tabs\t and unicode é\n".repeat(5000);
    bench("mirror_and_enforce", || { let mut result=ToolResult::text(payload.clone()); assert!(!fill_text_mirror_with_budget(&mut result,65536)); enforce_tool_result_budget(&mut result,65536); black_box(result); });
}
