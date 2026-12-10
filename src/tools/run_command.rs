use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::JoinHandle;

use crate::exec_sessions::SessionState;
use crate::output_budget::{
    BoundedTextBuffer, approx_token_count, tool_output_token_budget, truncate_text,
};
use crate::process_env::scrub_untrusted_child_env;
use crate::tool::{Tool, arg_str, arg_u64};
use crate::types::{AppConfig, ToolAuditMetadata, ToolContent, ToolResult};

pub struct RunCommand;

const RUN_COMMAND_STREAM_MAX_BYTES: usize = 512 * 1024;
const DRAIN_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

#[async_trait]
impl Tool for RunCommand {
    fn name(&self) -> &'static str {
        "run_command"
    }

    fn description(&self) -> String {
        "Execute an allowlisted binary with an argument array in the project directory. If exec.allowProjectBuildExecutables is enabled on Unix, a relative build/... native executable is also accepted; no shell or PATH lookup is used for that file. Returns bounded stdout, stderr, and exit code; timed-out commands return bounded partial output. Use exec_command instead when shell syntax such as pipes or redirects is required.".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "The command/binary to run" },
                "args": { "type": "array", "items": { "type": "string" }, "description": "Command arguments" },
                "timeout": { "type": "number", "description": "Timeout in milliseconds. Default: 30000" }
            },
            "required": ["command"]
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "Combined stdout/stderr output followed by exit code" }
            }
        }))
    }

    fn may_modify_project(&self) -> bool {
        true
    }

    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        let Some(command) = arg_str(&args, "command") else {
            return ToolResult::error("command must be a string");
        };

        let cmd_args: Vec<String> = args
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let timeout = arg_u64(&args, "timeout")
            .unwrap_or(config.command.default_timeout)
            .min(config.command.max_timeout);

        let executable = if config.allowed_commands.iter().any(|c| c == command) {
            std::path::PathBuf::from(command)
        } else if config.exec.allow_project_build_executables
            && (command.starts_with("build/") || command.starts_with("./build/"))
        {
            match resolve_project_build_executable(command, &config.work_dir) {
                Ok(path) => path,
                Err(error) => return ToolResult::error(error),
            }
        } else {
            return ToolResult::error(format!(
                "Command not allowed: \"{}\". Allowed: {}",
                command,
                config.allowed_commands.join(", ")
            ));
        };

        let mut cmd = Command::new(executable);
        cmd.args(&cmd_args)
            .current_dir(&config.work_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        scrub_untrusted_child_env(&mut cmd, config);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return ToolResult::error(e.to_string()),
        };

        let stdout = Arc::new(StdMutex::new(BoundedTextBuffer::<
            RUN_COMMAND_STREAM_MAX_BYTES,
        >::new()));
        let stderr = Arc::new(StdMutex::new(BoundedTextBuffer::<
            RUN_COMMAND_STREAM_MAX_BYTES,
        >::new()));
        let stdout_drain = child
            .stdout
            .take()
            .map(|stream| spawn_bounded_drain(stream, stdout.clone()));
        let stderr_drain = child
            .stderr
            .take()
            .map(|stream| spawn_bounded_drain(stream, stderr.clone()));

        let waited = tokio::time::timeout(Duration::from_millis(timeout), child.wait()).await;
        let (timed_out, status) = match waited {
            Ok(Ok(status)) => (false, Some(status)),
            Ok(Err(error)) => {
                let _ = child.kill().await;
                let _ = settle_drain(stdout_drain).await;
                let _ = settle_drain(stderr_drain).await;
                return ToolResult::error(error.to_string());
            }
            Err(_) => {
                let _ = child.kill().await;
                let status = child.wait().await.ok();
                (true, status)
            }
        };

        let stdout_settled = settle_drain(stdout_drain).await;
        let stderr_settled = settle_drain(stderr_drain).await;

        let stdout = stdout
            .lock()
            .unwrap()
            .take("run_command stdout capture limit");
        let stderr = stderr
            .lock()
            .unwrap()
            .take("run_command stderr capture limit");
        let exit_code = status.and_then(|status| status.code()).unwrap_or(-1);

        let mut out = String::new();
        if !stdout.text.is_empty() {
            out.push_str(&stdout.text);
        }
        if !stderr.text.is_empty() {
            if !out.is_empty() {
                out.push_str("\n--- stderr ---\n");
            }
            out.push_str(&stderr.text);
        }
        if out.is_empty() {
            out.push_str("(no output)");
        }
        if timed_out {
            out.push_str(&format!(
                "\n\ncommand timed out after {}s",
                timeout as f64 / 1000.0
            ));
        } else {
            out.push_str(&format!("\n\nexit code: {exit_code}"));
        }
        if !stdout_settled || !stderr_settled {
            out.push_str("\n\n[... output pipe remained open; later bytes omitted ...]");
        }

        let bounded = truncate_text(&out, tool_output_token_budget(config));
        let capture_truncated =
            stdout.truncated || stderr.truncated || !stdout_settled || !stderr_settled;
        let original_output_tokens = bounded.original_token_count.saturating_add(
            stdout
                .omitted_bytes
                .saturating_add(stderr.omitted_bytes)
                .div_ceil(4),
        );

        ToolResult {
            content: vec![ToolContent::Text(bounded.text)],
            is_error: timed_out || exit_code != 0,
            structured_content: None,
            meta: None,
            audit: ToolAuditMetadata {
                truncated: Some(capture_truncated || bounded.truncated),
                original_output_tokens: (capture_truncated || bounded.truncated)
                    .then_some(original_output_tokens.max(approx_token_count(&out))),
                ..Default::default()
            },
        }
    }
}

/// Check literal, project-relative paths. This is a guardrail, not a
/// sandbox: the executable itself runs with the bridge user's permissions.
fn resolve_project_build_executable(
    input: &str,
    work_dir: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    #[cfg(not(unix))]
    {
        let _ = (input, work_dir);
        return Err("Project build executable permission is supported on Unix only".into());
    }
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        use std::path::{Component, Path};
        let path = Path::new(input);
        let mut components = path.components().filter(|c| *c != Component::CurDir);
        if components.next() != Some(Component::Normal("build".as_ref())) {
            return Err("Expected a relative build/... executable".into());
        }
        let root = work_dir.canonicalize().map_err(|e| e.to_string())?;
        let mut resolved = root.join("build");
        let metadata = std::fs::symlink_metadata(&resolved).map_err(|e| e.to_string())?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err("Project build directory must be a real directory".into());
        }
        for component in components {
            let Component::Normal(name) = component else {
                return Err("Build executable path must not contain traversal".into());
            };
            resolved.push(name);
            let metadata = std::fs::symlink_metadata(&resolved).map_err(|e| e.to_string())?;
            if metadata.file_type().is_symlink() {
                return Err("Symlinks are not allowed in build executable paths".into());
            }
        }
        let canonical = resolved.canonicalize().map_err(|e| e.to_string())?;
        if canonical != resolved || !canonical.starts_with(root.join("build")) {
            return Err(
                "Build executable must resolve inside the project's build directory".into(),
            );
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&canonical)
            .map_err(|e| e.to_string())?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
            return Err("Build executable must be an executable regular file".into());
        }
        let mut header = [0u8; 20];
        file.read_exact(&mut header)
            .map_err(|e| format!("Cannot read native header: {e}"))?;
        // Thin native executables only. Reject scripts, libraries, relocatable
        // objects and unknown formats before handing the path to the OS.
        let native = if cfg!(target_os = "macos") {
            match &header[..4] {
                [0xcf, 0xfa, 0xed, 0xfe] | [0xce, 0xfa, 0xed, 0xfe] => {
                    u32::from_le_bytes(header[12..16].try_into().unwrap()) == 2
                }
                [0xfe, 0xed, 0xfa, 0xcf] | [0xfe, 0xed, 0xfa, 0xce] => {
                    u32::from_be_bytes(header[12..16].try_into().unwrap()) == 2
                }
                _ => false,
            }
        } else if cfg!(target_os = "linux") && &header[..4] == b"\x7fELF" {
            let kind = match header[5] {
                1 => u16::from_le_bytes([header[16], header[17]]),
                2 => u16::from_be_bytes([header[16], header[17]]),
                _ => 0,
            };
            // ET_DYN includes position-independent executables; the OS
            // validates whether the file can actually be executed.
            matches!(kind, 2 | 3)
        } else {
            false
        };
        if !native {
            return Err("Expected a native executable header (thin Mach-O or ELF on Linux)".into());
        }
        Ok(canonical)
    }
}

fn spawn_bounded_drain<R>(
    mut reader: R,
    buffer: Arc<StdMutex<BoundedTextBuffer<RUN_COMMAND_STREAM_MAX_BYTES>>>,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    buffer.lock().unwrap().push_bytes(&chunk[..read]);
                }
            }
        }
    })
}

async fn settle_drain(handle: Option<JoinHandle<()>>) -> bool {
    let Some(mut handle) = handle else {
        return true;
    };
    if tokio::time::timeout(DRAIN_SHUTDOWN_TIMEOUT, &mut handle)
        .await
        .is_err()
    {
        handle.abort();
        let _ = handle.await;
        false
    } else {
        true
    }
}
