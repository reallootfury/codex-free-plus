//! Labeled retrieval stress fixture, local-only. The two rankers share
//! the same archive snapshot, query policy, scope, and output budget.
use clap::Parser;
use codex_free::{config::{Cli,CliCommand,default_config},context_transcripts,exec_sessions::SessionState,tool::Tool,tools::recall::Recall};
use serde_json::{Value,json};
use std::{io::{BufWriter,Write},time::Instant};

fn import(cfg:&codex_free::types::AppConfig,chat:&str,file:&std::path::Path,items:&[(String,String)]){
    let mut out=BufWriter::new(std::fs::File::create(file).unwrap());
    for (id,text) in items{
        writeln!(&mut out,"{}",json!({"message_id":id,"role":"assistant","text":text})).unwrap();
    }
    out.flush().unwrap();
    drop(out);
    let cli=Cli::try_parse_from(["codex-free","context-history","import","--conversation",chat,
        "--file",file.to_str().unwrap(),"--confirm"]).unwrap();
    let Some(CliCommand::ContextHistory(args))=cli.command else{unreachable!()};
    context_transcripts::run(cfg,args).unwrap();
}
#[derive(Default)]
struct Metrics{top1:usize,top3:usize,absent:usize,latencies:Vec<u128>}

#[tokio::main(flavor="current_thread")]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    let file=root.path().join("data.jsonl");
    let groups=[
        ("scheduler quanta","queue starvation","token lease"),
        ("render graph","texture atlas","descriptor lifetime"),
        ("battery telemetry","charge threshold","sensor calibration"),
        ("subnet mask","routing table","gateway address"),
        ("index segment","prefix table","vacuum cadence"),
        ("stencil pipeline","depth attachment","blend equation"),
        ("shader reflection","compute encoder","binding layout"),
        ("race split","stride length","pace model"),
        ("bridge protocol","outbound envelope","packet reducer"),
        ("object graph","shared pointer","drop ordering"),
        ("display clock","scanout fence","vblank interval"),
        ("capture spool","retry journal","durable receiver"),
    ];
    let mut noise=Vec::new();
    for n in 0..2304{
        let group=groups[n%groups.len()];
        let clue=[group.0,group.1,group.2][(n/groups.len())%3];
        noise.push((format!("noise-{n}"),format!("{} Confirmed repeat fixture number {n}. ",format!("{clue}; ").repeat(12+(n%11)))));
    }
    import(&cfg,"distractors",&file,&noise);
    let mut cases=Vec::new();
    // Ground truth is strict co-occurrence: each chosen source is the
    // sole record addressing the joint question, not merely one term.
    for (n,(a,b,c)) in groups.iter().enumerate(){
        let topic=format!("reference-{n}");
        let detail=format!("{} Original combined record: {a}; {b}; {c}. {}",
            "Technical context, constraints, validation and remaining work. ".repeat(16),
            "Evaluation log and recorded material from the synthetic project. ".repeat(16));
        import(&cfg,&topic,&file,&[("target".into(),detail)]);
        cases.push((json!({"terms":[a,b,c]}),Some(topic)));
    }
    import(&cfg,"identifier",&file,&[("anchor".into(),"The approved calibration controller is CX4107.".into())]);
    import(&cfg,"lookalike",&file,&[("prefix".into(),"CX41070 is a calibration controller mentioned repeatedly, CX41070 CX41070.".into())]);
    cases.push((json!({"terms":["cx4107","calibration controller"]}),Some("identifier".into())));
    cases.push((json!({"terms":["cx4108","calibration controller"]}),None));
    cases.push((json!({"goal":"Find \"absent telemetry driver\" and calibration controller"}),None));
    cases.push((json!({"conversation":"distractors","terms":["cx4107"]}),None));
    let session=SessionState::new();
    let mut metrics=[Metrics::default(),Metrics::default()];
    for (args,target) in cases{
        let mut results=[Value::Null,Value::Null];
        for iteration in 0..10{
            let order=if iteration%2==0{[0,1]}else{[1,0]};
            for index in order{
                let mut q=args.clone();
                q["scope"]=json!("transcript");
                q["ranked"]=json!(true);
                q["coverage_ranked"]=json!(index==1);
                q["limit"]=json!(3);
                let start=Instant::now();
                let response=Recall.call(q,&cfg,&session).await;
                if iteration>0{metrics[index].latencies.push(start.elapsed().as_micros());}
                assert!(!response.is_error,"{}",response.joined_text());
                results[index]=serde_json::from_str(&response.joined_text()).unwrap();
            }
        }
        for (index,result) in results.into_iter().enumerate(){
            let items=result["messages"].as_array().unwrap();
            let rank=target.as_ref().and_then(|id|items.iter().position(|item|item["conversation"].as_str()==Some(id)));
            if target.is_some(){
                metrics[index].top1+=usize::from(rank==Some(0));
                metrics[index].top3+=usize::from(rank.is_some());
            }else{
                metrics[index].absent+=usize::from(items.is_empty());
            }
        }
    }
    for (index,m) in metrics.iter_mut().enumerate(){
        m.latencies.sort_unstable();
        let label=["BM25","coverage"][index];
        let p95=m.latencies[(m.latencies.len()*95).div_ceil(100)-1];
        println!("{label}: top1 {}/13; top3 {}/13; absent {}/3; p95 {p95} µs, {} warm samples",
            m.top1,m.top3,m.absent,m.latencies.len());
    }
    assert!(metrics[1].top3>=metrics[0].top3&&metrics[1].absent==3);
}
