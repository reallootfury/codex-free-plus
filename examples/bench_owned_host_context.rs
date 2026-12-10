//! Synthetic oversized prior turn; both paths verify bounded preview.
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
    let file=root.path().join("fixture.jsonl");
    std::fs::write(&file,"{\"message_id\":\"init\",\"role\":\"user\",\"text\":\"setup\"}\n").unwrap();
    let invoke=|args:Vec<&str>|{
        let cli=Cli::try_parse_from(args).unwrap();
        let Some(CliCommand::ContextHistory(args))=cli.command else{panic!("expected history")};
        context_transcripts::run(&cfg,args).unwrap();
    };
    invoke(vec!["codex-free","context-history","spool-enqueue","--conversation","setup","--batch-id","init","--file",file.to_str().unwrap(),"--confirm"]);
    let dir=std::fs::read_dir(cfg.memory.dir.as_ref().unwrap()).unwrap().next().unwrap().unwrap().path();
    let conn=Connection::open(dir.join("capture-spool.sqlite3")).unwrap();
    conn.execute_batch("CREATE TABLE host_turns(conversation TEXT NOT NULL,turn TEXT NOT NULL,model TEXT NOT NULL,state TEXT NOT NULL,user_sequence INTEGER NOT NULL,reply_sequence INTEGER,user_input_bytes INTEGER NOT NULL,reply_input_bytes INTEGER,PRIMARY KEY(conversation,turn),UNIQUE(conversation,user_sequence)) WITHOUT ROWID;
        INSERT INTO spool_sources VALUES('spool:host:fixture',2,0);").unwrap();
    if std::env::args().any(|a|a=="--fitting"){
        // Many fitting, multilingual prior turns; no actual account data.
        let text="renderer shader diagnostic: \"ready\" 🚀\n".repeat(80);
        for i in 0..24{
            let user=format!("question-{i}");
            let answer=format!("answer-{i}: {text}");
            for (seq,id,role,body) in [(2*i+1,format!("t{i}:u"),"user",user.as_str()),(2*i+2,format!("t{i}:a:0"),"assistant",answer.as_str())]{
                let payload=format!("[{{\"message_id\":{},\"role\":{},\"text\":{}}}]",json!(id),json!(role),json!(body)).into_bytes();
                let digest=format!("{:x}",Sha256::digest(&payload));
                conn.execute("INSERT INTO spool_batches VALUES('spool:host:fixture',?1,?2,?3,1,?4)",params![seq,format!("batch-{seq}"),digest,payload]).unwrap();
            }
            conn.execute("INSERT INTO host_turns VALUES('spool:host:fixture',?1,'fixture-model','completed',?2,?3,?4,?5)",
                params![format!("t{i}"),2*i+1,2*i+2,serde_json::to_vec(&json!({"role":"user","content":user})).unwrap().len()+1,
                    serde_json::to_vec(&json!({"role":"assistant","content":answer})).unwrap().len()+1]).unwrap();
        }
        conn.execute("UPDATE spool_sources SET last_sequence=48 WHERE conversation='spool:host:fixture'",[]).unwrap();
        drop(conn);
        if std::env::args().any(|a|a=="--delivered"){
            invoke(vec!["codex-free","context-history","spool-drain","--conversation","host:fixture","--max-batches","64","--confirm"]);
            let conn=Connection::open(dir.join("capture-spool.sqlite3")).unwrap();
            let count:i64=conn.query_row("SELECT count(*) FROM spool_batches WHERE conversation='spool:host:fixture' AND payload IS NULL",[],|r|r.get(0)).unwrap();
            assert_eq!(count,48);
        }
        std::fs::write(&file,"new prompt").unwrap();
        for _ in 0..96{
            invoke(vec!["codex-free","context-history","chat-preview","--conversation","fixture","--file",file.to_str().unwrap(),"--context-bytes","131072","--metadata-only"]);
        }
        return;
    }
    let prompt="older prompt";
    let answer="renderer shader source diagnostic ".repeat(7400);
    assert!(answer.len()<256*1024);
    for (seq,id,role,text) in [(1,"t:u","user",prompt),(2,"t:a:0","assistant",&answer)]{
        let payload=format!("[{{\"message_id\":{},\"role\":{},\"text\":{}}}]",json!(id),json!(role),json!(text)).into_bytes();
        let digest=format!("{:x}",Sha256::digest(&payload));
        conn.execute("INSERT INTO spool_batches VALUES('spool:host:fixture',?1,?2,?3,1,?4)",params![seq,format!("batch-{seq}"),digest,payload]).unwrap();
    }
    conn.execute("INSERT INTO host_turns VALUES('spool:host:fixture','t','fixture-model','completed',1,2,?1,?2)",
        params![serde_json::to_vec(&json!({"role":"user","content":prompt})).unwrap().len()+1,
        serde_json::to_vec(&json!({"role":"assistant","content":answer})).unwrap().len()+1]).unwrap();
    drop(conn);
    // A real project often already has a receiver archive even when
    // its most recent source-queue pairs do not fit the active budget.
    if std::env::args().any(|a|a=="--with-archive"){
        invoke(vec!["codex-free","context-history","import","--conversation","older-project","--file",file.to_str().unwrap(),"--confirm"]);
    }
    std::fs::write(&file,"new prompt").unwrap();
    for _ in 0..256{
        invoke(vec!["codex-free","context-history","chat-preview","--conversation","fixture","--file",file.to_str().unwrap(),"--context-bytes","1024"]);
    }
}
