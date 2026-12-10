//! Measure cold and warm explicit snapshot synchronization, excluding setup.
use codex_free::{config::default_config, exec_sessions::SessionState, tool::Tool, tools::project_context::ProjectContext};
use serde_json::{Value, json};
use std::time::Instant;

#[tokio::main]
async fn main() {
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    for _ in 0..12 {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut cfg = default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(state.path().to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        let files: Vec<_> = (0..16).map(|i| {
            let path = format!("{i}.txt");
            std::fs::write(dir.path().join(&path), vec![b'a'+i; 16384]).unwrap();
            json!({"path":path})
        }).collect();
        let session = SessionState::new();
        let start = Instant::now();
        let r = ProjectContext.call(json!({"files":files,"sync_delta":true,"preview_bytes":0}), &cfg, &session).await;
        cold.push(start.elapsed().as_secs_f64()*1000.0);
        assert!(!r.is_error, "{}", r.joined_text());
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        let known: Vec<_> = v["files"].as_array().unwrap().iter().map(|f| {
            assert_eq!(f["snapshot_stored"], true);
            json!({"path":f["path"],"known_sha256":f["sha256"]})
        }).collect();
        for _ in 0..8 {
            let start = Instant::now();
            let r = ProjectContext.call(json!({"files":known,"sync_delta":true,"preview_bytes":0}), &cfg, &session).await;
            warm.push(start.elapsed().as_secs_f64()*1000.0);
            assert!(!r.is_error, "{}", r.joined_text());
            let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
            assert!(v["files"].as_array().unwrap().iter().all(|f| f["snapshot_stored"] == true && f["unchanged"] == true));
        }
    }
    for (name, samples) in [("cold", &mut cold), ("warm", &mut warm)] {
        samples.sort_by(f64::total_cmp);
        println!("{name}: median={:.3} ms p95={:.3} ms n={}", samples[samples.len()/2], samples[(samples.len()*95).div_ceil(100)-1], samples.len());
    }
}
