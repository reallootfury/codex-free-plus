use std::collections::BinaryHeap;
use std::fmt::Write as _;
use std::path::Path;

use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use serde_json::{Value, json};

use crate::exec_sessions::SessionState;
use crate::ignore_rules::{IgnoreMatcher, build_ignore, to_rel_posix};
use crate::output_budget::entry_budget;
use crate::safe_path::resolve_safe_path;
use crate::tool::{Tool, ToolRequestContext, arg_str};
use crate::types::{AppConfig, ToolResult};
use tokio_util::sync::CancellationToken;

pub struct Glob;

struct Matches {
    paths: BinaryHeap<String>,
    total: usize,
    limit: usize,
}

impl Matches {
    fn push(&mut self, path: String) {
        self.total = self.total.saturating_add(1);
        if self.limit == 0 || self.paths.len() < self.limit {
            self.paths.push(path);
        } else if self.paths.peek().is_some_and(|last| &path < last) {
            *self.paths.peek_mut().unwrap() = path;
        }
    }
}

/// Whether the pattern opts into matching dot-prefixed path segments. fast-glob
/// runs with `dot: false`, so wildcard segments never match a leading `.`; a
/// pattern only reaches hidden files/directories when it names them with a
/// literal dot.
fn pattern_allows_dot(pattern: &str) -> bool {
    pattern.split('/').any(|seg| seg.starts_with('.'))
}

/// Apply fast-glob's `dot: false` rule to a candidate relative path.
fn dot_ok(rel: &str, allow_dot: bool) -> bool {
    allow_dot || !rel.split('/').any(|seg| seg.starts_with('.'))
}

/// Recursively collect only files that match the requested glob. Filtering
/// during the walk avoids retaining every path in a large repository merely to
/// discard most of them in a second pass.
fn collect_matches(
    dir: &Path,
    base: &Path,
    matcher: &IgnoreMatcher,
    glob: &GlobMatcher,
    allow_dot: bool,
    out: &mut Matches,
    cancellation: &CancellationToken,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        if cancellation.is_cancelled() { return; }
        let is_dir = match entry.file_type() {
            Ok(ft) => ft.is_dir(),
            Err(_) => continue,
        };
        let path = entry.path();
        if is_dir {
            let name = entry.file_name();
            if !matcher.should_prune(&name.to_string_lossy(), &path) {
                collect_matches(&path, base, matcher, glob, allow_dot, out, cancellation);
            }
            continue;
        }

        let Some(rel) = to_rel_posix(&path, base) else {
            continue;
        };
        if !glob.is_match(&rel) || !dot_ok(&rel, allow_dot) {
            continue;
        }
        // Ignored matches never enter the result. Resolve containment only
        // for the remaining candidates, including any returned symlinks.
        if matcher.is_ignored(&path, false) || resolve_safe_path(&rel, base, false).is_err() {
            continue;
        }
        out.push(rel);
    }
}

#[async_trait]
impl Tool for Glob {
    fn name(&self) -> &'static str {
        "glob"
    }

    fn description(&self) -> String {
        "Find files matching a glob pattern within the project. Supports patterns like **/*.ts (all TypeScript files), src/**/*.test.ts (test files in src), *.json (JSON files in root). Returns a sorted list of matching file paths. Use this to discover files before reading them, or to understand the project structure.".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob pattern to match" },
                "path": { "type": "string", "description": "Subdirectory to search in. Default: work-dir root" }
            },
            "required": ["pattern"]
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "Newline-separated list of matched file paths relative to work-dir" }
            }
        }))
    }

    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, config, CancellationToken::new()).await
    }
    async fn call_with_context(&self, args: Value, config: &AppConfig, _session: &SessionState, ctx: &ToolRequestContext) -> ToolResult {
        self.run(args, config, ctx.cancellation.child_token()).await
    }
}

impl Glob {
    async fn run(&self, args: Value, config: &AppConfig, cancellation: CancellationToken) -> ToolResult {
        let _guard = cancellation.clone().drop_guard();
        if cancellation.is_cancelled() { return ToolResult::error("Glob cancelled"); }
        let Some(pattern) = arg_str(&args, "pattern") else {
            return ToolResult::error("pattern must be a string");
        };

        // An empty `path` is falsy in the TS and falls back to the work dir.
        let base_path = match arg_str(&args, "path").filter(|p| !p.is_empty()) {
            Some(p) => match resolve_safe_path(p, &config.work_dir, false) {
                Ok(p) => p,
                Err(e) => return ToolResult::error(e),
            },
            None => config.work_dir.clone(),
        };

        // fast-glob treats an unparseable pattern (e.g. an unclosed bracket) as a
        // literal rather than erroring; the common outcome is no match.
        let glob = match GlobBuilder::new(pattern).literal_separator(true).build() {
            Ok(g) => g.compile_matcher(),
            Err(_) => return ToolResult::text("No files found matching pattern."),
        };
        let allow_dot = pattern_allows_dot(pattern);

        let blocking_config = config.clone();
        let token = cancellation.clone();
        let permit=match config.scan_scheduler.acquire(1,&token).await {
            Ok(permit)=>permit,Err(error)=>return ToolResult::error(error),
        };
        let matches = match tokio::task::spawn_blocking(move || {
            let _permit=permit;
            let matcher = build_ignore(&blocking_config);
            let mut files = Matches { paths: BinaryHeap::new(), total: 0, limit: entry_budget(&blocking_config) };
            // fast-glob does not sandbox its `cwd`: patterns like
            // "../../etc/passwd" or absolute patterns can match outside of
            // `basePath`. Re-validate every match against the boundary so glob
            // can't be used to bypass resolveSafePath. The walk also applies the
            // shared ignore policy.
            collect_matches(
                &base_path,
                &base_path,
                &matcher,
                &glob,
                allow_dot,
                &mut files,
                &token,
            );
            files
        })
        .await
        {
            Ok(files) => files,
            Err(e) => return ToolResult::error(e.to_string()),
        };

        if cancellation.is_cancelled() { return ToolResult::error("Glob cancelled"); }
        if matches.total == 0 {
            return ToolResult::text("No files found matching pattern.");
        }

        let items = matches.paths.into_sorted_vec();
        let dropped = matches.total.saturating_sub(items.len());
        let mut text = items.join("\n");
        if dropped > 0 {
            write!(
                text,
                "\n\n(showing {} of {} matches — narrow the pattern or point \"path\" at a subdirectory)",
                items.len(),
                items.len() + dropped
            ).unwrap();
        }
        ToolResult::text(text).with_truncation(dropped > 0)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ignore_filter_keeps_the_containment_check_for_returned_matches() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("keep.rs"), "").unwrap();
        std::fs::write(root.join("skip.rs"), "").unwrap();
        std::fs::write(root.join(".gitignore"), "skip.rs\n").unwrap();
        let outside = parent.path().join("other.rs");
        std::fs::write(&outside, "").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("external.rs")).unwrap();
        std::os::unix::fs::symlink("keep.rs", root.join("inside.rs")).unwrap();
        let config = crate::config::default_config(root);

        let result = Glob.run(json!({"pattern":"**/*.rs"}), &config, CancellationToken::new()).await;

        assert!(!result.is_error);
        assert_eq!(result.joined_text(), "inside.rs\nkeep.rs");
    }
}
