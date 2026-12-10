//! Integration tests for the filesystem-walking tools and the shared ignore /
//! output-budget machinery. Ports these Bun/TS suites:
//!   - src/__tests__/ignore.test.ts
//!   - src/tools/__tests__/filesystem.test.ts
//!   - src/tools/__tests__/output-caps.test.ts
//!   - src/tools/__tests__/read-file.test.ts
//!   - src/tools/__tests__/write-file.test.ts
//!
//! Adaptations from the TS originals are noted inline where the Rust port
//! intentionally diverges (e.g. `fastGlobIgnore` has no Rust counterpart, and
//! `to_rel_posix` strips lexically rather than normalizing first).

use std::path::Path;

use serde_json::json;
use tempfile::TempDir;

use codex_free::config::default_config;
use codex_free::exec_sessions::SessionState;
use codex_free::ignore_rules::{DEFAULT_IGNORE, build_ignore, to_rel_posix};
use codex_free::output_budget::approx_token_count;
use codex_free::tool::Tool;
use codex_free::tools::glob::Glob;
use codex_free::tools::grep::Grep;
use codex_free::tools::list_directory::ListDirectory;
use codex_free::tools::read_file::ReadFile;
use codex_free::tools::tree::Tree;
use codex_free::tools::write_file::WriteFile;
use codex_free::types::{AppConfig, ToolResult};

// --- helpers -----------------------------------------------------------

/// Write a file at `rel` under `root`, creating parent directories.
fn write(root: &Path, rel: &str, content: &str) {
    let abs = root.join(rel);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(abs, content).unwrap();
}

/// A config whose ignore behaviour matches the TS `makeConfig` in ignore.test.ts:
/// no tree-level ignore patterns, so only the default set + gitignore apply.
fn ignore_config(root: &Path) -> AppConfig {
    let mut config = default_config(root.to_path_buf());
    config.tree.ignore = Vec::new();
    config
}

async fn run_result(tool: &dyn Tool, args: serde_json::Value, config: &AppConfig) -> ToolResult {
    let session = SessionState::new();
    tool.call(args, config, &session).await
}

async fn run_text(tool: &dyn Tool, args: serde_json::Value, config: &AppConfig) -> String {
    run_result(tool, args, config).await.joined_text()
}

// --- toRelPosix --------------------------------------------------------

#[test]
fn to_rel_posix_returns_none_for_workdir_and_outside() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    // The work directory itself.
    assert_eq!(to_rel_posix(root, root), None);
    // A path outside the work directory. The TS passes join(root,"..","elsewhere")
    // and relies on normalization; the Rust `to_rel_posix` strips lexically, so we
    // use a genuinely-outside absolute path (a sibling of root) to exercise the
    // same "outside -> None" intent.
    let outside = root.parent().unwrap().join("codex-elsewhere-xyz");
    assert_eq!(to_rel_posix(&outside, root), None);
}

#[test]
fn to_rel_posix_returns_forward_slash_child() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let child = root.join("src").join("a.ts");
    assert_eq!(to_rel_posix(&child, root).as_deref(), Some("src/a.ts"));
}

// --- buildIgnore -------------------------------------------------------

#[test]
fn build_ignore_ignores_default_heavy_dirs_by_name_and_content() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let ig = build_ignore(&ignore_config(root));

    for name in DEFAULT_IGNORE {
        // The directory itself (is_dir = true).
        assert!(
            ig.is_ignored(&root.join(name), true),
            "expected {name} dir to be ignored"
        );
        // A file deep inside it (is_dir = false).
        let deep = root.join(name).join("deep").join("file.js");
        assert!(
            ig.is_ignored(&deep, false),
            "expected content under {name} to be ignored"
        );
    }

    assert!(!ig.is_ignored(&root.join("src").join("index.ts"), false));
}

#[test]
fn build_ignore_reads_workdir_gitignore() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".gitignore", "secret.txt\nlogs/\n");
    let ig = build_ignore(&ignore_config(root));

    assert!(ig.is_ignored(&root.join("secret.txt"), false));
    assert!(ig.is_ignored(&root.join("logs").join("today.log"), false));
    assert!(!ig.is_ignored(&root.join("keep.txt"), false));
}

#[test]
fn build_ignore_reads_git_info_exclude() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".git/info/exclude", "local-only.tmp\n");
    let ig = build_ignore(&ignore_config(root));

    assert!(ig.is_ignored(&root.join("local-only.tmp"), false));
}

#[test]
fn build_ignore_use_default_patterns_false_stops_skipping_builtins() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let mut config = ignore_config(root);
    config.ignore.use_default_patterns = Some(false);
    let ig = build_ignore(&config);

    assert!(!ig.is_ignored(&root.join("dist").join("app.js"), false));
}

#[test]
fn build_ignore_use_gitignore_false_stops_reading_gitignore() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".gitignore", "secret.txt\n");
    let mut config = ignore_config(root);
    config.ignore.use_gitignore = Some(false);
    let ig = build_ignore(&config);

    assert!(!ig.is_ignored(&root.join("secret.txt"), false));
}

#[test]
fn build_ignore_custom_patterns_applied_on_top() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let mut config = ignore_config(root);
    config.ignore.custom_patterns = Some(vec!["*.snap".to_string()]);
    let ig = build_ignore(&config);

    assert!(ig.is_ignored(&root.join("a.snap"), false));
}

// --- shouldPrune -------------------------------------------------------

#[test]
fn should_prune_always_prunes_node_modules_and_git_even_with_defaults_off() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let mut config = ignore_config(root);
    config.ignore.use_default_patterns = Some(false);
    let ig = build_ignore(&config);

    assert!(ig.should_prune("node_modules", &root.join("node_modules")));
    assert!(ig.should_prune(".git", &root.join(".git")));
    assert!(!ig.should_prune("dist", &root.join("dist")));
}

// NOTE: The TS `fastGlobIgnore` tests are intentionally omitted. The Rust port
// (ignore_rules.rs) drives every walking tool through a single `IgnoreMatcher`
// built on the `ignore` crate and has no `fastGlobIgnore` glob-list equivalent;
// there is nothing analogous to assert against.

// --- glob / grep / tree / list_directory ignore behaviour --------------

#[tokio::test]
async fn glob_does_not_descend_node_modules_and_respects_gitignore() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "src/a.ts", "x");
    write(root, "node_modules/pkg/index.ts", "x");
    write(root, "secret.ts", "x");
    write(root, ".gitignore", "secret.ts\n");

    let out = run_text(&Glob, json!({ "pattern": "**/*.ts" }), &ignore_config(root)).await;
    assert!(out.contains("src/a.ts"), "{out}");
    assert!(!out.contains("node_modules"), "{out}");
    assert!(!out.contains("secret.ts"), "{out}");
}

#[tokio::test]
async fn grep_skips_node_modules_and_gitignored_files() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "src/a.ts", "needle here");
    write(root, "node_modules/pkg/b.ts", "needle here");
    write(root, "ignored.ts", "needle here");
    write(root, ".gitignore", "ignored.ts\n");

    let out = run_text(&Grep, json!({ "pattern": "needle" }), &ignore_config(root)).await;
    assert!(out.contains("src/a.ts"), "{out}");
    assert!(!out.contains("node_modules"), "{out}");
    assert!(!out.contains("ignored.ts"), "{out}");
}

#[tokio::test]
async fn grep_skips_binary_content_and_port_artifact_extensions() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "src/a.txt", "needle here");
    std::fs::write(root.join("core.dumpdata"), b"\x7fELF\0needle here").unwrap();
    write(root, "game.APK", "needle here");
    write(root, "homebrew.vpk", "needle here");
    write(root, "Game.swf", "needle here");
    write(root, "runtime.jar", "needle here");
    write(root, "tweak.deb", "needle here");

    let out = run_text(&Grep, json!({ "pattern": "needle" }), &ignore_config(root)).await;
    assert!(out.contains("src/a.txt"), "{out}");
    assert!(!out.contains("core.dumpdata"), "{out}");
    assert!(!out.contains("game.APK"), "{out}");
    assert!(!out.contains("homebrew.vpk"), "{out}");
    assert!(!out.contains("Game.swf"), "{out}");
    assert!(!out.contains("runtime.jar"), "{out}");
    assert!(!out.contains("tweak.deb"), "{out}");
}

#[tokio::test]
async fn tree_omits_ignored_directories_and_files() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "src/a.ts", "x");
    write(root, "node_modules/pkg/index.ts", "x");
    write(root, "build/out.js", "x");
    write(root, "keep.txt", "x");
    write(root, ".gitignore", "build/\n");

    let out = run_text(&Tree, json!({}), &ignore_config(root)).await;
    assert!(out.contains("src"), "{out}");
    assert!(out.contains("keep.txt"), "{out}");
    assert!(!out.contains("node_modules"), "{out}");
    assert!(!out.contains("build"), "{out}");
}

#[tokio::test]
async fn list_directory_hides_ignored_entries_from_normal_directory() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "src/a.ts", "x");
    write(root, "node_modules/pkg/index.ts", "x");
    write(root, "keep.txt", "x");

    let out = run_text(&ListDirectory, json!({}), &ignore_config(root)).await;
    assert!(out.contains("keep.txt"), "{out}");
    assert!(out.contains("src/"), "{out}");
    assert!(!out.contains("node_modules"), "{out}");
}

#[tokio::test]
async fn list_directory_still_lists_contents_when_pointed_at_ignored_dir() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "node_modules/pkg/index.ts", "x");

    let out = run_text(
        &ListDirectory,
        json!({ "path": "node_modules" }),
        &ignore_config(root),
    )
    .await;
    assert!(out.contains("pkg"), "{out}");
}

// --- filesystem.test.ts: glob / grep / list / tree happy paths ---------

/// The filesystem.test.ts fixtures: a small project tree under one work dir.
fn fs_fixture() -> (TempDir, AppConfig) {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        "src/index.ts",
        "export const hello = 'world';\nconsole.log(hello);\n",
    );
    write(
        root,
        "src/utils.ts",
        "export function add(a: number, b: number) { return a + b; }\n",
    );
    write(root, "docs/README.md", "# Hello\nThis is a readme.\n");
    write(root, "package.json", "{\"name\": \"test\"}");
    let config = default_config(root.to_path_buf());
    (dir, config)
}

#[tokio::test]
async fn glob_finds_files_matching_pattern() {
    let (_dir, config) = fs_fixture();
    let out = run_text(&Glob, json!({ "pattern": "**/*.ts" }), &config).await;
    assert!(out.contains("src/index.ts"), "{out}");
    assert!(out.contains("src/utils.ts"), "{out}");
    assert!(!out.contains("README.md"), "{out}");
}

#[tokio::test]
async fn glob_finds_in_subdirectory() {
    let (_dir, config) = fs_fixture();
    let out = run_text(&Glob, json!({ "pattern": "*.md", "path": "docs" }), &config).await;
    assert!(out.contains("README.md"), "{out}");
}

#[tokio::test]
async fn indexed_grep_observes_new_removed_and_modified_files() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "src/old.txt", "needle");
    let config = default_config(dir.path().to_path_buf());
    let args = json!({"pattern":"needle","cache_inventory":true,"workers":4});
    assert!(run_text(&Grep, args.clone(), &config).await.contains("old.txt"));
    write(dir.path(), "src/old.txt", "changed");
    write(dir.path(), "src/new.txt", "needle");
    let result = run_text(&Grep, args.clone(), &config).await;
    assert!(result.contains("new.txt"));
    assert!(!result.contains("old.txt"));
    std::fs::remove_file(dir.path().join("src/new.txt")).unwrap();
    assert_eq!(run_text(&Grep, args, &config).await, "No matches found.");
}

#[tokio::test]
async fn literal_index_matches_fresh_grep_after_changes_and_fallbacks() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "src/a.txt", "alpha beta\n");
    write(dir.path(), "src/b.txt", "gamma DELTA café\n");
    let config = default_config(dir.path().to_path_buf());
    for (literals, ignore_case) in [(vec!["alpha","gamma"],false),(vec!["delta"],true),(vec!["café"],false),(vec!["a"],false)] {
        let expected = run_text(&Grep,json!({"literals":literals,"ignoreCase":ignore_case,"context":1}),&config).await;
        let actual = run_text(&Grep,json!({"literals":literals,"ignoreCase":ignore_case,"context":1,"index_literals":true,"workers":4}),&config).await;
        assert_eq!(expected,actual);
    }
    let args=json!({"literals":["zebra"],"index_literals":true,"workers":4});
    assert_eq!(run_text(&Grep,args.clone(),&config).await,"No matches found.");
    write(dir.path(),"src/a.txt","zebra beta\n");
    assert!(run_text(&Grep,args.clone(),&config).await.contains("a.txt:1:zebra beta"));
    write(dir.path(),"src/c.txt","zebra");
    assert!(run_text(&Grep,args,&config).await.contains("c.txt:1:zebra"));
}

#[tokio::test]
async fn bounded_glob_retains_lexicographically_first_results() {
    let dir = TempDir::new().unwrap();
    for i in (0..100).rev() {
        write(dir.path(), &format!("file{i:03}.txt"), "");
    }
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_entries = Some(3);
    let out = run_text(&Glob, json!({"pattern":"*.txt"}), &config).await;
    assert!(out.starts_with("file000.txt\nfile001.txt\nfile002.txt\n\n"), "{out}");
    assert!(out.contains("showing 3 of 100 matches"));
}

#[tokio::test]
async fn parallel_render_preserves_dense_and_near_budget_results() {
    let dir=TempDir::new().unwrap();
    for i in 0..16 {
        write(dir.path(),&format!("f{i:02}.txt"),&("context\nneedle café ".to_owned()+&"x".repeat(6000)+"\n").repeat(12));
    }
    let mut config=default_config(dir.path().to_path_buf());
    for tokens in [256,1024,8192,65536] {
        config.output.max_tool_output_tokens=Some(tokens);
        for context in [0,1,3] {
            let serial=run_text(&Grep,json!({"pattern":"needle","context":context,"maxResults":100}),&config).await;
            let parallel=run_text(&Grep,json!({"pattern":"needle","context":context,"maxResults":100,"workers":8,"parallel_render":true}),&config).await;
            assert_eq!(serial,parallel,"tokens={tokens}, context={context}");
        }
    }
}

#[tokio::test]
async fn grep_finds_matching_lines() {
    let (_dir, config) = fs_fixture();
    let out = run_text(&Grep, json!({ "pattern": "hello" }), &config).await;
    assert!(out.contains("index.ts"), "{out}");
    assert!(out.contains("hello"), "{out}");
}

#[tokio::test]
async fn parallel_files_only_matches_serial_order_limits_and_ignore_rules() {
    let dir = TempDir::new().unwrap();
    for i in 0..100 {
        write(dir.path(), &format!("src/f{i:03}.txt"), if i % 3 == 0 { "needle\n" } else { "other\n" });
    }
    write(dir.path(), "node_modules/ignored.txt", "needle");
    write(dir.path(), "binary.elf", "needle");
    let config = default_config(dir.path().to_path_buf());
    for limit in [5, 100] {
        let serial = run_text(&Grep, json!({"pattern":"needle","filesOnly":true,"maxResults":limit}), &config).await;
        let parallel = run_text(&Grep, json!({"pattern":"needle","filesOnly":true,"maxResults":limit,"workers":8}), &config).await;
        assert_eq!(serial, parallel);
        assert!(!parallel.contains("ignored.txt"));
        assert!(!parallel.contains("binary.elf"));
    }
    for context in [0, 1, 3] {
        for limit in [5, 100] {
            let serial = run_text(&Grep, json!({"pattern":"needle","context":context,"maxResults":limit}), &config).await;
            let parallel = run_text(&Grep, json!({"pattern":"needle","context":context,"maxResults":limit,"workers":8}), &config).await;
            assert_eq!(serial, parallel);
            let rendered=run_text(&Grep,json!({"pattern":"needle","context":context,"maxResults":limit,"workers":8,"parallel_render":true}),&config).await;
            assert_eq!(serial,rendered);
        }
    }
    assert!(run_result(&Grep, json!({"pattern":"needle","filesOnly":true,"workers":9}), &config).await.is_error);
}

#[cfg(unix)]
#[tokio::test]
async fn grep_does_not_follow_file_symlinks_outside_project() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    write(outside.path(), "secret.txt", "unique_needle");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), dir.path().join("link.txt")).unwrap();
    let config = default_config(dir.path().to_path_buf());
    for args in [json!({"pattern":"unique_needle"}), json!({"pattern":"unique_needle","filesOnly":true,"workers":4})] {
        assert_eq!(run_text(&Grep, args, &config).await, "No matches found.");
    }
}

#[tokio::test]
async fn grep_literal_batch_escapes_metacharacters_and_reuses_case_specific_regex() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "symbols.txt", "foo.bar\nfooXbar\nCALL(x)\ncall(x)\nfoo.bar CALL(x)\n");
    let config = default_config(dir.path().to_path_buf());
    let args = json!({"literals":["foo.bar","CALL(x)"]});
    for _ in 0..2 {
        let out = run_text(&Grep, args.clone(), &config).await;
        assert_eq!(out, "symbols.txt:1:foo.bar\nsymbols.txt:3:CALL(x)\nsymbols.txt:5:foo.bar CALL(x)");
    }
    let out = run_text(&Grep, json!({"literals":["foo.bar","CALL(x)"],"ignoreCase":true}), &config).await;
    assert!(out.contains("symbols.txt:4:call(x)"));
    for bad in [json!({}), json!({"literals":[]}), json!({"literals":[""]}), json!({"pattern":"foo","literals":["foo"]}), json!({"literals":[7]})] {
        assert!(run_result(&Grep, bad, &config).await.is_error);
    }
}

#[tokio::test]
async fn streaming_grep_preserves_empty_lines_crlf_and_lossy_utf8() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("stream.txt"), b"first\r\n\xffneedle\n").unwrap();
    let config = default_config(dir.path().to_path_buf());
    let out = run_text(&Grep, json!({"pattern":"^$|first|needle"}), &config).await;
    assert!(out.contains("stream.txt:1:first\r"), "{out}");
    assert!(out.contains("stream.txt:2:\u{fffd}needle"), "{out}");
    assert!(out.contains("stream.txt:3:"), "{out}");
    let files = run_text(&Grep, json!({"pattern":"needle","filesOnly":true}), &config).await;
    assert_eq!(files, "stream.txt");
}

#[tokio::test]
async fn borrowed_scanner_handles_buffer_boundaries_and_utf8() {
    let dir = TempDir::new().unwrap();
    let mut data = vec![b'x'; 65535];
    data.extend_from_slice("éNEEDLE\r\n\nfinal".as_bytes());
    std::fs::write(dir.path().join("boundary.txt"), data).unwrap();
    let cfg = default_config(dir.path().to_path_buf());
    let output = run_text(&Grep, json!({"pattern":"éNEEDLE|^$|^final$"}), &cfg).await;
    assert!(output.contains("éNEEDLE"), "{output}");
    assert!(output.contains("boundary.txt:2:"));
    assert!(output.contains("boundary.txt:3:final"));
    assert!(!output.contains("boundary.txt:4:"));
}

#[test]
fn static_ignore_cache_tracks_configuration_changes() {
    let dir = TempDir::new().unwrap();
    let mut cfg = default_config(dir.path().to_path_buf());
    cfg.ignore.use_gitignore = Some(false);
    cfg.ignore.custom_patterns = Some(vec!["**/first/".to_owned()]);
    assert!(build_ignore(&cfg).is_ignored(&dir.path().join("first"), true));
    cfg.ignore.custom_patterns = Some(vec!["**/second/".to_owned()]);
    let matcher = build_ignore(&cfg);
    assert!(!matcher.is_ignored(&dir.path().join("first"), true));
    assert!(matcher.is_ignored(&dir.path().join("second"), true));
}

#[tokio::test]
async fn streaming_context_merges_overlap_and_preserves_disjoint_groups() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "groups.txt", "a\nneedle\nb\nneedle\nc\nd\ne\nf\nneedle\ng\n");
    let config = default_config(dir.path().to_path_buf());
    let out = run_text(&Grep, json!({"pattern":"needle","context":1}), &config).await;
    assert_eq!(out, "groups.txt:1-a\ngroups.txt:2:needle\ngroups.txt:3-b\ngroups.txt:4:needle\ngroups.txt:5-c\n--\ngroups.txt:8-f\ngroups.txt:9:needle\ngroups.txt:10-g");
    let capped = run_text(&Grep, json!({"pattern":"needle","context":1,"maxResults":1}), &config).await;
    assert!(capped.starts_with("groups.txt:1-a\ngroups.txt:2:needle\ngroups.txt:3-b\n\n"), "{capped}");
    assert!(capped.contains("stopped at 1 matches"), "{capped}");
}

#[tokio::test]
async fn streaming_context_retains_matching_trailing_lines_after_match_cap() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "dense.txt", "needle\nneedle\nneedle\nneedle\n");
    let config = default_config(dir.path().to_path_buf());
    let out = run_text(&Grep, json!({"pattern":"needle","context":2,"maxResults":1}), &config).await;
    assert!(out.starts_with("dense.txt:1:needle\ndense.txt:2:needle\ndense.txt:3:needle\n\n"), "{out}");
    assert!(!out.contains("dense.txt:4:"), "{out}");
}

#[tokio::test]
async fn grep_includes_context_lines() {
    let (_dir, config) = fs_fixture();
    let out = run_text(&Grep, json!({ "pattern": "hello", "context": 1 }), &config).await;
    assert!(out.contains("console.log"), "{out}");
}

#[tokio::test]
async fn grep_filters_by_include_pattern() {
    let (_dir, config) = fs_fixture();
    let out = run_text(
        &Grep,
        json!({ "pattern": "Hello", "include": "*.md" }),
        &config,
    )
    .await;
    assert!(out.contains("README.md"), "{out}");
    assert!(!out.contains("index.ts"), "{out}");
}

#[tokio::test]
async fn grep_bounds_a_single_enormous_matching_line() {
    let dir = TempDir::new().unwrap();
    let line = format!("{}NEEDLE{}", "a".repeat(20_000), "z".repeat(20_000));
    write(dir.path(), "bundle.js", &line);
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_tool_output_tokens = Some(200);

    let result = run_result(&Grep, json!({ "pattern": "NEEDLE" }), &config).await;
    let out = result.joined_text();
    assert!(out.contains("NEEDLE"), "{out}");
    assert!(out.contains("long result lines were elided"), "{out}");
    assert_eq!(result.audit.truncated, Some(true));
    assert!(
        approx_token_count(&out) <= 200,
        "tokens={}\n{out}",
        approx_token_count(&out)
    );
}

#[tokio::test]
async fn grep_clamps_max_results_to_the_configured_entry_limit() {
    let dir = TempDir::new().unwrap();
    for index in 0..10 {
        write(dir.path(), &format!("match-{index}.txt"), "needle\n");
    }
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_entries = Some(3);

    let result = run_result(
        &Grep,
        json!({ "pattern": "needle", "maxResults": 1_000 }),
        &config,
    )
    .await;
    let out = result.joined_text();
    assert_eq!(
        out.lines()
            .filter(|line| line.contains(":1:needle"))
            .count(),
        3
    );
    assert!(out.contains("stopped at 3 matches"), "{out}");
    assert!(out.contains("maxResults capped at 3"), "{out}");
    assert_eq!(result.audit.truncated, Some(true));
}

#[tokio::test]
async fn grep_caps_requested_context_lines() {
    let dir = TempDir::new().unwrap();
    let body = (0..100)
        .map(|index| {
            if index == 50 {
                "needle".to_string()
            } else {
                format!("line-{index}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    write(dir.path(), "context.txt", &body);
    let config = default_config(dir.path().to_path_buf());

    let result = run_result(
        &Grep,
        json!({ "pattern": "needle", "context": 10_000 }),
        &config,
    )
    .await;
    let out = result.joined_text();
    assert!(out.contains("context capped at 20 lines"), "{out}");
    assert!(!out.contains("line-0"), "{out}");
    assert!(!out.contains("line-99"), "{out}");
    assert_eq!(result.audit.truncated, Some(true));
}

#[tokio::test]
async fn list_directory_lists_root() {
    let (_dir, config) = fs_fixture();
    let out = run_text(&ListDirectory, json!({}), &config).await;
    assert!(out.contains("src"), "{out}");
    assert!(out.contains("docs"), "{out}");
    assert!(out.contains("package.json"), "{out}");
}

#[tokio::test]
async fn list_directory_lists_subdirectory() {
    let (_dir, config) = fs_fixture();
    let out = run_text(&ListDirectory, json!({ "path": "src" }), &config).await;
    assert!(out.contains("index.ts"), "{out}");
    assert!(out.contains("utils.ts"), "{out}");
}

#[tokio::test]
async fn tree_shows_directory_tree() {
    let (_dir, config) = fs_fixture();
    let out = run_text(&Tree, json!({}), &config).await;
    assert!(out.contains("src"), "{out}");
    assert!(out.contains("index.ts"), "{out}");
    assert!(out.contains("docs"), "{out}");
}

#[tokio::test]
async fn tree_respects_depth_limit() {
    let (_dir, config) = fs_fixture();
    let out = run_text(&Tree, json!({ "depth": 1 }), &config).await;
    assert!(out.contains("src"), "{out}");
    assert!(!out.contains("index.ts"), "{out}");
}

// --- read-file.test.ts -------------------------------------------------

fn read_fixture() -> (TempDir, AppConfig) {
    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        "hello.txt",
        "line1\nline2\nline3\nline4\nline5\n",
    );
    let config = default_config(dir.path().to_path_buf());
    (dir, config)
}

#[tokio::test]
async fn read_file_reads_entire_file_with_line_numbers() {
    let (_dir, config) = read_fixture();
    let session = SessionState::new();
    let r = ReadFile
        .call(json!({ "path": "hello.txt" }), &config, &session)
        .await;
    assert!(!r.is_error);
    let text = r.joined_text();
    assert!(text.contains("1\tline1"), "{text}");
    assert!(text.contains("5\tline5"), "{text}");
}

#[tokio::test]
async fn read_file_reads_with_offset_and_limit() {
    let (_dir, config) = read_fixture();
    let session = SessionState::new();
    let r = ReadFile
        .call(
            json!({ "path": "hello.txt", "offset": 2, "limit": 2 }),
            &config,
            &session,
        )
        .await;
    let text = r.joined_text();
    assert!(text.contains("3\tline3"), "{text}");
    assert!(text.contains("4\tline4"), "{text}");
    assert!(!text.contains("1\tline1"), "{text}");
}

#[tokio::test]
async fn read_file_rejects_path_traversal() {
    let (_dir, config) = read_fixture();
    let session = SessionState::new();
    let r = ReadFile
        .call(json!({ "path": "../../etc/passwd" }), &config, &session)
        .await;
    assert!(r.is_error);
    assert!(
        r.joined_text()
            .contains("Path must be within work directory")
    );
}

#[tokio::test]
async fn read_file_returns_error_for_missing_file() {
    let (_dir, config) = read_fixture();
    let session = SessionState::new();
    let r = ReadFile
        .call(json!({ "path": "nope.txt" }), &config, &session)
        .await;
    assert!(r.is_error);
    assert!(r.joined_text().contains("File not found"));
}

// --- write-file.test.ts ------------------------------------------------

#[tokio::test]
async fn write_file_writes_content_to_new_file() {
    let dir = TempDir::new().unwrap();
    let config = default_config(dir.path().to_path_buf());
    let session = SessionState::new();
    let r = WriteFile
        .call(
            json!({ "path": "out.txt", "content": "hello world" }),
            &config,
            &session,
        )
        .await;
    assert!(!r.is_error);
    let written = std::fs::read_to_string(dir.path().join("out.txt")).unwrap();
    assert_eq!(written, "hello world");
}

#[tokio::test]
async fn write_file_creates_parent_directories() {
    let dir = TempDir::new().unwrap();
    let config = default_config(dir.path().to_path_buf());
    let session = SessionState::new();
    let r = WriteFile
        .call(
            json!({ "path": "deep/nested/file.txt", "content": "nested" }),
            &config,
            &session,
        )
        .await;
    assert!(!r.is_error);
    let written = std::fs::read_to_string(dir.path().join("deep/nested/file.txt")).unwrap();
    assert_eq!(written, "nested");
}

#[tokio::test]
async fn write_file_overwrites_existing_file() {
    let dir = TempDir::new().unwrap();
    let config = default_config(dir.path().to_path_buf());
    let session = SessionState::new();
    WriteFile
        .call(
            json!({ "path": "overwrite.txt", "content": "v1" }),
            &config,
            &session,
        )
        .await;
    WriteFile
        .call(
            json!({ "path": "overwrite.txt", "content": "v2" }),
            &config,
            &session,
        )
        .await;
    let written = std::fs::read_to_string(dir.path().join("overwrite.txt")).unwrap();
    assert_eq!(written, "v2");
}

#[tokio::test]
async fn write_file_rejects_path_traversal() {
    let dir = TempDir::new().unwrap();
    let config = default_config(dir.path().to_path_buf());
    let session = SessionState::new();
    let r = WriteFile
        .call(
            json!({ "path": "../../evil.txt", "content": "bad" }),
            &config,
            &session,
        )
        .await;
    assert!(r.is_error);
    assert!(
        r.joined_text()
            .contains("Path must be within work directory")
    );
}

// --- output-caps.test.ts -----------------------------------------------

#[tokio::test]
async fn caps_read_file_stops_at_line_budget_and_names_offset() {
    let dir = TempDir::new().unwrap();
    let body: String = (1..=50)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    write(dir.path(), "big.txt", &body);
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_file_lines = Some(10);

    let result = run_result(&ReadFile, json!({ "path": "big.txt" }), &config).await;
    let out = result.joined_text();
    assert_eq!(result.audit.truncated, Some(true));
    assert!(out.contains("10\tline10"), "{out}");
    assert!(!out.contains("11\tline11"), "{out}");
    assert!(
        out.contains("(showing lines 1-10 of 50 \u{2014} call again with offset=10 for the rest)"),
        "{out}"
    );
}

#[tokio::test]
async fn caps_read_file_named_offset_continues() {
    let dir = TempDir::new().unwrap();
    let body: String = (1..=50)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    write(dir.path(), "big.txt", &body);
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_file_lines = Some(10);

    let out = run_text(
        &ReadFile,
        json!({ "path": "big.txt", "offset": 10 }),
        &config,
    )
    .await;
    assert!(out.contains("11\tline11"), "{out}");
    assert!(out.contains("(showing lines 11-20 of 50"), "{out}");
}

#[tokio::test]
async fn caps_read_file_small_file_comes_back_whole_no_notice() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "small.txt", "a\nb");
    let config = default_config(dir.path().to_path_buf());

    let result = run_result(&ReadFile, json!({ "path": "small.txt" }), &config).await;
    let out = result.joined_text();
    assert_eq!(result.audit.truncated, Some(false));
    assert_eq!(out, "1\ta\n2\tb");
}

#[tokio::test]
async fn caps_read_file_single_enormous_line_cut_at_byte_budget() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "bundle.js", &"x".repeat(10_000));
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_file_bytes = Some(500);

    let out = run_text(&ReadFile, json!({ "path": "bundle.js" }), &config).await;
    assert!(out.len() < 1_000, "len={}", out.len());
    assert!(out.contains("cut at the byte budget"), "{out}");
}

#[tokio::test]
async fn caps_glob_cuts_match_list_and_says_how_to_narrow() {
    let dir = TempDir::new().unwrap();
    for i in 0..20 {
        write(dir.path(), &format!("f{i}.ts"), "");
    }
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_entries = Some(5);

    let result = run_result(&Glob, json!({ "pattern": "*.ts" }), &config).await;
    let out = result.joined_text();
    assert_eq!(result.audit.truncated, Some(true));
    let ts_lines = out.lines().filter(|l| l.ends_with(".ts")).count();
    assert_eq!(ts_lines, 5, "{out}");
    assert!(out.contains("(showing 5 of 20 matches"), "{out}");
    assert!(out.contains("narrow the pattern"), "{out}");
}

#[tokio::test]
async fn caps_glob_no_limit_notice_when_all_fit() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "only.ts", "");
    let config = default_config(dir.path().to_path_buf());

    let out = run_text(&Glob, json!({ "pattern": "*.ts" }), &config).await;
    assert!(!out.contains("showing"), "{out}");
}

#[tokio::test]
async fn caps_list_directory_cuts_entry_list_and_points_at_glob() {
    let dir = TempDir::new().unwrap();
    for i in 0..20 {
        write(dir.path(), &format!("f{i}.txt"), "");
    }
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_entries = Some(5);

    let result = run_result(&ListDirectory, json!({}), &config).await;
    let out = result.joined_text();
    assert_eq!(result.audit.truncated, Some(true));
    assert!(out.contains("(showing 5 of 20 entries"), "{out}");
    assert!(out.contains("use glob"), "{out}");
}

#[tokio::test]
async fn caps_list_directory_leaves_small_directory_alone() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "a.txt", "");
    let config = default_config(dir.path().to_path_buf());

    let out = run_text(&ListDirectory, json!({}), &config).await;
    assert!(out.contains("a.txt"), "{out}");
    assert!(!out.contains("showing"), "{out}");
}

#[tokio::test]
async fn caps_tree_stops_at_node_budget_and_says_how_to_get_less() {
    let dir = TempDir::new().unwrap();
    for i in 0..20 {
        write(dir.path(), &format!("f{i}.txt"), "");
    }
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_tree_nodes = Some(6);

    let result = run_result(&Tree, json!({}), &config).await;
    let out = result.joined_text();
    assert_eq!(result.audit.truncated, Some(true));
    assert!(out.contains("(stopped at 6 nodes"), "{out}");
    assert!(out.contains("lower \"depth\""), "{out}");
}

#[tokio::test]
async fn caps_tree_budget_is_shared_across_directories() {
    let dir = TempDir::new().unwrap();
    for d in ["a", "b"] {
        for i in 0..10 {
            write(dir.path(), &format!("{d}/f{i}.txt"), "");
        }
    }
    let mut config = default_config(dir.path().to_path_buf());
    config.output.max_tree_nodes = Some(8);

    let out = run_text(&Tree, json!({}), &config).await;
    let file_lines = out.lines().filter(|l| l.contains('f')).count();
    assert!(file_lines <= 8, "file_lines={file_lines}\n{out}");
    assert!(out.contains("stopped at 8 nodes"), "{out}");
}

#[tokio::test]
async fn caps_tree_that_fits_carries_no_notice() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "a.txt", "");
    let config = default_config(dir.path().to_path_buf());

    let out = run_text(&Tree, json!({}), &config).await;
    assert!(out.contains("a.txt"), "{out}");
    assert!(!out.contains("stopped at"), "{out}");
}
