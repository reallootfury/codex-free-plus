use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::exec_sessions::SessionState;
use crate::process_env::scrub_untrusted_child_env;
use crate::tool::{Tool, ToolRequestContext};
use crate::types::{AppConfig, ToolResult};
use tokio_util::sync::CancellationToken;

pub struct GitStatus;

#[async_trait]
impl Tool for GitStatus {
    fn name(&self) -> &'static str {
        "git_status"
    }

    fn description(&self) -> String {
        "Show the current git status of the project. Returns a list of modified, added, deleted, and untracked files with their status codes (M=modified, A=added, D=deleted, ??=untracked). Use this before committing to see what has changed, or to understand the current state of the working tree.".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
                "properties": {
                    "includeUntracked": { "type": "boolean", "description": "Include untracked files (default true). Set false for faster tracked-file-only status; untracked files will not be reported." }
                }
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "Changed file count header followed by git porcelain status lines (e.g. ' M file.ts')" }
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

impl GitStatus {
    async fn run(&self, args: Value, config: &AppConfig, cancellation: CancellationToken) -> ToolResult {
        if cancellation.is_cancelled() { return ToolResult::error("Git status cancelled"); }
        let tracked_only = args.get("includeUntracked").and_then(Value::as_bool) == Some(false);
        let mut command = Command::new("git");
        command
            .args(["status", "--porcelain"])
            .current_dir(&config.work_dir)
            .kill_on_drop(true);
        if tracked_only { command.arg("--untracked-files=no"); }
        scrub_untrusted_child_env(&mut command, config);
        let output = tokio::select! {
            _ = cancellation.cancelled() => return ToolResult::error("Git status cancelled"),
            output = command.output() => output,
        };

        match output {
            Ok(o) => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                let stderr = String::from_utf8_lossy(&o.stderr);
                let exit_code = o.status.code().unwrap_or(-1);

                if exit_code != 0 {
                    return ToolResult::error(format!("git status failed: {stderr}"));
                }

                let trimmed = stdout.trim();
                if trimmed.is_empty() {
                    return ToolResult::text(if tracked_only { "No tracked-file changes. Untracked files were not checked." } else { "Working tree clean \u{2014} no changes." });
                }

                let line_count = trimmed.split('\n').count();
                let header = format!("{line_count} changed file(s):\n\n");
                let suffix = if tracked_only { "\n\n(Untracked files were not checked.)" } else { "" };
                ToolResult::text(format!("{header}{trimmed}{suffix}"))
            }
            Err(e) => ToolResult::error(e.to_string()),
        }
    }
}
