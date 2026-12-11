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
    let indexed=std::env::args().any(|a|a=="--indexed");
    if indexed{
        let r=Remember.call(json!({"scope":"checkpoints","build_index":true}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
    }
    let sparse=std::env::args().any(|a|a=="--sparse");
    let rounds=if indexed{256}else{32};
    let query=|i:usize|{
        let n=(i*31+123)%1024;
        if sparse{return json!({"terms":[format!("marker-{n:05}")],"limit":4});}
        json!({"terms":["allocator","verified",format!("marker-{n:05}"),"graphics","revision","snapshot","command","memory"],"limit":4})
    };
    let verify=|i:usize,result:&Value|{
        let n=(i*31+123)%1024;
        assert_eq!(result["matches"].as_array().unwrap().len(),if sparse{1}else{4});
        assert_eq!(result["matches"][0]["task"],format!("task-{n:05}"));
        assert_eq!(result["matches"][0]["score"],if sparse{1}else{8});
    };
    if std::env::args().any(|a|a=="--batch"){
        for i in (0..rounds).step_by(8){
            let queries=(i..i+8).map(query).collect::<Vec<_>>();
            let r=Recall.call(json!({"scope":"checkpoints","queries":queries}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
            let result:Value=serde_json::from_str(&r.joined_text()).unwrap();
            let pages=result["pages"].as_array().unwrap();
            assert_eq!(pages.len(),8);
            for (j,page) in pages.iter().enumerate(){verify(i+j,page);}
            std::hint::black_box(result);
        }
        return;
    }
    for i in 0..rounds{
        let mut q=query(i);q["scope"]=json!("checkpoints");
        let r=Recall.call(q,&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let result:Value=serde_json::from_str(&r.joined_text()).unwrap();
        verify(i,&result);
        std::hint::black_box(result);
    }
}
