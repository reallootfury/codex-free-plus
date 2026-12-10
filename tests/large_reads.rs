use codex_free::config::default_config;
use codex_free::exec_sessions::SessionState;
use codex_free::output_budget::{
    approx_token_count, enforce_tool_result_budget, fill_text_mirror_with_budget,
};
use codex_free::tool::Tool;
use codex_free::tools::read_file::ReadFile;
use codex_free::tools::read_files::ReadFiles;
use serde_json::json;
use std::io::{Seek, SeekFrom, Write};
use tempfile::TempDir;

#[tokio::test]
async fn byte_mode_seeks_to_the_end_of_an_eight_gib_sparse_file() {
    let dir = TempDir::new().unwrap();
    let mut file = std::fs::File::create(dir.path().join("huge.log")).unwrap();
    let start = 8 * 1024 * 1024 * 1024u64;
    file.set_len(start).unwrap();
    file.seek(SeekFrom::Start(start)).unwrap();
    file.write_all(b"tail").unwrap();
    let config = default_config(dir.path().to_path_buf());
    let result = ReadFile
        .call(
            json!({"path":"huge.log", "byte_offset":start, "byte_limit":4}),
            &config,
            &SessionState::new(),
        )
        .await;
    assert!(!result.is_error);
    assert!(result.joined_text().starts_with("tail\n\n"));
    assert_eq!(result.audit.truncated, Some(false));
}

#[tokio::test]
async fn indexed_reads_revalidate_changed_files_and_keep_byte_continuations() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("indexed.txt");
    let original = "0123456789\n".repeat(110_000);
    std::fs::write(&path, &original).unwrap();
    let mut cfg = default_config(dir.path().to_path_buf());
    let session = SessionState::new();
    let args = json!({"path":"indexed.txt","offset":90000,"limit":2});
    for _ in 0..2 {
        let result = ReadFile.call(args.clone(), &cfg, &session).await;
        assert!(result.joined_text().starts_with("90001\t0123456789\n90002\t0123456789"));
        assert!(result.joined_text().contains("of 110001"));
    }
    // Change newline locations without changing the file size or inode.
    let changed = original.replacen("0123456789\n", "01234\n6789\n", 1);
    assert_eq!(original.len(), changed.len());
    std::fs::write(&path, &changed).unwrap();
    let result = ReadFile.call(args, &cfg, &session).await;
    assert!(result.joined_text().contains("of 110002"), "{}", result.joined_text());
    cfg.output.max_file_bytes = Some(5);
    let result = ReadFile.call(json!({"path":"indexed.txt","offset":90000,"limit":1}), &cfg, &session).await;
    let expected = changed.split('\n').take(90000).map(|line| line.len()+1).sum::<usize>() + 5;
    assert!(result.joined_text().contains(&format!("byte_offset={expected}")), "{}", result.joined_text());
    let end = ReadFile.call(json!({"path":"indexed.txt","offset":110001,"limit":1}), &cfg, &session).await;
    assert!(end.joined_text().starts_with("110002\t"), "{}", end.joined_text());
}

#[tokio::test]
async fn fast_line_pages_keep_exact_offsets_and_eof_semantics() {
    let dir = TempDir::new().unwrap();
    let config = default_config(dir.path().to_path_buf());
    let session = SessionState::new();
    std::fs::write(dir.path().join("page.txt"), "a\nb\nc\n").unwrap();
    let page = ReadFile.call(json!({"path":"page.txt","offset":1,"limit":1,"count_total":false}), &config, &session).await;
    assert!(page.joined_text().starts_with("2\tb\n\n"));
    assert!(page.joined_text().contains("total not counted"));
    assert!(page.joined_text().contains("offset=2"));
    let end = ReadFile.call(json!({"path":"page.txt","offset":2,"limit":2,"count_total":false}), &config, &session).await;
    assert!(end.joined_text().starts_with("3\tc\n4\t"));
    assert!(!end.joined_text().contains("call again"));
    for content in ["", "a", "a\n", "a\nb\n", "x\ny"] {
        std::fs::write(dir.path().join("page.txt"), content).unwrap();
        let out = ReadFile.call(json!({"path":"page.txt","offset":99,"limit":1}), &config, &session).await;
        assert!(out.joined_text().contains(&format!("of {}", content.split('\n').count())), "{}", out.joined_text());
    }
}

#[tokio::test]
async fn block_skip_handles_newlines_across_reader_boundaries() {
    let dir = TempDir::new().unwrap();
    let config = default_config(dir.path().to_path_buf());
    let content = format!("{}\n{}target\nlast", "x".repeat(70_000), "a\n".repeat(70_000));
    std::fs::write(dir.path().join("block.txt"), content).unwrap();
    let out = ReadFile.call(json!({"path":"block.txt","offset":70001,"limit":1,"count_total":false}), &config, &SessionState::new()).await;
    assert!(out.joined_text().starts_with("70002\ttarget\n\n"), "{}", out.joined_text());
    assert!(out.joined_text().contains("offset=70002"));
}

#[tokio::test]
async fn partial_single_line_has_a_lossless_byte_continuation() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("bundle.js"), "abcdefghijk").unwrap();
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_file_bytes = Some(5);
    let first = ReadFile
        .call(json!({"path":"bundle.js"}), &config, &SessionState::new())
        .await;
    assert!(first.joined_text().starts_with("1\tabcde\n\n"));
    assert!(first.joined_text().contains("byte_offset=5"));
    let second = ReadFile
        .call(
            json!({"path":"bundle.js","byte_offset":5}),
            &config,
            &SessionState::new(),
        )
        .await;
    assert!(second.joined_text().starts_with("fghij\n\n"));
    assert!(second.joined_text().contains("next byte_offset=10"));
    let last = ReadFile
        .call(
            json!({"path":"bundle.js","byte_offset":10}),
            &config,
            &SessionState::new(),
        )
        .await;
    assert!(last.joined_text().starts_with("k\n\n"));
}

#[tokio::test]
async fn byte_pages_preserve_utf8_and_reject_ambiguous_arguments() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("unicode.txt"), "a😀b😀c").unwrap();
    let config = default_config(dir.path().to_path_buf());
    let result = ReadFile
        .call(
            json!({"path":"unicode.txt","byte_offset":0,"byte_limit":6}),
            &config,
            &SessionState::new(),
        )
        .await;
    assert!(result.joined_text().starts_with("a😀b\n\n"));
    assert!(result.joined_text().contains("byte_offset=6"));
    let result = ReadFile
        .call(
            json!({"path":"unicode.txt","byte_offset":6,"byte_limit":5}),
            &config,
            &SessionState::new(),
        )
        .await;
    assert!(result.joined_text().starts_with("😀c\n\n"));
    for args in [
        json!({"path":"unicode.txt","byte_offset":0,"limit":2}),
        json!({"path":"unicode.txt","byte_offset":-1}),
        json!({"path":"unicode.txt","byte_limit":0}),
    ] {
        assert!(
            ReadFile
                .call(args, &config, &SessionState::new())
                .await
                .is_error
        );
    }
}

#[tokio::test]
async fn line_pages_fit_the_final_connector_budget_without_losing_continuation() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("escaped.txt"),
        "\t\"\\payload\n".repeat(20_000),
    )
    .unwrap();
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_file_lines = Some(20_000);
    config.output.max_file_bytes = Some(4 * 1024 * 1024);
    config.output.max_tool_output_tokens = Some(256);
    let mut result = ReadFile
        .call(json!({"path":"escaped.txt"}), &config, &SessionState::new())
        .await;
    assert!(result.joined_text().contains("call again with offset="));
    let original = result.joined_text();
    enforce_tool_result_budget(&mut result, 256);
    fill_text_mirror_with_budget(&mut result, 256);
    assert_eq!(result.joined_text(), original);
}

#[tokio::test]
async fn unicode_line_pages_survive_the_utf8_structured_response_budget() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("unicode.txt"), "😀漢字\n".repeat(2_000)).unwrap();
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_tool_output_tokens = Some(256);
    let mut result = ReadFile
        .call(json!({"path":"unicode.txt"}), &config, &SessionState::new())
        .await;
    let original = result.joined_text();
    assert!(original.contains("call again with offset="));
    enforce_tool_result_budget(&mut result, 256);
    fill_text_mirror_with_budget(&mut result, 256);
    assert_eq!(result.joined_text(), original);
    assert!(!result.is_error);
}

#[tokio::test]
async fn streamed_line_semantics_match_empty_trailing_newline_and_lossy_text() {
    let dir = TempDir::new().unwrap();
    let config = default_config(dir.path().to_path_buf());
    for (bytes, expected) in [
        (b"".as_slice(), "1\t"),
        (b"a\n", "1\ta\n2\t"),
        (b"a\r\nb", "1\ta\r\n2\tb"),
        (b"\xff\nb", "1\t�\n2\tb"),
    ] {
        std::fs::write(dir.path().join("text"), bytes).unwrap();
        let result = ReadFile
            .call(json!({"path":"text"}), &config, &SessionState::new())
            .await;
        assert_eq!(result.joined_text(), expected);
    }
}

#[tokio::test]
async fn batch_reads_preserve_order_and_report_individual_path_failures() {
    let dir = TempDir::new().unwrap();
    for i in 0..32 {
        std::fs::write(dir.path().join(format!("f{i}.txt")), format!("value{i}")).unwrap();
    }
    let config = default_config(dir.path().to_path_buf());
    let mut files = (0..32)
        .map(|i| json!({"path":format!("f{i}.txt")}))
        .collect::<Vec<_>>();
    files.push(json!({"path":"missing.txt"}));
    files.push(json!({"path":"../../etc/passwd"}));
    let result = ReadFiles
        .call(json!({"files":files}), &config, &SessionState::new())
        .await;
    assert!(result.is_error);
    let text = result.joined_text();
    let mut previous = 0;
    for i in 0..32 {
        let position = text
            .find(&format!("--- \"f{i}.txt\" ---\n1\tvalue{i}"))
            .unwrap();
        assert!(position >= previous);
        previous = position;
    }
    assert!(text.contains("ERROR: File not found"));
    assert!(text.contains("Path must be within work directory"));
    assert!(approx_token_count(&text) <= 10_000);
}

#[tokio::test]
async fn batch_shares_the_budget_instead_of_truncating_whole_files_out() {
    let dir = TempDir::new().unwrap();
    let files = (0..4)
        .map(|i| {
            let path = format!("large{i}.txt");
            std::fs::write(dir.path().join(&path), "payload\n".repeat(10_000)).unwrap();
            json!({"path":path})
        })
        .collect::<Vec<_>>();
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_tool_output_tokens = Some(1024);
    let mut result = ReadFiles
        .call(json!({"files":files}), &config, &SessionState::new())
        .await;
    let original = result.joined_text();
    assert_eq!(original.matches("call again with offset=").count(), 4);
    enforce_tool_result_budget(&mut result, 1024);
    assert_eq!(result.joined_text(), original);
}

#[tokio::test]
async fn long_missing_paths_cannot_crowd_later_batch_results_out() {
    let dir = TempDir::new().unwrap();
    let files = (0..64)
        .map(|i| json!({"path":format!("{i}-{}", "x".repeat(3_000))}))
        .collect::<Vec<_>>();
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_tool_output_tokens = Some(65_536);
    let result = ReadFiles
        .call(json!({"files":files}), &config, &SessionState::new())
        .await;
    assert!(result.is_error);
    let text = result.joined_text();
    assert!(approx_token_count(&text) <= 65_536);
    assert_eq!(text.matches("--- \"").count(), 64);
    assert_eq!(text.matches("ERROR: ").count(), 64);
}
