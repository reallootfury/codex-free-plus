//! Bounded read-only clangd LSP client. Optional idle sessions are reused
//! only for the same canonical project; active failures drop the child.
use crate::{
    exec_sessions::SessionState,
    output_budget::{enforce_tool_result_budget, tool_output_token_budget},
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};
use tokio_util::sync::CancellationToken;

pub struct CodeNavigate;
const MAX_SOURCE: u64 = 2 * 1024 * 1024;
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const MAX_QUERIES: usize = 8;

struct Client {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    id: u64,
    diagnostic_uri: Option<String>,
    diagnostics: Option<Value>,
}

struct Session {
    client: Client,
    child: Child,
    _workspace: Option<tempfile::TempDir>,
    _slot: tokio::sync::OwnedSemaphorePermit,
}
struct Idle {
    root: PathBuf,
    backend: &'static str,
    generation: u64,
    session: Session,
    expiry: tokio::task::AbortHandle,
}
static POOL: OnceLock<Mutex<VecDeque<Idle>>> = OnceLock::new();
static GENERATION: AtomicU64 = AtomicU64::new(1);
static PROCESS_SLOTS: OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = OnceLock::new();
static PROCESS_WAITERS: AtomicU64 = AtomicU64::new(0);
struct Waiting;
impl Drop for Waiting {
    fn drop(&mut self) {
        PROCESS_WAITERS.fetch_sub(1, Ordering::AcqRel);
    }
}
async fn process_slot() -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    let slots = PROCESS_SLOTS
        .get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(3)))
        .clone();
    if let Ok(slot) = slots.clone().try_acquire_owned() {
        return Ok(slot);
    }
    PROCESS_WAITERS.fetch_add(1, Ordering::AcqRel);
    let _guard = Waiting;
    // Reclaim an idle process before waiting on an active one.
    {
        let mut entries = pool().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = entries.pop_back() {
            old.expiry.abort()
        }
    }
    slots.acquire_owned().await.map_err(|e| e.to_string())
}
fn pool() -> &'static Mutex<VecDeque<Idle>> {
    POOL.get_or_init(|| Mutex::new(VecDeque::new()))
}
fn take_idle(root: &Path, backend: &str) -> Option<Session> {
    let mut entries = pool().lock().unwrap_or_else(|e| e.into_inner());
    let i = entries
        .iter()
        .position(|entry| entry.root == root && entry.backend == backend)?;
    let mut entry = entries.remove(i)?;
    entry.expiry.abort();
    match entry.session.child.try_wait() {
        Ok(None) => Some(entry.session),
        _ => None,
    }
}
fn put_idle(root: PathBuf, backend: &'static str, session: Session, seconds: u64, max: usize) {
    if seconds == 0 || max == 0 || PROCESS_WAITERS.load(Ordering::Acquire) > 0 {
        return;
    }
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    let mut entries = pool().lock().unwrap_or_else(|e| e.into_inner());
    // Recheck under the pool lock to avoid stranding a newly queued request.
    if PROCESS_WAITERS.load(Ordering::Acquire) > 0 {
        return;
    }
    if let Some(i) = entries
        .iter()
        .position(|e| e.root == root && e.backend == backend)
    {
        let old = entries.remove(i).unwrap();
        old.expiry.abort();
    }
    let expiry = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        let mut entries = pool().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = entries.iter().position(|e| e.generation == generation) {
            entries.remove(i);
        }
    })
    .abort_handle();
    entries.push_front(Idle {
        root,
        backend,
        generation,
        session,
        expiry,
    });
    while entries.len() > max {
        if let Some(old) = entries.pop_back() {
            old.expiry.abort()
        }
    }
}

async fn start_session(
    root: &Path,
    config: &AppConfig,
    backend: &'static str,
) -> Result<Session, String> {
    let slot = process_slot().await?;
    let root_uri = reqwest::Url::from_directory_path(root).map_err(|_| "Invalid root URI")?;
    let mut command = Command::new(backend);
    let workspace = if backend == "jdtls" {
        Some(tempfile::tempdir().map_err(|e| e.to_string())?)
    } else {
        None
    };
    match backend {
        "clangd" => {
            command.args([
                "--background-index=false",
                "--enable-config=false",
                "--clang-tidy=false",
                "--pch-storage=memory",
                "--log=error",
                "-j=2",
            ]);
        }
        "pyright-langserver" | "typescript-language-server" => {
            command.arg("--stdio");
        }
        "bash-language-server" => {
            command.arg("start");
        }
        "jdtls" => {
            command.arg("-data").arg(workspace.as_ref().unwrap().path());
        }
        "rust-analyzer" | "sourcekit-lsp" => {}
        _ => return Err("Unsupported language server".into()),
    }
    command
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    crate::process_env::scrub_untrusted_child_env(&mut command, config);
    let mut child = command
        .spawn()
        .map_err(|e| format!("Cannot launch {backend}: {e}"))?;
    let mut client = Client {
        input: child.stdin.take().unwrap(),
        output: BufReader::new(child.stdout.take().unwrap()),
        id: 0,
        diagnostic_uri: None,
        diagnostics: None,
    };
    let options = if backend == "rust-analyzer" {
        json!({"cargo":{"buildScripts":{"enable":false}},"procMacro":{"enable":false},"checkOnSave":false})
    } else if backend == "typescript-language-server" {
        config
            .performance
            .typescript_tsserver_path
            .as_ref()
            .map(|path| json!({"tsserver":{"path":path}}))
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    let init=client.request("initialize",json!({"processId":std::process::id(),"rootUri":root_uri.as_str(),"workspaceFolders":[{"uri":root_uri.as_str(),"name":root.file_name().unwrap_or_default().to_string_lossy()}],"initializationOptions":options,"capabilities":{"general":{"positionEncodings":["utf-16"]},"textDocument":{"documentSymbol":{"hierarchicalDocumentSymbolSupport":true}}}})).await?;
    if init["capabilities"]["positionEncoding"]
        .as_str()
        .is_some_and(|v| v != "utf-16")
    {
        return Err("Language server did not negotiate UTF-16 positions".into());
    }
    client.notify("initialized", json!({})).await?;
    Ok(Session {
        client,
        child,
        _workspace: workspace,
        _slot: slot,
    })
}
impl Client {
    async fn notification(&mut self, reply: &Value) -> Result<(), String> {
        if reply["method"] == "textDocument/publishDiagnostics"
            && reply["params"]["uri"].as_str() == self.diagnostic_uri.as_deref()
            && reply["params"]["diagnostics"].is_array()
        {
            self.diagnostics = Some(reply["params"]["diagnostics"].clone());
        }
        if let Some(id) = reply.get("id") {
            self.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Client request not supported"}})).await?;
        }
        Ok(())
    }
    async fn document_diagnostics(&mut self) -> Result<Value, String> {
        for _ in 0..256 {
            if let Some(value) = self.diagnostics.as_ref() {
                return Ok(value.clone());
            }
            let reply = self.receive().await?;
            if reply.get("method").is_some() {
                self.notification(&reply).await?;
            }
        }
        Err("No diagnostic notification received".into())
    }
    async fn send(&mut self, msg: Value) -> Result<(), String> {
        let bytes = serde_json::to_vec(&msg).map_err(|e| e.to_string())?;
        self.input
            .write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        self.input
            .write_all(&bytes)
            .await
            .map_err(|e| e.to_string())?;
        self.input.flush().await.map_err(|e| e.to_string())
    }
    async fn receive(&mut self) -> Result<Value, String> {
        let mut length = None;
        let mut remaining = 8192u64;
        loop {
            let mut line = String::new();
            let read = (&mut self.output)
                .take(remaining)
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            if read == 0 || !line.ends_with('\n') {
                return Err("Language server closed or invalid header".into());
            }
            remaining = remaining.saturating_sub(read as u64);
            if line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("Content-Length") {
                    if length.is_some() {
                        return Err("Duplicate Content-Length".into());
                    }
                    length = value.trim().parse::<usize>().ok();
                }
            }
        }
        let length = length
            .filter(|n| *n <= MAX_MESSAGE)
            .ok_or("Invalid or oversized language-server message")?;
        let mut body = vec![0; length];
        self.output
            .read_exact(&mut body)
            .await
            .map_err(|e| e.to_string())?;
        serde_json::from_slice(&body).map_err(|e| e.to_string())
    }
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        for _ in 0..256 {
            let reply = self.receive().await?;
            if reply.get("method").is_some() {
                self.notification(&reply).await?;
                continue;
            }
            if reply.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = reply.get("error") {
                    return Err(format!("Language server: {error}"));
                }
                return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err("Too many intervening language-server messages".into())
    }
    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await
    }
}

fn scoped_file(input: &str, root: &Path) -> Result<PathBuf, String> {
    let path = resolve_safe_path(input, root, false)?;
    let canonical = path.canonicalize().map_err(|e| e.to_string())?;
    let canonical_root = root.canonicalize().map_err(|e| e.to_string())?;
    if !canonical.starts_with(canonical_root) || !canonical.is_file() {
        return Err("File must be inside project".into());
    }
    Ok(canonical)
}

fn language(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()? {
        "c" => Some("c"),
        "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Some("cpp"),
        "m" => Some("objective-c"),
        "mm" => Some("objective-cpp"),
        "rs" => Some("rust"),
        "swift" => Some("swift"),
        "py" | "pyi" => Some("python"),
        "js" | "mjs" | "cjs" => Some("javascript"),
        "jsx" => Some("javascriptreact"),
        "ts" | "mts" | "cts" => Some("typescript"),
        "tsx" => Some("typescriptreact"),
        "java" => Some("java"),
        "sh" | "bash" => Some("shellscript"),
        _ => None,
    }
}

fn backend_for(language: &str) -> &'static str {
    match language {
        "rust" => "rust-analyzer",
        "swift" => "sourcekit-lsp",
        "python" => "pyright-langserver",
        "javascript" | "javascriptreact" | "typescript" | "typescriptreact" => {
            "typescript-language-server"
        }
        "java" => "jdtls",
        "shellscript" => "bash-language-server",
        _ => "clangd",
    }
}

fn check_backend(config: &AppConfig, backend: &str) -> Result<(), String> {
    if !config.performance.lsp_backends.iter().any(|b| b == backend) {
        return Err(format!(
            "{backend} is not enabled in performance.lspBackends"
        ));
    }
    if !config.allowed_commands.iter().any(|c| c == backend) {
        return Err(format!(
            "{backend} must be explicitly enabled in allowedCommands"
        ));
    }
    Ok(())
}

fn scoped_locations(value: Value, root: &Path) -> Value {
    // clangd returns Location or LocationLink, singly or in an array.
    let list = match value {
        Value::Array(v) => v,
        Value::Null => Vec::new(),
        v => vec![v],
    };
    Value::Array(
        list.into_iter()
            .filter_map(|mut item| {
                let key = if item.get("targetUri").is_some() {
                    "targetUri"
                } else {
                    "uri"
                };
                let uri = reqwest::Url::parse(item.get(key)?.as_str()?).ok()?;
                let path = uri.to_file_path().ok()?.canonicalize().ok()?;
                let relative = path.strip_prefix(root).ok()?;
                item.as_object_mut()?.remove(key);
                item.as_object_mut()?
                    .insert("path".into(), json!(relative.to_string_lossy()));
                Some(item)
            })
            .collect(),
    )
}

fn rename_preview(value: Value, root: &Path) -> Result<Value, String> {
    // Accept plain text edits only. Never apply workspace edits or silently
    // discard edits outside the project: that would make a rename incomplete.
    if value.get("documentChanges").is_some() {
        return Err("Versioned or resource edits are not supported in rename previews".into());
    }
    let changes = value
        .get("changes")
        .and_then(Value::as_object)
        .ok_or("clangd did not return a text-edit map")?;
    let mut result = Vec::new();
    for (uri, edits) in changes {
        let path = reqwest::Url::parse(uri)
            .ok()
            .and_then(|u| u.to_file_path().ok())
            .and_then(|p| p.canonicalize().ok())
            .ok_or("Invalid rename edit path")?;
        let relative = path
            .strip_prefix(root)
            .map_err(|_| "Rename would touch a file outside the project")?;
        if !path.is_file() || !edits.is_array() {
            return Err("Invalid rename edit".into());
        }
        result.push(json!({"path":relative.to_string_lossy(),"edits":edits}));
    }
    Ok(
        json!({"preview_only":true,"position_encoding":"zero-based UTF-16 LSP ranges","files":result}),
    )
}

async fn call_hierarchy(
    client: &mut Client,
    params: Value,
    kind: &str,
    root: &Path,
) -> Result<Value, String> {
    let prepared = client
        .request("textDocument/prepareCallHierarchy", params)
        .await?;
    let mut edges = Vec::new();
    let mut limited = false;
    let items = prepared.as_array().map(Vec::as_slice).unwrap_or(&[]);
    if items.len() > 8 {
        limited = true;
    }
    for item in items.iter().take(8) {
        if scoped_locations(json!([item]), root)
            .as_array()
            .is_none_or(|a| a.is_empty())
        {
            continue;
        }
        let method = if kind == "callers" {
            "callHierarchy/incomingCalls"
        } else {
            "callHierarchy/outgoingCalls"
        };
        let key = if kind == "callers" { "from" } else { "to" };
        let value = client.request(method, json!({"item":item})).await?;
        for edge in value.as_array().map(Vec::as_slice).unwrap_or(&[]) {
            if edges.len() >= 256 {
                limited = true;
                break;
            }
            let target = &edge[key];
            let scoped = scoped_locations(json!([target]), root);
            if let Some(location) = scoped.as_array().and_then(|a| a.first()) {
                edges.push(json!({"name":location["name"],"kind":location["kind"],"path":location["path"],"range":location["range"],"selectionRange":location["selectionRange"],"fromRanges":edge["fromRanges"]}));
            }
        }
    }
    Ok(
        json!({"edges":edges,"limited":limited,"scope":"project-local one-hop calls; clangd index coverage may be incomplete"}),
    )
}

struct SourcePositions<'a> {
    source: &'a str,
    checkpoints: Vec<usize>,
    cursor_line: usize,
    cursor_byte: usize,
    reached_end: bool,
}

impl<'a> SourcePositions<'a> {
    const STRIDE: usize = 256;

    fn new(source: &'a str) -> Self {
        Self {
            source,
            checkpoints: Vec::new(),
            cursor_line: 0,
            cursor_byte: 0,
            reached_end: false,
        }
    }

    fn line_start(&mut self, line: usize) -> Option<usize> {
        let bytes = self.source.as_bytes();
        if line == self.cursor_line {
            return Some(self.cursor_byte);
        }
        if line < self.cursor_line {
            let block = line / Self::STRIDE;
            let start = if block == 0 {
                0
            } else {
                self.checkpoints[block - 1]
            };
            let remainder = line % Self::STRIDE;
            return if remainder == 0 {
                Some(start)
            } else {
                memchr::memchr_iter(b'\n', &bytes[start..])
                    .nth(remainder - 1)
                    .map(|next| start + next + 1)
            };
        }
        if self.reached_end {
            return None;
        }

        // Index only the requested prefix. Backward lookups need to visit
        // at most 255 previous newlines. At 2 MiB the index is at most 64 KiB.
        let base = self.cursor_byte;
        for next in memchr::memchr_iter(b'\n', &bytes[base..]) {
            self.cursor_line += 1;
            self.cursor_byte = base + next + 1;
            if self.cursor_line % Self::STRIDE == 0 {
                self.checkpoints.push(self.cursor_byte);
            }
            if line == self.cursor_line {
                return Some(self.cursor_byte);
            }
        }
        self.reached_end = true;
        None
    }

    fn utf16_offset(&mut self, position: &Value) -> Option<usize> {
        let line = usize::try_from(position["line"].as_u64()?).ok()?;
        let column = usize::try_from(position["character"].as_u64()?).ok()?;
        let start = self.line_start(line)?;
        let text = self.source[start..]
            .split('\n')
            .next()?
            .trim_end_matches('\r');
        if text.as_bytes().get(..column)?.is_ascii() {
            return Some(start + column);
        }
        let mut units = 0;
        for (byte, ch) in text.char_indices() {
            if units == column {
                return Some(start + byte);
            }
            units += ch.len_utf16();
            if units > column {
                return None;
            }
        }
        (units == column).then_some(start + text.len())
    }
}

fn symbol_source(value: &Value, name: &str, positions: &mut SourcePositions<'_>) -> Value {
    fn walk(
        items: &Value,
        name: &str,
        positions: &mut SourcePositions<'_>,
        depth: usize,
        budget: &mut usize,
        out: &mut Vec<Value>,
        limited: &mut bool,
    ) {
        if depth > 32 {
            *limited = true;
            return;
        }
        for item in items.as_array().into_iter().flatten() {
            if out.len() >= 8 || *budget == 0 {
                *limited = true;
                return;
            }
            if item["name"].as_str() == Some(name) {
                // Only hierarchical document-local ranges, never arbitrary
                // locations returned by a language server.
                if let (Some(start), Some(end)) = (
                    positions.utf16_offset(&item["range"]["start"]),
                    positions.utf16_offset(&item["range"]["end"]),
                ) {
                    if end >= start {
                        let source = positions.source;
                        let mut shown = (end - start).min(*budget).min(16384);
                        while !source.is_char_boundary(start + shown) {
                            shown -= 1
                        }
                        *budget -= shown;
                        *limited |= shown < end - start;
                        out.push(json!({"name":name,"range":item["range"],"byte_offset":start,"byte_length":end-start,"source":&source[start..start+shown],"truncated":shown<end-start}));
                    }
                }
            }
            walk(
                &item["children"],
                name,
                positions,
                depth + 1,
                budget,
                out,
                limited,
            );
        }
    }
    let mut out = Vec::new();
    let mut budget = 16384;
    let mut limited = false;
    walk(value, name, positions, 0, &mut budget, &mut out, &mut limited);
    json!({"matches":out,"limited":limited,"scope":"Ranges from current document-symbol response, UTF-16 positions mapped to the exact opened source. Flat symbol locations are not extracted."})
}

pub(super) async fn navigate(args: Value, config: &AppConfig) -> Result<Value, String> {
    let root = config.work_dir.canonicalize().map_err(|e| e.to_string())?;
    let input = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or("path is required")?;
    let file = scoped_file(input, &config.work_dir)?;
    let lang = language(&file).ok_or("Unsupported source file extension")?;
    let backend = backend_for(lang);
    check_backend(config, backend)?;
    let mut source = String::new();
    let mut opened = tokio::fs::File::open(&file)
        .await
        .map_err(|e| e.to_string())?;
    (&mut opened)
        .take(MAX_SOURCE + 1)
        .read_to_string(&mut source)
        .await
        .map_err(|e| e.to_string())?;
    if source.len() as u64 > MAX_SOURCE {
        return Err("Source exceeds 2 MiB navigation limit".into());
    }
    let queries = args
        .get("queries")
        .and_then(Value::as_array)
        .ok_or("queries is required")?;
    if queries.is_empty() || queries.len() > MAX_QUERIES {
        return Err("Supply 1 to 8 queries".into());
    }
    let mut methods = Vec::new();
    for q in queries {
        let kind = q.get("kind").and_then(Value::as_str).unwrap_or("");
        let method = match kind {
            "symbols" | "symbol_source" => "textDocument/documentSymbol",
            "definition" => "textDocument/definition",
            "references" => "textDocument/references",
            "hover" => "textDocument/hover",
            "rename_preview" => "textDocument/rename",
            "callers" | "callees" => "textDocument/prepareCallHierarchy",
            "diagnostics" => "textDocument/publishDiagnostics",
            _ => return Err("Unsupported navigation kind".into()),
        };
        let position = if matches!(kind, "symbols" | "symbol_source" | "diagnostics") {
            None
        } else {
            let line = q
                .get("line")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .ok_or("line is 1-based")?;
            let column = q
                .get("column")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .ok_or("column is 1-based UTF-16")?;
            let line_text = source
                .split('\n')
                .nth(usize::try_from(line - 1).map_err(|_| "Invalid line")?)
                .ok_or("Line outside file")?;
            if column - 1 > line_text.encode_utf16().count() as u64 {
                return Err("Column outside line".into());
            }
            Some(json!({"line":line-1,"character":column-1}))
        };
        let new_name = if kind == "rename_preview" {
            let name = q
                .get("new_name")
                .and_then(Value::as_str)
                .ok_or("new_name is required")?;
            if name.len() > 128
                || !name
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err("new_name must be a simple C identifier".into());
            }
            Some(name)
        } else if kind == "symbol_source" {
            Some(
                q["symbol"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 512)
                    .ok_or("symbol name required")?,
            )
        } else {
            None
        };
        methods.push((kind, method, position, new_name));
    }
    let uri = reqwest::Url::from_file_path(&file).map_err(|_| "Invalid file URI")?;
    let reuse = args.get("reuse_session").and_then(Value::as_bool) == Some(true)
        && config.performance.lsp_idle_seconds > 0
        && !methods.iter().any(|m| m.0 == "diagnostics");
    // A fresh request also discards the prior idle process for this root.
    let existing = take_idle(&root, backend);
    let (mut session, reused) = match (reuse, existing) {
        (true, Some(session)) => (session, true),
        _ => (start_session(&root, config, backend).await?, false),
    };
    let client = &mut session.client;
    client.diagnostic_uri = Some(uri.to_string());
    client.diagnostics = None;
    client.notify("textDocument/didOpen",json!({"textDocument":{"uri":uri.as_str(),"languageId":lang,"version":1,"text":source}})).await?;
    let mut results = Vec::new();
    let mut positions = SourcePositions::new(&source);
    let mut healthy = true;
    for (kind, method, position, new_name) in methods {
        let mut params = json!({"textDocument":{"uri":uri.as_str()}});
        if let Some(position) = position {
            params["position"] = position
        }
        if kind == "references" {
            params["context"] = json!({"includeDeclaration":true})
        }
        if let Some(name) = new_name.filter(|_| kind == "rename_preview") {
            params["newName"] = json!(name)
        }
        let result = match kind {
            "diagnostics"=>client.document_diagnostics().await.map(|value|{
                let items=value.as_array().unwrap();
                json!({"diagnostics":items.iter().take(256).map(|d|json!({"range":d["range"],"severity":d["severity"],"code":d["code"],"source":d["source"],"message":d["message"]})).collect::<Vec<_>>(),"total":items.len(),"limited":items.len()>256})
            }),
            "callers"|"callees"=>call_hierarchy(client,params,kind,&root).await,
            _=>client.request(method, params).await,
        };
        match result {
            Ok(value) => {
                let value = if kind == "definition" || kind == "references" {
                    scoped_locations(value, &root)
                } else if kind == "rename_preview" {
                    match rename_preview(value, &root) {
                        Ok(value) => value,
                        Err(error) => {
                            results.push(json!({"kind":kind,"error":error}));
                            continue;
                        }
                    }
                } else if kind == "symbol_source" {
                    symbol_source(&value, new_name.unwrap(), &mut positions)
                } else {
                    value
                };
                results.push(json!({"kind":kind,"result":value}));
            }
            Err(error) => {
                healthy = false;
                results.push(json!({"kind":kind,"error":error}));
            }
        }
    }
    if reuse
        && healthy
        && client
            .notify(
                "textDocument/didClose",
                json!({"textDocument":{"uri":uri.as_str()}}),
            )
            .await
            .is_ok()
    {
        put_idle(
            root.clone(),
            backend,
            session,
            config.performance.lsp_idle_seconds,
            config.performance.lsp_idle_max,
        );
    }
    Ok(
        json!({"path":file.strip_prefix(&root).unwrap().to_string_lossy(),"backend":backend,"reused_session":reused,"scope":"single document; project-local returned locations only; references may be incomplete; use fresh requests after header or build configuration changes","results":results}),
    )
}

async fn run(args: Value, config: &AppConfig, token: CancellationToken) -> ToolResult {
    let pretty = args.get("pretty").and_then(Value::as_bool) == Some(true);
    let _permit = match config.scan_scheduler.acquire(2, &token).await {
        Ok(permit) => permit,
        Err(error) => return ToolResult::error(error),
    };
    let reuse = args["reuse_session"] == true;
    let mut retry = args.clone();
    retry["reuse_session"] = json!(false);
    let response = tokio::select! {
        _=token.cancelled()=>return ToolResult::error("Navigation cancelled"),
        r=tokio::time::timeout(Duration::from_secs(25),async{
            let first=navigate(args,config).await;
            let transport_error=|e:&str|e.contains("closed or invalid header")||e.to_ascii_lowercase().contains("broken pipe")||e.contains("early eof");
            let failed=reuse&&match &first{
                Err(e)=>transport_error(e),
                Ok(v)=>v["reused_session"]==true&&v["results"].as_array().is_some_and(|a|a.iter().any(|r|r["error"].as_str().is_some_and(transport_error))),
            };
            if failed{let mut value=navigate(retry,config).await?;value["recovered_session"]=json!(true);Ok(value)}else{first}
        })=>r,
    };
    match response {
        Ok(Ok(value)) => {
            let serialized = if pretty {
                serde_json::to_string_pretty(&value)
            } else {
                serde_json::to_string(&value)
            }
            .unwrap();
            let mut result = ToolResult::text(serialized);
            enforce_tool_result_budget(&mut result, tool_output_token_budget(config));
            result
        }
        Ok(Err(error)) => ToolResult::error(error),
        Err(_) => ToolResult::error("Language server navigation timed out"),
    }
}

#[async_trait]
impl Tool for CodeNavigate {
    fn name(&self) -> &'static str {
        "code_navigate"
    }
    fn description(&self) -> String {
        "Semantic navigation using explicitly enabled, installed language servers selected by source extension. Supports C-family, Swift, Rust, Python, JavaScript/TypeScript, Java and shell adapters; capabilities vary by server. Batch up to eight queries for a file. Positions are one-based UTF-16 columns. Rename previews never apply edits. Requires backend in performance.lspBackends and allowedCommands; external servers may run project analysis subprocesses.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"},"reuse_session":{"type":"boolean","description":"Opt in to a short-lived reusable language server. Default false; use fresh requests after header or build changes."},"pretty":{"type":"boolean","description":"Indented JSON (default compact)"},"queries":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"object","properties":{"kind":{"enum":["symbols","symbol_source","definition","references","hover","rename_preview","diagnostics","callers","callees"]},"symbol":{"type":"string","description":"Exact document-symbol name for symbol_source"},"line":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1},"new_name":{"type":"string","description":"New identifier for rename_preview"}},"required":["kind"]}}},"required":["path","queries"]})
    }
    async fn call(&self, args: Value, config: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, config, CancellationToken::new()).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        config: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, config, ctx.cancellation.child_token()).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utf16_ranges_reject_surrogate_splits_and_extract_source() {
        let s = "a😀b\nint answer;";
        let mut positions = SourcePositions::new(s);
        assert_eq!(positions.utf16_offset(&json!({"line":0,"character":2})), None);
        assert_eq!(positions.utf16_offset(&json!({"line":0,"character":3})), Some(5));
        let v = symbol_source(
            &json!([{"name":"answer","range":{"start":{"line":1,"character":0},"end":{"line":1,"character":11}}}]),
            "answer",
            &mut positions,
        );
        assert_eq!(v["matches"][0]["source"], "int answer;");
    }
    #[test]
    fn utf16_ranges_reuse_checkpoints_across_reverse_and_out_of_range_lookups() {
        let line = "éx😀\r\n";
        let source = line.repeat(513);
        let mut positions = SourcePositions::new(&source);
        assert_eq!(positions.utf16_offset(&json!({"line":u64::MAX,"character":0})), None);
        assert_eq!(positions.utf16_offset(&json!({"line":513,"character":0})), Some(source.len()));
        assert_eq!(positions.utf16_offset(&json!({"line":512,"character":4})), Some(512 * line.len() + 7));
        assert_eq!(positions.utf16_offset(&json!({"line":511,"character":5})), None);
        assert_eq!(positions.utf16_offset(&json!({"line":256,"character":2})), Some(256 * line.len() + 3));
        assert_eq!(positions.utf16_offset(&json!({"line":255,"character":3})), None);
        assert_eq!(positions.utf16_offset(&json!({"line":0,"character":1})), Some(2));
        assert_eq!(positions.checkpoints, vec![256 * line.len(), 512 * line.len()]);
    }
    async fn verify_backend(backend: &str, path: &str, source: &str, symbol: &str) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(path), source).unwrap();
        if backend == "rust-analyzer" {
            std::fs::write(root.path().join("Cargo.toml"),"[package]\nname='fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='sample.rs'\n").unwrap();
        }
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        cfg.performance.lsp_backends.push(backend.into());
        cfg.allowed_commands.push(backend.into());
        if backend == "typescript-language-server" {
            cfg.performance.typescript_tsserver_path =
                std::env::var("CODEX_FREE_TEST_TSSERVER").ok();
        }
        let result = run(
            json!({"path":path,"queries":[{"kind":"symbols"}]}),
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{backend}: {}", result.joined_text());
        let value: Value = serde_json::from_str(&result.joined_text()).unwrap();
        assert_eq!(value["backend"], backend);
        assert!(
            value["results"][0]["result"].as_array().is_some_and(|a| a
                .iter()
                .any(|s| s["name"].as_str().is_some_and(|n| n.contains(symbol)))),
            "{backend}: {value}"
        );
    }
    #[tokio::test]
    #[ignore = "requires installed rust-analyzer"]
    async fn real_rust_analyzer_symbols() {
        verify_backend(
            "rust-analyzer",
            "sample.rs",
            "fn answer() -> i32 { 42 }\n",
            "answer",
        )
        .await
    }
    #[tokio::test]
    #[ignore = "requires installed pyright"]
    async fn real_pyright_symbols() {
        verify_backend(
            "pyright-langserver",
            "sample.py",
            "def answer():\n    return 42\n",
            "answer",
        )
        .await
    }
    #[tokio::test]
    #[ignore = "requires installed typescript-language-server"]
    async fn real_typescript_symbols() {
        verify_backend(
            "typescript-language-server",
            "sample.ts",
            "function answer(): number { return 42; }\n",
            "answer",
        )
        .await
    }
    #[tokio::test]
    #[ignore = "requires installed bash-language-server"]
    async fn real_bash_symbols() {
        verify_backend(
            "bash-language-server",
            "sample.sh",
            "answer() { echo 42; }\n",
            "answer",
        )
        .await
    }
    #[tokio::test]
    #[ignore = "requires installed jdtls"]
    async fn real_java_symbols() {
        verify_backend(
            "jdtls",
            "Sample.java",
            "class Sample { int answer() { return 42; } }\n",
            "Sample",
        )
        .await
    }
    #[test]
    fn backend_mapping_and_opt_in() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        for (name, backend) in [
            ("a.c", "clangd"),
            ("a.swift", "sourcekit-lsp"),
            ("a.rs", "rust-analyzer"),
            ("a.py", "pyright-langserver"),
            ("a.ts", "typescript-language-server"),
            ("a.java", "jdtls"),
            ("a.sh", "bash-language-server"),
        ] {
            assert_eq!(backend_for(language(Path::new(name)).unwrap()), backend);
            if backend != "clangd" {
                assert!(check_backend(&cfg, backend).is_err());
            }
        }
        cfg.performance.lsp_backends.push("sourcekit-lsp".into());
        cfg.allowed_commands.push("sourcekit-lsp".into());
        assert!(check_backend(&cfg, "sourcekit-lsp").is_ok());
    }
    #[tokio::test]
    #[ignore = "requires installed sourcekit-lsp"]
    async fn real_sourcekit_swift_symbols() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("sample.swift"),
            "func answer() -> Int { return 42 }\n",
        )
        .unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        cfg.performance.lsp_backends.push("sourcekit-lsp".into());
        cfg.allowed_commands.push("sourcekit-lsp".into());
        let result = run(
            json!({"path":"sample.swift","queries":[{"kind":"symbols"}]}),
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.joined_text());
        let v: Value = serde_json::from_str(&result.joined_text()).unwrap();
        assert_eq!(v["backend"], "sourcekit-lsp");
        assert!(
            v["results"][0]["result"].as_array().is_some_and(|a| a
                .iter()
                .any(|s| s["name"].as_str().is_some_and(|n| n.contains("answer")))),
            "{v}"
        );
    }
    #[tokio::test]
    async fn requires_explicit_permission() {
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(root.path().to_path_buf());
        config.allowed_commands.retain(|s| s != "clangd");
        assert!(
            check_backend(&config, "clangd")
                .unwrap_err()
                .contains("allowedCommands")
        );
    }
    #[cfg(unix)]
    #[test]
    fn scoped_file_rejects_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape.c")).unwrap();
        assert!(scoped_file("escape.c", root.path()).is_err());
    }
    #[tokio::test]
    #[ignore = "requires installed clangd"]
    async fn real_clangd_reuses_session_and_reopens_edited_source() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sample.c");
        std::fs::write(&path, "int first(void) { return 1; }\n").unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        cfg.allowed_commands.push("clangd".into());
        cfg.performance.lsp_idle_seconds = 1;
        let args = json!({"path":"sample.c","reuse_session":true,"queries":[{"kind":"symbols"}]});
        let a = navigate(args.clone(), &cfg).await.unwrap();
        assert_eq!(a["reused_session"], false);
        assert!(
            a["results"][0]["result"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "first")
        );
        std::fs::write(&path, "int other(void) { return 2; }\n").unwrap();
        let b = navigate(args.clone(), &cfg).await.unwrap();
        assert_eq!(b["reused_session"], true);
        assert!(
            b["results"][0]["result"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "other"),
            "{b}"
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let c = navigate(args, &cfg).await.unwrap();
        assert_eq!(c["reused_session"], false);
        let _ = take_idle(&root.path().canonicalize().unwrap(), "clangd");
    }

    #[tokio::test]
    #[ignore = "requires installed clangd"]
    async fn real_clangd_diagnostics_and_incoming_calls() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("sample.c"),"int sum(void) { return 1; }\nint main(void) { return sum(); }\nint bad(void) { return missing; }\n").unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        cfg.allowed_commands.push("clangd".into());
        let r=run(json!({"path":"sample.c","queries":[{"kind":"diagnostics"},{"kind":"callers","line":1,"column":5}]}),&cfg,CancellationToken::new()).await;
        assert!(!r.is_error, "{}", r.joined_text());
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert!(
            v["results"][0]["result"]["diagnostics"]
                .as_array()
                .is_some_and(|a| a
                    .iter()
                    .any(|d| d["message"].as_str().unwrap_or("").contains("missing"))),
            "{v}"
        );
        assert!(
            v["results"][1]["result"]["edges"]
                .as_array()
                .is_some_and(|a| a.iter().any(|d| d["name"] == "main")),
            "{v}"
        );
    }

    #[tokio::test]
    #[ignore = "requires installed clangd"]
    async fn real_clangd_symbols_and_definition() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("sample.c"),
            "int sum(int a, int b) { return a+b; }\nint main(void) { return sum(1,2); }\n",
        )
        .unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        cfg.allowed_commands.push("clangd".into());
        let result=run(json!({"path":"sample.c","queries":[{"kind":"symbols"},{"kind":"definition","line":2,"column":26},{"kind":"hover","line":2,"column":26},{"kind":"references","line":2,"column":26},{"kind":"rename_preview","line":2,"column":26,"new_name":"total"},{"kind":"symbol_source","symbol":"sum"}]}),&cfg,CancellationToken::new()).await;
        assert!(!result.is_error, "{}", result.joined_text());
        let value: Value = serde_json::from_str(&result.joined_text()).unwrap();
        assert!(
            value["results"][5]["result"]["matches"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v["source"]
                    .as_str()
                    .is_some_and(|s| s.contains("return a+b")))),
            "{value}"
        );
        assert!(
            value["results"][0]["result"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "sum"),
            "{value}"
        );
        assert_eq!(
            value["results"][1]["result"][0]["path"], "sample.c",
            "{value}"
        );
        assert!(!value["results"][2]["result"].is_null(), "{value}");
        assert!(
            value["results"][3]["result"]
                .as_array()
                .is_some_and(|v| v.len() >= 2),
            "{value}"
        );
        assert_eq!(
            value["results"][4]["result"]["preview_only"], true,
            "{value}"
        );
        assert!(
            value["results"][4]["result"]["files"][0]["edits"]
                .as_array()
                .is_some_and(|v| v.len() >= 2),
            "{value}"
        );
        assert!(
            std::fs::read_to_string(root.path().join("sample.c"))
                .unwrap()
                .contains("return sum(1,2)")
        );
    }
}
