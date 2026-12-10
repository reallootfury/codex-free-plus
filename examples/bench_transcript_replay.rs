//! Synthetic large-message repeat import. Time only with CodSpeed.
use clap::Parser;
use codex_free::{config::{Cli,CliCommand,default_config},context_transcripts};
use rusqlite::Connection;
use serde_json::json;
use std::io::Write;
fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    let file=root.path().join("fixture.jsonl");
    let body="Synthetic renderer diagnostic ÉTÉ exact source log 🚀 ".repeat(1800);
    let mut out=std::io::BufWriter::new(std::fs::File::create(&file).unwrap());
    for i in 0..32{
        serde_json::to_writer(&mut out,&json!({"message_id":format!("m{i}"),"role":"assistant","text":format!("{body}{i}")})).unwrap();
        out.write_all(b"\n").unwrap();
    }
    out.flush().unwrap();drop(out);
    for _ in 0..32{
        let cli=Cli::try_parse_from(["codex-free","context-history","import","--conversation","fixture","--file",file.to_str().unwrap(),"--confirm"]).unwrap();
        let Some(CliCommand::ContextHistory(args))=cli.command else{panic!("expected import")};
        context_transcripts::run(&cfg,args).unwrap();
    }
    let dir=std::fs::read_dir(cfg.memory.dir.as_ref().unwrap()).unwrap().next().unwrap().unwrap().path();
    let conn=Connection::open(dir.join("notes.sqlite3")).unwrap();
    assert_eq!(conn.query_row("SELECT count(*) FROM transcript_messages",[],|r|r.get::<_,i64>(0)).unwrap(),32);
    let mut stmt=conn.prepare("SELECT role,body FROM transcript_messages WHERE conversation='fixture' AND message_id=?1").unwrap();
    for i in 0..32{
        let (role,text):(String,String)=stmt.query_row([format!("m{i}")],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(role,"assistant");assert_eq!(text,format!("{body}{i}"));
    }
}
