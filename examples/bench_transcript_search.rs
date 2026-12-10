//! Compare equivalent literal scan and trigram retrieval of imported text.
//! Run timing only through CodSpeed.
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
    let mut out=std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let body="engineer verified build logs renderer shader audio diagnostics source files ÉTÉ. ".repeat(8);
    for i in 0..4096{
        serde_json::to_writer(&mut out,&json!({"message_id":format!("m-{i:05}"),"role":"assistant",
            "text":format!("{body} unique-marker-{i:05}")})).unwrap();
        out.write_all(b"\n").unwrap();
    }
    out.flush().unwrap();drop(out);
    let cli=Cli::try_parse_from(["codex-free","context-history","import","--conversation","fixture","--file",path.to_str().unwrap(),"--confirm"]).unwrap();
    let Some(CliCommand::ContextHistory(args))=cli.command else{panic!("expected import")};
    context_transcripts::run(&cfg,args).unwrap();
    let indexed=std::env::args().any(|a|a=="--indexed");
    let batch=std::env::args().any(|a|a=="--batch");
    let state=SessionState::new();
    let group=if batch{8}else{1};
    for start in (0..1024).step_by(group){
        let queries=(start..start+group).map(|i|{
            let n=(i*71)%4096;
            let term=format!("unique-marker-{n:05}");
            let mut q=json!({"limit":2});
            if indexed{q["terms"]=json!([term]);}else{q["query"]=json!(term);}
            q
        }).collect::<Vec<_>>();
        let mut q=if batch{json!({"queries":queries})}else{queries[0].clone()};
        q["scope"]=json!("transcript");
        let r=Recall.call(q,&cfg,&state).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let result:Value=serde_json::from_str(&r.joined_text()).unwrap();
        let pages=if batch{result["pages"].as_array().unwrap().clone()}else{vec![result]};
        assert_eq!(pages.len(),group);
        for (i,page) in pages.into_iter().enumerate(){
            let n=((start+i)*71)%4096;
            let rows=page["messages"].as_array().unwrap();
            assert_eq!(rows.len(),1);
            assert_eq!(rows[0]["message_id"],format!("m-{n:05}"));
            assert!(rows[0].get("excerpt").is_none());
            std::hint::black_box(page);
        }
    }
}
