//! Cold trigram construction on several maximum-size source files.
use codex_free::{config::default_config, exec_sessions::SessionState, tool::Tool, tools::grep::Grep};
use serde_json::json;
use std::io::Write;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let root = tempfile::tempdir().unwrap();
    let unique=std::env::args().any(|a|a=="--unique");
    let source=std::env::args().any(|a|a=="--source");
    let mut chunk = [b'x'; 64 * 1024];
    if source {
        let line=b"int fixture(int input) { return input + 1; }\n";
        for (i,b) in chunk.iter_mut().enumerate(){*b=line[i%line.len()];}
    }
    let mut seed=1u64;
    for i in 0..8 {
        let mut f = std::fs::File::create(root.path().join(format!("source{i}.txt"))).unwrap();
        for _ in 0..64 {
            if unique {
                for b in &mut chunk {seed=seed.wrapping_mul(6364136223846793005).wrapping_add(1);*b=b'a'+((seed>>32)%26) as u8;}
            }
            f.write_all(&chunk).unwrap();
        }
    }
    let mut cfg = default_config(root.path().to_path_buf());
    cfg.performance.literal_index_file_bytes = 4 * 1024 * 1024;
    let session = SessionState::new();
    let args = json!({"literals":["NEEDLE"],"index_literals":true,"filesOnly":true,"workers":4,"cache_inventory":true});
    assert_eq!(Grep.call(args.clone(), &cfg, &session).await.joined_text(), "No matches found.");
    assert_eq!(Grep.call(args.clone(), &cfg, &session).await.joined_text(), "No matches found.");
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::OpenOptions::new().write(true).open(root.path().join("source0.txt")).unwrap();
    file.seek(SeekFrom::Start(65534)).unwrap();
    file.write_all(b"NEEDLE").unwrap();
    drop(file);
    assert_eq!(Grep.call(args, &cfg, &session).await.joined_text(), "source0.txt");
    println!("cold streaming index checks passed");
}
