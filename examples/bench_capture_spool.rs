//! Synthetic source queue delivery, with deterministic setup outside the
//! per-batch enqueue path. Time only via CodSpeed; includes fixture setup.
use clap::Parser;
use codex_free::{config::{Cli,CliCommand,default_config},context_transcripts};
use rusqlite::{Connection,params};
use serde_json::json;
use sha2::{Digest,Sha256};
fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    let input=root.path().join("fixture.jsonl");
    let message=|i|json!({"message_id":format!("m-{i:05}"),"role":"user","text":format!("renderer ABI synthetic durable source message {i} é 🚀")});
    // Use typed-field order identical to the receiver's Message serializer.
    let payload=|i|format!("[{{\"message_id\":{},\"role\":\"user\",\"text\":{}}}]",message(i)["message_id"],message(i)["text"]).into_bytes();
    std::fs::write(&input,format!("{}\n",message(1))).unwrap();
    let invoke=|args:Vec<&str>|{
        let cli=Cli::try_parse_from(args).unwrap();
        let Some(CliCommand::ContextHistory(args))=cli.command else{panic!("expected context-history")};
        context_transcripts::run(&cfg,args).unwrap();
    };
    invoke(vec!["codex-free","context-history","spool-enqueue","--conversation","fixture","--batch-id","batch-1","--file",input.to_str().unwrap(),"--confirm"]);
    let dir=std::fs::read_dir(cfg.memory.dir.as_ref().unwrap()).unwrap().next().unwrap().unwrap().path();
    let mut queue=Connection::open(dir.join("capture-spool.sqlite3")).unwrap();
    let count=512i64;
    let tx=queue.transaction().unwrap();
    for i in 2..=count{
        let bytes=payload(i);
        let digest=format!("{:x}",Sha256::digest(&bytes));
        tx.execute("INSERT INTO spool_batches(conversation,sequence,batch_id,digest,records,payload) VALUES('spool:fixture',?1,?2,?3,1,?4)",
            params![i,format!("batch-{i}"),digest,bytes]).unwrap();
    }
    tx.execute("UPDATE spool_sources SET last_sequence=?1 WHERE conversation='spool:fixture'",[count]).unwrap();
    tx.commit().unwrap();drop(queue);
    for _ in 0..count/32{
        invoke(vec!["codex-free","context-history","spool-drain","--conversation","fixture","--max-batches","32","--confirm"]);
    }
    let receiver=Connection::open(dir.join("notes.sqlite3")).unwrap();
    let n:i64=receiver.query_row("SELECT count(*) FROM transcript_messages",[],|r|r.get(0)).unwrap();
    let seq:i64=receiver.query_row("SELECT max(sequence) FROM transcript_capture_batches",[],|r|r.get(0)).unwrap();
    assert_eq!(n,count);assert_eq!(seq,count);
    let queue=Connection::open(dir.join("capture-spool.sqlite3")).unwrap();
    let pending:i64=queue.query_row("SELECT count(*) FROM spool_batches WHERE payload IS NOT NULL",[],|r|r.get(0)).unwrap();
    assert_eq!(pending,0);
}
