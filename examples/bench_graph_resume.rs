//! Compare fresh inspection capture with explicit historical graph resume.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::inspect_graph::InspectGraph};
use serde_json::{Value,json};
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main(){
    let root=tempfile::tempdir().unwrap();let state=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
    cfg.performance.command_journal=true;
    cfg.performance.command_log_bytes=1024*1024;
    cfg.performance.command_cache_bytes=64*1024*1024;
    let body=vec![b'x';4*1024*1024];
    let operations:Vec<_>=(0..8).map(|i|{
        let path=format!("file{i}");std::fs::write(root.path().join(&path),&body).unwrap();
        json!({"tool":"project_context","args":{"files":[{"path":path}],"preview_bytes":0}})
    }).collect();
    let reuse=std::env::args().any(|a|a=="--resume");let session=SessionState::new();
    let mut times=Vec::new();
    for i in 0..8 {
        let key=format!("{:032x}",if reuse{1}else{i+1});
        let start=std::time::Instant::now();
        let result=InspectGraph.call(json!({"graph_key":key,"operations":operations,"resume":reuse&&i>0}),&cfg,&session).await;
        times.push(start.elapsed().as_secs_f64()*1000.);
        assert!(!result.is_error,"{}",result.joined_text());
        let v:Value=serde_json::from_str(&result.joined_text()).unwrap();
        assert_eq!(v["complete"],true);assert_eq!(v["new_nodes"],if reuse&&i>0{0}else{8});
    }
    times.remove(0);times.sort_by(f64::total_cmp);
    println!("graph mode={} subsequent median_ms={:.3}",if reuse{"historical"}else{"fresh"},times[3]);
}
