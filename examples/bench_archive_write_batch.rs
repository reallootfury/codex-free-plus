//! Equivalent durable archive checkpoint writes, single versus batched.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use serde_json::{Value,json};

#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    let session=SessionState::new();
    let batch=std::env::args().any(|a|a=="--batch");
    for round in 0..16{
        let notes=(0..32).map(|i|json!({"key":format!("note-{i:03}"),"value":format!("verified evidence {round}:{i}")})).collect::<Vec<_>>();
        if batch{
            let r=Remember.call(json!({"scope":"archive","notes":notes}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
        }else{
            for note in &notes{
                let r=Remember.call(json!({"scope":"archive","key":note["key"],"value":note["value"]}),&cfg,&session).await;
                assert!(!r.is_error,"{}",r.joined_text());
            }
        }
    }
    let r=Recall.call(json!({"scope":"archive","query":"verified evidence 15:","limit":32}),&cfg,&session).await;
    assert!(!r.is_error,"{}",r.joined_text());
    let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
    assert!(v["next_offset"].is_null());
    let notes=v["notes"].as_array().unwrap();
    assert_eq!(notes.len(),32);
    for (i,note) in notes.iter().enumerate(){
        assert_eq!(note["key"],format!("note-{i:03}"));
        assert_eq!(note["value"],format!("verified evidence 15:{i}"));
    }
    std::hint::black_box(v);
}
