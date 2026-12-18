//! Ported from src/__tests__/memory.test.ts and
//! src/tools/__tests__/memory-tools.test.ts.
//!
//! Every test sets `config.memory.dir` to a TempDir so nothing touches the real
//! ~/.codex-free, except the pure path-computation tests for `memory_dir` which
//! do not write to disk.

use std::collections::BTreeMap;

use serde_json::json;
use tempfile::TempDir;

use codex_free::config::default_config;
use codex_free::exec_sessions::SessionState;
use codex_free::memory::{
    DEFAULT_MEMORY_MAX_BYTES, MemoryNote, load_memory, lock_path, memory_dir, memory_enabled,
    memory_max_bytes, memory_path, notes_bytes, remember, render_memory, save_plan,
};
use codex_free::tool::Tool;
use codex_free::tools::recall::{NOTHING_REMEMBERED, Recall};
use codex_free::tools::remember::Remember;
use codex_free::tools::update_plan::UpdatePlan;
use codex_free::types::{AppConfig, PlanItem, PlanState, PlanStepStatus};

const NOW: &str = "2026-01-01T00:00:00.000Z";

/// Build a config whose memory writes go into `state_dir` under `root`.
fn make_config(root: &TempDir) -> AppConfig {
    let work = root.path().join("work");
    let mut config = default_config(work);
    config.memory.dir = Some(root.path().join("state").to_string_lossy().into_owned());
    config
}

// ─── memory_dir ────────────────────────────────────────────────────────

#[test]
fn memory_dir_defaults_under_home_not_in_repo() {
    // No explicit dir: falls back to the per-project directory under home.
    let root = TempDir::new().unwrap();
    let config = default_config(root.path().join("work"));
    let dir = memory_dir(&config);
    let dir_str = dir.to_string_lossy();
    assert!(dir_str.contains(".codex-free"));
    assert!(dir_str.contains("projects"));
    // Never inside the repository being worked on.
    assert!(!dir.starts_with(&config.work_dir));
}

#[test]
fn memory_dir_keys_on_absolute_work_dir_not_name() {
    let root = TempDir::new().unwrap();
    let a = default_config(root.path().join("work"));
    let b = default_config(root.path().join("other").join("work"));
    assert_ne!(memory_dir(&a), memory_dir(&b));
}

#[test]
fn memory_dir_explicit_dir_wins() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let state = root.path().join("state");
    assert_eq!(memory_dir(&config), state);
    assert_eq!(memory_path(&config), state.join("memory.json"));
}

// ─── memory_enabled and memory_max_bytes ───────────────────────────────

#[test]
fn memory_on_unless_disabled() {
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    assert!(memory_enabled(&config));
    config.memory.enabled = Some(true);
    assert!(memory_enabled(&config));
    config.memory.enabled = Some(false);
    assert!(!memory_enabled(&config));
}

#[test]
fn byte_budget_falls_back_to_default() {
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    assert_eq!(memory_max_bytes(&config), DEFAULT_MEMORY_MAX_BYTES);
    config.memory.max_bytes = Some(64);
    assert_eq!(memory_max_bytes(&config), 64);
}

// ─── load_memory ───────────────────────────────────────────────────────

#[test]
fn load_returns_empty_when_nothing_written() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let memory = load_memory(&config);
    assert!(memory.plan.is_none());
    assert!(memory.notes.is_empty());
}

#[test]
fn load_degrades_to_empty_on_unparseable_json() {
    // A corrupt state file must not take the session down with it.
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "k", "v", NOW);
    std::fs::write(memory_path(&config), "{ not json").unwrap();
    assert!(load_memory(&config).notes.is_empty());
}

#[test]
fn load_drops_malformed_note_entries_but_keeps_good_ones() {
    // Matches the TS "drops malformed note entries but keeps the good ones":
    // load_memory parses leniently per field, so a note whose `value` is not a
    // string is skipped while the valid notes survive.
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "good", "kept", NOW);
    let raw = std::fs::read_to_string(memory_path(&config)).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    value["notes"]["bad"] = json!({ "value": 42 });
    std::fs::write(memory_path(&config), value.to_string()).unwrap();
    let loaded = load_memory(&config);
    assert_eq!(
        loaded.notes.get("good").map(|n| n.value.as_str()),
        Some("kept")
    );
    assert!(!loaded.notes.contains_key("bad"));
}

#[test]
fn load_reads_nothing_while_disabled() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "k", "v", NOW);
    let mut disabled = make_config(&root);
    disabled.memory.enabled = Some(false);
    assert!(load_memory(&disabled).notes.is_empty());
}

// ─── remember ──────────────────────────────────────────────────────────

#[test]
fn remember_stores_note_and_reports_budget() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let result = remember(
        &config,
        "why-bun",
        "Because the runtime ships a test runner.",
        NOW,
    );
    assert!(result.ok);
    assert!(result.message.contains("why-bun"));
    let note = load_memory(&config).notes.get("why-bun").cloned().unwrap();
    assert_eq!(note.value, "Because the runtime ships a test runner.");
    assert_eq!(note.updated_at, NOW);
}

#[test]
fn remember_survives_reload() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "k", "first", NOW);
    assert!(memory_path(&config).exists());
    let reloaded = make_config(&root);
    assert_eq!(
        load_memory(&reloaded).notes.get("k").unwrap().value,
        "first"
    );
}

#[test]
fn remember_replaces_existing_key() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "k", "first", NOW);
    remember(&config, "k", "second", "2026-02-02T00:00:00.000Z");
    let notes = load_memory(&config).notes;
    let keys: Vec<&String> = notes.keys().collect();
    assert_eq!(keys, vec!["k"]);
    let note = notes.get("k").unwrap();
    assert_eq!(note.value, "second");
    assert_eq!(note.updated_at, "2026-02-02T00:00:00.000Z");
}

#[test]
fn remember_empty_value_removes_key() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "k", "v", NOW);
    let result = remember(&config, "k", "   ", NOW);
    assert!(result.ok);
    assert!(result.message.contains("Removed"));
    assert!(load_memory(&config).notes.is_empty());
}

#[test]
fn remember_removing_absent_key_is_error() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let result = remember(&config, "ghost", "", NOW);
    assert!(!result.ok);
    assert!(result.message.contains("ghost"));
}

#[test]
fn remember_trims_keys() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "  spaced  ", "v", NOW);
    let notes = load_memory(&config).notes;
    let keys: Vec<&String> = notes.keys().collect();
    assert_eq!(keys, vec!["spaced"]);
}

#[test]
fn remember_over_budget_is_rejected_nothing_stored() {
    // Rejected rather than evicted.
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    config.memory.max_bytes = Some(40);
    remember(&config, "keep", "small", NOW);
    let big = "x".repeat(100);
    let result = remember(&config, "big", &big, NOW);
    assert!(!result.ok);
    assert!(result.message.contains("40-byte budget"));
    assert!(result.message.contains("keep"));
    let notes = load_memory(&config).notes;
    let keys: Vec<&String> = notes.keys().collect();
    assert_eq!(keys, vec!["keep"]);
}

#[test]
fn notes_bytes_counts_keys_and_values() {
    let mut notes: BTreeMap<String, MemoryNote> = BTreeMap::new();
    notes.insert(
        "ab".to_string(),
        MemoryNote {
            value: "cde".to_string(),
            updated_at: NOW.to_string(),
        },
    );
    assert_eq!(notes_bytes(&notes), 5);
}

// ─── save_plan ─────────────────────────────────────────────────────────

#[test]
fn save_plan_stores_plan_without_disturbing_notes() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "k", "v", NOW);
    let plan = PlanState {
        explanation: Some("why".to_string()),
        plan: vec![PlanItem {
            step: "one".to_string(),
            status: PlanStepStatus::Pending,
        }],
    };
    assert!(save_plan(&config, Some(plan)));
    let memory = load_memory(&config);
    let stored = memory.plan.unwrap();
    assert_eq!(stored.plan.len(), 1);
    assert_eq!(stored.plan[0].step, "one");
    assert_eq!(stored.plan[0].status, PlanStepStatus::Pending);
    assert_eq!(memory.notes.get("k").unwrap().value, "v");
}

#[test]
fn save_plan_returns_false_when_disabled() {
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    config.memory.enabled = Some(false);
    assert!(!save_plan(&config, None));
}

// ─── durability ────────────────────────────────────────────────────────

#[test]
fn retains_only_memory_and_stable_lock_inode() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "k", "v", NOW);
    save_plan(
        &config,
        Some(PlanState {
            explanation: None,
            plan: vec![PlanItem {
                step: "one".to_string(),
                status: PlanStepStatus::Pending,
            }],
        }),
    );
    let mut entries: Vec<String> = std::fs::read_dir(memory_dir(&config))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["memory.json".to_string(),"memory.json.lock".to_string()]);
}

#[test]
fn refuses_write_when_live_lock_held_and_recovers_after_close() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "seed", "1", NOW);
    let lock = lock_path(&config);
    let guard=std::fs::OpenOptions::new().read(true).write(true).open(&lock).unwrap();
    guard.try_lock().unwrap();
    let result = remember(&config, "raced", "2", NOW);
    assert!(!result.ok);
    assert!(load_memory(&config).notes.get("raced").is_none());
    drop(guard);
    assert!(remember(&config,"raced","2",NOW).ok);
    assert_eq!(load_memory(&config).notes.get("raced").unwrap().value, "2");
}

#[test]
fn corrupt_memory_is_not_overwritten_by_mutations() {
    let root=TempDir::new().unwrap();
    let config=make_config(&root);
    std::fs::create_dir_all(memory_dir(&config)).unwrap();
    std::fs::write(memory_path(&config),"{broken").unwrap();
    assert!(!remember(&config,"new","value",NOW).ok);
    assert!(!save_plan(&config,None));
    assert_eq!(std::fs::read_to_string(memory_path(&config)).unwrap(),"{broken");
}

#[test]
fn concurrent_notes_do_not_lose_updates() {
    let root=TempDir::new().unwrap();
    let config=make_config(&root);
    let ready=std::sync::Barrier::new(16);
    std::thread::scope(|scope|{
        for i in 0..16 {
            let config=&config;
            let ready=&ready;
            scope.spawn(move || {
                ready.wait();
                let result=remember(config,&format!("key-{i}"),"value",NOW);
                assert!(result.ok,"working note {i}: {}",result.message);
            });
        }
    });
    assert_eq!(load_memory(&config).notes.len(),16);
}

#[cfg(windows)]
#[test]
fn working_note_survives_a_transient_windows_reader() {
    use std::os::windows::fs::OpenOptionsExt;

    let root=TempDir::new().unwrap();
    let config=make_config(&root);
    assert!(remember(&config,"prior","retained",NOW).ok);
    // Permit ordinary reads and writes but prevent replacing this file
    // until the reader closes its handle.
    let blocker=std::fs::OpenOptions::new().read(true).share_mode(3)
        .open(memory_path(&config)).unwrap();
    let start=std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let writer=scope.spawn(|| {
            start.wait();
            remember(&config,"next","new value",NOW)
        });
        start.wait();
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(blocker);
        let result=writer.join().unwrap();
        assert!(result.ok,"{}",result.message);
    });
    let state=load_memory(&config);
    assert_eq!(state.notes["prior"].value,"retained");
    assert_eq!(state.notes["next"].value,"new value");
    assert_eq!(std::fs::read_dir(memory_dir(&config)).unwrap().count(),2);
}

// ─── render_memory ─────────────────────────────────────────────────────

#[test]
fn render_returns_none_when_nothing_to_hand_over() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    assert!(render_memory(&load_memory(&config)).is_none());
}

#[test]
fn render_plan_as_checklist_with_progress() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    save_plan(
        &config,
        Some(PlanState {
            explanation: Some("Porting the tools".to_string()),
            plan: vec![
                PlanItem {
                    step: "one".to_string(),
                    status: PlanStepStatus::Completed,
                },
                PlanItem {
                    step: "two".to_string(),
                    status: PlanStepStatus::InProgress,
                },
                PlanItem {
                    step: "three".to_string(),
                    status: PlanStepStatus::Pending,
                },
            ],
        }),
    );
    let rendered = render_memory(&load_memory(&config)).unwrap();
    assert!(rendered.contains("Plan in progress:"));
    assert!(rendered.contains("Porting the tools"));
    assert!(rendered.contains("[x] one"));
    assert!(rendered.contains("[~] two"));
    assert!(rendered.contains("[ ] three"));
    assert!(rendered.contains("1/3 steps completed"));
}

#[test]
fn render_notes_sorted_by_key() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    remember(&config, "zeta", "last", NOW);
    remember(&config, "alpha", "first", NOW);
    let rendered = render_memory(&load_memory(&config)).unwrap();
    let alpha = rendered.find("alpha").unwrap();
    let zeta = rendered.find("zeta").unwrap();
    assert!(alpha < zeta);
    assert!(rendered.contains("- alpha: first"));
}

#[test]
fn render_empty_plan_produces_no_plan_section() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    save_plan(
        &config,
        Some(PlanState {
            explanation: None,
            plan: vec![],
        }),
    );
    remember(&config, "k", "v", NOW);
    let rendered = render_memory(&load_memory(&config)).unwrap();
    assert!(!rendered.contains("Plan in progress"));
    assert!(rendered.contains("Notes:"));
}

// ─── remember tool ─────────────────────────────────────────────────────

#[tokio::test]
async fn remember_tool_stores_a_note() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let session = SessionState::new();
    let result = Remember
        .call(
            json!({ "key": "why-bun", "value": "The runtime ships a test runner." }),
            &config,
            &session,
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(
        load_memory(&config).notes.get("why-bun").unwrap().value,
        "The runtime ships a test runner."
    );
}

#[tokio::test]
async fn remember_tool_rejects_empty_key() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let session = SessionState::new();
    let result = Remember
        .call(json!({ "key": "  ", "value": "v" }), &config, &session)
        .await;
    assert!(result.is_error);
    assert!(result.joined_text().contains("non-empty"));
}

#[tokio::test]
async fn remember_tool_reports_over_budget_note_as_error() {
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    config.memory.max_bytes = Some(20);
    let session = SessionState::new();
    let result = Remember
        .call(
            json!({ "key": "big", "value": "x".repeat(100) }),
            &config,
            &session,
        )
        .await;
    assert!(result.is_error);
    assert!(result.joined_text().contains("budget"));
    assert!(load_memory(&config).notes.is_empty());
}

#[tokio::test]
async fn remember_tool_says_memory_disabled() {
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    config.memory.enabled = Some(false);
    let session = SessionState::new();
    let result = Remember
        .call(json!({ "key": "k", "value": "v" }), &config, &session)
        .await;
    assert!(result.is_error);
    assert!(result.joined_text().contains("disabled"));
}

// ─── recall tool ───────────────────────────────────────────────────────

#[tokio::test]
async fn recall_tool_distinguishes_fresh_start() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let session = SessionState::new();
    let result = Recall.call(json!({}), &config, &session).await;
    assert!(!result.is_error);
    assert_eq!(result.joined_text(), NOTHING_REMEMBERED);
}

#[tokio::test]
async fn recall_tool_returns_stored_note() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let session = SessionState::new();
    Remember
        .call(
            json!({ "key": "k", "value": "the note" }),
            &config,
            &session,
        )
        .await;
    let result = Recall.call(json!({}), &config, &session).await;
    assert!(result.joined_text().contains("- k: the note"));
}

#[test]
fn recall_tool_supports_optional_paging() {
    let schema = Recall.input_schema();
    assert!(schema["properties"]["query"].is_object());
    assert!(schema["properties"]["offset"].is_object());
    assert!(schema.get("required").is_none());
    assert_eq!(schema["additionalProperties"], json!(false));
}

#[tokio::test]
async fn project_handoff_survives_new_session_and_preserves_working_state() {
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    std::fs::create_dir_all(&config.work_dir).unwrap();
    config.memory.max_bytes = Some(32);
    let first = SessionState::new();
    let note = Remember.call(json!({"key":"existing","value":"keep me"}), &config, &first).await;
    assert!(!note.is_error);
    let plan = UpdatePlan.call(json!({"plan":[{"step":"verify build","status":"in_progress"}]}), &config, &first).await;
    assert!(!plan.is_error);
    let saved = Remember.call(json!({"handoff":"checkpoint marker; next verify build; archive key renderer"}), &config, &first).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    let fresh = SessionState::new();
    let recall = Recall.call(json!({}), &config, &fresh).await.joined_text();
    assert!(recall.contains("checkpoint marker"));
    assert!(recall.contains("verify build"));
    assert!(recall.contains("keep me"));
    let brief = codex_free::tools::get_agent_brief::GetAgentBrief.call(json!({}), &config, &fresh).await;
    assert!(brief.joined_text().contains("checkpoint marker"));
    let filtered = Recall.call(json!({"keys_only":true}), &config, &fresh).await;
    assert!(!filtered.joined_text().contains("checkpoint marker"));
    for bad in [json!({"handoff":null}), json!({"handoff":"x".repeat(4097)}),
        json!({"handoff":"bad\0value"}),json!({"handoff":"bad","key":"x"})] {
        assert!(Remember.call(bad, &config, &fresh).await.is_error);
    }
    assert!(load_memory(&config).handoff.unwrap().value.contains("checkpoint marker"));
    let mut other = config.clone();
    other.work_dir = root.path().join("other");
    std::fs::create_dir_all(&other.work_dir).unwrap();
    assert!(load_memory(&other).handoff.is_none());
    assert!(Remember.call(json!({"handoff":"other"}), &other, &fresh).await.is_error);
    config.memory.enabled = Some(false);
    assert!(Remember.call(json!({"handoff":"disabled"}), &config, &fresh).await.is_error);
    assert!(load_memory(&config).handoff.is_none());
    config.memory.enabled = Some(true);
    assert!(remember(&config, "existing", "updated", NOW).ok);
    assert!(load_memory(&config).handoff.is_some());
    assert!(!Remember.call(json!({"handoff":""}), &config, &fresh).await.is_error);
    assert!(load_memory(&config).handoff.is_none());
    assert!(load_memory(&config).plan.is_some());
    assert_eq!(load_memory(&config).notes["existing"].value, "updated");
}

#[tokio::test]
async fn handoff_links_restore_only_selected_evidence_and_guard_against_stale_writers(){
    use codex_free::memory::{handoff_revision,render_startup_memory};
    let root=TempDir::new().unwrap();
    let mut cfg=make_config(&root);
    std::fs::create_dir_all(&cfg.work_dir).unwrap();
    cfg.memory.max_bytes=Some(128*1024);
    let first=SessionState::new();
    let second=SessionState::new();
    let saved=Remember.call(json!({"scope":"archive","notes":[
        {"key":"selected","value":"selected evidence unique marker"},
        {"key":"unlinked","value":"unlinked evidence unique marker"}]}),&cfg,&first).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    for i in 0..30{
        assert!(remember(&cfg,&format!("old-{i:02}"),&"x".repeat(1024),"2025-01-01T00:00:00Z").ok);
    }
    assert!(remember(&cfg,"recent","recent working evidence","2026-01-01T00:00:00Z").ok);
    let saved=Remember.call(json!({"handoff":"current checkpoint","archive_keys":["selected","selected","missing"],"expected_revision":"none"}),&cfg,&first).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    let state=load_memory(&cfg);
    let revision=handoff_revision(state.handoff.as_ref());
    assert_eq!(state.handoff.as_ref().unwrap().archive_keys,vec!["missing","selected"]);
    let startup=render_startup_memory(&state).unwrap();
    assert!(startup.len()<=12*1024);
    assert!(startup.contains("current checkpoint")&&startup.contains("recent working evidence")&&startup.contains("Saved state abbreviated"));
    let brief=codex_free::tools::get_agent_brief::GetAgentBrief.call(json!({}),&cfg,&second).await.joined_text();
    assert!(brief.contains("selected evidence unique marker")&&brief.contains(&revision));
    assert!(!brief.contains("unlinked evidence unique marker"));
    let ordinary=Recall.call(json!({}),&cfg,&second).await.joined_text();
    assert!(ordinary.contains(&revision)&&ordinary.contains("Linked archive keys"));
    assert!(!ordinary.contains("selected evidence unique marker"));
    let a=Remember.call(json!({"handoff":"first update","archive_keys":["selected"],"expected_revision":revision}),&cfg,&first);
    let b=Remember.call(json!({"handoff":"second update","archive_keys":["selected"],"expected_revision":revision}),&cfg,&second);
    let (a,b)=tokio::join!(a,b);
    assert_ne!(a.is_error,b.is_error,"exactly one competing revision must succeed");
    let latest=load_memory(&cfg);
    let next_revision=handoff_revision(latest.handoff.as_ref());
    assert_ne!(revision,next_revision);
    assert!(Remember.call(json!({"handoff":"","expected_revision":revision}),&cfg,&first).await.is_error);
    assert!(Remember.call(json!({"handoff":"x","archive_keys":["x".repeat(257)]}),&cfg,&first).await.is_error);
    assert!(Remember.call(json!({"handoff":"","archive_keys":["selected"]}),&cfg,&first).await.is_error);
    assert!(Remember.call(json!({"key":"x","value":"y","archive_keys":["selected"]}),&cfg,&first).await.is_error);
    assert!(!Remember.call(json!({"scope":"archive","key":"selected","value":""}),&cfg,&first).await.is_error);
    let brief=codex_free::tools::get_agent_brief::GetAgentBrief.call(json!({}),&cfg,&second).await.joined_text();
    assert!(!brief.contains("selected evidence unique marker"));
    assert!(!Remember.call(json!({"handoff":"","expected_revision":next_revision}),&cfg,&second).await.is_error);
    assert!(load_memory(&cfg).handoff.is_none());
    assert_eq!(load_memory(&cfg).notes.len(),31);
}

#[tokio::test]
async fn named_checkpoint_history_is_atomic_project_scoped_and_recoverable(){
    let root=TempDir::new().unwrap();
    let mut cfg=make_config(&root);
    std::fs::create_dir_all(&cfg.work_dir).unwrap();
    let a=SessionState::new();let b=SessionState::new();
    let save=Remember.call(json!({"scope":"checkpoints","task":"renderer","expected_id":0,
        "handoff":"first immutable checkpoint","archive_keys":["abi-v1"],"notes":[{"key":"abi-v1","value":"original renderer evidence"}]}),&cfg,&a).await;
    assert!(!save.is_error,"{}",save.joined_text());
    let first:serde_json::Value=serde_json::from_str(&save.joined_text()).unwrap();
    let id=first["id"].as_u64().unwrap();
    let other=Remember.call(json!({"scope":"checkpoints","task":"audio","expected_id":0,"handoff":"audio independent body"}),&cfg,&b).await;
    assert!(!other.is_error,"{}",other.joined_text());
    let stale=Remember.call(json!({"scope":"checkpoints","task":"renderer","expected_id":0,
        "handoff":"stale","notes":[{"key":"abi-v1","value":"should not change"}]}),&cfg,&b).await;
    assert!(stale.is_error);
    let missing=Remember.call(json!({"scope":"checkpoints","task":"renderer","expected_id":id,
        "handoff":"missing link","archive_keys":["does-not-exist"],"notes":[{"key":"abi-v1","value":"also should not change"}]}),&cfg,&b).await;
    assert!(missing.is_error);
    let evidence=Recall.call(json!({"scope":"archive","key":"abi-v1"}),&cfg,&a).await;
    assert!(evidence.joined_text().contains("original renderer evidence"));
    let next=Remember.call(json!({"scope":"checkpoints","task":"renderer","expected_id":id,
        "handoff":"second immutable checkpoint","archive_keys":["abi-v1"]}),&cfg,&b).await;
    assert!(!next.is_error,"{}",next.joined_text());
    let next_id=serde_json::from_str::<serde_json::Value>(&next.joined_text()).unwrap()["id"].as_u64().unwrap();
    assert!(next_id>id);
    let same=Remember.call(json!({"scope":"checkpoints","task":"renderer","expected_id":next_id,
        "handoff":"second immutable checkpoint","archive_keys":["abi-v1"]}),&cfg,&b).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&same.joined_text()).unwrap()["id"],next_id);
    let fresh=SessionState::new();
    let page=Recall.call(json!({"scope":"checkpoints","task":"renderer"}),&cfg,&fresh).await;
    let page:serde_json::Value=serde_json::from_str(&page.joined_text()).unwrap();
    assert_eq!(page["checkpoints"][0]["id"],next_id);
    assert_eq!(page["next_before_id"],next_id);
    let old=Recall.call(json!({"scope":"checkpoints","task":"renderer","before_id":next_id}),&cfg,&fresh).await;
    let old:serde_json::Value=serde_json::from_str(&old.joined_text()).unwrap();
    assert_eq!(old["checkpoints"][0]["summary"],"first immutable checkpoint");
    assert!(old["next_before_id"].is_null());
    let exact=Recall.call(json!({"scope":"checkpoints","task":"renderer","checkpoint_id":id}),&cfg,&fresh).await;
    assert!(exact.joined_text().contains("first immutable checkpoint"));
    let wrong=Recall.call(json!({"scope":"checkpoints","task":"audio","checkpoint_id":id}),&cfg,&fresh).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&wrong.joined_text()).unwrap()["checkpoints"],json!([]));
    let heads=Recall.call(json!({"scope":"checkpoints","limit":8}),&cfg,&fresh).await.joined_text();
    let heads:serde_json::Value=serde_json::from_str(&heads).unwrap();
    assert_eq!(heads["checkpoints"].as_array().unwrap().len(),2);
    assert!(heads["checkpoints"][0].get("summary").is_none());
    let brief=codex_free::tools::get_agent_brief::GetAgentBrief.call(json!({}),&cfg,&fresh).await.joined_text();
    assert!(brief.contains("Named task checkpoints")&&brief.contains("\"task\":\"renderer\""));
    assert!(!brief.contains("audio independent body")&&!brief.contains("first immutable checkpoint"));
    let mut foreign=cfg.clone();foreign.work_dir=root.path().join("another");std::fs::create_dir(&foreign.work_dir).unwrap();
    let foreign_page=Recall.call(json!({"scope":"checkpoints"}),&foreign,&fresh).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&foreign_page.joined_text()).unwrap()["checkpoints"],json!([]));
    cfg.memory.enabled=Some(false);
    assert!(Recall.call(json!({"scope":"checkpoints","task":"renderer"}),&cfg,&fresh).await.is_error);
    cfg.memory.enabled=Some(true);
    assert!(Remember.call(json!({"scope":"checkpoints","task":"renderer","expected_id":id,"delete_task":true}),&cfg,&fresh).await.is_error);
    assert!(!Remember.call(json!({"scope":"checkpoints","task":"renderer","expected_id":next_id,"delete_task":true}),&cfg,&fresh).await.is_error);
    let gone=Recall.call(json!({"scope":"checkpoints","task":"renderer","checkpoint_id":id}),&cfg,&fresh).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&gone.joined_text()).unwrap()["checkpoints"],json!([]));
    let recreated=Remember.call(json!({"scope":"checkpoints","task":"renderer","expected_id":0,"handoff":"new task"}),&cfg,&fresh).await;
    assert!(serde_json::from_str::<serde_json::Value>(&recreated.joined_text()).unwrap()["id"].as_u64().unwrap()>next_id);
    assert!(Recall.call(json!({"scope":"archive","key":"abi-v1"}),&cfg,&fresh).await.joined_text().contains("original renderer evidence"));
}

#[tokio::test]
async fn working_batch_is_atomic_and_invalid_values_cannot_erase_notes(){
    let root=TempDir::new().unwrap();let mut cfg=make_config(&root);
    cfg.memory.max_bytes=Some(40);
    let s=SessionState::new();
    assert!(remember(&cfg,"keep","original",NOW).ok);
    assert!(save_plan(&cfg,Some(PlanState{explanation:None,plan:vec![PlanItem{step:"keep plan".into(),status:PlanStepStatus::Pending}]})));
    assert!(codex_free::memory::save_handoff(&cfg,"keep checkpoint",NOW).ok);
    let batch=Remember.call(json!({"scope":"working","notes":[{"key":"keep","value":"updated"},{"key":"new","value":"good"}]}),&cfg,&s).await;
    assert!(!batch.is_error,"{}",batch.joined_text());
    let state=load_memory(&cfg);
    assert_eq!(state.notes["keep"].value,"updated");
    assert_eq!(state.notes["new"].value,"good");
    assert_eq!(state.handoff.unwrap().value,"keep checkpoint");
    assert_eq!(state.plan.unwrap().plan[0].step,"keep plan");
    let before=std::fs::read(memory_path(&cfg)).unwrap();
    let over=Remember.call(json!({"scope":"working","notes":[{"key":"keep","value":"bad"},{"key":"large","value":"x".repeat(40)}]}),&cfg,&s).await;
    assert!(over.is_error);
    assert!(Remember.call(json!({"key":"keep"}),&cfg,&s).await.is_error);
    assert!(Remember.call(json!({"key":"keep","value":null}),&cfg,&s).await.is_error);
    assert_eq!(std::fs::read(memory_path(&cfg)).unwrap(),before);
    let mut foreign=cfg.clone();foreign.work_dir=root.path().join("foreign");
    assert!(load_memory(&foreign).notes.is_empty());
    assert!(Remember.call(json!({"scope":"working","notes":[{"key":"keep","value":"bad"}]}),&foreign,&s).await.is_error);
    assert!(!remember(&foreign,"keep","bad",NOW).ok);
    assert_eq!(std::fs::read(memory_path(&cfg)).unwrap(),before);
}

#[tokio::test]
async fn recall_filters_and_pages_notes_without_returning_values_when_requested(){
    let root=TempDir::new().unwrap();
    let config=make_config(&root);
    assert!(remember(&config,"alpha","Release linker",NOW).ok);
    assert!(remember(&config,"beta","Release runtime",NOW).ok);
    assert!(remember(&config,"gamma","Mac setup",NOW).ok);
    let result=Recall.call(json!({"query":"release","limit":1,"keys_only":true,"include_plan":false}),&config,&SessionState::new()).await;
    let text=result.joined_text();
    assert!(text.contains("alpha")&&text.contains("next_offset=1")&&!text.contains("Release linker")&&!text.contains("beta"),"{text}");
}

#[tokio::test]
async fn working_list_respects_budget_and_advances_only_returned_notes() {
    let root=TempDir::new().unwrap();
    let mut cfg=make_config(&root);
    cfg.output.max_tool_output_tokens=Some(128);
    let s=SessionState::new();
    for (key,value) in [("a-small","first".to_owned()),("b-large","🎮\"\\\n".repeat(300)),("c-small","last".to_owned())] {
        assert!(remember(&cfg,key,&value,NOW).ok);
    }
    assert!(save_plan(&cfg,Some(PlanState{explanation:None,plan:vec![PlanItem{step:"large plan ".repeat(100),status:PlanStepStatus::InProgress}]})));
    let mut seen=Vec::new();
    let mut offset=0;
    for _ in 0..4 {
        let result=Recall.call(json!({"scope":"working","offset":offset,"limit":32}),&cfg,&s).await;
        let text=result.joined_text();
        assert!(!result.is_error,"{text}");
        assert!(serde_json::to_vec(&json!({"content":text})).unwrap().len()<=512,"{text}");
        for key in ["a-small","b-large","c-small"] {
            if text.contains(&format!("- {key}:")) {seen.push(key);}
        }
        if text.contains("- b-large:") {
            assert!(text.contains("value omitted") && text.contains("exact key"),"{text}");
        }
        let cursor=text.rsplit_once("next_offset=").unwrap().1.trim_end_matches(')');
        if cursor=="none"{break;}
        let next=cursor.parse::<usize>().unwrap();
        assert!(next>offset);
        offset=next;
    }
    assert_eq!(seen,["a-small","b-large","c-small"]);
    let keys=Recall.call(json!({"scope":"working","keys_only":true,"include_plan":false}),&cfg,&s).await.joined_text();
    assert!(keys.contains("next_offset=none")&&keys.contains("- b-large: [")&&!keys.contains("🎮"),"{keys}");
}

#[tokio::test]
async fn ordinary_recall_preserves_checkpoint_and_explicit_recovery_under_budget() {
    let root = TempDir::new().unwrap();
    let mut cfg = make_config(&root);
    let session = SessionState::new();
    assert!(codex_free::memory::save_handoff(&cfg, "resume from verified checkpoint", NOW).ok);
    assert!(remember(&cfg, "first", "short note", NOW).ok);
    assert!(remember(&cfg, "large", &"🎮\"\\\n".repeat(500), NOW).ok);
    assert!(save_plan(&cfg, Some(PlanState { explanation: None,
        plan: vec![PlanItem { step: "large plan ".repeat(300), status: PlanStepStatus::InProgress }] })));
    cfg.output.max_tool_output_tokens = Some(128);
    let result = Recall.call(json!({}), &cfg, &session).await;
    let text = result.joined_text();
    assert!(!result.is_error, "{text}");
    assert!(serde_json::to_vec(&json!({"content":text})).unwrap().len() <= 512);
    assert!(text.contains("resume from verified checkpoint") && text.contains("Handoff revision:"), "{text}");
    assert!(text.contains("plan_only=true") && text.contains("keys_only=true"), "{text}");
    cfg.output.max_tool_output_tokens = Some(8192);
    assert_eq!(Recall.call(json!({}), &cfg, &session).await.joined_text(),
        render_memory(&load_memory(&cfg)).unwrap());
}

#[tokio::test]
async fn working_recall_all_modes_observe_same_size_replacements_and_project_scope() {
    let root = TempDir::new().unwrap();
    let cfg = make_config(&root);
    let session = SessionState::new();
    assert!(remember(&cfg, "marker", "first", NOW).ok);
    let before = Recall.call(json!({"key":"marker"}), &cfg, &session).await;
    assert!(!before.is_error);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&before.joined_text()).unwrap()["value"], "first");
    let original_len = std::fs::metadata(memory_path(&cfg)).unwrap().len();
    assert!(remember(&cfg, "marker", "other", NOW).ok);
    assert_eq!(std::fs::metadata(memory_path(&cfg)).unwrap().len(), original_len);
    let ordinary = Recall.call(json!({}), &cfg, &session).await;
    assert!(!ordinary.is_error && ordinary.joined_text().contains("marker: other"));
    let filtered = Recall.call(json!({"query":"marker","include_plan":false}), &cfg, &session).await;
    assert!(!filtered.is_error && filtered.joined_text().contains("marker: other"));
    let exact = Recall.call(json!({"key":"marker"}), &cfg, &session).await;
    assert!(!exact.is_error);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&exact.joined_text()).unwrap()["value"], "other");
    let mut wrong = cfg.clone();
    wrong.work_dir = root.path().join("other-work");
    assert!(Recall.call(json!({"key":"marker"}), &wrong, &session).await.is_error);
    assert_eq!(Recall.call(json!({}), &wrong, &session).await.joined_text(), NOTHING_REMEMBERED);
    std::fs::remove_file(memory_path(&cfg)).unwrap();
    assert!(Recall.call(json!({"key":"marker"}), &cfg, &session).await.is_error);
    assert_eq!(Recall.call(json!({}), &cfg, &session).await.joined_text(), NOTHING_REMEMBERED);
}

#[tokio::test]
async fn working_handoff_pages_recover_full_checkpoint_and_reject_changed_versions() {
    use codex_free::memory::{handoff_revision, save_handoff_checked};
    let root = TempDir::new().unwrap();
    let mut cfg = make_config(&root);
    cfg.output.max_tool_output_tokens = Some(128);
    let session = SessionState::new();
    let summary = "é🎮 \"quoted\"\\\n".repeat(180);
    let keys = vec!["linked-🎮".to_string(), "second".to_string()];
    assert!(save_handoff_checked(&cfg, &summary, NOW, keys.clone(), Some("none")).ok);
    let state = load_memory(&cfg);
    let revision = handoff_revision(state.handoff.as_ref());
    let ordinary = Recall.call(json!({}), &cfg, &session).await;
    assert!(ordinary.is_error && ordinary.joined_text().contains("handoff_only=true"));
    let mut args = json!({"scope":"working","handoff_only":true,"value_offset":0});
    let mut collected = String::new();
    let mut first = None;
    let mut pages = 0;
    loop {
        let result = Recall.call(args.clone(), &cfg, &session).await;
        let text = result.joined_text();
        assert!(!result.is_error, "{text}");
        assert!(serde_json::to_vec(&json!({"content":text})).unwrap().len() <= 512);
        let page: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(page["key"], "handoff");
        assert_eq!(page["value_offset"], collected.len());
        collected.push_str(page["value"].as_str().unwrap());
        pages += 1;
        assert!(pages < 128);
        if first.is_none() { first = Some(page.clone()); }
        if page["next_value_offset"].is_null() { break; }
        args["value_offset"] = page["next_value_offset"].clone();
        args["value_sha256"] = page["value_sha256"].clone();
    }
    assert!(pages > 1);
    let restored: serde_json::Value = serde_json::from_str(&collected).unwrap();
    assert_eq!(restored, json!({"value":summary,"updated_at":NOW,"archive_keys":keys,"handoff_revision":revision}));
    let first = first.unwrap();
    assert!(save_handoff_checked(&cfg, &summary, NOW, vec!["changed-link".into()], Some(&revision)).ok);
    let stale = Recall.call(json!({"handoff_only":true,"value_offset":first["next_value_offset"],"value_sha256":first["value_sha256"]}), &cfg, &session).await;
    assert!(stale.is_error && stale.joined_text().contains("version mismatch"));
    for bad in [json!({"handoff_only":false}),json!({"handoff_only":true,"key":"handoff"}),json!({"handoff_only":true,"plan_only":true}),json!({"handoff_only":true,"keys_only":true}),json!({"handoff_only":true,"scope":"archive"}),json!({"handoff_only":true,"scope":"context"})] {
        assert!(Recall.call(bad, &cfg, &session).await.is_error);
    }
    assert!(codex_free::memory::save_handoff(&cfg, "", NOW).ok);
    assert!(Recall.call(json!({"handoff_only":true}), &cfg, &session).await.is_error);
    cfg.memory.enabled = Some(false);
    assert!(Recall.call(json!({"handoff_only":true}), &cfg, &session).await.joined_text().contains("disabled"));
}

#[tokio::test]
async fn working_recall_recovers_large_notes_and_plans_without_mixing_versions() {
    let root = TempDir::new().unwrap();
    let mut cfg = make_config(&root);
    cfg.output.max_tool_output_tokens = Some(256);
    let session = SessionState::new();
    let note = "é🎮 \"quoted\"\n".repeat(260);
    let plan = PlanState {
        explanation: None,
        plan: vec![PlanItem { step: note.clone(), status: PlanStepStatus::InProgress }],
    };
    assert!(remember(&cfg, "large", &note, NOW).ok);
    assert!(save_plan(&cfg, Some(plan.clone())));

    for (selector, original) in [
        (json!({"key":"large"}), note),
        (json!({"plan_only":true}), serde_json::to_string(&plan).unwrap()),
    ] {
        let mut args = selector;
        args["scope"] = json!("working");
        let mut collected = String::new();
        let mut pages = 0;
        loop {
            let result = Recall.call(args.clone(), &cfg, &session).await;
            assert!(!result.is_error, "{}", result.joined_text());
            let page: serde_json::Value = serde_json::from_str(&result.joined_text()).unwrap();
            assert_eq!(page["value_offset"], collected.len());
            collected.push_str(page["value"].as_str().unwrap());
            pages += 1;
            assert!(pages < 50);
            if page["next_value_offset"].is_null() {
                break;
            }
            args["value_offset"] = page["next_value_offset"].clone();
            args["value_sha256"] = page["value_sha256"].clone();
        }
        assert!(pages > 1);
        assert_eq!(collected, original);
    }

    let result = Recall.call(json!({"key":"large"}), &cfg, &session).await;
    let first: serde_json::Value = serde_json::from_str(&result.joined_text()).unwrap();
    assert!(remember(&cfg, "large", "changed", NOW).ok);
    let mut continuation = json!({"key":"large","value_offset":0,"value_sha256":first["value_sha256"]});
    let changed = Recall.call(continuation.clone(), &cfg, &session).await;
    assert!(changed.is_error && changed.joined_text().contains("version mismatch"));
    continuation["include_plan"] = json!(false);
    assert!(Recall.call(continuation, &cfg, &session).await.is_error);
    assert!(Recall.call(json!({"scope":"archive","plan_only":true}), &cfg, &session).await.is_error);
}

#[test]
fn brief_prioritizes_active_plan_and_notes_over_long_completed_steps() {
    let root = TempDir::new().unwrap();
    let cfg = make_config(&root);
    assert!(remember(&cfg, "resume-detail", "critical working note", NOW).ok);
    let mut plan = vec![PlanItem {
        step: "old detail 🎮".repeat(2000),
        status: PlanStepStatus::Completed,
    }];
    plan.push(PlanItem { step: "verify current work".into(), status: PlanStepStatus::InProgress });
    plan.push(PlanItem { step: "then publish changes".into(), status: PlanStepStatus::Pending });
    assert!(save_plan(&cfg, Some(PlanState { explanation: None, plan })));

    let startup = codex_free::memory::render_startup_memory(&load_memory(&cfg)).unwrap();
    assert!(startup.len() <= 12 * 1024);
    assert!(startup.contains("[~] verify current work"));
    assert!(startup.contains("[ ] then publish changes"));
    assert!(startup.contains("1/3 steps completed"));
    assert!(startup.contains("plan_only=true"));
    assert!(startup.contains("critical working note"));
}

#[tokio::test]
async fn recall_tool_reports_when_disabled() {
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    config.memory.enabled = Some(false);
    let session = SessionState::new();
    let result = Recall.call(json!({}), &config, &session).await;
    assert!(!result.is_error);
    assert!(result.joined_text().contains("disabled"));
}

#[tokio::test]
async fn explicit_archive_scope_survives_fresh_sessions_without_loading_working_notes(){
    let root=TempDir::new().unwrap();let mut config=make_config(&root);
    std::fs::create_dir_all(&config.work_dir).unwrap();
    let session=SessionState::new();
    let r=Remember.call(json!({"scope":"archive","key":"renderer","value":"verified ABI marker"}),&config,&session).await;
    assert!(!r.is_error,"{}",r.joined_text());
    assert!(load_memory(&config).notes.is_empty());
    let fresh=SessionState::new();
    let active=Recall.call(json!({}),&config,&fresh).await;
    assert!(!active.joined_text().contains("ABI marker"));
    let saved=Recall.call(json!({"scope":"archive","query":"ABI marker"}),&config,&fresh).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    let v:serde_json::Value=serde_json::from_str(&saved.joined_text()).unwrap();
    assert_eq!(v["notes"][0]["key"],"renderer");assert_eq!(v["notes"][0]["value"],"verified ABI marker");
    let bad=Remember.call(json!({"scope":"archive","key":"renderer"}),&config,&fresh).await;assert!(bad.is_error);
    let exact=Recall.call(json!({"scope":"archive","key":"renderer","keys_only":true}),&config,&fresh).await;
    let v:serde_json::Value=serde_json::from_str(&exact.joined_text()).unwrap();assert_eq!(v["notes"][0]["bytes"],19);assert!(v["notes"][0].get("value").is_none());
    let batch=Recall.call(json!({"scope":"archive","keys":["missing","renderer","renderer"]}),&config,&fresh).await;
    assert!(!batch.is_error,"{}",batch.joined_text());
    let v:serde_json::Value=serde_json::from_str(&batch.joined_text()).unwrap();
    assert_eq!(v["notes"].as_array().unwrap().len(),1);
    assert_eq!(v["notes"][0]["value"],"verified ABI marker");
    assert!(v["next_offset"].is_null());
    assert!(Recall.call(json!({"keys":["renderer"]}),&config,&fresh).await.is_error);
    let saved=Remember.call(json!({"scope":"archive","notes":[{"key":"renderer","value":"updated marker"},{"key":"build","value":"verified build"}]}),&config,&fresh).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    let result=Recall.call(json!({"scope":"archive","keys":["build","renderer"]}),&config,&fresh).await;
    let v:serde_json::Value=serde_json::from_str(&result.joined_text()).unwrap();
    assert_eq!(v["notes"][0]["value"],"verified build");
    assert_eq!(v["notes"][1]["value"],"updated marker");
    assert!(Remember.call(json!({"notes":[{"key":"bad","value":"bad"}]}),&config,&fresh).await.is_error);
    assert!(Remember.call(json!({"scope":"archive","key":"bad","value":"bad","notes":[{"key":"x","value":"x"}]}),&config,&fresh).await.is_error);
    config.memory.archive_mib=Some(0);
    assert!(Recall.call(json!({"scope":"archive"}),&config,&fresh).await.is_error);
    config.memory.archive_mib=None;
    assert!(!Remember.call(json!({"scope":"archive","key":"renderer","value":""}),&config,&fresh).await.is_error);
    let removed=Recall.call(json!({"scope":"archive","key":"renderer"}),&config,&fresh).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&removed.joined_text()).unwrap()["notes"],json!([]));
}

// ─── update_plan persistence ───────────────────────────────────────────

#[tokio::test]
async fn archive_reconciliation_tools_reject_mixed_scopes_and_stale_guards(){
    let root=TempDir::new().unwrap();
    let cfg=make_config(&root);
    std::fs::create_dir_all(&cfg.work_dir).unwrap();
    let session=SessionState::new();
    let notes=json!([{"key":"shared","value":"initial"}]);
    let initial=Remember.call(json!({"scope":"archive","notes":notes,"expected_values":{"shared":"none"}}),&cfg,&session).await;
    assert!(!initial.is_error,"{}",initial.joined_text());
    let inventory=Recall.call(json!({"scope":"archive","manifest":true}),&cfg,&session).await;
    assert!(!inventory.is_error,"{}",inventory.joined_text());
    let manifest:serde_json::Value=serde_json::from_str(&inventory.joined_text()).unwrap();
    assert!(manifest["notes"][0].get("value").is_none());
    let hash=manifest["notes"][0]["value_sha256"].clone();
    let selected=Recall.call(json!({"scope":"archive","manifest":true,"keys":["missing","shared","shared"],"limit":1}),&cfg,&session).await;
    assert!(!selected.is_error,"{}",selected.joined_text());
    assert_eq!(serde_json::from_str::<serde_json::Value>(&selected.joined_text()).unwrap(),manifest);
    let grouped=Recall.call(json!({"scope":"archive","queries":[{"manifest":true,"keys":["shared"]},{"manifest":true,"keys":["absent"]}]}),&cfg,&session).await;
    assert!(!grouped.is_error,"{}",grouped.joined_text());
    let grouped:serde_json::Value=serde_json::from_str(&grouped.joined_text()).unwrap();
    assert_eq!(grouped["pages"][0],manifest);
    assert_eq!(grouped["pages"][1]["notes"],json!([]));
    assert!(Recall.call(json!({"scope":"archive","keys":["shared"],"after_key":""}),&cfg,&session).await.is_error);
    let update=Remember.call(json!({"scope":"archive","notes":[{"key":"shared","value":"new"}],"expected_values":{"shared":hash}}),&cfg,&session).await;
    assert!(!update.is_error,"{}",update.joined_text());
    for args in [
        json!({"scope":"archive","notes":notes,"expected_values":{"shared":hash}}),
        json!({"scope":"working","notes":notes,"expected_values":{"shared":"none"}}),
        json!({"scope":"checkpoints","task":"x","handoff":"x","expected_id":0,"notes":notes,"expected_values":{"shared":"none"}}),
        json!({"scope":"archive","notes":notes,"expected_values":{"shared":"none"},"key":"other"}),
    ]{assert!(Remember.call(args,&cfg,&session).await.is_error);}
    for args in [json!({"manifest":true}),json!({"scope":"archive","manifest":false}),json!({"scope":"archive","manifest":true,"query":"shared"})]{
        assert!(Recall.call(args,&cfg,&session).await.is_error);
    }
    let actual=Recall.call(json!({"scope":"archive","key":"shared"}),&cfg,&session).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&actual.joined_text()).unwrap()["notes"][0]["value"],"new");
}

#[tokio::test]
async fn archive_known_values_compare_is_complete_compact_and_guarded(){
    use sha2::{Digest,Sha256};
    let root=TempDir::new().unwrap();
    let mut cfg=make_config(&root);
    std::fs::create_dir_all(&cfg.work_dir).unwrap();
    cfg.output.max_tool_output_tokens=Some(8192);
    let session=SessionState::new();
    let digest=|s:&str|format!("{:x}",Sha256::digest(s.as_bytes()));
    let known=json!({"equal":digest("ÉTÉ"),"changed":digest("old"),"missing":digest("lost"),"absent":"none","new":"none"});
    let request=json!({"scope":"archive","manifest":true,"known_values":known});
    let empty=Recall.call(request.clone(),&cfg,&session).await;
    assert!(!empty.is_error,"{}",empty.joined_text());
    let empty:serde_json::Value=serde_json::from_str(&empty.joined_text()).unwrap();
    assert_eq!(empty,json!({"scope":"archive","compared":5,"unchanged":2,"differences":{"equal":"none","changed":"none","missing":"none"}}));
    let stored=Remember.call(json!({"scope":"archive","notes":[{"key":"equal","value":"ÉTÉ"},{"key":"changed","value":"current"},{"key":"new","value":"destination only"}]}),&cfg,&session).await;
    assert!(!stored.is_error,"{}",stored.joined_text());
    let expected=json!({"scope":"archive","compared":5,"unchanged":2,"differences":{"changed":digest("current"),"missing":"none","new":digest("destination only")}});
    let actual=Recall.call(request.clone(),&cfg,&session).await;
    assert!(!actual.is_error,"{}",actual.joined_text());
    assert_eq!(serde_json::from_str::<serde_json::Value>(&actual.joined_text()).unwrap(),expected);
    let group=Recall.call(json!({"scope":"archive","queries":[{"manifest":true,"known_values":known},{"manifest":true,"keys":["equal"]}]}),&cfg,&session).await;
    assert!(!group.is_error,"{}",group.joined_text());
    let group:serde_json::Value=serde_json::from_str(&group.joined_text()).unwrap();
    assert_eq!(group["pages"][0],expected);
    assert_eq!(group["pages"][1]["notes"][0]["value_sha256"],digest("ÉTÉ"));
    for args in [
        json!({"scope":"archive","manifest":true,"known_values":{}}),
        json!({"scope":"archive","manifest":true,"known_values":{" equal":"none"}}),
        json!({"scope":"archive","manifest":true,"known_values":{"equal":"BAD"}}),
        json!({"scope":"archive","manifest":true,"known_values":{"equal":null}}),
        json!({"scope":"archive","manifest":true,"known_values":known,"limit":1}),
        json!({"scope":"archive","known_values":known}),
        json!({"scope":"working","manifest":true,"known_values":known}),
        json!({"scope":"archive","queries":[{"known_values":known}]}),
        json!({"scope":"context","queries":[{"manifest":true,"known_values":known}]}),
    ]{assert!(Recall.call(args,&cfg,&session).await.is_error);}
    // An intervening destination edit cannot be overwritten by a stale
    // comparison receipt; the existing guarded write remains authoritative.
    let saved=Remember.call(json!({"scope":"archive","key":"changed","value":"later"}),&cfg,&session).await;
    assert!(!saved.is_error);
    let stale=Remember.call(json!({"scope":"archive","notes":[{"key":"changed","value":"old"},{"key":"missing","value":"lost"}],"expected_values":{"changed":expected["differences"]["changed"],"missing":"none"}}),&cfg,&session).await;
    assert!(stale.is_error);
    let absent=Recall.call(json!({"scope":"archive","manifest":true,"known_values":{"missing":"none","changed":digest("later")}}),&cfg,&session).await;
    assert!(!absent.is_error);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&absent.joined_text()).unwrap()["unchanged"],2);
    cfg.output.max_tool_output_tokens=Some(128);
    let large=Recall.call(json!({"scope":"archive","manifest":true,"known_values":{("x".repeat(256)):digest("missing"),("y".repeat(256)):digest("missing")}}),&cfg,&session).await;
    assert!(large.is_error,"Must fail rather than silently omit differences");
    cfg.memory.archive_mib=Some(0);
    assert!(Recall.call(request,&cfg,&session).await.is_error);
}

#[tokio::test]
async fn update_plan_set_in_one_session_recalled_in_next() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let session = SessionState::new();
    UpdatePlan
        .call(
            json!({
                "explanation": "Porting the tools",
                "plan": [
                    { "step": "port apply_patch", "status": "completed" },
                    { "step": "port exec_command", "status": "in_progress" }
                ]
            }),
            &config,
            &session,
        )
        .await;

    // A different session state entirely: nothing is carried over in memory.
    let fresh = SessionState::new();
    let recalled = Recall.call(json!({}), &config, &fresh).await.joined_text();
    assert!(recalled.contains("Porting the tools"));
    assert!(recalled.contains("[x] port apply_patch"));
    assert!(recalled.contains("[~] port exec_command"));
    assert!(recalled.contains("1/2 steps completed"));
}

#[tokio::test]
async fn update_plan_rejected_plan_not_persisted() {
    let root = TempDir::new().unwrap();
    let config = make_config(&root);
    let session = SessionState::new();
    let result = UpdatePlan
        .call(
            json!({
                "plan": [
                    { "step": "one", "status": "in_progress" },
                    { "step": "two", "status": "in_progress" }
                ]
            }),
            &config,
            &session,
        )
        .await;
    assert!(result.is_error);
    assert!(load_memory(&config).plan.is_none());
}

#[tokio::test]
async fn update_plan_unwritable_state_does_not_fail_call() {
    // Best effort by design: a plan the model can see is worth more than one
    // that failed to persist. Memory disabled stands in for an unwritable store.
    let root = TempDir::new().unwrap();
    let mut config = make_config(&root);
    config.memory.enabled = Some(false);
    let session = SessionState::new();
    let result = UpdatePlan
        .call(
            json!({ "plan": [{ "step": "one", "status": "pending" }] }),
            &config,
            &session,
        )
        .await;
    assert!(!result.is_error);
    assert!(result.joined_text().contains("[ ] one"));
}
