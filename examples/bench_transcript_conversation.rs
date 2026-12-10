//! Sparse, old conversation retrieval amid a large cross-chat archive.
//! Measure using CodSpeed only. The fixture and expected rows are identical
//! before/after the query-planner optimization.
use clap::Parser;
use codex_free::{config::{Cli,CliCommand,default_config},context_transcripts,exec_sessions::SessionState,tool::Tool,tools::recall::Recall};
use serde_json::{Value,json};
use std::io::Write;
fn populate(cfg:&codex_free::types::AppConfig,root:&std::path::Path,conversation:&str,count:usize){
    let file=root.join("fixture.jsonl");
    let mut out=std::io::BufWriter::new(std::fs::File::create(&file).unwrap());
    for i in 0..count{
        serde_json::to_writer(&mut out,&json!({"message_id":format!("m-{i:05}"),"role":"assistant",
            "text":format!("renderer verified shader ABI context capture source record {i}")})).unwrap();
        out.write_all(b"\n").unwrap();
    }
    out.flush().unwrap();drop(out);
    let cli=Cli::try_parse_from(["codex-free","context-history","import","--conversation",conversation,
        "--file",file.to_str().unwrap(),"--confirm"]).unwrap();
    let Some(CliCommand::ContextHistory(args))=cli.command else{panic!("expected import")};
    context_transcripts::run(cfg,args).unwrap();
}
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    populate(&cfg,root.path(),"old-thread",64);
    populate(&cfg,root.path(),"unrelated-newer-thread",8192);
    let state=SessionState::new();
    for _ in 0..256{
        let queries=(0..8).map(|i|if i%2==0{
            json!({"conversation":"old-thread","limit":4})
        }else{json!({"conversation":"old-thread","query":"renderer","limit":4})}).collect::<Vec<_>>();
        let result=Recall.call(json!({"scope":"transcript","queries":queries}),&cfg,&state).await;
        assert!(!result.is_error,"{}",result.joined_text());
        let page:Value=serde_json::from_str(&result.joined_text()).unwrap();
        let pages=page["pages"].as_array().unwrap();assert_eq!(pages.len(),8);
        for p in pages{
            let rows=p["messages"].as_array().unwrap();assert_eq!(rows.len(),4);
            for (i,r) in rows.iter().enumerate(){
                assert_eq!(r["conversation"],"old-thread");
                assert_eq!(r["message_id"],format!("m-{:05}",63-i));
            }
        }
        std::hint::black_box(page);
    }
}
