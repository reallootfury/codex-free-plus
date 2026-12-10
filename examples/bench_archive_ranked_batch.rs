//! Independent ranked lookups in individual calls vs one shared snapshot.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    let s=SessionState::new();
    for group in 0..8{
        let notes=(0..64).map(|i|{
            let n=group*64+i;
            json!({"key":format!("note-{n:04}"),"value":format!("unique marker-{:03} verified renderer build",n%32)})
        }).collect::<Vec<_>>();
        let r=Remember.call(json!({"scope":"archive","notes":notes}),&cfg,&s).await;
        assert!(!r.is_error,"{}",r.joined_text());
    }
    let batch=std::env::args().any(|a|a=="--batch");
    for round in 0..128{
        let queries=(0..8).map(|i|json!({"terms":[format!("marker-{:03}",(round+i)%32)],"limit":2,"keys_only":true})).collect::<Vec<_>>();
        let pages=if batch{
            let r=Recall.call(json!({"scope":"archive","queries":queries}),&cfg,&s).await;
            assert!(!r.is_error,"{}",r.joined_text());
            serde_json::from_str::<Value>(&r.joined_text()).unwrap()["pages"].as_array().unwrap().clone()
        }else{
            let mut pages=Vec::new();
            for q in &queries{
                let mut q=q.clone();q["scope"]=json!("archive");
                let r=Recall.call(q,&cfg,&s).await;
                assert!(!r.is_error,"{}",r.joined_text());
                pages.push(serde_json::from_str::<Value>(&r.joined_text()).unwrap());
            }
            pages
        };
        assert_eq!(pages.len(),8);
        for (i,p) in pages.iter().enumerate(){
            let n=(round+i)%32;
            assert_eq!(p["notes"][0]["key"],format!("note-{n:04}"));
            assert_eq!(p["notes"][1]["key"],format!("note-{:04}",n+32));
            assert_eq!(p["next_offset"],2);
        }
        std::hint::black_box(pages);
    }
}
