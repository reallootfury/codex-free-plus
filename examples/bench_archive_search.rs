//! Same populated archive and FTS index in every benchmark revision.
//! Bulk fixture insertion is not a production API; retrieval uses Recall.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use rusqlite::{Connection,params};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();let mut cfg=default_config(root.path().to_path_buf());
    let state=root.path().join("state");cfg.memory.dir=Some(state.to_string_lossy().into_owned());cfg.memory.archive_mib=Some(128);
    let session=SessionState::new();
    let saved=Remember.call(json!({"scope":"archive","key":"seed","value":"initialized fixture"}),&cfg,&session).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    let dir=std::fs::read_dir(&state).unwrap().map(Result::unwrap).find(|e|e.file_name().to_string_lossy().starts_with("context-archive-v1-")).unwrap().path();
    let path=dir.join("notes.sqlite3");
    let mut db=Connection::open(&path).unwrap();let tx=db.transaction().unwrap();
    {
        let mut s=tx.prepare("INSERT INTO archive_notes(key,value,updated_at,key_fold,value_fold) VALUES(?1,?2,'fixture',?3,?4)").unwrap();
        let mut fts=tx.prepare("INSERT INTO archive_fts(rowid,key_fold,value_fold) VALUES(?1,?2,?3)").unwrap();
        let body="Review build diagnostics and preserve configuration, dependency and test verification records. ".repeat(6);
        for i in 0..8192{
            let key=format!("record-{i:05}");
            let value=format!("{body} special_marker_{i:05}");
            s.execute(params![key,value,key,value.to_lowercase()]).unwrap();
            fts.execute(params![tx.last_insert_rowid(),key,value.to_lowercase()]).unwrap();
        }
    }
    tx.commit().unwrap();drop(db);
    println!("archive_bytes={}",std::fs::metadata(&path).unwrap().len());
    let dense=std::env::args().any(|a|a=="--dense");
    let positive=dense||std::env::args().any(|a|a=="--positive");
    for i in 0..256{
        let n=(i*31+4096)%8192;
        let query=if dense{"build diagnostics".into()}else if positive{format!("SPECIAL_MARKER_{n:05}")}else{format!("absent_needle_{n:05}")};
        let r=Recall.call(json!({"scope":"archive","query":query,"limit":1,"keys_only":true}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
        let rows=v["notes"].as_array().unwrap();
        assert_eq!(rows.len(),usize::from(positive));
        if positive{assert_eq!(rows[0]["key"],if dense{"record-00000".into()}else{format!("record-{n:05}")});assert!(rows[0].get("value").is_none());}
        if dense{assert_eq!(v["next_offset"],1);}else{assert!(v["next_offset"].is_null());}std::hint::black_box(v);
    }
}
