//! Small labeled, synthetic retrieval evaluation. No network or private exports.
use clap::Parser;
use codex_free::{
    config::{Cli, CliCommand, default_config},
    context_transcripts,
    exec_sessions::SessionState,
    tool::Tool,
    tools::recall::Recall,
};
use serde_json::{Value, json};
use std::{fs, time::Instant};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let policy = std::env::args().any(|arg| arg == "--candidate-policy");
    let root = tempfile::tempdir().unwrap();
    let mut config = default_config(root.path().to_owned());
    config.memory.dir = Some(root.path().join("state").to_string_lossy().into_owned());
    config.memory.transcripts_enabled = Some(true);
    let file = root.path().join("fixture.jsonl");
    for (chat, id, body) in [
        ("renderer", "old", "Renderer ABI uses revision R41 with offset 0x11BB. This is preliminary."),
        ("audio", "audio", "Audio renderer uses AAC 0x31FF throughout."),
        ("renderer", "current", "Correction: renderer ABI revision R42 uses offset 0x23DE, replacing R41."),
        ("capture", "stream", "SSE disconnect recovery preserves committed assistant text in the partial-response journal."),
        ("releases", "bundle", "macOS ARM64 bundle checksum is fic9b93, verified by packaging smoke."),
        ("exports", "import", "Batch transcript import is transactional and can replay exact sources without duplicates."),
        ("linux", "linux", "Linux checks have not yet been rerun on the new candidate."),
    ] {
        fs::write(&file, format!("{}\n", json!({"message_id":id,"role":"assistant","text":body}))).unwrap();
        let cli = Cli::try_parse_from([
            "codex-free", "context-history", "import", "--conversation", chat, "--file",
            file.to_str().unwrap(), "--confirm",
        ]).unwrap();
        let Some(CliCommand::ContextHistory(args)) = cli.command else { unreachable!() };
        context_transcripts::run(&config, args).unwrap();
    }
    if policy {
        let cli=Cli::try_parse_from(["codex-free","context-history","supersede","--conversation","renderer",
            "--message-id","old","--replacement-conversation","renderer","--replacement-message-id","current","--confirm"]).unwrap();
        let Some(CliCommand::ContextHistory(args))=cli.command else{unreachable!()};
        context_transcripts::run(&config,args).unwrap();
    }
    let cases = [
        ("exact identifier", "0x23DE", Some("renderer"), Some(("renderer", "current"))),
        ("revision collision", "renderer ABI R42", None, Some(("renderer", "current"))),
        ("exact project spelling", "partial-response journal", None, Some(("capture", "stream"))),
        ("paraphrase", "SSE network drop backing up the reply", None, Some(("capture", "stream"))),
        ("synonyms without shared vocabulary", "safeguard incomplete answers when connection breaks", None, Some(("capture", "stream"))),
        ("possible supersession", "renderer ABI offset", Some("renderer"), Some(("renderer", "current"))),
        ("absent exact ID", "ZZ99-absent", None, None),
        ("absent on wrong conversation", "0x23DE", Some("audio"), None),
    ];
    let session = SessionState::new();
    let mut samples = Vec::new();
    let (mut top_one, mut top_three, mut matched_cases, mut correct_absences, mut absence_cases) = (0,0,0,0,0);
    for (label, goal, chat, expected) in cases {
        let mut q = json!({"scope":"transcript","goal":goal,"ranked":true,"limit":3});
        if policy{
            q["current_only"]=json!(true);
            q["concept_fallback"]=json!(true);
        }
        if let Some(chat) = chat { q["conversation"] = json!(chat); }
        let mut result = Value::Null;
        for _ in 0..20 {
            let start = Instant::now();
            let r = Recall.call(q.clone(), &config, &session).await;
            samples.push(start.elapsed().as_micros());
            assert!(!r.is_error, "{}", r.joined_text());
            result = serde_json::from_str(&r.joined_text()).unwrap();
        }
        let ids: Vec<_> = result["messages"].as_array().unwrap().iter().map(|row|
            (row["conversation"].as_str().unwrap(),row["message_id"].as_str().unwrap())).collect();
        if let Some(expected) = expected {
            matched_cases += 1;
            top_one += usize::from(ids.first() == Some(&expected));
            top_three += usize::from(ids.contains(&expected));
        } else {
            absence_cases += 1;
            correct_absences += usize::from(ids.is_empty());
        }
        println!("{label}: {ids:?}");
    }
    samples.sort_unstable();
    let p95 = samples[(samples.len() * 95).div_ceil(100) - 1];
    println!("Synthetic top-1: {top_one}/{matched_cases}; top-3: {top_three}/{matched_cases}; policy: {policy}");
    println!("correct absences: {correct_absences}/{absence_cases}; p95 local retrieval: {p95} µs");
    assert!(top_three >= 4, "exact-identifier/source lookup regressed");
    if policy{
        assert_eq!(top_one,matched_cases,"targeted revision/terminology cases regressed");
    }
    assert_eq!(correct_absences, absence_cases, "absence or conversation isolation regressed");
}
