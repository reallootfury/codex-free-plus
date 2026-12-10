//! Cold, uncached diagnostic classification; fixture includes realistic noise.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::analyze_log::AnalyzeLog};
use serde_json::{Value,json};
#[tokio::main(flavor="current_thread")]
async fn main(){
    let root=tempfile::tempdir().unwrap();let cfg=default_config(root.path().to_path_buf());let session=SessionState::new();
    let dense=std::env::args().any(|a|a=="--dense");
    let unique=std::env::args().any(|a|a=="--unique");
    let group=if dense{"src/main.c:42:7: error: missing\nld: error: undefined reference to foo\nwarning: unused\nThread 3 Crashed:\n"}else{"[123/456] Building CXX object src/CMakeFiles/example.dir/main.cpp.o\nordinary log output before the next diagnostic\nprogress 10%: compiling dependencies\n"};
    let bulk=if unique {(0..8192).map(|i|format!("[{i}/8192] Building CXX object src/CMakeFiles/example.dir/f{i}.cpp.o\nchecking function f{i} in compiler output\nprogress {i}: compiling dependencies\n")).collect::<String>()}else{group.repeat(8192)};
    let body=format!("ninja: build stopped: subcommand failed.\nsrc/main.c:42:7: error: missing\n{bulk}ld: error: undefined reference to foo\n");
    std::fs::write(root.path().join("fixture.log"),body).unwrap();
    let args=json!({"path":"fixture.log","cache":false});
    for _ in 0..16{
        let r=AnalyzeLog.call(args.clone(),&cfg,&session).await;assert!(!r.is_error,"{}",r.joined_text());
        let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(v["first_candidate"]["source"]["line"],42);
        assert_eq!(v["diagnostic_counts"]["compiler_error"],if dense{8193}else{1});
        assert_eq!(v["diagnostic_counts"]["linker_error"],if dense{8193}else{1});
        if dense{assert_eq!(v["diagnostic_counts"]["warning"],8192);assert_eq!(v["diagnostic_counts"]["crash"],8192);}
        std::hint::black_box(v);
    }
}
