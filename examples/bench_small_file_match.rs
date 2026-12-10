//! Many small source files: fixture creation plus repeated exact files-only scans.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::grep::Grep};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    for i in 0..1024{std::fs::write(dir.path().join(format!("f{i:04}.c")),format!("int fn_{i}(void) {{return {i};}}\n")).unwrap();}
    std::fs::write(dir.path().join("positive.c"),"int NEEDLE = 0;\n").unwrap();
    let cfg=default_config(dir.path().to_path_buf());let session=SessionState::new();
    let args=json!({"literals":["NEEDLE"],"filesOnly":true,"workers":1,"cache_inventory":true});
    for _ in 0..16{let r=Grep.call(args.clone(),&cfg,&session).await;assert!(!r.is_error);assert_eq!(r.joined_text(),"positive.c");}
}
