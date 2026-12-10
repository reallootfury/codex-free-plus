//! Compare indexed substring lookup with a complete scan of the same static corpus.
//! Both modes build the same index; setup cost is included in CodSpeed walltime.
use codex_free::{
    config::default_config,
    exec_sessions::SessionState,
    tool::Tool,
    tools::{grep::Grep, repository_index::RepositoryIndex},
};
use serde_json::{Value, json};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let mut cfg = default_config(root.path().to_path_buf());
    cfg.memory.dir = Some(state.path().to_string_lossy().into_owned());
    cfg.performance.repository_index = true;
    let paths: Vec<_> = (0..128).map(|i| format!("f{i:03}.rs")).collect();
    for (i, path) in paths.iter().enumerate() {
        std::fs::write(
            root.path().join(path),
            format!(
                "const prefixNeedle{i:03}Suffix: u32 = 1;\n{}",
                "ordinary fixture contents\n".repeat(128)
            ),
        )
        .unwrap();
    }
    let session = SessionState::new();
    let indexed = std::env::args().any(|a| a == "--indexed");
    let check = std::env::args().any(|a| a == "--check");
    let call = |args| async {
        let result = RepositoryIndex.call(args, &cfg, &session).await;
        assert!(!result.is_error, "{}", result.joined_text());
        serde_json::from_str::<Value>(&result.joined_text()).unwrap()
    };
    assert_eq!(
        call(json!({"action":"refresh","paths":paths})).await["changed"],
        128
    );
    assert_eq!(
        call(json!({"action":"index_substrings","paths":paths})).await["indexed"],
        128
    );
    for i in 0..if check { 4 } else { 512 } {
        let q = if i % 2 == 0 {
            format!("Needle{:03}Suffix", i % 128)
        } else {
            "absentNeedle".to_owned()
        };
        let expected = if i % 2 == 0 {
            format!("f{:03}.rs", i % 128)
        } else {
            "No matches found.".to_owned()
        };
        let actual = if indexed {
            let v = call(json!({"action":"substring","query":q})).await;
            let hits = v["hits"].as_array().unwrap();
            if hits.is_empty() {
                "No matches found.".to_owned()
            } else {
                assert_eq!(hits.len(), 1);
                hits[0]["path"].as_str().unwrap().to_owned()
            }
        } else {
            let r = Grep
                .call(
                    json!({"pattern":q,"filesOnly":true,"cache_inventory":true}),
                    &cfg,
                    &session,
                )
                .await;
            assert!(!r.is_error);
            r.joined_text()
        };
        assert_eq!(actual, expected);
    }
    println!("substring fixture checks passed");
}
