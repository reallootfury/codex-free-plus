//! Batch working-note relevance from one snapshot; synthetic notes only.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,
    memory::{Memory,MemoryNote,notes_bytes,save_memory},tools::recall::Recall};
use serde_json::{Value,json};
#[tokio::main(flavor="current_thread")]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.memory.archive_mib=Some(0);
    cfg.output.max_tool_output_tokens=Some(32768);
    let unicode=std::env::args().any(|a|a=="--unicode");
    let distinct=std::env::args().any(|a|a=="--distinct");
    let limit=if std::env::args().any(|a|a=="--top8"){8}else{1};
    let notes=(0..256).map(|i|(format!("Note-{i:04}"),MemoryNote{
        value:format!("Build Verification Marker{i:04} {}",if unicode{"ÉTÉ ΟΣ"}else{"Issue State"}),
        updated_at:"2026-01-01".into()})).collect();
    let memory=Memory{work_dir:cfg.work_dir.to_string_lossy().into_owned(),plan:None,notes,handoff:None};
    assert!(notes_bytes(&memory.notes)<=16384);assert!(save_memory(&cfg,&memory));
    let session=SessionState::new();
    for round in 0..128{
        let queries=(0..16).map(|i|{
            let marker=format!("marker{:04}",(round*16+i)%256);
            let terms=if distinct{vec![marker]}else{vec![marker,"verification".into(),if unicode{"été"}else{"issue"}.into()]};
            json!({"terms":terms,"include_working":true,"limit":limit,"keys_only":true})
        }).collect::<Vec<_>>();
        let r=Recall.call(json!({"scope":"context","queries":queries}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let parsed:Value=serde_json::from_str(&r.joined_text()).unwrap();
        let pages=parsed["pages"].as_array().unwrap();
        assert_eq!(pages.len(),16);
        for (i,page) in pages.iter().enumerate(){
            assert_eq!(page["working"]["notes"][0]["key"],format!("Note-{:04}",(round*16+i)%256));
            assert_eq!(page["working"]["notes"][0]["matched_terms"],if distinct{1}else{3});
            assert_eq!(page["working"]["notes"].as_array().unwrap().len(),if distinct{1}else{limit});
            assert_eq!(page["working"]["more_matches"],!distinct);
        }
        std::hint::black_box(parsed);
    }
}
