//! Synthetic durable capture workload. Timing only through CodSpeed.
use codex_free::{config::default_config,context_transcripts::capture_stream};
use serde_json::json;
use std::io::{Cursor,Write};
fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    let reopen=std::env::args().any(|a|a=="--reopen");
    let grouped=std::env::args().any(|a|a=="--grouped");
    let replay=std::env::args().any(|a|a=="--replay");
    let count=512usize;
    let group=if grouped{32}else{1};
    let mut source=Vec::new();
    for (seq,start) in (0..count).step_by(group).enumerate(){
        let messages=(start..(start+group).min(count)).map(|i|json!({"message_id":format!("m-{i:05}"),"role":"user",
            "text":format!("Synthetic engineering capture {i} renderer shader source diagnostics unicode é 🚀")}))
            .collect::<Vec<_>>();
        let frame=json!({"sequence":seq+1,"messages":messages});
        let mut line=serde_json::to_vec(&frame).unwrap();line.write_all(b"\n").unwrap();
        if reopen{capture_stream(&cfg,"fixture",Cursor::new(&line),std::io::sink()).unwrap();}
        else{source.extend(line);}
    }
    if !reopen{
        capture_stream(&cfg,"fixture",Cursor::new(&source),std::io::sink()).unwrap();
        if replay{
            for _ in 0..32{
                capture_stream(&cfg,"fixture",Cursor::new(&source),std::io::sink()).unwrap();
            }
        }
    }
    let archive=std::fs::read_dir(cfg.memory.dir.as_ref().unwrap()).unwrap().next().unwrap().unwrap().path().join("notes.sqlite3");
    let conn=rusqlite::Connection::open_with_flags(archive,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let n:i64=conn.query_row("SELECT count(*) FROM transcript_messages",[],|r|r.get(0)).unwrap();
    let seq:i64=conn.query_row("SELECT max(sequence) FROM transcript_capture_batches",[],|r|r.get(0)).unwrap();
    assert_eq!(n,count as i64);assert_eq!(seq,(count/group) as i64);
    let ordered:i64=conn.query_row("SELECT count(*) FROM transcript_capture_order",[],|r|r.get(0)).unwrap();
    assert_eq!(ordered,count as i64);
}
