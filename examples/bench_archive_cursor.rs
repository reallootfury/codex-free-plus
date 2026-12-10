//! Compare deep OFFSET pages and indexed continuation keys, using the same
//! fixture and public recall operation. Fixture creation is included.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use rusqlite::{Connection,params};
use serde_json::{Value,json};

#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    let state=root.path().join("state");
    cfg.memory.dir=Some(state.to_string_lossy().into_owned());
    cfg.memory.archive_mib=Some(128);
    let session=SessionState::new();
    let saved=Remember.call(json!({"scope":"archive","key":"seed","value":"fixture"}),&cfg,&session).await;
    assert!(!saved.is_error,"{}",saved.joined_text());
    let dir=std::fs::read_dir(&state).unwrap().map(Result::unwrap).find(|e|e.file_name().to_string_lossy().starts_with("context-archive-v1-")).unwrap().path();
    let mut db=Connection::open(dir.join("notes.sqlite3")).unwrap();
    let tx=db.transaction().unwrap();
    {
        let mut notes=tx.prepare("INSERT INTO archive_notes(key,value,updated_at,key_fold,value_fold) VALUES(?1,?2,'fixture',?1,?2)").unwrap();
        let mut fts=tx.prepare("INSERT INTO archive_fts(rowid,key_fold,value_fold) VALUES(?1,?2,?3)").unwrap();
        for i in 0..32768 {
            let key=format!("record-{i:05}");
            notes.execute(params![key,"verified build evidence"]).unwrap();
            fts.execute(params![tx.last_insert_rowid(),key,"verified build evidence"]).unwrap();
        }
    }
    tx.commit().unwrap();drop(db);
    let cursor=std::env::args().any(|arg|arg=="--cursor");
    let mut after=format!("record-{:05}",24575);
    for page in 0..1024{
        let offset=24576+page*8;
        let args=if cursor{
            json!({"scope":"archive","after_key":after,"limit":8,"keys_only":true})
        }else{
            json!({"scope":"archive","offset":offset,"limit":8,"keys_only":true})
        };
        let r=Recall.call(args,&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
        let rows=v["notes"].as_array().unwrap();
        assert_eq!(rows.len(),8);
        for (i,row) in rows.iter().enumerate(){
            assert_eq!(row["key"],format!("record-{:05}",offset+i));
        }
        if cursor{
            after=v["next_after_key"].as_str().unwrap().to_owned();
            assert_eq!(after,format!("record-{:05}",offset+7));
        }else{
            assert_eq!(v["next_offset"],offset+8);
        }
        std::hint::black_box(v);
    }
}
