use std::process::Command;

#[test]
fn memory_health_is_local_and_does_not_create_an_archive_when_disabled(){
    let root=tempfile::tempdir().unwrap();
    let cfg=root.path().join("config.json");
    std::fs::write(&cfg,r#"{"memory":{"transcriptsEnabled":false}}"#).unwrap();
    let output=Command::new(env!("CARGO_BIN_EXE_codex-free"))
        .args(["context-history","memory-health","--work-dir"]).arg(root.path())
        .arg("--config").arg(&cfg).env("HOME",root.path()).env("USERPROFILE",root.path())
        .output().unwrap();
    assert!(output.status.success(),"{}",String::from_utf8_lossy(&output.stderr));
    let report:serde_json::Value=serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["recall_allowed"],false);
    assert_eq!(report["archive"]["exists"],false);
    assert!(report["transcript_records"].is_null());
    assert!(!std::path::Path::new(report["archive"]["directory"].as_str().unwrap()).exists());
    let original=std::fs::read(&cfg).unwrap();
    let enabled=Command::new(env!("CARGO_BIN_EXE_codex-free"))
        .args(["context-history","memory-health","--transcript-access","true","--work-dir"]).arg(root.path())
        .arg("--config").arg(&cfg).env("HOME",root.path()).env("USERPROFILE",root.path())
        .output().unwrap();
    assert!(enabled.status.success(),"{}",String::from_utf8_lossy(&enabled.stderr));
    let health:serde_json::Value=serde_json::from_slice(&enabled.stdout).unwrap();
    assert_eq!(health["recall_allowed"],true);
    assert_eq!(health["transcript_records"],0);
    assert_eq!(std::fs::read(&cfg).unwrap(),original);
    assert!(!std::path::Path::new(health["archive"]["directory"].as_str().unwrap()).exists());
}

#[test]
fn local_history_uses_explicit_memory_policy_without_server_discovery(){
    use std::io::Write;
    use std::process::Stdio;
    let root=tempfile::tempdir().unwrap();
    let cfg=root.path().join("config.json");
    // An incompatible server authentication configuration is irrelevant
    // to the local memory-only operation.
    std::fs::write(&cfg,r#"{"memory":{"transcriptsEnabled":true},"conversationAuthToken":"invalid-local-fixture"}"#).unwrap();
    let mut child=Command::new(env!("CARGO_BIN_EXE_codex-free"))
        .args(["context-history","import","--conversation","fixture","--file","-","--confirm","--work-dir"])
        .arg(root.path()).arg("--config").arg(&cfg)
        .env("HOME",root.path()).env("USERPROFILE",root.path())
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"{\"message_id\":\"one\",\"role\":\"user\",\"text\":\"fixture text\"}\n").unwrap();
    let result=child.wait_with_output().unwrap();
    assert!(result.status.success(),"{}",String::from_utf8_lossy(&result.stderr));
    let receipt:serde_json::Value=serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["inserted"],1);
    assert!(!String::from_utf8_lossy(&result.stdout).contains("fixture text"));
    let mut child=Command::new(env!("CARGO_BIN_EXE_codex-free"))
        .args(["context-history","chat-preview","--conversation","probe-fixture","--file","-","--context-bytes","8192","--include-project-memory","--metadata-only","--work-dir"])
        .arg(root.path()).arg("--config").arg(&cfg)
        .env("HOME",root.path()).env("USERPROFILE",root.path())
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"fixture text").unwrap();
    let result=child.wait_with_output().unwrap();
    assert!(result.status.success(),"{}",String::from_utf8_lossy(&result.stderr));
    let report:serde_json::Value=serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["local_only"],true);
    assert_eq!(report["project_memory_sent"],false);
    assert_eq!(report["project_memory_in_preview"],true);
    assert_eq!(report["context_bytes"],8192);
    assert!(report["encoded_input_bytes"].as_u64().unwrap()<=8192);
    assert_eq!(report["evidence_counts"]["transcript_matches"],1);
    assert_eq!(report["evidence_counts"]["archive_notes"],0);
    assert!(matches!(report["evidence_scope"].as_str(),Some("transcript"|"context")));
    assert!(report.get("input").is_none());
    assert!(!String::from_utf8_lossy(&result.stdout).contains("fixture text"));
}

#[test]
fn check_config_is_nonsecret_and_authentication_guard_is_enforced() {
    let root = tempfile::tempdir().unwrap();
    let cfg = root.path().join("config.json");
    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codex-free"))
            .arg("--work-dir").arg(root.path()).arg("--config").arg(&cfg)
            .args(extra).output().unwrap()
    };
    std::fs::write(&cfg, r#"{"codexMcp":{"useCli":false},"apiKey":"test-secret-not-for-report","performance":{"scanSlots":8},"allowedCommands":["echo"],"exec":{"mode":"allowlist"}}"#).unwrap();
    let result = run(&["--check-config", "--performance-overrides", r#"{"workloadProfile":"lightweight","scanSlots":8,"batchJobs":6}"#]);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(!stdout.contains("test-secret-not-for-report"));
    let report: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(report["valid"], true);
    assert_eq!(report["bearerConfigured"], true);
    assert_eq!(report["scanSlots"], 4);
    assert_eq!(report["batchJobs"], 2);
    assert_eq!(report["allowedCommands"], 1);
    assert_eq!(report["transcriptAccess"],false);
    assert_eq!(report["automaticSemanticRecall"],false);
    let semantic=run(&["--automatic-semantic-recall","true","--check-config"]);
    assert!(semantic.status.success());
    let semantic_report:serde_json::Value=serde_json::from_str(String::from_utf8_lossy(&semantic.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(semantic_report["automaticSemanticRecall"],true);
    assert_eq!(semantic_report["transcriptAccess"],false,"semantic preference must not grant transcript access");
    let opted=run(&["--check-config","--transcript-access","true"]);
    assert!(opted.status.success(),"{}",String::from_utf8_lossy(&opted.stderr));
    let opted:serde_json::Value=serde_json::from_str(String::from_utf8_lossy(&opted.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(opted["transcriptAccess"],true);
    let opted_out=run(&["--check-config","--transcript-access","false"]);
    assert!(opted_out.status.success());
    let opted_out:serde_json::Value=serde_json::from_str(String::from_utf8_lossy(&opted_out.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(opted_out["transcriptAccess"],false);
    std::fs::write(&cfg, r#"{"codexMcp":{"useCli":false},"apiKey":""}"#).unwrap();
    let denied = run(&["--check-config", "--require-authentication"]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("Authentication required"));
    assert!(!run(&["--check-config","--performance-overrides",r#"{"apiKey":"bad"}"#]).status.success());
}
