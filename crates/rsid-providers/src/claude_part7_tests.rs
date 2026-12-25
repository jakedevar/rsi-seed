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
fn claude_inject_harness_preamble_false_forwards_only_explicit_system_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let sid = uuid::Uuid::new_v4();
    let mut cfg = LaunchConfig {
        working_dir: Some(dir.path().to_path_buf()),
        rsi_session_id: Some(sid),
        system_prompt: Some("explicit user system prompt".into()),
        inject_harness_preamble: false,
        ..LaunchConfig::for_query("hello")
    };
    assert_eq!(
        claude_launch_system_prompt(&cfg, true).as_deref(),
        Some("explicit user system prompt")
    );
    assert_eq!(crate::session_start_preamble::take_undelivered(sid), None);

    cfg.system_prompt = None;
    assert_eq!(claude_launch_system_prompt(&cfg, true), None);
}

#[cfg(unix)]
#[tokio::test]
async fn claude_small_argv_and_large_stdin_transport_proofs_and_broken_stdin_error() {
    let dir = tempfile::tempdir().unwrap();
    let ok_bin = install_script(
        dir.path(),
        "claude-ok",
        "#!/bin/sh\n\
         if [ \"$#\" -gt 0 ]; then last=$(eval printf '%s' \"\\${$#}\"); fi\n\
         if [ \"$last\" = '--' ]; then cat > \"$(dirname \"$0\")/stdin.txt\"; fi\n\
         echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"cl-1\",\"claude_code_version\":\"0.0.0\"}'\n\
         echo '{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}'\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"cl-1\"}'\n",
    );
    let client = ClaudeClient {
        binary_path: ok_bin,
        runtime_config: None,
        agent_mcp_path: None,
        boundary_mail_hook_path: None,
    };

    // 1. Small prompt via exact `-- <query>` argv.
    let small_cfg = LaunchConfig {
        working_dir: Some(dir.path().to_path_buf()),
        resume_session_id: Some("cl-1".into()),
        inject_harness_preamble: false,
        ..LaunchConfig::for_query("small prompt")
    };
    let (mut p_small, mut rx_small) = client
        .launch(
            &small_cfg,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
        )
        .unwrap();
    while rx_small.recv().await.is_some() {}
    assert!(p_small.wait().await.unwrap().success());
    assert!(p_small.prompt_transport_proven());

    // 2. Large (>96 KiB) prompt via stdin.
    let large = "B".repeat(120 * 1024);
    let large_cfg = LaunchConfig {
        working_dir: Some(dir.path().to_path_buf()),
        resume_session_id: Some("cl-1".into()),
        inject_harness_preamble: false,
        ..LaunchConfig::for_query(large.clone())
    };
    let (mut p_large, mut rx_large) = client
        .launch(
            &large_cfg,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
        )
        .unwrap();
    while rx_large.recv().await.is_some() {}
    assert!(p_large.wait().await.unwrap().success());
    assert!(p_large.prompt_transport_proven());
    assert_eq!(
        fs::read_to_string(dir.path().join("stdin.txt")).unwrap(),
        large
    );

    // 3. Broken stdin on large prompt surfaces terminal process_error before stream close.
    let bad_bin = install_script(
        dir.path(),
        "claude-bad",
        "#!/bin/sh\nexec <&-\nsleep 0.05\n\
         echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"cl-1\",\"claude_code_version\":\"0.0.0\"}'\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"cl-1\"}'\n",
    );
    let bad_client = ClaudeClient {
        binary_path: bad_bin,
        runtime_config: None,
        agent_mcp_path: None,
        boundary_mail_hook_path: None,
    };
    let (mut p_bad, mut rx_bad) = bad_client
        .launch(
            &large_cfg,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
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
