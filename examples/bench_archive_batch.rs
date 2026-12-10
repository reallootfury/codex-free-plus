//! Same logical exact-key retrieval workload via individual or batch calls.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use serde_json::{Value,json};

#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    let session=SessionState::new();
    for i in 0..64{
        let r=Remember.call(json!({"scope":"archive","key":format!("note-{i:03}"),"value":format!("verified evidence {i}")}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
    }
    let batch=std::env::args().any(|a|a=="--batch");
    for round in 0..128{
        let start=round%32;
        let keys=(start..start+32).map(|i|format!("note-{i:03}")).collect::<Vec<_>>();
        let mut actual=Vec::new();
        if batch{
            let r=Recall.call(json!({"scope":"archive","keys":keys,"limit":32,"keys_only":true}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
            let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
            assert!(v["next_offset"].is_null());
            actual.extend(v["notes"].as_array().unwrap().iter().map(|n|n["key"].as_str().unwrap().to_owned()));
        }else{
            for key in &keys{
                let r=Recall.call(json!({"scope":"archive","key":key,"keys_only":true}),&cfg,&session).await;
                assert!(!r.is_error,"{}",r.joined_text());
                let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
                assert!(v["next_offset"].is_null());
                assert_eq!(v["notes"].as_array().unwrap().len(),1);
                actual.push(v["notes"][0]["key"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(actual,keys);
        std::hint::black_box(actual);
    }
}
