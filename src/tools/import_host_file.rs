use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use rmcp::model::{MetaObject, ToolAnnotations};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::time::{Duration, Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::artifact_ingress::{
    ArtifactIngressError, ArtifactIngressResult, ImportReceipt, ImportTarget, OpenAiFileParam,
    ReqwestFileClient, import_parsed_openai_file_before,
};
use crate::exec_sessions::SessionState;
use crate::tool::{Tool, ToolRequestContext, arg_str};
use crate::types::{AppConfig, DEFAULT_ARTIFACT_MAX_CONCURRENT_DOWNLOADS, ToolResult};

const MAX_BATCH_FILES: usize = 8;

struct HostFileTransfer<'a> {
    permits: &'a Semaphore,
    config: &'a AppConfig,
    cancellation: &'a CancellationToken,
    deadline: Instant,
    client: OnceLock<ArtifactIngressResult<ReqwestFileClient>>,
}

impl<'a> HostFileTransfer<'a> {
    fn new(
        permits: &'a Semaphore,
        config: &'a AppConfig,
        cancellation: &'a CancellationToken,
    ) -> ArtifactIngressResult<Self> {
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(
                config.artifact_ingress.request_timeout_ms,
            ))
            .ok_or_else(|| {
                ArtifactIngressError::new(
                    "artifact_ingress_invalid",
                    "artifactIngress.requestTimeoutMs is too large for this platform.",
                )
            })?;
        Ok(Self {
            permits,
            config,
            cancellation,
            deadline,
            client: OnceLock::new(),
        })
    }

    async fn import(
        &self,
        file: OpenAiFileParam,
        target: ImportTarget,
    ) -> ArtifactIngressResult<ImportReceipt> {
        let _permit = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => return Err(ArtifactIngressError::new(
                "file_import_cancelled", "Native file ingress was cancelled by the MCP client.",
            )),
            result = timeout_at(self.deadline, self.permits.acquire()) => match result {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => return Err(ArtifactIngressError::new(
                    "file_import_unavailable", "Native file ingress is shutting down.",
                )),
                Err(_) => return Err(ArtifactIngressError::new(
                    "file_import_timed_out", "Native file ingress remained at its concurrency limit until the request deadline.",
                )),
            }
        };
        // A batch uses one HTTPS client and connection pool. Initialize only
        // after admission, and drop the pool when this request completes.
        let client = self
            .client
            .get_or_init(|| ReqwestFileClient::new(&self.config.artifact_ingress));
        let client = client.as_ref().map_err(Clone::clone)?;
        import_parsed_openai_file_before(
            client,
            self.config,
            &file,
            target,
            self.deadline,
            self.cancellation,
        )
        .await
    }
}

fn native_file_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "download_url": { "type": "string" },
            "file_id": { "type": "string" },
            "mime_type": { "type": "string" },
            "file_name": { "type": "string" }
        },
        "required": ["download_url", "file_id"],
        "additionalProperties": false
    })
}

fn expected_sha256_schema() -> Value {
    json!({
        "type": "string",
        "description": "Optional expected SHA-256 of the original file. A mismatch prevents publication.",
        "pattern": "^(sha256:)?[0-9a-fA-F]{64}$"
    })
}

fn native_import_disabled() -> ToolResult {
    ToolResult::error(
        "artifact_ingress_disabled: Native file ingress is disabled by configuration.",
    )
}

pub struct ImportHostFile {
    permits: Arc<Semaphore>,
}

impl ImportHostFile {
    pub const NAME: &'static str = "import_host_file";

    pub fn new(max_concurrent_downloads: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(max_concurrent_downloads.max(1))),
        }
    }

    pub fn batch_tool(&self) -> ImportHostFiles {
        ImportHostFiles {
            permits: Arc::clone(&self.permits),
        }
    }

    async fn run(
        &self,
        args: Value,
        config: &AppConfig,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        if !config.artifact_ingress.enabled {
            return native_import_disabled();
        }
        let Some(file_value) = args.get("file") else {
            return ToolResult::error("file must be a ChatGPT native-file object");
        };
        let Some(path) = arg_str(&args, "path") else {
            return ToolResult::error("path must be a string");
        };
        let file = match OpenAiFileParam::parse(file_value) {
            Ok(file) => file,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let target = match ImportTarget::parse(path, args.get("sha256")) {
            Ok(target) => target,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let transfer = match HostFileTransfer::new(&self.permits, config, cancellation) {
            Ok(transfer) => transfer,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let result = transfer.import(file, target).await;

        match result {
            Ok(receipt) => {
                let text = format!(
                    "Imported {} bytes to {} ({})",
                    receipt.bytes, receipt.path, receipt.sha256
                );
                let structured = serde_json::to_value(&receipt)
                    .expect("native-file import receipt must serialize");
                ToolResult::text(text).with_structured(structured)
            }
            Err(error) => ToolResult::error(error.to_string()),
        }
    }
}

impl Default for ImportHostFile {
    fn default() -> Self {
        Self::new(DEFAULT_ARTIFACT_MAX_CONCURRENT_DOWNLOADS)
    }
}

#[async_trait]
impl Tool for ImportHostFile {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn title(&self) -> Option<String> {
        Some("Import attached file".to_string())
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::new()
                .read_only(false)
                .destructive(false)
                .idempotent(false)
                .open_world(true),
        )
    }

    fn meta(&self) -> Option<MetaObject> {
        Some(
            serde_json::from_value(json!({
                "openai/fileParams": ["file"],
                "openai/toolInvocation/invoking": "Importing file",
                "openai/toolInvocation/invoked": "File imported"
            }))
            .expect("static native-file tool metadata must be an object"),
        )
    }

    fn description(&self) -> String {
        "Import one user-attached or ChatGPT-generated native file into the active project. The host supplies a temporary authorized OpenAI file reference; arbitrary URLs and local source paths are rejected. The destination is project-relative, created only after the complete file is verified, and never overwrites an existing path."
            .to_string()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "$defs": { "OpenAIFile": native_file_schema() },
            "properties": {
                "file": {
                    "$ref": "#/$defs/OpenAIFile",
                    "description": "Native file value authorized and supplied by ChatGPT."
                },
                "path": {
                    "type": "string",
                    "description": "New destination file path relative to the active project root."
                },
                "sha256": expected_sha256_schema()
            },
            "required": ["file", "path"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "bytes": { "type": "integer" },
                "sha256": { "type": "string" },
                "source": { "type": "string", "enum": ["openai_file"] },
                "mimeType": { "type": "string" }
            },
            "required": ["path", "bytes", "sha256", "source"],
            "additionalProperties": false
        }))
    }

    fn fills_structured_content(&self) -> bool {
        false
    }

    fn may_modify_project(&self) -> bool {
        true
    }

    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, config, &CancellationToken::new()).await
    }

    async fn call_with_context(
        &self,
        args: Value,
        config: &AppConfig,
        _session: &SessionState,
        context: &ToolRequestContext,
    ) -> ToolResult {
        self.run(args, config, &context.cancellation).await
    }
}

pub struct ImportHostFiles {
    permits: Arc<Semaphore>,
}

impl ImportHostFiles {
    pub const NAME: &'static str = "import_host_files";

    async fn run(
        &self,
        args: Value,
        config: &AppConfig,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        if !config.artifact_ingress.enabled {
            return native_import_disabled();
        }
        let requests = match parse_batch(&args) {
            Ok(requests) => requests,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let transfer = match HostFileTransfer::new(&self.permits, config, cancellation) {
            Ok(transfer) => transfer,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let concurrency = config
            .artifact_ingress
            .max_concurrent_downloads
            .clamp(1, MAX_BATCH_FILES);
        let mut receipts: Vec<_> = stream::iter(requests.into_iter().enumerate())
            .map(|(index, (file, target))| {
                let transfer = &transfer;
                async move {
                    let path = target.path().to_owned();
                    (index, path, transfer.import(file, target).await)
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;
        receipts.sort_unstable_by_key(|(index, _, _)| *index);

        let imported = receipts
            .iter()
            .filter(|(_, _, result)| result.is_ok())
            .count();
        let failed = receipts.len() - imported;
        let files: Vec<_> = receipts.into_iter().map(|(_, path, result)| match result {
            Ok(receipt) => json!({ "path": path, "receipt": receipt }),
            Err(error) => json!({ "path": path, "error": { "code": error.code(), "message": error.message() } }),
        }).collect();
        let summary = format!(
            "Imported {imported} file(s). {failed} file(s) failed. See the receipt for each destination."
        );
        let result = if imported == 0 {
            ToolResult::error(summary)
        } else {
            ToolResult::text(summary)
        };
        result.with_structured(json!({ "files": files, "imported": imported, "failed": failed }))
    }
}

fn parse_batch(args: &Value) -> ArtifactIngressResult<Vec<(OpenAiFileParam, ImportTarget)>> {
    let invalid = || {
        ArtifactIngressError::new(
            "invalid_file_batch",
            format!("Provide between 1 and {MAX_BATCH_FILES} files and one target for each file."),
        )
    };
    let files = args
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let targets = args
        .get("targets")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if !(1..=MAX_BATCH_FILES).contains(&files.len()) || files.len() != targets.len() {
        return Err(invalid());
    }
    let mut seen = HashSet::with_capacity(files.len());
    files
        .iter()
        .zip(targets)
        .map(|(file, target)| {
            let file = OpenAiFileParam::parse(file)?;
            let path = arg_str(target, "path").ok_or_else(invalid)?;
            let target = ImportTarget::parse(path, target.get("sha256"))?;
            if !seen.insert(target.path().to_lowercase()) {
                return Err(ArtifactIngressError::new(
                    "invalid_file_batch",
                    "Each file needs a distinct destination.",
                ));
            }
            Ok((file, target))
        })
        .collect()
}

#[async_trait]
impl Tool for ImportHostFiles {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn title(&self) -> Option<String> {
        Some("Import attached files".into())
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::new()
                .read_only(false)
                .destructive(false)
                .idempotent(false)
                .open_world(true),
        )
    }

    fn meta(&self) -> Option<MetaObject> {
        Some(
            serde_json::from_value(json!({
                "openai/fileParams": ["files"],
                "openai/toolInvocation/invoking": "Importing files",
                "openai/toolInvocation/invoked": "File import finished"
            }))
            .expect("static native-file metadata"),
        )
    }

    fn description(&self) -> String {
        format!(
            "Import up to {MAX_BATCH_FILES} ChatGPT-authorized attachments or generated files into new paths in the active project. Give one target for each file in the same order. Each file is verified and published independently. Check the ordered receipts before retrying failed files."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "$defs": { "OpenAIFile": native_file_schema() },
            "properties": {
                "files": { "type": "array", "minItems": 1, "maxItems": MAX_BATCH_FILES,
                    "items": { "$ref": "#/$defs/OpenAIFile" } },
                "targets": { "type": "array", "minItems": 1, "maxItems": MAX_BATCH_FILES,
                    "items": { "type": "object", "properties": {
                        "path": { "type": "string", "description": "New project-relative destination path." },
                        "sha256": expected_sha256_schema()
                    }, "required": ["path"], "additionalProperties": false } }
            },
            "required": ["files", "targets"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": { "files": { "type": "array", "items": { "type": "object" } },
                "imported": { "type": "integer" }, "failed": { "type": "integer" } },
            "required": ["files", "imported", "failed"],
            "additionalProperties": false
        }))
    }

    fn fills_structured_content(&self) -> bool {
        false
    }

    fn may_modify_project(&self) -> bool {
        true
    }

    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, config, &CancellationToken::new()).await
    }

    async fn call_with_context(
        &self,
        args: Value,
        config: &AppConfig,
        _session: &SessionState,
        context: &ToolRequestContext,
    ) -> ToolResult {
        self.run(args, config, &context.cancellation).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_matches_the_openai_native_file_contract() {
        let tool = ImportHostFile::default();
        let schema = tool.input_schema();
        let file = &schema["$defs"]["OpenAIFile"];
        assert_eq!(file["required"], json!(["download_url", "file_id"]));
        assert_eq!(file["properties"].as_object().unwrap().len(), 4);
        for property in ["download_url", "file_id", "mime_type", "file_name"] {
            assert_eq!(file["properties"][property]["type"], "string");
        }
        assert_eq!(schema["required"], json!(["file", "path"]));

        let meta = tool.meta().unwrap();
        assert_eq!(meta["openai/fileParams"], json!(["file"]));
        let annotations = tool.annotations().unwrap();
        assert_eq!(annotations.read_only_hint, Some(false));
        assert_eq!(annotations.destructive_hint, Some(false));
        assert_eq!(annotations.idempotent_hint, Some(false));
        assert_eq!(annotations.open_world_hint, Some(true));
    }

    #[test]
    fn batch_requires_aligned_native_files_and_distinct_destinations() {
        let tool = ImportHostFile::default().batch_tool();
        let schema = tool.input_schema();
        assert_eq!(tool.meta().unwrap()["openai/fileParams"], json!(["files"]));
        assert_eq!(
            schema["properties"]["files"]["items"]["$ref"],
            "#/$defs/OpenAIFile"
        );
        assert_eq!(schema["properties"]["files"]["maxItems"], MAX_BATCH_FILES);
        let native =
            json!({"download_url":"https://files.example.invalid/file", "file_id":"fixture"});
        let args = json!({ "files": [native, native], "targets": [{"path":"same.bin"}, {"path":"Same.bin"}] });
        match parse_batch(&args) {
            Ok(_) => panic!("case-colliding destinations were accepted"),
            Err(error) => assert_eq!(error.code(), "invalid_file_batch"),
        }
    }

    #[tokio::test]
    async fn batch_shares_single_file_admission_and_preserves_receipt_order() {
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(root.path().to_path_buf());
        config.artifact_ingress.request_timeout_ms = 20;
        config.artifact_ingress.max_concurrent_downloads = 1;
        let single = ImportHostFile::new(1);
        let batch = single.batch_tool();
        let _held = single.permits.acquire().await.unwrap();
        let native =
            json!({"download_url":"https://files.example.invalid/file", "file_id":"fixture"});
        let result = batch.call(
            json!({"files":[native, native], "targets":[{"path":"second.bin"},{"path":"first.bin"}]}),
            &config, &SessionState::new(),
        ).await;
        assert!(result.is_error);
        let receipt = result.structured_content.unwrap();
        assert_eq!(receipt["imported"], 0);
        assert_eq!(receipt["failed"], 2);
        assert_eq!(receipt["files"][0]["path"], "second.bin");
        assert_eq!(receipt["files"][1]["path"], "first.bin");
        for file in receipt["files"].as_array().unwrap() {
            assert_eq!(file["error"]["code"], "file_import_timed_out");
        }
        assert!(root.path().read_dir().unwrap().next().is_none());
    }

    #[tokio::test]
    async fn rejects_non_native_file_values_without_network_access() {
        let root = tempfile::tempdir().unwrap();
        let config = crate::config::default_config(root.path().to_path_buf());
        let result = ImportHostFile::default()
            .call(
                json!({ "file": "https://example.com/file", "path": "file.bin" }),
                &config,
                &SessionState::new(),
            )
            .await;
        assert!(result.is_error);
        assert!(result.joined_text().contains("invalid_file_reference"));
    }

    #[tokio::test]
    async fn concurrency_queue_is_bounded_by_the_request_deadline() {
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(root.path().to_path_buf());
        config.artifact_ingress.request_timeout_ms = 10;
        config.artifact_ingress.idle_timeout_ms = 10;
        let tool = ImportHostFile::new(1);
        let _held = tool.permits.acquire().await.unwrap();

        let result = tool
            .call(
                json!({
                    "file": {
                        "download_url": "https://files.oaiusercontent.com/object",
                        "file_id": "file_test"
                    },
                    "path": "file.bin"
                }),
                &config,
                &SessionState::new(),
            )
            .await;

        assert!(result.is_error);
        assert!(result.joined_text().contains("file_import_timed_out"));
        assert!(!root.path().join("file.bin").exists());
    }

    #[tokio::test]
    async fn mcp_cancellation_interrupts_the_concurrency_queue() {
        let root = tempfile::tempdir().unwrap();
        let config = crate::config::default_config(root.path().to_path_buf());
        let tool = ImportHostFile::new(1);
        let _held = tool.permits.acquire().await.unwrap();
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let context = ToolRequestContext {
            conversation: None,
            conversation_authorizations: Arc::new(
                crate::conversation_auth::ConversationAuthorizationStore::new(),
            ),
            review_checkpoints: Arc::new(crate::review::ReviewCheckpointManager::new()),
            artifact_egress: Arc::new(crate::artifact_egress::ArtifactEgressStore::new(
                config.artifact_egress.clone(),
            )),
            cancellation,
        };

        let result = tool
            .call_with_context(
                json!({
                    "file": {
                        "download_url": "https://files.oaiusercontent.com/object",
                        "file_id": "file_test"
                    },
                    "path": "file.bin"
                }),
                &config,
                &SessionState::new(),
                &context,
            )
            .await;

        assert!(result.is_error);
        assert!(result.joined_text().contains("file_import_cancelled"));
        assert!(!root.path().join("file.bin").exists());
    }
}
