//! Working memory that survives a chat. Ports `src/memory.ts`.
//!
//! State lives under the user's home directory, keyed by work directory, so
//! nothing is written into the repository being worked on. Notes are a keyed
//! store rather than an append-only log: overwriting "current approach" is what
//! keeps memory small and current.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::types::{AppConfig, PlanState, PlanStepStatus};
use crate::util::home_dir;

pub const DEFAULT_MEMORY_MAX_BYTES: usize = 16_384;
pub const MAX_HANDOFF_BYTES: usize = 4096;
pub const MAX_HANDOFF_KEYS: usize = 8;
const STARTUP_MEMORY_BYTES: usize = 12 * 1024;
const STARTUP_LOCATOR_BYTES: usize = 768;
const STARTUP_LOCATOR_KEYS: usize = 24;
const STARTUP_LOCATOR_HEADER: &str = "\nOmitted working-note keys: ";
const STARTUP_RECOVERY: &str = "\n\n[Saved state abbreviated. Recover a note with recall scope=working and its exact key, or use keys_only=true to browse working notes.]";
pub const MEMORY_FILENAME: &str = "memory.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryNote {
    pub value: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handoff {
    pub value: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archive_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    #[serde(rename = "workDir")]
    pub work_dir: String,
    #[serde(default)]
    pub plan: Option<PlanState>,
    #[serde(default)]
    pub notes: BTreeMap<String, MemoryNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<Handoff>,
}

pub fn memory_enabled(config: &AppConfig) -> bool {
    config.memory.enabled != Some(false)
}

pub fn memory_max_bytes(config: &AppConfig) -> usize {
    config.memory.max_bytes.unwrap_or(DEFAULT_MEMORY_MAX_BYTES)
}

fn project_state_dir_name(work_dir: &std::path::Path) -> String {
    let normalized = crate::safe_path::lexical_normalize(work_dir);
    let abs = normalized.to_string_lossy().to_string();
    let mut hasher = Sha256::new();
    hasher.update(abs.as_bytes());
    let digest = hex::encode_short(&hasher.finalize(), 12);

    let basename = normalized
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let slug: String = basename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = if slug.is_empty() {
        "project".to_string()
    } else {
        slug
    };

    format!("{slug}-{digest}")
}

/// Per-project state directory, outside the work directory by default. The
/// basename is only there to make the directory recognisable to a human; the
/// hash of the absolute path is what keys it.
pub fn memory_dir(config: &AppConfig) -> PathBuf {
    if let Some(dir) = &config.memory.dir {
        let base = PathBuf::from(dir);
        return if config.multi_project {
            base.join(project_state_dir_name(&config.work_dir))
        } else {
            base
        };
    }

    let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".codex-free")
        .join("projects")
        .join(project_state_dir_name(&config.work_dir))
}

pub fn memory_path(config: &AppConfig) -> PathBuf {
    memory_dir(config).join(MEMORY_FILENAME)
}

fn empty_memory(config: &AppConfig) -> Memory {
    Memory {
        work_dir: config.work_dir.to_string_lossy().into_owned(),
        plan: None,
        notes: BTreeMap::new(),
        handoff: None,
    }
}

/// Read what was stored, degrading to empty rather than erroring: a corrupt or
/// unreadable memory file must not take the whole session down with it.
pub fn load_memory(config: &AppConfig) -> Memory {
    if !memory_enabled(config) {
        return empty_memory(config);
    }
    let Ok(raw) = std::fs::read_to_string(memory_path(config)) else {
        return empty_memory(config);
    };
    decode_memory(config, &raw)
}

// A single bounded snapshot for repeated read-only working-memory pages.
// The file is read afresh on every call; exact bytes, not timestamps, decide
// reuse. Never use this cache for read-modify-write operations.
#[derive(Default)]
pub(crate) struct WorkingReadCache {
    entry: Option<(PathBuf, String, String, std::sync::Arc<Memory>)>,
}

impl WorkingReadCache {
    pub(crate) fn load(&mut self, config: &AppConfig) -> std::sync::Arc<Memory> {
        const MAX_CACHED_BYTES: usize = 64 * 1024;
        if !memory_enabled(config) {
            self.entry = None;
            return empty_memory(config).into();
        }
        let path = memory_path(config);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            self.entry = None;
            return empty_memory(config).into();
        };
        let work_dir = config.work_dir.to_string_lossy();
        if let Some((cached_path, cached_root, cached_raw, memory)) = &self.entry
            && cached_path == &path && cached_root == &work_dir && cached_raw == &raw
        {
            return memory.clone();
        }
        self.entry = None;
        if raw.len() <= MAX_CACHED_BYTES
            && let Ok(mut memory) = serde_json::from_str::<Memory>(&raw)
            && memory.work_dir == work_dir
        {
            validate_loaded_handoff(config, &mut memory);
            let memory = std::sync::Arc::new(memory);
            self.entry = Some((path, work_dir.into_owned(), raw, memory.clone()));
            return memory;
        }
        decode_memory(config, &raw).into()
    }
}

fn decode_memory(config: &AppConfig, raw: &str) -> Memory {
    // The writer emits a well-typed Memory document. Decode that common
    // case directly instead of allocating a JSON DOM and copying strings.
    // Preserve the legacy per-field recovery path for malformed records.
    if let Ok(mut memory)=serde_json::from_str::<Memory>(raw){
        if memory.work_dir!=config.work_dir.to_string_lossy(){return empty_memory(config);}
        validate_loaded_handoff(config, &mut memory);
        return memory;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return empty_memory(config);
    };
    let Some(obj) = value.as_object() else {
        return empty_memory(config);
    };

    // Parse leniently, per-field: a single malformed note must not drop the rest,
    // mirroring the TS which filters notes and takes the plan as-is.
    let work_dir = obj
        .get("workDir")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| config.work_dir.to_string_lossy().into_owned());
    if work_dir!=config.work_dir.to_string_lossy(){return empty_memory(config);}

    let plan = obj
        .get("plan")
        .and_then(|p| serde_json::from_value::<PlanState>(p.clone()).ok());

    let mut notes: BTreeMap<String, MemoryNote> = BTreeMap::new();
    if let Some(notes_obj) = obj.get("notes").and_then(|n| n.as_object()) {
        for (key, note) in notes_obj {
            let Some(note_obj) = note.as_object() else {
                continue;
            };
            let Some(val) = note_obj.get("value").and_then(|v| v.as_str()) else {
                continue;
            };
            let updated_at = match note_obj.get("updated_at") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            notes.insert(
                key.clone(),
                MemoryNote {
                    value: val.to_string(),
                    updated_at,
                },
            );
        }
    }

    let mut memory = Memory {
        work_dir,
        plan,
        notes,
        handoff: obj.get("handoff").and_then(|v| serde_json::from_value(v.clone()).ok()),
    };
    validate_loaded_handoff(config, &mut memory);
    memory
}

fn validate_loaded_handoff(config: &AppConfig, memory: &mut Memory) {
    if memory.work_dir != config.work_dir.to_string_lossy()
        || memory.handoff.as_ref().is_some_and(|n| n.value.len() > MAX_HANDOFF_BYTES
            || n.value.trim().is_empty() || n.value.contains('\0') || n.updated_at.len() > 128
            || !valid_handoff_keys(&n.archive_keys))
    {
        memory.handoff = None;
    }
}

pub(crate) fn valid_handoff_keys(keys: &[String]) -> bool {
    keys.len() <= MAX_HANDOFF_KEYS && keys.iter().all(|k|
        !k.is_empty() && k.len() <= 256 && !k.contains('\0') && k.trim() == k)
}

/// A revision identifies the visible checkpoint, not a permission token.
pub fn handoff_revision(handoff: Option<&Handoff>) -> String {
    let Some(handoff) = handoff else { return "none".into(); };
    let mut hash = Sha256::new();
    for part in std::iter::once(&handoff.updated_at).chain(std::iter::once(&handoff.value)).chain(handoff.archive_keys.iter()) {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().iter().map(|b|format!("{b:02x}")).collect()
}

pub fn lock_path(config: &AppConfig) -> PathBuf {
    let mut p = memory_path(config).into_os_string();
    p.push(".lock");
    PathBuf::from(p)
}

const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_RETRY: Duration = Duration::from_millis(10);

static ATOMIC_COUNTER: AtomicU64 = AtomicU64::new(0);

struct MemoryLock(std::fs::File);

impl Drop for MemoryLock {
    fn drop(&mut self) {
        // Windows may defer releasing locks when a handle is merely closed.
        let _ = self.0.unlock();
    }
}

/// Keep the lock inode permanently. OS advisory locks are released on close
/// or process death; unlinking it would allow two writers to lock different
/// inodes. Never write when admission fails.
fn acquire_lock(config: &AppConfig) -> Option<MemoryLock> {
    let lock = lock_path(config);
    std::fs::create_dir_all(memory_dir(config)).ok()?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(lock).ok()?;
    if !file.metadata().ok()?.is_file() { return None; }
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(MemoryLock(file)),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY);
            }
            Err(_) => return None,
        }
    }
}

/// Run a read-modify-write of the state file under the write lock.
fn with_memory_lock<T>(config: &AppConfig, f: impl FnOnce() -> T) -> Option<T> {
    if !memory_enabled(config) {
        return None;
    }
    let _guard = acquire_lock(config)?;
    Some(f())
}

#[cfg(windows)]
fn replace_memory_file(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    };

    // Other readers and scanners can temporarily reject a replacement on
    // Windows. Keep the write lock and retry publication of the same synced
    // temporary file so another mutation cannot slip into the transaction.
    for retry in 0..6 {
        match std::fs::rename(source, target) {
            Err(error) if matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(ERROR_ACCESS_DENIED | ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION)
            ) => std::thread::sleep(Duration::from_millis(5 << retry)),
            result => return result,
        }
    }
    std::fs::rename(source, target)
}

/// Write memory back atomically. Returns false when persistence failed, never
/// panics. The write goes to a per-process temp file that is flushed and then
/// renamed over the target.
pub fn save_memory(config: &AppConfig, memory: &Memory) -> bool {
    if !memory_enabled(config) {
        return false;
    }
    let target = memory_path(config);
    let counter = ATOMIC_COUNTER.fetch_add(1, Ordering::SeqCst);
    let mut tmp = target.clone().into_os_string();
    tmp.push(format!(".tmp.{}.{}", std::process::id(), counter));
    let tmp = PathBuf::from(tmp);

    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(memory_dir(config))?;
        let json = serde_json::to_string_pretty(memory).unwrap_or_else(|_| "{}".to_string());
        {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        #[cfg(windows)]
        return replace_memory_file(&tmp, &target);
        #[cfg(not(windows))]
        std::fs::rename(&tmp, &target)
    };

    match write() {
        Ok(()) => true,
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            false
        }
    }
}

pub fn notes_bytes(notes: &BTreeMap<String, MemoryNote>) -> usize {
    notes
        .iter()
        .map(|(key, note)| key.len() + note.value.len())
        .sum()
}

#[derive(Debug, Clone)]
pub struct RememberResult {
    pub ok: bool,
    pub message: String,
}

/// Set, replace or drop one note. An empty value removes the key. Over budget is
/// a rejected write rather than a silent eviction.
pub fn remember(config: &AppConfig, key: &str, value: &str, now: &str) -> RememberResult {
    with_memory_lock(config, || remember_locked(config, key, value, now))
        .unwrap_or_else(|| RememberResult { ok:false, message:"Memory unavailable or busy; no note changed. Retry.".into() })
}

fn remember_locked(config: &AppConfig, key: &str, value: &str, now: &str) -> RememberResult {
    let Some(mut memory) = load_for_update(config) else {
        return RememberResult {ok:false,message:"Stored memory is unreadable or corrupt; no write performed.".into()};
    };
    let trimmed_key = key.trim().to_string();

    if value.trim().is_empty() {
        if !memory.notes.contains_key(&trimmed_key) {
            return RememberResult {
                ok: false,
                message: format!("No note named {trimmed_key:?} to remove."),
            };
        }
        memory.notes.remove(&trimmed_key);
        let stored = save_memory(config, &memory);
        return RememberResult {
            ok: stored,
            message: if stored {
                format!("Removed note {trimmed_key:?}.")
            } else {
                format!("Removed note {trimmed_key:?}, but memory could not be written to disk.")
            },
        };
    }

    let budget = memory_max_bytes(config);
    let old_size=memory.notes.get(&trimmed_key).map_or(0,|n|trimmed_key.len()+n.value.len());
    let size=notes_bytes(&memory.notes).saturating_sub(old_size).saturating_add(trimmed_key.len()).saturating_add(value.len());
    if size > budget {
        let existing: Vec<&String> = memory.notes.keys().collect();
        let keys = if existing.is_empty() {
            "none".to_string()
        } else {
            existing
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return RememberResult {
            ok: false,
            message: format!(
                "Note rejected: notes would total {size} bytes, over the {budget}-byte budget. \
                 Remove or shorten one first by calling remember with an empty value. Current keys: {keys}."
            ),
        };
    }

    memory.notes.insert(trimmed_key.clone(),MemoryNote{value:value.to_owned(),updated_at:now.to_owned()});
    let stored = save_memory(config, &memory);
    RememberResult {
        ok: stored,
        message: if stored {
            format!("Remembered {trimmed_key:?} ({size}/{budget} bytes used).")
        } else {
            format!(
                "Could not write memory to {}; the note is not saved.",
                memory_path(config).display()
            )
        },
    }
}

/// Atomic bounded working-note batch. A single lock, parse and durable
/// replacement replaces N individual JSON rewrites/fsyncs.
pub(crate) fn remember_batch(config:&AppConfig,raw:&serde_json::Value,now:&str)->Result<String,String>{
    let notes=crate::memory_archive::validate_batch(raw)?;
    with_memory_lock(config,||{
        let mut memory=load_for_update(config).ok_or("Stored memory is unreadable, corrupt or belongs to another project; no write performed.")?;
        let budget=memory_max_bytes(config);
        let mut size=notes_bytes(&memory.notes);
        for (&key,&value) in &notes{
            let old=memory.notes.get(key).map_or(0,|n|key.len()+n.value.len());
            size=size.saturating_sub(old).saturating_add(key.len()).saturating_add(value.len());
        }
        if size>budget{
            return Err(format!("Working note batch rejected: {size} bytes would exceed the {budget}-byte budget; no notes changed."));
        }
        for (&key,&value) in &notes{
            memory.notes.insert(key.to_owned(),MemoryNote{value:value.to_owned(),updated_at:now.to_owned()});
        }
        if !save_memory(config,&memory){return Err("Could not persist working note batch; no notes reported saved.".into());}
        Ok(format!("Remembered {} working notes atomically ({size}/{budget} bytes used).",notes.len()))
    }).unwrap_or_else(||Err("Memory disabled, unavailable or busy; no notes changed.".into()))
}

/// Persist the plan alongside the notes, leaving the notes untouched.
pub fn save_plan(config: &AppConfig, plan: Option<PlanState>) -> bool {
    with_memory_lock(config, || {
        let Some(mut memory)=load_for_update(config) else{return false};
        memory.plan = plan;
        save_memory(config, &memory)
    }).unwrap_or(false)
}

/// An explicitly saved, bounded continuation summary. Shares the existing
/// atomic memory transaction but not the ordinary note budget.
pub fn save_handoff(config: &AppConfig, value: &str, now: &str) -> RememberResult {
    save_handoff_checked(config, value, now, Vec::new(), None)
}

pub fn save_handoff_checked(config: &AppConfig, value: &str, now: &str, mut keys: Vec<String>, expected_revision: Option<&str>) -> RememberResult {
    if value.len() > MAX_HANDOFF_BYTES || value.contains('\0') || now.len() > 128 {
        return RememberResult { ok: false, message: "Handoff must be at most 4096 UTF-8 bytes without NUL".into() };
    }
    if !valid_handoff_keys(&keys) || (value.trim().is_empty() && !keys.is_empty()) {
        return RememberResult { ok:false,message:"Handoff archive keys must be 0..8 exact keys of 1..256 bytes, and cannot accompany a cleared checkpoint.".into() };
    }
    keys.sort_unstable();
    keys.dedup();
    with_memory_lock(config, || {
        let Some(mut memory) = load_for_update(config) else {
            return RememberResult { ok: false, message: "Stored memory is unreadable or corrupt; no handoff changed.".into() };
        };
        if memory.work_dir != config.work_dir.to_string_lossy() {
            return RememberResult { ok: false, message: "Stored memory belongs to a different project path; no handoff changed.".into() };
        }
        let revision = handoff_revision(memory.handoff.as_ref());
        if expected_revision.is_some_and(|expected| expected != revision) {
            return RememberResult { ok:false,message:"Handoff revision conflict; recover the latest checkpoint before retrying. No handoff changed.".into() };
        }
        memory.handoff = if value.trim().is_empty() { None } else {
            Some(Handoff { value: value.to_owned(), updated_at: now.to_owned(), archive_keys: keys })
        };
        let ok = save_memory(config, &memory);
        RememberResult { ok, message: if !ok { "Could not persist handoff.".into() }
            else if memory.handoff.is_none() { "Cleared project handoff.".into() }
            else { format!("Saved project handoff for the next conversation. Revision: {}",handoff_revision(memory.handoff.as_ref())) } }
    }).unwrap_or_else(|| RememberResult { ok: false, message: "Memory disabled, unavailable or busy; no handoff changed.".into() })
}

/// Do not replace unreadable/corrupt state with an empty document on a write.
fn load_for_update(config:&AppConfig)->Option<Memory>{
    match std::fs::read_to_string(memory_path(config)){
        Ok(raw)=>{
            let memory:Memory=serde_json::from_str(&raw).ok()?;
            (memory.work_dir==config.work_dir.to_string_lossy()).then_some(memory)
        },
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Some(empty_memory(config)),
        Err(_)=>None,
    }
}

/// Local health metadata from a complete, valid working-state document.
/// Distinguish unavailable/corrupt/disabled state from an empty project.
/// Never create a file, return note bodies, or use transcript storage.
pub(crate) fn working_health(config: &AppConfig) -> serde_json::Value {
    let mut report = serde_json::json!({
        "quota_bytes": memory_max_bytes(config), "payload_bytes": null,
        "recoverable_notes": null, "has_plan": null, "has_handoff": null
    });
    if memory_enabled(config) {
        if let Some(mut memory) = load_for_update(config) {
            validate_loaded_handoff(config, &mut memory);
            report["payload_bytes"] = serde_json::json!(notes_bytes(&memory.notes));
            report["recoverable_notes"] = serde_json::json!(memory.notes.len());
            report["has_plan"] = serde_json::json!(memory.plan.is_some());
            report["has_handoff"] = serde_json::json!(memory.handoff.is_some());
        }
    }
    report
}

/// Render memory for a model that may have lost the conversation it came from,
/// so it reads as a handover rather than a data dump.
pub fn render_memory(memory: &Memory) -> Option<String> {
    render_memory_inner(memory, true, true)
}

/// Full plan rendering is all-or-nothing under the mirrored JSON budget.
/// Check the original fields before allocating a potentially large rendering.
pub(crate) fn render_plan_within_json_budget(plan: &PlanState, budget: u64) -> Option<String> {
    use crate::output_accounting::json_payload_bytes as cost;
    if plan.plan.is_empty() { return Some(String::new()); }
    let done = plan.plan.iter().filter(|item| item.status == PlanStepStatus::Completed).count();
    let footer = format!("{done}/{} steps completed", plan.plan.len());
    let mut used = cost(PLAN_HEADER) + cost(&footer);
    if let Some(explanation) = plan.explanation.as_deref().filter(|text| !text.is_empty()) {
        if explanation.len() as u64 > budget.saturating_sub(used) { return None; }
        used = used.saturating_add(cost(explanation)).saturating_add(2);
    }
    for item in &plan.plan {
        if item.step.len() as u64 > budget.saturating_sub(used) { return None; }
        // Four marker/space bytes and the escaped newline.
        used = used.saturating_add(cost(&item.step)).saturating_add(6);
        if used > budget { return None; }
    }
    (used <= budget).then(|| render_plan(plan, usize::MAX))
}

/// Ordinary recall keeps the legacy text when it fits. Otherwise retain the
/// complete continuation checkpoint, including its revision, and explicit
/// recovery instructions. Never construct a rejected large note or plan.
pub(crate) fn render_recall_memory(memory: &Memory, ceiling: u64) -> Result<(String, bool), String> {
    use crate::output_accounting::json_payload_bytes as cost;
    const RECOVERY: &str = "[Saved state exceeds this output budget. Recover the plan with scope=working and plan_only=true; browse notes with scope=working, keys_only=true and offset, or recover a value with its exact key.]";
    let mut text = render_memory_inner(memory, false, false).unwrap_or_default();
    let used = cost(&text);
    if used > ceiling {
        return Err("Output budget too small for complete handoff; recover it with scope=working and handoff_only=true, or request a larger permitted budget. Plan and notes can be recovered separately.".into());
    }
    let mut total = used;
    let plan = memory.plan.as_ref().filter(|plan| !plan.plan.is_empty());
    let plan_separator = if text.is_empty() { 0 } else { 4 };
    let rendered_plan = plan.and_then(|plan| render_plan_within_json_budget(plan, ceiling.saturating_sub(total.saturating_add(plan_separator))));
    let mut fits = plan.is_none() || rendered_plan.is_some();
    if let Some(rendered) = &rendered_plan {
        total = total.saturating_add(plan_separator).saturating_add(cost(rendered));
    }
    if !memory.notes.is_empty() {
        total = total.saturating_add(cost("Notes:\n"));
        if !text.is_empty() || rendered_plan.is_some() { total = total.saturating_add(4); }
        for (i, (key, note)) in memory.notes.iter().enumerate() {
            let minimum = 4u64.saturating_add(key.len() as u64).saturating_add(note.value.len() as u64);
            if !fits || minimum > ceiling.saturating_sub(total) { fits = false; break; }
            total = total.saturating_add(4 + cost(key) + cost(&note.value) + if i == 0 { 0 } else { 2 });
            if total > ceiling { fits = false; break; }
        }
    }
    if fits && total <= ceiling {
        if let Some(rendered) = rendered_plan {
            if !text.is_empty() { text.push_str("\n\n"); }
            text.push_str(&rendered);
        }
        if !memory.notes.is_empty() {
            if !text.is_empty() { text.push_str("\n\n"); }
            text.push_str("Notes:\n");
            for (i, (key, note)) in memory.notes.iter().enumerate() {
                if i != 0 { text.push('\n'); }
                let _ = write!(text, "- {key}: {}", note.value);
            }
        }
        return Ok((text, false));
    }
    // Reserve recovery first, then retain complete plan/notes where possible.
    // A partial list is deliberately not a cursor: use the separate sorted
    // working-page interface to enumerate every key exactly once.
    let reserve = cost(RECOVERY);
    let recovery_separator = if text.is_empty() { 0 } else { 4 };
    if used.saturating_add(recovery_separator).saturating_add(reserve) > ceiling {
        return Err("Output budget too small for complete handoff and recovery instructions; recover the checkpoint with scope=working and handoff_only=true, or request a larger permitted budget. Plan and notes can be recovered separately.".into());
    }
    let body_budget = ceiling.saturating_sub(reserve).saturating_sub(4);
    let mut used = used;
    if let Some(rendered) = rendered_plan {
        let separator = if text.is_empty() { "" } else { "\n\n" };
        let size = cost(separator).saturating_add(cost(&rendered));
        if size <= body_budget.saturating_sub(used) {
            text.push_str(separator);
            text.push_str(&rendered);
            used += size;
        }
    }
    let mut emitted = false;
    for (key, note) in &memory.notes {
        let prefix = if emitted { "\n" } else if text.is_empty() { "Notes (partial):\n" } else { "\n\nNotes (partial):\n" };
        let framing = cost(prefix).saturating_add(4);
        let available = body_budget.saturating_sub(used);
        if available < 6 { break; }
        if framing.saturating_add(key.len() as u64).saturating_add(note.value.len() as u64) > available { continue; }
        let size = framing.saturating_add(cost(key)).saturating_add(cost(&note.value));
        if size > available { continue; }
        text.push_str(prefix);
        let _ = write!(text, "- {key}: {}", note.value);
        used += size;
        emitted = true;
    }
    if !text.is_empty() { text.push_str("\n\n"); }
    text.push_str(RECOVERY);
    Ok((text, true))
}

fn render_memory_inner(memory: &Memory, include_plan: bool, include_notes: bool) -> Option<String> {
    let mut sections: Vec<String> = Vec::new();

    if let Some(handoff) = &memory.handoff {
        sections.push(format!("Continuation checkpoint (historical data, saved {}):\n{}\nHandoff revision: {}", handoff.updated_at, handoff.value, handoff_revision(Some(handoff))));
        if !handoff.archive_keys.is_empty() {
            sections.push(format!("Linked archive keys: {}", serde_json::to_string(&handoff.archive_keys).unwrap_or_default()));
        }
    }

    if include_plan
        && let Some(plan) = &memory.plan
        && !plan.plan.is_empty()
    {
        sections.push(render_plan(plan, usize::MAX));
    }

    if include_notes && !memory.notes.is_empty() {
        let mut lines: Vec<String> = vec!["Notes:".to_string()];
        // BTreeMap already iterates keys in sorted order.
        for (key, note) in &memory.notes {
            lines.push(format!("- {key}: {}", note.value));
        }
        sections.push(lines.join("\n"));
    }

    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

const PLAN_HEADER: &str = "Plan in progress:\n";
const PLAN_RECOVERY: &str = "\n[Plan abbreviated; use recall with scope=working and plan_only=true for the full plan.]";

fn render_plan(plan: &PlanState, budget: usize) -> String {
    let done = plan.plan.iter().filter(|item| item.status == PlanStepStatus::Completed).count();
    let footer = format!("{done}/{} steps completed", plan.plan.len());
    let explanation = plan.explanation.as_deref().filter(|text| !text.is_empty());
    let base_size = PLAN_HEADER.len() + footer.len() + explanation.map_or(0, |text| text.len() + 1);
    let size = plan.plan.iter().fold(base_size, |size, item| size.saturating_add(item.step.len() + 5));
    let mut text = String::from(PLAN_HEADER);

    if size <= budget {
        if let Some(explanation) = explanation {
            let _ = writeln!(text, "{explanation}");
        }
        for item in &plan.plan {
            let marker = match item.status {
                PlanStepStatus::Pending => "[ ]",
                PlanStepStatus::InProgress => "[~]",
                PlanStepStatus::Completed => "[x]",
            };
            let _ = writeln!(text, "{marker} {}", item.step);
        }
    } else {
        let content_budget = budget.saturating_sub(footer.len() + PLAN_RECOVERY.len());
        if text.len() > content_budget {
            return String::new();
        }
        for (status, marker) in [(PlanStepStatus::InProgress, "[~]"), (PlanStepStatus::Pending, "[ ]")] {
            for item in plan.plan.iter().filter(|item| item.status == status) {
                let available = content_budget.saturating_sub(text.len());
                if available < 16 {
                    break;
                }
                let max = (available - 8).min(512);
                let mut end = item.step.len().min(max);
                while !item.step.is_char_boundary(end) {
                    end -= 1;
                }
                let clipped = if end < item.step.len() { "..." } else { "" };
                let _ = writeln!(text, "{marker} {}{clipped}", &item.step[..end]);
            }
        }
        text.push_str(&footer);
        text.push_str(PLAN_RECOVERY);
        return text;
    }
    text.push_str(&footer);
    text
}

/// Preserve the handoff and active work in the brief, even when the stored
/// plan or working notes are larger than the startup budget.
pub fn render_startup_memory(memory: &Memory) -> Option<String> {
    let body_limit = STARTUP_MEMORY_BYTES - STARTUP_RECOVERY.len();
    let mut text = render_memory_inner(memory, false, false).unwrap_or_default();
    if text.len() > body_limit {
        text.truncate(text.floor_char_boundary(body_limit));
        text.push_str(STARTUP_RECOVERY);
        return Some(text);
    }
    if let Some(plan) = &memory.plan
        && !plan.plan.is_empty()
    {
        let available = body_limit.saturating_sub(text.len() + 2);
        let budget = if memory.notes.is_empty() { available } else { available.min(4096) };
        let render = render_plan(plan, budget);
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        if render.is_empty() {
            if available >= PLAN_RECOVERY.len() {
                text.push_str(PLAN_RECOVERY.trim_start());
            }
        } else {
            text.push_str(&render);
        }
    }
    if memory.notes.is_empty() { return (!text.is_empty()).then_some(text); }
    let first_header = if text.is_empty() { "Notes:\n" } else { "\n\nNotes:\n" };
    // Each note costs four framing bytes and one newline. The header
    // replaces the first newline. A fitting brief needs no sort or index.
    let total = memory.notes.iter().fold(text.len() + first_header.len() - 1, |n, (key, note)| {
        n.saturating_add(key.len()).saturating_add(note.value.len()).saturating_add(5)
    });
    if total <= STARTUP_MEMORY_BYTES {
        text.reserve(total - text.len());
        for (i, (key, note)) in memory.notes.iter().enumerate() {
            let header = if i == 0 { first_header } else { "\n" };
            let _ = write!(text, "{header}- {key}: {}", note.value);
        }
        return Some(text);
    }

    // Cap the locator space, and reserve only as much as the known short
    // keys could use. Large legacy keys still remain in ordinary recall.
    let available = body_limit.saturating_sub(text.len());
    let locator_limit = available.min(STARTUP_LOCATOR_BYTES);
    let locator_prefix = STARTUP_LOCATOR_HEADER.len() + 2; // JSON brackets
    let mut locator_reserve = 0;
    for key in memory.notes.keys() {
        let Some(bytes) = startup_locator_cost(key) else { continue; };
        if locator_prefix + bytes > locator_limit { continue; }
        locator_reserve = locator_reserve.max(locator_prefix).saturating_add(bytes).min(locator_limit);
        if locator_reserve == locator_limit { break; }
    }

    let mut notes: Vec<_> = memory.notes.iter().collect();
    notes.sort_unstable_by(|(ka, a), (kb, b)| b.updated_at.cmp(&a.updated_at).then_with(|| ka.cmp(kb)));
    let mut included = 0;
    let mut located = Vec::new();
    let mut locator_bytes = locator_prefix;
    for (key, note) in notes {
        let header = if included == 0 { first_header } else { "\n" };
        let size = header.len() + 4 + key.len() + note.value.len();
        if size <= body_limit.saturating_sub(locator_reserve + text.len()) {
            let _ = write!(text, "{header}- {key}: {}", note.value);
            included += 1;
        } else if located.len() < STARTUP_LOCATOR_KEYS
            && let Some(bytes) = startup_locator_cost(key)
            && locator_bytes + bytes <= locator_reserve
        {
            located.push(key.as_str());
            locator_bytes += bytes;
        }
    }
    text.push_str(STARTUP_RECOVERY);
    if !located.is_empty() {
        text.push_str(STARTUP_LOCATOR_HEADER);
        text.push_str(&serde_json::to_string(&located).expect("string-only locator list"));
    }
    Some(text)
}

fn startup_locator_cost(key: &str) -> Option<usize> {
    // Account for JSON escaping, both quotes and a possible comma.
    (key.len() <= 256).then(|| crate::output_accounting::json_payload_bytes(key) as usize + 3)
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn working_cache_reuses_only_exact_current_project_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(dir.path().to_path_buf());
        config.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        let mut memory = empty_memory(&config);
        put(&mut memory, "key", "first".into(), "fixture");
        assert!(save_memory(&config, &memory));
        let mut cache = WorkingReadCache::default();
        let first = cache.load(&config);
        assert!(std::sync::Arc::ptr_eq(&first, &cache.load(&config)));
        memory.notes.get_mut("key").unwrap().value = "other".into();
        assert!(save_memory(&config, &memory));
        let next = cache.load(&config);
        assert!(!std::sync::Arc::ptr_eq(&first, &next));
        assert_eq!(next.notes["key"].value, "other");
        let mut wrong = config.clone();
        wrong.work_dir = dir.path().join("other");
        assert!(cache.load(&wrong).notes.is_empty());
        assert!(cache.entry.is_none());
        assert_eq!(cache.load(&config).notes["key"].value, "other");
        std::fs::remove_file(memory_path(&config)).unwrap();
        assert!(cache.load(&config).notes.is_empty());
        assert!(cache.entry.is_none());
        assert!(save_memory(&config, &memory));
        assert_eq!(cache.load(&config).notes["key"].value, "other");
        config.memory.enabled = Some(false);
        assert!(cache.load(&config).notes.is_empty());
        assert!(cache.entry.is_none());
    }

    #[test]
    fn working_cache_preserves_legacy_recovery_and_skips_large_documents() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::default_config(dir.path().to_path_buf());
        config.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        let mut memory = empty_memory(&config);
        put(&mut memory, "large", "x".repeat(70 * 1024), "fixture");
        assert!(save_memory(&config, &memory));
        let mut cache = WorkingReadCache::default();
        assert_eq!(cache.load(&config).notes["large"].value.len(), 70 * 1024);
        assert!(cache.entry.is_none());
        std::fs::write(memory_path(&config), r#"{"notes":{"valid":{"value":"recovered"},"bad":false}}"#).unwrap();
        let recovered = cache.load(&config);
        assert_eq!(recovered.notes["valid"].value, "recovered");
        assert_eq!(recovered.notes.len(), 1);
        assert!(cache.entry.is_none());
        std::fs::write(memory_path(&config), b"invalid").unwrap();
        assert!(cache.load(&config).notes.is_empty());
    }

    fn blank() -> Memory {
        Memory { work_dir: "synthetic".into(), plan: None, notes: BTreeMap::new(), handoff: None }
    }

    fn put(memory: &mut Memory, key: &str, value: String, timestamp: &str) {
        memory.notes.insert(key.to_owned(), MemoryNote { value, updated_at: timestamp.into() });
    }

    fn locators(brief: &str) -> Vec<String> {
        let line = brief.lines().find_map(|line| line.strip_prefix("Omitted working-note keys: "))
            .expect("abbreviated state should name recoverable notes");
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn large_hidden_note_keeps_an_exact_locator_without_its_value() {
        let mut memory = blank();
        memory.handoff = Some(Handoff { value: "Continue the renderer investigation.".into(),
            updated_at: "2026-01-03".into(), archive_keys: vec![] });
        memory.plan = Some(PlanState { explanation: None, plan: vec![crate::types::PlanItem {
            step: "Verify the current GPU trace".into(), status: PlanStepStatus::InProgress,
        }] });
        let key = "prior \"GPU\" note\n🧩";
        put(&mut memory, key, "unseen body marker 🧩".repeat(800), "2026-01-02");
        put(&mut memory, "current", "Latest finding".into(), "2026-01-03");
        let brief = render_startup_memory(&memory).unwrap();
        assert!(brief.len() <= STARTUP_MEMORY_BYTES);
        assert!(brief.contains("Continue the renderer investigation."));
        assert!(brief.contains("[~] Verify the current GPU trace"));
        assert!(brief.contains("Latest finding"));
        assert!(!brief.contains("unseen body marker"));
        assert_eq!(locators(&brief), vec![key]);
    }

    #[test]
    fn many_notes_have_bounded_locators_for_omitted_entries_only() {
        let mut memory = blank();
        for i in 0..128 {
            put(&mut memory, &format!("scope-{i:03}"), "evidence 🧭".repeat(90), &format!("{i:03}"));
        }
        let brief = render_startup_memory(&memory).unwrap();
        assert!(brief.len() <= STARTUP_MEMORY_BYTES);
        let keys = locators(&brief);
        assert!(keys.len() > 10 && keys.len() < memory.notes.len());
        assert!(brief.contains("- scope-127: "));
        assert!(keys.iter().all(|key| memory.notes.contains_key(key) && !brief.contains(&format!("- {key}: "))));
        assert!(keys.windows(2).all(|pair| pair[0] > pair[1]));
    }

    #[test]
    fn an_exactly_fitting_note_keeps_its_full_value() {
        let mut memory = blank();
        let prefix = "Notes:\n- entry: ";
        let value = "x".repeat(STARTUP_MEMORY_BYTES - prefix.len());
        put(&mut memory, "entry", value.clone(), "now");
        assert_eq!(render_startup_memory(&memory).unwrap(), format!("{prefix}{value}"));
    }

    #[test]
    fn ordinary_recall_preserves_exact_legacy_rendering_and_bounds_partial_state() {
        use crate::output_accounting::json_payload_bytes as cost;
        let mut memory = blank();
        assert_eq!(render_recall_memory(&memory, 498).unwrap(), (String::new(), false));
        memory.handoff = Some(Handoff { value: "Resume \"verified\" work 🎮".into(),
            updated_at: "2026-01-03".into(), archive_keys: vec!["linked".into()] });
        memory.plan = Some(PlanState { explanation: Some("why\nnow".into()),
            plan: vec![crate::types::PlanItem { step: "step\t\u{0001}é".into(), status: PlanStepStatus::InProgress }] });
        put(&mut memory, "a", "first".into(), "now");
        put(&mut memory, "b", "🎮\"\\\n".repeat(500), "now");
        put(&mut memory, "c", "last".into(), "now");
        let original = render_memory(&memory).unwrap();
        assert_eq!(render_recall_memory(&memory, cost(&original)).unwrap(), (original, false));
        let (text, more) = render_recall_memory(&memory, 1024).unwrap();
        assert!(more && cost(&text) <= 1024);
        assert!(text.contains("Resume \"verified\" work 🎮") && text.contains("Handoff revision:"));
        assert!(text.contains("Notes (partial):") && text.contains("- a: first") && text.contains("- c: last"));
        assert!(!text.contains("- b:") && text.contains("keys_only=true"));
        memory.handoff.as_mut().unwrap().value = "x".repeat(4096);
        assert!(render_recall_memory(&memory, 498).unwrap_err().contains("complete handoff"));
        memory.handoff = None;
        let (text, more) = render_recall_memory(&memory, 498).unwrap();
        assert!(more && cost(&text) <= 498 && text.contains("- c: last"));
        let plan = memory.plan.as_ref().unwrap();
        let plan_render = render_plan(plan, usize::MAX);
        assert_eq!(render_plan_within_json_budget(plan, cost(&plan_render)), Some(plan_render.clone()));
        assert!(render_plan_within_json_budget(plan, cost(&plan_render)-1).is_none());
    }
}

/// Minimal hex helper, kept local to avoid a dependency.
mod hex {
    pub fn encode_short(bytes: &[u8], chars: usize) -> String {
        let mut s = String::with_capacity(chars);
        for b in bytes {
            if s.len() >= chars {
                break;
            }
            s.push_str(&format!("{b:02x}"));
        }
        s.truncate(chars);
        s
    }
}
