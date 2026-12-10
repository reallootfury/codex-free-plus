//! Synthetic repeated file context and comparison in a single inspection.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::inspect_batch::InspectBatch};
use serde_json::json;
#[tokio::main(flavor="multi_thread",worker_threads=4)]
async fn main(){
    let dir=tempfile::tempdir().unwrap();
    let body=vec![b'x';4*1024*1024];
    std::fs::write(dir.path().join("a.txt"),&body).unwrap();
    let cfg=default_config(dir.path().to_path_buf());
    let shared=std::env::args().any(|a|a=="--shared");
    let context_only=std::env::args().any(|a|a=="--context-only");
    let ops:Vec<_>=(0..16).map(|i|if context_only || i%2==0{
        json!({"tool":"project_context","args":{"files":[{"path":"a.txt"}],"preview_bytes":0}})
    }else{
        json!({"tool":"compare_files","args":{"left":"a.txt","right":"a.txt"}})
    }).collect();
    let mut samples=Vec::new();
    for _ in 0..if context_only{32}else{8}{
        let start=std::time::Instant::now();
        let r=InspectBatch.call(json!({"operations":ops,"shared_snapshots":shared}),&cfg,&SessionState::new()).await;
        samples.push(start.elapsed().as_secs_f64()*1000.0);
        assert!(!r.is_error,"{}",r.joined_text());
        assert_eq!(r.joined_text().matches("\"equal\":true").count(),if context_only{0}else{8});
        assert_eq!(r.joined_text().matches("\"bytes\":4194304").count(),if context_only{16}else{8});
    }
    samples.sort_by(f64::total_cmp);
    println!("median={:.3} ms p95={:.3} ms",samples[samples.len()/2],samples[(samples.len()*95).div_ceil(100)-1]);
}
