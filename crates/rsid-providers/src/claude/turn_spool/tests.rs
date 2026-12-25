use super::*;
use tokio::io::AsyncWriteExt;

/// #2285: wait for the detached turn's identity wait to park, then expire its
/// real 10 s deadline explicitly instead of sleeping through it. A turn whose
/// identity check fails at once (a malformed record) never parks: pass
/// `parks = false` and nothing is awaited.
fn expire_identity_wait_once_parked(
    process: &ClaudeProcess,
    parks: bool,
) -> impl std::future::Future<Output = ()> + use<> {
    let turn = process.detached.clone().expect("detached test process");
    async move {
        if parks {
            turn.identity_wait_parked_for_test().await;
            turn.expire_identity_deadline_for_test();
        }
    }
}

#[tokio::test]
async fn unpublished_shim_interrupt_refuses_and_force_kill_reaps_owned_child() {
    for malformed in [false, true] {
        let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool identity only
        let lock = std::fs::File::create(dir.path().join("alive.lock")).unwrap();
        lock.lock().unwrap();
        if malformed {
            std::fs::write(dir.path().join("shim.json"), b"malformed").unwrap();
        }
        let child = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
        let mut process = ClaudeProcess::detached_for_test(child, turn);
        let interrupt = process.interrupt();
        // Exercise both custody parse failure and its bounded identity timeout.
        // The malformed record fails at once; without a record the identity
        // wait parks and the test expires its deadline explicitly.
        let expire = expire_identity_wait_once_parked(&process, !malformed);
        let killed = tokio::time::timeout(std::time::Duration::from_secs(12), async {
            let (killed, ()) = tokio::join!(process.kill(), expire);
            killed
        })
        .await;
        if !matches!(killed, Ok(Ok(()))) {
            let _ = rsid_ops::process_scope::kill_worker_child(
                process.child.as_mut().unwrap(),
                &process.stop,
            )
            .await;
        }
        assert!(
            interrupt
                .unwrap_err()
                .to_string()
                .contains("turn_shim_identity_pending")
        );
        killed.unwrap().unwrap();
        assert!(process.try_wait().unwrap().unwrap().code() != Some(0));
    }
}

#[tokio::test]
async fn handoff_during_identity_wait_preserves_the_owned_child() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool identity only
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    let child = Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut process = ClaudeProcess::detached_for_test(child, turn.clone());
    let handoff = async {
        // Hand off while the identity wait is parked, then let its deadline
        // expire: the stop must leave the handed-off child running.
        turn.identity_wait_parked_for_test().await;
        turn.leave_running();
        turn.expire_identity_deadline_for_test();
    };
    let (stopped, ()) = tokio::join!(process.kill(), handoff);
    let alive = process.try_wait().unwrap().is_none();
    rsid_ops::process_scope::kill_worker_child(process.child.as_mut().unwrap(), &process.stop)
        .await
        .unwrap();
    stopped.unwrap();
    assert!(turn.is_handed_off());
    assert!(alive, "the handed-off child keeps running");
}

#[tokio::test]
async fn complete_file_frames_match_pipe_events_and_offsets() {
    let input = b"{\"type\":\"system\",\"session_id\":\"cli-id\"}\r\n{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"hello\"}]}}\n{\"type\":\"result\",\"subtype\":\"success\"}\n";
    let mut lines = BoundedLines::new(input.as_slice(), PROVIDER_MAX_LINE_BYTES);
    let mut expected = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        expected.push(serde_json::from_str::<StreamEvent>(&line).unwrap());
    }
    let mut tail = LineTail::default();
    let actual = input
        .chunks(7)
        .flat_map(|bytes| tail.push(bytes))
        .collect::<Vec<_>>();
    assert_eq!(actual.len(), expected.len());
    for (frame, event) in actual.iter().zip(expected) {
        assert_eq!(frame.event.event_type, event.event_type);
        assert_eq!(frame.event.data, event.data);
        assert_eq!(input[frame.end as usize - 1], b'\n');
    }
    assert_eq!(actual[0].start, 0);
    assert_eq!(actual.last().unwrap().end, input.len() as u64);
    assert!(!tail.has_partial());
}

#[test]
fn partial_blank_malformed_and_oversized_lines_keep_newline_boundaries() {
    let mut tail = LineTail::default();
    assert!(tail.push(b"{\"type\":\"assistant\"").is_empty());
    assert!(tail.has_partial());
    let frames = tail.push(b",\"text\":\"hello\"}\n \nmalformed\n");
    assert_eq!(frames[0].event.event_type, "assistant");
    assert_eq!(frames[1].event.event_type, "turn_spool_checkpoint");
    assert_eq!(frames[2].event.event_type, "parse_error");
    assert_eq!(frames[2].event.data["raw_line"], "malformed");
    assert!(
        tail.push(&vec![b'x'; PROVIDER_MAX_LINE_BYTES + 10])
            .is_empty()
    );
    assert!(tail.buffer.len() <= PROVIDER_MAX_LINE_BYTES);
    let frames = tail.push(b"\n{\"type\":\"result\"}\n");
    assert_eq!(frames[0].event.event_type, "process_error");
    assert_eq!(frames[0].event.data["terminal"], false);
    assert_eq!(frames[1].event.event_type, "result");
    assert_eq!(frames[0].end, frames[1].start);
}

#[tokio::test]
async fn live_tail_waits_for_newline_and_drains_before_completion() {
    let dir = tempfile::TempDir::new().unwrap();
    let lease = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.path().join("alive.lock"))
        .unwrap();
    lease.try_lock().unwrap();
    std::fs::write(dir.path().join("shim.json"), "{\"pid\":1234}\n").unwrap();
    std::fs::write(dir.path().join("stdout"), b"").unwrap();
    std::fs::write(dir.path().join("stderr"), b"a diagnostic\n").unwrap();
    std::fs::write(dir.path().join("stdin"), b"private prompt").unwrap();
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    let boot = Uuid::new_v4();
    let (tx, mut rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(boot));
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("stdout"))
        .await
        .unwrap();
    file.write_all(b"{\"type\":\"assistant\",\"text\":\"hel")
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), rx.recv())
            .await
            .is_err()
    );
    assert_eq!(turn.receipts.lock().unwrap().len(), 0);
    assert!(dir.path().join("stdin").exists(), "live prompt is retained");
    file.write_all(b"lo\"}\n{\"type\":\"result\"}\n")
        .await
        .unwrap();
    file.flush().await.unwrap();
    std::fs::write(
        dir.path().join("exit.json"),
        "{\"exit_code\":0,\"signal\":null,\"error\":null}\n",
    )
    .unwrap();
    drop(lease);
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.data["text"], "hello");
    let first = turn.next_receipt().unwrap();
    assert_eq!(first.expected_offset, 0);
    assert_eq!(first.boot_id, boot);
    assert_eq!(rx.recv().await.unwrap().event_type, "result");
    let last = turn.next_receipt().unwrap();
    assert_eq!(first.next_offset, last.expected_offset);
    assert_eq!(last.next_offset, file.metadata().await.unwrap().len());
    assert_eq!(rx.recv().await.unwrap().data["source"], "stderr");
    assert!(turn.next_receipt().is_none());
    assert!(rx.recv().await.is_none());
    assert!(turn.complete.load(std::sync::atomic::Ordering::Acquire));
    assert!(
        !dir.path().join("stdin").exists(),
        "turn end removes the prompt"
    );
    assert!(dir.path().exists(), "spool remains until Finished custody");
}

#[tokio::test]
async fn final_partial_line_is_an_error_and_never_a_cursor_receipt() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("stdout"), "{\"type\":\"result\"}").unwrap();
    std::fs::write(
        dir.path().join("exit.json"),
        "{\"exit_code\":0,\"error\":null}",
    )
    .unwrap();
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    let (tx, mut rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(Uuid::new_v4()));
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.event_type, "process_error");
    assert_eq!(event.data["terminal"], true);
    assert!(turn.next_receipt().is_none());
    assert!(!turn.complete.load(std::sync::atomic::Ordering::Acquire));
}

#[test]
fn shim_wrapper_preserves_literal_arguments_cwd_and_environment() {
    let mut direct = Command::new("claude");
    direct
        .arg("--")
        .arg("a prompt with $HOME and `literal`")
        .current_dir("/workspace");
    direct.env("TEST_KEEP", "value").env_remove("TEST_REMOVE");
    let wrapped = wrap_command(
        &direct,
        Path::new("/installed/rsi-turn-shim"),
        Path::new("/state/turns/id"),
    );
    assert_eq!(wrapped.as_std().get_program(), "/installed/rsi-turn-shim");
    assert_eq!(
        wrapped.as_std().get_args().collect::<Vec<_>>(),
        vec![
            "--spool-dir",
            "/state/turns/id",
            "--",
            "claude",
            "--",
            "a prompt with $HOME and `literal`"
        ]
    );
    assert_eq!(
        wrapped.as_std().get_current_dir(),
        direct.as_std().get_current_dir()
    );
    assert_eq!(
        wrapped.as_std().get_envs().collect::<Vec<_>>(),
        direct.as_std().get_envs().collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn durable_shim_setup_failure_is_a_completed_turn_with_a_terminal_diagnostic() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("stdout"), b"").unwrap();
    std::fs::write(dir.path().join("stderr"), b"").unwrap();
    std::fs::write(
        dir.path().join("exit.json"),
        "{\"exit_code\":null,\"signal\":null,\"error\":\"provider spawn failed\"}",
    )
    .unwrap();
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    let (tx, mut rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(Uuid::new_v4()));
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.data["error"], "provider spawn failed");
    assert_eq!(event.data["terminal"], true);
    assert!(turn.next_receipt().is_none());
    assert!(rx.recv().await.is_none());
    assert!(turn.complete.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test]
async fn deploy_handoff_quiesces_reader_without_a_terminal_event() {
    let dir = tempfile::tempdir().unwrap();
    // A missing spool would be a terminal read error during ordinary operation.
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().join("missing"));
    let (tx, mut rx) = mpsc::channel(10);
    turn.start(Ok(Uuid::new_v4()));
    turn.leave_running();
    turn.spawn_reader(tx);
    tokio::time::timeout(std::time::Duration::from_secs(1), turn.wait_for_handoff())
        .await
        .unwrap();
    assert!(turn.is_handed_off());
    turn.signal(nix::sys::signal::Signal::SIGQUIT).unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .is_none()
    );
    assert!(!turn.complete.load(std::sync::atomic::Ordering::Acquire));
}

#[cfg(unix)]
#[test]
fn malformed_exit_record_settles_an_unlocked_adopted_handle_as_failed() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: exit records only
    for record in [
        "malformed",
        "{\"exit_code\":999999999999}",
        "{\"signal\":0}",
    ] {
        std::fs::write(dir.path().join("exit.json"), record).unwrap();
        let mut process =
            ClaudeProcess::adopt(DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf()));
        assert_eq!(process.try_wait().unwrap().unwrap().code(), Some(1));
    }
}

#[cfg(unix)]
async fn live_codex_spool() -> (
    tempfile::TempDir,
    tokio::process::Child,
    DetachedTurn,
    mpsc::Receiver<StreamEvent>,
) {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
    let fixture = dir.path().join("native-spool");
    crate::claude::tests::install_native_claude_fixture(&fixture, "live-spool");
    let child = Command::new(fixture)
        .arg(dir.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf())
        .with_spawned_pid_for_test(child.id().unwrap());
    turn.output = TurnOutput::Codex {
        boundary: crate::codex::CodexTranscriptBoundary::ResumeUnavailable,
        rollouts: crate::codex::CodexRolloutScope::default(),
    };
    let boot = Uuid::new_v4();
    turn.custody(Uuid::new_v4(), boot).await.unwrap();
    let (tx, rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(boot));
    (dir, child, turn, rx)
}

#[cfg(unix)]
#[tokio::test]
async fn detached_codex_storage_full_is_detected_before_exit_and_only_once() {
    let (dir, mut child, turn, mut rx) = live_codex_spool().await;
    let mut stderr = tokio::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("stderr"))
        .await
        .unwrap();
    let fatal = b"2026-08-19T21:48:22.123456Z ERROR codex_rollout::recorder: failed to persist rollout: No space left on device (os error 28); error_kind=StorageFull; raw_os_error=Some(28)";
    stderr.write_all(fatal).await.unwrap();
    stderr.flush().await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), rx.recv())
            .await
            .is_err()
    );
    stderr.write_all(b"\n").await.unwrap();
    stderr.flush().await.unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.data["source"], "stderr");
    assert_eq!(event.data["terminal"], true);
    assert_eq!(
        event.data["error_class"],
        crate::codex::CODEX_STORAGE_FULL_ERROR_CLASS
    );
    assert_eq!(
        event.data["provider_event_type"],
        crate::codex::CODEX_STORAGE_FULL_PROVIDER_EVENT_TYPE
    );
    assert!(child.try_wait().unwrap().is_none());
    assert!(!dir.path().join("exit.json").exists());
    assert!(turn.next_receipt().is_none());
    stderr.write_all(fatal).await.unwrap();
    stderr.write_all(b"\n").await.unwrap();
    stderr.flush().await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), rx.recv())
            .await
            .is_err()
    );
    turn.leave_running();
    child.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn detached_codex_stderr_bounds_signal_live_shim_before_exit() {
    for unterminated in [false, true] {
        let (dir, mut child, turn, mut rx) = live_codex_spool().await;
        let bytes = if unterminated {
            vec![b'x'; PROVIDER_MAX_LINE_BYTES + 1]
        } else {
            let mut bytes = Vec::new();
            while bytes.len() <= PROVIDER_MAX_STDERR_BYTES {
                bytes.extend_from_slice(&vec![b'x'; 1024]);
                bytes.push(b'\n');
            }
            bytes
        };
        tokio::fs::write(dir.path().join("stderr"), bytes)
            .await
            .unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.data["error_class"], "provider_output_overflow");
        assert_eq!(event.data["source"], "stderr");
        assert_eq!(event.data["terminal"], true);
        assert!(turn.next_receipt().is_none());
        assert!(!dir.path().join("exit.json").exists());
        let status = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
            .await
            .unwrap()
            .unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(15), "overflow signals the owned shim");
    }
}

#[tokio::test]
async fn detached_agy_stream_decodes_like_direct_and_removes_prompt() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
    std::fs::write(
        dir.path().join("stdout"),
        include_str!("../../agy/fixtures/turn.ndjson"),
    )
    .unwrap();
    std::fs::write(dir.path().join("stdin"), b"private prompt").unwrap();
    std::fs::write(
        dir.path().join("exit.json"),
        br#"{"exit_code":7,"signal":null,"error":null}"#,
    )
    .unwrap();
    let mut turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    turn.output = TurnOutput::Antigravity {};
    let (tx, mut rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(Uuid::new_v4()));
    let mut kinds = Vec::new();
    while let Some(event) = rx.recv().await {
        kinds.push(event.event_type);
    }
    // A line that decodes to nothing (a user-input step) carries its cursor
    // on a checkpoint, as Codex lines do.
    kinds.retain(|kind| kind != "turn_spool_checkpoint");
    assert_eq!(
        kinds,
        ["system", "tool_use", "tool_result", "assistant", "result"]
    );
    assert!(
        turn.next_receipt().is_some(),
        "the init line carries its cursor"
    );
    assert_eq!(turn.exit_status().unwrap().unwrap().code(), Some(7));
    assert!(!dir.path().join("stdin").exists());
    assert!(turn.complete.load(std::sync::atomic::Ordering::Acquire));
}

/// #7473: an agy turn that exits 0 with no `result` line is a typed failure.
#[tokio::test]
async fn detached_agy_exit_zero_without_result_is_a_typed_failure() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
    std::fs::write(dir.path().join("stdout"), b"").unwrap();
    std::fs::write(
        dir.path().join("exit.json"),
        br#"{"exit_code":0,"signal":null,"error":null}"#,
    )
    .unwrap();
    let mut turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    turn.output = TurnOutput::Antigravity {};
    let (tx, mut rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(Uuid::new_v4()));
    let event = rx.recv().await.unwrap();
    assert_eq!(event.event_type, "process_error");
    assert_eq!(event.data["error_class"], crate::agy::stream::AGY_NO_RESULT);
    assert!(rx.recv().await.is_none());
}

#[cfg(unix)]
#[test]
fn detached_handle_retains_exit_evidence_after_finished_spool_cleanup() {
    for code in [0, 7] {
        let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: exit records only
        let spool = dir.path().join("turn");
        std::fs::create_dir(&spool).unwrap();
        std::fs::write(
            spool.join("exit.json"),
            format!(r#"{{"exit_code":{code},"signal":null,"error":null}}"#),
        )
        .unwrap();
        let turn = DetachedTurn::new(Uuid::new_v4(), spool.clone());
        let mut process = ClaudeProcess::adopt(turn.clone());
        assert_eq!(process.try_wait().unwrap().unwrap().code(), Some(code));
        std::fs::remove_dir_all(spool).unwrap();
        assert_eq!(turn.exit_status().unwrap().unwrap().code(), Some(code));
        assert_eq!(process.try_wait().unwrap().unwrap().code(), Some(code));
    }
}

/// A live shim holds the spool lock but has not published `shim.json` yet.
#[cfg(unix)]
async fn unpublished_codex_spool() -> (
    tempfile::TempDir,
    tokio::process::Child,
    DetachedTurn,
    mpsc::Receiver<StreamEvent>,
) {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
    let fixture = dir.path().join("native-spool");
    crate::claude::tests::install_native_claude_fixture(&fixture, "unpublished-spool");
    let child = Command::new(fixture)
        .arg(dir.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !dir.path().join("ready").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("native spool fixture ready");
    let mut turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    turn.output = TurnOutput::Codex {
        boundary: crate::codex::CodexTranscriptBoundary::ResumeUnavailable,
        rollouts: crate::codex::CodexRolloutScope::default(),
    };
    let boot = Uuid::new_v4();
    let (tx, rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(boot));
    (dir, child, turn, rx)
}

#[cfg(unix)]
#[tokio::test]
async fn adopted_codex_turn_resumes_stderr_after_the_delivered_offset() {
    let (dir, mut child, turn, mut rx) = live_codex_spool().await;
    let fatal = b"2026-08-19T21:48:22.123456Z ERROR codex_rollout::recorder: failed to persist rollout: No space left on device (os error 28); error_kind=StorageFull; raw_os_error=Some(28)\n";
    tokio::fs::write(dir.path().join("stderr"), fatal)
        .await
        .unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.data["terminal"], true);
    let cursor = dir.path().join("stderr.cursor");
    for _ in 0..100 {
        if cursor.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        std::fs::read_to_string(&cursor).unwrap(),
        fatal.len().to_string()
    );
    // Daemon restart: a new handle adopts the same spool with a fresh decoder.
    turn.leave_running();
    let mut adopted = DetachedTurn::new(turn.invocation_id, dir.path().to_path_buf());
    adopted.output = turn.output.clone();
    adopted.adopted = Some(crate::store::provider_turn_custody::ProviderTurnCustody {
        worker_scope: None,
        invocation_id: turn.invocation_id,
        session_id: Uuid::new_v4(),
        spool_dir: dir.path().to_path_buf(),
        pid: child.id().unwrap(),
        start_time: None,
        boot_id: Uuid::new_v4(),
        stdout_offset: 0,
        state: crate::store::provider_turn_custody::ProviderTurnCustodyState::Adopted,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    });
    let (tx, mut adopted_rx) = mpsc::channel(100);
    adopted.spawn_reader(tx);
    adopted.start(Ok(Uuid::new_v4()));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), adopted_rx.recv())
            .await
            .is_err(),
        "an adopted turn must not replay delivered stderr"
    );
    adopted.leave_running();
    child.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn stderr_overflow_signal_retries_until_the_shim_identity_is_proven() {
    let (dir, mut child, turn, mut rx) = unpublished_codex_spool().await;
    tokio::fs::write(
        dir.path().join("stderr"),
        vec![b'x'; PROVIDER_MAX_LINE_BYTES + 1],
    )
    .await
    .unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.data["error_class"], "provider_output_overflow");
    // The identity is published only after the overflow was reported.
    let pid = child.id().unwrap();
    tokio::fs::write(dir.path().join("shim.json"), format!("{{\"pid\":{pid}}}"))
        .await
        .unwrap();
    *turn.identity.lock().unwrap() = Some((pid, pid_start_time(pid)));
    let status = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
        .await
        .unwrap()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        status.signal(),
        Some(15),
        "the retried SIGTERM reaches the shim"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stderr_overflow_with_unprovable_shim_fails_the_turn() {
    let (dir, mut child, _turn, mut rx) = unpublished_codex_spool().await;
    tokio::fs::write(
        dir.path().join("stderr"),
        vec![b'x'; PROVIDER_MAX_LINE_BYTES + 1],
    )
    .await
    .unwrap();
    let overflow = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(overflow.data["error_class"], "provider_output_overflow");
    let failure = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failure.data["terminal"], true);
    assert!(
        failure.data["error"]
            .as_str()
            .unwrap()
            .contains("could not be terminated"),
        "{failure:?}"
    );
    child.kill().await.unwrap();
}

#[tokio::test]
async fn detached_force_stop_kills_only_the_recorded_scope() {
    // #2007: a stop that never reaches the shim (so the owned child group is
    // killed) must still clean up the scope the daemon recorded at launch.
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool identity only
    let unit = format!("seed-worker-2007-{}.scope", Uuid::new_v4());
    let other = format!("seed-worker-2007-other-{}.scope", Uuid::new_v4());
    std::fs::write(dir.path().join("scope"), &other).unwrap();
    let lock = std::fs::File::create(dir.path().join("alive.lock")).unwrap();
    lock.lock().unwrap();
    let child = Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    turn.scope = Some(unit.clone());
    let mut process = ClaudeProcess::detached_for_test(child, turn);
    let expire = expire_identity_wait_once_parked(&process, true);
    let killed = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        let (killed, ()) = tokio::join!(process.kill(), expire);
        killed
    })
    .await;
    assert!(matches!(killed, Ok(Ok(()))));
    assert_eq!(
        rsid_core::process_control::recorded_scope_kills::killed(&unit),
        1
    );
    assert_eq!(
        rsid_core::process_control::recorded_scope_kills::killed(&other),
        0
    );
}

#[test]
fn detached_turn_without_a_valid_scope_record_kills_no_scope() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool identity only
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    assert_eq!(turn.scope, None);
    std::fs::write(dir.path().join("scope"), "seed-worker-forged-valid.scope").unwrap();
    assert_eq!(turn.scope, None);
    turn.kill_recorded_scope();
    assert_eq!(
        rsid_core::process_control::recorded_scope_kills::killed("seed-worker-forged-valid.scope"),
        0
    );
}

#[test]
fn restart_restores_scope_from_store_and_ignores_forged_spool() {
    use crate::store::Store;
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: database and spool only
    let db = dir.path().join("custody.db");
    let store = Store::open_test_fixture(&db).unwrap();
    let mut session = rsid_store::test_support::make_test_session();
    session.project_id = None;
    store.insert_session(&session).unwrap();
    let invocation = Uuid::new_v4();
    let unit = format!("seed-worker-{invocation}-owned.scope");
    let forged = format!("seed-worker-{invocation}-forged.scope");
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    store.conn.execute(
        "INSERT INTO model_invocations
         (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,trigger_source,session_id,created_at)
         VALUES(?1,'session.launch','session','foreground','paid','admitted','running','launch_session',?2,?3)",
        rusqlite::params![invocation.to_string(), session.id.to_string(), at],
    ).unwrap();
    store
        .insert_provider_turn_custody(&NewProviderTurnCustody {
            invocation_id: invocation,
            session_id: session.id,
            spool_dir: dir.path().to_path_buf(),
            worker_scope: Some(unit.clone()),
            pid: 12345,
            start_time: Some(1),
            boot_id: Uuid::new_v4(),
        })
        .unwrap();
    drop(store);
    std::fs::write(dir.path().join("scope"), &forged).unwrap();
    let restarted = Store::open(&db).unwrap();
    let row = restarted
        .get_provider_turn_custody(invocation)
        .unwrap()
        .unwrap();
    assert_eq!(row.session_id, session.id);
    let adopted = DetachedTurn::adopt(row);
    adopted.kill_recorded_scope();
    assert_eq!(
        rsid_core::process_control::recorded_scope_kills::killed(&unit),
        1
    );
    assert_eq!(
        rsid_core::process_control::recorded_scope_kills::killed(&forged),
        0
    );
}

/// Hub #6325: the shim signal fence signals only a proven incarnation.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pid_incarnation_fence_signals_only_a_proven_match() {
    // Match signals.
    assert!(pid_incarnation_proven(42, Some(7_000), |pid| {
        assert_eq!(pid, 42);
        Some(7_000)
    }));
    // A reused pid (different start time) holds.
    assert!(!pid_incarnation_proven(42, Some(7_000), |_| Some(7_001)));
    // A failed live read holds.
    assert!(!pid_incarnation_proven(42, Some(7_000), |_| None));
    // No recorded start time holds, even if the live read succeeds.
    assert!(!pid_incarnation_proven(42, None, |_| Some(7_000)));
    assert!(!pid_incarnation_proven(42, None, |_| None));
}

/// The live reader of this very process agrees with itself, so the fence
/// proves the current incarnation (guards the recorded/live unit match).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pid_incarnation_fence_proves_own_live_start_time() {
    let pid = std::process::id();
    let recorded = pid_start_time(pid);
    assert!(recorded.is_some(), "own start time must be readable");
    assert!(pid_incarnation_proven(pid, recorded, pid_start_time));
    assert!(!pid_incarnation_proven(
        pid,
        recorded.map(|t| t + 1),
        pid_start_time
    ));
}

/// Hub #6336: a start time the first read missed is recorded by a later
/// `custody()` from the live shim pid's own read; the fence then proves that
/// incarnation and refuses another, and a recorded value is never overwritten.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn custody_records_a_missed_start_time_once_and_the_fence_follows() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool identity only
    std::fs::write(dir.path().join("shim.json"), br#"{"pid":4242}"#).unwrap();
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    let (session, boot) = (Uuid::new_v4(), Uuid::new_v4());

    // The first read fails: custody records the pid with no start time.
    let first = turn
        .custody_with(session, boot, |_| None, |_| true)
        .await
        .unwrap();
    assert_eq!((first.pid, first.start_time), (4242, None));
    assert!(!pid_incarnation_proven(4242, first.start_time, |_| Some(
        7_000
    )));

    // A failed retry records nothing.
    let still = turn
        .custody_with(session, boot, |_| None, |_| true)
        .await
        .unwrap();
    assert_eq!(still.start_time, None);

    // A later call reads the live pid's own start time and records it.
    let second = turn
        .custody_with(
            session,
            boot,
            |pid| {
                assert_eq!(pid, 4242);
                Some(7_000)
            },
            |_| true,
        )
        .await
        .unwrap();
    assert_eq!(second.start_time, Some(7_000));
    assert_eq!(*turn.identity.lock().unwrap(), Some((4242, Some(7_000))));

    // The fence passes for the same incarnation and refuses a different one.
    assert!(pid_incarnation_proven(4242, second.start_time, |_| Some(
        7_000
    )));
    assert!(!pid_incarnation_proven(4242, second.start_time, |_| Some(
        9_000
    )));

    // A recorded value is never read again or overwritten.
    let third = turn
        .custody_with(
            session,
            boot,
            |_| panic!("a recorded start time is not reread"),
            |_| true,
        )
        .await
        .unwrap();
    assert_eq!(third.start_time, Some(7_000));
    assert_eq!(*turn.identity.lock().unwrap(), Some((4242, Some(7_000))));
}

/// #7558: a detached Claude turn reports the expected trust notice no more
/// than the direct pipe does. A real stderr line beside it is reported alone,
/// and another provider's spool keeps every line.
#[tokio::test]
async fn detached_claude_turn_does_not_report_the_untrusted_sandbox_allow_notice() {
    let notice = super::super::stderr_notice::tests::OBSERVED;
    let diagnostics = |stderr: String, output: TurnOutput| async move {
        let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
        std::fs::write(dir.path().join("stdout"), b"{\"type\":\"result\"}\n").unwrap();
        std::fs::write(dir.path().join("stderr"), stderr).unwrap();
        std::fs::write(
            dir.path().join("exit.json"),
            br#"{"exit_code":0,"signal":null,"error":null}"#,
        )
        .unwrap();
        let mut turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
        turn.output = output;
        let (tx, mut rx) = mpsc::channel(100);
        turn.spawn_reader(tx);
        turn.start(Ok(Uuid::new_v4()));
        let mut errors = Vec::new();
        while let Some(event) = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the spool reader finishes")
        {
            if event.data["source"] == "stderr" {
                errors.push(event.data["error"].as_str().unwrap().to_string());
            }
        }
        errors
    };
    assert_eq!(
        diagnostics(format!("{notice}\n"), TurnOutput::Claude).await,
        Vec::<String>::new()
    );
    assert_eq!(
        diagnostics(format!("{notice}\nreal diagnostic\n"), TurnOutput::Claude).await,
        vec!["real diagnostic".to_string()]
    );
    assert_eq!(
        diagnostics(format!("{notice}\n"), TurnOutput::Antigravity {}).await,
        vec![notice.to_string()]
    );
}

struct AdoptionFixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    own_root: PathBuf,
    own: PathBuf,
    foreign: PathBuf,
    invocation: Uuid,
    spool: PathBuf,
}

impl AdoptionFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool and sandbox paths only
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let own_root = root.join("sandboxes/own");
        std::fs::create_dir_all(&own_root).unwrap();
        let invocation = Uuid::new_v4();
        let spool = root.join("turns").join(invocation.to_string());
        std::fs::create_dir_all(&spool).unwrap();
        Self {
            own: crate::worker_isolation::fenced_codex_home(&own_root),
            foreign: crate::worker_isolation::fenced_codex_home(&root.join("sandboxes/foreign")),
            _dir: dir,
            root,
            own_root,
            invocation,
            spool,
        }
    }

    fn row(&self) -> crate::store::provider_turn_custody::ProviderTurnCustody {
        crate::store::provider_turn_custody::ProviderTurnCustody {
            invocation_id: self.invocation,
            session_id: Uuid::new_v4(),
            spool_dir: self.spool.clone(),
            worker_scope: None,
            pid: 1,
            start_time: None,
            boot_id: Uuid::new_v4(),
            stdout_offset: 0,
            state: crate::store::provider_turn_custody::ProviderTurnCustodyState::Adopted,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn spool_scope(&self, rollouts: Option<crate::codex::CodexRolloutScope>) {
        let mut codex = serde_json::json!({
            "boundary": crate::codex::CodexTranscriptBoundary::ResumeUnavailable,
        });
        if let Some(rollouts) = rollouts {
            codex["rollouts"] = serde_json::to_value(rollouts).unwrap();
        }
        std::fs::write(
            self.spool.join("output.json"),
            serde_json::json!({ "Codex": codex }).to_string(),
        )
        .unwrap();
    }

    fn launch(&self, fenced: bool, rollouts: crate::codex::CodexRolloutScope) {
        let path = launch_confinement_path(&self.spool, self.invocation).unwrap();
        let _ = std::fs::remove_file(&path);
        write_launch_confinement(
            &self.spool,
            self.invocation,
            &LaunchConfinement {
                fenced,
                rollouts,
                awaits_new_thread: false,
                resumed_thread: None,
                pending_binding: None,
                turn_started: false,
            },
        )
        .unwrap();
    }

    fn adopted_scope(&self, sandbox: Option<&Path>) -> Result<crate::codex::CodexRolloutScope> {
        DetachedTurn::adopt_with_output(self.row(), rsi_common::SessionProvider::Codex, sandbox)
            .map(|turn| match turn.output {
                TurnOutput::Codex { rollouts, .. } => rollouts,
                _ => panic!("a Codex decoder expected"),
            })
    }
}

const OFF_AND_PROBE: [rsi_common::worker_fs_isolation::WorkerFsIsolationMode; 2] = [
    rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Off,
    rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Probe,
];

#[test]
fn the_launch_confinement_record_is_written_beside_the_spool_in_the_turns_dir() {
    let fixture = AdoptionFixture::new();
    let own = crate::codex::CodexRolloutScope::fenced(fixture.own.clone());
    fixture.launch(true, own.clone());
    let path = launch_confinement_path(&fixture.spool, fixture.invocation).unwrap();
    assert_eq!(
        path,
        fixture
            .root
            .join("turns")
            .join(format!("{}.launch.json", fixture.invocation))
    );
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions())
            & 0o777,
        0o600
    );
    assert_eq!(
        read_launch_confinement(&fixture.row()).unwrap(),
        Some(LaunchConfinement {
            fenced: true,
            rollouts: own,
            awaits_new_thread: false,
            resumed_thread: None,
            pending_binding: None,
            turn_started: false,
        })
    );
}

#[test]
fn a_fenced_turn_readopted_under_off_or_probe_reads_only_its_own_sandbox_home() {
    let fixture = AdoptionFixture::new();
    let own = crate::codex::CodexRolloutScope::fenced(fixture.own.clone());
    for launch_scope in [own.clone(), crate::codex::CodexRolloutScope::default()] {
        let record = LaunchConfinement {
            fenced: true,
            rollouts: launch_scope,
            awaits_new_thread: false,
            resumed_thread: None,
            pending_binding: None,
            turn_started: false,
        };
        for mode in OFF_AND_PROBE {
            assert_eq!(
                adopted_rollout_scope(Some(&record), mode, Some(&fixture.own_root)).unwrap(),
                own,
                "{mode:?}"
            );
            assert!(adopted_rollout_scope(Some(&record), mode, None).is_err());
        }
    }

    fixture.launch(true, own.clone());
    fixture.spool_scope(None);
    assert_eq!(fixture.adopted_scope(Some(&fixture.own_root)).unwrap(), own);
    assert!(fixture.adopted_scope(None).is_err());
}

#[test]
fn an_unfenced_turn_under_off_or_probe_keeps_the_operator_scope() {
    let fixture = AdoptionFixture::new();
    let record = LaunchConfinement {
        fenced: false,
        rollouts: crate::codex::CodexRolloutScope::default(),
        awaits_new_thread: false,
        resumed_thread: None,
        pending_binding: None,
        turn_started: false,
    };
    for mode in OFF_AND_PROBE {
        assert_eq!(
            adopted_rollout_scope(Some(&record), mode, Some(&fixture.own_root)).unwrap(),
            crate::codex::CodexRolloutScope::default(),
            "{mode:?}"
        );
    }

    fixture.launch(false, crate::codex::CodexRolloutScope::default());
    fixture.spool_scope(None);
    assert_eq!(
        fixture.adopted_scope(Some(&fixture.own_root)).unwrap(),
        crate::codex::CodexRolloutScope::default()
    );
}

#[test]
fn under_enforce_a_launch_record_claiming_unfenced_still_gets_only_its_own_sandbox_home() {
    let fixture = AdoptionFixture::new();
    let own = crate::codex::CodexRolloutScope::fenced(fixture.own.clone());
    let enforce = rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Enforce;
    for rollouts in [crate::codex::CodexRolloutScope::default(), own.clone()] {
        let record = LaunchConfinement {
            fenced: false,
            rollouts,
            awaits_new_thread: false,
            resumed_thread: None,
            pending_binding: None,
            turn_started: false,
        };
        assert_eq!(
            adopted_rollout_scope(Some(&record), enforce, Some(&fixture.own_root)).unwrap(),
            own
        );
        assert!(adopted_rollout_scope(Some(&record), enforce, None).is_err());
    }
    let foreign = LaunchConfinement {
        fenced: false,
        rollouts: crate::codex::CodexRolloutScope::fenced(fixture.foreign.clone()),
        awaits_new_thread: false,
        resumed_thread: None,
        pending_binding: None,
        turn_started: false,
    };
    assert!(adopted_rollout_scope(Some(&foreign), enforce, Some(&fixture.own_root)).is_err());
}

#[test]
fn a_spool_scope_that_disagrees_with_the_launch_record_is_ignored() {
    let fixture = AdoptionFixture::new();
    let own = crate::codex::CodexRolloutScope::fenced(fixture.own.clone());
    let foreign = crate::codex::CodexRolloutScope::fenced(fixture.foreign.clone());

    fixture.launch(true, own.clone());
    fixture.spool_scope(Some(foreign.clone()));
    assert_eq!(fixture.adopted_scope(Some(&fixture.own_root)).unwrap(), own);
    fixture.spool_scope(Some(crate::codex::CodexRolloutScope::default()));
    assert_eq!(fixture.adopted_scope(Some(&fixture.own_root)).unwrap(), own);

    fixture.launch(false, crate::codex::CodexRolloutScope::default());
    fixture.spool_scope(Some(foreign));
    assert_eq!(
        fixture.adopted_scope(Some(&fixture.own_root)).unwrap(),
        crate::codex::CodexRolloutScope::default()
    );
}

#[test]
fn a_launch_record_naming_another_sandbox_home_is_refused() {
    let fixture = AdoptionFixture::new();
    fixture.launch(
        false,
        crate::codex::CodexRolloutScope::shared(fixture.root.join("shared-home")),
    );
    fixture.spool_scope(None);
    let shared_turn = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    assert!(!shared_turn.uses_private_codex_history());
    assert_eq!(
        match shared_turn.output {
            TurnOutput::Codex { rollouts, .. } => rollouts,
            _ => panic!("a Codex decoder expected"),
        },
        crate::codex::CodexRolloutScope::shared(fixture.root.join("shared-home"))
    );

    let path = launch_confinement_path(&fixture.spool, fixture.invocation).unwrap();
    let _ = std::fs::remove_file(&path);
    write_launch_confinement(
        &fixture.spool,
        fixture.invocation,
        &LaunchConfinement {
            fenced: false,
            rollouts: crate::codex::CodexRolloutScope::default(),
            awaits_new_thread: true,
            resumed_thread: None,
            pending_binding: None,
            turn_started: false,
        },
    )
    .unwrap();
    let initial = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    assert!(initial.awaits_new_thread());
    assert!(!initial.codex_turn_started());
    initial.record_codex_thread_bound("bound-thread").unwrap();
    initial.record_codex_thread_bound("ignored-thread").unwrap();
    initial.record_codex_turn_started().unwrap();
    let readopted = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    assert!(!readopted.awaits_new_thread());
    assert!(readopted.codex_turn_started());
    assert_eq!(readopted.resumed_thread.as_deref(), Some("bound-thread"));

    fixture.launch(
        true,
        crate::codex::CodexRolloutScope::fenced(fixture.foreign.clone()),
    );
    fixture.spool_scope(Some(crate::codex::CodexRolloutScope::fenced(
        fixture.own.clone(),
    )));
    assert!(fixture.adopted_scope(Some(&fixture.own_root)).is_err());
}

#[test]
fn pending_codex_thread_binding_reconciles_committed_and_uncommitted_restarts() {
    let fixture = AdoptionFixture::new();
    let private_home = fixture.root.join("turns").join("codex-private");
    let private_scope = crate::codex::CodexRolloutScope::retained_for_test(private_home);
    fixture.spool_scope(None);

    let write_awaiting = |rollouts: crate::codex::CodexRolloutScope| {
        let path = launch_confinement_path(&fixture.spool, fixture.invocation).unwrap();
        let _ = std::fs::remove_file(&path);
        write_launch_confinement(
            &fixture.spool,
            fixture.invocation,
            &LaunchConfinement {
                fenced: rollouts.uses_private_home(),
                rollouts,
                awaits_new_thread: true,
                resumed_thread: None,
                pending_binding: None,
                turn_started: false,
            },
        )
        .unwrap();
    };

    write_awaiting(private_scope.clone());
    let live = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    live.record_codex_thread_binding_pending("new-thread", Some("old-thread"))
        .unwrap();
    assert!(
        has_confirmed_private_codex_binding_in_launch_record(&fixture.row(), Some("new-thread"))
            .unwrap()
    );
    assert!(
        !has_confirmed_private_codex_binding_in_launch_record(&fixture.row(), Some("old-thread"))
            .unwrap()
    );

    let mut committed = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    committed
        .reconcile_codex_thread_binding(Some("new-thread"))
        .unwrap();
    assert!(!committed.awaits_new_thread());
    assert_eq!(committed.resumed_thread.as_deref(), Some("new-thread"));
    assert!(committed.has_confirmed_private_codex_binding(Some("new-thread")));
    assert_eq!(
        read_launch_confinement(&fixture.row())
            .unwrap()
            .unwrap()
            .pending_binding,
        None
    );

    write_awaiting(private_scope.clone());
    let live = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    live.record_codex_thread_binding_pending("new-thread", Some("old-thread"))
        .unwrap();
    let mut uncommitted = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    uncommitted
        .reconcile_codex_thread_binding(Some("old-thread"))
        .unwrap();
    assert!(uncommitted.awaits_new_thread());
    assert_eq!(uncommitted.resumed_thread, None);
    assert!(!uncommitted.has_confirmed_private_codex_binding(Some("old-thread")));
    assert_eq!(
        read_launch_confinement(&fixture.row())
            .unwrap()
            .unwrap()
            .pending_binding,
        None
    );

    write_awaiting(private_scope.clone());
    let live = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    live.record_codex_thread_binding_pending("same-thread", Some("same-thread"))
        .unwrap();
    let mut unchanged = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    unchanged
        .reconcile_codex_thread_binding(Some("same-thread"))
        .unwrap();
    assert!(unchanged.awaits_new_thread());
    assert!(!unchanged.has_confirmed_private_codex_binding(Some("same-thread")));

    write_awaiting(private_scope);
    let live = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    live.record_codex_turn_started().unwrap();
    let mut turn_only = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    turn_only
        .reconcile_codex_thread_binding(Some("old-thread"))
        .unwrap();
    assert!(!turn_only.awaits_new_thread());
    assert!(!turn_only.has_confirmed_private_codex_binding(Some("old-thread")));

    write_awaiting(crate::codex::CodexRolloutScope::shared_for_test(
        fixture.root.join("shared-home"),
    ));
    let shared_live = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    shared_live
        .record_codex_thread_binding_pending("shared-new", Some("shared-old"))
        .unwrap();
    let mut shared_committed = DetachedTurn::adopt_with_output(
        fixture.row(),
        rsi_common::SessionProvider::Codex,
        Some(&fixture.own_root),
    )
    .unwrap();
    shared_committed
        .reconcile_codex_thread_binding(Some("shared-new"))
        .unwrap();
    assert!(!shared_committed.awaits_new_thread());
    assert_eq!(
        shared_committed.resumed_thread.as_deref(),
        Some("shared-new")
    );
    assert!(!shared_committed.has_confirmed_private_codex_binding(Some("shared-new")));
}

#[test]
fn a_turn_without_a_launch_record_follows_the_current_mode_and_never_the_spool() {
    let fixture = AdoptionFixture::new();
    let own = crate::codex::CodexRolloutScope::fenced(fixture.own.clone());
    for mode in OFF_AND_PROBE {
        assert_eq!(
            adopted_rollout_scope(None, mode, Some(&fixture.own_root)).unwrap(),
            crate::codex::CodexRolloutScope::default(),
            "{mode:?}"
        );
    }
    let enforce = rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Enforce;
    assert_eq!(
        adopted_rollout_scope(None, enforce, Some(&fixture.own_root)).unwrap(),
        own
    );
    assert!(adopted_rollout_scope(None, enforce, None).is_err());

    fixture.spool_scope(Some(crate::codex::CodexRolloutScope::fenced(
        fixture.foreign.clone(),
    )));
    let expected = if crate::worker_isolation::mode() == enforce {
        own
    } else {
        crate::codex::CodexRolloutScope::default()
    };
    assert_eq!(
        fixture.adopted_scope(Some(&fixture.own_root)).unwrap(),
        expected
    );
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
enum Plant {
    Link,
    Fifo,
    Hardlink,
}

#[cfg(target_os = "linux")]
const PLANTS: [Plant; 3] = [Plant::Link, Plant::Fifo, Plant::Hardlink];

#[cfg(target_os = "linux")]
const REFUSAL: &str = "not a plain, singly linked turn spool file";

#[cfg(target_os = "linux")]
fn plant(kind: Plant, at: &Path, victim: &Path) {
    let _ = std::fs::remove_file(at);
    match kind {
        Plant::Link => std::os::unix::fs::symlink(victim, at).unwrap(),
        Plant::Fifo => nix::unistd::mkfifo(
            at,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap(),
        Plant::Hardlink => std::fs::hard_link(victim, at).unwrap(),
    }
}

#[cfg(target_os = "linux")]
fn victim_file(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    path
}

#[cfg(target_os = "linux")]
#[test]
fn planted_spool_records_are_refused_and_host_files_stay_untouched_8880() {
    for kind in PLANTS {
        let fixture = AdoptionFixture::new();
        let (root, spool) = (fixture.root.clone(), fixture.spool.clone());
        let turn = DetachedTurn::new(fixture.invocation, spool.clone());
        let body = r#"{"pid":1,"exit_code":0}"#;
        let victim = victim_file(&root, "victim", body);

        plant(kind, &spool.join("shim.json"), &victim);
        let error = turn.shim_pid().unwrap_err().to_string();
        assert!(error.contains(REFUSAL), "{kind:?}: {error}");

        plant(kind, &spool.join("exit.json"), &victim);
        assert_eq!(turn.exit_status().unwrap().unwrap().code(), Some(1));

        plant(kind, &spool.join("alive.lock"), &victim);
        let error = lock_held(&spool).unwrap_err().to_string();
        assert!(error.contains(REFUSAL), "{kind:?}: {error}");
        std::fs::remove_file(spool.join("alive.lock")).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), body);

        let cursor = victim_file(&root, "cursor-victim", "7");
        plant(kind, &spool.join("stderr.cursor"), &cursor);
        assert_eq!(turn.load_stderr_cursor(), 0, "{kind:?}");
        plant(kind, &spool.join("stderr.cursor.tmp"), &cursor);
        turn.store_stderr_cursor(&mut StderrTail {
            position: 11,
            ..StderrTail::default()
        });
        assert_eq!(std::fs::read_to_string(&cursor).unwrap(), "7", "{kind:?}");
        let stored = spool.join("stderr.cursor");
        assert!(std::fs::symlink_metadata(&stored).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&stored).unwrap(), "11");

        let decoder = victim_file(&root, "decoder-victim", "\"Claude\"");
        plant(kind, &spool.join("output.json"), &decoder);
        let error = DetachedTurn::adopt_with_output(
            fixture.row(),
            rsi_common::SessionProvider::Claude,
            None,
        )
        .map(|_| ())
        .unwrap_err()
        .to_string();
        assert!(error.contains(REFUSAL), "{kind:?}: {error}");

        let launch = victim_file(&root, "launch-victim", "{}");
        let record = launch_confinement_path(&spool, fixture.invocation).unwrap();
        plant(kind, &record, &launch);
        let error = fixture.adopted_scope(None).unwrap_err().to_string();
        assert!(error.contains(REFUSAL), "{kind:?}: {error}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn oversized_spool_records_are_refused_8880() {
    let fixture = AdoptionFixture::new();
    let turn = DetachedTurn::new(fixture.invocation, fixture.spool.clone());
    let pad = " ".repeat(70_000);
    std::fs::write(
        fixture.spool.join("exit.json"),
        format!("{{\"exit_code\":0}}{pad}"),
    )
    .unwrap();
    assert_eq!(turn.exit_status().unwrap().unwrap().code(), Some(1));
    std::fs::write(
        fixture.spool.join("shim.json"),
        format!("{{\"pid\":1}}{pad}"),
    )
    .unwrap();
    assert!(
        turn.shim_pid()
            .unwrap_err()
            .to_string()
            .contains("oversized")
    );
    std::fs::write(
        fixture.spool.join("output.json"),
        format!("\"Claude\"{pad}"),
    )
    .unwrap();
    let error =
        DetachedTurn::adopt_with_output(fixture.row(), rsi_common::SessionProvider::Claude, None)
            .map(|_| ())
            .unwrap_err()
            .to_string();
    assert!(error.contains("oversized"), "{error}");
}

#[cfg(target_os = "linux")]
async fn reader_refusal(turn: DetachedTurn) -> String {
    let (tx, mut rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(Uuid::new_v4()));
    let events = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    })
    .await
    .expect("a planted spool file never hangs the reader");
    assert_eq!(events.len(), 1, "only the refusal reaches the session");
    assert_eq!(events[0].event_type, "process_error");
    assert_eq!(events[0].data["terminal"], true);
    events[0].data["error"].as_str().unwrap().to_string()
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn planted_spool_streams_end_in_a_typed_refusal_without_host_bytes_8880() {
    for kind in PLANTS {
        for (name, codex) in [("stdout", false), ("stderr", false), ("stderr", true)] {
            let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
            let spool = dir.path().join("spool");
            std::fs::create_dir(&spool).unwrap();
            let victim = victim_file(
                dir.path(),
                "victim",
                "{\"type\":\"assistant\",\"exit_code\":0,\"text\":\"HOST-BYTES-8880\"}\n",
            );
            std::fs::write(spool.join("stdout"), "").unwrap();
            if name != "stdout" && !codex {
                std::fs::write(spool.join("exit.json"), "{\"exit_code\":0}").unwrap();
            }
            plant(kind, &spool.join(name), &victim);
            let mut turn = DetachedTurn::new(Uuid::new_v4(), spool);
            if codex {
                turn.output = TurnOutput::Codex {
                    boundary: crate::codex::CodexTranscriptBoundary::ResumeUnavailable,
                    rollouts: crate::codex::CodexRolloutScope::default(),
                };
            }
            let error = reader_refusal(turn).await;
            assert!(error.contains(REFUSAL), "{kind:?} {name}: {error}");
        }

        let fixture = AdoptionFixture::new();
        let body = "{\"type\":\"result\",\"text\":\"HOST-BYTES-8880\"}\n";
        let victim = victim_file(&fixture.root, "victim", body);
        plant(kind, &fixture.spool.join("stdout"), &victim);
        let mut row = fixture.row();
        row.stdout_offset = body.len() as u64;
        let turn = DetachedTurn::adopt(row);
        let error = turn
            .consumed_terminal_event()
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(error.to_string().contains(REFUSAL), "{kind:?}: {error}");
        let mut replayed = 0;
        let error = turn
            .replay_consumed_stdout(|_| replayed += 1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(REFUSAL), "{kind:?}: {error}");
        assert_eq!(replayed, 0);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_sparse_stdout_spool_is_refused_instead_of_streamed_8880() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: sparse spool only
    std::fs::File::create(dir.path().join("stdout"))
        .unwrap()
        .set_len(1 << 40)
        .unwrap();
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    let error = reader_refusal(turn).await;
    assert!(error.contains("never ends within its bound"), "{error}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_planted_lock_does_not_stop_a_proven_shim_being_signalled_8880() {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
    let mut child = Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    std::fs::write(
        dir.path().join("shim.json"),
        format!("{{\"pid\":{}}}", child.id().unwrap()),
    )
    .unwrap();
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf())
        .with_spawned_pid_for_test(child.id().unwrap());
    turn.custody(Uuid::new_v4(), Uuid::new_v4()).await.unwrap();
    plant(
        Plant::Fifo,
        &dir.path().join("alive.lock"),
        &dir.path().join("unused"),
    );
    turn.signal(nix::sys::signal::Signal::SIGKILL).unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.signal(), Some(nix::libc::SIGKILL));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shim_json_naming_an_unrelated_live_process_is_refused_and_never_signalled_8894() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool identity only
    let mut bystander = Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = bystander.id().unwrap();
    let lock = std::fs::File::create(dir.path().join("alive.lock")).unwrap();
    lock.lock().unwrap();
    std::fs::write(dir.path().join("shim.json"), format!("{{\"pid\":{pid}}}")).unwrap();
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());

    let error = turn
        .custody(Uuid::new_v4(), Uuid::new_v4())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("turn_shim_identity_refused"), "{error}");
    assert!(turn.identity.lock().unwrap().is_none());
    let error = turn
        .signal(nix::sys::signal::Signal::SIGKILL)
        .unwrap_err()
        .to_string();
    assert!(error.contains("turn_shim_identity_pending"), "{error}");
    assert!(bystander.try_wait().unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_process_carrying_the_turns_invocation_id_is_proven_at_custody_8894() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool identity only
    let invocation = Uuid::new_v4();
    let mut shim = Command::new("sleep")
        .arg("60")
        .env(
            rsi_common::identity::ENV_MODEL_INVOCATION_ID,
            invocation.to_string(),
        )
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = shim.id().unwrap();
    std::fs::write(dir.path().join("shim.json"), format!("{{\"pid\":{pid}}}")).unwrap();
    let turn = DetachedTurn::new(invocation, dir.path().to_path_buf());
    let row = turn.custody(Uuid::new_v4(), Uuid::new_v4()).await.unwrap();
    assert_eq!(row.pid, pid);
    assert_eq!(row.start_time, pid_start_time(pid));
    let other = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    assert!(
        other
            .custody(Uuid::new_v4(), Uuid::new_v4())
            .await
            .unwrap_err()
            .to_string()
            .contains("turn_shim_identity_refused")
    );
    shim.kill().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn planted_exit_links_leave_done_and_abandonment_as_with_no_file_8894() {
    let dangling = |root: &Path| root.join("nowhere");
    let existing = |root: &Path| victim_file(root, "host-file", "{\"exit_code\":0}");
    let targets: [&dyn Fn(&Path) -> PathBuf; 2] = [&dangling, &existing];
    for target in targets {
        let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
        let root = dir.path();
        let spool = root.join("spool");
        std::fs::create_dir(&spool).unwrap();
        let lease = std::fs::File::create(spool.join("alive.lock")).unwrap();
        lease.lock().unwrap();
        std::fs::write(spool.join("shim.json"), "{\"pid\":1234}").unwrap();
        std::fs::write(spool.join("stdout"), b"").unwrap();
        std::os::unix::fs::symlink(target(root), spool.join("exit.json")).unwrap();
        let turn = DetachedTurn::new(Uuid::new_v4(), spool.clone());
        let (tx, mut rx) = mpsc::channel(100);
        turn.spawn_reader(tx);
        turn.start(Ok(Uuid::new_v4()));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), rx.recv())
                .await
                .is_err(),
            "a planted link must not end the turn"
        );
        drop(lease);
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let error = event.data["error"].as_str().unwrap();
        assert!(
            error.contains("released its lock without an exit record"),
            "{error}"
        );
        assert!(!turn.complete.load(std::sync::atomic::Ordering::Acquire));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unlinked_shim_json_does_not_hide_abandonment_8894() {
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
    std::fs::write(dir.path().join("alive.lock"), b"").unwrap();
    std::fs::write(dir.path().join("stdout"), b"").unwrap();
    let turn = DetachedTurn::new(Uuid::new_v4(), dir.path().to_path_buf());
    *turn.identity.lock().unwrap() = Some((4242, None));
    let (tx, mut rx) = mpsc::channel(100);
    turn.spawn_reader(tx);
    turn.start(Ok(Uuid::new_v4()));
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        event.data["error"]
            .as_str()
            .unwrap()
            .contains("released its lock without an exit record")
    );
}
