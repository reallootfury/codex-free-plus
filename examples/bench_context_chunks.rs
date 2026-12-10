//! Lossless archive recovery at a restricted model-output budget.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    let state=SessionState::new();
    let body="source \"quoted\" \\ \u{0001}\t\né 中 🚀 ".repeat(220);
    assert!(body.len()<=8192);
    let notes=(0..8).map(|i|json!({"key":format!("evidence-{i}"),"value":body})).collect::<Vec<_>>();
    let result=Remember.call(json!({"scope":"archive","notes":notes}),&cfg,&state).await;
    assert!(!result.is_error,"{}",result.joined_text());
    let batch=std::env::args().any(|a|a=="--batch");
    cfg.output.max_tool_output_tokens=Some(if batch{1024}else{128});
    let rounds=if std::env::args().any(|a|a=="--full"){4}else{8};
    for _ in 0..rounds{
        if batch{
            let mut queries=(0..8).map(|i|json!({"key":format!("evidence-{i}"),"value_offset":0})).collect::<Vec<_>>();
            let mut recovered=vec![String::new();8];
            while !queries.is_empty(){
                let r=Recall.call(json!({"scope":"archive","queries":queries}),&cfg,&state).await;
                assert!(!r.is_error,"{}",r.joined_text());
                let pages:Value=serde_json::from_str(&r.joined_text()).unwrap();
                let mut next=Vec::new();
                for page in pages["pages"].as_array().unwrap(){
                    let key=page["key"].as_str().unwrap();
                    let i=key.strip_prefix("evidence-").unwrap().parse::<usize>().unwrap();
                    assert_eq!(page["value_offset"],recovered[i].len());
                    recovered[i].push_str(page["value"].as_str().unwrap());
                    if !page["next_value_offset"].is_null(){
                        next.push(json!({"key":key,"value_offset":page["next_value_offset"],"value_sha256":page["value_sha256"]}));
                    }
                }
                queries=next;
            }
            for s in recovered{assert_eq!(s,body);}
        }else{
            for i in 0..8{
                let mut args=json!({"scope":"archive","key":format!("evidence-{i}"),"value_offset":0});
                let mut recovered=String::new();
                loop{
                    let r=Recall.call(args.clone(),&cfg,&state).await;
                    assert!(!r.is_error,"{}",r.joined_text());
                    let page:Value=serde_json::from_str(&r.joined_text()).unwrap();
                    assert_eq!(page["value_offset"],recovered.len());
                    recovered.push_str(page["value"].as_str().unwrap());
                    if page["next_value_offset"].is_null(){break;}
                    args["value_offset"]=page["next_value_offset"].clone();
                    args["value_sha256"]=page["value_sha256"].clone();
                }
                assert_eq!(recovered,body);
                std::hint::black_box(recovered);
            }
        }
    }
}
