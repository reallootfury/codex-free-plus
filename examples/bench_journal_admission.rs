//! Durable admission and completion at bounded journal capacity. No commands launched.
use codex_free::{config::default_config,command_journal::{Admission,Journal,recover}};
fn main(){
    if std::env::args().any(|a|a=="--reject"){
        reject_workload();return;
    }
    let dir=tempfile::tempdir().unwrap();let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.performance.command_journal=true;cfg.performance.command_log_bytes=4096;cfg.performance.command_cache_bytes=1024*1024;
    for i in 0..128{
        let key=format!("{i:032x}");let Admission::New(j)=Journal::admit(&cfg,&key,"fixture").unwrap() else{panic!()};
        j.started(i);j.append(b"test output\xff\n");j.finished(0);drop(j);
    }
    assert!(Journal::admit(&cfg,&format!("{:032x}",128),"fixture").is_err());
    for i in [0,63,127]{let key=format!("{i:032x}");assert!(matches!(Journal::admit(&cfg,&key,"fixture").unwrap(),Admission::Existing(_)));let v=recover(&cfg,&key,0,64).unwrap();assert_eq!(v["exit_code"],0);assert_eq!(v["retained_bytes"],13);}
}
fn reject_workload(){
    let dir=tempfile::tempdir().unwrap();let mut cfg=default_config(dir.path().to_path_buf());
    cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
    cfg.performance.command_journal=true;
    cfg.performance.command_log_bytes=4096;cfg.performance.command_cache_bytes=1024*1024;
    let mut active=Vec::new();
    for i in 0..96{
        let key=format!("{i:032x}");
        let Admission::New(j)=Journal::admit(&cfg,&key,"fixture").unwrap() else{panic!()};
        active.push(j);
    }
    // Simulate an operator lowering the cache quota with retained active
    // reservations. Each attempted new admission must fail without replay.
    cfg.performance.command_cache_bytes=8192;
    for i in 96..608{
        let key=format!("{i:032x}");
        assert!(matches!(Journal::admit(&cfg,&key,"fixture"),Err(e) if e.contains("quota exhausted")));
    }
    assert!(matches!(Journal::admit(&cfg,&format!("{:032x}",0),"fixture").unwrap(),Admission::Existing(_)));
    std::hint::black_box(active);
}
