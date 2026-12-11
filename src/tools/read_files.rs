use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::exec_sessions::SessionState;
use crate::output_budget::{enforce_tool_result_budget, tool_output_token_budget};
use crate::tool::{Tool, ToolRequestContext};
use crate::types::{AppConfig, ToolResult};
use tokio_util::sync::CancellationToken;

pub struct ReadFiles;

// Amortize scheduler/async-to-blocking handoffs for larger ordinary
// batches. Keep native and malformed native options on the original path.
fn portable_group_size(files:&[Value], concurrency:usize)->usize{
    if files.iter().any(|f|f.get("native_async").is_some_and(|v|v.as_bool()!=Some(false))){return 1;}
    files.len().div_ceil(concurrency.max(1)).clamp(1,8)
}

#[async_trait]
impl Tool for ReadFiles {
    fn name(&self) -> &'static str {
        "read_files"
    }

    fn description(&self) -> String {
        "Read up to 64 text file windows in one call with configurable concurrency, bounded memory and a shared output budget. Supply read_file arguments; results preserve order, errors and continuation offsets. Each file receives an equal share of the response budget.".into()
    }
    fn describe(&self,config:&AppConfig)->String{
        format!("{} Configured reader cap: {}; shared scan slots: {}; pressure adaptation: {}.",self.description(),config.performance.read_jobs,config.scan_scheduler.slots(),config.performance.adaptive_workers)
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "files": {
                    "type": "array", "minItems": 1, "maxItems": 64,
                    "items": crate::output_budget::inspection_schema("read_file",super::read_file::ReadFile.input_schema()),
                    "description": "File windows, each containing path and optional offset/limit or byte_offset/byte_limit."
                }
            },
            "required": ["files"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, config, CancellationToken::new()).await
    }

    async fn call_with_context(&self, args: Value, config: &AppConfig, _session: &SessionState, context: &ToolRequestContext) -> ToolResult {
        self.run(args, config, context.cancellation.child_token()).await
    }
}

impl ReadFiles {
    async fn run(&self, args: Value, config: &AppConfig, cancellation: CancellationToken) -> ToolResult {
        let _cancel_on_drop = cancellation.clone().drop_guard();
        if cancellation.is_cancelled() { return ToolResult::error("Batch read cancelled"); }
        let Value::Object(mut request) = args else {
            return ToolResult::error("files must be an array of read_file argument objects");
        };
        let Some(Value::Array(files)) = request.remove("files") else {
            return ToolResult::error("files must be an array of read_file argument objects");
        };
        if files.is_empty() || files.len() > 64 {
            return ToolResult::error(
                "Supply between 1 and 64 files; split larger inventories into batches",
            );
        }
        // Reserve the serialized path labels before sharing the payload budget.
        let labels = files
            .iter()
            .map(|file| {
                let path = file
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("<invalid path>");
                format!("--- {} ---", serde_json::to_string(path).unwrap())
            })
            .collect::<Vec<_>>();
        let overhead = labels
            .iter()
            .map(|label| label.encode_utf16().count() as u64 + 16)
            .sum::<u64>()
            .div_ceil(4)
            + 64;
        let per_file =
            tool_output_token_budget(config).saturating_sub(overhead) / files.len() as u64;
        if per_file < 128 {
            return ToolResult::error(
                "The shared output budget is too small for this batch; request fewer files",
            );
        }
        let mut file_config = config.clone();
        file_config.output.max_tool_output_tokens = Some(per_file);
        let file_config = std::sync::Arc::new(file_config);
        let mut tasks = JoinSet::new();
        let mut results = vec![None; files.len()];
        let concurrency=crate::resource_pressure::recommended(config.performance.read_jobs.min(config.scan_scheduler.slots()),config.performance.adaptive_workers);
        let group_size=portable_group_size(&files,concurrency);
        let mut pending = files.into_iter().enumerate();
        loop {
            if cancellation.is_cancelled() { return ToolResult::error("Batch read cancelled"); }
            while tasks.len() < concurrency {
                let Some((index, args)) = pending.next() else {
                    break;
                };
                let config = file_config.clone();
                let token = cancellation.child_token();
                if group_size>1 {
                    let group=std::iter::once((index,args)).chain(pending.by_ref().take(group_size-1)).collect::<Vec<_>>();
                    tasks.spawn(async move {
                        let permit=match config.scan_scheduler.acquire(1,&token).await{
                            Ok(p)=>p,Err(e)=>return Ok(group.into_iter().map(|(i,_)|(i,ToolResult::error(e.clone()))).collect()),
                        };
                        tokio::task::spawn_blocking(move||{
                            let _permit=permit;
                            group.into_iter().map(|(i,args)|{
                                let result=match crate::output_budget::inspection_config(&config,"read_file",&args){
                                    Ok(scoped)=>super::read_file::read_file_sync(&args,&scoped,&token),
                                    Err(error)=>ToolResult::error(error),
                                };
                                (i,result)
                            }).collect::<Vec<_>>()
                        }).await
                    });
                    continue;
                }
                tasks.spawn(
                    async move {
                        let result=match crate::output_budget::inspection_config(&config,"read_file",&args){
                            Ok(scoped)=>super::read_file::read_file(args,&scoped,token).await,
                            Err(error)=>ToolResult::error(error),
                        };
                        Ok(vec![(index,result)])
                    },
                );
            }
            let Some(result) = (tokio::select! {
                _ = cancellation.cancelled() => return ToolResult::error("Batch read cancelled"),
                result = tasks.join_next() => result,
            }) else {
                break;
            };
            match result {
                Ok(Ok(group)) => for (index,result) in group {results[index]=Some(result);},
                Ok(Err(error))|Err(error) => return ToolResult::error(format!("Batch reader failed: {error}")),
            }
        }
        let mut output = String::new();
        let mut truncated = false;
        let mut errors = false;
        for (i,(label, result)) in labels.into_iter().zip(results).enumerate() {
            let mut result = result.expect("all scheduled file reads completed");
            // Error paths can echo a long filename; apply the same per-file
            // share so they cannot crowd later files out of the batch.
            enforce_tool_result_budget(&mut result, per_file);
            truncated |= result.audit.truncated == Some(true);
            errors |= result.is_error;
            if i>0{output.push_str("\n\n");}
            output.push_str(&label);output.push('\n');
            if result.is_error{output.push_str("ERROR: ");}
            result.append_text_to(&mut output);
        }
        let mut result = ToolResult::text(output).with_truncation(truncated);
        result.is_error = errors;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn portable_batch_uses_bounded_groups_instead_of_one_worker_per_file(){
        let root=tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.rs"),"one\ntwo\n").unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.performance.read_jobs=4;
        cfg.performance.adaptive_workers=false;
        cfg.scan_scheduler=crate::types::ScanScheduler::new(Some(4)).unwrap();
        let files=vec![json!({"path":"a.rs","limit":1});64];
        let before=cfg.scan_scheduler.queue_snapshot().1;
        let result=ReadFiles.call(json!({"files":files}),&cfg,&SessionState::new()).await;
        assert!(!result.is_error,"{}",result.joined_text());
        assert_eq!(result.joined_text().matches("1\tone").count(),64);
        assert_eq!(cfg.scan_scheduler.queue_snapshot().1-before,8);
    }
}
