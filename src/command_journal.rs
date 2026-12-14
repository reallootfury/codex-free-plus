//! Opt-in durable command journal. The recovery key is supplied before launch.
//! No command text is saved. Expired records are reclaimed while assessing
//! admissions; a provably rejected admission may leave later entries untouched.
//! A crash between admission and spawn leaves an uncertain record, never an
//! automatic retry. All output is untrusted and may contain sensitive data.
use crate::types::AppConfig;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    fingerprint: String,
    pub phase: String,
    pub exit_code: Option<i32>,
    pub session_id: Option<u64>,
    pub retained: u64,
    pub omitted: u64,
    pub limit: u64,
    pub updated: u64,
    #[serde(default)]
    pub snapshot: bool,
    #[serde(default)]
    pub source_truncated: bool,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn digest(data: &[u8]) -> String {
    crate::util::sha256_hex(data)
}
fn check_key(key: &str) -> Result<(), String> {
    if key.len() != 32
        || !key
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("recovery_key must be 32 lowercase hex characters; generate a new random key for each distinct command".into());
    }
    Ok(())
}
fn private_dir(path: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.to_string()),
    }
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("Journal directory must be a real directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err("Journal directory must be owned by the user with mode 0700".into());
        }
    }
    Ok(())
}
fn root(config: &AppConfig) -> Result<PathBuf, String> {
    if !config.performance.command_journal {
        return Err("Command journal disabled by configuration".into());
    }
    let root = config.work_dir.canonicalize().map_err(|e| e.to_string())?;
    let base = crate::memory::memory_dir(config);
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let path = base.join(format!(
        "command-journal-{}",
        &digest(root.as_os_str().as_encoded_bytes())[..24]
    ));
    private_dir(&path)?;
    Ok(path)
}
fn open(path: &Path, write: bool, create: bool) -> Result<File, String> {
    let mut o = OpenOptions::new();
    o.read(true).write(write).create(create).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = o.open(path).map_err(|e| e.to_string())?;
    if !f.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Journal entry is not a regular file".into());
    }
    Ok(f)
}
fn load(path: &Path) -> Result<Record, String> {
    let file = open(&path.join("status.json"), false, false)?;
    let mut bytes = Vec::new();
    file.take(16385)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 16384 {
        return Err("Journal status exceeds limit".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}
fn save(path: &Path, r: &Record) -> Result<(), String> {
    let mut temp = tempfile::NamedTempFile::new_in(path).map_err(|e| e.to_string())?;
    // The bounded receipt is small. Serialize in memory and write it as
    // one buffer rather than issuing a syscall per JSON token.
    let bytes=serde_json::to_vec(r).map_err(|e| e.to_string())?;
    temp.write_all(&bytes).map_err(|e| e.to_string())?;
    temp.as_file().sync_data().map_err(|e| e.to_string())?;
    let destination = path.join("status.json");
    // Windows rename-overwrite can fail while a reader or scanner briefly
    // holds the destination open. Retry only publication of the same synced
    // bytes, never the operation described by the receipt. Unix stays on the
    // single-attempt path, and permanent failures preserve the old receipt.
    let mut retry = 0;
    loop {
        match temp.persist(&destination) {
            Ok(_) => return Ok(()),
            Err(e) if cfg!(windows)
                && matches!(e.error.raw_os_error(), Some(5 | 32 | 33))
                && retry < 6 => {
                temp = e.file;
                std::thread::sleep(Duration::from_millis(5 << retry));
                retry += 1;
            }
            Err(e) => {
                #[cfg(test)]
                eprintln!("Journal receipt persistence failed (phase {}): {}", r.phase, e.error);
                return Err(e.to_string());
            }
        }
    }
}
fn record_dir(base: &Path, key: &str) -> PathBuf {
    base.join(digest(key.as_bytes()))
}
// Explicit unlock also releases an advisory lock if a concurrently spawned
// child briefly inherited the open file description before exec.
struct HeldLock(File);
impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
const JOURNAL_BUSY: &str = "Journal busy; retry with the SAME recovery key";
fn gate_lock(file: File, shared: bool) -> Result<HeldLock, String> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let result = if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        match result {
            Ok(()) => return Ok(HeldLock(file)),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(JOURNAL_BUSY.into());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}
fn try_active(file: File) -> Result<Option<HeldLock>, String> {
    match file.try_lock() {
        Ok(()) => Ok(Some(HeldLock(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}
// A read-only observer holds the shared admission gate for its entire
// inspection. Other readers must not look like active command writers.
// Writers, compaction and retention still use exclusive active locks.
fn try_idle_reader(file:File)->Result<Option<HeldLock>,String>{
    match file.try_lock_shared(){
        Ok(())=>Ok(Some(HeldLock(file))),
        Err(std::fs::TryLockError::WouldBlock)=>Ok(None),
        Err(e)=>Err(e.to_string()),
    }
}
pub enum Admission {
    New(Arc<Journal>),
    Existing(Record),
}
const QUOTA_EXHAUSTED:&str="Command journal quota exhausted; existing records retained. Wait for retention expiry or use uncaptured execution.";
struct State {
    record: Record,
    log: File,
}
pub struct Journal {
    path: PathBuf,
    state: Mutex<State>,
    _lock: HeldLock,
    #[cfg(test)]
    pub(crate) append_calls: std::sync::atomic::AtomicUsize,
}
impl Journal {
    pub fn admit(config: &AppConfig, key: &str, fingerprint: &str) -> Result<Admission, String> {
        Self::admit_mode(config, key, fingerprint, false)
    }
    pub(crate) fn admit_mode(
        config: &AppConfig,
        key: &str,
        fingerprint: &str,
        existing_only: bool,
    ) -> Result<Admission, String> {
        check_key(key)?;
        let base = root(config)?;
        let _gate = gate_lock(open(&base.join("admission.lock"), true, true)?, false)?;
        let path = record_dir(&base, key);
        if fs::symlink_metadata(&path).is_ok() {
            private_dir(&path)?;
            let r = load(&path).map_err(
                |_| "Existing request has uncertain/corrupt status; do not rerun automatically",
            )?;
            if r.fingerprint != fingerprint {
                return Err("Recovery key already belongs to a different command".into());
            }
            return Ok(Admission::Existing(r));
        }
        if existing_only {
            return Err("Workflow checkpoint not found; resume will not create it".into());
        }
        // Reserve the full limit for every active record. Completed records
        // consume actual log size. Reclaim only expired, unlocked entries.
        let mut used = 0u64;
        let mut count = 0usize;
        let limit = config.performance.command_log_bytes;
        if limit>config.performance.command_cache_bytes{return Err(QUOTA_EXHAUSTED.into());}
        for entry in fs::read_dir(&base).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.len() != 64
                || !name.bytes().all(|b| b.is_ascii_hexdigit())
                || !entry.file_type().map_err(|e| e.to_string())?.is_dir()
            {
                continue;
            }
            let p = entry.path();
            count += 1;
            let lock = open(&p.join("active.lock"), true, false)?;
            let idle_guard = try_active(lock)?;
            let idle = idle_guard.is_some();
            let r = match load(&p) {
                Ok(r) => r,
                Err(_) => {
                    used = used.saturating_add(config.performance.command_log_bytes);
                    if count>=128||used.saturating_add(limit)>config.performance.command_cache_bytes{
                        return Err(QUOTA_EXHAUSTED.into());
                    }
                    continue;
                }
            };
            if idle
                && now().saturating_sub(r.updated) >= config.performance.command_retention_seconds
            {
                // Only files created by this module; no recursive removal.
                for file in ["output.log", "output.log.gz", "status.json", "active.lock"] {
                    match fs::remove_file(p.join(file)) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.to_string()),
                    }
                }
                fs::remove_dir(&p).map_err(|e| e.to_string())?;
                count -= 1;
                continue;
            }
            let raw = fs::symlink_metadata(p.join("output.log"))
                .ok()
                .map(|m| m.len());
            let packed = fs::symlink_metadata(p.join("output.log.gz"))
                .ok()
                .map(|m| m.len());
            let size = if raw.is_none() && packed.is_none() {
                r.limit
            } else {
                raw.unwrap_or(0).saturating_add(packed.unwrap_or(0))
            };
            used = used.saturating_add(if idle { size } else { r.limit.max(size) });
            // Only retained entries contribute to these totals. Unvisited
            // expired entries cannot reduce this already-accounted lower
            // bound. Reject under the admission gate without scanning them.
            if count>=128||used.saturating_add(limit)>config.performance.command_cache_bytes{
                return Err(QUOTA_EXHAUSTED.into());
            }
        }
        private_dir(&path)?;
        let lock = gate_lock(open(&path.join("active.lock"), true, true)?, false)?;
        let log = open(&path.join("output.log"), true, true)?;
        let record = Record {
            fingerprint: fingerprint.into(),
            phase: "admitted".into(),
            exit_code: None,
            session_id: None,
            retained: 0,
            omitted: 0,
            limit,
            updated: now(),
            snapshot: false,
            source_truncated: false,
        };
        save(&path, &record)?;
        Ok(Admission::New(Arc::new(Self {
            path,
            state: Mutex::new(State { record, log }),
            _lock: lock,
            #[cfg(test)]
            append_calls: std::sync::atomic::AtomicUsize::new(0),
        })))
    }
    pub fn fingerprint(cmd: &str, cwd: &Path, shell: &[String], tty: bool) -> String {
        digest(&serde_json::to_vec(&(cmd, cwd, shell, tty)).expect("serializable command identity"))
    }
    pub(crate) fn child_key(parent: &str, index: usize) -> String {
        digest(format!("workflow-step-v1:{parent}:{index}").as_bytes())[..32].to_owned()
    }
    pub(crate) fn is_fresh(record: &Record, config: &AppConfig) -> bool {
        now().saturating_sub(record.updated) < config.performance.command_retention_seconds
    }
    pub fn started(&self, id: u64) {
        self.update(|r| {
            r.phase = "running".into();
            r.session_id = Some(id)
        })
    }
    pub fn snapshot_started(&self) {
        self.update(|r| {
            r.phase = "capturing".into();
            r.snapshot = true
        })
    }
    pub fn snapshot_finished(&self, truncated: bool, error: bool) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let sync = s.log.sync_data().is_ok();
        s.record.phase = if !sync {
            "snapshot_sync_failed"
        } else if error {
            "snapshot_tool_error"
        } else {
            "snapshot_complete"
        }
        .into();
        s.record.source_truncated = truncated;
        s.record.updated = now();
        if let Err(e) = save(&self.path, &s.record) {
            tracing::warn!("Inspection snapshot status update failed: {e}")
        }
    }
    pub fn failed(&self) {
        self.update(|r| r.phase = "spawn_failed".into())
    }
    pub fn finished(&self, code: i32) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = s.log.sync_data() {
            tracing::warn!("Command journal output sync failed: {e}");
            s.record.phase = "exited_output_sync_failed".into()
        } else {
            s.record.phase = "exited".into()
        }
        s.record.exit_code = Some(code);
        s.record.updated = now();
        if let Err(e) = save(&self.path, &s.record) {
            tracing::warn!("Command journal final status update failed: {e}")
        }
    }
    fn update(&self, f: impl FnOnce(&mut Record)) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut s.record);
        s.record.updated = now();
        if let Err(e) = save(&self.path, &s.record) {
            tracing::warn!("Command journal status update failed: {e}")
        }
    }
    pub fn append(&self, bytes: &[u8]) {
        #[cfg(test)]
        self.append_calls.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let n = (s.record.limit.saturating_sub(s.record.retained) as usize).min(bytes.len());
        // Count partial writes precisely, even on disk-full errors.
        let mut written = 0;
        while written < n {
            match s.log.write(&bytes[written..n]) {
                Ok(0) | Err(_) => break,
                Ok(k) => written += k,
            }
        }
        s.record.retained += written as u64;
        s.record.omitted = s
            .record
            .omitted
            .saturating_add((bytes.len() - written) as u64);
    }
}
/// Read a completed success-only graph with one shared admission gate. No
/// command is launched, no journal state is changed, and every child must
/// match the exact current command fingerprint. Partial graphs fall back to
/// ordinary execution/recovery. Reuse is restricted to completed records.
pub(crate) fn completed_workflow(config: &AppConfig, requests: &[(String,String)], token: &tokio_util::sync::CancellationToken) -> Result<Option<Vec<u64>>, String> {
    if requests.is_empty() || requests.len()>32 {return Err("Invalid workflow recovery batch".into());}
    let base=root(config)?;
    let _gate=gate_lock(open(&base.join("admission.lock"),true,true)?,true)?;
    let mut sizes=Vec::with_capacity(requests.len());
    for (key,fingerprint) in requests {
        if token.is_cancelled(){return Err("Workflow cancelled".into());}
        check_key(key)?;
        let path=record_dir(&base,key);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir()=>{},
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
            _=>return Err("Invalid workflow child directory".into()),
        }
        private_dir(&path)?;
        let Some(_idle)=try_idle_reader(open(&path.join("active.lock"),true,false)?)? else{return Ok(None)};
        let record=load(&path)?;
        if &record.fingerprint!=fingerprint{return Err("Workflow child recovery key belongs to a different command".into());}
        if record.phase!="exited" || record.exit_code!=Some(0) || record.snapshot {return Ok(None);}
        let raw=path.join("output.log");
        let size=match fs::symlink_metadata(&raw) {
            Ok(_)=>open(&raw,false,false)?.metadata().map_err(|e|e.to_string())?.len(),
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{
                let _file=open(&path.join("output.log.gz"),false,false)?;
                record.retained
            }
            Err(e)=>return Err(e.to_string()),
        };
        if size!=record.retained{return Err("Completed workflow output length differs from journal".into());}
        sizes.push(size);
    }
    Ok(Some(sizes))
}

pub(crate) fn workflow_record(config: &AppConfig, key: &str) -> Result<Record, String> {
    check_key(key)?;
    let base = root(config)?;
    let _gate = gate_lock(open(&base.join("admission.lock"), true, true)?, true)?;
    let path = record_dir(&base, key);
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
        return Err("Workflow checkpoint missing".into());
    }
    private_dir(&path)?;
    load(&path)
}

/// Read graph checkpoint metadata without creating a record, reading stored
/// payloads or taking the exclusive admission gate. Validate the exact node
/// identity before treating any existing record as reusable history.
pub(crate) fn snapshot_status(config:&AppConfig,key:&str,fingerprint:&str)->Result<Option<(Record,bool)>,String>{
    check_key(key)?;
    let base=root(config)?;
    let _gate=gate_lock(open(&base.join("admission.lock"),true,true)?,true)?;
    snapshot_status_at(&base,key,fingerprint)
}

fn snapshot_status_at(base:&Path,key:&str,fingerprint:&str)->Result<Option<(Record,bool)>,String>{
    check_key(key)?;
    let path=record_dir(base,key);
    match fs::symlink_metadata(&path){
        Ok(m) if m.is_dir()=>{},
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
        _=>return Err("Invalid graph checkpoint directory".into()),
    }
    private_dir(&path)?;
    let idle=try_idle_reader(open(&path.join("active.lock"),true,false)?)?;
    let record=load(&path)?;
    if record.fingerprint!=fingerprint{return Err("Graph recovery key belongs to a different operation".into());}
    let active=idle.is_none();
    if !active && matches!(record.phase.as_str(),"snapshot_complete"|"snapshot_tool_error"){
        let raw=path.join("output.log");
        match fs::symlink_metadata(&raw){
            Ok(_)=>if open(&raw,false,false)?.metadata().map_err(|e|e.to_string())?.len()!=record.retained{return Err("Graph checkpoint output length mismatch".into());},
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{let _=open(&path.join("output.log.gz"),false,false)?;},
            Err(e)=>return Err(e.to_string()),
        }
    }
    Ok(Some((record,active)))
}

/// Success-only fast path for a completed inspection graph. One shared gate
/// protects the parent generation and every child from expiry/compaction.
/// Missing, failed, active or malformed children fall back to the ordered
/// dependency-aware path; never admit or replay anything here.
pub(crate) fn completed_snapshot_graph(
    config:&AppConfig,key:&str,fingerprint:&str,
    children:impl FnOnce(u64)->Vec<(String,String)>,
    token:&tokio_util::sync::CancellationToken,
)->Result<Option<Vec<(String,Record)>>,String>{
    if token.is_cancelled(){return Err("Graph cancelled".into());}
    let base=root(config)?;
    let _gate=gate_lock(open(&base.join("admission.lock"),true,true)?,true)?;
    let Ok(Some((parent,false)))=snapshot_status_at(&base,key,fingerprint) else{return Ok(None)};
    if !parent.snapshot||parent.omitted!=0||parent.phase!="snapshot_complete"||!Journal::is_fresh(&parent,config){return Ok(None);}
    let requests=children(parent.updated);
    if requests.is_empty()||requests.len()>16{return Err("Invalid graph recovery batch".into());}
    let mut records=Vec::with_capacity(requests.len());
    for (key,fp) in requests{
        if token.is_cancelled(){return Err("Graph cancelled".into());}
        let Ok(Some((record,false)))=snapshot_status_at(&base,&key,&fp) else{return Ok(None)};
        if !record.snapshot||record.omitted!=0||record.phase!="snapshot_complete"{return Ok(None);}
        records.push((key,record));
    }
    if token.is_cancelled(){return Err("Graph cancelled".into());}
    if !Journal::is_fresh(&parent,config){return Ok(None);}
    Ok(Some(records))
}


/// Explicit compaction of a finished record. The raw file remains authoritative
/// until a complete, byte-verified archive has been durably published.
pub fn compact(config: &AppConfig, key: &str) -> Result<serde_json::Value, String> {
    check_key(key)?;
    let base = root(config)?;
    let _gate = gate_lock(open(&base.join("admission.lock"), true, true)?, false)?;
    let path = record_dir(&base, key);
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
        return Err("Recovery key not found".into());
    }
    private_dir(&path)?;
    let _idle = try_active(open(&path.join("active.lock"), true, false)?)?
        .ok_or("Cannot compact an active command")?;
    let record = load(&path)?;
    if !matches!(
        record.phase.as_str(),
        "exited" | "snapshot_complete" | "snapshot_tool_error"
    ) {
        return Err("Cannot compact an uncertain or incomplete record".into());
    }
    let raw_path = path.join("output.log");
    let packed_path = path.join("output.log.gz");
    if !raw_path.exists() && packed_path.is_file() {
        return Ok(
            serde_json::json!({"compressed":true,"already_compacted":true,"retained_bytes":record.retained}),
        );
    }
    let mut raw = open(&raw_path, false, false)?;
    let size = raw.metadata().map_err(|e| e.to_string())?.len();
    if size != record.retained || size > 256 * 1024 * 1024 {
        return Err("Invalid retained log length".into());
    }
    if size < 4096 {
        return Ok(
            serde_json::json!({"compressed":false,"reason":"Small log","retained_bytes":size}),
        );
    }
    let mut temp = tempfile::NamedTempFile::new_in(&path).map_err(|e| e.to_string())?;
    {
        let mut encoder =
            flate2::write::GzEncoder::new(temp.as_file_mut(), flate2::Compression::fast());
        std::io::copy(&mut raw, &mut encoder).map_err(|e| e.to_string())?;
        encoder.finish().map_err(|e| e.to_string())?;
    }
    let packed = temp.as_file().metadata().map_err(|e| e.to_string())?.len();
    if packed >= size {
        return Ok(
            serde_json::json!({"compressed":false,"reason":"No space saving","retained_bytes":size}),
        );
    }
    temp.as_file_mut()
        .seek(SeekFrom::Start(0))
        .map_err(|e| e.to_string())?;
    raw.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    {
        let mut decoder = flate2::read::GzDecoder::new(temp.as_file_mut());
        let mut left = [0u8; 65536];
        let mut right = [0u8; 65536];
        let mut remaining = size;
        while remaining > 0 {
            let n = remaining.min(left.len() as u64) as usize;
            raw.read_exact(&mut left[..n]).map_err(|e| e.to_string())?;
            decoder
                .read_exact(&mut right[..n])
                .map_err(|e| e.to_string())?;
            if left[..n] != right[..n] {
                return Err("Compressed output verification failed".into());
            }
            remaining -= n as u64;
        }
        if decoder.read(&mut right[..1]).map_err(|e| e.to_string())? != 0 {
            return Err("Compressed output length mismatch".into());
        }
    }
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(&packed_path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    File::open(&path)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    drop(raw);
    fs::remove_file(&raw_path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    File::open(&path)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(
        serde_json::json!({"compressed":true,"retained_bytes":size,"stored_bytes":packed,"saved_bytes":size-packed,"scope":"Raw offsets preserved; compressed recovery decompresses from the beginning."}),
    )
}

pub fn recover(
    config: &AppConfig,
    key: &str,
    offset: u64,
    limit: usize,
) -> Result<serde_json::Value, String> {
    check_key(key)?;
    let base = root(config)?;
    let _gate = gate_lock(open(&base.join("admission.lock"), true, true)?, true)?;
    let path = record_dir(&base, key);
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
        return Err("Recovery key not found".into());
    }
    private_dir(&path)?;
    let lock = open(&path.join("active.lock"), true, false)?;
    let idle_guard = try_idle_reader(lock)?;
    let active = idle_guard.is_none();
    let r = load(&path)?;
    let raw_path = path.join("output.log");
    let compressed = !fs::symlink_metadata(&raw_path).is_ok();
    if compressed && active {
        return Err("Missing active command output".into());
    }
    let mut file = open(
        &path.join(if compressed {
            "output.log.gz"
        } else {
            "output.log"
        }),
        false,
        false,
    )?;
    let size = if compressed {
        r.retained
    } else {
        file.metadata().map_err(|e| e.to_string())?.len()
    };
    if offset > size {
        return Err("Offset outside retained output".into());
    }
    let mut bytes = Vec::new();
    if compressed {
        let mut decoder = flate2::read::GzDecoder::new(file);
        if limit > 0 {
            let skipped = std::io::copy(&mut (&mut decoder).take(offset), &mut std::io::sink())
                .map_err(|e| e.to_string())?;
            if skipped != offset {
                return Err("Compressed log ended before requested offset".into());
            }
            decoder
                .take((size - offset).min(limit as u64))
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() as u64 != (size - offset).min(limit as u64) {
                return Err("Compressed log page incomplete".into());
            }
        }
    } else {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        file.take((size - offset).min(limit as u64))
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
    }
    let next = offset + bytes.len() as u64;
    let phase = if !active && matches!(r.phase.as_str(), "admitted" | "running" | "capturing") {
        "uncertain_after_disconnect_or_crash"
    } else {
        &r.phase
    };
    use base64::Engine;
    Ok(
        serde_json::json!({"phase":phase,"exit_code":r.exit_code,"active":active,"compressed":compressed,"retained_bytes":size,"omitted_bytes_at_last_status":r.omitted,"snapshot":r.snapshot,"source_truncated":r.source_truncated,"offset":offset,"next_offset":next,"more_retained":next<size,"output":String::from_utf8_lossy(&bytes),"raw_base64":base64::engine::general_purpose::STANDARD.encode(&bytes),"scope":if r.snapshot{"Retained inspection text, subject to original tool limits. Keys expire after retention."}else{"Opt-in raw merged stdout/stderr, ordered by drain observation; no automatic retry. Omitted count final only after exit. Keys expire after retention."}}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn snapshot_completion_survives_transient_windows_receipt_reader() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal = true;
        let key = "0123456789abcdef0123456789abcdef";
        let Admission::New(j) = Journal::admit(&cfg, key, "fixture").unwrap() else { panic!() };
        j.snapshot_started();
        j.append(b"retained");
        let path = record_dir(&root(&cfg).unwrap(), key);
        // Simulate a concurrent reader that temporarily prevents replacement.
        let reader = OpenOptions::new().read(true).share_mode(3).open(path.join("status.json")).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                barrier.wait();
                j.snapshot_finished(false, false);
            });
            barrier.wait();
            std::thread::sleep(Duration::from_millis(100));
            drop(reader);
            writer.join().unwrap();
        });
        drop(j);
        let (record, active) = snapshot_status(&cfg, key, "fixture").unwrap().unwrap();
        assert!(!active);
        assert_eq!(record.phase, "snapshot_complete");
        assert_eq!(record.retained, 8);
        assert_eq!(recover(&cfg, key, 0, 4096).unwrap()["output"], "retained");
    }
    #[test]
    fn concurrent_readers_do_not_look_like_active_snapshot_writers(){
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal=true;
        cfg.performance.command_log_bytes=4096;
        let key="0123456789abcdef0123456789abcdef";
        let Admission::New(j)=Journal::admit(&cfg,key,"fixture").unwrap() else{panic!()};
        j.snapshot_started();j.append(b"retained");
        assert!(snapshot_status(&cfg,key,"fixture").unwrap().unwrap().1);
        j.snapshot_finished(false,false);drop(j);
        let base=root(&cfg).unwrap();
        let _gate=gate_lock(open(&base.join("admission.lock"),true,true).unwrap(),true).unwrap();
        let path=record_dir(&base,key);
        let reader=try_idle_reader(open(&path.join("active.lock"),true,false).unwrap()).unwrap().unwrap();
        assert!(try_active(open(&path.join("active.lock"),true,false).unwrap()).unwrap().is_none());
        let (record,active)=snapshot_status(&cfg,key,"fixture").unwrap().unwrap();
        assert!(!active);
        assert_eq!(record.phase,"snapshot_complete");
        let page=recover(&cfg,key,0,4096).unwrap();
        assert_eq!(page["active"],false);
        assert_eq!(page["output"],"retained");
        drop(reader);
        assert!(try_active(open(&path.join("active.lock"),true,false).unwrap()).unwrap().is_some());
    }
    #[test]
    fn completed_snapshot_graph_rejects_unfinished_wrong_and_corrupt_checkpoints(){
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal=true;cfg.performance.command_log_bytes=4096;
        let token=tokio_util::sync::CancellationToken::new();
        let parent="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";let child="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let children=|_|vec![(child.to_owned(),"child-fp".to_owned())];
        assert!(completed_snapshot_graph(&cfg,parent,"parent-fp",children,&token).unwrap().is_none());
        let Admission::New(p)=Journal::admit(&cfg,parent,"parent-fp").unwrap() else{panic!()};
        p.snapshot_started();p.append(b"parent");p.snapshot_finished(false,false);drop(p);
        assert!(completed_snapshot_graph(&cfg,parent,"parent-fp",children,&token).unwrap().is_none());
        let Admission::New(j)=Journal::admit(&cfg,child,"child-fp").unwrap() else{panic!()};
        j.snapshot_started();j.append(b"child");
        assert!(completed_snapshot_graph(&cfg,parent,"parent-fp",children,&token).unwrap().is_none());
        j.snapshot_finished(false,false);drop(j);
        let result=completed_snapshot_graph(&cfg,parent,"parent-fp",children,&token).unwrap().unwrap();
        assert_eq!(result.len(),1);assert_eq!(result[0].0,child);assert_eq!(result[0].1.retained,5);
        assert!(completed_snapshot_graph(&cfg,parent,"wrong",children,&token).unwrap().is_none());
        assert!(completed_snapshot_graph(&cfg,parent,"parent-fp",|_|vec![(child.to_owned(),"wrong".into())],&token).unwrap().is_none());
        let path=record_dir(&root(&cfg).unwrap(),child).join("output.log");
        fs::write(&path,b"bad").unwrap();
        assert!(completed_snapshot_graph(&cfg,parent,"parent-fp",children,&token).unwrap().is_none());
        assert!(snapshot_status(&cfg,child,"child-fp").is_err());
        fs::write(&path,b"child").unwrap();
        cfg.performance.command_retention_seconds=0;
        assert!(completed_snapshot_graph(&cfg,parent,"parent-fp",children,&token).unwrap().is_none());
        token.cancel();assert!(completed_snapshot_graph(&cfg,parent,"parent-fp",children,&token).is_err());
    }
    #[test]
    fn completed_workflow_batch_checks_fingerprint_output_and_activity() {
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal=true;
        cfg.performance.command_log_bytes=4096;
        let token=tokio_util::sync::CancellationToken::new();
        let key="0123456789abcdef0123456789abcdef";
        let requests=vec![(key.to_owned(),"fingerprint".to_owned())];
        assert!(completed_workflow(&cfg,&requests,&token).unwrap().is_none());
        let Admission::New(j)=Journal::admit(&cfg,key,"fingerprint").unwrap() else {panic!()};
        j.started(1);
        j.append(b"abc");
        assert!(completed_workflow(&cfg,&requests,&token).unwrap().is_none());
        j.finished(0);
        drop(j);
        assert_eq!(completed_workflow(&cfg,&requests,&token).unwrap(),Some(vec![3]));
        assert!(completed_workflow(&cfg,&[(key.to_owned(),"different".into())],&token).is_err());
        let path=record_dir(&root(&cfg).unwrap(),key).join("output.log");
        fs::write(&path,b"ab").unwrap();
        assert!(completed_workflow(&cfg,&requests,&token).is_err());
        fs::write(&path,b"abc").unwrap();
        token.cancel();
        assert!(completed_workflow(&cfg,&requests,&token).is_err());
    }
    #[test]
    fn compaction_preserves_raw_offsets_and_rejects_active_records() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal = true;
        let key = "fedcba9876543210fedcba9876543210";
        let Admission::New(j) = Journal::admit(&cfg, key, "fixture").unwrap() else {
            panic!()
        };
        let bytes = b"abcd\xff".repeat(20000);
        j.started(1);
        j.append(&bytes);
        assert!(compact(&cfg, key).is_err());
        j.finished(0);
        drop(j);
        let before = recover(&cfg, key, 65531, 64).unwrap();
        let packed = compact(&cfg, key).unwrap();
        assert_eq!(packed["compressed"], true);
        assert!(packed["stored_bytes"].as_u64().unwrap() < 100000);
        let after = recover(&cfg, key, 65531, 64).unwrap();
        assert_eq!(before["raw_base64"], after["raw_base64"]);
        assert_eq!(before["next_offset"], after["next_offset"]);
        assert_eq!(after["retained_bytes"], 100000);
        assert_eq!(compact(&cfg, key).unwrap()["already_compacted"], true);
        assert!(matches!(
            Journal::admit(&cfg, key, "fixture").unwrap(),
            Admission::Existing(_)
        ));
    }
    #[test]
    fn simultaneous_admissions_only_reserve_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal = true;
        let key = "0123456789abcdef0123456789abcdef";
        let workers = 8;
        let barrier = std::sync::Barrier::new(workers);
        let (reserved, existing) = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        // A durable receipt can outlast the short gate wait on
                        // a busy native Windows runner. Retry the documented
                        // busy result with the exact same key and fingerprint.
                        let deadline = Instant::now() + Duration::from_secs(15);
                        loop {
                            match Journal::admit(&cfg, key, "same") {
                                Err(error) if error == JOURNAL_BUSY && Instant::now() < deadline => {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                                outcome => return outcome,
                            }
                        }
                    })
                })
                .collect();
            let (mut reserved, mut existing) = (0, 0);
            for handle in handles {
                match handle.join().unwrap().expect("same-key admission failed") {
                    Admission::New(_) => reserved += 1,
                    Admission::Existing(record) => {
                        assert_eq!(record.phase, "admitted");
                        existing += 1;
                    }
                }
            }
            (reserved, existing)
        });
        assert_eq!(reserved, 1);
        assert_eq!(existing, workers - 1);
    }
    #[test]
    fn admission_duplicate_quota_and_raw_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal = true;
        cfg.performance.command_log_bytes = 8;
        cfg.performance.command_cache_bytes = 16;
        let key = "0123456789abcdef0123456789abcdef";
        let Admission::New(j) = Journal::admit(&cfg, key, "a").unwrap() else {
            panic!()
        };
        j.started(1);
        j.append(b"abcdefghi");
        assert!(matches!(
            Journal::admit(&cfg, key, "a").unwrap(),
            Admission::Existing(_)
        ));
        assert!(Journal::admit(&cfg, key, "b").is_err());
        j.finished(0);
        drop(j);
        let page = recover(&cfg, key, 2, 3).unwrap();
        assert_eq!(page["output"], "cde");
        assert_eq!(page["next_offset"], 5);
        assert_eq!(page["retained_bytes"], 8);
        assert_eq!(page["omitted_bytes_at_last_status"], 1);
        assert_eq!(page["exit_code"], 0);
    }
    #[test]
    fn uncertain_admission_is_never_replayed_and_expired_records_are_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.command_journal = true;
        cfg.performance.command_log_bytes = 1024;
        cfg.performance.command_cache_bytes = 1024;
        let key = "0123456789abcdef0123456789abcdef";
        let next = "1123456789abcdef0123456789abcdef";
        let Admission::New(j) = Journal::admit(&cfg, key, "a").unwrap() else {
            panic!()
        };
        assert!(Journal::admit(&cfg, next, "b").is_err());
        drop(j);
        assert_eq!(
            recover(&cfg, key, 0, 10).unwrap()["phase"],
            "uncertain_after_disconnect_or_crash"
        );
        assert!(matches!(
            Journal::admit(&cfg, key, "a").unwrap(),
            Admission::Existing(_)
        ));
        let path = record_dir(&root(&cfg).unwrap(), key);
        let mut record = load(&path).unwrap();
        record.updated = 0;
        save(&path, &record).unwrap();
        let Admission::New(j) = Journal::admit(&cfg, next, "b").unwrap() else {
            panic!()
        };
        assert!(recover(&cfg, key, 0, 10).is_err());
        j.finished(0);
    }
}
