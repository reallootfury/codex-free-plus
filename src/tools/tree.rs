use async_trait::async_trait;
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::fmt::Write as _;
use std::path::Path;

use crate::exec_sessions::SessionState;
use crate::ignore_rules::{IgnoreMatcher, build_ignore};
use crate::output_budget::tree_node_budget;
use crate::safe_path::resolve_safe_path;
use crate::tool::{Tool, ToolRequestContext, arg_f64, arg_str};
use crate::types::{AppConfig, ToolResult};
use tokio_util::sync::CancellationToken;

pub struct Tree;

#[async_trait]
impl Tool for Tree {
    fn name(&self) -> &'static str {
        "tree"
    }

    fn description(&self) -> String {
        "Show the project directory structure as an ASCII tree. Automatically ignores common directories (node_modules, .git, dist, __pycache__). Use this first to understand the project layout before diving into specific files. Depth defaults to 3 and the walk stops at a node budget, so point 'path' at a subdirectory rather than asking for a deep tree of the whole repo.".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory path relative to work-dir. Default: root" },
                "depth": { "type": "number", "description": "Max depth to traverse. Default: 3" }
            }
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "ASCII tree representation of directory structure" }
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

impl Tree {
    async fn run(&self, args: Value, config: &AppConfig, cancellation: CancellationToken) -> ToolResult {
        let _guard = cancellation.clone().drop_guard();
        if cancellation.is_cancelled() { return ToolResult::error("Tree walk cancelled"); }
        let root_path = match arg_str(&args, "path").filter(|s| !s.is_empty()) {
            Some(p) => match resolve_safe_path(p, &config.work_dir, false) {
                Ok(resolved) => resolved,
                Err(e) => return ToolResult::error(e),
            },
            None => config.work_dir.clone(),
        };
        let max_depth = arg_f64(&args, "depth").unwrap_or(config.tree.default_depth as f64);
        let node_budget = tree_node_budget(config);
        let blocking_config = config.clone();
        let token = cancellation.clone();
        let permit=match config.scan_scheduler.acquire(1,&token).await {
            Ok(permit)=>permit,Err(error)=>return ToolResult::error(error),
        };
        let mut state = match tokio::task::spawn_blocking(move || {
            let _permit=permit;
            let ig = build_ignore(&blocking_config);
            let mut state = WalkState {
                text: String::from("."),
                remaining: node_budget,
                stopped: false,
            };
            build_tree(&root_path, &mut String::new(), 0, max_depth, &ig, &mut state, &token)?;
            Ok::<WalkState, String>(state)
        })
        .await
        {
            Ok(Ok(state)) => state,
            Ok(Err(e)) => return ToolResult::error(e),
            Err(e) => return ToolResult::error(e.to_string()),
        };

        if state.stopped {
            write!(
                state.text,
                "\n\n(stopped at {} nodes \u{2014} lower \"depth\" or point \"path\" at a subdirectory)",
                node_budget - state.remaining,
            ).unwrap();
        }
        ToolResult::text(state.text).with_truncation(state.stopped)
    }
}

/// Walk state shared across the recursion. `remaining` is a whole-tree budget
/// rather than a per-directory one, so a single enormous directory cannot starve
/// its siblings out of the output without the result saying so.
struct WalkState {
    text: String,
    remaining: usize,
    stopped: bool,
}

#[derive(Eq, PartialEq)]
struct Entry {
    name: String,
    is_dir: bool,
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        (!self.is_dir, &self.name).cmp(&(!other.is_dir, &other.name))
    }
}
impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

fn build_tree(
    dir_path: &Path,
    prefix: &mut String,
    depth: usize,
    max_depth: f64,
    ig: &IgnoreMatcher,
    state: &mut WalkState,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    if cancellation.is_cancelled() { return Err("Tree walk cancelled".into()); }
    if (depth as f64) >= max_depth || state.stopped {
        return Ok(());
    }

    let rd = std::fs::read_dir(dir_path).map_err(|e| e.to_string())?;
    let mut filtered = Vec::new();
    let mut child_path = dir_path.to_path_buf();
    let limit = state.remaining;
    let compact_at = limit.saturating_mul(2).max(1);
    let mut total = 0usize;
    for entry in rd {
        if cancellation.is_cancelled() { return Err("Tree walk cancelled".into()); }
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().into_string()
            .unwrap_or_else(|name| name.to_string_lossy().into_owned());
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        child_path.push(&name);
        // Directories the walk should never descend are also never shown; a file
        // the ignore policy hides is dropped the same way.
        let keep = if is_dir {
            !ig.should_prune(&name, &child_path)
        } else {
            !ig.is_ignored(&child_path, false)
        };
        child_path.pop();
        if keep {
            total = total.saturating_add(1);
            if limit != 0 {
                filtered.push(Entry { name, is_dir });
                if filtered.len() >= compact_at && filtered.len() > limit {
                    filtered.select_nth_unstable(limit);
                    filtered.truncate(limit);
                }
            }
        }
    }

    if filtered.len() > limit {
        filtered.select_nth_unstable(limit);
        filtered.truncate(limit);
    }
    filtered.sort_unstable();
    let len = filtered.len();
    for (i, entry) in filtered.iter().enumerate() {
        if cancellation.is_cancelled() { return Err("Tree walk cancelled".into()); }
        if state.remaining == 0 {
            state.stopped = true;
            return Ok(());
        }

        let is_last = i == total - 1;
        let connector = if is_last {
            "\u{2514}\u{2500}\u{2500} "
        } else {
            "\u{251c}\u{2500}\u{2500} "
        };
        let child_prefix = if is_last { "    " } else { "\u{2502}   " };

        state.text.push('\n');
        state.text.push_str(prefix);
        state.text.push_str(connector);
        state.text.push_str(&entry.name);
        state.remaining -= 1;

        if entry.is_dir {
            state.text.push('/');
            let previous_len = prefix.len();
            prefix.push_str(child_prefix);
            child_path.push(&entry.name);
            build_tree(
                &child_path,
                prefix,
                depth + 1,
                max_depth,
                ig,
                state,
                cancellation,
            )?;
            child_path.pop();
            prefix.truncate(previous_len);
            if state.stopped {
                return Ok(());
            }
        }
    }

    if len < total { state.stopped = true; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tree_preserves_sibling_prefixes_and_truncation_footer() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("a")).unwrap();
        std::fs::create_dir(root.path().join("b")).unwrap();
        for path in ["a/zeta.txt", "a/alpha.txt", "z.txt"] {
            std::fs::write(root.path().join(path), "").unwrap();
        }
        let mut config = crate::config::default_config(root.path().to_owned());
        config.output.max_tree_nodes = Some(4);

        let result = Tree.run(json!({}), &config, CancellationToken::new()).await;

        assert!(!result.is_error);
        assert_eq!(result.audit.truncated, Some(true));
        assert_eq!(result.joined_text(),
            ".\n├── a/\n│   ├── alpha.txt\n│   └── zeta.txt\n├── b/\n\n(stopped at 4 nodes — lower \"depth\" or point \"path\" at a subdirectory)");
    }
}
