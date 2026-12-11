use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BinaryHeap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::exec_sessions::SessionState;
use crate::ignore_rules::{IgnoreMatcher, build_ignore};
use crate::output_budget::entry_budget;
use crate::safe_path::resolve_safe_path;
use crate::tool::{Tool, ToolRequestContext, arg_str};
use crate::types::{AppConfig, ToolResult};
use tokio_util::sync::CancellationToken;

pub struct ListDirectory;

// Most directories fit within the response cap. Sort once in that case;
// only build a heap when enumeration actually exceeds the retained limit.
enum EntrySelection<T: Ord> {
    Pending { limit: usize, entries: Vec<T> },
    Bounded(BinaryHeap<T>),
}

impl<T: Ord> EntrySelection<T> {
    fn new(limit: usize) -> Self {
        Self::Pending { limit, entries: Vec::new() }
    }

    fn push(&mut self, item: T) {
        match self {
            Self::Pending { limit, entries } if *limit == 0 || entries.len() < *limit => entries.push(item),
            Self::Pending { entries, .. } => {
                let mut heap = BinaryHeap::from(std::mem::take(entries));
                if heap.peek().is_some_and(|last| &item < last) {
                    *heap.peek_mut().unwrap() = item;
                }
                *self = Self::Bounded(heap);
            }
            Self::Bounded(heap) => {
                if heap.peek().is_some_and(|last| &item < last) {
                    *heap.peek_mut().unwrap() = item;
                }
            }
        }
    }

    fn into_sorted_vec(self) -> Vec<T> {
        match self {
            Self::Bounded(heap) => heap.into_sorted_vec(),
            Self::Pending { mut entries, .. } => {
                entries.sort_unstable();
                entries
            }
        }
    }
}

#[async_trait]
impl Tool for ListDirectory {
    fn name(&self) -> &'static str {
        "list_directory"
    }

    fn description(&self) -> String {
        "List all files and subdirectories in a directory with their type (file/dir) and size. Returns tab-separated lines. Use this to inspect a specific directory's contents in detail, unlike tree which shows the full hierarchy.".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory path relative to work-dir, or an absolute path in a locally configured readOnlyRoots directory. Default: root" }
            }
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "Tab-separated lines of 'type\\tsize\\tname' for each directory entry" }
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

impl ListDirectory {
    async fn run(&self, args: Value, config: &AppConfig, cancellation: CancellationToken) -> ToolResult {
        let _guard = cancellation.clone().drop_guard();
        if cancellation.is_cancelled() { return ToolResult::error("Directory listing cancelled"); }
        // Treat an empty-string path the same as an absent one (TS falsy check).
        let requested = arg_str(&args, "path").filter(|s| !s.is_empty()).map(str::to_owned);

        // One blocking task, rather than dispatching one async filesystem
        // operation per entry. Keep only the lexicographically first K names.
        let config = config.clone();
        let token = cancellation.clone();
        let permit=match config.scan_scheduler.acquire(1,&token).await {
            Ok(permit)=>permit,Err(error)=>return ToolResult::error(error),
        };
        match tokio::task::spawn_blocking(move || {
            let _permit=permit;
            let dir_path: PathBuf = match requested.as_deref() {
                Some(p) => match resolve_safe_path(p, &config.work_dir, false) {
                    Ok(resolved) => resolved,
                    Err(e) if config.read_only_roots.is_empty() => return Err(e),
                    Err(_) => {
                        let dir = crate::safe_path::open_reference_dir(p, &config.work_dir, &config.read_only_roots)?;
                        return list_reference_contents(&dir, entry_budget(&config), &token);
                    }
                },
                None => config.work_dir.clone(),
            };
            let ig = build_ignore(&config);
            list_contents(&dir_path, &ig, entry_budget(&config), &token)
        }).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => ToolResult::error(error),
            Err(error) => ToolResult::error(error.to_string()),
        }
    }
}

fn list_contents(
    dir_path: &Path,
    matcher: &IgnoreMatcher,
    limit: usize,
    token: &CancellationToken,
) -> Result<ToolResult, String> {
    let target_ignored = matcher.is_ignored(dir_path, true);
    let mut entries = EntrySelection::new(limit);
    let mut total = 0usize;
    // A directory entry only changes the last component. Reuse the buffer
    // for ignore checks and fetch metadata only for retained files.
    let mut child_path = dir_path.join("_");
    for entry in std::fs::read_dir(dir_path).map_err(|e| e.to_string())? {
        if token.is_cancelled() {
            return Err("Directory listing cancelled".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().into_string()
            .unwrap_or_else(|name| name.to_string_lossy().into_owned());
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if !target_ignored {
            child_path.set_file_name(&name);
            if matcher.is_ignored(&child_path, is_dir) {
                continue;
            }
        }
        total = total.saturating_add(1);
        let item = (name, is_dir);
        entries.push(item);
    }
    let entries = entries.into_sorted_vec();
    let retained = entries.len();
    if retained == 0 {
        return Ok(ToolResult::text("Directory is empty."));
    }

    let mut text = String::new();
    for (name, is_dir) in entries {
        if token.is_cancelled() {
            return Err("Directory listing cancelled".into());
        }
        if !text.is_empty() {
            text.push('\n');
        }
        if is_dir {
            write!(text, "dir\t-\t{name}/").unwrap();
            continue;
        }
        child_path.set_file_name(&name);
        let meta = std::fs::symlink_metadata(&child_path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            write!(text, "link\t-\t{name}").unwrap();
        } else {
            text.push_str("file\t");
            write_size(&mut text, meta.len());
            write!(text, "\t{name}").unwrap();
        }
    }
    let truncated = total > retained;
    if truncated {
        write!(text, "\n\n(showing {retained} of {total} entries \u{2014} use glob for a filtered view)").unwrap();
    }
    Ok(ToolResult::text(text).with_truncation(truncated))
}

// Use the pinned directory for both enumeration and retained metadata; never
// reopen an external reference through an ambient absolute path.
fn list_reference_contents(
    dir: &cap_std::fs::Dir,
    limit: usize,
    token: &CancellationToken,
) -> Result<ToolResult, String> {
    let mut entries = EntrySelection::new(limit);
    let mut total = 0usize;
    for entry in dir.entries().map_err(|e| e.to_string())? {
        if token.is_cancelled() { return Err("Directory listing cancelled".into()); }
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let is_dir = entry.file_type().map_err(|e| e.to_string())?.is_dir();
        total = total.saturating_add(1);
        // Keep raw names as well as their display spelling for safe metadata
        // lookup, including non-UTF-8 names on Unix.
        let item = (name.to_string_lossy().into_owned(), name, is_dir);
        entries.push(item);
    }
    let entries = entries.into_sorted_vec();
    let retained = entries.len();
    if retained == 0 { return Ok(ToolResult::text("Directory is empty.")); }
    let mut text = String::new();
    for (name, raw, is_dir) in entries {
        if token.is_cancelled() { return Err("Directory listing cancelled".into()); }
        if !text.is_empty() { text.push('\n'); }
        if is_dir {
            write!(text, "dir\t-\t{name}/").unwrap();
            continue;
        }
        let meta = dir.symlink_metadata(&raw).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            write!(text, "link\t-\t{name}").unwrap();
        } else {
            text.push_str("file\t");
            write_size(&mut text, meta.len());
            write!(text, "\t{name}").unwrap();
        }
    }
    let truncated = total > retained;
    if truncated {
        write!(text, "\n\n(showing {retained} of {total} entries)").unwrap();
    }
    Ok(ToolResult::text(text).with_truncation(truncated))
}

fn write_size(output: &mut String, bytes: u64) {
    if bytes < 1024 {
        write!(output, "{bytes}B").unwrap();
    } else if bytes < 1024 * 1024 {
        write!(output, "{:.1}KB", bytes as f64 / 1024.0).unwrap();
    } else {
        write!(output, "{:.1}MB", bytes as f64 / (1024.0 * 1024.0)).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heap_reference<T: Ord>(input: impl IntoIterator<Item=T>, limit: usize) -> Vec<T> {
        let mut heap = BinaryHeap::new();
        for item in input {
            if limit == 0 || heap.len() < limit {
                heap.push(item);
            } else if heap.peek().is_some_and(|last| &item < last) {
                *heap.peek_mut().unwrap() = item;
            }
        }
        heap.into_sorted_vec()
    }

    fn select_entries<T: Ord>(input: impl IntoIterator<Item=T>, limit: usize) -> Vec<T> {
        let mut selection = EntrySelection::new(limit);
        for item in input {
            selection.push(item);
        }
        selection.into_sorted_vec()
    }

    #[test]
    fn bounded_entry_selection_matches_full_sort_and_heap() {
        for count in [0, 1, 10, 1000] {
            let input: Vec<_> = (0..count).map(|i| ((i * 7919) % 97, i % 2 == 0)).collect();
            for limit in [0, 1, 5, 97, 1000, 1001] {
                let mut expected = input.clone();
                expected.sort_unstable();
                if limit != 0 { expected.truncate(limit); }
                for values in [input.clone(), input.iter().rev().copied().collect()] {
                    assert_eq!(select_entries(values.clone(), limit), expected);
                    assert_eq!(heap_reference(values, limit), expected);
                }
            }
        }
    }

    #[test]
    #[ignore = "explicit local performance benchmark"]
    fn directory_selection_benchmark() {
        use std::time::Instant;
        for (count, limit, repetitions) in [(512usize, 1000, 100), (50_000, 1000, 10)] {
            let input: Vec<_> = (0..count).map(|i| (format!("file-{:08}.rs", i.wrapping_mul(7919) % count), i % 5 == 0)).collect();
            let expected = heap_reference(input.clone(), limit);
            let mut baseline = Vec::new();
            let mut optimized = Vec::new();
            for round in 0..8 {
                let mut times = [0.0; 2];
                for _ in 0..repetitions {
                    for algorithm in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let items = input.clone();
                        let start = Instant::now();
                        let result = if algorithm == 0 { heap_reference(items, limit) } else { select_entries(items, limit) };
                        times[algorithm] += start.elapsed().as_secs_f64() * 1000.0;
                        assert_eq!(result, expected);
                        std::hint::black_box(result);
                    }
                }
                if round > 0 { baseline.push(times[0]); optimized.push(times[1]); }
            }
            baseline.sort_by(f64::total_cmp);
            optimized.sort_by(f64::total_cmp);
            println!("entries={count}, limit={limit}, repetitions={repetitions}: heap median {:.3} ms, adaptive median {:.3} ms; heap {:?}, adaptive {:?}", baseline[3], optimized[3], baseline, optimized);
        }
    }

    #[cfg(unix)]
    #[test]
    fn listing_keeps_sorted_types_sizes_and_exact_truncation() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("a-dir")).unwrap();
        std::os::unix::fs::symlink("missing", root.path().join("b-link")).unwrap();
        std::fs::write(root.path().join("c-file"), [b'a'; 1536]).unwrap();
        std::fs::write(root.path().join("z-file"), "tail").unwrap();
        std::fs::write(root.path().join(".gitignore"), "skip.tmp\n.gitignore\n").unwrap();
        std::fs::write(root.path().join("skip.tmp"), "ignored").unwrap();
        let config = crate::config::default_config(root.path().to_path_buf());
        let result = list_contents(root.path(), &build_ignore(&config), 3, &CancellationToken::new()).unwrap();
        assert_eq!(
            result.joined_text(),
            "dir\t-\ta-dir/\nlink\t-\tb-link\nfile\t1.5KB\tc-file\n\n(showing 3 of 4 entries \u{2014} use glob for a filtered view)",
        );
        assert_eq!(result.audit.truncated, Some(true));
    }
}
