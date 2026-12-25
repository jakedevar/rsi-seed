use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

const HELP: &str = "--output-format --input-format --dangerously-skip-permissions --print-timeout --model --effort --conversation";

fn install_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn agy_config(query: &str, dir: &Path) -> LaunchConfig {
    LaunchConfig {
        working_dir: Some(dir.to_path_buf()),
        provider: Some(rsi_common::types::SessionProvider::Antigravity),
        resume_session_id: Some("agy-native-1".into()),
        inject_harness_preamble: false,
        ..LaunchConfig::for_query(query)
    }
}

#[cfg(unix)]
#[tokio::test]
async fn agy_direct_stdin_proof_succeeds_and_broken_stdin_surfaces_before_stream_close() {
    let dir = tempfile::tempdir().unwrap();
    let ok_bin = install_script(
        dir.path(),
        "agy-ok",
        &format!(
            "#!/bin/sh\n[ \"${{1:-}}\" = --help ] && {{ echo '{HELP}'; exit 0; }}\n\
             cat > \"$(dirname \"$0\")/stdin.txt\"\n\
             echo '{{\"event\":\"init\",\"conversation_id\":\"agy-native-1\",\"init\":{{\"model\":\"m\"}}}}'\n\
             echo '{{\"event\":\"step_update\",\"step_update\":{{\"step_index\":0,\"step_type\":\"agent_response\",\"state\":\"DONE\",\"text_delta\":\"ok\"}}}}'\n\
             echo '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"agy-native-1\",\"status\":\"SUCCESS\",\"response\":\"ok\"}}}}'\n"
        ),
    );
    let client = AgyClient {
        binary_path: ok_bin,
        runtime_config: None,
    };
    let (mut proc_ok, mut rx_ok) = client
        .launch(
            &agy_config("hello agy", dir.path()),
            CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
        )
        .unwrap();
    let mut events = Vec::new();
    while let Some(ev) = rx_ok.recv().await {
        events.push(ev);
    }
    assert!(proc_ok.wait().await.unwrap().success());
    assert!(proc_ok.prompt_transport_proven());
    assert!(!events.iter().any(|e| e.event_type == "process_error"));
    let raw = fs::read_to_string(dir.path().join("stdin.txt")).unwrap();
    assert!(raw.ends_with('\n'));
    assert!(raw.contains("hello agy"));

    // Broken stdin: close stdin immediately before >96KiB write finishes -> process_error + unproven.
    let bad_bin = install_script(
        dir.path(),
        "agy-bad",
        &format!(
            "#!/bin/sh\n[ \"${{1:-}}\" = --help ] && {{ echo '{HELP}'; exit 0; }}\n\
             exec <&-\n\
             sleep 0.05\n\
             echo '{{\"event\":\"init\",\"conversation_id\":\"agy-native-1\",\"init\":{{\"model\":\"m\"}}}}'\n\
             echo '{{\"event\":\"step_update\",\"step_update\":{{\"step_index\":0,\"step_type\":\"agent_response\",\"state\":\"DONE\",\"text_delta\":\"ok\"}}}}'\n\
             echo '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"agy-native-1\",\"status\":\"SUCCESS\",\"response\":\"ok\"}}}}'\n"
        ),
    );
    let bad_client = AgyClient {
        binary_path: bad_bin,
        runtime_config: None,
    };
    let large = "A".repeat(128 * 1024);
    let (mut proc_bad, mut rx_bad) = bad_client
        .launch(
            &agy_config(&large, dir.path()),
            CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
        )
        .unwrap();
    let mut bad_events = Vec::new();
    while let Some(ev) = rx_bad.recv().await {
        bad_events.push(ev);
    }
    let _ = proc_bad.wait().await;
    assert!(!proc_bad.prompt_transport_proven());
    assert!(
        bad_events.iter().any(|e| e.event_type == "process_error"
            && e.data["source"] == "stdin"
            && e.data["terminal"] == true),
        "{bad_events:?}"
    );
}
