//! Repeated searches against a valid, populated on-disk symbol snapshot.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::symbol_index::SymbolIndex,memory::memory_dir};
use serde_json::{Value,json};
use std::collections::BTreeMap;
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
    let root=dir.path().canonicalize().unwrap();let digest=ring::digest::digest(&ring::digest::SHA256,root.as_os_str().as_encoded_bytes());
    let hex=digest.as_ref().iter().map(|b|format!("{b:02x}")).collect::<String>();
    let state=memory_dir(&cfg);std::fs::create_dir_all(&state).unwrap();
    let path=state.join(format!("symbols-v1-{}.json",&hex[..24]));
    let mut files=BTreeMap::new();
    for i in 0..48{
        let name=format!("source{i:02}.c");let source=format!("int fixture{i};\n");std::fs::write(root.join(&name),&source).unwrap();
        let sha=ring::digest::digest(&ring::digest::SHA256,source.as_bytes()).as_ref().iter().map(|b|format!("{b:02x}")).collect::<String>();
        let symbols=(0..512).map(|j|json!({"name":format!("EngineSubsystem{i:02}_Method{j:04}_ÉΣ"),"kind":12,"line":j+1,"column":1,"container":"Engine"})).collect::<Vec<_>>();
        files.insert(name,json!({"sha256":sha,"symbols":symbols,"truncated":false}));
    }
    let bytes=serde_json::to_vec(&json!({"files":files})).unwrap();assert!(bytes.len()<4*1024*1024);std::fs::write(&path,bytes).unwrap();
    let session=SessionState::new();let positive=std::env::args().any(|a|a=="--positive");
    for i in 0..64{
        let query=if positive{format!("subsystem{:02}_method0255",i%48)}else{"not_present_needle".into()};
        let r=SymbolIndex.call(json!({"action":"search","query":query,"limit":1}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(v["total_current_matches"],if positive{1}else{0});std::hint::black_box(v);
    }
}
