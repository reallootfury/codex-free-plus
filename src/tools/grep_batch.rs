use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::exec_sessions::SessionState;
use crate::output_budget::{enforce_tool_result_budget, tool_output_token_budget};
use crate::tool::{Tool, ToolRequestContext};
use crate::types::{AppConfig, ToolContent, ToolResult};
use super::grep::Grep;

pub struct GrepBatch;

#[async_trait]
impl Tool for GrepBatch {
    fn name(&self) -> &'static str { "grep_batch" }
    fn description(&self) -> String {
        "Run up to 16 independent grep queries in a single call. Compatible zero-context queries with identical traversal settings share one traversal; other queries run independently. Results are in input order, with individual errors and equal shares of the output budget. Each query must use one worker.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"queries":{"type":"array","minItems":1,"maxItems":16,"items":Grep.input_schema()}},"required":["queries"],"additionalProperties":false})
    }
    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, config, CancellationToken::new()).await
    }
    async fn call_with_context(&self, args: Value, config: &AppConfig, _session: &SessionState, ctx: &ToolRequestContext) -> ToolResult {
        self.run(args, config, ctx.cancellation.child_token()).await
    }
}

impl GrepBatch {
    async fn run(&self, mut args: Value, config: &AppConfig, cancellation: CancellationToken) -> ToolResult {
        let _guard = cancellation.clone().drop_guard();
        let Some(Value::Array(queries)) = args.as_object_mut().and_then(|o| o.remove("queries")) else {
            return ToolResult::error("queries must be an array");
        };
        if queries.is_empty() || queries.len() > 16 {
            return ToolResult::error("Supply 1 to 16 grep queries");
        }
        let count = queries.len();
        let share = tool_output_token_budget(config).saturating_sub(32 * count as u64) / count as u64;
        if share < 128 {
            return ToolResult::error("Output budget is too small; request fewer queries");
        }
        let mut sub_config = config.clone();
        sub_config.output.max_tool_output_tokens = Some(share);
        let sub_config = Arc::new(sub_config);
        let query_refs: Vec<_> = queries.iter().collect();
        if let Some(results) = Grep::fused_file_queries(&query_refs,&sub_config,cancellation.child_token()).await {
            if cancellation.is_cancelled() { return ToolResult::error("Batch search cancelled"); }
            return render_results(results.into_iter().map(Some).collect(), share);
        }
        // A single incompatible traversal must not force every exact
        // search to walk independently. Groups share the ordinary global
        // scan permit and preserve result order by original index.
        let mut groups:Vec<Vec<(usize,Value)>>=Vec::new();
        let assignments: Vec<_> = {
            let mut keys = std::collections::BTreeMap::new();
            let mut next_group = || {
                let index = groups.len();
                groups.push(Vec::new());
                index
            };
            queries.iter().map(|query| match Grep::compatible_group_key(query) {
                Some(key) => *keys.entry(key).or_insert_with(&mut next_group),
                None => next_group(),
            }).collect()
        };
        for ((i, q), index) in queries.into_iter().enumerate().zip(assignments) {
            groups[index].push((i,q));
        }
        let mut pending = groups.into_iter();
        let mut tasks = JoinSet::new();
        let mut results = vec![None; count];
        let concurrency=crate::resource_pressure::recommended(config.performance.batch_jobs.min(config.scan_scheduler.slots()),config.performance.adaptive_workers);
        loop {
            if cancellation.is_cancelled() { return ToolResult::error("Batch search cancelled"); }
            while tasks.len() < concurrency {
                let Some(group) = pending.next() else { break; };
                let config = Arc::clone(&sub_config);
                let token = cancellation.child_token();
                tasks.spawn(async move {
                    if group.len()>1{
                        let queries: Vec<_> = group.iter().map(|(_,q)| q).collect();
                        if let Some(results)=Grep::fused_file_queries(&queries,&config,token.child_token()).await{
                            return group.into_iter().map(|(i,_)|i).zip(results).collect::<Vec<_>>();
                        }
                    }
                    let mut completed=Vec::with_capacity(group.len());
                    for (i,query) in group{
                    let result = if !query.is_object() {
                        ToolResult::error("Each query must be an object")
                    } else if query.get("workers").is_some_and(|n| n.as_u64() != Some(1)) {
                        ToolResult::error("Batch queries must use workers=1")
                    } else { match crate::output_budget::inspection_config(&config,"grep",&query){
                        Ok(scoped)=>Grep.run(query,&scoped,token.child_token()).await,
                        Err(error)=>ToolResult::error(error),
                    } };
                    completed.push((i,result));
                    }
                    completed
                });
            }
            let result = tokio::select! {
                _ = cancellation.cancelled() => return ToolResult::error("Batch search cancelled"),
                result = tasks.join_next() => result,
            };
            match result {
                Some(Ok(group)) => for (i,result) in group {results[i]=Some(result);},
                Some(Err(error)) => return ToolResult::error(format!("Batch search worker failed: {error}")),
                None => break,
            }
        }
        render_results(results, share)
    }
}

fn render_results(results: Vec<Option<ToolResult>>, share: u64) -> ToolResult {
        let mut output = String::new();
        let mut truncated = false;
        let mut errors = false;
        for (i, result) in results.into_iter().enumerate() {
            let mut result = result.expect("all queries completed");
            enforce_tool_result_budget(&mut result, share);
            truncated |= result.audit.truncated == Some(true);
            errors |= result.is_error;
            if i > 0 { output.push_str("\n\n"); }
            output.push_str(&format!("--- Query {} ---\n", i+1));
            if result.is_error { output.push_str("ERROR: "); }
            for (j, text) in result.content.into_iter().filter_map(|c| match c { ToolContent::Text(s) => Some(s), _ => None }).enumerate() {
                if j > 0 { output.push('\n'); }
                output.push_str(&text);
            }
        }
        let mut result = ToolResult::text(output).with_truncation(truncated);
        result.is_error = errors;
        result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn interleaved_rendered_queries_share_traversals() {
        let root=tempfile::tempdir().unwrap();
        for group in ["a","b"] {
            std::fs::create_dir(root.path().join(group)).unwrap();
            std::fs::write(root.path().join(group).join("f.txt"),"alpha1\nbeta2\nother\n").unwrap();
        }
        let cfg=crate::config::default_config(root.path().to_path_buf());
        let queries=json!([
            {"path":"a","pattern":"alpha[0-9]+"},
            {"path":"b","pattern":"beta[0-9]+"},
            {"path":"a","pattern":"beta[0-9]+"},
            {"path":"b","pattern":"alpha[0-9]+"},
            {"path":"a","pattern":"other","context":1}
        ]);
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let actual=GrepBatch.call(json!({"queries":queries}),&cfg,&SessionState::new()).await;
        let admitted=cfg.scan_scheduler.queue_snapshot().1-before;
        let share=tool_output_token_budget(&cfg).saturating_sub(32*5)/5;
        let mut scoped=cfg.clone();scoped.output.max_tool_output_tokens=Some(share);
        let mut expected=Vec::new();
        for query in queries.as_array().unwrap(){
            let c=crate::output_budget::inspection_config(&scoped,"grep",query).unwrap();
            expected.push(Some(Grep.run(query.clone(),&c,CancellationToken::new()).await));
        }
        let expected=render_results(expected,share);
        assert_eq!(actual.joined_text(),expected.joined_text());
        assert_eq!(actual.audit.truncated,expected.audit.truncated);
        assert_eq!(admitted,3);
    }
    #[tokio::test]
    async fn interleaved_paths_share_compatible_scans_without_reordering() {
        let root=tempfile::tempdir().unwrap();
        for group in ["a","b"] {
            std::fs::create_dir(root.path().join(group)).unwrap();
            std::fs::write(root.path().join(group).join("f.txt"),"alpha\nbeta\n").unwrap();
        }
        let cfg=crate::config::default_config(root.path().to_path_buf());
        let queries=json!([
            {"path":"a","pattern":"alpha","filesOnly":true},
            {"path":"b","pattern":"beta","filesOnly":true},
            {"path":"a","pattern":"beta","filesOnly":true},
            {"path":"b","pattern":"alpha","filesOnly":true},
            {"path":"a","pattern":"alpha","context":1}
        ]);
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let actual=GrepBatch.call(json!({"queries":queries}),&cfg,&SessionState::new()).await;
        let admitted=cfg.scan_scheduler.queue_snapshot().1-before;
        let share=tool_output_token_budget(&cfg).saturating_sub(32*5)/5;
        let mut scoped=cfg.clone();scoped.output.max_tool_output_tokens=Some(share);
        let mut expected=Vec::new();
        for query in queries.as_array().unwrap(){
            let c=crate::output_budget::inspection_config(&scoped,"grep",query).unwrap();
            expected.push(Some(Grep.run(query.clone(),&c,CancellationToken::new()).await));
        }
        let expected=render_results(expected,share);
        assert_eq!(actual.joined_text(),expected.joined_text());
        assert_eq!(actual.audit.truncated,expected.audit.truncated);
        assert_eq!(admitted,3);
    }
    #[tokio::test]
    async fn multi_pattern_prefilter_preserves_overlaps_boundaries_and_lossy_text() {
        let root = tempfile::tempdir().unwrap();
        let mut body = vec![b'x';65534];
        body.extend_from_slice(b"NEEDLE\n\xffalpha\r\nalpha_beta\nneedle\n");
        std::fs::write(root.path().join("a.txt"),body).unwrap();
        std::fs::write(root.path().join("b.txt"),b"\0NEEDLE alpha").unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let queries = json!([
            {"pattern":"NEEDLE","filesOnly":true},
            {"pattern":"alpha|alpha_beta","maxResults":2},
            {"pattern":"alpha_beta"},
            {"pattern":"alpha"},
            {"pattern":"NEEDLE"},
            {"pattern":"absent"}
        ]);
        let q = queries.as_array().unwrap();
        let share = tool_output_token_budget(&cfg).saturating_sub(32*q.len() as u64)/q.len() as u64;
        let mut scoped=cfg.clone();
        scoped.output.max_tool_output_tokens=Some(share);
        let mut expected=Vec::new();
        for query in q {
            let c=crate::output_budget::inspection_config(&scoped,"grep",query).unwrap();
            expected.push(Some(Grep.run(query.clone(),&c,CancellationToken::new()).await));
        }
        let expected=render_results(expected,share);
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let actual=GrepBatch.call(json!({"queries":q}),&cfg,&SessionState::new()).await;
        assert_eq!(actual.joined_text(),expected.joined_text());
        assert_eq!(actual.audit.truncated,expected.audit.truncated);
        assert_eq!(actual.is_error,expected.is_error);
        assert_eq!(cfg.scan_scheduler.queue_snapshot().1-before,1);
    }
    #[tokio::test]
    async fn large_file_only_batch_keeps_late_overlapping_and_duplicate_hits(){
        let root=tempfile::tempdir().unwrap();
        let mut body=b"COMMON frequent line\n".repeat(65536);
        // Place the late marker across a 64 KiB read boundary.
        body.resize(body.len().div_ceil(65536)*65536-3,b'x');
        body.extend_from_slice(b"NEEDLE\nLATE\n\xffomega\n");
        std::fs::write(root.path().join("large.rs"),body).unwrap();
        std::fs::write(root.path().join("other.rs"),"NEEDLE\nLATE\n").unwrap();
        let cfg=crate::config::default_config(root.path().to_path_buf());
        let queries=json!([
            {"pattern":"COMMON","filesOnly":true}, {"pattern":"COMMON","filesOnly":true},
            {"pattern":"NEEDLE|LATE","filesOnly":true,"maxResults":1},
            {"pattern":"NEED","filesOnly":true}, {"pattern":"LATE","filesOnly":true},
            {"pattern":"omega","filesOnly":true}, {"pattern":"absent","filesOnly":true},
            {"pattern":"othermissing","filesOnly":true}
        ]);
        let queries=queries.as_array().unwrap();
        let share=tool_output_token_budget(&cfg).saturating_sub(32*queries.len() as u64)/queries.len() as u64;
        let mut scoped=cfg.clone();scoped.output.max_tool_output_tokens=Some(share);
        let mut expected=Vec::new();
        for q in queries{expected.push(Some(Grep.run(q.clone(),&scoped,CancellationToken::new()).await));}
        let expected=render_results(expected,share);
        let actual=GrepBatch.call(json!({"queries":queries}),&cfg,&SessionState::new()).await;
        assert_eq!(actual.joined_text(),expected.joined_text());
        assert_eq!(actual.audit.truncated,expected.audit.truncated);
    }
    #[tokio::test]
    async fn compatible_file_queries_share_one_scan_admission() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "alpha\nbeta\n").unwrap();
        std::fs::write(root.path().join("binary.txt"), "\0alpha beta").unwrap();
        let config = crate::config::default_config(root.path().to_path_buf());
        let before = config.scan_scheduler.queue_snapshot().1;
        let r = GrepBatch.call(json!({"queries":[{"pattern":"alpha","filesOnly":true},{"pattern":"beta","filesOnly":true},{"pattern":"absent","filesOnly":true}]}), &config, &SessionState::new()).await;
        assert!(!r.is_error);
        assert_eq!(r.joined_text(),"--- Query 1 ---\na.txt\n\n--- Query 2 ---\na.txt\n\n--- Query 3 ---\nNo matches found.");
        assert_eq!(config.scan_scheduler.queue_snapshot().1 - before, 1);
    }
    #[tokio::test]
    async fn fused_line_regex_and_literal_queries_match_independent_results() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        let mut body=b"alpha\r\nBETA\n\xffalpha\n".to_vec();
        body.extend_from_slice(&vec![b'x';65534]);
        body.extend_from_slice(b"NEEDLE\nlast alpha");
        std::fs::write(root.path().join("sub/a.rs"),body).unwrap();
        std::fs::write(root.path().join("sub/b.rs"),"alpha\nBETA\nNEEDLE\n").unwrap();
        std::fs::write(root.path().join("sub/c.txt"),"alpha").unwrap();
        std::fs::write(root.path().join("outside.rs"),"alpha").unwrap();
        let cfg=crate::config::default_config(root.path().to_path_buf());
        let queries=json!([
            {"pattern":"alpha","path":"sub","include":"*.rs","maxResults":2},
            {"pattern":"^beta$","ignoreCase":true,"path":"sub","include":"*.rs","filesOnly":true},
            {"literals":["NEEDLE"],"path":"sub","include":"*.rs","output_tokens":128},
            {"pattern":"^$","path":"sub","include":"*.rs"}
        ]);
        let queries=queries.as_array().unwrap();
        let share=tool_output_token_budget(&cfg).saturating_sub(32*queries.len() as u64)/queries.len() as u64;
        let mut scoped=cfg.clone();
        scoped.output.max_tool_output_tokens=Some(share);
        let mut expected=Vec::new();
        for q in queries {
            let c=crate::output_budget::inspection_config(&scoped,"grep",q).unwrap();
            expected.push(Some(Grep.run(q.clone(),&c,CancellationToken::new()).await));
        }
        let expected=render_results(expected,share);
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let actual=GrepBatch.call(json!({"queries":queries}),&cfg,&SessionState::new()).await;
        assert_eq!(actual.joined_text(),expected.joined_text());
        assert_eq!(actual.audit.truncated,expected.audit.truncated);
        assert_eq!(actual.is_error,expected.is_error);
        assert_eq!(cfg.scan_scheduler.queue_snapshot().1-before,1);
    }
    #[tokio::test]
    async fn large_fused_regex_batch_preserves_line_semantics_and_mixed_flags(){
        let root=tempfile::tempdir().unwrap();
        let mut bytes=b"ordinary nonmatching line\n".repeat(6000);
        bytes.extend_from_slice(b"Alpha\nalpha\n\xffbeta\nword\r\n\nlast\n");
        std::fs::write(root.path().join("source.rs"),bytes).unwrap();
        let cfg=crate::config::default_config(root.path().to_path_buf());
        let queries=json!([
            {"pattern":"^alpha$","ignoreCase":true},
            {"pattern":"^alpha$"},
            {"pattern":"^\\u{fffd}beta$"},
            {"pattern":"^word\\r$","filesOnly":true},
            {"pattern":"^$"},
            {"pattern":"(?i)^ALPHA$","filesOnly":true},
            {"pattern":"(?x)^last$ # comment"},
            {"pattern":"^missing$"}
        ]);
        let queries=queries.as_array().unwrap();
        let share=tool_output_token_budget(&cfg).saturating_sub(32*queries.len() as u64)/queries.len() as u64;
        let mut scoped=cfg.clone();scoped.output.max_tool_output_tokens=Some(share);
        let mut expected=Vec::new();
        for q in queries {expected.push(Some(Grep.run(q.clone(),&scoped,CancellationToken::new()).await));}
        let expected=render_results(expected,share);
        let actual=GrepBatch.call(json!({"queries":queries}),&cfg,&SessionState::new()).await;
        assert_eq!(actual.joined_text(),expected.joined_text());
        assert_eq!(actual.audit.truncated,expected.audit.truncated);
        assert_eq!(actual.is_error,expected.is_error);
    }
    #[tokio::test]
    async fn preserves_order_errors_and_budget() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("test.txt"), "alpha\nbeta\n").unwrap();
        let mut config = crate::config::default_config(root.path().to_path_buf());
        config.output.max_tool_output_tokens = Some(1024);
        let result = GrepBatch.call(json!({"queries":[{"pattern":"beta"},{"pattern":"["},{"pattern":"alpha"},{"pattern":"alpha","workers":8}]}), &config, &SessionState::new()).await;
        let text = result.joined_text();
        assert!(result.is_error);
        assert!(text.contains("--- Query 1 ---\ntest.txt:2:beta"));
        assert!(text.contains("--- Query 2 ---\nERROR: Invalid regex"));
        assert!(text.contains("--- Query 3 ---\ntest.txt:1:alpha"));
        assert!(text.contains("--- Query 4 ---\nERROR: Batch queries"));
        assert!(crate::output_budget::approx_token_count(&text) <= 1024);
    }
    #[tokio::test]
    async fn cancelled_batch_does_not_run_queries() {
        let root = tempfile::tempdir().unwrap();
        let config = crate::config::default_config(root.path().to_path_buf());
        let token = CancellationToken::new();
        token.cancel();
        let result = GrepBatch.run(json!({"queries":[{"pattern":"x"}]}), &config, token).await;
        assert!(result.is_error);
        assert!(result.joined_text().contains("cancelled"));
    }
}
