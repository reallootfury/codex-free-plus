use async_trait::async_trait;
use serde_json::{Value, json};

use crate::exec_policy::{assert_exec_allowed_with_shell, effective_allowlist};
use crate::exec_sessions::{
    DEFAULT_MAX_OUTPUT_TOKENS, EXEC_DEFAULT_YIELD_MS, EXEC_MAX_YIELD_MS, EXEC_MIN_YIELD_MS,
    SessionState, ShellType, UnifiedExecOutput, clamp, generate_chunk_id, resolve_shell,
    shell_type_of, start_exec_session_captured, truncate_output,
};
use crate::output_budget::resolve_requested_output_tokens;
use crate::safe_path::resolve_safe_path;
use crate::tool::{Tool, arg_str, arg_u64};
use crate::types::{AppConfig, ExecMode, ToolAuditMetadata, ToolResult};

/// The output schema shared by `exec_command` and `write_stdin`.
pub fn unified_exec_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "chunk_id": { "type": "string", "description": "Chunk identifier included when the response reports one." },
            "wall_time_seconds": { "type": "number", "description": "Elapsed wall time spent waiting for output in seconds." },
            "exit_code": { "type": "number", "description": "Process exit code when the command finished during this call." },
            "session_id": { "type": "number", "description": "Session identifier to pass to write_stdin when the process is still running." },
            "original_token_count": { "type": "number", "description": "Approximate token count before output truncation." },
            "output": { "type": "string", "description": "Command output text, possibly truncated." },
            "recovery_key": {"type":"string","description":"Opt-in durable command output key; use recover_command to page retained bytes."}
        },
        "required": ["wall_time_seconds", "output"],
        "additionalProperties": false
    })
}

pub fn render_unified_exec_output(result: &UnifiedExecOutput) -> String {
    serde_json::to_string_pretty(result).unwrap_or_else(|_| "{}".to_string())
}

const BASE_DESCRIPTION: &str = "Runs a command in a shell and returns its output. Use this for builds, tests, package managers and interactive REPLs. If still running, poll or send input using write_stdin and the returned session_id. Plain pipes are the default; Unix supports opt-in tty=true. For local durable log capture, supply a unique recovery_key before launching when journaling is enabled; recover_command retrieves status and retained output after a timeout.";

const WINDOWS_SHELL_GUIDANCE: &str = "Windows safety rules:\n- Do not compose destructive filesystem commands across shells. Do not enumerate paths in PowerShell and then pass them to `cmd /c`, batch builtins, or another shell for deletion or moving. Use one shell end-to-end, prefer native PowerShell cmdlets such as `Remove-Item` / `Move-Item` with `-LiteralPath`, and avoid string-built shell commands for file operations.\n- Before any recursive delete or move on Windows, verify the resolved absolute target paths stay within the intended workspace or explicitly named target directory. Never issue a recursive delete or move against a computed path if the final target has not been checked.\n- When using `Start-Process` to launch a background helper or service, pass `-WindowStyle Hidden` unless the user explicitly asked for a visible interactive window. Use visible windows only for interactive tools the user needs to see or control.";

pub fn exec_command_description() -> String {
    if cfg!(windows) {
        format!("{BASE_DESCRIPTION}\n\n{WINDOWS_SHELL_GUIDANCE}")
    } else {
        BASE_DESCRIPTION.to_string()
    }
}

fn syntax_hint(shell: ShellType) -> &'static str {
    match shell {
        ShellType::PowerShell => {
            "Commands are PowerShell, so `ls`, `cat` and `rm` are cmdlet aliases with different flags — prefer `Get-ChildItem`, `Get-Content`, `Remove-Item`, and `$env:FOO='bar'` for environment variables."
        }
        ShellType::Cmd => {
            "Commands are cmd.exe, so use `dir`, `%VAR%` and `copy` rather than POSIX equivalents."
        }
        ShellType::Posix => "Commands are POSIX shell, so the usual utilities and syntax apply.",
    }
}

/// Names the shell that will actually run, saving the model a `get_environment`
/// call and a wrong first guess.
pub fn describe_exec_command(config: &AppConfig) -> String {
    let parts = resolve_shell(config.exec.default_shell.as_deref());
    let bin = &parts[0];
    let shell = shell_type_of(bin);
    format!(
        "{}\n\nThis server runs commands with: {} ({}). {}",
        exec_command_description(),
        bin,
        shell.as_str(),
        syntax_hint(shell)
    )
}

pub struct ExecCommand;

#[async_trait]
impl Tool for ExecCommand {
    fn name(&self) -> &'static str {
        "exec_command"
    }

    fn description(&self) -> String {
        exec_command_description()
    }

    fn describe(&self, config: &AppConfig) -> String {
        describe_exec_command(config)
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "cmd": { "type": "string", "description": "Shell command to execute." },
                "recovery_key": {"type":"string","pattern":"^[0-9a-f]{32}$","description":"Optional unique random key chosen BEFORE first launch. Reusing the key never launches another command during retention. Logs may contain sensitive output. Use recover_command after a delivery timeout."},
                "workdir": { "type": "string", "description": "Working directory for the command, relative to the project root. Defaults to the project root." },
                "tty": { "type": "boolean", "description": "Opt-in Unix pseudoterminal (120 columns, 40 rows). Default false uses plain pipes; Windows PTY is unsupported." },
                "yield_time_ms": { "type": "number", "description": format!("Wait before yielding output. Defaults to {EXEC_DEFAULT_YIELD_MS} ms; effective range is {EXEC_MIN_YIELD_MS}-{EXEC_MAX_YIELD_MS} ms.") },
                "max_output_tokens": { "type": "number", "description": format!("Output token budget. Defaults to {DEFAULT_MAX_OUTPUT_TOKENS} tokens; larger requests are capped by the server output policy and the middle of longer output is elided.") },
                "shell": { "type": "string", "description": "Shell binary to launch. Defaults to the platform shell." }
            },
            "required": ["cmd"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(unified_exec_output_schema())
    }

    fn uses_exec_session_state(&self) -> bool {
        true
    }

    fn manages_model_output_budget(&self) -> bool {
        true
    }

    fn may_modify_project(&self) -> bool {
        true
    }

    async fn call(&self, args: Value, config: &AppConfig, session: &SessionState) -> ToolResult {
        let cmd = arg_str(&args, "cmd").unwrap_or("");
        if cmd.trim().is_empty() {
            return ToolResult::error("cmd must be a non-empty string");
        }
        let tty=args.get("tty").and_then(Value::as_bool)==Some(true);
        if tty && !cfg!(unix) {
            return ToolResult::error(
                "PTY support is only available on Unix. Omit tty or pass false.",
            );
        }

        let yield_ms = clamp(
            arg_u64(&args, "yield_time_ms").unwrap_or(EXEC_DEFAULT_YIELD_MS),
            EXEC_MIN_YIELD_MS,
            EXEC_MAX_YIELD_MS,
        );
        // Codex floors the initial exec_command yield at 10s on Windows, where
        // process startup and pipe buffering make a short first window routinely
        // return before any output has surfaced.
        #[cfg(windows)]
        let yield_ms = yield_ms.max(EXEC_DEFAULT_YIELD_MS);
        let max_output_tokens =
            resolve_requested_output_tokens(config, arg_u64(&args, "max_output_tokens"));

        let cwd = match resolve_safe_path(
            arg_str(&args, "workdir").unwrap_or(""),
            &config.work_dir,
            true,
        ) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(e),
        };

        if let Err(e) = assert_exec_allowed_with_shell(cmd, config, arg_str(&args, "shell")) {
            return ToolResult::error(e.to_string());
        }

        let started = std::time::Instant::now();
        let capture=if let Some(key)=args.get("recovery_key"){
            let Some(key)=key.as_str()else{return ToolResult::error("recovery_key must be a string")};
            let shell=resolve_shell(arg_str(&args,"shell").or(config.exec.default_shell.as_deref()));
            let fingerprint=crate::command_journal::Journal::fingerprint(cmd,&cwd,&shell,tty);
            let cfg=config.clone();let owned=key.to_owned();
            let admission=tokio::task::spawn_blocking(move||crate::command_journal::Journal::admit(&cfg,&owned,&fingerprint)).await;
            match admission{
                Ok(Ok(crate::command_journal::Admission::New(j)))=>Some((key.to_owned(),j)),
                Ok(Ok(crate::command_journal::Admission::Existing(record)))=>{
                    let result=UnifiedExecOutput{recovery_key:Some(key.to_owned()),wall_time_seconds:started.elapsed().as_secs_f64(),exit_code:record.exit_code,output:"Request already admitted; not executed again. Use recover_command to inspect status and retained output.".into(),..Default::default()};
                    return ToolResult{content:vec![crate::types::ToolContent::Text(render_unified_exec_output(&result))],structured_content:serde_json::to_value(&result).ok(),is_error:record.exit_code.is_some_and(|code|code!=0),meta:None,audit:Default::default()};
                },
                Ok(Err(e))=>return ToolResult::error(e),
                Err(e)=>return ToolResult::error(e.to_string()),
            }
        }else{None};
        let exec_session =
            match start_exec_session_captured(session, config, cmd, &cwd, arg_str(&args, "shell"),capture.clone(),tty) {
                Ok(s) => s,
                Err(e) => {
                    if let Some((_,j))=&capture{j.failed()}
                    let hint = if config.exec.mode == ExecMode::Allowlist {
                        format!(
                            "\nAllowed commands: {}",
                            effective_allowlist(config).join(", ")
                        )
                    } else {
                        String::new()
                    };
                    return ToolResult::error(format!("{e}{hint}"));
                }
            };

        let (output, exited, buffer_truncated) =
            exec_session.yield_output_with_metadata(yield_ms).await;
        let (text, original_token_count, truncated) = truncate_output(&output, max_output_tokens);

        let mut result = UnifiedExecOutput {
            chunk_id: Some(generate_chunk_id()),
            wall_time_seconds: started.elapsed().as_secs_f64(),
            output: text,
            recovery_key:exec_session.recovery_key.clone(),
            original_token_count: Some(original_token_count),
            ..Default::default()
        };

        let is_error = if exited {
            let code = exec_session.exit_code();
            result.exit_code = code;
            session.remove_exec_session(exec_session.id);
            code.unwrap_or(0) != 0
        } else {
            result.session_id = Some(exec_session.id);
            false
        };

        let structured = serde_json::to_value(&result).unwrap_or(Value::Null);
        ToolResult {
            content: vec![crate::types::ToolContent::Text(render_unified_exec_output(
                &result,
            ))],
            is_error,
            structured_content: Some(structured),
            meta: None,
            audit: ToolAuditMetadata {
                truncated: Some(buffer_truncated || truncated),
                original_output_tokens: truncated.then_some(original_token_count),
                exec_session_id: Some(exec_session.id),
                process_id: exec_session.pid,
                resident: Some(!exited),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_config;
    use crate::output_budget::approx_token_count;
    use serde_json::json;

    fn large_output_command() -> &'static str {
        if cfg!(windows) {
            "[Console]::Out.Write('x' * 4000)"
        } else {
            "head -c 4000 /dev/zero | tr '\\0' x"
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn pty_has_terminal_and_accepts_interactive_input(){
        let root=tempfile::tempdir().unwrap();
        let mut cfg=default_config(root.path().to_path_buf());
        cfg.exec.mode=ExecMode::Unrestricted;
        let session=SessionState::new();
        let result=ExecCommand.call(json!({"cmd":"test -t 0 && test -t 1 && test -t 2 && printf 'READY\\n'; read word; printf 'GOT:%s\\n' \"$word\"","tty":true,"yield_time_ms":250}),&cfg,&session).await;
        assert!(!result.is_error,"{}",result.joined_text());
        let v=result.structured_content.unwrap();
        assert!(v["output"].as_str().unwrap().contains("READY"),"{v}");
        let id=v["session_id"].as_u64().unwrap();
        let result=crate::tools::write_stdin::WriteStdin.call(json!({"session_id":id,"chars":"hello\n","yield_time_ms":1000}),&cfg,&session).await;
        let v=result.structured_content.unwrap();
        assert_eq!(v["exit_code"],0,"{v}");
        assert!(v["output"].as_str().unwrap().contains("GOT:hello"),"{v}");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn captured_command_recovers_truncated_bytes_and_does_not_repeat(){
        let root=tempfile::tempdir().unwrap();
        let mut config=default_config(root.path().to_path_buf());
        config.exec.mode=ExecMode::Unrestricted;
        config.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
        config.performance.command_journal=true;
        config.performance.command_log_bytes=4*1024*1024;
        let key="b123456789abcdef0123456789abcdef";
        let args=json!({"cmd":"printf x >> marker; head -c 2097152 /dev/zero | tr '\\0' x; printf END","recovery_key":key,"yield_time_ms":3000,"max_output_tokens":128});
        let first=ExecCommand.call(args.clone(),&config,&SessionState::new()).await;
        assert!(!first.is_error,"{}",first.joined_text());
        assert_eq!(first.structured_content.as_ref().unwrap()["exit_code"],0);
        let mut page=Value::Null;
        for _ in 0..100{
            page=crate::command_journal::recover(&config,key,2097152,3).unwrap();
            if page["phase"]=="exited"{break}
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(page["output"],"END");
        assert_eq!(page["phase"],"exited");
        assert_eq!(page["retained_bytes"],2097155);
        let duplicate=ExecCommand.call(args,&config,&SessionState::new()).await;
        assert!(duplicate.joined_text().contains("not executed again"));
        assert_eq!(std::fs::read(root.path().join("marker")).unwrap(),b"x");
    }

    #[tokio::test]
    async fn completed_command_reports_process_audit_metadata() {
        let root = tempfile::tempdir().unwrap();
        let config = default_config(root.path().to_path_buf());
        let session = SessionState::new();

        let result = ExecCommand
            .call(
                json!({ "cmd": "echo audit", "yield_time_ms": 1000 }),
                &config,
                &session,
            )
            .await;

        assert!(!result.is_error, "{}", result.joined_text());
        assert_eq!(result.audit.truncated, Some(false));
        assert_eq!(result.audit.resident, Some(false));
        assert!(result.audit.exec_session_id.is_some());
        assert!(result.audit.process_id.is_some());
    }

    #[tokio::test]
    async fn requested_output_budget_cannot_exceed_server_policy() {
        let root = tempfile::tempdir().unwrap();
        let mut config = default_config(root.path().to_path_buf());
        config.exec.mode = ExecMode::Unrestricted;
        config.output.max_tool_output_tokens = Some(20);
        let session = SessionState::new();

        let result = ExecCommand
            .call(
                json!({
                    "cmd": large_output_command(),
                    "yield_time_ms": 3000,
                    "max_output_tokens": 70000
                }),
                &config,
                &session,
            )
            .await;

        assert!(!result.is_error, "{}", result.joined_text());
        let output = result
            .structured_content
            .as_ref()
            .and_then(|value| value.get("output"))
            .and_then(Value::as_str)
            .unwrap();
        assert!(approx_token_count(output) <= 20, "{output}");
        assert!(output.contains("output truncated"), "{output}");
        assert_eq!(result.audit.truncated, Some(true));
        assert!(result.audit.original_output_tokens.unwrap() > 20);
    }
}
