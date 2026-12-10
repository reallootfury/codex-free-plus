use codex_free::{config::default_config, exec_sessions::SessionState, tool::Tool, tools::{list_directory::ListDirectory, tree::Tree}};
use serde_json::json;
use std::time::Instant;
use tempfile::TempDir;
#[tokio::main]
async fn main() {
    let root = TempDir::new().unwrap();
    for i in 0..4000 {
        std::fs::write(root.path().join(format!("file{i:05}.txt")), "text").unwrap();
    }
    let mut cfg = default_config(root.path().to_path_buf());
    cfg.output.max_tool_output_tokens = Some(65536);
    cfg.output.max_entries = Some(1000);
    cfg.output.max_tree_nodes = Some(1000);
    let session = SessionState::new();
    for (name, tool) in [("list_directory", &ListDirectory as &dyn Tool), ("tree", &Tree as &dyn Tool)] {
        let warm = tool.call(json!({}), &cfg, &session).await;
        assert!(!warm.is_error);
        let expected = warm.joined_text();
        let mut times = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            let result = tool.call(json!({}), &cfg, &session).await;
            times.push(start.elapsed().as_secs_f64()*1000.0);
            assert_eq!(result.joined_text(),expected);
        }
        times.sort_by(f64::total_cmp);
        println!("{name}: median {:.3} ms", times[3]);
    }
}
