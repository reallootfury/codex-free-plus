//! Bounded native filesystem event journal. Events are hints, not proof
//! of freshness: callers must rescan on gaps and metadata/hash validation
//! remains authoritative. Watches are explicit, capped, and stoppable.
use crate::{
    exec_sessions::SessionState,
    tool::Tool,
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
pub struct ProjectChanges;
const CAP: usize = 2048;
const LEASE: Duration = Duration::from_secs(600);
struct Changes {
    seq: u64,
    events: VecDeque<(u64, Vec<PathBuf>, bool)>,
    last_refresh: Option<Value>,
    auto_gap: bool,
    pending_reconcile: bool,
}
struct Watch {
    _watcher: RecommendedWatcher,
    history: Arc<Mutex<Changes>>,
    id: String,
    touched: Instant,
    auto_cancel: Option<tokio_util::sync::CancellationToken>,
    reconcile: bool,
    lease_cancel: tokio_util::sync::CancellationToken,
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.lease_cancel.cancel();
        if let Some(token) = &self.auto_cancel {
            token.cancel()
        }
    }
}
static WATCHES: OnceLock<Mutex<HashMap<PathBuf, Watch>>> = OnceLock::new();
fn refresh_failed(value:&Result<Value,String>)->bool{
    match value{
        Err(_)=>true,
        Ok(v)=>v["errors"].as_array().is_some_and(|a|!a.is_empty())
            || v["refresh"].as_array().is_some_and(|a|a.iter().any(|entry|entry.get("error").is_some()||entry.get("sqlite_mirror_error").is_some())),
    }
}
fn watches() -> &'static Mutex<HashMap<PathBuf, Watch>> {
    WATCHES.get_or_init(|| Mutex::new(HashMap::new()))
}
// A gap without filenames must wake the worker too. A full channel already
// has work queued; the separate flag survives even if that send is dropped.
fn queue_refresh(h:&mut Changes,sender:&tokio::sync::mpsc::Sender<Vec<PathBuf>>,paths:&[PathBuf],gap:bool){
    if gap {h.auto_gap=true;h.pending_reconcile=true;}
    if (gap||!paths.is_empty()) && sender.try_send(paths.to_vec()).is_err(){
        h.auto_gap=true;h.pending_reconcile=true;
    }
}

// Only the explicitly enabled watcher may do this bounded repair. A gap
// remains visible: even a successful known-path repair cannot discover new
// files or establish that every filesystem event was observed.
async fn reconcile_known(cfg:&AppConfig,cancel:&tokio_util::sync::CancellationToken)->Value {
    let mut reports=Vec::new();let mut offset=0;let mut complete=!cfg.performance.repository_index;
    if cfg.performance.repository_index {
        for _ in 0..4 {
            if cancel.is_cancelled(){break;}
            let result=super::repository_index::reconcile_page(cfg,offset,cancel.child_token()).await;
            match result {
                Ok(v)=>{let next=v["next_offset"].as_u64();reports.push(v);match next{Some(n) if n>offset=>offset=n,None=>{complete=true;break;},_=>break}},
                Err(e)=>{reports.push(json!({"error":e}));break;}
            }
            // Let foreground inspections acquire scan admission between pages.
            tokio::select!{_=cancel.cancelled()=>break,_=tokio::time::sleep(Duration::from_millis(25))=>{}}
        }
    }
    let symbols=if cancel.is_cancelled(){json!({"cancelled":true})}else{
        super::symbol_index::reconcile_known(cfg,cancel).await.unwrap_or_else(|e|json!({"error":e}))
    };
    json!({"repository_pages":reports,"repository_page_scan_complete":complete,"next_offset":if complete{None}else{Some(offset)},"symbols":symbols,"scope":"Bounded known-path repair only; explicit rescan still required after event gaps."})
}

fn start(root: &Path, config: &AppConfig, automatic: bool, reconcile:bool) -> Result<Watch, String> {
    let history = Arc::new(Mutex::new(Changes {
        seq: 0,
        events: VecDeque::new(),
        last_refresh: None,
        auto_gap: false,
        pending_reconcile: false,
    }));
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Vec<PathBuf>>(64);
    let auto_cancel = automatic.then(tokio_util::sync::CancellationToken::new);
    let auto_sender = automatic.then_some(sender);
    let state_dir = crate::memory::memory_dir(config);
    let copy = history.clone();
    let scope = root.to_path_buf();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
        let mut h = copy.lock().unwrap_or_else(|e| e.into_inner());
        let (paths, gap, structural) = match event {
            Ok(e) => {
                if matches!(e.kind, notify::EventKind::Access(_)) {
                    return;
                }
                let gap = e.need_rescan()
                    || e.paths.len() > 8
                    || e.paths
                        .iter()
                        .any(|p| p.as_os_str().as_encoded_bytes().len() > 1024);
                let structural = matches!(e.kind,
                    notify::EventKind::Create(_) | notify::EventKind::Remove(_)
                    | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                    | notify::EventKind::Modify(notify::event::ModifyKind::Any)
                    | notify::EventKind::Any | notify::EventKind::Other);
                let paths = e
                    .paths
                    .into_iter()
                    .filter(|p| {
                        p.starts_with(&scope)
                            && !p.starts_with(&state_dir)
                            && p.as_os_str().as_encoded_bytes().len() <= 1024
                    })
                    .take(8)
                    .collect::<Vec<_>>();
                if paths.is_empty() && !gap {
                    return;
                }
                (paths, gap, structural)
            }
            Err(_) => (Vec::new(), true, true),
        };
        if gap || structural {
            super::directory_index::invalidate(&scope, &paths, gap);
        }
        h.seq = h.seq.saturating_add(1);
        let seq = h.seq;
        if let Some(sender) = &auto_sender {queue_refresh(&mut h,sender,&paths,gap);}
        h.events.push_back((seq, paths, gap));
        while h.events.len() > CAP {
            h.events.pop_front();
        }
    })
    .map_err(|e| e.to_string())?;
    watcher
        .watch(root, RecursiveMode::Recursive)
        .map_err(|e| e.to_string())?;
    let mut random = [0u8; 16];
    getrandom::getrandom(&mut random).map_err(|e| e.to_string())?;
    let id = random.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(cancel) = auto_cancel.clone() {
        let cfg = config.clone();
        let root = root.to_path_buf();
        let history = history.clone();
        tokio::spawn(async move {
            loop {
                let first = tokio::select! {
                    _=cancel.cancelled()=>break,
                    paths=receiver.recv()=>match paths{Some(v)=>v,None=>break},
                };
                tokio::select! {_=cancel.cancelled()=>break,_=tokio::time::sleep(Duration::from_millis(500))=>{}}
                // Rules may have changed since watch startup. The shared
                // matcher cache reuses identical contents safely.
                let matcher = crate::ignore_rules::build_ignore(&cfg);
                let mut all = std::collections::BTreeSet::new();
                let mut overflow = false;
                for path in first.into_iter().chain(
                    std::iter::from_fn(|| receiver.try_recv().ok())
                        .take(64)
                        .flatten(),
                ) {
                    if matcher.is_ignored(&path, false)
                        || path
                            .ancestors()
                            .skip(1)
                            .take_while(|p| *p != root)
                            .any(|p| matcher.is_ignored(p, true))
                    {
                        continue;
                    }
                    if let Ok(relative) = path.strip_prefix(&root) {
                        if let Some(name) = relative.to_str() {
                            if all.len() >= 128 && !all.contains(name) {
                                overflow = true;
                                continue;
                            }
                            all.insert(name.to_owned());
                        }
                    }
                }
                let paths = all.into_iter().collect::<Vec<_>>();
                let pending={let mut h=history.lock().unwrap_or_else(|e|e.into_inner());std::mem::take(&mut h.pending_reconcile)};
                if paths.is_empty() && !(reconcile&&(pending||overflow)) {continue;}
                // Drain a bounded burst in small existing refresh transactions
                // instead of dropping every path after the first sixteen.
                let mut reports=Vec::new();
                let mut failed=overflow;
                for chunk in paths.chunks(16){
                    if cancel.is_cancelled(){break;}
                    let repo=super::repository_index::refresh_known(&cfg,chunk.to_vec(),cancel.child_token()).await;
                    if cancel.is_cancelled(){break;}
                    let symbols=super::symbol_index::refresh_known(&cfg,chunk.to_vec(),&cancel).await;
                    failed|=refresh_failed(&repo)||refresh_failed(&symbols);
                    reports.push(json!({"repository":repo.unwrap_or_else(|e|json!({"error":e})),"symbols":symbols.unwrap_or_else(|e|json!({"error":e}))}));
                }
                if cancel.is_cancelled(){break;}
                let repair=if reconcile&&(pending||overflow){Some(reconcile_known(&cfg,&cancel).await)}else{None};
                if cancel.is_cancelled(){break;}
                let mut h = history.lock().unwrap_or_else(|e| e.into_inner());
                h.auto_gap |= failed;
                h.last_refresh = Some(json!({"paths":paths.len(),"batches":reports,"overflow":overflow,"gap_repair":repair}));
            }
        });
    }
    Ok(Watch {
        _watcher: watcher,
        history,
        id,
        touched: Instant::now(),
        auto_cancel,
        reconcile,
        lease_cancel:tokio_util::sync::CancellationToken::new(),
    })
}

fn expire_idle(root:&Path,id:&str,lease:Duration)->Option<Duration>{
    let mut all=watches().lock().unwrap_or_else(|e|e.into_inner());
    let watch=all.get(root)?;
    if watch.id!=id{return None;}
    let remaining=lease.saturating_sub(watch.touched.elapsed());
    if !remaining.is_zero(){return Some(remaining);}
    let expired=all.remove(root);drop(all);drop(expired);None
}
fn start_lease(root:PathBuf,id:String,cancel:tokio_util::sync::CancellationToken,lease:Duration){
    // Production start runs on spawn_blocking inside the Tokio runtime.
    // Synchronous fixture callers retain the existing opportunistic expiry.
    if let Ok(handle)=tokio::runtime::Handle::try_current(){handle.spawn(async move{
        let mut delay=lease;
        loop{
            tokio::select!{_=cancel.cancelled()=>break,_=tokio::time::sleep(delay)=>{}}
            let r=root.clone();let key=id.clone();
            match tokio::task::spawn_blocking(move||expire_idle(&r,&key,lease)).await{Ok(Some(next))=>delay=next,_=>break}
        }
    });}
}
fn call(args: Value, cfg: &AppConfig) -> Result<Value, String> {
    if !cfg.performance.filesystem_watch {
        return Err("Filesystem monitoring is disabled in performance.filesystemWatch".into());
    }
    let root = cfg.work_dir.canonicalize().map_err(|e| e.to_string())?;
    let action = args["action"].as_str().unwrap_or("poll");
    let mut all = watches().lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|_, w| w.touched.elapsed() < LEASE);
    if action == "stop" {
        return Ok(json!({"stopped":all.remove(&root).is_some()}));
    }
    if action == "start" {
        if args["auto_reconcile"]==true && args["auto_refresh"]!=true{return Err("auto_reconcile requires auto_refresh".into());}
        if !all.contains_key(&root) {
            if all.len() >= 2 {
                return Err("Two active project watchers already exist; stop one first".into());
            }
            let watch=start(&root,cfg,args["auto_refresh"]==true,args["auto_reconcile"]==true)?;
            start_lease(root.clone(),watch.id.clone(),watch.lease_cancel.clone(),LEASE);
            all.insert(root.clone(),watch);
        }
        let w = all.get_mut(&root).unwrap();
        w.touched = Instant::now();
        let h = w.history.lock().unwrap_or_else(|e| e.into_inner());
        return Ok(
            json!({"watch_id":w.id,"cursor":h.seq,"auto_refresh":w.auto_cancel.is_some(),"auto_reconcile":w.reconcile,"idle_lease_seconds":LEASE.as_secs(),"initial_rescan_required":true,"scope":"Watch active for this project. Poll with watch_id and cursor; events are hints. Stop and start to change automatic options."}),
        );
    }
    if action != "poll" {
        return Err("action must be start, poll or stop".into());
    }
    let w = all
        .get_mut(&root)
        .ok_or("No live watcher; start and rescan first")?;
    if args["watch_id"].as_str() != Some(&w.id) {
        return Err("Watch ID changed; start and rescan first".into());
    }
    let cursor = args["cursor"].as_u64().ok_or("cursor required")?;
    w.touched = Instant::now();
    let h = w.history.lock().unwrap_or_else(|e| e.into_inner());
    if cursor > h.seq {
        return Err("Cursor is ahead of current watch".into());
    }
    let matcher = crate::ignore_rules::build_ignore(cfg);
    let mut rescan = h
        .events
        .front()
        .is_some_and(|e| cursor.saturating_add(1) < e.0);
    let mut next = cursor;
    let mut events = Vec::new();
    for (seq, paths, gap) in h.events.iter().filter(|e| e.0 > cursor) {
        if events.len() >= 8 {
            break;
        }
        next = *seq;
        rescan |= *gap;
        let mut names = Vec::new();
        for path in paths {
            if let Ok(rel) = path.strip_prefix(&root) {
                let name = rel.to_string_lossy();
                if name.len() > 1024 {
                    rescan = true;
                    continue;
                }
                if matcher.is_ignored(path, false) || matcher.is_ignored(path, true) {
                    continue;
                }
                // Removed paths are valid hints; existing paths must still
                // pass scope checks. Never read files from event callbacks.
                if crate::safe_path::resolve_safe_path(&name, &root, false).is_ok() {
                    names.push(name.into_owned())
                } else {
                    rescan = true
                }
            }
        }
        if !names.is_empty() || *gap {
            events.push(json!({"cursor":seq,"paths":names,"rescan":gap}))
        }
    }
    Ok(
        json!({"watch_id":w.id,"cursor":next,"latest_cursor":h.seq,"more":next<h.seq,"rescan_required":rescan||h.auto_gap,"events":events,"auto_refresh":w.auto_cancel.is_some(),"auto_reconcile":w.reconcile,"last_auto_refresh":h.last_refresh,"scope":"Native change hints; opt-in auto refresh updates previously indexed changed paths only. Gaps require explicit rescan even after bounded repair. No automatic new-file indexing."}),
    )
}
#[async_trait]
impl Tool for ProjectChanges {
    fn name(&self) -> &'static str {
        "project_changes"
    }
    fn description(&self) -> String {
        "Start, poll or stop a bounded native filesystem watcher for the current project. Poll using watch_id and cursor. Gaps require rescan. At most two watchers; events are hints, not authoritative freshness. No automatic commands.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"action":{"enum":["start","poll","stop"]},"watch_id":{"type":"string"},"cursor":{"type":"integer","minimum":0},"auto_refresh":{"type":"boolean","description":"On start, debounce watcher events and refresh previously indexed source and symbols. Explicit opt-in."},"auto_reconcile":{"type":"boolean","description":"Requires auto_refresh. On event gaps, attempt bounded known-index repair (up to four repository pages and one symbol batch). Explicit rescan still required for discovery."},"refresh_symbols":{"type":"boolean","description":"On poll, explicitly refresh changed known symbol files if events or a gap were reported"}},"required":["action"]})
    }
    async fn call(&self, args: Value, cfg: &AppConfig, _: &SessionState) -> ToolResult {
        let refresh = args["action"] == "poll" && args["refresh_symbols"] == true;
        let copy = cfg.clone();
        match tokio::task::spawn_blocking(move || call(args, &copy)).await {
            Ok(Ok(mut v)) => {
                if refresh
                    && (v["rescan_required"] == true
                        || v["events"].as_array().is_some_and(|a| !a.is_empty()))
                {
                    let mut scoped = cfg.clone();
                    scoped.output.max_tool_output_tokens =
                        Some(4096.min(crate::output_budget::tool_output_token_budget(cfg)));
                    let r = super::symbol_index::SymbolIndex
                        .call(
                            json!({"action":"refresh_changed"}),
                            &scoped,
                            &SessionState::new(),
                        )
                        .await;
                    v["symbol_refresh"] = json!({"error":r.is_error,"result":r.joined_text()});
                }
                ToolResult::text(v.to_string())
            }
            Ok(Err(e)) => ToolResult::error(e),
            Err(e) => ToolResult::error(e.to_string()),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn gap_without_paths_wakes_worker_and_overflow_is_retained(){
        let (tx,mut rx)=tokio::sync::mpsc::channel(1);
        let mut h=Changes{seq:0,events:VecDeque::new(),last_refresh:None,auto_gap:false,pending_reconcile:false};
        queue_refresh(&mut h,&tx,&[],true);
        assert!(rx.try_recv().unwrap().is_empty());assert!(h.auto_gap&&h.pending_reconcile);
        h.pending_reconcile=false;
        queue_refresh(&mut h,&tx,&[PathBuf::from("a.c")],false);
        queue_refresh(&mut h,&tx,&[PathBuf::from("b.c")],false);
        assert_eq!(rx.try_recv().unwrap(),vec![PathBuf::from("a.c")]);assert!(h.pending_reconcile);
    }
    #[tokio::test]
    async fn bounded_gap_repair_updates_known_source_without_enrolling_new_files(){
        let root=tempfile::tempdir().unwrap();let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());cfg.memory.enabled=Some(false);cfg.performance.repository_index=true;
        std::fs::write(root.path().join("known.c"),"int old_marker;").unwrap();
        let repo=super::super::repository_index::RepositoryIndex;let session=SessionState::new();
        let first=repo.call(json!({"action":"refresh","paths":["known.c"]}),&cfg,&session).await;
        assert!(!first.is_error,"{}",first.joined_text());
        std::fs::write(root.path().join("known.c"),"int new_marker;").unwrap();
        std::fs::write(root.path().join("unseen.c"),"int new_marker;").unwrap();
        let token=tokio_util::sync::CancellationToken::new();
        let repair=reconcile_known(&cfg,&token).await;
        assert_eq!(repair["repository_page_scan_complete"],true,"{repair}");assert_eq!(repair["repository_pages"][0]["changed"],1);
        let result=repo.call(json!({"action":"search","query":"new_marker"}),&cfg,&session).await;
        let value:Value=serde_json::from_str(&result.joined_text()).unwrap();
        assert_eq!(value["hits"].as_array().unwrap().len(),1);assert_eq!(value["hits"][0]["path"],"known.c");
        token.cancel();assert!(reconcile_known(&cfg,&token).await["symbols"]["cancelled"]==true);
    }
    #[test]
    fn refresh_errors_are_not_silently_treated_as_success(){
        assert!(refresh_failed(&Ok(json!({"errors":[{"path":"x","error":"missing"}]}))));
        assert!(refresh_failed(&Ok(json!({"refresh":[{"path":"x","sqlite_mirror_error":"failed"}]}))));
        assert!(refresh_failed(&Err("failed".into())));
        assert!(!refresh_failed(&Ok(json!({"errors":[],"refresh":[{"symbols":2}]}))));
    }
    #[tokio::test]
    #[ignore = "requires installed clangd and native file events"]
    async fn auto_refresh_updates_only_previously_indexed_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir = Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index = true;
        cfg.performance.filesystem_watch = true;
        cfg.allowed_commands.push("clangd".into());
        std::fs::write(dir.path().join("known.c"), "int alpha(void){return 1;}").unwrap();
        let session = SessionState::new();
        let repo = super::super::repository_index::RepositoryIndex;
        let symbols = super::super::symbol_index::SymbolIndex;
        assert!(
            !repo
                .call(
                    json!({"action":"refresh","paths":["known.c"]}),
                    &cfg,
                    &session
                )
                .await
                .is_error
        );
        assert!(
            !symbols
                .call(
                    json!({"action":"refresh","paths":["known.c"]}),
                    &cfg,
                    &session
                )
                .await
                .is_error
        );
        let r = ProjectChanges
            .call(
                json!({"action":"start","auto_refresh":true}),
                &cfg,
                &session,
            )
            .await;
        assert!(!r.is_error, "{}", r.joined_text());
        tokio::time::sleep(Duration::from_millis(250)).await;
        std::fs::write(dir.path().join("known.c"), "int bravo(void){return 1;}").unwrap();
        std::fs::write(dir.path().join("new.c"), "int bravo(void){return 2;}").unwrap();
        let mut found = false;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let r = repo
                .call(json!({"action":"symbols","query":"bravo"}), &cfg, &session)
                .await;
            if let Ok(v) = serde_json::from_str::<Value>(&r.joined_text()) {
                if v["hits"]
                    .as_array()
                    .is_some_and(|a| a.len() == 1 && a[0]["path"] == "known.c")
                {
                    found = true;
                    break;
                }
            }
        }
        let _ = ProjectChanges
            .call(json!({"action":"stop"}), &cfg, &session)
            .await;
        assert!(found, "automatic symbol mirror did not refresh");
        let r = repo
            .call(json!({"action":"search","query":"bravo"}), &cfg, &session)
            .await;
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(v["hits"].as_array().unwrap().len(), 1);
        assert_eq!(v["hits"][0]["path"], "known.c");
    }
    #[test]
    fn real_watcher_reports_edits_and_stop() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(dir.path().to_path_buf());
        cfg.performance.filesystem_watch = true;
        let v = call(json!({"action":"start"}), &cfg).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        std::fs::write(dir.path().join("edited.c"), "int x;").unwrap();
        let args = json!({"action":"poll","watch_id":v["watch_id"],"cursor":v["cursor"]});
        let mut found = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            let r = call(args.clone(), &cfg).unwrap();
            if r["events"].to_string().contains("edited.c") {
                found = true;
                break;
            }
        }
        assert_eq!(
            call(json!({"action":"stop"}), &cfg).unwrap()["stopped"],
            true
        );
        assert!(found, "native watcher did not report fixture edit");
        let v=call(json!({"action":"start"}),&cfg).unwrap();
        let root=cfg.work_dir.canonicalize().unwrap();let id=v["watch_id"].as_str().unwrap();
        assert_eq!(expire_idle(&root,"different-id",Duration::ZERO),None);
        assert!(expire_idle(&root,id,LEASE).is_some());
        assert_eq!(expire_idle(&root,id,Duration::ZERO),None);
        assert_eq!(call(json!({"action":"stop"}),&cfg).unwrap()["stopped"],false);
    }
}
