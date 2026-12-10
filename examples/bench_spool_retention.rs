//! Synthetic outage queue: bounded repetitive logs, exact replay receipts.
//! Run only under CodSpeed; includes input setup and durable queue commits.
use clap::Parser;
use codex_free::{config::{Cli,CliCommand,default_config},context_transcripts};
use rusqlite::Connection;
use serde_json::json;
fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    let input=root.path().join("fixture.jsonl");
    let body="Synthetic compiler diagnostic ÉTÉ renderer ABI exact trace 🚀\n".repeat(1000);
    let count=128i64;
    for i in 1..=count{
        std::fs::write(&input,format!("{}\n",json!({"message_id":format!("m{i}"),"role":"assistant","text":format!("{body}{i}")}))).unwrap();
        let batch=format!("batch-{i}");
        let cli=Cli::try_parse_from(["codex-free","context-history","spool-enqueue","--conversation","fixture","--batch-id",&batch,"--file",input.to_str().unwrap(),"--confirm"]).unwrap();
        let Some(CliCommand::ContextHistory(args))=cli.command else{panic!("expected history")};
        context_transcripts::run(&cfg,args).unwrap();
    }
    let dir=std::fs::read_dir(cfg.memory.dir.as_ref().unwrap()).unwrap().next().unwrap().unwrap().path();
    let path=dir.join("capture-spool.sqlite3");
    let conn=Connection::open(&path).unwrap();
    let (records,bytes):(i64,i64)=conn.query_row("SELECT count(*),sum(length(payload)) FROM spool_batches WHERE payload IS NOT NULL",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(records,count);
    println!("RETENTION_RECORDS={records} STORED_PAYLOAD_BYTES={bytes} DATABASE_BYTES={}",std::fs::metadata(path).unwrap().len());
}
