//! Synthetic morphology fixture. A word-form index is not
//! expected to solve general paraphrases or translate unrelated terms.
use clap::Parser;
use codex_free::{config::{Cli,CliCommand,default_config},context_transcripts,exec_sessions::SessionState,
    tool::Tool,tools::recall::Recall};
use serde_json::{Value,json};
use std::time::Instant;

#[tokio::main(flavor="current_thread")]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_owned());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    cfg.memory.transcripts_enabled=Some(true);
    let file=root.path().join("word_forms.jsonl");
    let pairs=[
        ("LLVM previously compiled the linker.",["compiling","linker"]),
        ("The operator restarted the dashboard.",["restarting","dashboard"]),
        ("Verified packages were signed.",["signing","packages"]),
        ("The workstation encrypted the volume.",["encrypting","volume"]),
        ("Battery thresholds were calibrated.",["calibrating","battery"]),
        ("Completed jobs were retried by the scheduler.",["retrying","scheduler"]),
        ("The old snapshot was restored.",["restoring","snapshot"]),
        ("The synchronization journal archived summaries.",["archiving","journal"]),
        ("Engine output was validated by the render team.",["validating","render"]),
        ("The recovery agent reconciled pending invoices.",["reconciling","invoices"]),
        ("The systems engineer deployed the gateway.",["deploying","gateway"]),
        ("The mechanical test isolated a bracket.",["isolating","bracket"]),
    ];
    let invoke=|args:Vec<&str>|{
        let cli=Cli::try_parse_from(args).unwrap();
        let Some(CliCommand::ContextHistory(args))=cli.command else{unreachable!()};
        context_transcripts::run(&cfg,args).unwrap();
    };
    for (n,(text,terms)) in pairs.iter().enumerate(){
        let chat=format!("reference-{n}");
        let distractor=format!("noise-{n}");
        for (conversation,body) in [
            (chat.as_str(),text.to_string()),
            (distractor.as_str(),format!("Unrelated resource index with {} entries; no decision.",terms[1])),
        ]{
            std::fs::write(&file,format!("{}\n",json!({"message_id":"m","role":"assistant","text":body}))).unwrap();
            invoke(vec!["codex-free","context-history","import","--conversation",conversation,"--file",file.to_str().unwrap(),"--confirm"]);
        }
    }
    // Separate no-literal-overlap cases from the ordinary queries so
    // the benchmark does not hide either a benefit or an unchanged case.
    let hard=[
        ("Computed and reduced measured quantum noise.",["computing","reducing"]),
        ("Compiled and polished a shader variant.",["compiling","polishing"]),
        ("Encrypted and validated sample records.",["encrypting","validating"]),
        ("Deployed and toggled the new configuration.",["deploying","toggling"]),
        ("Calibrated and nested the new thresholds.",["calibrating","nesting"]),
        ("Restarted and recovered independent processes.",["restarting","recovering"]),
    ];
    for (i,(body,_)) in hard.iter().enumerate(){
        let chat=format!("no-overlap-{i}");
        std::fs::write(&file,format!("{}\n",json!({"message_id":"m","role":"assistant","text":body}))).unwrap();
        invoke(vec!["codex-free","context-history","import","--conversation",&chat,"--file",file.to_str().unwrap(),"--confirm"]);
    }
    invoke(vec!["codex-free","context-history","build-stem-index","--limit","4","--confirm"]);
    let mut cases=pairs.iter().enumerate().map(|(n,(_,terms))|
        (json!({"terms":terms}),Some(format!("reference-{n}")))).collect::<Vec<_>>();
    cases.extend(hard.iter().enumerate().map(|(n,(_,terms))|
        (json!({"terms":terms}),Some(format!("no-overlap-{n}")))));
    cases.push((json!({"terms":["missing-8710","gateway"]}),None));
    cases.push((json!({"goal":"Find \"gateway CX9003\""}),None));
    cases.push((json!({"terms":["sanitizing","mainframe"]}),None));
    let session=SessionState::new();
    let mut ordinary=[0,0];
    let mut no_overlap=[0,0];
    let mut absent=[0,0];
    let mut timing=[Vec::new(),Vec::new()];
    for (q,expected) in cases{
        let mut final_result=[Value::Null,Value::Null];
        for repeat in 0..8{
            for i in if repeat%2==0{[0,1]}else{[1,0]}{
                let mut q=q.clone();
                q["scope"]=json!("transcript");
                q["ranked"]=json!(true);
                q["coverage_ranked"]=json!(true);
                q["stem_fallback"]=json!(i==1);
                q["limit"]=json!(3);
                let start=Instant::now();
                let r=Recall.call(q,&cfg,&session).await;
                if repeat>0{timing[i].push(start.elapsed().as_micros());}
                assert!(!r.is_error,"{}",r.joined_text());
                final_result[i]=serde_json::from_str(&r.joined_text()).unwrap();
            }
        }
        for (i,r) in final_result.iter().enumerate(){
            let messages=r["messages"].as_array().unwrap();
            if let Some(expected)=expected.as_ref(){
                let correct=usize::from(messages.first().is_some_and(|m|m["conversation"]==expected.as_str()));
                if expected.starts_with("no-overlap-"){no_overlap[i]+=correct;}else{ordinary[i]+=correct;}
            }else{absent[i]+=usize::from(messages.is_empty());}
        }
    }
    for i in 0..2{
        timing[i].sort_unstable();
        let p95=timing[i][(timing[i].len()*95).div_ceil(100)-1];
        println!("{}: ordinary top1 {}/12, no-literal-overlap top1 {}/6, absent {}/3, p95 {p95} µs ({} warm samples)",
            ["coverage only","word-form fallback"][i],ordinary[i],no_overlap[i],absent[i],timing[i].len());
    }
    assert!(ordinary[1]>=ordinary[0]&&no_overlap[1]>no_overlap[0]&&absent==[3,3]);
}
