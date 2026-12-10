//! Synthetic repeated explicit compiler dependency import. No commands executed.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::repository_index::RepositoryIndex};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());cfg.performance.repository_index=true;
    let session=SessionState::new();
    let call=|args|async{let r=RepositoryIndex.call(args,&cfg,&session).await;assert!(!r.is_error,"{}",r.joined_text());serde_json::from_str::<Value>(&r.joined_text()).unwrap()};
    let headers=(0..512).map(|i|format!("header{i:04}.h")).collect::<Vec<_>>();
    for h in &headers{std::fs::write(dir.path().join(h),"// header\n").unwrap();}
    let paths=(0..16).map(|i|format!("file{i:02}.c")).collect::<Vec<_>>();
    let manifests=paths.iter().map(|p|json!({"path":p,"depfile":format!("{p}.d"),"workdir":""})).collect::<Vec<_>>();
    for p in &paths {std::fs::write(dir.path().join(p),"int fixture;\n").unwrap();std::fs::write(dir.path().join(format!("{p}.d")),format!("fixture.o: {p} {}\n",headers.join(" "))).unwrap();}
    assert_eq!(call(json!({"action":"refresh","paths":paths})).await["changed"],16);
    let changed=std::env::args().any(|a|a=="--changed");
    for i in 0..12 {
        if changed {for p in &paths {std::fs::write(dir.path().join(format!("{p}.d")),format!("fixture.o: {p} {}\n",headers[i%2..].join(" "))).unwrap();}}
        let v=call(json!({"action":"import_compiler_deps_batch","manifests":manifests})).await;
        assert_eq!(v["imported"],16);assert_eq!(v["manifests"][0]["dependencies"],if changed {512-i%2}else{512});
    }
    assert_eq!(call(json!({"action":"compiler_affected","paths":["header0511.h"]})).await["affected"].as_array().unwrap().len(),16);
}
