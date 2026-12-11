//! Explicitly allowlisted mixed read-only batch. Never dispatch arbitrary tools.
use super::{
    glob::Glob, grep::Grep, list_directory::ListDirectory, read_file::ReadFile, tree::Tree,
};
use crate::{
    exec_sessions::SessionState,
    output_budget::{enforce_tool_result_budget, tool_output_token_budget},
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub struct InspectBatch;
pub(super) fn select(name: &str) -> Option<Box<dyn Tool>> {
    Some(match name {
        "read_file" => Box::new(ReadFile),
        "grep" => Box::new(Grep),
        "glob" => Box::new(Glob),
        "tree" => Box::new(Tree),
        "list_directory" => Box::new(ListDirectory),
        "project_overview" => Box::new(super::project_overview::ProjectOverview),
        "analyze_log" => Box::new(super::analyze_log::AnalyzeLog),
        "project_context" => Box::new(super::project_context::ProjectContext),
        "compare_files" => Box::new(super::project_context::CompareFiles),
        _ => return None,
    })
}

#[async_trait]
impl Tool for InspectBatch {
    fn name(&self) -> &'static str {
        "inspect_batch"
    }
    fn description(&self) -> String {
        "Run up to 16 read-only operations (read_file, grep, glob, tree, list_directory, project_overview, analyze_log, project_context, compare_files) in one request. Optional depends_on lists earlier one-based operations. Opt-in shared_snapshots retains first-observed context/comparison bytes within this batch, up to 8 MiB, also reusable by subsequent read_file operations. Persistent context enrollment requires a separate call. No shell, write, network, nested batch or project selection.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"shared_snapshots":{"type":"boolean","description":"Reuse first-observed context and comparison file bytes within this batch only, bounded to 8 MiB."},"operations":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"object","properties":{"tool":{"enum":["read_file","grep","glob","tree","list_directory","project_overview","analyze_log","project_context","compare_files"]},"args":{"type":"object"},"depends_on":{"type":"array","maxItems":15,"items":{"type":"integer","minimum":1,"maximum":15},"description":"Earlier operation numbers (one-based). Failed prerequisites skip this operation."}},"required":["tool","args"],"additionalProperties":false}}},"required":["operations"],"additionalProperties":false})
    }
    async fn call(&self, args: Value, config: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, config, None, CancellationToken::new()).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        config: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(
            args,
            config,
            Some(ctx.clone()),
            ctx.cancellation.child_token(),
        )
        .await
    }
}

async fn run(
    mut args: Value,
    config: &AppConfig,
    context: Option<ToolRequestContext>,
    token: CancellationToken,
) -> ToolResult {
    let _guard = token.clone().drop_guard();
    let Some(Value::Array(operations)) = args.as_object_mut().and_then(|o| o.remove("operations")) else {
        return ToolResult::error("operations must be an array");
    };
    if operations.is_empty() || operations.len() > 16 {
        return ToolResult::error("Supply 1 to 16 operations");
    }
    let mut jobs = Vec::with_capacity(operations.len());
    for (i, mut op) in operations.into_iter().enumerate() {
        let name = op.get("tool").and_then(Value::as_str).unwrap_or("");
        let Some(tool) = select(name) else {
            return ToolResult::error("Unsupported batch tool");
        };
        let name = tool.name();
        let Some(params @ Value::Object(_)) = op.as_object_mut().and_then(|o| o.remove("args")) else {
            return ToolResult::error("Each operation needs an args object");
        };
        if name=="project_context" && params["sync_delta"]==true {
            return ToolResult::error("Persistent snapshot enrollment requires a separate project_context call");
        }
        if name == "grep" && params.get("workers").is_some_and(|v| v.as_u64() != Some(1)) {
            return ToolResult::error("Batch grep must use workers=1");
        }
        let mut deps = Vec::new();
        if let Some(value) = op.get("depends_on") {
            let Some(array) = value.as_array().filter(|a| a.len() <= 15) else {
                return ToolResult::error(
                    "depends_on must be an array of earlier operation numbers",
                );
            };
            for dep in array {
                let Some(n) = dep.as_u64().filter(|n| *n >= 1 && *n <= i as u64) else {
                    return ToolResult::error(
                        "Dependencies must refer to earlier one-based operations",
                    );
                };
                deps.push(n as usize - 1);
            }
        }
        jobs.push(Some((tool, params, deps)));
    }
    let count = jobs.len();
    let total = tool_output_token_budget(config);
    let share = total.saturating_sub(48 * count as u64) / count as u64;
    if share < 128 {
        return ToolResult::error("Output budget too small; request fewer operations");
    }
    let mut sub = config.clone();
    if args["shared_snapshots"]==true{
        sub.inspection_snapshots=Some(Arc::new(super::project_context::SharedSnapshots::new(config.work_dir.clone())));
    }
    sub.output.max_tool_output_tokens = Some(share);
    let sub = Arc::new(sub);
    let mut tasks = JoinSet::new();
    let mut results: Vec<Option<(&str, ToolResult)>> = vec![None; count];
    let concurrency = crate::resource_pressure::recommended(
        config
            .performance
            .batch_jobs
            .min(config.scan_scheduler.slots()),
        config.performance.adaptive_workers,
    );
    loop {
        if token.is_cancelled() {
            return ToolResult::error("Batch cancelled");
        }
        while tasks.len() < concurrency {
            // Explicit shared snapshots permit one worker to process ready
            // inspections of the same file. No reordering across dependencies.
            if sub.inspection_snapshots.is_some() {
                use super::project_context::{shared_group_key, run_shared_group};
                let mut groups = std::collections::BTreeMap::<&str, Vec<usize>>::new();
                for (i, job) in jobs.iter().enumerate() {
                    if let Some((tool, params, deps)) = job
                        && deps.iter().all(|d| results[*d].as_ref().is_some_and(|(_,r)| !r.is_error))
                        && let Some(key) = shared_group_key(tool.name(), params) {
                        groups.entry(key).or_default().push(i);
                    }
                }
                let group = groups.into_iter().filter(|(path,g)| g.len() >= 2 && (
                    g.iter().any(|i|jobs[*i].as_ref().unwrap().0.name()!="read_file") ||
                    sub.inspection_snapshots.as_ref().is_some_and(|cache|cache.contains(&sub,path))
                )).map(|(_,g)|g).min_by_key(|g| g[0]);
                if let Some(group) = group {
                    let ops: Vec<_> = group.iter().map(|i| {
                        let (tool, params, _) = jobs[*i].take().unwrap();
                        (tool.name(), params)
                    }).collect();
                    let names: Vec<_> = ops.iter().map(|(name,_)| *name).collect();
                    let fused = run_shared_group(ops, &sub, token.child_token()).await;
                    if token.is_cancelled() { return ToolResult::error("Batch cancelled"); }
                    for ((i,name),mut result) in group.into_iter().zip(names).zip(fused) {
                        enforce_tool_result_budget(&mut result,share);
                        results[i]=Some((name,result));
                    }
                    continue;
                }
            }
            // Only fuse ready queries whose prerequisites have succeeded.
            // Incompatible requests continue through the ordinary dispatcher.
            let ready: Vec<_> = jobs.iter().enumerate().filter_map(|(i,job)|{
                let (tool,_,deps)=job.as_ref()?;
                (tool.name()=="grep" && deps.iter().all(|d|results[*d].as_ref().is_some_and(|(_,r)|!r.is_error)))
                    .then_some(i)
            }).collect();
            if ready.len()>=2 {
                let queries: Vec<_> = ready.iter().map(|&i| &jobs[i].as_ref().unwrap().1).collect();
                if let Some(fused)=Grep::fused_file_queries(&queries,&sub,token.child_token()).await {
                    if token.is_cancelled(){return ToolResult::error("Batch cancelled");}
                    for (i,mut result) in ready.into_iter().zip(fused){
                        jobs[i].take();
                        enforce_tool_result_budget(&mut result,share);
                        results[i]=Some(("grep",result));
                    }
                    continue;
                }
                // Preserve the whole-batch fast path, but when it cannot
                // fuse, admit compatible zero-context searches among ready jobs.
                // Dependencies remain a prerequisite, not a grouping hint.
                let mut groups=std::collections::BTreeMap::<_,Vec<usize>>::new();
                for (&i, &query) in ready.iter().zip(&queries) {
                    if let Some(key)=Grep::compatible_group_key(query){groups.entry(key).or_default().push(i);}
                }
                let groups: Vec<_> = groups.into_values().filter(|g| g.len() > 1).collect();
                let mut fused_any=false;
                for indices in groups {
                    let queries: Vec<_> = indices.iter().map(|&i| &jobs[i].as_ref().unwrap().1).collect();
                    if let Some(fused)=Grep::fused_file_queries(&queries,&sub,token.child_token()).await{
                        if token.is_cancelled(){return ToolResult::error("Batch cancelled");}
                        for (i,mut result) in indices.into_iter().zip(fused){
                            jobs[i].take();
                            enforce_tool_result_budget(&mut result,share);
                            results[i]=Some(("grep",result));
                        }
                        fused_any=true;
                    }
                }
                if fused_any{continue;}
            }
            let Some(i) = jobs.iter().position(|job| {
                job.as_ref()
                    .is_some_and(|(_, _, deps)| deps.iter().all(|d| results[*d].is_some()))
            }) else {
                break;
            };
            let (tool, params, deps) = jobs[i].take().unwrap();
            if deps
                .iter()
                .any(|d| results[*d].as_ref().unwrap().1.is_error)
            {
                results[i] = Some((
                    tool.name(),
                    ToolResult::error("Skipped: prerequisite operation failed"),
                ));
                continue;
            }
            let config = Arc::clone(&sub);
            let context = context.clone().map(|mut c| {
                c.cancellation = token.child_token();
                c
            });
            tasks.spawn(async move {
                let session = SessionState::new();
                let config =
                    match crate::output_budget::inspection_config(&config, tool.name(), &params) {
                        Ok(c) => c,
                        Err(e) => return (i, tool.name(), ToolResult::error(e)),
                    };
                let mut result = if let Some(c) = context {
                    tool.call_with_context(params, &config, &session, &c).await
                } else {
                    tool.call(params, &config, &session).await
                };
                enforce_tool_result_budget(&mut result, share);
                (i, tool.name(), result)
            });
        }
        match tokio::select! {_=token.cancelled()=>return ToolResult::error("Batch cancelled"),r=tasks.join_next()=>r}
        {
            Some(Ok((i, name, result))) => results[i] = Some((name, result)),
            Some(Err(e)) => return ToolResult::error(format!("Batch worker failed: {e}")),
            None => break,
        }
    }
    let mut out = String::new();
    let mut truncated = false;
    let mut error = false;
    for (i, item) in results.into_iter().enumerate() {
        let (name, result) = item.expect("all jobs complete");
        if i > 0 {
            out.push_str("\n\n")
        }
        out.push_str(&format!("--- Operation {}: {} ---\n", i + 1, name));
        if result.is_error {
            error = true;
            out.push_str("ERROR: ")
        }
        truncated |= result.audit.truncated == Some(true);
        result.append_text_to(&mut out);
    }
    let mut result = ToolResult::text(out).with_truncation(truncated);
    result.is_error = error;
    enforce_tool_result_budget(&mut result, total);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn interleaved_exact_searches_fuse_inside_mixed_inspection(){
        let root=tempfile::tempdir().unwrap();
        for group in ["a","b"]{std::fs::create_dir(root.path().join(group)).unwrap();std::fs::write(root.path().join(group).join("f"),"alpha\nbeta\n").unwrap();}
        let cfg=crate::config::default_config(root.path().to_path_buf());
        let ops=json!([
            {"tool":"grep","args":{"path":"a","pattern":"alpha","filesOnly":true}},
            {"tool":"grep","args":{"path":"b","pattern":"beta","filesOnly":true}},
            {"tool":"grep","args":{"path":"a","pattern":"beta","filesOnly":true}},
            {"tool":"grep","args":{"path":"b","pattern":"alpha","filesOnly":true}},
            {"tool":"read_file","args":{"path":"a/f","limit":1},"depends_on":[1,4]}
        ]);
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let result=InspectBatch.call(json!({"operations":ops}),&cfg,&SessionState::new()).await;
        assert!(!result.is_error,"{}",result.joined_text());
        let output=result.joined_text();
        assert!(output.contains("--- Operation 1: grep ---\na/f\n\n--- Operation 2: grep ---\nb/f\n\n--- Operation 3: grep ---\na/f\n\n--- Operation 4: grep ---\nb/f"),"{output}");
        assert!(output.contains("alpha"));
        assert_eq!(cfg.scan_scheduler.queue_snapshot().1-before,3);
    }
    #[tokio::test]
    async fn repeated_shared_file_inspections_fuse_without_skipping_policy() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), "hello").unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let before = cfg.scan_scheduler.queue_snapshot().1;
        let result = InspectBatch.call(json!({"shared_snapshots":true,"operations":[
            {"tool":"project_context","args":{"files":[{"path":"a"}]}},
            {"tool":"compare_files","args":{"left":"a","right":"a"}},
            {"tool":"project_context","args":{"files":[{"path":"a"}],"output_tokens":1}},
            {"tool":"compare_files","args":{"left":"a","right":"a"},"depends_on":[3]},
            {"tool":"compare_files","args":{"left":"a","right":"a"},"depends_on":[1,2]}
        ]}), &cfg, &SessionState::new()).await;
        let text = result.joined_text();
        assert!(result.is_error, "{text}");
        assert_eq!(text.matches("\"equal\":true").count(), 2, "{text}");
        assert!(text.contains("output_tokens must be an integer of at least 128"), "{text}");
        assert!(text.contains("Skipped: prerequisite operation failed"), "{text}");
        assert_eq!(cfg.scan_scheduler.queue_snapshot().1-before, 2);
    }
    #[tokio::test]
    async fn shared_read_pages_match_independent_reads_and_use_one_admission() {
        let root=tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"),b"alpha\r\n\xc3\xa9\n\xff\nlast").unwrap();
        let cfg=crate::config::default_config(root.path().to_path_buf());
        let operations=json!([
            {"tool":"project_context","args":{"files":[{"path":"a"}]}},
            {"tool":"read_file","args":{"path":"a","byte_offset":7,"byte_limit":4},"depends_on":[1]},
            {"tool":"read_file","args":{"path":"a","offset":1,"limit":2},"depends_on":[1]},
            {"tool":"read_file","args":{"path":"a","offset":9,"count_total":false},"depends_on":[1]},
            {"tool":"read_file","args":{"path":"a","byte_offset":0,"byte_limit":0},"depends_on":[1]}
        ]);
        let session=SessionState::new();
        let normal=InspectBatch.call(json!({"operations":operations}),&cfg,&session).await;
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let shared=InspectBatch.call(json!({"operations":operations,"shared_snapshots":true}),&cfg,&session).await;
        assert_eq!(shared.joined_text(),normal.joined_text());
        assert_eq!(shared.is_error,normal.is_error);
        assert_eq!(shared.audit.truncated,normal.audit.truncated);
        assert_eq!(cfg.scan_scheduler.queue_snapshot().1-before,2);
    }
    #[tokio::test]
    async fn indexed_shared_snapshot_pages_match_independent_reads(){
        let root=tempfile::tempdir().unwrap();
        let mut bytes=b"abc\r\n\xc3\xa9\n\xff\n".repeat(24000);bytes.extend_from_slice(b"last\n");
        std::fs::write(root.path().join("a"),bytes).unwrap();
        let cfg=crate::config::default_config(root.path().to_path_buf());let session=SessionState::new();
        let mut ops=vec![json!({"tool":"project_context","args":{"files":[{"path":"a"}],"preview_bytes":0}})];
        for (offset,total) in [(0,true),(16383,true),(24000,false),(71999,true),(72001,true),(90000,false)]{
            ops.push(json!({"tool":"read_file","args":{"path":"a","offset":offset,"limit":2,"count_total":total},"depends_on":[1]}));
        }
        let normal=InspectBatch.call(json!({"operations":ops}),&cfg,&session).await;
        let shared=InspectBatch.call(json!({"operations":ops,"shared_snapshots":true}),&cfg,&session).await;
        assert!(!normal.is_error,"{}",normal.joined_text());assert_eq!(shared.joined_text(),normal.joined_text());assert_eq!(shared.audit.truncated,normal.audit.truncated);
    }
    #[tokio::test]
    async fn shared_context_and_comparison_are_dispatchable(){
        let dir=tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"),"hello").unwrap();
        let cfg=crate::config::default_config(dir.path().to_path_buf());
        let r=InspectBatch.call(json!({"shared_snapshots":true,"operations":[
            {"tool":"project_context","args":{"files":[{"path":"a.txt"}]}},
            {"tool":"compare_files","args":{"left":"a.txt","right":"a.txt"},"depends_on":[1]}
        ]}),&cfg,&SessionState::new()).await;
        assert!(!r.is_error,"{}",r.joined_text());
        assert!(r.joined_text().contains("\"equal\":true"));
        assert!(r.joined_text().contains("hello"));
        let r=InspectBatch.call(json!({"operations":[{"tool":"project_context","args":{"files":[{"path":"a.txt"}],"sync_delta":true}}]}),&cfg,&SessionState::new()).await;
        assert!(r.is_error);
    }
    #[tokio::test]
    async fn compatible_ready_greps_share_scan_and_preserve_dependencies() {
        let root=tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"),"alpha\nbeta\n").unwrap();
        let cfg=crate::config::default_config(root.path().to_path_buf());
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let r=InspectBatch.call(json!({"operations":[
            {"tool":"grep","args":{"pattern":"alpha","filesOnly":true}},
            {"tool":"grep","args":{"pattern":"beta","filesOnly":true}},
            {"tool":"grep","args":{"pattern":"absent","filesOnly":true},"depends_on":[1,2]}
        ]}),&cfg,&SessionState::new()).await;
        assert!(!r.is_error);
        assert_eq!(r.joined_text(),"--- Operation 1: grep ---\na.txt\n\n--- Operation 2: grep ---\na.txt\n\n--- Operation 3: grep ---\nNo matches found.");
        assert_eq!(cfg.scan_scheduler.queue_snapshot().1-before,2);
    }
    #[tokio::test]
    async fn dependencies_skip_failed_prerequisites_and_reject_cycles() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "hello").unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let r=InspectBatch.call(json!({"operations":[{"tool":"read_file","args":{"path":"missing"}},{"tool":"read_file","args":{"path":"a.txt"},"depends_on":[1]},{"tool":"read_file","args":{"path":"a.txt"}},{"tool":"glob","args":{"pattern":"*.txt"},"depends_on":[3]}]}),&cfg,&SessionState::new()).await;
        assert!(r.is_error);
        let s = r.joined_text();
        assert!(
            s.contains("Skipped: prerequisite operation failed")
                && s.contains("hello")
                && s.contains("Operation 4: glob"),
            "{s}"
        );
        let r = InspectBatch
            .call(
                json!({"operations":[{"tool":"glob","args":{"pattern":"*"},"depends_on":[1]}]}),
                &cfg,
                &SessionState::new(),
            )
            .await;
        assert!(r.is_error);
    }

    #[tokio::test]
    async fn mixed_order_errors_and_write_rejection() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "hello\n").unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let result=InspectBatch.call(json!({"operations":[{"tool":"grep","args":{"pattern":"hello"}},{"tool":"read_file","args":{"path":"a.txt"}},{"tool":"glob","args":{"pattern":"*.txt"}},{"tool":"read_file","args":{"path":"missing"}}]}),&cfg,&SessionState::new()).await;
        let text = result.joined_text();
        assert!(result.is_error);
        assert!(text.contains("Operation 1: grep"));
        assert!(text.contains("Operation 2: read_file"));
        assert!(text.contains("Operation 3: glob"));
        assert!(text.contains("Operation 4: read_file ---\nERROR:"));
        let bad=InspectBatch.call(json!({"operations":[{"tool":"write_file","args":{"path":"a.txt","content":"bad"}}]}),&cfg,&SessionState::new()).await;
        assert!(bad.is_error);
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "hello\n"
        );
    }
}
