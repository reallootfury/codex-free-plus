//! MCP server: the [`CodexHandler`] that implements rmcp's `ServerHandler`, plus
//! the axum wiring (`/mcp` Streamable HTTP, `/health`, CORS, bearer auth).
//!
//! Ports `src/server.ts`. rmcp's `StreamableHttpService` owns the transport and
//! MCP session lifecycle: the service factory runs once per transport session.
//! Generic clients keep resident commands in their transport [`SessionState`],
//! while ChatGPT's stable conversation metadata selects server-owned command
//! state and review checkpoints that survive transport replacement. The embedded
//! review resource remains presentation-only.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::{Router, extract::State, response::Json, routing::get, serve::ListenerExt};
use rmcp::{
    ErrorData as McpError, ServerHandler,
    model::{
        CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        ExtensionCapabilities, Implementation, InitializeResult, ListResourcesResult,
        ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
        ReadResourceResult, ServerCapabilities, ServerInfo,
    },
    service::{RequestContext, RoleServer},
    transport::streamable_http_server::{
        StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};

use crate::artifact_egress::{ARTIFACT_RESOURCE_URI_PREFIX, ArtifactEgressStore};
use crate::audit::{
    AuditLogger, AuditScope, argument_field_names, summarize_arguments, summarize_output,
};
use crate::auth::{generate_internal_bearer_token, require_auth};
use crate::conversation_auth::{AUTHORIZATION_TOOL_WIRE_NAME, ConversationAuthorizationStore};
use crate::exec_sessions::{ConversationExecSessionStore, SessionState};
use crate::instructions::build_initial_instructions;
use crate::openai_tunnel::TunnelHealth;
use crate::output_budget::{
    enforce_tool_result_budget, fill_text_mirror_with_budget, tool_output_token_budget, inspection_config, inspection_schema,
};
use crate::project_bindings::{ConversationIdentity, ProjectBindingStore};
use crate::registry::load_tools_for_config;
use crate::review::{ReviewAvailability, ReviewCheckpointManager, ReviewOwner};
use crate::review_ui;
use crate::tool::{Tool, ToolCallIdentity, ToolRequestContext};
use crate::tool_logging::ToolCallLogger;
use crate::tools::set_project_root::{SetProjectRoot, select_and_render};
use crate::types::{AppConfig, ToolContent, ToolResult};

const HTTP_SERVER_STOP_TIMEOUT: Duration = Duration::from_secs(10);

// Tunnel supervision (native OpenAI tunnel mode). The HTTP server stays up across
// tunnel restarts; only the outbound tunnel-client process is replaced.
/// How often the running tunnel's local health endpoints are probed.
const TUNNEL_HEALTH_INTERVAL: Duration = Duration::from_secs(10);
/// Consecutive failed health probes that mark the tunnel dead and trigger a restart.
const TUNNEL_HEALTH_FAIL_THRESHOLD: u32 = 3;
/// Circuit breaker: more than this many restarts inside [`TUNNEL_BREAKER_WINDOW`]
/// means the tunnel is flapping unrecoverably, so supervision gives up.
const TUNNEL_BREAKER_MAX_RESTARTS: usize = 5;
const TUNNEL_BREAKER_WINDOW: Duration = Duration::from_secs(60);
/// Backoff before a restart grows by this step per attempt in the current window,
/// capped at [`TUNNEL_RESTART_BACKOFF_MAX`].
const TUNNEL_RESTART_BACKOFF_STEP: Duration = Duration::from_secs(1);
const TUNNEL_RESTART_BACKOFF_MAX: Duration = Duration::from_secs(5);

type HttpServerTask = JoinHandle<Result<(), std::io::Error>>;

/// One MCP session: shared config and tool registry, plus this session's own
/// mutable state.
pub struct CodexHandler {
    config: Arc<AppConfig>,
    tools: Arc<DispatchRegistry>,
    project_bindings: Arc<ProjectBindingStore>,
    conversation_authorizations: Arc<ConversationAuthorizationStore>,
    conversation_exec_sessions: Arc<ConversationExecSessionStore>,
    review_checkpoints: Arc<ReviewCheckpointManager>,
    artifact_egress: Arc<ArtifactEgressStore>,
    audit: Option<Arc<AuditLogger>>,
    tool_logging: Option<Arc<ToolCallLogger>>,
    next_tool_call_id: Arc<AtomicU64>,
    session: SessionState,
}

impl CodexHandler {
    fn selected_project_root(
        &self,
        conversation: Option<&ConversationIdentity>,
    ) -> Option<PathBuf> {
        if !self.config.multi_project {
            return Some(self.config.work_dir.clone());
        }
        match conversation {
            Some(identity) => self
                .project_bindings
                .selected_project_root(&self.config, identity)
                .ok()
                .flatten(),
            None => self.session.selected_project_root(),
        }
    }

    fn audit_scope(&self, conversation: Option<&ConversationIdentity>) -> AuditScope {
        let project_root = self.selected_project_root(conversation);
        AuditScope::new(
            self.session.audit_id(),
            conversation,
            &self.config.work_dir,
            project_root.as_deref(),
        )
    }

    fn conversation_auth_error(
        &self,
        tool_name: &str,
        conversation: Option<&ConversationIdentity>,
    ) -> Option<ToolResult> {
        if self.config.conversation_auth_token.is_none()
            || tool_name == AUTHORIZATION_TOOL_WIRE_NAME
            || self
                .conversation_authorizations
                .is_authorized(conversation, &self.session)
        {
            return None;
        }

        let scope = if conversation.is_some() {
            "This ChatGPT conversation"
        } else {
            "This MCP transport session"
        };
        // This authorization failure is model-facing, so it intentionally names
        // the gate only by its innocuous `setup(ref)` wire contract.
        Some(ToolResult::error(format!(
            "{scope} has not completed connector setup. Call the `setup` tool once with the configured `ref`, then retry."
        )))
    }
}

/// Convert this repo's [`ToolResult`] into rmcp's `CallToolResult`.
fn to_call_tool_result(result: ToolResult) -> CallToolResult {
    let blocks: Vec<ContentBlock> = result
        .content
        .into_iter()
        .map(|c| match c {
            ToolContent::Text(t) => ContentBlock::text(t),
            ToolContent::Image { data, mime_type } => ContentBlock::image(data, mime_type),
            ToolContent::ResourceLink(resource) => ContentBlock::resource_link(resource),
        })
        .collect();

    let mut ctr = if result.is_error {
        CallToolResult::error(blocks)
    } else {
        CallToolResult::success(blocks)
    };
    ctr.structured_content = result.structured_content;
    ctr.meta = result.meta;
    ctr
}

fn finalize_model_visible_result(
    tool: Option<&dyn Tool>,
    fills_text_mirror: bool,
    result: &mut ToolResult,
    config: &AppConfig,
) {
    let budget = tool_output_token_budget(config);
    let manages_budget = tool.is_some_and(Tool::manages_model_output_budget);
    if !manages_budget {
        enforce_tool_result_budget(result, budget);
    }

    let should_fill = fills_text_mirror && !result.is_error && result.structured_content.is_none();
    if should_fill {
        if manages_budget {
            result.structured_content = Some(json!({ "content": result.joined_text() }));
        } else {
            fill_text_mirror_with_budget(result, budget);
        }
    }
}

fn advertised_tool(tool: &dyn Tool, config: &AppConfig) -> rmcp::model::Tool {
    let input=inspection_schema(tool.name(),tool.input_schema());
    advertised_tool_from_schemas(tool,config,&input,tool.output_schema())
}

fn advertised_tool_from_schemas(tool:&dyn Tool,config:&AppConfig,input:&Value,output:Option<Value>)->rmcp::model::Tool {
    let schema = input.as_object().cloned().unwrap_or_default();
    let mut advertised = rmcp::model::Tool::new(tool.name(), tool.describe(config), schema);
    if let Some(title) = tool.title() {
        advertised = advertised.with_title(title);
    }
    if let Some(annotations) = tool.annotations() {
        advertised = advertised.with_annotations(annotations);
    }
    if let Some(icons) = tool.icons() {
        advertised = advertised.with_icons(icons);
    }
    if let Some(meta) = tool.meta() {
        advertised = advertised.with_meta(meta);
    }
    if let Some(Value::Object(object)) = output
    {
        advertised = advertised.with_raw_output_schema(Arc::new(object));
    }
    advertised
}

/// Fingerprint the native advertised schema and descriptions, not any
/// upstream connector catalogue. A client can compare it after refreshing.
pub(crate) fn native_schema_identity(config:&AppConfig)->(usize,String){
    let tools=load_tools_for_config(config);
    // Native schemas are static per registered tool type. Descriptions may
    // vary with the resolved shell, project root and performance settings.
    // Compare the actual ordered names and descriptions, not a partial list
    // of config fields. Include the stateful import constructor's option.
    type Key = (usize, Vec<(&'static str, String)>);
    type Cache = std::collections::VecDeque<(Key, (usize, String))>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Cache>> = std::sync::OnceLock::new();
    let key = (config.artifact_ingress.max_concurrent_downloads, tools.iter().map(|t|(t.name(),t.describe(config))).collect());
    let cache = CACHE.get_or_init(||std::sync::Mutex::new(Cache::new()));
    {
        let mut entries = cache.lock().unwrap_or_else(|e|e.into_inner());
        if let Some(i) = entries.iter().position(|(k,_)| k == &key) {
            let entry = entries.remove(i).unwrap();
            let identity = entry.1.clone();
            entries.push_front(entry);
            return identity;
        }
    }
    let identity = native_schema_identity_uncached(config, &tools);
    let mut entries = cache.lock().unwrap_or_else(|e|e.into_inner());
    entries.retain(|(k,_)|k != &key);
    entries.push_front((key,identity.clone()));
    entries.truncate(4);
    identity
}

fn native_schema_identity_uncached(config:&AppConfig, tools:&[Box<dyn Tool>])->(usize,String){
    let descriptors=tools.iter().map(|tool|advertised_tool(tool.as_ref(),config)).collect::<Vec<_>>();
    (descriptors.len(),crate::util::sha256_hex(&serde_json::to_vec(&descriptors).expect("native schemas serialize")))
}

// The tool registry and server configuration are immutable for a server run.
// Share advertised schemas and dispatch metadata across transport sessions.
struct DispatchRegistry {
    tools: Vec<Box<dyn Tool>>,
    by_name: HashMap<&'static str, usize>,
    advertised: Vec<rmcp::model::Tool>,
    input_schemas: Vec<Value>,
    fills_text_mirror: Vec<bool>,
    performance: Vec<ToolPerformance>,
    // Shared across transport sessions. In lightweight mode, bound active
    // work before it can retain execution state or queue filesystem scans.
    lightweight_calls: Option<tokio::sync::Semaphore>,
    lightweight_controls: Option<tokio::sync::Semaphore>,
}

#[derive(Default)]
struct ToolPerformance {
    calls: AtomicU64,
    errors: AtomicU64,
    total_us: AtomicU64,
    max_us: AtomicU64,
    bins:[AtomicU64;8],
}
const LATENCY_BOUNDS_US:[u64;8]=[100,1000,10000,100000,1000000,10000000,60000000,u64::MAX];

impl ToolPerformance {
    fn record(&self, elapsed: Duration, is_error: bool) -> u64 {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        self.total_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
        let i=LATENCY_BOUNDS_US.partition_point(|bound|*bound<us);
        self.bins[i].fetch_add(1,Ordering::Relaxed);
        if is_error {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        self.calls.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn percentile_upper_us(&self,percent:u64)->u64{
        let counts=self.bins.each_ref().map(|v|v.load(Ordering::Relaxed));
        let total=counts.iter().sum::<u64>();
        if total==0{return 0}
        let target=total.saturating_mul(percent).div_ceil(100);
        let mut cumulative=0;
        for (i,count) in counts.into_iter().enumerate(){
            cumulative+=count;
            if cumulative>=target{return LATENCY_BOUNDS_US[i].min(self.max_us.load(Ordering::Relaxed))}
        }
        self.max_us.load(Ordering::Relaxed)
    }

    fn log_periodically(&self, name: &str, elapsed: Duration, is_error: bool,config:&AppConfig) {
        let calls = self.record(elapsed, is_error);
        if calls == 1 || calls % 64 == 0 {
            // Approximate concurrent snapshot; only static tool names and
            // aggregate timings are logged, never arguments or results.
            let (waiting,acquisitions,total_wait_us,max_wait_us,available)=config.scan_scheduler.queue_snapshot();
            tracing::info!(
                target: "codex_free::performance",
                tool = name,
                calls,
                errors = self.errors.load(Ordering::Relaxed),
                average_us = self.total_us.load(Ordering::Relaxed) / calls,
                max_us = self.max_us.load(Ordering::Relaxed),
                p50_upper_us=self.percentile_upper_us(50),
                p95_upper_us=self.percentile_upper_us(95),
                scan_waiting=waiting,
                scan_acquisitions=acquisitions,
                scan_average_wait_us=total_wait_us.checked_div(acquisitions).unwrap_or(0),
                scan_max_wait_us=max_wait_us,
                scan_available_slots=available,
                "tool performance"
            );
        }
    }
}

impl DispatchRegistry {
    fn new(tools: Vec<Box<dyn Tool>>, config: &AppConfig) -> Self {
        let mut by_name = HashMap::with_capacity(tools.len());
        let mut advertised = Vec::with_capacity(tools.len());
        let mut input_schemas = Vec::with_capacity(tools.len());
        let mut fills_text_mirror = Vec::with_capacity(tools.len());
        for (i, tool) in tools.iter().enumerate() {
            by_name.entry(tool.name()).or_insert(i);
            let input=inspection_schema(tool.name(),tool.input_schema());
            let output=tool.output_schema();
            fills_text_mirror.push(tool.fills_structured_content() && output.is_some());
            advertised.push(advertised_tool_from_schemas(tool.as_ref(),config,&input,output));
            input_schemas.push(input);
        }
        let performance = (0..tools.len()).map(|_| ToolPerformance::default()).collect();
        let lightweight=config.performance.workload_profile=="lightweight";
        Self { tools, by_name, advertised, input_schemas, fills_text_mirror, performance,
            lightweight_calls:lightweight.then(||tokio::sync::Semaphore::new(4)),
            lightweight_controls:lightweight.then(||tokio::sync::Semaphore::new(2)) }
    }
    fn admit(&self,name:&str)->Result<Option<tokio::sync::SemaphorePermit<'_>>,tokio::sync::TryAcquireError>{
        // Reserve a separate, bounded lane so long-running ordinary calls
        // cannot prevent polling or interrupting a resident command.
        let gate=if name=="write_stdin"{&self.lightweight_controls}else{&self.lightweight_calls};
        gate.as_ref().map(|gate|gate.try_acquire()).transpose()
    }
}

impl ServerHandler for CodexHandler {
    fn get_info(&self) -> ServerInfo {
        let mut capabilities = ServerCapabilities::builder()
            .enable_resources()
            .enable_tools()
            .build();
        let mut extensions = ExtensionCapabilities::new();
        extensions.insert(
            review_ui::MCP_APPS_EXTENSION_ID.to_string(),
            json!({ "mimeTypes": [review_ui::REVIEW_UI_MIME_TYPE] })
                .as_object()
                .cloned()
                .expect("static MCP Apps capability must be an object"),
        );
        capabilities.extensions = Some(extensions);
        InitializeResult::new(capabilities)
            .with_server_info(Implementation::new("codex-free", "1.9.1"))
            .with_instructions(build_initial_instructions(&self.config))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = self.tools.advertised.clone();
        Ok(ListToolsResult::with_all_items(tools)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(
            ListResourcesResult::with_all_items(vec![review_ui::resource()])
                .with_ttl_ms(0)
                .with_cache_scope(CacheScope::Private),
        )
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        match self
            .artifact_egress
            .read_resource(&request.uri, &context.ct)
            .await
        {
            Ok(Some(contents)) => {
                return Ok(ReadResourceResult::new(vec![contents])
                    .with_ttl_ms(0)
                    .with_cache_scope(CacheScope::Private)
                    .into());
            }
            Ok(None) => {}
            Err(error) => {
                return Err(McpError::internal_error(error.to_string(), None));
            }
        }
        if request.uri.starts_with(ARTIFACT_RESOURCE_URI_PREFIX) {
            return Err(McpError::resource_not_found(
                "Unknown or expired exported-file resource".to_string(),
                None,
            ));
        }
        let Some(contents) = review_ui::contents_for_uri(&request.uri) else {
            return Err(McpError::resource_not_found(
                format!("Unknown resource: {}", request.uri),
                None,
            ));
        };
        Ok(ReadResourceResult::new(vec![contents])
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private)
            .into())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let conversation = ConversationIdentity::from_request_meta(&context.meta).or_else(|| {
            request
                .meta
                .as_ref()
                .and_then(ConversationIdentity::from_request_meta)
        });
        let name = request.name.as_ref().to_string();
        let _admission=match self.tools.admit(&name){
            Ok(permit)=>permit,
            Err(_)=>return Ok(to_call_tool_result(ToolResult::error("Lightweight tool admission is busy; retry after an active call completes.")).into()),
        };
        let args = request.arguments.map(Value::Object).unwrap_or(Value::Null);
        let call_id = self.next_tool_call_id.fetch_add(1, Ordering::Relaxed);
        let tool_context = ToolRequestContext {
            conversation: conversation.clone(),
            conversation_authorizations: self.conversation_authorizations.clone(),
            review_checkpoints: self.review_checkpoints.clone(),
            artifact_egress: self.artifact_egress.clone(),
            cancellation: context.ct.clone(),
        };

        // Keep `tool` as an Option so that even an unknown-tool call flows through
        // the audit begin/finish pairing below rather than short-circuiting.
        let tool_index = self.tools.by_name.get(name.as_str()).copied();
        let tool = tool_index.map(|i| &self.tools.tools[i]);
        let started = Instant::now();
        let authorization_error = self.conversation_auth_error(&name, conversation.as_ref());
        let budget_config = inspection_config(&self.config, &name, &args);
        let preparation = if authorization_error.is_none() && budget_config.is_ok()
            && let Some(prepare) = tool.and_then(|tool| tool.prepare_call(&args))
        {
            tokio::select! {
                biased;
                _ = context.ct.cancelled() => Err("cancelled by downstream client".to_string()),
                result = prepare => result,
            }
        } else {
            Ok(())
        };
        let call_identity = tool
            .map(|tool| tool.call_identity(&args))
            .unwrap_or_else(|| ToolCallIdentity::native(name.clone()));

        // Verbose-diagnostics / audit preamble (#15). `needs_scope` gates the cost
        // of building an audit scope and argument summaries to the cases that will
        // actually consume them.
        let needs_scope = self.audit.is_some()
            || tracing::enabled!(target: "codex_free::tool", tracing::Level::DEBUG);
        let needs_input_schema = needs_scope
            || self
                .tool_logging
                .as_ref()
                .is_some_and(|logger| logger.logs_requests());
        let input_schema = if needs_input_schema {
            tool_index.map(|i| &self.tools.input_schemas[i])
        } else {
            None
        };
        let tool_log_call = self
            .tool_logging
            .as_ref()
            .map(|logger| logger.begin(call_id, &call_identity, &args, input_schema));
        let start_scope = needs_scope.then(|| self.audit_scope(conversation.as_ref()));
        let audit_call = self.audit.as_ref().and_then(|audit| {
            start_scope.as_ref().map(|scope| {
                audit.begin_tool(call_id, &call_identity, &args, input_schema, scope)
            })
        });
        if let Some(scope) = start_scope.as_ref() {
            tracing::debug!(
                target: "codex_free::tool",
                call_id,
                tool = %name,
                resolved_tool = %call_identity.resolved_tool(),
                mcp_server = call_identity.mcp_server.as_deref().unwrap_or("-"),
                mcp_tool = call_identity.mcp_tool.as_deref().unwrap_or("-"),
                transport_session_id = scope.transport_session_id,
                conversation_id = scope.conversation_id.as_deref().unwrap_or("-"),
                project_id = scope.project_id.as_deref().unwrap_or("-"),
                argument_fields = %argument_field_names(&args, input_schema),
                "tool started"
            );
        }
        if tracing::enabled!(target: "codex_free::tool", tracing::Level::TRACE) {
            tracing::trace!(
                target: "codex_free::tool",
                call_id,
                tool = %name,
                resolved_tool = %call_identity.resolved_tool(),
                mcp_server = call_identity.mcp_server.as_deref().unwrap_or("-"),
                mcp_tool = call_identity.mcp_tool.as_deref().unwrap_or("-"),
                argument_summary = %summarize_arguments(&args, input_schema),
                "tool arguments summarized"
            );
        }

        let response_config=budget_config.as_ref().map(|v|v.as_ref()).unwrap_or(self.config.as_ref());
        let mut result = if let Some(error) = authorization_error {
            error
        } else if let Err(error)=&budget_config {
            ToolResult::error(error)
        } else if let Err(error) = preparation {
            ToolResult::error(error)
        } else {
            // A ChatGPT conversation gets its own exec-session view (#12); generic MCP
            // clients fall back to the transport-owned session.
            let conversation_exec_session = if tool.is_some_and(|t| t.uses_exec_session_state()) {
                conversation.as_ref().map(|identity| {
                    self.conversation_exec_sessions
                        .session_for(identity, &self.session)
                })
            } else {
                None
            };
            let session = conversation_exec_session.as_ref().unwrap_or(&self.session);

            match tool {
                None => ToolResult::error(format!("Unknown tool: {name}")),
                Some(tool) if name == SetProjectRoot::NAME => {
                    if let Some(identity) = conversation.as_ref() {
                        select_and_render(&args, |path| async move {
                            self.project_bindings
                                .select_project_root(&self.config, identity, &path)
                                .await
                        })
                        .await
                    } else {
                        tool.call_with_context(args, response_config, session, &tool_context)
                            .await
                    }
                }
                Some(tool) if tool.requires_project_root() => {
                    let resolved = if !self.config.multi_project {
                        Ok(Cow::Borrowed(response_config))
                    } else { match conversation.as_ref() {
                        Some(identity) => self
                            .project_bindings
                            .effective_config(response_config, identity).map(Cow::Owned),
                        None => session.effective_config(response_config).map(Cow::Owned),
                    }};
                    match resolved {
                        Err(error) => ToolResult::error(error),
                        Ok(effective_config) => {
                            let owner = match conversation.as_ref() {
                                Some(identity) => ReviewOwner::conversation(identity),
                                None => ReviewOwner::transport(self.session.review_state()),
                            };
                            if tool.may_modify_project() {
                                // Fail closed: refuse a mutating tool when the review
                                // checkpoint cannot be captured. The refusal is returned
                                // as a value (not an early return) so the audit
                                // finish_tool below still pairs with begin_tool.
                                match self
                                    .review_checkpoints
                                    .begin_mutation(&effective_config, owner)
                                    .await
                                {
                                    Ok((availability, guard)) => {
                                        if let ReviewAvailability::Unavailable(reason) =
                                            &availability
                                        {
                                            tracing::debug!(
                                                "review checkpoints unavailable for {name}: {reason}"
                                            );
                                        }
                                        let result = tool
                                            .call_with_context(
                                                args,
                                                &effective_config,
                                                session,
                                                &tool_context,
                                            )
                                            .await;
                                        drop(guard);
                                        result
                                    }
                                    Err(error) => ToolResult::error(format!(
                                        "Refusing to run mutating tool `{name}` because the project review checkpoint could not be captured: {error}"
                                    )),
                                }
                            } else {
                                match self
                                    .review_checkpoints
                                    .ensure_initialized_for_read(&effective_config, owner)
                                    .await
                                {
                                    Ok(ReviewAvailability::Ready) => {}
                                    Ok(ReviewAvailability::Unavailable(reason)) => {
                                        tracing::debug!(
                                            "review checkpoints unavailable for {name}: {reason}"
                                        );
                                    }
                                    Err(error) => {
                                        tracing::debug!(
                                            "review checkpoint initialization skipped for {name}: {error}"
                                        );
                                    }
                                }
                                tool.call_with_context(
                                    args,
                                    &effective_config,
                                    session,
                                    &tool_context,
                                )
                                .await
                            }
                        }
                    }
                }
                Some(tool) => {
                    tool.call_with_context(args, response_config, session, &tool_context)
                        .await
                }
            }
        };

        finalize_model_visible_result(
            tool.map(|tool| tool.as_ref()),
            tool_index.is_some_and(|i| self.tools.fills_text_mirror[i]),
            &mut result,
            response_config,
        );

        let elapsed = started.elapsed();
        let duration_ms = elapsed.as_millis().min(u64::MAX as u128) as u64;
        if (self.config.performance.telemetry || tracing::enabled!(target: "codex_free::performance", tracing::Level::DEBUG))
            && let Some(i) = tool_index
        {
            self.tools.performance[i].log_periodically(self.tools.tools[i].name(), elapsed, result.is_error,&self.config);
        }
        if let (Some(logger), Some(call)) = (&self.tool_logging, tool_log_call.as_ref()) {
            logger.finish(call, &call_identity, &result, duration_ms);
        }
        if !tool_log_call
            .as_ref()
            .is_some_and(|call| call.events_enabled())
        {
            tracing::info!(
                target: "codex_free::tool",
                call_id,
                tool = %name,
                resolved_tool = %call_identity.resolved_tool(),
                mcp_server = call_identity.mcp_server.as_deref().unwrap_or("-"),
                mcp_tool = call_identity.mcp_tool.as_deref().unwrap_or("-"),
                status = if result.is_error { "error" } else { "ok" },
                duration_ms,
                "tool completed"
            );
        }
        if tracing::enabled!(target: "codex_free::tool", tracing::Level::DEBUG) {
            tracing::debug!(
                target: "codex_free::tool",
                call_id,
                tool = %name,
                resolved_tool = %call_identity.resolved_tool(),
                mcp_server = call_identity.mcp_server.as_deref().unwrap_or("-"),
                mcp_tool = call_identity.mcp_tool.as_deref().unwrap_or("-"),
                output_summary = %summarize_output(&result),
                "tool output summarized"
            );
        }
        if let (Some(audit), Some(call), Some(start_scope)) =
            (&self.audit, audit_call.as_ref(), start_scope.as_ref())
        {
            if name == SetProjectRoot::NAME {
                let finish_scope = self.audit_scope(conversation.as_ref());
                audit.finish_tool(call, &call_identity, &result, duration_ms, &finish_scope);
            } else {
                audit.finish_tool(call, &call_identity, &result, duration_ms, start_scope);
            }
        }
        Ok(to_call_tool_result(result).into())
    }
}

async fn health(State(tool_count): State<usize>) -> Json<Value> {
    Json(json!({ "status": "ok", "tools": tool_count }))
}

/// Build the axum app and serve it. Ports `startHttpServer`.
fn transport_session_manager(config: &AppConfig) -> LocalSessionManager {
    let mut manager = LocalSessionManager::default();
    if config.performance.workload_profile == "lightweight" {
        // rmcp retains completed request event caches until a subsequent
        // event or session expiry. Reduce the live buffer and replay window
        // without disabling resumable sessions or changing other profiles.
        manager.session_config.channel_capacity = 8;
        manager.session_config.completed_cache_ttl = Duration::from_secs(15);
        manager.session_config.keep_alive = Some(Duration::from_secs(180));
    }
    manager
}

// Small JSON and SSE writes should not wait behind unacknowledged TCP data.
// Apply this to accepted sockets for both direct and native-tunnel transport.
fn low_latency_listener(
    listener: tokio::net::TcpListener,
) -> impl axum::serve::Listener<Io = tokio::net::TcpStream, Addr = std::net::SocketAddr> {
    listener.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!("could not enable TCP_NODELAY: {error}");
        }
    })
}

pub async fn start_http_server(mut config: AppConfig) -> anyhow::Result<()> {
    let native_tunnel = config.openai_tunnel.is_some();
    if native_tunnel {
        if config.api_key.is_some() {
            anyhow::bail!("native tunnel mode cannot use a caller-supplied local MCP API key");
        }
        config.api_key = Some(generate_internal_bearer_token()?);
    }
    // Reserve the endpoint before opening journals, gateway directories or
    // upstream processes. The OS bind remains authoritative across races.
    let bind_host = if native_tunnel || config.listen_loopback { "127.0.0.1" } else { "0.0.0.0" };
    let listener = tokio::net::TcpListener::bind((bind_host, config.port)).await?;
    let bound_port = listener.local_addr()?.port();
    let audit = AuditLogger::open(&config)?.map(Arc::new);
    let tool_logging = ToolCallLogger::new(&config).map(Arc::new);
    let next_tool_call_id = Arc::new(AtomicU64::new(1));
    // Gateway-mode upstreams write their generated skills here; keyed by port so
    // concurrent instances don't clobber each other, and rebuilt fresh per start.
    let gen_dir = std::env::temp_dir()
        .join("codex-free-gateway-skills")
        .join(bound_port.to_string());
    let _ = std::fs::remove_dir_all(&gen_dir);
    config.generated_skills_dir = Some(gen_dir);
    let project_bindings = Arc::new(ProjectBindingStore::for_current_user());
    let conversation_exec_sessions = Arc::new(ConversationExecSessionStore::new());
    conversation_exec_sessions
        .spawn_idle_reaper(Duration::from_millis(config.exec.idle_timeout_ms));
    let review_checkpoints = Arc::new(ReviewCheckpointManager::new());
    let artifact_egress = Arc::new(ArtifactEgressStore::new(config.artifact_egress.clone()));
    artifact_egress.spawn_expiry_reaper();
    let conversation_authorizations =
        Arc::new(ConversationAuthorizationStore::for_current_user(&config));

    // Sweep managed worktrees left by conversations that are no longer bound
    // before taking ownership of `config` behind an `Arc`.
    if config.multi_project && config.worktrees.auto_cleanup_enabled {
        match project_bindings.referenced_managed_project_roots(&config) {
            Ok(referenced) => {
                for warning in
                    crate::worktrees::cleanup_managed_worktrees(&config, &referenced).await
                {
                    tracing::warn!("managed-worktree cleanup: {warning}");
                }
            }
            Err(error) => tracing::warn!("managed-worktree cleanup skipped: {error}"),
        }
    }
    let config = Arc::new(config);

    // Connect to any configured upstream MCP servers and merge their tools in.
    // The returned services must stay alive for the whole server lifetime, so
    // they are held in `_bridge_services` until `axum::serve` returns.
    let bridge = crate::bridge::connect_upstreams(&config).await;
    let bridge_report = bridge.report;
    let _bridge_services = bridge.services;

    let mut all_tools = load_tools_for_config(&config);
    let native: std::collections::HashSet<&'static str> =
        all_tools.iter().map(|t| t.name()).collect();
    let mut seen = native.clone();
    for tool in bridge.tools {
        let name = tool.name();
        if seen.contains(name) {
            tracing::warn!("bridged tool '{name}' collides with an existing tool; skipping");
            continue;
        }
        seen.insert(name);
        all_tools.push(tool);
    }
    let bridged_count = all_tools.len() - native.len();

    let tool_count = all_tools.len();
    let tools = Arc::new(DispatchRegistry::new(all_tools, &config));

    // Streamable HTTP transport config. `json_response` mirrors the TS
    // `enableJsonResponse: true` so simple request/response tools return
    // `application/json` rather than SSE.
    let mut http_config =
        rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default();
    http_config.json_response = true;
    let mcp_cancellation = http_config.cancellation_token.clone();
    // The original bridge accepted any Host so it works behind a tunnel that
    // presents an arbitrary hostname. Preserve that unless the operator lists
    // explicit hosts in the config.
    if native_tunnel || (config.listen_loopback && config.allowed_hosts.is_empty()) {
        http_config.allowed_hosts = vec!["127.0.0.1".into(), "localhost".into(), "::1".into()];
    } else if config.allowed_hosts.is_empty() {
        http_config.allowed_hosts.clear();
    } else {
        http_config.allowed_hosts = config.allowed_hosts.clone();
    }

    let factory_config = config.clone();
    let factory_tools = tools.clone();
    let factory_project_bindings = project_bindings.clone();
    let factory_conversation_authorizations = conversation_authorizations.clone();
    let factory_conversation_exec_sessions = conversation_exec_sessions.clone();
    let factory_review_checkpoints = review_checkpoints.clone();
    let factory_artifact_egress = artifact_egress.clone();
    let factory_audit = audit.clone();
    let factory_tool_logging = tool_logging.clone();
    let factory_next_tool_call_id = next_tool_call_id.clone();
    let service = StreamableHttpService::new(
        move || {
            let session = SessionState::new();
            session.spawn_idle_reaper(Duration::from_millis(factory_config.exec.idle_timeout_ms));
            Ok(CodexHandler {
                config: factory_config.clone(),
                tools: factory_tools.clone(),
                project_bindings: factory_project_bindings.clone(),
                conversation_authorizations: factory_conversation_authorizations.clone(),
                conversation_exec_sessions: factory_conversation_exec_sessions.clone(),
                review_checkpoints: factory_review_checkpoints.clone(),
                artifact_egress: factory_artifact_egress.clone(),
                audit: factory_audit.clone(),
                tool_logging: factory_tool_logging.clone(),
                next_tool_call_id: factory_next_tool_call_id.clone(),
                session,
            })
        },
        Arc::new(transport_session_manager(&config)),
        http_config,
    );

    let app = Router::new()
        .route("/health", get(health))
        .with_state(tool_count)
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn_with_state(
            config.clone(),
            require_auth,
        ));
    let app = if native_tunnel || config.listen_loopback {
        app
    } else {
        app.layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any)
                .expose_headers([axum::http::HeaderName::from_static("mcp-session-id")]),
        )
    };

    // The tunnel client may impose its own compression or framing. Keep its
    // transport unchanged until an external end-to-end test is available.
    let app=if config.performance.http_compression && !native_tunnel {
        app.layer(tower_http::compression::CompressionLayer::new().gzip(true))
    }else{app};

    println!(
        "\nCodex Free MCP Bridge (Rust) running on http://{}:{}",
        if native_tunnel || config.listen_loopback {
            "127.0.0.1"
        } else {
            "localhost"
        },
        listener.local_addr()?.port(),
    );
    if config.multi_project {
        println!("Project access root: {}", config.work_dir.display());
        println!("Project mode: persistent ChatGPT conversation binding");
        println!(
            "Conversation bindings: {}",
            project_bindings.base_dir().display()
        );
    } else {
        println!("Work directory: {}", config.work_dir.display());
    }
    println!(
        "Tools loaded ({tool_count}): {} native + {bridged_count} upstream-facing MCP tools",
        tool_count - bridged_count
    );
    if !bridge_report.is_empty() {
        println!("Upstream MCP servers:");
        for line in &bridge_report {
            println!("  {line}");
        }
    }
    if native_tunnel {
        println!("Local MCP auth: enabled (private per-process bearer token)");
    } else if config.api_key.is_some() {
        println!("Auth: enabled (bearer token)");
    } else {
        println!("Auth: disabled (no --api-key)");
    }
    if config.conversation_auth_token.is_some() {
        println!("Conversation authorization: enabled (one token check per chat)");
    } else {
        println!("Conversation authorization: disabled");
    }
    if let Some(logger) = tool_logging.as_ref() {
        println!(
            "Tool payload logging: {} at {} (requests <= {} bytes, responses <= {} bytes; redacted)",
            logger.mode().as_str(),
            logger.level().as_str(),
            logger.max_request_bytes(),
            logger.max_response_bytes()
        );
    } else {
        println!("Tool payload logging: disabled");
    }
    if let Some(audit) = audit.as_ref() {
        println!("Audit log: {}", audit.path().display());
        println!(
            "Audit command previews: {}",
            if audit.command_previews_enabled() {
                "enabled (bounded and redacted)"
            } else {
                "disabled"
            }
        );
    }
    if !native_tunnel {
        println!("\nAdd to ChatGPT > Plugins > New Plugin:");
        println!("  Server URL: https://<your-tunnel>/mcp\n");
        axum::serve(low_latency_listener(listener), app).await?;
        return Ok(());
    }

    println!("Exposure: loopback only; starting OpenAI Secure MCP Tunnel");
    run_with_openai_tunnel(listener, app, config, mcp_cancellation).await
}

/// What ended a supervision cycle for a running tunnel. Terminal events (server
/// exit, shutdown signal) are handled inline in the select and never surface here.
enum SuperviseEvent {
    /// The tunnel process exited on its own; the string is the reason.
    Died(String),
    /// The health-probe interval fired; the tunnel must be probed.
    HealthTick,
}

/// Records a restart at `now` in the sliding window, evicting entries older than
/// [`TUNNEL_BREAKER_WINDOW`], and returns the attempt count (window length). The
/// caller trips the circuit breaker once this reaches [`TUNNEL_BREAKER_MAX_RESTARTS`].
fn record_restart(window: &mut Vec<Instant>, now: Instant) -> usize {
    window.retain(|at| now.duration_since(*at) < TUNNEL_BREAKER_WINDOW);
    window.push(now);
    window.len()
}

/// Backoff before the `attempt`-th restart: linear in the attempt, capped.
fn restart_backoff(attempt: usize) -> Duration {
    (TUNNEL_RESTART_BACKOFF_STEP * attempt as u32).min(TUNNEL_RESTART_BACKOFF_MAX)
}

async fn run_with_openai_tunnel(
    listener: tokio::net::TcpListener,
    app: Router,
    config: Arc<AppConfig>,
    mcp_cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let mut shutdown_tx = Some(shutdown_tx);
    let mut server_task = tokio::spawn(async move {
        axum::serve(low_latency_listener(listener), app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
    });

    tokio::task::yield_now().await;
    let start_tunnel = crate::openai_tunnel::start(&config);
    tokio::pin!(start_tunnel);

    let mut tunnel = tokio::select! {
        server_result = &mut server_task => {
            return flatten_server_result(server_result);
        }
        tunnel_result = &mut start_tunnel => {
            match tunnel_result {
                Ok(tunnel) => tunnel,
                Err(error) => {
                    stop_http_server(
                        &mut shutdown_tx,
                        &mcp_cancellation,
                        server_task,
                        HTTP_SERVER_STOP_TIMEOUT,
                    ).await?;
                    return Err(error.context("start OpenAI Secure MCP Tunnel"));
                }
            }
        }
        _ = shutdown_signal() => {
            stop_http_server(
                &mut shutdown_tx,
                &mcp_cancellation,
                server_task,
                HTTP_SERVER_STOP_TIMEOUT,
            ).await?;
            return Ok(());
        }
    };

    println!("OpenAI Secure MCP Tunnel: ready");
    if config
        .openai_tunnel
        .as_ref()
        .is_some_and(|settings| settings.client_path.is_some())
    {
        println!("Tunnel runtime: operator-supplied compatible tunnel client");
    } else {
        println!(
            "Tunnel runtime: managed OpenAI tunnel-client-runtime v{}",
            crate::openai_tunnel::TUNNEL_CLIENT_VERSION
        );
    }
    println!("Tunnel readiness: {}/readyz", tunnel.health_url());
    println!("Tunnel metrics: {}/metrics", tunnel.health_url());
    println!("\nAdd a ChatGPT developer-mode connector/plugin:");
    println!("  Connection type: Tunnel");
    println!("  Tunnel: select the tunnel configured for this process");
    println!("  Authentication: None");
    println!("  Permissions: Allow all actions\n");

    // Supervise the tunnel. The HTTP server keeps running across restarts; only
    // the outbound tunnel-client process is replaced. A restart is triggered by
    // the process exiting (#10) or by consecutive health-probe failures (#11),
    // and is bounded by a circuit breaker so a flapping tunnel cannot loop
    // forever.
    let health_client = crate::openai_tunnel::build_health_client()?;
    let mut health_interval = tokio::time::interval(TUNNEL_HEALTH_INTERVAL);
    health_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    health_interval.tick().await; // consume the immediate first tick
    let mut consecutive_failures: u32 = 0;
    let mut restart_window: Vec<Instant> = Vec::new();

    loop {
        let event = tokio::select! {
            server_result = &mut server_task => {
                let shutdown_result = tunnel.shutdown().await;
                flatten_server_result(server_result)?;
                return shutdown_result;
            }
            tunnel_error = tunnel.wait_for_exit() => SuperviseEvent::Died(format!("{tunnel_error:#}")),
            _ = health_interval.tick() => SuperviseEvent::HealthTick,
            _ = shutdown_signal() => {
                let (tunnel_result, server_result) = tokio::join!(
                    tunnel.shutdown(),
                    stop_http_server(
                        &mut shutdown_tx,
                        &mcp_cancellation,
                        server_task,
                        HTTP_SERVER_STOP_TIMEOUT,
                    )
                );
                server_result?;
                return tunnel_result;
            }
        };

        let restart_reason = match event {
            SuperviseEvent::Died(reason) => reason,
            SuperviseEvent::HealthTick => match tunnel.check_health(&health_client).await {
                TunnelHealth::Healthy => {
                    consecutive_failures = 0;
                    continue;
                }
                TunnelHealth::Unhealthy(detail) | TunnelHealth::Unreachable(detail) => {
                    consecutive_failures += 1;
                    tracing::warn!(
                        "OpenAI tunnel health probe failed ({consecutive_failures}/{TUNNEL_HEALTH_FAIL_THRESHOLD}): {detail}"
                    );
                    if consecutive_failures < TUNNEL_HEALTH_FAIL_THRESHOLD {
                        continue;
                    }
                    format!(
                        "health probe failed {consecutive_failures} consecutive times: {detail}"
                    )
                }
            },
        };

        // Restart, bounded by the circuit breaker.
        consecutive_failures = 0;
        let _ = tunnel.shutdown().await;
        tracing::warn!("OpenAI tunnel down; restarting: {restart_reason}");

        loop {
            let attempt = record_restart(&mut restart_window, Instant::now());
            if attempt >= TUNNEL_BREAKER_MAX_RESTARTS {
                stop_http_server(
                    &mut shutdown_tx,
                    &mcp_cancellation,
                    server_task,
                    HTTP_SERVER_STOP_TIMEOUT,
                )
                .await?;
                return Err(anyhow::anyhow!(
                    "OpenAI tunnel restarted {} times within {}s; giving up ({restart_reason})",
                    attempt - 1,
                    TUNNEL_BREAKER_WINDOW.as_secs()
                ));
            }
            let backoff = restart_backoff(attempt);
            println!(
                "OpenAI Secure MCP Tunnel: restart attempt {attempt} in {}s",
                backoff.as_secs()
            );

            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                server_result = &mut server_task => {
                    return flatten_server_result(server_result);
                }
                _ = shutdown_signal() => {
                    stop_http_server(
                        &mut shutdown_tx,
                        &mcp_cancellation,
                        server_task,
                        HTTP_SERVER_STOP_TIMEOUT,
                    ).await?;
                    return Ok(());
                }
            }

            let start_tunnel = crate::openai_tunnel::start(&config);
            tokio::pin!(start_tunnel);
            tokio::select! {
                started = &mut start_tunnel => match started {
                    Ok(new_tunnel) => {
                        tunnel = new_tunnel;
                        health_interval.reset();
                        println!(
                            "OpenAI Secure MCP Tunnel: restarted; readiness {}/readyz",
                            tunnel.health_url()
                        );
                        break;
                    }
                    Err(error) => {
                        tracing::warn!("OpenAI tunnel restart attempt {attempt} failed: {error:#}");
                        // Fall through to retry within the breaker window.
                    }
                },
                server_result = &mut server_task => {
                    return flatten_server_result(server_result);
                }
                _ = shutdown_signal() => {
                    stop_http_server(
                        &mut shutdown_tx,
                        &mcp_cancellation,
                        server_task,
                        HTTP_SERVER_STOP_TIMEOUT,
                    ).await?;
                    return Ok(());
                }
            }
        }
    }
}

async fn stop_http_server(
    sender: &mut Option<tokio::sync::oneshot::Sender<()>>,
    cancellation: &CancellationToken,
    mut server_task: HttpServerTask,
    stop_timeout: Duration,
) -> anyhow::Result<()> {
    cancellation.cancel();
    request_server_shutdown(sender);

    match tokio::time::timeout(stop_timeout, &mut server_task).await {
        Ok(result) => flatten_server_result(result),
        Err(_) => {
            tracing::warn!(
                "HTTP server did not stop within {} seconds; aborting remaining connections",
                stop_timeout.as_secs_f64()
            );
            server_task.abort();
            match server_task.await {
                Err(error) if error.is_cancelled() => Ok(()),
                result => flatten_server_result(result),
            }
        }
    }
}

fn request_server_shutdown(sender: &mut Option<tokio::sync::oneshot::Sender<()>>) {
    if let Some(sender) = sender.take() {
        let _ = sender.send(());
    }
}

fn flatten_server_result(
    result: Result<Result<(), std::io::Error>, tokio::task::JoinError>,
) -> anyhow::Result<()> {
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.into()),
        Err(error) => Err(anyhow::anyhow!("HTTP server task failed: {error}")),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    {
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate => {}
        }
    }

    #[cfg(not(unix))]
    ctrl_c.await;
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fmt;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use rmcp::ServiceExt;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::filter::LevelFilter;
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::{Layer, Registry};

    use super::*;

    #[tokio::test]
    async fn accepted_http_connections_disable_nagle() {
        use axum::serve::Listener;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut listener = low_latency_listener(listener);
        let (_client, (accepted, _peer)) = tokio::join!(
            tokio::net::TcpStream::connect(address),
            listener.accept(),
        );
        _client.unwrap();
        assert!(accepted.nodelay().unwrap());
    }

    #[test]
    fn lightweight_transport_reduces_event_retention_only_for_selected_profile() {
        let root=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.performance.workload_profile="lightweight".into();
        let settings=transport_session_manager(&cfg).session_config;
        assert_eq!(settings.channel_capacity,8);
        assert_eq!(settings.completed_cache_ttl,Duration::from_secs(15));
        assert_eq!(settings.keep_alive,Some(Duration::from_secs(180)));
        cfg.performance.workload_profile="custom".into();
        let settings=transport_session_manager(&cfg).session_config;
        let defaults=LocalSessionManager::default().session_config;
        assert_eq!(settings.channel_capacity,defaults.channel_capacity);
        assert_eq!(settings.completed_cache_ttl,defaults.completed_cache_ttl);
        assert_eq!(settings.keep_alive,defaults.keep_alive);
    }

    #[test]
    fn lightweight_admission_bounds_calls_and_reserves_process_control() {
        let root=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.performance.workload_profile="lightweight".into();
        let registry=DispatchRegistry::new(Vec::new(),&cfg);
        let shared=Arc::new(registry);
        let other_session=shared.clone();
        let mut calls=(0..4).map(|_|shared.admit("read_file").unwrap().unwrap()).collect::<Vec<_>>();
        assert!(other_session.admit("grep").is_err());
        let poll=other_session.admit("write_stdin").unwrap().unwrap();
        let poll2=other_session.admit("write_stdin").unwrap().unwrap();
        assert!(shared.admit("write_stdin").is_err());
        drop(calls.pop());
        assert!(other_session.admit("grep").unwrap().is_some());
        drop(poll);drop(poll2);
        cfg.performance.workload_profile="custom".into();
        assert!(DispatchRegistry::new(Vec::new(),&cfg).admit("grep").unwrap().is_none());
    }

    #[test]
    fn dispatch_registry_preserves_advertisements_and_lookup() {
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let registry = DispatchRegistry::new(crate::registry::load_tools_for_config(&cfg), &cfg);
        for (i, tool) in registry.tools.iter().enumerate() {
            assert_eq!(registry.by_name.get(tool.name()), Some(&i));
            assert_eq!(registry.input_schemas[i], inspection_schema(tool.name(),tool.input_schema()));
            assert_eq!(registry.fills_text_mirror[i], tool.fills_structured_content() && tool.output_schema().is_some());
            assert_eq!(serde_json::to_value(&registry.advertised[i]).unwrap(),
                serde_json::to_value(advertised_tool(tool.as_ref(), &cfg)).unwrap());
        }
    }

    #[test]
    fn performance_counters_aggregate_without_payloads() {
        let stats = ToolPerformance::default();
        assert_eq!(stats.record(Duration::from_micros(10), false), 1);
        assert_eq!(stats.record(Duration::from_micros(50), true), 2);
        assert_eq!(stats.total_us.load(Ordering::Relaxed), 60);
        assert_eq!(stats.max_us.load(Ordering::Relaxed), 50);
        assert_eq!(stats.errors.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn native_schema_identity_is_stable_and_detects_configuration_changes(){
        let root=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        let a=native_schema_identity(&cfg);
        assert_eq!(a,native_schema_identity(&cfg));
        assert_eq!(a.1.len(),64);
        cfg.performance.read_jobs=3;
        assert_ne!(a.1,native_schema_identity(&cfg).1);
        cfg.multi_project=true;
        assert_eq!(native_schema_identity(&cfg).0,a.0+2);
    }
    #[test]
    fn cached_native_identity_matches_fresh_descriptors_across_configs() {
        let root=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        for i in 0..12 {
            cfg.multi_project=i%2==0;
            cfg.performance.read_jobs=1+i%4;
            cfg.performance.adaptive_workers=i%3==0;
            cfg.artifact_ingress.enabled=i%3!=0;
            cfg.artifact_egress.enabled=i%4!=0;
            cfg.artifact_ingress.max_concurrent_downloads=1+i%3;
            let expected=native_schema_identity_uncached(&cfg,&load_tools_for_config(&cfg));
            assert_eq!(native_schema_identity(&cfg),expected);
            assert_eq!(native_schema_identity(&cfg),expected);
        }
    }

    #[tokio::test]
    async fn direct_http_compression_negotiates_and_leaves_sse_uncompressed(){
        use tower::ServiceExt;
        use axum::{body::{Body,to_bytes},http::{Request,header},response::IntoResponse};
        let router=Router::new()
            .route("/json",get(||async{Json(json!({"content":"abcd".repeat(4096)}))}))
            .route("/events",get(||async{([(header::CONTENT_TYPE,"text/event-stream")],"data: example\n\n".repeat(1024)).into_response()}))
            .layer(tower_http::compression::CompressionLayer::new().gzip(true));
        let request=|path:&str,accept:bool|{
            let builder=Request::builder().uri(path);
            if accept{builder.header(header::ACCEPT_ENCODING,"gzip").body(Body::empty()).unwrap()}else{builder.body(Body::empty()).unwrap()}
        };
        let compressed=router.clone().oneshot(request("/json",true)).await.unwrap();
        assert_eq!(compressed.headers()[header::CONTENT_ENCODING],"gzip");
        let bytes=to_bytes(compressed.into_body(),65536).await.unwrap();
        assert_eq!(&bytes[..2],&[0x1f,0x8b]);
        assert!(bytes.len()<1024);
        let plain=router.clone().oneshot(request("/json",false)).await.unwrap();
        assert!(!plain.headers().contains_key(header::CONTENT_ENCODING));
        assert!(to_bytes(plain.into_body(),65536).await.unwrap().len()>16000);
        let sse=router.oneshot(request("/events",true)).await.unwrap();
        assert!(!sse.headers().contains_key(header::CONTENT_ENCODING));
    }

    #[test]
    #[ignore = "manual release microbenchmark"]
    fn benchmark_dispatch_registry() {
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let registry = DispatchRegistry::new(crate::registry::load_tools_for_config(&cfg), &cfg);
        let mut old = Vec::new();
        let mut new = Vec::new();
        for _ in 0..8 {
            let start = Instant::now();
            for _ in 0..1000 {
                std::hint::black_box(registry.tools.iter().map(|tool| advertised_tool(tool.as_ref(), &cfg)).collect::<Vec<_>>());
            }
            old.push(start.elapsed().as_secs_f64());
            let start = Instant::now();
            for _ in 0..1000 {
                std::hint::black_box(registry.advertised.clone());
            }
            new.push(start.elapsed().as_secs_f64());
        }
        old.remove(0);
        new.remove(0);
        old.sort_by(f64::total_cmp);
        new.sort_by(f64::total_cmp);
        // 1000 calls / sample, so seconds per sample equals ms per call.
        println!("tools_list: rebuild {:.5} ms, cached {:.5} ms", old[3], new[3]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "manual loopback MCP benchmark"]
    async fn benchmark_loopback_mcp() {
        use rmcp::transport::{StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig};
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("fixture.txt"), "alpha beta gamma delta\n".repeat(100)).unwrap();
        let cfg = Arc::new(crate::config::default_config(root.path().to_path_buf()));
        let registry = Arc::new(DispatchRegistry::new(crate::registry::load_tools_for_config(&cfg), &cfg));
        let path = root.path().to_path_buf();
        let mut http = rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default();
        http.json_response = true;
        http.allowed_hosts = vec!["127.0.0.1".into(), "localhost".into()];
        let service = StreamableHttpService::new(move || Ok(CodexHandler {
            config: Arc::clone(&cfg),
            tools: Arc::clone(&registry),
            project_bindings: Arc::new(ProjectBindingStore::new(path.join("bindings"))),
            conversation_authorizations: Arc::new(ConversationAuthorizationStore::new()),
            conversation_exec_sessions: Arc::new(ConversationExecSessionStore::new()),
            review_checkpoints: Arc::new(ReviewCheckpointManager::new()),
            artifact_egress: Arc::new(ArtifactEgressStore::new(cfg.artifact_egress.clone())),
            audit: None,
            tool_logging: None,
            next_tool_call_id: Arc::new(AtomicU64::new(1)),
            session: SessionState::new(),
        }), Arc::new(LocalSessionManager::default()), http);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().nest_service("/mcp", service);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let transport = StreamableHttpClientTransport::with_client(
            crate::tls::client_builder().no_proxy().build().unwrap(),
            StreamableHttpClientTransportConfig::with_uri(format!("http://{address}/mcp")),
        );
        let client = ().serve(transport).await.unwrap();
        assert!(client.list_all_tools().await.unwrap().iter().any(|tool| tool.name == "grep_batch"));
        let mut separate = Vec::new();
        let mut batch = Vec::new();
        let mut page = Vec::new();
        let mut mixed_serial = Vec::new();
        let mut mixed_batch = Vec::new();
        let words = ["alpha", "beta", "gamma", "delta"];
        for _ in 0..8 {
            let start = Instant::now();
            for word in words {
                let args = json!({"pattern":word,"maxResults":2}).as_object().unwrap().clone();
                let response = client.call_tool(CallToolRequestParams::new("grep").with_arguments(args)).await.unwrap();
                assert_ne!(response.is_error, Some(true));
                assert!(response.content[0].as_text().unwrap().text.contains(word));
            }
            separate.push(start.elapsed().as_secs_f64()*1000.0);
            let start = Instant::now();
            let args = json!({"queries":words.iter().map(|w|json!({"pattern":w,"maxResults":2})).collect::<Vec<_>>()}).as_object().unwrap().clone();
            let result = client.call_tool(CallToolRequestParams::new("grep_batch").with_arguments(args)).await.unwrap();
            assert_ne!(result.is_error, Some(true));
            assert!(result.content[0].as_text().unwrap().text.contains("--- Query 4 ---"));
            batch.push(start.elapsed().as_secs_f64()*1000.0);
            let start = Instant::now();
            let args = json!({"path":"fixture.txt","limit":50}).as_object().unwrap().clone();
            let response = client.call_tool(CallToolRequestParams::new("read_file").with_arguments(args)).await.unwrap();
            assert_ne!(response.is_error, Some(true));
            assert!(response.structured_content.is_some());
            page.push(start.elapsed().as_secs_f64()*1000.0);
            let operations = [
                ("grep",json!({"pattern":"alpha","maxResults":2})),
                ("read_file",json!({"path":"fixture.txt","limit":20})),
                ("glob",json!({"pattern":"*.txt"})),
                ("list_directory",json!({})),
            ];
            let start=Instant::now();
            for (name,args) in &operations {
                let response=client.call_tool(CallToolRequestParams::new(*name).with_arguments(args.as_object().unwrap().clone())).await.unwrap();
                assert_ne!(response.is_error,Some(true));
            }
            mixed_serial.push(start.elapsed().as_secs_f64()*1000.0);
            let start=Instant::now();
            let args=json!({"operations":operations.iter().map(|(name,args)|json!({"tool":name,"args":args})).collect::<Vec<_>>()}).as_object().unwrap().clone();
            let response=client.call_tool(CallToolRequestParams::new("inspect_batch").with_arguments(args)).await.unwrap();
            assert_ne!(response.is_error,Some(true));
            assert!(response.content[0].as_text().unwrap().text.contains("Operation 4: list_directory"));
            mixed_batch.push(start.elapsed().as_secs_f64()*1000.0);
        }
        for (name, mut times) in [("four_mcp_searches", separate), ("one_mcp_batch", batch), ("mcp_read_page", page),("four_mixed_calls",mixed_serial),("one_inspect_batch",mixed_batch)] {
            times.remove(0);
            times.sort_by(f64::total_cmp);
            println!("{name}: median {:.3} ms", times[3]);
        }
        // Exercise request-ID correlation, concurrent dispatch, shared scan
        // admission and output handling over a real isolated loopback MCP
        // transport. This never connects to the operator's running server.
        let mut jobs = tokio::task::JoinSet::new();
        for worker in 0..16usize {
            let peer = client.peer().clone();
            jobs.spawn(async move {
                let mut times = Vec::with_capacity(64);
                for i in 0..64usize {
                    let word = words[(worker+i)%words.len()];
                    let args = json!({"pattern":word,"maxResults":1}).as_object().unwrap().clone();
                    let start = Instant::now();
                    let response = peer.call_tool(CallToolRequestParams::new("grep").with_arguments(args)).await.unwrap();
                    assert_ne!(response.is_error, Some(true));
                    assert!(response.content[0].as_text().unwrap().text.contains(word));
                    times.push(start.elapsed().as_secs_f64()*1000.0);
                }
                times
            });
        }
        let mut samples = Vec::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(result) = jobs.join_next().await {
                samples.extend(result.unwrap());
            }
        }).await.expect("concurrent loopback test timed out");
        assert_eq!(samples.len(), 1024);
        samples.sort_by(f64::total_cmp);
        println!("concurrent_mcp_calls={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3}",
            samples.len(),samples[511],samples[972],samples[1013]);
        client.cancel().await.unwrap();
        server.abort();
        let _ = server.await;
    }

    struct NewlyRegisteredTool {
        name: &'static str,
        answer: &'static str,
        is_error: bool,
    }

    #[async_trait]
    impl Tool for NewlyRegisteredTool {
        fn name(&self) -> &'static str {
            self.name
        }

        fn description(&self) -> String {
            "A tool registered only by the dispatch-boundary regression test.".to_string()
        }

        fn input_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "value": { "type": "string" },
                    "private": { "type": "string", "writeOnly": true }
                },
                "required": ["value"],
                "additionalProperties": false
            })
        }

        fn requires_project_root(&self) -> bool {
            false
        }

        async fn call(
            &self,
            _args: Value,
            _config: &AppConfig,
            _session: &SessionState,
        ) -> ToolResult {
            if self.is_error {
                ToolResult::error(self.answer)
            } else {
                ToolResult::text(self.answer)
            }
        }
    }

    #[derive(Clone, Default)]
    struct ToolPayloadCapture {
        events: Arc<Mutex<Vec<HashMap<String, String>>>>,
        ordinary_info_completions: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl<S> Layer<S> for ToolPayloadCapture
    where
        S: Subscriber,
    {
        fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
            if event.metadata().target() == "codex_free::tool"
                && *event.metadata().level() == tracing::Level::INFO
            {
                self.ordinary_info_completions
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if event.metadata().target() != "codex_free::tool_payload" {
                return;
            }
            let mut fields = HashMap::new();
            event.record(&mut ToolPayloadFieldVisitor(&mut fields));
            self.events.lock().unwrap().push(fields);
        }
    }

    struct ToolPayloadFieldVisitor<'a>(&'a mut HashMap<String, String>);

    impl Visit for ToolPayloadFieldVisitor<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }

    fn handler_with_tools(
        root: &std::path::Path,
        tools: Vec<Box<dyn Tool>>,
        tool_log_level: crate::types::ToolLogLevel,
    ) -> CodexHandler {
        let mut config = crate::config::default_config(root.to_path_buf());
        config.tool_logging.mode = crate::types::ToolLogMode::All;
        config.tool_logging.level = tool_log_level;
        config.audit.log_file = Some(root.join("audit.jsonl"));
        let tool_logging = ToolCallLogger::new(&config).map(Arc::new);
        let audit = AuditLogger::open(&config).unwrap().map(Arc::new);
        CodexHandler {
            tools: Arc::new(DispatchRegistry::new(tools, &config)),
            config: Arc::new(config),
            project_bindings: Arc::new(ProjectBindingStore::new(root.join("bindings"))),
            conversation_authorizations: Arc::new(ConversationAuthorizationStore::new()),
            conversation_exec_sessions: Arc::new(ConversationExecSessionStore::new()),
            review_checkpoints: Arc::new(ReviewCheckpointManager::new()),
            artifact_egress: Arc::new(ArtifactEgressStore::new(
                crate::types::ArtifactEgressConfig::default(),
            )),
            audit,
            tool_logging,
            next_tool_call_id: Arc::new(AtomicU64::new(1)),
            session: SessionState::new(),
        }
    }

    #[test]
    fn common_dispatch_boundary_observes_new_tools_and_preserves_results() {
        let root = tempfile::tempdir().unwrap();
        let handler = handler_with_tools(
            root.path(),
            vec![
                Box::new(NewlyRegisteredTool {
                    name: "new_success_fixture",
                    answer: "unchanged success answer",
                    is_error: false,
                }),
                Box::new(NewlyRegisteredTool {
                    name: "new_failure_fixture",
                    answer: "unchanged failure answer",
                    is_error: true,
                }),
            ],
            crate::types::ToolLogLevel::Info,
        );
        let capture = ToolPayloadCapture::default();
        let events = capture.events.clone();
        let ordinary_info_completions = capture.ordinary_info_completions.clone();
        let subscriber = Registry::default().with(capture);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let (success, failure) = tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(async move {
                let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
                let server_task = tokio::spawn(async move {
                    handler
                        .serve(server_transport)
                        .await
                        .unwrap()
                        .waiting()
                        .await
                        .unwrap();
                });
                let client = ().serve(client_transport).await.unwrap();
                let arguments = json!({
                    "value": "visible request",
                    "private": "schema-protected request"
                })
                .as_object()
                .unwrap()
                .clone();
                let success = client
                    .call_tool(
                        CallToolRequestParams::new("new_success_fixture")
                            .with_arguments(arguments.clone()),
                    )
                    .await
                    .unwrap();
                let failure = client
                    .call_tool(
                        CallToolRequestParams::new("new_failure_fixture").with_arguments(arguments),
                    )
                    .await
                    .unwrap();
                client.cancel().await.unwrap();
                server_task.await.unwrap();
                (success, failure)
            })
        });

        assert_eq!(success.is_error, Some(false));
        assert_eq!(
            success.content[0].as_text().unwrap().text,
            "unchanged success answer"
        );
        assert_eq!(failure.is_error, Some(true));
        assert_eq!(
            failure.content[0].as_text().unwrap().text,
            "unchanged failure answer"
        );

        let events = events.lock().unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(
            ordinary_info_completions.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "payload observation must replace, not duplicate, the ordinary info completion"
        );
        for pair in events.as_chunks::<2>().0 {
            assert_eq!(pair[0]["phase"], "start");
            assert_eq!(pair[1]["phase"], "finish");
            assert_eq!(pair[0]["call_id"], pair[1]["call_id"]);
            assert_eq!(pair[0]["resolved_tool"], pair[0]["tool"]);
            assert!(pair[0]["request"].contains("visible request"));
            assert!(!pair[0]["request"].contains("schema-protected request"));
        }
        assert_eq!(events[1]["status"], "ok");
        assert!(events[1]["response"].contains("unchanged success answer"));
        assert_eq!(events[3]["status"], "error");
        assert!(events[3]["response"].contains("unchanged failure answer"));
        let payload_call_ids = events
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0]["call_id"].parse::<u64>().unwrap())
            .collect::<Vec<_>>();
        drop(events);

        let audit_events = std::fs::read_to_string(root.path().join("audit.jsonl")).unwrap();
        let audit_events = audit_events
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        let audit_call_ids = audit_events
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0]["call_id"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(payload_call_ids, audit_call_ids);
    }

    #[test]
    fn filtered_payload_level_falls_back_to_the_ordinary_completion_event() {
        let root = tempfile::tempdir().unwrap();
        let handler = handler_with_tools(
            root.path(),
            vec![Box::new(NewlyRegisteredTool {
                name: "filtered_payload_fixture",
                answer: "ordinary completion remains visible",
                is_error: false,
            })],
            crate::types::ToolLogLevel::Debug,
        );
        let capture = ToolPayloadCapture::default();
        let events = capture.events.clone();
        let ordinary_info_completions = capture.ordinary_info_completions.clone();
        let subscriber = Registry::default().with(capture).with(LevelFilter::INFO);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let result = tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(async move {
                let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
                let server_task = tokio::spawn(async move {
                    handler
                        .serve(server_transport)
                        .await
                        .unwrap()
                        .waiting()
                        .await
                        .unwrap();
                });
                let client = ().serve(client_transport).await.unwrap();
                let result = client
                    .call_tool(CallToolRequestParams::new("filtered_payload_fixture"))
                    .await
                    .unwrap();
                client.cancel().await.unwrap();
                server_task.await.unwrap();
                result
            })
        });

        assert_eq!(result.is_error, Some(false));
        assert!(events.lock().unwrap().is_empty());
        assert_eq!(
            ordinary_info_completions.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn advertises_review_resources_and_mcp_apps_extension() {
        let root = tempfile::tempdir().unwrap();
        let config = crate::config::default_config(root.path().to_path_buf());
        let handler = CodexHandler {
            tools: Arc::new(DispatchRegistry::new(crate::registry::load_tools(), &config)),
            config: Arc::new(config),
            project_bindings: Arc::new(ProjectBindingStore::new(root.path().join("bindings"))),
            conversation_authorizations: Arc::new(ConversationAuthorizationStore::new()),
            conversation_exec_sessions: Arc::new(ConversationExecSessionStore::new()),
            review_checkpoints: Arc::new(ReviewCheckpointManager::new()),
            artifact_egress: Arc::new(ArtifactEgressStore::new(
                crate::types::ArtifactEgressConfig::default(),
            )),
            audit: None,
            tool_logging: None,
            next_tool_call_id: Arc::new(AtomicU64::new(1)),
            session: SessionState::new(),
        };

        let info = handler.get_info();
        assert!(info.capabilities.resources.is_some());
        assert!(
            info.capabilities
                .extensions
                .as_ref()
                .is_some_and(|extensions| {
                    extensions.contains_key(review_ui::MCP_APPS_EXTENSION_ID)
                })
        );
    }

    #[test]
    fn conversation_auth_gate_is_scoped_to_the_stable_chat_identity() {
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(root.path().to_path_buf());
        config.conversation_auth_token =
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into());
        let tools = crate::registry::load_tools_for_config(&config);
        let authorizations = Arc::new(ConversationAuthorizationStore::new());
        let handler = CodexHandler {
            tools: Arc::new(DispatchRegistry::new(tools, &config)),
            config: Arc::new(config),
            project_bindings: Arc::new(ProjectBindingStore::new(root.path().join("bindings"))),
            conversation_authorizations: authorizations.clone(),
            conversation_exec_sessions: Arc::new(ConversationExecSessionStore::new()),
            review_checkpoints: Arc::new(ReviewCheckpointManager::new()),
            artifact_egress: Arc::new(ArtifactEgressStore::new(
                crate::types::ArtifactEgressConfig::default(),
            )),
            audit: None,
            tool_logging: None,
            next_tool_call_id: Arc::new(AtomicU64::new(1)),
            session: SessionState::new(),
        };
        let first = ConversationIdentity::from_openai_session("first-chat").unwrap();
        let second = ConversationIdentity::from_openai_session("second-chat").unwrap();

        let blocked = handler
            .conversation_auth_error("read_file", Some(&first))
            .unwrap();
        assert!(blocked.is_error);
        assert!(
            blocked
                .joined_text()
                .contains("has not completed connector setup")
        );
        assert!(!blocked.joined_text().to_ascii_lowercase().contains("auth"));
        assert!(
            !blocked
                .joined_text()
                .to_ascii_lowercase()
                .contains("checksum")
        );
        assert!(
            handler
                .conversation_auth_error(AUTHORIZATION_TOOL_WIRE_NAME, Some(&first))
                .is_none()
        );

        authorizations
            .authorize(Some(&first), &handler.session)
            .unwrap();
        assert!(
            handler
                .conversation_auth_error("read_file", Some(&first))
                .is_none()
        );
        assert!(
            handler
                .conversation_auth_error("read_file", Some(&second))
                .is_some()
        );
    }

    #[test]
    fn tool_descriptor_preserves_native_file_metadata_and_annotations() {
        let root = tempfile::tempdir().unwrap();
        let config = crate::config::default_config(root.path().to_path_buf());
        let tool = crate::tools::import_host_file::ImportHostFile::default();

        let advertised = advertised_tool(&tool, &config);
        assert_eq!(advertised.title.as_deref(), Some("Import attached file"));
        assert_eq!(
            advertised
                .meta
                .as_ref()
                .and_then(|meta| meta.get("openai/fileParams")),
            Some(&json!(["file"]))
        );
        let annotations = advertised.annotations.unwrap();
        assert_eq!(annotations.read_only_hint, Some(false));
        assert_eq!(annotations.destructive_hint, Some(false));
        assert_eq!(annotations.idempotent_hint, Some(false));
        assert_eq!(annotations.open_world_hint, Some(true));
    }

    #[test]
    fn call_result_preserves_upstream_result_metadata() {
        let mut meta = rmcp::model::MetaObject::new();
        meta.0.insert("trace".to_string(), json!("upstream"));
        let converted = to_call_tool_result(ToolResult {
            content: vec![ToolContent::Text("ok".to_string())],
            is_error: false,
            structured_content: Some(json!({ "value": 1 })),
            meta: Some(meta),
            audit: Default::default(),
        });

        assert_eq!(converted.structured_content, Some(json!({ "value": 1 })));
        assert_eq!(
            converted
                .meta
                .as_ref()
                .and_then(|metadata| metadata.0.get("trace")),
            Some(&json!("upstream"))
        );
    }

    #[test]
    fn finalizer_bounds_text_and_generated_structured_mirror() {
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(root.path().to_path_buf());
        config.output.max_tool_output_tokens = Some(20);
        let tool = crate::tools::grep::Grep;
        let mut result = ToolResult::text("\"\\\n".repeat(1_000));

        finalize_model_visible_result(Some(&tool), true, &mut result, &config);

        assert!(!result.is_error);
        assert_eq!(result.audit.truncated, Some(true));
        let structured = result.structured_content.as_ref().unwrap();
        let text = result.joined_text();
        assert_eq!(
            structured.get("content").and_then(Value::as_str),
            Some(text.as_str())
        );
        let serialized = serde_json::to_string(structured).unwrap();
        assert!(crate::output_budget::approx_token_count(&serialized) <= 20);
    }

    #[test]
    fn finalizer_rejects_oversized_explicit_structured_content() {
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(root.path().to_path_buf());
        config.output.max_tool_output_tokens = Some(20);
        let tool = crate::tools::grep::Grep;
        let mut result = ToolResult::text("fallback").with_structured(json!({
            "payload": "x".repeat(10_000)
        }));

        finalize_model_visible_result(Some(&tool), true, &mut result, &config);

        assert!(result.is_error);
        assert!(result.structured_content.is_none());
        assert!(
            result
                .joined_text()
                .contains("Retry with narrower arguments")
        );
        assert!(crate::output_budget::approx_token_count(&result.joined_text()) <= 20);
    }

    #[test]
    fn call_result_serializes_exported_files_as_resource_links() {
        let resource = rmcp::model::Resource::new(
            "codex-free://artifact/abcdefghijklmnopqrstuvwxyz0123456789_-ABCDE",
            "report.bin",
        )
        .with_mime_type("application/octet-stream")
        .with_size(42);
        let converted = to_call_tool_result(ToolResult {
            content: vec![ToolContent::ResourceLink(resource)],
            is_error: false,
            structured_content: None,
            meta: None,
            audit: Default::default(),
        });
        let value = serde_json::to_value(converted).unwrap();

        assert_eq!(value["content"][0]["type"], "resource_link");
        assert_eq!(value["content"][0]["name"], "report.bin");
        assert_eq!(value["content"][0]["mimeType"], "application/octet-stream");
        assert_eq!(value["content"][0]["size"], 42);
    }

    #[tokio::test]
    async fn http_shutdown_aborts_after_the_grace_period() {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let mut shutdown_tx = Some(shutdown_tx);
        let cancellation = CancellationToken::new();
        let task = tokio::spawn(async move {
            let _ = shutdown_rx.await;
            std::future::pending::<Result<(), std::io::Error>>().await
        });

        stop_http_server(
            &mut shutdown_tx,
            &cancellation,
            task,
            Duration::from_millis(10),
        )
        .await
        .unwrap();

        assert!(shutdown_tx.is_none());
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn restart_window_evicts_entries_older_than_the_breaker_window() {
        let base = Instant::now();
        let mut window = Vec::new();

        // Restarts spaced 40s apart: by t=80s the first (t=0) has aged out of the
        // 60s window, so the count stays at 2 rather than growing to 3.
        assert_eq!(record_restart(&mut window, base), 1);
        assert_eq!(
            record_restart(&mut window, base + Duration::from_secs(40)),
            2
        );
        assert_eq!(
            record_restart(&mut window, base + Duration::from_secs(80)),
            2
        );
    }

    #[test]
    fn restart_window_trips_the_breaker_after_five_rapid_restarts() {
        let base = Instant::now();
        let mut window = Vec::new();
        let mut last = 0;
        for i in 0..TUNNEL_BREAKER_MAX_RESTARTS {
            last = record_restart(&mut window, base + Duration::from_secs(i as u64));
        }
        // Five restarts inside the 60s window: the attempt count reaches the cap.
        assert_eq!(last, TUNNEL_BREAKER_MAX_RESTARTS);
        assert!(last >= TUNNEL_BREAKER_MAX_RESTARTS);
    }

    #[test]
    fn restart_backoff_is_linear_then_capped() {
        assert_eq!(restart_backoff(1), Duration::from_secs(1));
        assert_eq!(restart_backoff(4), Duration::from_secs(4));
        assert_eq!(restart_backoff(5), TUNNEL_RESTART_BACKOFF_MAX);
        assert_eq!(restart_backoff(100), TUNNEL_RESTART_BACKOFF_MAX);
    }
}
