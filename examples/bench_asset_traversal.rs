//! Repeated traversal of asset-heavy inventories; no contents of binary files are read.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::grep::Grep};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    let exts=[".PNG",".psp2dmp",".jpeg",".dylib",".dex",".wasm",".apk",".woff2"];
    for i in 0..8192{std::fs::File::create(dir.path().join(format!("asset{i:05}{}",exts[i%exts.len()]))).unwrap();}
    std::fs::write(dir.path().join("source.c"),"int NEEDLE = 0;\n").unwrap();
    let mut cfg=default_config(dir.path().to_path_buf());cfg.ignore.use_gitignore=Some(false);
    let session=SessionState::new();let args=json!({"literals":["NEEDLE"],"filesOnly":true,"workers":1,"cache_inventory":true});
    for _ in 0..64{let r=Grep.call(args.clone(),&cfg,&session).await;assert!(!r.is_error);assert_eq!(r.joined_text(),"source.c");}
}
