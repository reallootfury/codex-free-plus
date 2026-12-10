//! Warm persistent review checks on a disposable Git repository.
use codex_free::{
    config::default_config,
    project_bindings::ConversationIdentity,
    review::{ReviewAvailability, ReviewCheckpointManager, ReviewOwner},
};
use std::process::Command;

#[tokio::main]
async fn main() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let status = Command::new("git").args(["init", "--quiet"]).current_dir(root).status().unwrap();
    assert!(status.success());
    std::fs::write(root.join("source.txt"), "alpha\n").unwrap();
    let cfg = default_config(root.to_path_buf());
    let owner = ReviewOwner::conversation(&ConversationIdentity::from_openai_session("bench-review-refs").unwrap());
    let manager = ReviewCheckpointManager::new();
    assert_eq!(manager.ensure_initialized(&cfg, owner.clone()).await.unwrap(), ReviewAvailability::Ready);
    for _ in 0..if std::env::args().any(|a| a == "--check") { 1 } else { 128 } {
        assert_eq!(manager.ensure_initialized(&cfg, owner.clone()).await.unwrap(), ReviewAvailability::Ready);
    }
    println!("persistent review checks passed");
}
