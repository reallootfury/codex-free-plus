//! Compare current-head relevance search on a large private fixture.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    let state=root.path().join("state");
    cfg.memory.dir=Some(state.to_string_lossy().into_owned());
    let session=SessionState::new();
    let r=Remember.call(json!({"scope":"checkpoints","task":"seed","expected_id":0,"handoff":"seed"}),&cfg,&session).await;
    assert!(!r.is_error,"{}",r.joined_text());
    let path=std::fs::read_dir(&state).unwrap().filter_map(Result::ok)
        .find(|e|e.file_name().to_string_lossy().starts_with("context-archive-v1-")).unwrap().path().join("notes.sqlite3");
    let mut conn=rusqlite::Connection::open(path).unwrap();
    let tx=conn.transaction().unwrap();
    for i in 0..4096{
        let task=format!("task-{i:05}");
        let summary=format!("unique marker-{i:05} {}", "verified renderer build and tests ".repeat(18));
        tx.execute("INSERT INTO checkpoint_history(task,summary,archive_keys,updated_at) VALUES(?1,?2,'[]','now')",rusqlite::params![task,summary]).unwrap();
        let id=tx.last_insert_rowid();
        tx.execute("INSERT INTO checkpoint_heads(task,id) VALUES(?1,?2)",rusqlite::params![task,id]).unwrap();
    }
    tx.commit().unwrap();drop(conn);
    if std::env::args().any(|a|a=="--indexed"){
        let r=Remember.call(json!({"scope":"checkpoints","build_index":true}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
    }
    let dense_suffix=std::env::args().any(|a|a=="--dense-suffix");
    let history=std::env::args().any(|a|a=="--history");
    let batch=std::env::args().any(|a|a=="--batch");
    let rounds=if std::env::args().any(|a|a=="--long"){2048}else{256};
    let query=|i:usize|{
        let n=(i*71)%4096;
        let term=if dense_suffix{format!("marker-{n:05} verified")}else{format!("marker-{n:05}")};
        json!({"terms":[term],"include_history":history})
    };
    let verify=|i:usize,body:Value|{
        let n=(i*71)%4096;
        assert_eq!(body["task_matches"].as_array().unwrap().len(),1);
        assert_eq!(body["task_matches"][0]["task"],format!("task-{n:05}"));
        if history{
            assert_eq!(body["history_matches"],body["task_matches"]);
            assert_eq!(body["more_history_matches"],false);
        }
        std::hint::black_box(body);
    };
    if batch{
        for i in (0..rounds).step_by(8){
            let queries=(i..i+8).map(query).collect::<Vec<_>>();
            let r=Recall.call(json!({"scope":"context","queries":queries}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
            let body:Value=serde_json::from_str(&r.joined_text()).unwrap();
            let pages=body["pages"].as_array().unwrap();
            assert_eq!(pages.len(),8);
            for (j,page) in pages.iter().enumerate(){verify(i+j,page.clone());}
        }
        return;
    }
    for i in 0..rounds{
        let mut q=query(i);q["scope"]=json!("context");
        let r=Recall.call(q,&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let body:Value=serde_json::from_str(&r.joined_text()).unwrap();
        verify(i,body);
    }
}
