//! Large structured responses; run timing through CodSpeed exec.
use codex_free::{output_budget::enforce_tool_result_budget, types::ToolResult};
use serde_json::json;
use std::{hint::black_box, time::Instant};

fn main() {
    let check = std::env::args().any(|x| x == "--check");
    let body = "fn sample() { \"quoted\"; }\n\t// é 中 🦀\n".repeat(256);
    let value = json!({"hits": (0..20).map(|i| json!({
        "path":format!("src/f{i}.rs"),"line":i,"snippet":body,
        "extra": [true,false,null,-12,1.25]
    })).collect::<Vec<_>>()});
    let ceiling = (serde_json::to_vec(&value).unwrap().len() as u64).div_ceil(4);
    let mut samples = Vec::new();
    for _ in 0..if check { 2 } else { 700 } {
        let mut result = ToolResult::default().with_structured(value.clone());
        let start = Instant::now();
        let outcome = enforce_tool_result_budget(&mut result, ceiling);
        if !check {
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        assert!(!outcome.structured_content_truncated);
        black_box(result);
    }
    let mut result = ToolResult::default().with_structured(value);
    assert!(enforce_tool_result_budget(&mut result, ceiling - 1).structured_content_truncated);
    assert!(result.is_error && result.structured_content.is_none());
    if !samples.is_empty() {
        samples.sort_by(f64::total_cmp);
        println!(
            "structured_budget_median_ms={:.6} p95_ms={:.6}",
            samples[samples.len() / 2],
            samples[(samples.len() * 95).div_ceil(100) - 1]
        );
    }
    println!("structured budget checks passed");
}
