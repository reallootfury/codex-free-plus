use codex_free::{config::default_config, exec_sessions::SessionState, tool::Tool, tools::{grep::Grep, grep_batch::GrepBatch, read_file::ReadFile}};
use serde_json::json;
use std::{hint::black_box, time::Instant};
use tempfile::TempDir;

#[tokio::main]
async fn main() {
    let root = TempDir::new().unwrap();
    let mut data = String::from("NEEDLE first match\n");
    data.push_str(&"ordinary source or log line 1234567890\n".repeat(1_000_000));
    std::fs::write(root.path().join("sample.log"), &data).unwrap();
    println!("fixture: {} bytes", data.len());
    drop(data);
    let mut cfg = default_config(root.path().to_path_buf());
    cfg.output.max_tool_output_tokens = Some(65_536);
    cfg.output.max_file_lines = Some(20_000);
    cfg.output.max_file_bytes = Some(4 * 1024 * 1024);
    let session = SessionState::new();
    // Force cache invalidation outside each timed read; filesystem pages
    // remain warm. This measures the first index build rather than disk I/O.
    let mut cold = Vec::new();
    for i in 0..8 {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new().write(true).open(root.path().join("sample.log")).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(if i % 2 == 0 { b"n" } else { b"N" }).unwrap();
        drop(file);
        let start = Instant::now();
        let result = ReadFile.call(json!({"path":"sample.log","offset":500000,"limit":50}), &cfg, &session).await;
        cold.push(start.elapsed().as_secs_f64()*1000.0);
        assert!(!result.is_error);
        assert!(result.joined_text().contains("of 1000002"));
    }
    cold.remove(0);
    cold.sort_by(f64::total_cmp);
    println!("cold_index: median {:.3} ms, range {:.3}..{:.3} ms", cold[3], cold[0], cold[6]);
    for (name, tool, args) in [
        ("read_first_50", &ReadFile as &dyn Tool, json!({"path":"sample.log","limit":50})),
        ("read_10000", &ReadFile as &dyn Tool, json!({"path":"sample.log","limit":10000})),
        ("grep_first", &Grep as &dyn Tool, json!({"pattern":"NEEDLE","maxResults":1,"filesOnly":true})),
        ("grep_100", &Grep as &dyn Tool, json!({"pattern":"ordinary","maxResults":100})),
        ("grep_context_100", &Grep as &dyn Tool, json!({"pattern":"ordinary","maxResults":100,"context":3})),
        ("read_fast_50", &ReadFile as &dyn Tool, json!({"path":"sample.log","limit":50,"count_total":false})),
        ("read_fast_middle", &ReadFile as &dyn Tool, json!({"path":"sample.log","offset":500000,"limit":50,"count_total":false})),
        ("read_exact_middle", &ReadFile as &dyn Tool, json!({"path":"sample.log","offset":500000,"limit":50})),
        ("read_exact_end", &ReadFile as &dyn Tool, json!({"path":"sample.log","offset":990000,"limit":50})),
        ("grep_absent", &Grep as &dyn Tool, json!({"pattern":"NOT_PRESENT_123456","maxResults":10})),
        ("grep_compiled", &Grep as &dyn Tool, json!({"pattern":"(?:NEEDLE|\\p{Greek}{2,8}|\\p{Cyrillic}{2,8})","filesOnly":true,"maxResults":1})),
    ] {
        let warm = tool.call(args.clone(), &cfg, &session).await;
        assert!(!warm.is_error);
        let expected = warm.joined_text();
        let mut times = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            let result = tool.call(args.clone(), &cfg, &session).await;
            times.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(result.joined_text(), expected);
            black_box(result);
        }
        times.sort_by(f64::total_cmp);
        println!("{name}: median {:.3} ms, range {:.3}..{:.3} ms", times[3], times[0], times[6]);
    }
    let repo = root.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let body = "ordinary source or log line 1234567890\n".repeat(7000);
    for i in 0..128 {
        std::fs::write(repo.join(format!("file{i:03}.txt")), &body).unwrap();
    }
    let mut serial = Vec::new();
    let mut parallel = Vec::new();
    let mut separate = Vec::new();
    let mut batch = Vec::new();
    let mut independent_batch = Vec::new();
    let mut indexed = Vec::new();
    let literals = ["NOT_PRESENT_A", "NOT_PRESENT_B", "NOT_PRESENT_C", "NOT_PRESENT_D"];
    for _ in 0..8 {
        for (workers, times) in [(1, &mut serial), (8, &mut parallel)] {
            let start = Instant::now();
            let result = Grep.call(json!({"pattern":"NOT_PRESENT_A","path":"repo","filesOnly":true,"workers":workers}), &cfg, &session).await;
            times.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(result.joined_text(), "No matches found.");
        }
        let start = Instant::now();
        for literal in literals {
            let result = Grep.call(json!({"pattern":literal,"path":"repo","filesOnly":true}), &cfg, &session).await;
            assert_eq!(result.joined_text(), "No matches found.");
        }
        separate.push(start.elapsed().as_secs_f64() * 1000.0);
        let start = Instant::now();
        let result = Grep.call(json!({"literals":literals,"path":"repo","filesOnly":true}), &cfg, &session).await;
        batch.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(result.joined_text(), "No matches found.");
        let start = Instant::now();
        let result = GrepBatch.call(json!({"queries":literals.iter().map(|p|json!({"pattern":p,"path":"repo","filesOnly":true})).collect::<Vec<_>>()}), &cfg, &session).await;
        independent_batch.push(start.elapsed().as_secs_f64() * 1000.0);
        assert!(!result.is_error);
        assert_eq!(result.joined_text().matches("No matches found.").count(), 4);
        let start = Instant::now();
        let result = Grep.call(json!({"pattern":"NOT_PRESENT_A","path":"repo","filesOnly":true,"cache_inventory":true}), &cfg, &session).await;
        indexed.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(result.joined_text(), "No matches found.");
    }
    for (name, mut times) in [("repo_serial", serial), ("repo_parallel", parallel), ("four_separate", separate), ("four_batch", batch), ("four_independent_batch", independent_batch), ("repo_indexed", indexed)] {
        times.remove(0);
        times.sort_by(f64::total_cmp);
        println!("{name}: median {:.3} ms, range {:.3}..{:.3} ms", times[3], times[0], times[6]);
    }
}
