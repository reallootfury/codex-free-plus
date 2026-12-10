use crate::{
    exec_sessions::SessionState,
    tool::Tool,
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
pub struct RecoverCommand;
#[async_trait]
impl Tool for RecoverCommand {
    fn name(&self) -> &'static str {
        "recover_command"
    }
    fn description(&self) -> String {
        "Recover opt-in journaled command output or inspection snapshots using the original recovery_key. Never launches or retries a command. next_offset is a raw byte cursor; raw_base64 preserves invalid UTF-8. A live_session_id is returned only for matching current resident command state. Output can contain sensitive data.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"recovery_key":{"type":"string","pattern":"^[0-9a-f]{32}$"},"compact":{"type":"boolean","description":"Explicitly compact a completed retained log using verified gzip, preserving raw offsets. Later reads may be slower."},"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":65536}},"required":["recovery_key"],"additionalProperties":false})
    }
    fn uses_exec_session_state(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, config: &AppConfig, session: &SessionState) -> ToolResult {
        let Some(key) = args.get("recovery_key").and_then(Value::as_str) else {
            return ToolResult::error("recovery_key required");
        };
        if args["compact"] == true {
            let cfg = config.clone();
            let key = key.to_owned();
            return match tokio::task::spawn_blocking(move || {
                crate::command_journal::compact(&cfg, &key)
            })
            .await
            {
                Ok(Ok(v)) => ToolResult::text(v.to_string()),
                Ok(Err(e)) => ToolResult::error(e),
                Err(e) => ToolResult::error(e.to_string()),
            };
        }
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
        let max = crate::output_budget::tool_output_token_budget(config)
            .saturating_mul(4)
            .saturating_sub(1024)
            / 16;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(4096)
            .min(65536)
            .min(max);
        if limit == 0 {
            return ToolResult::error("Output budget too small for recovery metadata");
        }
        let live = session.exec_session_ids().into_iter().find(|id| {
            session
                .exec_session(*id)
                .is_some_and(|s| s.recovery_key.as_deref() == Some(key) && s.exit_code().is_none())
        });
        let cfg = config.clone();
        let key = key.to_owned();
        match tokio::task::spawn_blocking(move || {
            crate::command_journal::recover(&cfg, &key, offset, limit as usize)
        })
        .await
        {
            Ok(Ok(mut v)) => {
                v["live_session_id"] = json!(live);
                ToolResult::text(serde_json::to_string(&v).unwrap())
            }
            Ok(Err(e)) => ToolResult::error(e),
            Err(e) => ToolResult::error(e.to_string()),
        }
    }
}
