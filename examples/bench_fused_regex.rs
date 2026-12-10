//! Repeated mixed regular-expression batches against a tiny fixture.
use codex_free::{config::default_config, exec_sessions::SessionState, tool::Tool, tools::grep_batch::GrepBatch};
use serde_json::json;
use std::time::Instant;

#[tokio::main(flavor="multi_thread", worker_threads=4)]
async fn main() {
    let root = tempfile::tempdir().unwrap();
    for i in 0..16 {
        std::fs::write(root.path().join(format!("f{i:02}.txt")), format!("Éclair {i:02} 🦀\nordinary line\n")).unwrap();
    }
    let cfg = default_config(root.path().to_path_buf());
    let session = SessionState::new();
    let queries: Vec<_> = (0..16).map(|i| json!({"pattern": format!(r"^\p{{L}}+\s+{i:02}\s+🦀$"), "filesOnly":true})).collect();
    let args = json!({"queries":queries});
    let expected = (0..16).map(|i| format!("--- Query {} ---\nf{i:02}.txt", i+1)).collect::<Vec<_>>().join("\n\n");
    let mut samples = Vec::new();
    for i in 0..101 {
        let start = Instant::now();
        let r = GrepBatch.call(args.clone(), &cfg, &session).await;
        let elapsed = start.elapsed().as_secs_f64()*1000.0;
        assert!(!r.is_error, "{}",r.joined_text());
        assert_eq!(r.joined_text(), expected);
        if i == 0 { println!("cold_ms={elapsed:.3}"); } else { samples.push(elapsed); }
    }
    samples.sort_by(f64::total_cmp);
    println!("warm_median_ms={:.3} p95_ms={:.3}", samples[50], samples[94]);
}
