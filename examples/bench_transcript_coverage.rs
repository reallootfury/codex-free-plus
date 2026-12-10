//! Synthetic repeated-log coverage ranking benchmark, CodSpeed only.
use clap::Parser;
use codex_free::{config::{Cli,CliCommand,default_config},context_transcripts,exec_sessions::SessionState,tool::Tool,tools::recall::Recall};
use serde_json::{Value,json};
use std::io::Write;
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    let path=root.path().join("fixture.jsonl");
    let mut f=std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let unicode=std::env::args().any(|arg|arg=="--unicode-evidence");
    let body=if unicode{"renderer renderer diagnostic ÉTÉ 東京 🚀 ".repeat(1024)}
        else{"renderer renderer renderer renderer diagnostic ".repeat(1024)};
    for i in 0..32{
        serde_json::to_writer(&mut f,&json!({"message_id":format!("m{i}"),"role":"assistant",
            "text":format!("{body} {}","CFX-173")})).unwrap();
        f.write_all(b"\n").unwrap();
    }
    f.flush().unwrap();drop(f);
    let cli=Cli::try_parse_from(["codex-free","context-history","import","--conversation","fixture","--file",path.to_str().unwrap(),"--confirm"]).unwrap();
    let Some(CliCommand::ContextHistory(args))=cli.command else{panic!("expected history")};
    context_transcripts::run(&cfg,args).unwrap();
    let state=SessionState::new();
    for _ in 0..128{
        let r=Recall.call(json!({"scope":"transcript","goal":"Find CFX-173 renderer missingword","ranked":true,"coverage_ranked":true,"keys_only":!unicode,"limit":4}),&cfg,&state).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let p:Value=serde_json::from_str(&r.joined_text()).unwrap();
        let messages=p["messages"].as_array().unwrap();
        assert_eq!(messages.len(),4);
        for (i,m) in messages.iter().enumerate(){
            assert_eq!(m["message_id"],format!("m{}",31-i));
            assert_eq!(m["matched_terms"],2);
        }
    }
}
