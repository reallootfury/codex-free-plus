//! Explicitly retained bounded inspection output. No arbitrary dispatch.
use crate::{
    command_journal::{Admission, Journal},
    exec_sessions::SessionState,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
pub struct InspectSnapshot;
fn select(name: &str) -> Option<Box<dyn Tool>> {
    use super::*;
    Some(match name {
        "read_file" => Box::new(read_file::ReadFile),
        "read_files" => Box::new(read_files::ReadFiles),
        "grep" => Box::new(grep::Grep),
        "grep_batch" => Box::new(grep_batch::GrepBatch),
        "glob" => Box::new(glob::Glob),
        "tree" => Box::new(tree::Tree),
        "list_directory" => Box::new(list_directory::ListDirectory),
        "inspect_batch" => Box::new(inspect_batch::InspectBatch),
        "analyze_log" => Box::new(analyze_log::AnalyzeLog),
        "project_overview" => Box::new(project_overview::ProjectOverview),
        _ => return None,
    })
}
async fn run(
    args: Value,
    config: &AppConfig,
    session: &SessionState,
    context: Option<&ToolRequestContext>,
) -> ToolResult {
    let Some(key) = args.get("recovery_key").and_then(Value::as_str) else {
        return ToolResult::error("recovery_key required");
    };
    let name = args.get("tool").and_then(Value::as_str).unwrap_or("");
    let Some(tool) = select(name) else {
        return ToolResult::error("Unsupported inspection tool");
    };
    let Some(params) = args.get("args").filter(|v| v.is_object()).cloned() else {
        return ToolResult::error("args must be an object");
    };
    let fingerprint = Journal::fingerprint(
        &json!({"inspection":name,"args":params}).to_string(),
        &config.work_dir,
        &[],
        false,
    );
    let cfg = config.clone();
    let owned = key.to_owned();
    let j = match tokio::task::spawn_blocking(move || Journal::admit(&cfg, &owned, &fingerprint))
        .await
    {
        Ok(Ok(Admission::New(j))) => j,
        Ok(Ok(Admission::Existing(_))) => {
            return ToolResult::text(format!(
                "Inspection already admitted; use recover_command with recovery_key={key}"
            ));
        }
        Ok(Err(e)) => return ToolResult::error(e),
        Err(e) => return ToolResult::error(e.to_string()),
    };
    j.snapshot_started();
    let result = if let Some(ctx) = context {
        tool.call_with_context(params, config, session, ctx).await
    } else {
        tool.call(params, config, session).await
    };
    let text = result.joined_text();
    let bytes = text.len();
    let truncated = result.audit.truncated.unwrap_or(false);
    let is_error = result.is_error;
    let stored = tokio::task::spawn_blocking(move || {
        j.append(text.as_bytes());
        j.snapshot_finished(truncated, is_error)
    })
    .await;
    if let Err(e) = stored {
        return ToolResult::error(e.to_string());
    }
    ToolResult::text(json!({"recovery_key":key,"tool":name,"tool_result_bytes":bytes,"source_truncated":truncated,"tool_is_error":is_error,"hint":"Use recover_command with byte offsets. Subject to original tool limits and the journal storage quota."}).to_string())
}
#[async_trait]
impl Tool for InspectSnapshot {
    fn name(&self) -> &'static str {
        "inspect_snapshot"
    }
    fn description(&self) -> String {
        "Retain an explicitly selected bounded read-only inspection result in the local journal, with a caller-chosen recovery_key. Recover text pages without repeating the inspection. Original tool limits still apply; no arbitrary tool, command, or write dispatch.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"recovery_key":{"type":"string","pattern":"^[0-9a-f]{32}$"},"tool":{"enum":["read_file","read_files","grep","grep_batch","glob","tree","list_directory","inspect_batch","analyze_log","project_overview"]},"args":{"type":"object"}},"required":["recovery_key","tool","args"],"additionalProperties":false})
    }
    async fn call(&self, args: Value, cfg: &AppConfig, session: &SessionState) -> ToolResult {
        run(args, cfg, session, None).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        cfg: &AppConfig,
        session: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, cfg, session, Some(ctx)).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn snapshot_recovery_does_not_repeat_inspection() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir = Some(root.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal = true;
        let key = "abcdef0123456789abcdef0123456789";
        std::fs::write(root.path().join("a.txt"), "original").unwrap();
        let args = json!({"recovery_key":key,"tool":"read_file","args":{"path":"a.txt"}});
        let r = InspectSnapshot
            .call(args.clone(), &cfg, &SessionState::new())
            .await;
        assert!(!r.is_error, "{}", r.joined_text());
        std::fs::write(root.path().join("a.txt"), "changed").unwrap();
        let r = InspectSnapshot.call(args, &cfg, &SessionState::new()).await;
        assert!(r.joined_text().contains("already admitted"));
        let v = crate::command_journal::recover(&cfg, key, 0, 4096).unwrap();
        assert_eq!(v["phase"], "snapshot_complete");
        assert!(v["output"].as_str().unwrap().contains("original"));
        assert!(!v["output"].as_str().unwrap().contains("changed"));
        let denied = InspectSnapshot
            .call(
                json!({"recovery_key":key,"tool":"write_file","args":{}}),
                &cfg,
                &SessionState::new(),
            )
            .await;
        assert!(denied.is_error);
    }
}
