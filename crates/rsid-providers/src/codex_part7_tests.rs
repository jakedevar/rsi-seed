use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

fn install_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn codex_inject_harness_preamble_false_strips_generic_preamble_and_forwards_only_user_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let sid = uuid::Uuid::new_v4();
    let mut cfg = LaunchConfig {
        working_dir: Some(dir.path().to_path_buf()),
        rsi_session_id: Some(sid),
        inject_harness_preamble: false,
        ..LaunchConfig::for_query("plain user query")
    };
    let first = codex_stdin_payload_routed(&cfg, false, true);
    assert_eq!(first, "plain user query");
    for forbidden in [
        "AgentGetAuthorityCatalog",
        "RSI orchestration backend policy",
        "/spawn_child",
        "AgentSpawnChild",
        "AgentScheduleWake",
    ] {
        assert!(
            !first.contains(forbidden),
            "unexpected {forbidden} in {first}"
        );
    }
    assert_eq!(crate::session_start_preamble::take_undelivered(sid), None);

    cfg.system_prompt = Some("explicit system instructions".into());
    let with_sys = codex_stdin_payload_routed(&cfg, false, true);
    assert_eq!(with_sys, "explicit system instructions\n\nplain user query");
}

#[cfg(unix)]
#[tokio::test]
async fn codex_resume_stdin_proof_succeeds_and_broken_stdin_surfaces_before_stream_close() {
    let dir = tempfile::tempdir().unwrap();
    let stub_helper = install_script(dir.path(), "helper", "#!/bin/sh\nexit 0\n");
    let rc = RuntimeConfig::from_config(&crate::config::Config::default());
    let ok_bin = install_script(
        dir.path(),
        "codex-ok",
        "#!/bin/sh\n\
         cat > \"$(dirname \"$0\")/stdin.txt\"\n\
         echo '{\"type\":\"thread.started\",\"thread_id\":\"tid-1\"}'\n\
         echo '{\"type\":\"turn.started\"}'\n\
         echo '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}'\n\
         echo '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}'\n",
    );
    let mut client = CodexClient::with_paths_for_test(ok_bin, stub_helper.clone(), rc.clone());
    client.skip_resume_history_validation_for_test = true;
    let cfg = LaunchConfig {
        working_dir: Some(dir.path().to_path_buf()),
        provider: Some(rsi_common::types::SessionProvider::Codex),
        resume_session_id: Some("tid-1".into()),
        inject_harness_preamble: false,
        ..LaunchConfig::for_query("codex resume body")
    };
    let (mut p_ok, mut rx_ok) = client
        .launch(
            &cfg,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::CodexCli),
        )
        .unwrap();
    let mut events = Vec::new();
    while let Some(ev) = rx_ok.recv().await {
        events.push(ev);
    }
    assert!(p_ok.wait().await.unwrap().success());
    assert!(p_ok.prompt_transport_proven());
    assert!(!events.iter().any(|e| e.event_type == "process_error"));
    assert_eq!(
        fs::read_to_string(dir.path().join("stdin.txt")).unwrap(),
        "codex resume body\n"
    );

    let bad_bin = install_script(
        dir.path(),
        "codex-bad",
        "#!/bin/sh\nexec <&-\nsleep 0.05\n\
         echo '{\"type\":\"thread.started\",\"thread_id\":\"tid-1\"}'\n\
         echo '{\"type\":\"turn.started\"}'\n\
         echo '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}'\n\
         echo '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}'\n",
    );
    let mut bad_client = CodexClient::with_paths_for_test(bad_bin, stub_helper, rc);
    bad_client.skip_resume_history_validation_for_test = true;
    let large_cfg = LaunchConfig {
        query: "C".repeat(128 * 1024),
        ..cfg
    };
    let (mut p_bad, mut rx_bad) = bad_client
        .launch(
            &large_cfg,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::CodexCli),
        )
        .unwrap();
    let mut bad_events = Vec::new();
    while let Some(ev) = rx_bad.recv().await {
        bad_events.push(ev);
    }
    let _ = p_bad.wait().await;
    assert!(!p_bad.prompt_transport_proven());
    assert!(
        bad_events.iter().any(|e| e.event_type == "process_error"
            && e.data["source"] == "stdin"
            && e.data["terminal"] == true),
        "{bad_events:?}"
    );
}

#[test]
fn codex_turn_failed_emits_terminal_process_error_part7() {
    let val = serde_json::json!({
        "type": "turn.failed",
        "error": { "message": "explicit provider turn failure" },
    });
    let mut tid = Some("tid-tf".to_string());
    let ev = map_codex_json_to_stream_event(&val, &mut tid).expect("turn.failed event");
    assert_eq!(ev.event_type, "process_error");
    assert_eq!(ev.data["provider_event_type"], "turn.failed");
    assert_eq!(ev.data["terminal"], true);
}
