//! Repeated ordinary working-memory recall; fixture stays below 16 KiB.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,memory::{Memory,MemoryNote,notes_bytes,save_memory},tools::recall::Recall};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
    let notes=(0..256).map(|i|(format!("note-{i:04}"),MemoryNote{value:format!("build verification marker{i:04} and issue state"),updated_at:"2026-01-01T00:00:00Z".into()})).collect();
    let memory=Memory{work_dir:cfg.work_dir.to_string_lossy().into_owned(),plan:None,notes,handoff:None};
    assert!(notes_bytes(&memory.notes)<=16_384);assert!(save_memory(&cfg,&memory));
    let session=SessionState::new();
    let exact=std::env::args().any(|arg|arg=="--exact");
    for i in 0..2048{
        let n=i%256;
        if exact {
            let key=format!("note-{n:04}");
            let r=Recall.call(json!({"scope":"working","key":key}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
            let page:serde_json::Value=serde_json::from_str(&r.joined_text()).unwrap();
            assert_eq!(page["key"],key);
            assert_eq!(page["value"],format!("build verification marker{n:04} and issue state"));
            assert!(page["next_value_offset"].is_null());
            std::hint::black_box(page);
            continue;
        }
        let r=Recall.call(json!({"query":format!("MARKER{n:04}"),"limit":1,"include_plan":false}),&cfg,&session).await;
        assert!(!r.is_error);let text=r.joined_text();assert!(text.contains(&format!("note-{n:04}: build verification marker{n:04}")));assert!(text.contains("next_offset=none"));std::hint::black_box(text);
    }
}
