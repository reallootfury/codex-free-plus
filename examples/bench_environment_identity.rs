//! Repeated environment descriptions: stable schema identity, changing workspace.
use codex_free::{config::default_config, environment::describe_environment};
use std::{hint::black_box, time::Instant};

fn main() {
    let root = tempfile::tempdir().unwrap();
    let mut cfg = default_config(root.path().to_path_buf());
    let initial = describe_environment(&cfg);
    let mut samples = Vec::new();
    for _ in 0..512 {
        let start = Instant::now();
        let info = describe_environment(&cfg);
        samples.push(start.elapsed().as_secs_f64()*1000.0);
        assert_eq!(info.native_schema_sha256, initial.native_schema_sha256);
        black_box(info);
    }
    cfg.performance.read_jobs = 3;
    assert_ne!(describe_environment(&cfg).native_schema_sha256, initial.native_schema_sha256);
    samples.sort_by(f64::total_cmp);
    println!("warm_median_ms={:.6} p95_ms={:.6}",samples[256],samples[486]);
}
