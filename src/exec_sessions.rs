//! Unified-exec session management, ported from `src/exec-sessions.ts`, modelled
//! on Codex's `exec_command` / `write_stdin` pair.
//!
//! Plain pipes are the default; Unix callers may opt into a pseudoterminal.

use std::collections::{HashMap,VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex as TokioMutex, Notify};

use crate::output_budget::{
    approx_token_count as count_output_tokens, truncate_text as truncate_model_text,
};
use crate::process_env::scrub_untrusted_child_env;
use crate::project_bindings::{
    ConversationIdentity, ProjectBindingScope, ProjectRootSelection, prepare_project_root,
    project_reference_matches,
};
use crate::project_clone::ProjectReference;
use crate::review::TransportReviewState;
use crate::types::{AppConfig, PlanState, WorktreeMode};
use crate::worktrees::{create_managed_worktree_at, load_metadata, metadata_path_for_worktree};

// Codex constants (shell_spec.rs). Kept as code, not config, because they are
// part of matching Codex's tool semantics rather than local policy.
pub const EXEC_DEFAULT_YIELD_MS: u64 = 10_000;
pub const EXEC_MIN_YIELD_MS: u64 = 250;
pub const EXEC_MAX_YIELD_MS: u64 = 30_000;
pub const STDIN_WRITE_DEFAULT_YIELD_MS: u64 = 250;
pub const STDIN_POLL_DEFAULT_YIELD_MS: u64 = 5_000;
pub const STDIN_POLL_MAX_YIELD_MS: u64 = 300_000;
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = crate::output_budget::DEFAULT_MAX_TOOL_OUTPUT_TOKENS;

static TRANSPORT_SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Codex's `approx_token_count` equivalent: roughly four characters per token.
/// Counted in UTF-16 code units to match the TS `text.length`.
pub fn approx_token_count(text: &str) -> u64 {
    count_output_tokens(text)
}

pub fn clamp(value: u64, min: u64, max: u64) -> u64 {
    value.clamp(min, max)
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct UnifiedExecOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_id: Option<String>,
    pub wall_time_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_token_count: Option<u64>,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_key: Option<String>,
}

/// Trims `text` to the token budget, keeping the head and tail and marking the
/// elided middle. Shell output is most informative at its start and end.
///
/// Returns `(text, original_token_count, truncated)`. The token count is always
/// reported — matching Codex's `unified_exec`, which populates
/// `original_token_count` on every response, not only when it elides output — so
/// the model always knows the true size. `truncated` is the separate signal
/// callers use for audit.
pub fn truncate_output(text: &str, max_output_tokens: u64) -> (String, u64, bool) {
    let truncated = truncate_model_text(text, max_output_tokens);
    (
        truncated.text,
        truncated.original_token_count,
        truncated.truncated,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellType {
    Posix,
    PowerShell,
    Cmd,
}

impl ShellType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ShellType::Posix => "posix",
            ShellType::PowerShell => "powershell",
            ShellType::Cmd => "cmd",
        }
    }
}

/// Classifies a shell binary by name. Both separators are handled because a
/// Windows path can arrive on a POSIX host and vice versa — Git Bash reports
/// `$SHELL` as `C:\Program Files\Git\bin\bash.exe`.
pub fn shell_type_of(bin: &str) -> ShellType {
    let base = bin.rsplit(['\\', '/']).next().unwrap_or(bin);
    // Strip a trailing `.exe` case-insensitively, matching the TS `/\.exe$/i`.
    let base = if base.len() >= 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        &base[..base.len() - 4]
    } else {
        base
    };
    let lower = base.to_ascii_lowercase();
    match lower.as_str() {
        "powershell" | "pwsh" => ShellType::PowerShell,
        "cmd" => ShellType::Cmd,
        _ => ShellType::Posix,
    }
}

/// The shell used when the caller names none. `$SHELL` wins on every platform;
/// Windows falls back to PowerShell, matching Codex.
pub fn default_shell_bin() -> String {
    if let Ok(shell) = std::env::var("SHELL")
        && !shell.is_empty()
    {
        return shell;
    }
    if cfg!(windows) {
        "powershell.exe".to_string()
    } else {
        "/bin/sh".to_string()
    }
}

/// Builds the argv prefix that makes `bin` execute a command string. The flag
/// follows the shell, not the host (Codex's `Shell::derive_exec_args`).
pub fn resolve_shell(explicit: Option<&str>) -> Vec<String> {
    let bin = match explicit {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => default_shell_bin(),
    };
    match shell_type_of(&bin) {
        ShellType::PowerShell => vec![bin, "-NoProfile".into(), "-Command".into()],
        ShellType::Cmd => vec![bin, "/c".into()],
        ShellType::Posix => vec![bin, "-c".into()],
    }
}

/// `powershell -Command` collapses any non-zero child exit code to 1. Re-raising
/// `$LASTEXITCODE` keeps the real code; falling back to `$?` covers cmdlets.
pub fn wrap_for_shell(cmd: &str, shell_bin: &str) -> String {
    if shell_type_of(shell_bin) != ShellType::PowerShell {
        return cmd.to_string();
    }
    [
        "$ErrorActionPreference = 'Continue'",
        cmd,
        "if ($null -eq $LASTEXITCODE) { if ($?) { exit 0 } else { exit 1 } }",
        "exit $LASTEXITCODE",
    ]
    .join("\n")
}

// ─── Bounded output buffer ─────────────────────────────────────────────

/// Ceiling on bytes retained in RAM per session between yields. A resident
/// session drains stdout/stderr continuously, so without a cap a noisy command
/// (`yes`, a chatty build) could grow the pending buffer without bound and
/// exhaust memory long before the next `yield_output`. Output beyond this is
/// elided from the middle — head and tail are kept, matching `truncate_output`'s
/// "most informative at the start and end" heuristic. The taken output is
/// truncated again to the caller's token budget, so this is only a
/// memory-safety ceiling, set well above any useful single yield.
const MAX_PENDING_BYTES: usize = 1 << 20; // 1 MiB
const PENDING_HEAD_BYTES: usize = MAX_PENDING_BYTES / 2;
const PENDING_TAIL_BYTES: usize = MAX_PENDING_BYTES - PENDING_HEAD_BYTES;

/// Largest byte index `<= index` that lands on a UTF-8 char boundary.
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Smallest byte index `>= index` that lands on a UTF-8 char boundary.
fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Accumulates a process's output while bounding memory: the first
/// `PENDING_HEAD_BYTES` are frozen as the head, and the most recent
/// `PENDING_TAIL_BYTES` slide in the tail. Anything in between is dropped and
/// counted. Bytes always arrive in stream order, so head then tail reconstructs
/// the stream verbatim whenever nothing was elided.
#[derive(Default)]
struct PendingBuffer {
    head: String,
    tail: VecDeque<u8>,
    omitted: u64,
}

struct PendingOutput {
    text: String,
    truncated: bool,
}

impl PendingBuffer {
    fn new() -> Self {
        Self::default()
    }

    fn push_str(&mut self, chunk: &str) {
        let mut chunk = chunk;
        // Once a multi-byte scalar spills into the tail, freeze the
        // head even if a few bytes remain below its nominal ceiling.
        if self.tail.is_empty() && self.omitted==0 && self.head.len() < PENDING_HEAD_BYTES {
            let space = PENDING_HEAD_BYTES - self.head.len();
            if chunk.len() <= space {
                self.head.push_str(chunk);
                return;
            }
            let split = floor_char_boundary(chunk, space);
            self.head.push_str(&chunk[..split]);
            chunk = &chunk[split..];
        }
        let overflow=self.tail.len().saturating_add(chunk.len()).saturating_sub(PENDING_TAIL_BYTES);
        if overflow>=self.tail.len(){
            let cut=ceil_char_boundary(chunk,overflow-self.tail.len());
            self.omitted=self.omitted.saturating_add(self.tail.len() as u64).saturating_add(cut as u64);
            self.tail.clear();chunk=&chunk[cut..];
        }else if overflow>0{
            let mut cut=overflow;
            // Each incoming chunk is valid UTF-8. The ring's logical
            // byte order is also valid; only the physical wrap may split
            // a scalar. Advance at most three continuation bytes.
            while self.tail.get(cut).is_some_and(|b|b&0xc0==0x80){cut+=1;}
            self.tail.drain(..cut);
            self.omitted=self.omitted.saturating_add(cut as u64);
        }
        self.tail.extend(chunk.bytes());
    }

    /// Reconstructs the retained output and resets the buffer, mirroring the
    /// old `std::mem::take` semantics of "hand back everything so far, clear".
    fn take(&mut self) -> PendingOutput {
        let mut head = std::mem::take(&mut self.head);
        let mut tail = std::mem::take(&mut self.tail);
        let omitted = std::mem::replace(&mut self.omitted, 0);
        let tail=std::str::from_utf8(tail.make_contiguous()).expect("pending tail is valid UTF-8");
        if omitted == 0 {
            head.push_str(tail);
            PendingOutput {
                text: head,
                truncated: false,
            }
        } else {
            PendingOutput {
                text: format!(
                    "{head}\n\n[... {omitted} bytes elided (session output buffer limit) ...]\n\n{tail}"
                ),
                truncated: true,
            }
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty() && self.omitted == 0
    }
}

// ─── Sessions ──────────────────────────────────────────────────────────

/// A shell process started by `exec_command` that did not finish within its
/// yield window. It stays resident so `write_stdin` can feed it input and drain
/// further output, mirroring Codex's unified-exec session model.
pub struct ExecSession {
    pub id: u64,
    pub command: String,
    pub pid: Option<u32>,
    pub started_at: Instant,
    pub recovery_key: Option<String>,
    stdin: TokioMutex<Option<ChildStdin>>,
    #[cfg(unix)]
    pty:Option<Arc<crate::pty::Pty>>,
    pending: Arc<StdMutex<PendingBuffer>>,
    exit_code: tokio::sync::watch::Receiver<Option<i32>>,
    drain_done: Arc<Notify>,
    drains_remaining:Arc<AtomicUsize>,
    journal_flushed:Option<tokio::sync::watch::Receiver<bool>>,
    terminal_observed:AtomicBool,
    /// Last time a tool interacted with this session (output yield or stdin
    /// write). The idle reaper measures inactivity from here.
    last_activity: StdMutex<Instant>,
}

impl ExecSession {
    /// The exit code, or `None` while the process is still running.
    pub fn exit_code(&self) -> Option<i32> {
        *self.exit_code.borrow()
    }

    /// Mark the session as just used, resetting its idle clock.
    fn touch(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
    }

    /// How long the session has sat idle since the last tool interaction.
    fn idle_for(&self) -> Duration {
        self.last_activity.lock().unwrap().elapsed()
    }

    /// Take everything buffered so far, clearing the buffer.
    fn take_pending(&self) -> PendingOutput {
        self.pending.lock().unwrap().take()
    }

    /// Deliver an interrupt to the running process, the way Codex's unified exec
    /// treats a lone `` (Ctrl-C) written to a non-tty session. Because this
    /// bridge drives processes over plain pipes rather than a PTY, there is no
    /// terminal to raise SIGINT: on Unix we signal the process group directly, and
    /// on Windows (where a piped child has no console to receive a Ctrl-C event)
    /// we fall back to terminating the tree. Returns `false` if the process has
    /// already exited.
    pub fn interrupt(&self) -> bool {
        if self.exit_code().is_some() {
            return false;
        }
        let Some(pid) = self.pid else { return false };
        self.touch();
        #[cfg(unix)]
        {
            if let Some(pty)=&self.pty{pty.signal_foreground(libc::SIGINT);}
            // Negative pid targets the whole process group the shell leads.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGINT);
            }
        }
        #[cfg(windows)]
        {
            // No console is attached to a piped child, so a graceful Ctrl-C event
            // cannot be generated; terminate the tree instead.
            kill_pid(Some(pid));
        }
        true
    }

    /// Write `chars` to the process's stdin and flush.
    pub async fn write_stdin(&self, chars: &str) -> std::io::Result<()> {
        self.touch();
        let mut guard = self.stdin.lock().await;
        #[cfg(unix)]
        if let Some(pty)=&self.pty{return pty.write_all(chars.as_bytes()).await}
        if let Some(stdin) = guard.as_mut() {
            stdin.write_all(chars.as_bytes()).await?;
            stdin.flush().await?;
            Ok(())
        } else {
            Err(std::io::Error::other("stdin is not available"))
        }
    }

    /// Wait until the process exits or `yield_ms` elapses, then hand back
    /// everything buffered so far and clear the buffer.
    pub async fn yield_output(&self, yield_ms: u64) -> (String, bool) {
        let (output, exited, _) = self.yield_output_with_metadata(yield_ms).await;
        (output, exited)
    }

    pub async fn yield_output_with_metadata(&self, yield_ms: u64) -> (String, bool, bool) {
        self.touch();
        // The waiter publishes exactly one terminal status. Watch handles
        // already-exited children and concurrent pollers without a lost
        // wakeup, eliminating the periodic 25 ms polling delay.
        if self.exit_code().is_none()&&yield_ms>0{
            let mut exit=self.exit_code.clone();
            let _=tokio::time::timeout(Duration::from_millis(yield_ms),exit.wait_for(Option::is_some)).await;
        }

        let exited=self.exit_code().is_some();
        if exited {
            // Let the readers finish so the final bytes are not lost to the race
            // between process exit and stream EOF.
            let notification=self.drain_done.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            if self.drains_remaining.load(Ordering::Acquire)>0 {
                let _=tokio::time::timeout(Duration::from_millis(250),notification).await;
            }
            // Normal completed responses should observe the durable receipt.
            // Keep this bounded: a slow disk or inherited pipe may delay it.
            if let Some(mut flushed)=self.journal_flushed.clone(){
                let _=tokio::time::timeout(Duration::from_millis(250),flushed.wait_for(|done|*done)).await;
            }
        }

        // A process exit alone is not terminal delivery: an inherited pipe
        // or slow reader may still produce bytes after the bounded wait.
        // Preserve the resident ID until all readers have finished. Check
        // before taking output so a final drain cannot race a terminal reply.
        let complete=exited&&self.drains_remaining.load(Ordering::Acquire)==0
            && self.journal_flushed.as_ref().is_none_or(|flushed|*flushed.borrow());
        let output = self.take_pending();
        if complete {self.terminal_observed.store(true,Ordering::Release);}
        (output.text, complete, output.truncated)
    }
}

/// The resident-process portion of a session. Keeping this behind an `Arc`
/// separates process lifetime from the lightweight per-call [`SessionState`]
/// view used by tools. The last owner kills any still-running process trees.
struct ExecSessionState {
    sessions: StdMutex<HashMap<u64, Arc<ExecSession>>>,
    admission:StdMutex<()>,
    next_id: AtomicU64,
}

impl ExecSessionState {
    fn new() -> Self {
        Self {
            sessions: StdMutex::new(HashMap::new()),
            admission:StdMutex::new(()),
            next_id: AtomicU64::new(1),
        }
    }

    fn session(&self, id: u64) -> Option<Arc<ExecSession>> {
        self.sessions.lock().unwrap().get(&id).cloned()
    }

    fn session_ids(&self) -> Vec<u64> {
        let mut ids = self
            .sessions
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    }

    fn remove(&self, id: u64) -> Option<Arc<ExecSession>> {
        self.sessions.lock().unwrap().remove(&id)
    }

    fn len(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }

    fn is_empty(&self) -> bool {
        self.sessions.lock().unwrap().is_empty()
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    fn insert(&self, session: Arc<ExecSession>) {
        self.sessions.lock().unwrap().insert(session.id, session);
    }

    fn reap(&self, idle_timeout: Duration) -> Vec<Arc<ExecSession>> {
        reap_sessions(&mut self.sessions.lock().unwrap(), idle_timeout)
    }

    /// Starts a transport-owned reaper. It holds only a weak reference, so it
    /// exits when the transport's last [`SessionState`] view is dropped.
    fn spawn_idle_reaper(self: &Arc<Self>, idle_timeout: Duration) {
        if idle_timeout.is_zero() || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let weak = Arc::downgrade(self);
        let interval = reaper_interval(idle_timeout);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(state) = weak.upgrade() else {
                    break;
                };
                for session in state.reap(idle_timeout) {
                    kill_exec_session(&session);
                }
            }
        });
    }
}

impl Drop for ExecSessionState {
    fn drop(&mut self) {
        if let Ok(sessions) = self.sessions.lock() {
            for session in sessions.values() {
                if session.exit_code().is_none() {
                    kill_exec_session(session);
                }
            }
        }
    }
}

type ConversationExecStates = HashMap<ConversationIdentity, Arc<ExecSessionState>>;

/// Server-process ownership for ChatGPT resident commands. ChatGPT can replace
/// its MCP transport between adjacent tool calls while retaining the same
/// `_meta["openai/session"]`; this store makes that stable identity, rather than
/// the transient transport, own `exec_command` sessions.
#[derive(Default)]
pub struct ConversationExecSessionStore {
    states: Arc<StdMutex<ConversationExecStates>>,
}

impl ConversationExecSessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a tool-call view that shares the transport's non-exec state but
    /// substitutes the resident-process state owned by this conversation.
    pub fn session_for(
        &self,
        identity: &ConversationIdentity,
        transport_session: &SessionState,
    ) -> SessionState {
        let exec = self
            .states
            .lock()
            .unwrap()
            .entry(identity.clone())
            .or_insert_with(|| Arc::new(ExecSessionState::new()))
            .clone();
        transport_session.with_exec_state(exec)
    }

    /// Reap inactive conversation-owned processes and discard empty ownership
    /// records. Unlike transport state, this task persists across MCP reconnects
    /// and stops only when the server drops the store.
    pub fn spawn_idle_reaper(&self, idle_timeout: Duration) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let weak = Arc::downgrade(&self.states);
        let interval = if idle_timeout.is_zero() {
            Duration::from_secs(30)
        } else {
            reaper_interval(idle_timeout)
        };
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(states) = weak.upgrade() else {
                    break;
                };
                let killed = reap_conversation_states(&states, idle_timeout);
                for session in killed {
                    kill_exec_session(&session);
                }
            }
        });
    }
}

fn reaper_interval(idle_timeout: Duration) -> Duration {
    idle_timeout
        .min(Duration::from_secs(30))
        .max(Duration::from_secs(1))
}

fn reap_conversation_states(
    states: &StdMutex<ConversationExecStates>,
    idle_timeout: Duration,
) -> Vec<Arc<ExecSession>> {
    let mut killed = Vec::new();
    let mut states = states.lock().unwrap();
    states.retain(|_, state| {
        killed.extend(state.reap(idle_timeout));
        // A concurrent tool call owns another Arc. Keep the map entry until that
        // call finishes so it cannot publish a session into a detached state.
        !(state.is_empty() && Arc::strong_count(state) == 1)
    });
    killed
}

/// Per-MCP-transport mutable state. The fallback project root and current plan
/// remain transport-scoped. Resident commands use this transport-owned exec
/// state for generic MCP clients, while ChatGPT calls receive a temporary view
/// backed by [`ConversationExecSessionStore`].
pub struct SessionState {
    exec: Arc<ExecSessionState>,
    connector_authorized: Arc<AtomicBool>,
    pub plan: Arc<StdMutex<Option<PlanState>>>,
    pub(crate) working_read_cache: Arc<StdMutex<crate::memory::WorkingReadCache>>,
    /// The transport-session project binding. Shared (behind `Arc`) with any
    /// conversation-scoped view derived through `with_exec_state`, and carries
    /// the managed-worktree details when worktree isolation is enabled.
    project_binding: Arc<StdMutex<Option<TransportProjectBinding>>>,
    /// Serializes concurrent `set_project_root` calls on this transport session
    /// so a managed worktree is created at most once. Shared with derived views.
    project_selection_lock: Arc<TokioMutex<()>>,
    review: TransportReviewState,
    /// Stable per-transport identifier stamped into audit-log events. Shared by
    /// any conversation-scoped view derived from this transport session.
    audit_id: u64,
}

#[derive(Debug, Clone)]
struct TransportProjectBinding {
    source_project_root: PathBuf,
    project_root: PathBuf,
    repository_url: Option<String>,
    managed_worktree: bool,
    worktree_git_root: Option<PathBuf>,
    worktrees_root: Option<PathBuf>,
}

fn validate_transport_metadata_path(
    stored: &str,
    expected: &Path,
    label: &str,
    metadata_path: &Path,
) -> Result<(), String> {
    let stored_path = PathBuf::from(stored);
    let canonical = std::fs::canonicalize(&stored_path).map_err(|error| {
        format!(
            "The {label} recorded in managed-worktree metadata {} cannot be resolved: {}: {error}. Open a new session for another project.",
            metadata_path.display(),
            stored_path.display()
        )
    })?;
    if canonical != expected {
        return Err(format!(
            "The {label} recorded in managed-worktree metadata {} does not match the MCP transport-session binding. Open a new session for another project.",
            metadata_path.display()
        ));
    }
    Ok(())
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            exec: Arc::new(ExecSessionState::new()),
            connector_authorized: Arc::new(AtomicBool::new(false)),
            plan: Arc::new(StdMutex::new(None)),
            working_read_cache: Arc::new(StdMutex::new(crate::memory::WorkingReadCache::default())),
            project_binding: Arc::new(StdMutex::new(None)),
            project_selection_lock: Arc::new(TokioMutex::new(())),
            review: TransportReviewState::new(),
            audit_id: TRANSPORT_SESSION_COUNTER.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl SessionState {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_exec_state(&self, exec: Arc<ExecSessionState>) -> Self {
        Self {
            exec,
            connector_authorized: self.connector_authorized.clone(),
            plan: self.plan.clone(),
            working_read_cache: self.working_read_cache.clone(),
            project_binding: self.project_binding.clone(),
            project_selection_lock: self.project_selection_lock.clone(),
            review: self.review.clone(),
            audit_id: self.audit_id,
        }
    }

    /// The stable per-transport identifier stamped into audit-log events.
    pub fn audit_id(&self) -> u64 {
        self.audit_id
    }

    pub fn connector_authorized(&self) -> bool {
        self.connector_authorized.load(Ordering::Acquire)
    }

    pub fn authorize_connector(&self) {
        self.connector_authorized.store(true, Ordering::Release);
    }

    /// Starts cleanup for generic-client, transport-owned resident commands.
    pub fn spawn_idle_reaper(&self, idle_timeout: Duration) {
        self.exec.spawn_idle_reaper(idle_timeout);
    }

    pub fn exec_session(&self, id: u64) -> Option<Arc<ExecSession>> {
        self.exec.session(id)
    }

    pub fn exec_session_ids(&self) -> Vec<u64> {
        self.exec.session_ids()
    }

    pub fn remove_exec_session(&self, id: u64) -> Option<Arc<ExecSession>> {
        self.exec.remove(id)
    }

    fn exec_session_count(&self) -> usize {
        self.exec.len()
    }

    fn reap_exec_sessions(&self, idle_timeout: Duration) -> Vec<Arc<ExecSession>> {
        self.exec.reap(idle_timeout)
    }

    pub fn effective_config(&self, config: &AppConfig) -> Result<AppConfig, String> {
        if !config.multi_project {
            return Ok(config.clone());
        }

        let Some(binding) = self.project_binding.lock().unwrap().clone() else {
            return Err(format!(
                "No project root is selected for this MCP transport session. Call `set_project_root` with an existing directory beneath the access root `{}` or an exact GitHub repository, branch, pull-request, or commit URL; GitHub URLs reuse a matching checkout or clone into the configured clone directory. If only a project name or purpose is known, call `list_projects` first. Then call `get_agent_brief` before using project tools.",
                config.work_dir.display()
            ));
        };

        let access_root = std::fs::canonicalize(&config.work_dir).map_err(|error| {
            format!(
                "The configured project access root no longer exists or cannot be resolved: {}: {error}",
                config.work_dir.display()
            )
        })?;
        let source_project_root =
            std::fs::canonicalize(&binding.source_project_root).map_err(|error| {
            format!(
                "The source project bound to this MCP transport session no longer exists or cannot be resolved: {}: {error}. Open a new session for another project.",
                binding.source_project_root.display()
            )
        })?;
        if !source_project_root.is_dir() {
            return Err(format!(
                "The source project bound to this MCP transport session is no longer a directory: {}. Open a new session for another project.",
                source_project_root.display()
            ));
        }
        if source_project_root != access_root && !source_project_root.starts_with(&access_root) {
            return Err(format!(
                "The source project bound to this MCP transport session now resolves outside the configured access root: {}. Open a new session for another project.",
                source_project_root.display()
            ));
        }

        let project_root = std::fs::canonicalize(&binding.project_root).map_err(|error| {
            format!(
                "The active project bound to this MCP transport session no longer exists or cannot be resolved: {}: {error}. Open a new session for another project.",
                binding.project_root.display()
            )
        })?;
        if !project_root.is_dir() {
            return Err(format!(
                "The active project bound to this MCP transport session is no longer a directory: {}. Open a new session for another project.",
                project_root.display()
            ));
        }
        if binding.managed_worktree {
            let worktree_git_root = binding.worktree_git_root.as_ref().ok_or_else(|| {
                "The managed worktree bound to this MCP transport session has no recorded Git root. Open a new session for another project.".to_string()
            })?;
            let worktrees_root = binding.worktrees_root.as_ref().ok_or_else(|| {
                "The managed worktree bound to this MCP transport session has no recorded worktree root. Open a new session for another project.".to_string()
            })?;
            let worktree_git_root = std::fs::canonicalize(worktree_git_root).map_err(|error| {
                format!(
                    "The managed worktree Git root bound to this MCP transport session no longer exists or cannot be resolved: {}: {error}. Open a new session for another project.",
                    worktree_git_root.display()
                )
            })?;
            let worktrees_root = std::fs::canonicalize(worktrees_root).map_err(|error| {
                format!(
                    "The managed worktree root bound to this MCP transport session no longer exists or cannot be resolved: {}: {error}. Open a new session for another project.",
                    worktrees_root.display()
                )
            })?;
            if worktree_git_root == worktrees_root
                || !worktree_git_root.starts_with(&worktrees_root)
            {
                return Err(format!(
                    "The managed worktree Git root {} is outside its recorded worktree root {}. Open a new session for another project.",
                    worktree_git_root.display(),
                    worktrees_root.display()
                ));
            }
            if project_root != worktree_git_root && !project_root.starts_with(&worktree_git_root) {
                return Err(format!(
                    "The active project {} is outside its managed worktree Git root {}. Open a new session for another project.",
                    project_root.display(),
                    worktree_git_root.display()
                ));
            }

            let metadata_path = metadata_path_for_worktree(&worktree_git_root).ok_or_else(|| {
                format!(
                    "Could not locate managed-worktree metadata for {}. Open a new session for another project.",
                    worktree_git_root.display()
                )
            })?;
            let metadata = load_metadata(&metadata_path)?;
            validate_transport_metadata_path(
                &metadata.source_project_root,
                &source_project_root,
                "source project root",
                &metadata_path,
            )?;
            validate_transport_metadata_path(
                &metadata.project_root,
                &project_root,
                "active project root",
                &metadata_path,
            )?;
            validate_transport_metadata_path(
                &metadata.worktree_git_root,
                &worktree_git_root,
                "worktree Git root",
                &metadata_path,
            )?;
            validate_transport_metadata_path(
                &metadata.worktrees_root,
                &worktrees_root,
                "worktree root",
                &metadata_path,
            )?;
        } else if project_root != source_project_root {
            return Err(format!(
                "The direct project binding for this MCP transport session now resolves inconsistently: source {} versus active {}. Open a new session for another project.",
                source_project_root.display(),
                project_root.display()
            ));
        }

        let mut effective = config.clone();
        effective.scan_scheduler=config.scan_scheduler.for_project(&project_root,config.performance.project_scan_slots)?;
        effective.work_dir = project_root;
        Ok(effective)
    }

    pub async fn select_project_root(
        &self,
        config: &AppConfig,
        input: &str,
    ) -> Result<ProjectRootSelection, String> {
        if !config.multi_project {
            return Err(
                "Project-root selection is disabled. Start codex-free with `--multi-project` or set `multiProject` to true."
                    .to_string(),
            );
        }

        let _selection_guard = self.project_selection_lock.lock().await;
        let reference = ProjectReference::parse(input)?;

        let current_binding = { self.project_binding.lock().unwrap().clone() };
        if let Some(mut current) = current_binding {
            if project_reference_matches(
                config,
                &reference,
                &current.source_project_root,
                current.repository_url.as_deref(),
            )
            .await?
            {
                if current.repository_url.is_none()
                    && let ProjectReference::GitHub(repository) = &reference
                {
                    current.repository_url = Some(repository.web_url().to_string());
                }
                return Ok(ProjectRootSelection {
                    access_root: std::fs::canonicalize(&config.work_dir).map_err(|error| {
                        format!(
                            "Could not resolve project access root {}: {error}",
                            config.work_dir.display()
                        )
                    })?,
                    source_project_root: current.source_project_root,
                    project_root: current.project_root,
                    repository_url: current.repository_url,
                    cloned: false,
                    managed_worktree: current.managed_worktree,
                    worktree_git_root: current.worktree_git_root,
                    worktrees_root: current.worktrees_root,
                    worktree_mode: config.worktrees.mode,
                    warnings: Vec::new(),
                    newly_selected: false,
                    scope: ProjectBindingScope::McpTransportSession,
                });
            }
            return Err(format!(
                "This MCP transport session is already bound to source project `{}` and cannot switch to `{}`. Open a new session for another project.",
                current.source_project_root.display(),
                reference.display()
            ));
        }

        let prepared = prepare_project_root(config, &reference).await?;
        let access_root = prepared.access_root;
        let source_project_root = prepared.source_project_root;
        let checkout_commit = prepared.checkout_commit;
        let requires_target_worktree =
            checkout_commit.is_some() && !prepared.source_matches_checkout;

        if config.worktrees.mode == WorktreeMode::Never && requires_target_worktree {
            return Err(format!(
                "The requested GitHub branch, pull request, or commit is not the current checkout in `{}` and worktree isolation is disabled. Enable worktrees with mode `auto` or `always`, or check out the requested target in that source repository before selecting it.",
                source_project_root.display()
            ));
        }
        let create_worktree = config.worktrees.mode != WorktreeMode::Never;
        let managed = if create_worktree {
            Some(
                create_managed_worktree_at(
                    config,
                    &source_project_root,
                    checkout_commit.as_deref(),
                )
                .await?,
            )
        } else {
            None
        };
        let binding = match managed.as_ref() {
            Some(worktree) => TransportProjectBinding {
                source_project_root: source_project_root.clone(),
                project_root: worktree.project_root.clone(),
                repository_url: prepared.repository_url.clone(),
                managed_worktree: true,
                worktree_git_root: Some(worktree.worktree_git_root.clone()),
                worktrees_root: Some(worktree.worktrees_root.clone()),
            },
            None => TransportProjectBinding {
                source_project_root: source_project_root.clone(),
                project_root: source_project_root.clone(),
                repository_url: prepared.repository_url.clone(),
                managed_worktree: false,
                worktree_git_root: None,
                worktrees_root: None,
            },
        };
        *self.project_binding.lock().unwrap() = Some(binding.clone());

        Ok(ProjectRootSelection {
            access_root,
            source_project_root: binding.source_project_root,
            project_root: binding.project_root,
            repository_url: binding.repository_url,
            cloned: prepared.cloned,
            managed_worktree: binding.managed_worktree,
            worktree_git_root: binding.worktree_git_root,
            worktrees_root: binding.worktrees_root,
            worktree_mode: config.worktrees.mode,
            warnings: {
                let mut warnings = prepared.warnings;
                if let Some(worktree) = managed.as_ref() {
                    warnings.extend(worktree.warnings.iter().cloned());
                }
                warnings
            },
            newly_selected: true,
            scope: ProjectBindingScope::McpTransportSession,
        })
    }

    pub fn selected_project_root(&self) -> Option<PathBuf> {
        self.project_binding
            .lock()
            .unwrap()
            .as_ref()
            .map(|binding| binding.project_root.clone())
    }

    pub fn review_state(&self) -> TransportReviewState {
        self.review.clone()
    }
}

/// Removes sessions with consumed terminal receipts and, when `idle_timeout` is non-zero,
/// removes every session idle beyond it. Running idle sessions are returned so
/// the caller can kill them without holding the map lock; completed sessions
/// whose final output was never polled are simply expired.
fn reap_sessions(
    map: &mut HashMap<u64, Arc<ExecSession>>,
    idle_timeout: Duration,
) -> Vec<Arc<ExecSession>> {
    let mut killed = Vec::new();
    map.retain(|_, s| {
        if s.terminal_observed.load(Ordering::Acquire) {
            return false;
        }
        if !idle_timeout.is_zero() && s.idle_for() >= idle_timeout {
            if s.exit_code().is_none() {
                killed.push(s.clone());
            }
            return false;
        }
        true
    });
    killed
}

/// Removes sessions whose terminal output and exit receipt were consumed.
/// Idle enforcement is the background reaper's job (see `spawn_idle_reaper`),
/// so this opportunistic pass never kills a running session.
pub fn reap_finished_sessions(state: &SessionState) {
    let _ = state.reap_exec_sessions(Duration::ZERO);
}

/// Spawns `cmd` through a shell and registers it as a resident session. The
/// caller is responsible for having validated `cmd` against policy first.
pub fn start_exec_session(
    state: &SessionState,
    config: &AppConfig,
    cmd: &str,
    cwd: &std::path::Path,
    shell: Option<&str>,
) -> Result<Arc<ExecSession>, String> {
    start_exec_session_captured(state,config,cmd,cwd,shell,None,false)
}

pub fn start_exec_session_captured(
    state:&SessionState,config:&AppConfig,cmd:&str,cwd:&Path,shell:Option<&str>,
    capture:Option<(String,Arc<crate::command_journal::Journal>)>,
    tty:bool,
) -> Result<Arc<ExecSession>,String>{
    let _admission=state.exec.admission.lock().unwrap_or_else(|e|e.into_inner());
    reap_finished_sessions(state);
    {
        let live = state.exec_session_count();
        if live >= config.exec.max_sessions {
            return Err(format!(
                "Too many live exec sessions ({}). Finish or terminate an existing session before starting another.",
                config.exec.max_sessions
            ));
        }
    }

    let shell_choice = shell.or(config.exec.default_shell.as_deref());
    let parts = resolve_shell(shell_choice);
    let bin = parts[0].clone();
    let shell_args = &parts[1..];
    let wrapped = wrap_for_shell(cmd, &bin);

    let mut command = Command::new(&bin);
    command
        .args(shell_args)
        .arg(&wrapped)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    // POSIX only: a new process group makes the whole tree signalable at once
    // (see kill_pid). Windows uses taskkill's parent-child walk instead.
    #[cfg(unix)]
    let pty=if tty{Some(crate::pty::Pty::attach(&mut command).map_err(|e|format!("PTY setup failed: {e}"))?)}else{command.process_group(0);None};
    #[cfg(not(unix))]
    if tty{return Err("PTY support is only available on Unix".into())}
    scrub_untrusted_child_env(&mut command, config);

    let mut child = match command.spawn(){
        Ok(child)=>child,
        Err(e)=>{if let Some((_,j))=&capture{j.failed()}return Err(format!("Failed to start command: {e}"))}
    };
    // Drop the parent's slave descriptors immediately after spawn.
    drop(command);

    let pid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let pending = Arc::new(StdMutex::new(PendingBuffer::new()));
    let (exit_for_waiter,exit_code) = tokio::sync::watch::channel(None);
    let drain_done = Arc::new(Notify::new());
    let drains_remaining = Arc::new(AtomicUsize::new(2));
    let id = state.exec.next_id();
    let journal=capture.as_ref().map(|(_,j)|Arc::clone(j));
    if let Some(j)=&journal{j.started(id)}
    let journal_completion=journal.map(JournalCompletion::new);

    // stdout and stderr are drained concurrently and appended in arrival order,
    // approximating the single merged stream a PTY would have produced.
    #[cfg(unix)]
    if let Some(pty)=&pty{
        let pty=pty.clone();let pending=pending.clone();let remaining=drains_remaining.clone();let done=drain_done.clone();let journal=journal_completion.clone();
        // PTY combines both output streams; count the unused stderr drain.
        finish_drain(&drains_remaining,&drain_done);
        if let Some(j)=&journal_completion{j.done()}
        tokio::spawn(async move{
            let mut buf=[0u8;8192];
            let mut decoder=StreamDecoder::default();
            loop{match pty.read(&mut buf).await{
                Ok(0)|Err(_)=>break,
                Ok(n)=>append_drain(&pending,&journal,&mut decoder,&buf[..n]).await,
            }}
            decoder.finish(&pending);
            finish_drain(&remaining,&done);if let Some(j)=journal{j.done()}
        });
    }
    if !tty {
    if let Some(out) = stdout {
        spawn_drain(
            out,
            pending.clone(),
            drains_remaining.clone(),
            drain_done.clone(),
            journal_completion.clone(),
        );
    } else {
        finish_drain(&drains_remaining, &drain_done);
        if let Some(j)=&journal_completion{j.done()}
    }
    if let Some(err) = stderr {
        spawn_drain(
            err,
            pending.clone(),
            drains_remaining.clone(),
            drain_done.clone(),
            journal_completion.clone(),
        );
    } else {
        finish_drain(&drains_remaining, &drain_done);
        if let Some(j)=&journal_completion{j.done()}
    }

    }
    // Waiter reaps the child and records its exit code.
    let completion=journal_completion.clone();
    tokio::spawn(async move {
        let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1);
        exit_for_waiter.send_replace(Some(code));
        if let Some(j)=completion{*j.exit.lock().unwrap()=code;j.done()}
    });

    let session = Arc::new(ExecSession {
        id,
        command: cmd.to_string(),
        pid,
        started_at: Instant::now(),
        recovery_key:capture.map(|(key,_)|key),
        stdin: TokioMutex::new(stdin),
        #[cfg(unix)]
        pty,
        pending,
        exit_code,
        drain_done,
        drains_remaining,
        journal_flushed:journal_completion.as_ref().map(|j|j.flushed.clone()),
        terminal_observed:AtomicBool::new(false),
        last_activity: StdMutex::new(Instant::now()),
    });

    state.exec.insert(session.clone());
    Ok(session)
}

struct JournalCompletion{
    sender:tokio::sync::mpsc::Sender<Vec<u8>>,
    remaining:AtomicUsize,
    exit:Arc<StdMutex<i32>>,
    finish:Arc<Notify>,
    flushed:tokio::sync::watch::Receiver<bool>,
}
impl JournalCompletion{
    fn new(journal:Arc<crate::command_journal::Journal>)->Arc<Self>{
        let (sender,mut receiver)=tokio::sync::mpsc::channel::<Vec<u8>>(32);
        let exit=Arc::new(StdMutex::new(-1));
        let finish=Arc::new(Notify::new());
        let (flush_tx,flushed)=tokio::sync::watch::channel(false);
        let result=Arc::new(Self{sender,remaining:AtomicUsize::new(3),exit:exit.clone(),finish:finish.clone(),flushed});
        tokio::spawn(async move{
            let mut batch=Vec::new();
            loop{
                let mut finished=tokio::select!{
                    biased;
                    _=finish.notified()=>true,
                    chunk=receiver.recv()=>match chunk{Some(c)=>{batch.extend_from_slice(&c);false},None=>break},
                };
                if !finished{
                    let timer=tokio::time::sleep(Duration::from_millis(10));
                    tokio::pin!(timer);
                    while batch.len()<64*1024{
                        tokio::select!{
                            biased;
                            _=finish.notified()=>{finished=true;break;},
                            _=&mut timer=>break,
                            chunk=receiver.recv()=>match chunk{Some(c)=>batch.extend_from_slice(&c),None=>break},
                        }
                    }
                }
                if finished{
                    while let Ok(chunk)=receiver.try_recv(){batch.extend_from_slice(&chunk)}
                }
                let mut data=std::mem::take(&mut batch);
                let j=journal.clone();
                let code=if finished{Some(*exit.lock().unwrap())}else{None};
                match tokio::task::spawn_blocking(move||{
                    if !data.is_empty(){j.append(&data);}
                    if let Some(code)=code{j.finished(code)}
                    data.clear();data
                }).await{
                    Ok(reusable)=>batch=reusable,
                    Err(_)=>break,
                }
                if finished{drop(journal);let _=flush_tx.send(true);break}
            }
        });
        result
    }
    fn done(&self){if self.remaining.fetch_sub(1,Ordering::AcqRel)==1{self.finish.notify_one()}}
}

/// Keep incomplete UTF-8 sequences per stream; never join stdout's partial
/// sequence to stderr's bytes. The journal always keeps the original bytes.
#[derive(Default)]
struct StreamDecoder{tail:Vec<u8>}
impl StreamDecoder{
    fn push(&mut self, pending:&StdMutex<PendingBuffer>,bytes:&[u8]){
        let mut joined=std::mem::take(&mut self.tail);
        let input=if joined.is_empty(){bytes}else{joined.extend_from_slice(bytes);&joined};
        let mut rest=input;
        let mut out=pending.lock().unwrap();
        loop{
            match std::str::from_utf8(rest){
                Ok(s)=>{out.push_str(s);break}
                Err(e)=>{
                    let valid=e.valid_up_to();
                    out.push_str(std::str::from_utf8(&rest[..valid]).unwrap());
                    match e.error_len(){
                        Some(n)=>{out.push_str("\u{fffd}");rest=&rest[valid+n..]},
                        None=>{self.tail.extend_from_slice(&rest[valid..]);break}
                    }
                }
            }
        }
    }
    fn finish(&mut self,pending:&StdMutex<PendingBuffer>){
        if !self.tail.is_empty(){pending.lock().unwrap().push_str("\u{fffd}");self.tail.clear()}
    }
}

fn finish_drain(remaining: &Arc<AtomicUsize>, done: &Arc<Notify>) {
    if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
        done.notify_waiters();
    }
}

fn spawn_drain<R>(
    mut reader: R,
    pending: Arc<StdMutex<PendingBuffer>>,
    remaining: Arc<AtomicUsize>,
    done: Arc<Notify>,
    journal:Option<Arc<JournalCompletion>>,
) where
    R: AsyncReadExt + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        let mut decoder=StreamDecoder::default();
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    append_drain(&pending,&journal,&mut decoder,&buf[..n]).await;
                }
            }
        }
        decoder.finish(&pending);
        finish_drain(&remaining, &done);
        if let Some(j)=journal{j.done()}
    });
}

async fn append_drain(pending:&StdMutex<PendingBuffer>,journal:&Option<Arc<JournalCompletion>>,decoder:&mut StreamDecoder,bytes:&[u8]){
    if let Some(j)=journal{
        if j.sender.send(bytes.to_vec()).await.is_err(){tracing::warn!("Command journal writer stopped unexpectedly")}
    }
    decoder.push(pending,bytes);
}

/// Kills a process along with anything it started. POSIX signals the process
/// group the shell leads; Windows walks the parent-child tree with `taskkill /T`.
pub fn kill_pid(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        // Negative pid means "the whole process group", which the shell leads
        // because it was spawned in its own group.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

/// Kills a session's process tree.
pub fn kill_exec_session(session: &ExecSession) {
    if session.exit_code().is_none() {
        #[cfg(unix)]
        if let Some(pty)=&session.pty{pty.signal_foreground(libc::SIGKILL);}
        kill_pid(session.pid);
    }
}

static CHUNK_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn generate_chunk_id() -> String {
    let n = CHUNK_COUNTER.fetch_add(1, Ordering::SeqCst) + 1;
    format!("chunk-{n}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_decoder_preserves_split_utf8_and_replaces_invalid_bytes(){
        let pending=StdMutex::new(PendingBuffer::new());
        let mut decoder=StreamDecoder::default();
        decoder.push(&pending,&[b'A',0xf0,0x9f]);
        decoder.push(&pending,&[0x98,0x80,b'B',0xff,0xe2]);
        decoder.finish(&pending);
        assert_eq!(pending.lock().unwrap().take().text,"A\u{1f600}B\u{fffd}\u{fffd}");
    }
    use crate::tool::Tool;
    use crate::tools::exec_command::ExecCommand;
    use crate::tools::write_stdin::WriteStdin;
    use crate::types::ExecMode;
    use serde_json::json;

    #[test]
    fn classifies_shells() {
        assert_eq!(shell_type_of("powershell.exe"), ShellType::PowerShell);
        assert_eq!(shell_type_of("pwsh"), ShellType::PowerShell);
        assert_eq!(
            shell_type_of("C:\\Program Files\\Git\\bin\\bash.exe"),
            ShellType::Posix
        );
        assert_eq!(shell_type_of("cmd"), ShellType::Cmd);
        assert_eq!(shell_type_of("/bin/sh"), ShellType::Posix);
    }

    #[test]
    fn resolve_shell_flag_follows_shell() {
        assert_eq!(resolve_shell(Some("bash")), vec!["bash", "-c"]);
        assert_eq!(
            resolve_shell(Some("powershell")),
            vec!["powershell", "-NoProfile", "-Command"]
        );
        assert_eq!(resolve_shell(Some("cmd")), vec!["cmd", "/c"]);
    }

    #[test]
    fn wrap_only_powershell() {
        assert_eq!(wrap_for_shell("ls", "bash"), "ls");
        assert!(wrap_for_shell("ls", "powershell").contains("$LASTEXITCODE"));
    }

    #[test]
    fn direct_transport_binding_rejects_an_active_root_different_from_its_source() {
        let access = tempfile::tempdir().unwrap();
        let source = access.path().join("project");
        std::fs::create_dir(&source).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(access.path().to_path_buf());
        config.multi_project = true;
        let state = SessionState::new();
        *state.project_binding.lock().unwrap() = Some(TransportProjectBinding {
            source_project_root: source,
            project_root: outside.path().to_path_buf(),
            repository_url: None,
            managed_worktree: false,
            worktree_git_root: None,
            worktrees_root: None,
        });

        let error = state.effective_config(&config).unwrap_err();
        assert!(error.contains("direct project binding"), "{error}");
    }

    #[test]
    fn managed_transport_binding_rejects_a_git_root_outside_its_recorded_root() {
        let access = tempfile::tempdir().unwrap();
        let source = access.path().join("project");
        std::fs::create_dir(&source).unwrap();
        let worktrees = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(access.path().to_path_buf());
        config.multi_project = true;
        let state = SessionState::new();
        *state.project_binding.lock().unwrap() = Some(TransportProjectBinding {
            source_project_root: source,
            project_root: outside.path().to_path_buf(),
            repository_url: None,
            managed_worktree: true,
            worktree_git_root: Some(outside.path().to_path_buf()),
            worktrees_root: Some(worktrees.path().to_path_buf()),
        });

        let error = state.effective_config(&config).unwrap_err();
        assert!(
            error.contains("outside its recorded worktree root"),
            "{error}"
        );
    }

    #[test]
    fn managed_transport_binding_rejects_an_active_root_outside_its_git_root() {
        let access = tempfile::tempdir().unwrap();
        let source = access.path().join("project");
        std::fs::create_dir(&source).unwrap();
        let worktrees = tempfile::tempdir().unwrap();
        let worktree_git_root = worktrees.path().join("managed");
        std::fs::create_dir(&worktree_git_root).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(access.path().to_path_buf());
        config.multi_project = true;
        let state = SessionState::new();
        *state.project_binding.lock().unwrap() = Some(TransportProjectBinding {
            source_project_root: source,
            project_root: outside.path().to_path_buf(),
            repository_url: None,
            managed_worktree: true,
            worktree_git_root: Some(worktree_git_root),
            worktrees_root: Some(worktrees.path().to_path_buf()),
        });

        let error = state.effective_config(&config).unwrap_err();
        assert!(
            error.contains("outside its managed worktree Git root"),
            "{error}"
        );
    }

    #[test]
    fn truncate_keeps_head_and_tail() {
        let text = "a".repeat(100);
        let (out, orig, truncated) = truncate_output(&text, 4); // budget 16 chars
        assert!(truncated);
        assert_eq!(orig, 25); // 100 UTF-16 units / 4
        assert!(out.contains("..."));
        assert!(out.starts_with('a'));
        assert!(out.ends_with('a'));
        assert!(approx_token_count(&out) <= 4);
    }

    #[test]
    fn no_truncation_under_budget() {
        let (out, orig, truncated) = truncate_output("short", 100);
        assert_eq!(out, "short");
        assert!(!truncated);
        // The token count is reported even when nothing was elided.
        assert_eq!(orig, 2); // 5 UTF-16 units / 4, rounded up
    }

    #[test]
    fn pending_buffer_passes_small_output_through_verbatim() {
        let mut buf = PendingBuffer::new();
        buf.push_str("hello ");
        buf.push_str("world");
        let output = buf.take();
        assert_eq!(output.text, "hello world");
        assert!(!output.truncated);
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn journal_completion_during_batch_flushes_only_once(){
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal=true;
        let key="0123456789abcdef0123456789abcdef";
        let crate::command_journal::Admission::New(journal)=crate::command_journal::Journal::admit(&cfg,key,"fixture").unwrap()else{panic!()};
        let completion=JournalCompletion::new(journal.clone());
        completion.sender.send(b"hello\n".to_vec()).await.unwrap();
        // Current-thread runtime: the receiver consumes this chunk and
        // suspends in its coalescing window before this task resumes.
        tokio::time::timeout(Duration::from_secs(2),async{
            while completion.sender.capacity()!=32{tokio::task::yield_now().await;}
        }).await.unwrap();
        *completion.exit.lock().unwrap()=0;
        for _ in 0..3{completion.done();}
        let mut flushed=completion.flushed.clone();
        tokio::time::timeout(Duration::from_secs(2),flushed.wait_for(|done|*done)).await.unwrap().unwrap();
        assert_eq!(journal.append_calls.load(Ordering::Relaxed),1);
        drop(completion);drop(journal);
        let page=crate::command_journal::recover(&cfg,key,0,64).unwrap();
        assert_eq!(page["output"],"hello\n");assert_eq!(page["phase"],"exited");
    }

    #[test]
    fn pending_buffer_reconstructs_stream_when_under_cap() {
        let mut buf = PendingBuffer::new();
        // Just over the head cap but under the total cap: nothing is elided,
        // and head+tail must equal the original stream in order.
        let text = "x".repeat(PENDING_HEAD_BYTES + 1024);
        buf.push_str(&text);
        let output = buf.take();
        assert_eq!(output.text, text);
        assert!(!output.text.contains("elided"));
        assert!(!output.truncated);
    }

    #[test]
    fn pending_buffer_freezes_head_at_unicode_boundary(){
        let mut buf=PendingBuffer::new();
        let prefix="x".repeat(PENDING_HEAD_BYTES-1);
        buf.push_str(&prefix);buf.push_str("é");buf.push_str("Z");
        assert_eq!(buf.take().text,format!("{prefix}éZ"));
    }

    #[test]
    fn pending_buffer_elides_middle_past_cap_and_bounds_memory() {
        let mut buf = PendingBuffer::new();
        // Feed far more than the cap in many chunks, as the drains would.
        for _ in 0..64 {
            buf.push_str(&"a".repeat(100_000)); // 6.4 MiB total
        }
        // Retained bytes stay bounded regardless of how much was written.
        assert!(buf.head.len() <= PENDING_HEAD_BYTES);
        assert!(buf.tail.len() <= PENDING_TAIL_BYTES);
        assert!(buf.omitted > 0);
        let output = buf.take();
        assert!(output.text.contains("elided"));
        assert!(output.text.starts_with("aaaa"));
        assert!(output.text.ends_with("aaaa"));
        assert!(output.truncated);
        assert!(buf.is_empty());
    }

    /// A command that keeps the shell resident for a while, picked to match the
    /// platform's default shell so the test works on POSIX and Windows alike.
    fn resident_sleep_command() -> String {
        match shell_type_of(&default_shell_bin()) {
            ShellType::PowerShell => "Start-Sleep -Seconds 30".to_string(),
            ShellType::Cmd => "ping 127.0.0.1 -n 30 > nul".to_string(),
            ShellType::Posix => "sleep 30".to_string(),
        }
    }

    #[tokio::test]
    async fn conversation_owned_exec_session_survives_replacement_transport() {
        let dir = std::env::temp_dir();
        let mut config = crate::config::default_config(dir.clone());
        config.exec.mode = ExecMode::Unrestricted;
        let store = ConversationExecSessionStore::new();
        let identity =
            ConversationIdentity::from_openai_session("conversation-resident-process").unwrap();

        let first_transport = SessionState::new();
        let first_call = store.session_for(&identity, &first_transport);
        let started = ExecCommand
            .call(
                json!({
                    "cmd": resident_sleep_command(),
                    "yield_time_ms": EXEC_MIN_YIELD_MS
                }),
                &config,
                &first_call,
            )
            .await;
        assert!(!started.is_error, "{}", started.joined_text());
        let session_id = started
            .structured_content
            .as_ref()
            .and_then(|value| value.get("session_id"))
            .and_then(serde_json::Value::as_u64)
            .expect("resident command should return a session id");
        let resident = first_call.exec_session(session_id).unwrap();

        drop(first_call);
        drop(first_transport);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(resident.exit_code().is_none());

        let replacement_transport = SessionState::new();
        let replacement_call = store.session_for(&identity, &replacement_transport);
        let resumed = WriteStdin
            .call(
                json!({
                    "session_id": session_id,
                    "chars": "x",
                    "yield_time_ms": 1
                }),
                &config,
                &replacement_call,
            )
            .await;
        assert!(!resumed.is_error, "{}", resumed.joined_text());
        assert_eq!(
            resumed
                .structured_content
                .as_ref()
                .and_then(|value| value.get("session_id"))
                .and_then(serde_json::Value::as_u64),
            Some(session_id)
        );

        replacement_call.remove_exec_session(session_id);
        kill_exec_session(&resident);
    }

    #[test]
    fn conversation_exec_states_are_isolated_and_empty_states_are_reclaimed() {
        let store = ConversationExecSessionStore::new();
        let transport = SessionState::new();
        let first = ConversationIdentity::from_openai_session("first-conversation").unwrap();
        let second = ConversationIdentity::from_openai_session("second-conversation").unwrap();

        let first_call = store.session_for(&first, &transport);
        let second_call = store.session_for(&second, &transport);
        assert!(!Arc::ptr_eq(&first_call.exec, &second_call.exec));
        assert_eq!(store.states.lock().unwrap().len(), 2);

        assert!(reap_conversation_states(&store.states, Duration::ZERO).is_empty());
        assert_eq!(store.states.lock().unwrap().len(), 2);

        drop(first_call);
        drop(second_call);
        assert!(reap_conversation_states(&store.states, Duration::ZERO).is_empty());
        assert!(store.states.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn exited_session_with_pending_drains_remains_recoverable() {
        let state=SessionState::new();
        let (_,exit_code)=tokio::sync::watch::channel(Some(0));
        let session=Arc::new(ExecSession{
            id:1,command:"fixture".into(),pid:None,started_at:Instant::now(),recovery_key:None,
            stdin:TokioMutex::new(None),#[cfg(unix)] pty:None,
            pending:Arc::new(StdMutex::new(PendingBuffer::new())),exit_code,
            drain_done:Arc::new(Notify::new()),drains_remaining:Arc::new(AtomicUsize::new(1)),
            journal_flushed:None,terminal_observed:AtomicBool::new(false),last_activity:StdMutex::new(Instant::now()),
        });
        state.exec.insert(session.clone());
        reap_finished_sessions(&state);
        assert_eq!(state.exec_session_count(),1,"process exit must not discard unread pipe output");
        let (text,exited)=session.yield_output(0).await;
        assert!(text.is_empty());assert!(!exited,"drain deadline is not terminal completion");
        session.pending.lock().unwrap().push_str("final bytes");
        finish_drain(&session.drains_remaining,&session.drain_done);
        reap_finished_sessions(&state);
        assert_eq!(state.exec_session_count(),1);
        let (text,exited)=session.yield_output(0).await;
        assert_eq!(text,"final bytes");assert!(exited);
        reap_finished_sessions(&state);
        assert_eq!(state.exec_session_count(),0);
        // An empty final drain still has an exit receipt. Do not discard it
        // merely because an unrelated command is admitted before polling.
        let (_,exit_code)=tokio::sync::watch::channel(Some(7));
        let empty=Arc::new(ExecSession{
            id:2,command:"empty fixture".into(),pid:None,started_at:Instant::now(),recovery_key:None,
            stdin:TokioMutex::new(None),#[cfg(unix)] pty:None,
            pending:Arc::new(StdMutex::new(PendingBuffer::new())),exit_code,
            drain_done:Arc::new(Notify::new()),drains_remaining:Arc::new(AtomicUsize::new(0)),
            journal_flushed:None,terminal_observed:AtomicBool::new(false),last_activity:StdMutex::new(Instant::now()),
        });
        state.exec.insert(empty.clone());
        reap_finished_sessions(&state);
        assert_eq!(state.exec_session_count(),1,"empty output does not imply a consumed exit receipt");
        assert!(empty.yield_output(0).await.1);
        assert_eq!(empty.exit_code(),Some(7));
        reap_finished_sessions(&state);
        assert_eq!(state.exec_session_count(),0);
    }

    #[tokio::test]
    async fn reap_sessions_only_kills_running_sessions_past_the_idle_timeout() {
        let dir = std::env::temp_dir();
        let config = crate::config::default_config(dir.clone());
        let state = SessionState::new();
        let session =
            start_exec_session(&state, &config, &resident_sleep_command(), &dir, None).unwrap();
        assert!(session.exit_code().is_none());
        assert_eq!(state.exec_session_count(), 1);

        // Disabled (0) never touches a running session.
        assert!(state.reap_exec_sessions(Duration::ZERO).is_empty());
        assert_eq!(state.exec_session_count(), 1);
        // Still well within a generous timeout.
        assert!(
            state
                .reap_exec_sessions(Duration::from_secs(3600))
                .is_empty()
        );
        assert_eq!(state.exec_session_count(), 1);

        // Once idle past a tiny timeout, it is selected, killed and removed.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let killed = state.reap_exec_sessions(Duration::from_millis(50));
        assert_eq!(killed.len(), 1);
        for session in &killed {
            kill_exec_session(session);
        }
        assert_eq!(state.exec_session_count(), 0);
    }

    #[tokio::test]
    async fn touch_resets_the_idle_clock() {
        let dir = std::env::temp_dir();
        let config = crate::config::default_config(dir.clone());
        let state = SessionState::new();
        let session =
            start_exec_session(&state, &config, &resident_sleep_command(), &dir, None).unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        session.touch(); // a fresh write_stdin/yield would do this
        assert!(
            state
                .reap_exec_sessions(Duration::from_millis(50))
                .is_empty()
        );
        kill_exec_session(&session);
    }

    #[tokio::test]
    async fn background_idle_reaper_removes_an_idle_session_then_stops_on_drop() {
        let dir = std::env::temp_dir();
        let mut config = crate::config::default_config(dir.clone());
        config.exec.idle_timeout_ms = 50;
        let state = SessionState::new();
        state.spawn_idle_reaper(Duration::from_millis(config.exec.idle_timeout_ms));
        let session =
            start_exec_session(&state, &config, &resident_sleep_command(), &dir, None).unwrap();
        let pid = session.pid;
        drop(session);

        // The reaper's check interval floors at 1s; give it a few ticks.
        let mut reaped = false;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if state.exec_session_count() == 0 {
                reaped = true;
                break;
            }
        }
        assert!(
            reaped,
            "background reaper should have removed the idle session"
        );
        // Best-effort: make sure the process is gone even if the assert path changes.
        kill_pid(pid);
    }

    #[test]
    fn pending_buffer_keeps_utf8_boundaries_intact() {
        let mut buf = PendingBuffer::new();
        // A leading single byte pushes every following 2-byte char onto an odd
        // offset, so the even head/tail cut points land mid-codepoint — the
        // floor/ceil boundary logic must back off or take() panics.
        buf.push_str("x");
        for _ in 0..800_000 {
            buf.push_str("é"); // 2 bytes each → ~1.6 MiB, well over the cap
        }
        assert!(buf.head.len() <= PENDING_HEAD_BYTES);
        assert!(buf.tail.len() <= PENDING_TAIL_BYTES);
        assert!(buf.omitted > 0);
        let output = buf.take(); // must not panic on a char boundary
        assert!(output.text.starts_with("xé"));
        assert!(output.text.ends_with('é'));
        assert!(output.truncated);
    }
}
