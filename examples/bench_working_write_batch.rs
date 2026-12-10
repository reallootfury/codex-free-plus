//! Equivalent working-note updates, individual transactions vs grouped 32.
use codex_free::{config::default_config,exec_sessions::SessionState,memory::load_memory,tool::Tool,tools::remember::Remember};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.memory.max_bytes=Some(128*1024);
    let session=SessionState::new();
    let batch=std::env::args().any(|a|a=="--batch");
    for group in 0..16 {
        let notes=(0..32).map(|i|json!({"key":format!("note-{:04}",group*32+i),
            "value":format!("verified build and renderer ABI result {}",group*32+i)})).collect::<Vec<_>>();
        if batch{
            let r=Remember.call(json!({"scope":"working","notes":notes}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
        }else{
            for note in notes{
                let r=Remember.call(note,&cfg,&session).await;
                assert!(!r.is_error,"{}",r.joined_text());
            }
        }
    }
    let state=load_memory(&cfg);
    assert_eq!(state.notes.len(),512);
    for i in 0..512{
        assert_eq!(state.notes[&format!("note-{i:04}")].value,format!("verified build and renderer ABI result {i}"));
    }
    std::hint::black_box(state);
}
