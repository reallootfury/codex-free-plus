//! Compare repeated single-conversation parsing and atomic batch import.
//! The two variants import and replay the exact same synthetic export.
use clap::Parser;
use codex_free::{config::{Cli,CliCommand,default_config},context_transcripts};
use rusqlite::Connection;
use serde_json::json;
fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    let file=root.path().join("conversations.json");
    let mut chats=Vec::new();
    let body="renderer diagnostic verification exact source logs Unicode ÉTÉ ".repeat(40);
    for i in 0..32{
        let id=format!("chat-{i:02}");
        let mut mapping=serde_json::Map::new();
        for j in 0..8{
            mapping.insert(format!("node-{j}"),json!({"parent":if j==0{serde_json::Value::Null}else{json!(format!("node-{}",j-1))},
                "message":{"author":{"role":if j%2==0{"user"}else{"assistant"}},"content":{"content_type":"text",
                    "parts":[format!("{body} {i}:{j}")]}}}));
        }
        chats.push(json!({"id":id,"current_node":"node-7","mapping":mapping}));
    }
    std::fs::write(&file,serde_json::to_vec(&chats).unwrap()).unwrap();
    let individual=std::env::args().any(|a|a=="--individual");
    let invoke=|args:Vec<&str>|{
        let cli=Cli::try_parse_from(args).unwrap();
        let Some(CliCommand::ContextHistory(args))=cli.command else{panic!("expected context history")};
        context_transcripts::run(&cfg,args).unwrap();
    };
    for _ in 0..2{
        if individual{
            for chat in &chats{
                invoke(vec!["codex-free","context-history","import","--format","chatgpt","--conversation",chat["id"].as_str().unwrap(),"--file",file.to_str().unwrap(),"--confirm"]);
            }
        }else{
            invoke(vec!["codex-free","context-history","import-export","--all","--file",file.to_str().unwrap(),"--confirm"]);
        }
    }
    let dir=std::fs::read_dir(cfg.memory.dir.as_ref().unwrap()).unwrap().next().unwrap().unwrap().path();
    let conn=Connection::open(dir.join("notes.sqlite3")).unwrap();
    let count:i64=conn.query_row("SELECT count(*) FROM transcript_messages",[],|r|r.get(0)).unwrap();
    assert_eq!(count,256);
    let mut stmt=conn.prepare("SELECT role,body FROM transcript_messages WHERE conversation=?1 AND message_id=?2").unwrap();
    for i in 0..32{
        for j in 0..8{
            let (role,text):(String,String)=stmt.query_row([format!("chat-{i:02}"),format!("node-{j}:0")],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
            assert_eq!(role,if j%2==0{"user"}else{"assistant"});
            assert_eq!(text,format!("{body} {i}:{j}"));
        }
    }
}
