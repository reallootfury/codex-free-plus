//! Populate a wide dependency graph, then update a small subset repeatedly.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::repository_index::RepositoryIndex};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());cfg.performance.repository_index=true;
    let session=SessionState::new();
    let call=|args|async{let r=RepositoryIndex.call(args,&cfg,&session).await;assert!(!r.is_error,"{}",r.joined_text());serde_json::from_str::<Value>(&r.joined_text()).unwrap()};
    let paths=(0..512).map(|i|format!("file{i:04}.c")).collect::<Vec<_>>();
    let body=(0..256).map(|i|format!("#include \"header{i:03}.h\"\n")).collect::<String>();
    for p in &paths{std::fs::write(dir.path().join(p),&body).unwrap();}
    for batch in paths.chunks(128){assert_eq!(call(json!({"action":"refresh","paths":batch})).await["changed"],batch.len());}
    for i in 0..16{
        let batch=&paths[i*8..i*8+8];
        for p in batch {std::fs::write(dir.path().join(p),format!("{body}// rev {i}\n")).unwrap();}
        assert_eq!(call(json!({"action":"refresh","paths":batch})).await["changed"],8);
    }
    let v=call(json!({"action":"dependents","query":"header255.h","limit":1})).await;
    assert_eq!(v["hits"][0]["path"],"file0000.c");assert_eq!(v["hits"][0]["line"],256);
    println!("index_bytes={}",call(json!({"action":"status"})).await["database_bytes"]);
}
