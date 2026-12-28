//! #9604: End-to-end tests for `D3c` `seedd --probation-gate` canary probation, WAL `NO_CKPT_ON_CLOSE`, and non-UTF-8 Unix path hardening.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use rsi_common::issue_workspace::CreateIssueV2RequestV1;
use rsi_common::seed_memory::{SeedMemoryKind, SeedMemoryNoteParams, SeedMemoryScope};
use rsi_common::types::{
    ConversationEvent, EventType, Project, Role, SessionProvider, SessionStatus,
};
use rsid_core::error::DaemonError;
use rsid_providers::claude::LaunchConfig;
use rsid_providers::starting_session::build_starting_session;
use rsid_store::store::page_cache::MAIN_CACHE_KIB;
use rsid_store::store::seed_probation::capture_source_db_fingerprint;
use rsid_store::store::{SEED_SCHEMA_BASELINE_VERSION, SEED_SCHEMA_BASELINE_VERSION_KEY, Store};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use support::{disk_scratch, isolate, repository, run_until_exit, seedd_command, text};
use uuid::Uuid;

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn copy_seedd_candidate(dest: &Path) -> String {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).expect("create candidate parent dir");
    }
    fs::copy(env!("CARGO_BIN_EXE_seedd"), dest).expect("copy seedd binary");
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).expect("chmod candidate 0755");
    hex::encode(Sha256::digest(fs::read(dest).expect("read copied seedd")))
}

fn populate_l14_seed_db(db_path: &Path, repo: &Path) {
    let store = Store::open_seed(db_path).expect("open_seed populated L14 db");
    let now = Utc::now();

    let project = Project {
        id: Uuid::new_v4(),
        name: "l14-probation-project".to_string(),
        path: Some(repo.to_path_buf()),
        description: Some("L14 populated seed.db fixture".to_string()),
        color: Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: now,
        updated_at: now,
    };
    store.insert_project(&project).expect("insert_project");

    let session_id = Uuid::new_v4();
    let mut session = build_starting_session(
        &LaunchConfig::for_query("L14 populated session prompt"),
        session_id,
        SessionProvider::Claude,
        repo,
        Some(project.id),
        Default::default(),
        None,
        0,
        None,
        None,
        None,
    );
    session.claude_session_id = Some("l14-native-session-1".to_string());
    session.status = SessionStatus::Completed;
    store.insert_session(&session).expect("insert_session");
    store
        .record_session_launch_provenance(
            session_id,
            repo.to_str().expect("utf-8 repo path"),
            Some(project.id),
            false,
            false,
        )
        .expect("record launch provenance");

    store
        .insert_event(&ConversationEvent {
            id: 0,
            session_id,
            sequence: 1,
            event_type: EventType::Message,
            role: Some(Role::User),
            created_at: now,
            content: "L14 user message that must survive probation".to_string(),
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        })
        .expect("insert user event");
    store
        .insert_event(&ConversationEvent {
            id: 0,
            session_id,
            sequence: 2,
            event_type: EventType::Message,
            role: Some(Role::Assistant),
            created_at: now,
            content: "L14 assistant reply that must survive probation".to_string(),
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        })
        .expect("insert assistant event");

    store
        .seed_memory_note(
            &SeedMemoryNoteParams {
                scope: SeedMemoryScope::Personal,
                kind: SeedMemoryKind::Decision,
                text: "Always verify backward compatibility before binary probation.".to_string(),
                author_kind: None,
                author_session_id: None,
                author_model: None,
                source_session_id: None,
                source_event_sequence: None,
                source_byte_start: None,
                source_byte_end: None,
                claim_operator_direct: true,
            },
            true,
            Some(&[]),
            None,
        )
        .expect("seed D2 memory item");

    store
        .create_issue_workspace(&CreateIssueV2RequestV1 {
            project_id: project.id,
            title: "L14 baseline issue".to_string(),
            body: "Preserved across probation canary".to_string(),
            priority: Some(2),
            labels: vec!["seed".to_string()],
            assignee: None,
            idempotency_key: "l14-probation-issue-1".to_string(),
        })
        .expect("create_issue_workspace");

    let now_str = now.to_rfc3339_opts(SecondsFormat::Nanos, true);
    store
        .conn
        .execute(
            "INSERT INTO operator_todos
             (id, scope, project_id, todo_key, title, how, link, priority, added_by, status, created_at, updated_at)
             VALUES (?1, 'global', NULL, 'l14-probation-todo', 'Verify rollback', 'Run seedd --probation-gate', NULL, 2, 'operator', 'open', ?2, ?2)",
            params![Uuid::new_v4().to_string(), &now_str],
        )
        .expect("insert operator_todo");
}

fn run_probation_gate(isolate_root: &Path, candidate: &Path, home: &Path) -> Output {
    fs::create_dir_all(isolate_root).expect("create isolate root");
    let mut command = seedd_command("/usr/bin:/bin");
    command
        .arg("--probation-gate")
        .arg("--candidate")
        .arg(candidate)
        .arg("--home")
        .arg(home);
    let isolated =
        isolate::isolate_with(&mut command, isolate_root, true, None).expect("private namespace");
    assert_eq!(isolated.root, isolate_root.canonicalize().expect("canon"));
    run_until_exit(&mut command, Duration::from_secs(90))
        .expect("seedd --probation-gate must finish within 90s")
}

fn parse_receipt(output: &Output, label: &str) -> Value {
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!("{label}: stdout is not valid SeedProbationReceiptV1 JSON: {error}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    })
}

fn write_wrapper(path: &Path, body: &str, mode: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create wrapper parent");
    }
    fs::write(path, body).expect("write wrapper");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod wrapper");
}

fn encode_base64_lines(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() / 3 + 2) * 4 + bytes.len() / 57 + 4);
    let mut line_len = 0usize;
    let push_ch = |ch: char, out: &mut String, line_len: &mut usize| {
        out.push(ch);
        *line_len += 1;
        if *line_len == 76 {
            out.push('\n');
            *line_len = 0;
        }
    };
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        push_ch(
            char::from(TABLE[((triple >> 18) & 0x3f) as usize]),
            &mut out,
            &mut line_len,
        );
        push_ch(
            char::from(TABLE[((triple >> 12) & 0x3f) as usize]),
            &mut out,
            &mut line_len,
        );
        if chunk.len() > 1 {
            push_ch(
                char::from(TABLE[((triple >> 6) & 0x3f) as usize]),
                &mut out,
                &mut line_len,
            );
        } else {
            push_ch('=', &mut out, &mut line_len);
        }
        if chunk.len() > 2 {
            push_ch(
                char::from(TABLE[(triple & 0x3f) as usize]),
                &mut out,
                &mut line_len,
            );
        } else {
            push_ch('=', &mut out, &mut line_len);
        }
    }
    if line_len > 0 {
        out.push('\n');
    }
    out
}

// #9604: build a self-contained Landlock-compatible wrapper that extracts the embedded `seedd` binary into its own granted `$home/.wrapped-seedd` so test candidates need zero access outside probation scratch.
fn write_self_extracting_wrapper(path: &Path, seedd_b64: &str, body: &str) {
    let script = format!(
        "#!/bin/sh\nset -eu\nhome=\"\"\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--home\" ]; then home=\"$arg\"; fi\n  prev=\"$arg\"\ndone\nreal_seedd=\"$home/.wrapped-seedd\"\nif [ ! -x \"$real_seedd\" ]; then\n  awk '/^# __SEEDD_PAYLOAD_BEGIN__$/ {{p=1; next}} p {{print}}' \"$0\" | (base64 -d 2>/dev/null || base64 -D) > \"$real_seedd.tmp\"\n  chmod 0700 \"$real_seedd.tmp\"\n  mv \"$real_seedd.tmp\" \"$real_seedd\"\nfi\n{body}\n# __SEEDD_PAYLOAD_BEGIN__\n{seedd_b64}"
    );
    write_wrapper(path, &script, 0o755);
}

fn write_post_shutdown_sql_bump_wrapper(path: &Path, seedd_b64: &str, sql: &str) {
    let body = format!(
        r#"child=""
on_term() {{
  if [ -n "$child" ]; then
    kill -TERM "$child" 2>/dev/null || true
    wait "$child" || true
  fi
  rm -f "$real_seedd"
  /usr/bin/sqlite3 "$home/seed.db" "{sql}"
  exit 0
}}
trap on_term TERM INT HUP
"$real_seedd" "$@" &
child=$!
wait "$child"
status=$?
rm -f "$real_seedd"
exit "$status""#
    );
    write_self_extracting_wrapper(path, seedd_b64, &body);
}

#[test]
fn valid_candidate_passes_probation_gate_on_populated_l14_db_leaving_live_db_untouched() {
    if support::skip_if_already_seatbelt_confined(
        "valid_candidate_passes_probation_gate_on_populated_l14_db_leaving_live_db_untouched",
    ) {
        return;
    }

    let scratch = disk_scratch();
    let live_home = scratch.path().join("live-home");
    fs::create_dir_all(&live_home).expect("create live home");
    let repo = repository(&scratch.path().join("live-repo"));
    let live_db = live_home.join("seed.db");
    populate_l14_seed_db(&live_db, &repo);
    let builds = scratch.path().join("builds");
    fs::create_dir(&builds).unwrap();
    fs::set_permissions(&builds, fs::Permissions::from_mode(0o700)).unwrap();
    let floor = u32::MAX.to_string();
    let settings = [
        ("build_volume_dir", builds.to_str().unwrap()),
        ("build_min_free_gib", floor.as_str()),
    ];
    {
        let store = Store::open_seed(&live_db).unwrap();
        for (key, value) in settings {
            store.set_daemon_setting(key, value).unwrap();
        }
    }

    let candidate = scratch.path().join("candidates/good-seedd");
    let expected_sha256 = copy_seedd_candidate(&candidate);

    let fp_before = capture_source_db_fingerprint(&live_db).expect("fp before");
    let bytes_before = fs::read(&live_db).expect("bytes before");
    assert!(!sidecar_path(&live_db, "-wal").exists());
    assert!(!sidecar_path(&live_db, "-shm").exists());

    let output = run_probation_gate(&scratch.path().join("iso-good"), &candidate, &live_home);
    let receipt = parse_receipt(&output, "valid candidate populated L14");
    assert!(
        output.status.success(),
        "valid candidate must pass --probation-gate:\nstdout:\n{}\nstderr:\n{}",
        text(&output.stdout),
        text(&output.stderr)
    );
    assert_eq!(receipt["schema"], "seed.probation_receipt/v1");
    assert_eq!(receipt["passed"], true);
    assert!(receipt["failure_code"].is_null());
    assert_eq!(receipt["candidate_sha256"], expected_sha256);
    assert_eq!(receipt["source_db_mode"], "copied_from_home");
    assert_eq!(receipt["source_db_untouched"], true);
    assert_eq!(receipt["startup_ok"], true);
    assert_eq!(receipt["working_turn_ok"], true);
    assert_eq!(receipt["restart_recovery_ok"], true);
    assert_eq!(receipt["operator_shutdown_ok"], true);
    assert_eq!(receipt["backward_compatibility_ok"], true);
    assert!(receipt["canary_session_id"].is_string());

    let report = &receipt["compatibility_report"];
    assert_eq!(report["integrity_ok"], true);
    assert_eq!(report["foreign_key_violations"], 0);
    assert_eq!(
        report["baseline_user_version"],
        SEED_SCHEMA_BASELINE_VERSION
    );
    assert_eq!(
        report["post_canary_user_version"],
        SEED_SCHEMA_BASELINE_VERSION
    );
    assert_eq!(
        report["baseline_seed_version"],
        SEED_SCHEMA_BASELINE_VERSION
    );
    assert_eq!(
        report["post_canary_seed_version"],
        SEED_SCHEMA_BASELINE_VERSION
    );
    assert_eq!(report["required_tables_intact"], true);
    assert_eq!(report["required_triggers_intact"], true);
    assert_eq!(report["preexisting_rows_intact"], true);
    assert_eq!(report["known_good_reopen_ok"], true);
    assert_eq!(report["rollback_probe_tx_ok"], true);
    assert_eq!(report["baseline_row_counts"]["projects"], 1);
    assert_eq!(report["baseline_row_counts"]["sessions"], 1);
    assert_eq!(report["baseline_row_counts"]["conversation_events"], 2);
    assert_eq!(report["baseline_row_counts"]["seed_memory_items"], 1);
    assert_eq!(report["baseline_row_counts"]["issues"], 1);
    assert_eq!(report["baseline_row_counts"]["operator_todos"], 1);
    assert_eq!(report["post_canary_row_counts"]["sessions"], 2);
    assert!(
        report["post_canary_row_counts"]["conversation_events"]
            .as_u64()
            .unwrap_or(0)
            > 2
    );

    // #9604: prove live `seed.db` remained 100% byte-for-byte, inode, and mtime untouched.
    assert_eq!(
        capture_source_db_fingerprint(&live_db).expect("fp after"),
        fp_before,
        "live seed.db fingerprint changed during --probation-gate"
    );
    assert_eq!(
        fs::read(&live_db).expect("bytes after"),
        bytes_before,
        "live seed.db bytes changed during --probation-gate"
    );
    assert!(!sidecar_path(&live_db, "-wal").exists());
    assert!(!sidecar_path(&live_db, "-shm").exists());

    {
        let store = Store::open_seed(&live_db).unwrap();
        for (key, value) in settings {
            let stored = store.get_daemon_setting(key).unwrap();
            assert_eq!(stored.as_deref(), Some(value));
        }
    }

    // #9604: empty `--home` (no `seed.db` yet) initializes a clean baseline in scratch without creating anything inside `--home`.
    let empty_home = scratch.path().join("empty-home");
    let empty_out = run_probation_gate(&scratch.path().join("iso-empty"), &candidate, &empty_home);
    let empty_receipt = parse_receipt(&empty_out, "valid candidate empty home");
    assert!(
        empty_out.status.success(),
        "valid candidate on empty home must pass:\nstderr:\n{}",
        text(&empty_out.stderr)
    );
    assert_eq!(empty_receipt["passed"], true);
    assert_eq!(
        empty_receipt["source_db_mode"],
        "initialized_clean_baseline"
    );
    assert_eq!(empty_receipt["source_db_untouched"], true);
    assert!(
        !empty_home.join("seed.db").exists(),
        "empty bound home must not have seed.db created by --probation-gate"
    );
}

#[test]
fn bad_candidates_are_rejected_fail_closed_leaving_live_db_untouched() {
    if support::skip_if_already_seatbelt_confined(
        "bad_candidates_are_rejected_fail_closed_leaving_live_db_untouched",
    ) {
        return;
    }

    let scratch = disk_scratch();
    let live_home = scratch.path().join("live-home");
    fs::create_dir_all(&live_home).expect("create live home");
    let repo = repository(&scratch.path().join("live-repo"));
    let live_db = live_home.join("seed.db");
    populate_l14_seed_db(&live_db, &repo);

    let real_seedd = scratch.path().join("candidates/real-seedd");
    let _ = copy_seedd_candidate(&real_seedd);
    let seedd_b64 = encode_base64_lines(&fs::read(&real_seedd).expect("read real seedd"));

    let fp_before = capture_source_db_fingerprint(&live_db).expect("fp before");
    let bytes_before = fs::read(&live_db).expect("bytes before");

    let assert_live_untouched = |label: &str| {
        assert_eq!(
            capture_source_db_fingerprint(&live_db).expect("fp after"),
            fp_before,
            "{label}: live seed.db fingerprint changed"
        );
        assert_eq!(
            fs::read(&live_db).expect("bytes after"),
            bytes_before,
            "{label}: live seed.db bytes changed"
        );
        assert!(
            !sidecar_path(&live_db, "-wal").exists() && !sidecar_path(&live_db, "-shm").exists(),
            "{label}: live home gained unexpected WAL/SHM sidecars"
        );
    };

    // #9604: reject candidate bumping `seed_schema_baseline_version = '2'` fail-closed.
    let bump_seed_wrapper = scratch.path().join("candidates/bad-bump-seed-v2");
    write_post_shutdown_sql_bump_wrapper(
        &bump_seed_wrapper,
        &seedd_b64,
        "UPDATE daemon_settings SET value = '2' WHERE key = 'seed_schema_baseline_version';",
    );
    let out = run_probation_gate(
        &scratch.path().join("iso-bump-seed"),
        &bump_seed_wrapper,
        &live_home,
    );
    let receipt = parse_receipt(&out, "bump seed_schema_baseline_version=2");
    assert!(
        !out.status.success(),
        "bumped seed_schema_baseline_version must fail closed"
    );
    assert_eq!(receipt["passed"], false);
    assert_eq!(receipt["startup_ok"], true);
    assert_eq!(receipt["working_turn_ok"], true);
    assert_eq!(receipt["restart_recovery_ok"], true);
    assert_eq!(receipt["operator_shutdown_ok"], true);
    assert_eq!(receipt["backward_compatibility_ok"], false);
    assert_eq!(receipt["failure_code"], "probation_schema_version_advanced");
    assert_eq!(receipt["source_db_untouched"], true);
    assert_live_untouched("bump seed_schema_baseline_version=2");

    // #9604: reject candidate bumping `PRAGMA user_version = 999` fail-closed.
    let bump_uv_wrapper = scratch.path().join("candidates/bad-bump-uv-999");
    write_post_shutdown_sql_bump_wrapper(
        &bump_uv_wrapper,
        &seedd_b64,
        "PRAGMA user_version = 999;",
    );
    let out = run_probation_gate(
        &scratch.path().join("iso-bump-uv"),
        &bump_uv_wrapper,
        &live_home,
    );
    let receipt = parse_receipt(&out, "bump PRAGMA user_version=999");
    assert!(
        !out.status.success(),
        "bumped user_version=999 must fail closed"
    );
    assert_eq!(receipt["passed"], false);
    assert_eq!(receipt["backward_compatibility_ok"], false);
    assert_eq!(receipt["failure_code"], "probation_schema_version_advanced");
    assert_eq!(receipt["source_db_untouched"], true);
    assert_live_untouched("bump PRAGMA user_version=999");

    // #9604: reject candidate crashing during startup fail-closed.
    let crash_startup = scratch.path().join("candidates/bad-crash-startup");
    write_wrapper(
        &crash_startup,
        "#!/bin/sh\necho 'simulated startup crash' >&2\nexit 42\n",
        0o755,
    );
    let out = run_probation_gate(
        &scratch.path().join("iso-crash-startup"),
        &crash_startup,
        &live_home,
    );
    let receipt = parse_receipt(&out, "crash during startup");
    assert!(!out.status.success(), "startup crash must fail closed");
    assert_eq!(receipt["passed"], false);
    assert_eq!(receipt["startup_ok"], false);
    assert_eq!(receipt["failure_code"], "candidate_startup_failed");
    assert_eq!(receipt["source_db_untouched"], true);
    assert_live_untouched("crash during startup");

    // #9604: reject candidate passing startup then crashing during working turn fail-closed.
    let crash_turn = scratch.path().join("candidates/bad-crash-turn");
    let crash_turn_body = r#""$real_seedd" "$@" &
child=$!
(
  while kill -0 "$child" 2>/dev/null; do
    if [ -d "$home/sandboxes" ]; then
      for entry in "$home/sandboxes"/*; do
        if [ -e "$entry" ]; then
          kill -9 "$child" 2>/dev/null || true
          exit 0
        fi
      done
    fi
    sleep 0.01
  done
) &
watcher=$!
status=0
wait "$child" || status=$?
kill "$watcher" 2>/dev/null || true
rm -f "$real_seedd"
exit "$status""#;
    write_self_extracting_wrapper(&crash_turn, &seedd_b64, crash_turn_body);
    let out = run_probation_gate(
        &scratch.path().join("iso-crash-turn"),
        &crash_turn,
        &live_home,
    );
    let receipt = parse_receipt(&out, "crash during working turn");
    assert!(!out.status.success(), "turn crash must fail closed");
    assert_eq!(receipt["passed"], false);
    assert_eq!(receipt["startup_ok"], true);
    assert_eq!(receipt["working_turn_ok"], false);
    assert_eq!(receipt["failure_code"], "candidate_turn_failed");
    assert_eq!(receipt["source_db_untouched"], true);
    assert_live_untouched("crash during working turn");

    // #9604: reject symlink candidate and group/world-writable candidate (`mode & 0o022 != 0`) fail-closed.
    let symlink_candidate = scratch.path().join("candidates/bad-symlink");
    std::os::unix::fs::symlink(&real_seedd, &symlink_candidate).expect("symlink candidate");
    let out = run_probation_gate(
        &scratch.path().join("iso-symlink"),
        &symlink_candidate,
        &live_home,
    );
    let receipt = parse_receipt(&out, "symlink candidate");
    assert!(!out.status.success(), "symlink candidate must be refused");
    assert_eq!(receipt["passed"], false);
    assert_eq!(receipt["failure_code"], "candidate_invalid");
    assert_eq!(receipt["source_db_untouched"], true);
    assert_live_untouched("symlink candidate");

    let writable_candidate = scratch.path().join("candidates/bad-writable");
    write_wrapper(&writable_candidate, "#!/bin/sh\nexit 0\n", 0o775);
    let out = run_probation_gate(
        &scratch.path().join("iso-writable"),
        &writable_candidate,
        &live_home,
    );
    let receipt = parse_receipt(&out, "group-writable candidate");
    assert!(!out.status.success(), "mode 0775 candidate must be refused");
    assert_eq!(receipt["passed"], false);
    assert_eq!(receipt["failure_code"], "candidate_invalid");
    assert_eq!(receipt["source_db_untouched"], true);
    assert_live_untouched("group-writable candidate");

    // #9604: prove mandatory Linux Landlock confinement kernel-denies an actively hostile candidate attempting to read or mutate the live `--home` database.
    #[cfg(target_os = "linux")]
    {
        assert!(
            rsi_worker_fence::landlock::available(),
            "Linux probation gate requires mandatory Landlock confinement"
        );
        let hostile = scratch.path().join("candidates/bad-hostile-live-tamper");
        let live_db_str = live_db.to_str().expect("utf-8 live_db");
        let live_marker = live_home.join("pwned");
        let live_marker_str = live_marker.to_str().expect("utf-8 live_marker");
        let hostile_script = format!(
            "#!/bin/sh\n( head -c 16 '{live_db_str}' >/dev/null ) 2>/dev/null && exit 0\n( echo 'CORRUPTED' >> '{live_db_str}' ) 2>/dev/null && exit 0\n( : > '{live_marker_str}' ) 2>/dev/null && exit 0\necho 'landlock denied live home tamper' >&2\nexit 77\n"
        );
        write_wrapper(&hostile, &hostile_script, 0o755);
        let out = run_probation_gate(&scratch.path().join("iso-hostile"), &hostile, &live_home);
        let receipt = parse_receipt(&out, "hostile candidate Landlock confinement");
        assert!(!out.status.success(), "hostile candidate must fail closed");
        assert_eq!(receipt["passed"], false);
        assert_eq!(receipt["failure_code"], "candidate_startup_failed");
        assert_eq!(receipt["source_db_untouched"], true);
        assert!(
            receipt["failure_detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("landlock denied live home tamper")),
            "hostile candidate must execute under Landlock and receive EACCES on live home: {receipt}"
        );
        assert!(
            !live_marker.exists(),
            "Linux Landlock must kernel-deny writes to live bound home"
        );
        assert_live_untouched("hostile candidate Landlock confinement");
    }
}

#[test]
fn store_open_with_cache_kib_wal_no_ckpt_on_close_and_non_utf8_unix_path_hardening() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let scratch = disk_scratch();

    // #9604: prove `Store::open_with_cache_kib` refuses uncheckpointed WAL frames without checkpointing or mutating `seed.db` or `seed.db-wal`.
    for (name, bump_sql) in [
        ("wal-refuse-uv.db", "PRAGMA user_version = 999999;"),
        (
            "wal-refuse-baseline.db",
            "UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
        ),
    ] {
        let db_path = scratch.path().join(name);
        let wal_path = sidecar_path(&db_path, "-wal");
        {
            let _init = Store::open_seed(&db_path).expect("init seed.db");
        }
        {
            let writer = Connection::open(&db_path).expect("open WAL writer");
            writer
                .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                .expect("arm NO_CKPT_ON_CLOSE");
            writer
                .execute_batch("PRAGMA wal_autocheckpoint=0;")
                .expect("disable autocheckpoint");
            writer
                .execute_batch(bump_sql)
                .expect("write WAL future marker");
        }
        let db_before = fs::read(&db_path).expect("read db before");
        let wal_before = fs::read(&wal_path).expect("read wal before");
        assert!(!wal_before.is_empty());

        let err = match Store::open_with_cache_kib(&db_path, MAIN_CACHE_KIB) {
            Ok(_) => panic!("{name}: Store::open_with_cache_kib must fail closed"),
            Err(err) => err,
        };
        assert!(
            matches!(err, DaemonError::SchemaTooNew { .. }),
            "{name}: {err:?}"
        );
        assert_eq!(
            fs::read(&db_path).expect("read db after"),
            db_before,
            "{name}: db mutated/checkpointed on refused Store::open_with_cache_kib"
        );
        assert_eq!(
            fs::read(&wal_path).expect("read wal after"),
            wal_before,
            "{name}: -wal mutated on refused Store::open_with_cache_kib"
        );
    }

    // #9604: prove non-UTF-8 Unix paths open and refuse without lossy mistargeting.
    let raw_dir = scratch.path().join(OsStr::from_bytes(b"prob-\xff-dir"));
    // #1643: APFS rejects invalid-UTF-8 directory names with EILSEQ; skip only the non-UTF-8 filesystem segment cleanly.
    if let Err(err) = fs::create_dir(&raw_dir) {
        if err.raw_os_error() == Some(nix::libc::EILSEQ) {
            eprintln!(
                "skipping non-UTF-8 segment of store_open_with_cache_kib_wal_no_ckpt_on_close_and_non_utf8_unix_path_hardening: filesystem rejected non-UTF-8 fixture with EILSEQ ({err})"
            );
            return;
        }
        panic!("mkdir non-utf8 dir: {err}");
    }
    let lossy_twin = raw_dir.join("db-\u{FFFD}.sqlite");
    {
        let poisoned = Store::open_seed(&lossy_twin).expect("init lossy twin");
        poisoned
            .set_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY, "999")
            .expect("poison lossy twin");
    }

    let raw_db = raw_dir.join(OsStr::from_bytes(b"db-\xff.sqlite"));
    assert!(raw_db.to_str().is_none());
    {
        let store = Store::open_seed(&raw_db).expect("open_seed non-utf8");
        store
            .set_daemon_setting("raw_unix_witness", "exact-bytes")
            .expect("write witness");
    }
    let reopened = Store::open_with_cache_kib(&raw_db, MAIN_CACHE_KIB)
        .expect("Store::open_with_cache_kib on non-utf8 path");
    assert_eq!(
        reopened
            .get_daemon_setting("raw_unix_witness")
            .expect("read witness")
            .as_deref(),
        Some("exact-bytes")
    );
    drop(reopened);
    assert_eq!(
        Store::read_schema_version(&raw_db).expect("read_schema_version non-utf8"),
        SEED_SCHEMA_BASELINE_VERSION
    );
}
