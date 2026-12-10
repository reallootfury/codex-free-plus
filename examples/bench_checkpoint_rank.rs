//! Repeated historical checkpoint ranking on bounded synthetic records.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use rusqlite::{Connection,params};
use serde_json::{Value,json};
#[tokio::main(flavor="current_thread")]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    let state=root.path().join("state");
    cfg.memory.dir=Some(state.to_string_lossy().into_owned());
    cfg.memory.archive_mib=Some(64);
    let session=SessionState::new();
    let saved=Remember.call(json!({"scope":"checkpoints","task":"seed","expected_id":0,"handoff":"initial fixture"}),&cfg,&session).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    let dir=std::fs::read_dir(&state).unwrap().map(Result::unwrap).find(|e|e.file_name().to_string_lossy().starts_with("context-archive-v1-")).unwrap().path();
    let mut db=Connection::open(dir.join("notes.sqlite3")).unwrap();
    let tx=db.transaction().unwrap();
    {
        let mut insert=tx.prepare("INSERT INTO checkpoint_history(task,summary,archive_keys,updated_at) VALUES(?1,?2,'[]','fixture')").unwrap();
        let unicode=std::env::args().any(|a|a=="--unicode");
        let line=if unicode{"Renderer allocator Verified graphics revision snapshot command memory ÉTÉ Καλημέρα. "}else{"Renderer allocator Verified graphics revision snapshot command memory. "};
        for i in 0..1024{
            let mut body=line.repeat(32);
            if i%2==0{body=body.to_lowercase();}
            body.push_str(&format!(" marker-{i:05}"));
            insert.execute(params![format!("task-{i:05}"),body]).unwrap();
        }
    }
    tx.commit().unwrap();drop(db);
    for i in 0..32{
        let n=(i*31+123)%1024;
        let r=Recall.call(json!({"scope":"checkpoints","terms":["allocator","verified",format!("marker-{n:05}"),"graphics","revision","snapshot","command","memory"],"limit":4}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let result:Value=serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(result["matches"][0]["task"],format!("task-{n:05}"));
        assert_eq!(result["matches"][0]["score"],8);
        std::hint::black_box(result);
    }
}
