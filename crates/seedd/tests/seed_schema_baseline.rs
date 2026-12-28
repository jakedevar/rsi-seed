//! #9591: End-to-end `seedd` integration regressions for the Seed-owned SQLite
//! schema baseline (`Store::open_seed`), transparent upgrade of existing `L12`
//! `seed.db` homes (skipping legacy catalog validators), and WAL-aware
//! fail-closed refusal on newer schema versions before any database mutation.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use rsi_common::agent_daemon_info::DaemonInfoV1;
use rsi_common::issue_workspace::{GetIssueBoardRequestV1, IssueBoardV1};
use rsi_common::model_control::ModelControlStatusReport;
use rsi_common::rpc::{
    EfficiencyMetricsGroupBy, EfficiencyMetricsResponse, GetEfficiencyMetricsParams,
};
use rsi_common::types::{
    ConversationEvent, EventType, PendingQuestion, Project, QuestionItem, QuestionOption, Role,
    Session, SessionProvider, SessionStatus, UsageStats,
};
use rsid_providers::claude::LaunchConfig;
use rsid_providers::starting_session::build_starting_session;
use rsid_store::store::{
    LATEST_SCHEMA_VERSION, SEED_SCHEMA_BASELINE_VERSION, SEED_SCHEMA_BASELINE_VERSION_KEY, Store,
};
use rusqlite::Connection;
use rusqlite::config::DbConfig;
use serde_json::{Value, json};
use support::{Instance, disk_scratch, isolate, repository, run_until_exit, seedd_command, text};
use uuid::Uuid;

const FORBIDDEN_LEGACY_PREFIXES: &[&str] = &[
    "topology_",
    "rolling_queue_",
    "satellite_",
    "scheduled_jobs",
    "harness_manager_",
    "cold_archive",
];

// #9591: stand-in provider exercising AskUserQuestion -> WaitingApproval ->
// AnswerQuestion, queued operator message delivery, and held-turn InterruptSession.
const CLAUDE_BASELINE: &str = r#"#!/bin/sh
set -eu
prompt=""
native="native-baseline-1"
prev=""
last=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  last="$arg"
done
if [ "$last" = "--" ]; then
  prompt="$(cat)"
else
  prompt="$last"
fi
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-fake"}\n' "$native"
case "$prompt" in
  *BASELINE_ASK*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Need target decision."},{"type":"tool_use","id":"toolu_base_1","name":"AskUserQuestion","input":{"questions":[{"question":"Deploy to staging?","header":"Deploy","options":[{"label":"Staging","description":"Staging env"},{"label":"Prod","description":"Prod env"}],"multiSelect":false}]}}]}}'
    echo '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_base_1","is_error":true,"content":"Answer questions?"}]}}'
    printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.01,"result":"waiting","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *BASELINE_HOLD*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"holding-for-interrupt"}]}}'
    while [ ! -e .release-hold ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done
    printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.01,"result":"done","session_id":"%s"}\n' "$native"
    exit 0 ;;
esac
safe_prompt=$(printf '%s' "$prompt" | tr '\r\n' '  ' | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reply: %s"}]}}\n' "$safe_prompt"
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.01,"result":"done","session_id":"%s"}\n' "$native"
"#;

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn write_master_login(one: &Instance) {
    let master = one.user_home.join(".claude");
    fs::create_dir_all(&master).expect("create master claude dir");
    fs::write(master.join("settings.json"), "{}").expect("write settings");
    let login = json!({
        "claudeAiOauth": {
            "accessToken": "decoy-access",
            "refreshToken": "decoy-refresh",
            "expiresAt": Utc::now().timestamp_millis() + 86_400_000,
            "scopes": ["user:inference"],
            "subscriptionType": "max"
        }
    });
    fs::write(master.join(".credentials.json"), login.to_string()).expect("write credentials");
}

fn wait_until(what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

fn send(one: &Instance, method: &str, params: Value) -> UnixStream {
    let mut stream = UnixStream::connect(&one.socket).expect("connect socket");
    writeln!(
        stream,
        "{}",
        serde_json::to_string(&one.operator_request(method, params)).expect("serialize rpc")
    )
    .expect("write rpc");
    stream
}

fn reply(stream: UnixStream) -> Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("set timeout");
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .expect("read rpc reply");
    serde_json::from_str(&line).expect("parse rpc reply")
}

fn assert_no_forbidden_legacy_objects(db_path: &Path) {
    let conn = Connection::open(db_path).expect("open raw seed.db");
    let mut stmt = conn
        .prepare("SELECT type, name FROM main.sqlite_master WHERE name NOT GLOB 'sqlite_*'")
        .expect("prepare sqlite_master");
    let rows: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query sqlite_master")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect sqlite_master");
    let offenders: Vec<String> = rows
        .into_iter()
        .filter(|(_, name)| {
            FORBIDDEN_LEGACY_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .map(|(kind, name)| format!("{kind}:{name}"))
        .collect();
    assert!(
        offenders.is_empty(),
        "seed.db must contain zero retired legacy objects in sqlite_master, found: {offenders:?}"
    );
}

#[test]
fn fresh_seedd_boot_uses_seed_baseline_and_completes_full_lifecycle() {
    let scratch = disk_scratch();
    let mut one = Instance::start(scratch.path(), "fresh-baseline");
    one.install_provider(CLAUDE_BASELINE);
    let repo = repository(&one.work);
    write_master_login(&one);

    let db_path = one.home.join("seed.db");
    let mode = fs::metadata(&db_path)
        .expect("seed.db metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "seed.db must be 0600, got {mode:#o}");
    assert!(
        !one.home.join("backups").exists(),
        "fresh seedd must not create legacy migration backups"
    );
    {
        let conn = Connection::open(&db_path).expect("raw open seed.db");
        let uv: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("user_version");
        assert_eq!(uv, SEED_SCHEMA_BASELINE_VERSION);
        let baseline: String = conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                [SEED_SCHEMA_BASELINE_VERSION_KEY],
                |row| row.get(0),
            )
            .expect("seed_schema_baseline_version row");
        assert_eq!(baseline, "1");
    }
    assert_no_forbidden_legacy_objects(&db_path);

    let mut client = one.client();
    let _info: DaemonInfoV1 = client.read("GetDaemonInfo", json!({}));
    let health: Value = client.read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    let _mc: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 10 }));
    let _usage: UsageStats = client.read("GetUsageStats", json!({ "project_id": null }));
    let from = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map_or_else(Utc::now, |start| start.and_utc());
    let _eff: EfficiencyMetricsResponse = client.read(
        "GetEfficiencyMetrics",
        serde_json::to_value(GetEfficiencyMetricsParams {
            from,
            to: from + chrono::Duration::days(1),
            group_by: EfficiencyMetricsGroupBy::Day,
        })
        .expect("efficiency params"),
    );

    // #1640: CreateProject and session launches require nested Seatbelt on macOS; skip the nested-confinement lifecycle tail after proving fresh baseline boot and read RPCs.
    if support::skip_if_already_seatbelt_confined(
        "fresh_seedd_boot_uses_seed_baseline_and_completes_full_lifecycle",
    ) {
        return;
    }

    let project: Project = client.read(
        "CreateProject",
        json!({
            "name": "seed-baseline-project",
            "path": repo,
        }),
    );
    let board: IssueBoardV1 = client.read(
        "GetIssueBoard",
        serde_json::to_value(&GetIssueBoardRequestV1 {
            project_id: project.id,
            column: None,
            after: None,
            limit: None,
            done_window_hours: None,
            initiative_id: None,
            filters: None,
        })
        .expect("board request"),
    );
    assert_eq!(board.project_id, project.id);

    let launch_reply = reply(send(
        &one,
        "LaunchSession",
        json!({
            "query": "BASELINE_ASK",
            "working_dir": repo,
            "provider": "Claude",
            "model": "claude-opus-4-6",
            "effort": "max",
            "project_id": project.id,
            "tags": ["seed-baseline"],
        }),
    ));
    assert!(launch_reply.get("error").is_none(), "{launch_reply}");
    let session_id: Uuid =
        serde_json::from_value(launch_reply["result"]["session_id"].clone()).expect("session_id");

    let mut publication_id = None;
    wait_until("WaitingApproval with publication_id", || {
        let raw = client
            .call("GetSession", json!({ "session_id": session_id }))
            .expect("GetSession");
        if raw["status"] == "WaitingApproval" && !raw["pending_question_publication_id"].is_null() {
            publication_id = raw["pending_question_publication_id"]
                .as_str()
                .map(ToOwned::to_owned);
            true
        } else {
            false
        }
    });
    let publication_id = publication_id.expect("publication_id");

    let answer_reply = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": session_id,
            "response_text": "Staging",
            "publication_id": publication_id,
        }),
    ));
    assert!(answer_reply.get("error").is_none(), "{answer_reply}");

    wait_until("Completed after AnswerQuestion", || {
        let s: Session = client.read("GetSession", json!({ "session_id": session_id }));
        s.status == SessionStatus::Completed
    });

    let queued: Value = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": session_id,
            "content": "deliver after baseline answer",
            "idempotency_key": "k-baseline-mail-1",
        }),
    );
    let msg_id = queued["id"].as_str().expect("msg id").to_string();
    wait_until("operator message delivered", || {
        let list: Vec<Value> =
            client.read("ListOperatorMessages", json!({ "session_id": session_id }));
        list.iter()
            .any(|item| item["id"] == msg_id && item["state"] == "delivered")
    });
    wait_until("session completed after mail delivery", || {
        let s: Session = client.read("GetSession", json!({ "session_id": session_id }));
        s.status == SessionStatus::Completed
    });

    let held_reply = reply(send(
        &one,
        "ContinueSession",
        json!({
            "session_id": session_id,
            "query": "BASELINE_HOLD",
        }),
    ));
    assert!(held_reply.get("error").is_none(), "{held_reply}");
    wait_until("held turn emitting assistant message", || {
        let events: Vec<ConversationEvent> =
            client.read("GetConversation", json!({ "session_id": session_id }));
        events
            .iter()
            .any(|event| event.content.contains("holding-for-interrupt"))
    });
    client
        .call("InterruptSession", json!({ "session_id": session_id }))
        .expect("InterruptSession");
    wait_until("session Interrupted", || {
        let s: Session = client.read("GetSession", json!({ "session_id": session_id }));
        s.status == SessionStatus::Interrupted
    });

    drop(client);
    let exit = one.stop();
    assert!(exit.success(), "clean SIGTERM exit: {exit}");
    one.spawn();
    let mut after_restart = one.client();
    let recovered: Session = after_restart.read("GetSession", json!({ "session_id": session_id }));
    assert_eq!(recovered.status, SessionStatus::Interrupted);
    let events: Vec<ConversationEvent> =
        after_restart.read("GetConversation", json!({ "session_id": session_id }));
    assert!(
        events
            .iter()
            .any(|event| event.content.contains("deliver after baseline answer")),
        "delivered operator message must survive restart"
    );
    assert_no_forbidden_legacy_objects(&db_path);
}

#[test]
fn legacy_l12_home_upgrades_seamlessly_under_seedd_without_legacy_validators() {
    let scratch = disk_scratch();
    let root = scratch.path().join("legacy-l12-upgrade");
    let home = root.join("seed-home");
    let work = root.join("work");
    let bin = root.join("bin");
    fs::create_dir_all(&home).expect("create seed-home");
    fs::create_dir_all(&bin).expect("create bin");
    let repo = repository(&work);

    let db_path = home.join("seed.db");
    let project_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let queued_msg_id: Uuid;
    {
        let mut legacy = Store::open(&db_path).expect("create legacy L12 seed.db");
        assert_eq!(
            legacy.schema_user_version().expect("uv"),
            i64::from(LATEST_SCHEMA_VERSION)
        );
        let now = Utc::now();
        let project = Project {
            id: project_id,
            name: "legacy-home-project".to_string(),
            path: Some(repo.clone()),
            description: Some("pre-baseline L12 project".to_string()),
            color: Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: now,
            updated_at: now,
        };
        legacy.insert_project(&project).expect("insert project");

        let mut session = build_starting_session(
            &LaunchConfig::for_query("legacy L12 prompt"),
            session_id,
            SessionProvider::Claude,
            &repo,
            Some(project_id),
            Default::default(),
            None,
            0,
            None,
            None,
            None,
        );
        session.claude_session_id = Some("legacy-native-1".to_string());
        session.status = SessionStatus::Running;
        legacy.insert_session(&session).expect("insert session");

        let question = PendingQuestion {
            questions: vec![QuestionItem {
                question: "Upgrade L12 home?".to_string(),
                header: "L12".to_string(),
                options: vec![QuestionOption {
                    label: "Yes".to_string(),
                    description: "Keep everything".to_string(),
                }],
                multi_select: false,
            }],
        };
        let event = ConversationEvent {
            id: 0,
            session_id,
            sequence: 1,
            event_type: EventType::ToolUse,
            role: Some(Role::Assistant),
            created_at: now,
            content: "AskUserQuestion".to_string(),
            tool_name: Some("AskUserQuestion".to_string()),
            tool_input: Some(Box::new(
                serde_json::to_value(&question).expect("question json"),
            )),
            offload_id: None,
            tool_use_id: Some("toolu_l12_1".to_string()),
            metadata: None,
        };
        legacy
            .publish_pending_question_event(&event, None, &question)
            .expect("publish pending question");
        legacy
            .update_session_status(session_id, SessionStatus::WaitingApproval)
            .expect("set WaitingApproval");
        let (msg, _) = legacy
            .queue_operator_message_with_resume(
                session_id,
                "queued before baseline upgrade",
                "k-l12-1",
                false,
            )
            .expect("queue operator message");
        queued_msg_id = msg.id;

        // #9591: drop legacy V129 table `topology_events` so legacy Store::open
        // fails V129 catalog validation while seedd (Store::open_seed) skips it.
        legacy
            .conn
            .execute_batch("DROP TABLE topology_events;")
            .expect("drop legacy topology_events table");
    }
    assert!(
        Store::open(&db_path).is_err(),
        "legacy Store::open must reject dropped topology_events via V129 validator"
    );

    let mut one = Instance::start(scratch.path(), "legacy-l12-upgrade");
    let mut client = one.client();

    {
        let conn = Connection::open(&db_path).expect("open upgraded seed.db");
        let uv: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("user_version");
        assert_eq!(uv, LATEST_SCHEMA_VERSION);
        let baseline: String = conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                [SEED_SCHEMA_BASELINE_VERSION_KEY],
                |row| row.get(0),
            )
            .expect("baseline key stamped");
        assert_eq!(baseline, "1");
    }

    let projects: Vec<Project> = client.read("ListProjects", Value::Null);
    assert!(projects.iter().any(|p| p.id == project_id));
    let raw_session = client
        .call("GetSession", json!({ "session_id": session_id }))
        .expect("GetSession");
    assert_eq!(raw_session["status"], "WaitingApproval");
    assert!(
        !raw_session["pending_question_publication_id"].is_null(),
        "WaitingApproval publication_id must survive L12 upgrade: {raw_session}"
    );
    let conversation: Vec<ConversationEvent> =
        client.read("GetConversation", json!({ "session_id": session_id }));
    assert!(
        conversation
            .iter()
            .any(|event| event.tool_use_id.as_deref() == Some("toolu_l12_1")),
        "conversation events must survive L12 upgrade"
    );
    let messages: Vec<Value> =
        client.read("ListOperatorMessages", json!({ "session_id": session_id }));
    assert!(
        messages
            .iter()
            .any(|m| m["id"] == queued_msg_id.to_string() && m["state"] == "queued"),
        "queued operator message must survive L12 upgrade: {messages:?}"
    );

    drop(client);
    assert!(one.stop().success());
    one.spawn();
    let mut after = one.client();
    let raw_after = after
        .call("GetSession", json!({ "session_id": session_id }))
        .expect("GetSession after restart");
    assert_eq!(raw_after["status"], "WaitingApproval");
}

#[test]
fn seedd_refuses_newer_schema_versions_before_mutating_database() {
    let scratch = disk_scratch();

    let run_refusal_case = |case_name: &str, expect_wal_present: bool, prepare: fn(&Path)| {
        let root = scratch.path().join(case_name);
        let home = root.join("seed-home");
        let bin = root.join("bin");
        fs::create_dir_all(&home).expect("create seed-home");
        fs::create_dir_all(&bin).expect("create bin");
        let db_path = home.join("seed.db");
        let wal_path = sidecar_path(&db_path, "-wal");
        let shm_path = sidecar_path(&db_path, "-shm");
        prepare(&db_path);

        let bytes_before = fs::read(&db_path).expect("read seed.db before");
        assert!(
            bytes_before.len() >= 20 && bytes_before[18] == 2 && bytes_before[19] == 2,
            "{case_name}: precondition expects real journal_mode=WAL header [2, 2]"
        );
        let wal_before = if expect_wal_present {
            let wal = fs::read(&wal_path).expect("read seed.db-wal before");
            assert!(
                !wal.is_empty(),
                "{case_name}: precondition expects non-empty uncheckpointed -wal"
            );
            Some(wal)
        } else {
            assert!(
                !wal_path.exists() && !shm_path.exists(),
                "{case_name}: precondition expects checkpointed WAL DB with no sidecars"
            );
            None
        };

        let path = format!("{}:/usr/bin:/bin", bin.display());
        let mut command = seedd_command(&path);
        command.args(["--home", home.to_str().expect("utf-8 home")]);
        let isolated =
            isolate::isolate_with(&mut command, &root, true, None).expect("private namespace");
        assert_eq!(isolated.root, root);

        let output = run_until_exit(&mut command, Duration::from_secs(20))
            .expect("seedd must exit quickly on newer schema");
        assert!(
            !output.status.success(),
            "{case_name}: seedd must fail closed on newer schema"
        );
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("newer") || stderr.contains("schema"),
            "{case_name}: expected schema-too-new error on stderr, got:\n{stderr}"
        );
        assert!(
            !home.join("daemon.sock").exists(),
            "{case_name}: daemon socket must not be created on refused schema"
        );

        let bytes_after = fs::read(&db_path).expect("read seed.db after");
        assert_eq!(
            bytes_before, bytes_after,
            "{case_name}: seed.db must not be mutated or checkpointed on refused schema"
        );
        if let Some(wal_before) = wal_before {
            let wal_after = fs::read(&wal_path).expect("read seed.db-wal after");
            assert_eq!(
                wal_before, wal_after,
                "{case_name}: seed.db-wal must not be mutated on refused schema"
            );
        } else {
            assert!(
                !wal_path.exists() && !shm_path.exists(),
                "{case_name}: WAL/SHM sidecars must not be created on refused checkpointed WAL DB"
            );
        }
    };

    // #9591: real checkpointed WAL-mode DBs without sidecars must refuse with
    // zero byte changes and zero newly created `-wal`/`-shm` sidecars.
    run_refusal_case("future-baseline-wal-checkpointed", false, |db_path| {
        let store = Store::open_seed(db_path).expect("init fresh seed.db");
        store
            .set_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY, "999")
            .expect("set baseline=999");
    });

    run_refusal_case("future-user-version-wal-checkpointed", false, |db_path| {
        let store = Store::open_seed(db_path).expect("init fresh seed.db");
        store
            .conn
            .pragma_update(None, "user_version", 999_999)
            .expect("set user_version=999999");
    });

    // #9591: live uncheckpointed WAL frames carrying newer schema markers must
    // refuse without checkpointing `-wal` into `seed.db` or altering `-wal`.
    run_refusal_case("future-baseline-wal-uncheckpointed", true, |db_path| {
        {
            let _store = Store::open_seed(db_path).expect("init fresh seed.db");
        }
        let writer = Connection::open(db_path).expect("open WAL writer");
        writer
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .expect("disable ckpt on close");
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0;
                 UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
            )
            .expect("write uncheckpointed baseline=999");
    });

    run_refusal_case("future-user-version-wal-uncheckpointed", true, |db_path| {
        {
            let _store = Store::open_seed(db_path).expect("init fresh seed.db");
        }
        let writer = Connection::open(db_path).expect("open WAL writer");
        writer
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .expect("disable ckpt on close");
        writer
            .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version = 999999;")
            .expect("write uncheckpointed user_version=999999");
    });
}
