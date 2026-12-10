//! Local token counting for explicitly named encodings. The active ChatGPT
//! model tokenizer and conversation framing are not assumed.
use crate::{
    exec_sessions::SessionState,
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::io::Read;
use tokio_util::sync::CancellationToken;
pub struct CountTokens;
const MAX_BYTES: u64 = 1024 * 1024;
fn count(args: Value, cfg: &AppConfig) -> Result<Value, String> {
    let encoding = args
        .get("encoding")
        .and_then(Value::as_str)
        .unwrap_or("o200k_base");
    if !matches!(encoding, "o200k_base" | "cl100k_base") {
        return Err("Unsupported encoding".into());
    }
    let text = match (
        args.get("text").and_then(Value::as_str),
        args.get("path").and_then(Value::as_str),
    ) {
        (Some(s), None) => {
            if s.len() as u64 > MAX_BYTES {
                return Err("Text exceeds 1 MiB".into());
            }
            s.to_owned()
        }
        (None, Some(path)) => {
            let path = resolve_safe_path(path, &cfg.work_dir, false)?;
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let file = options.open(path).map_err(|e| e.to_string())?;
            let meta = file.metadata().map_err(|e| e.to_string())?;
            if !meta.is_file() || meta.len() > MAX_BYTES {
                return Err("File must be regular UTF-8 within 1 MiB".into());
            }
            let mut text = String::new();
            file.take(MAX_BYTES + 1)
                .read_to_string(&mut text)
                .map_err(|e| e.to_string())?;
            if text.len() as u64 > MAX_BYTES {
                return Err("File exceeds 1 MiB".into());
            }
            text
        }
        _ => return Err("Supply exactly one of text or path".into()),
    };
    let bpe = match encoding {
        "o200k_base" => tiktoken_rs::o200k_base_singleton(),
        "cl100k_base" => tiktoken_rs::cl100k_base_singleton(),
        _ => unreachable!(),
    };
    let tokens = bpe.encode_ordinary(&text).len();
    Ok(
        json!({"encoding":encoding,"tokens":tokens,"utf8_bytes":text.len(),"approximate_bridge_tokens":crate::output_budget::approx_token_count(&text),"scope":"Exact ordinary text tokens for the named encoding, not model-specific message framing or a guarantee of the active model tokenizer."}),
    )
}
async fn run(args: Value, cfg: &AppConfig, token: CancellationToken) -> ToolResult {
    let permit = match cfg.scan_scheduler.acquire(1, &token).await {
        Ok(p) => p,
        Err(e) => return ToolResult::error(e),
    };
    let cfg = cfg.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        count(args, &cfg)
    })
    .await;
    if token.is_cancelled() {
        return ToolResult::error("Token count cancelled");
    }
    match result {
        Ok(Ok(v)) => ToolResult::text(v.to_string()),
        Ok(Err(e)) => ToolResult::error(e),
        Err(e) => ToolResult::error(e.to_string()),
    }
}
#[async_trait]
impl Tool for CountTokens {
    fn name(&self) -> &'static str {
        "count_tokens"
    }
    fn description(&self) -> String {
        "Count ordinary text tokens locally with an explicitly named BPE encoding, for text or a scoped UTF-8 file up to 1 MiB. Does not estimate message framing or assume the active ChatGPT tokenizer.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"encoding":{"enum":["o200k_base","cl100k_base"]},"text":{"type":"string"},"path":{"type":"string"}},"oneOf":[{"required":["text"]},{"required":["path"]}],"additionalProperties":false})
    }
    async fn call(&self, args: Value, cfg: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, cfg, CancellationToken::new()).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        cfg: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, cfg, ctx.cancellation.child_token()).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_encodings_and_scoped_file() {
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        std::fs::write(root.path().join("sample.txt"), "hello world").unwrap();
        for encoding in ["o200k_base", "cl100k_base"] {
            let a = count(json!({"text":"hello world","encoding":encoding}), &cfg).unwrap();
            let b = count(json!({"path":"sample.txt","encoding":encoding}), &cfg).unwrap();
            assert_eq!(a["tokens"], 2);
            assert_eq!(a, b);
        }
        assert!(count(json!({"text":"x","path":"sample.txt"}), &cfg).is_err());
        assert!(count(json!({"path":"../outside"}), &cfg).is_err());
    }
}
