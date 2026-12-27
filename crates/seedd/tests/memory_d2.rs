//! #9598: End-to-end `seedd` integration regressions for inspectable SQLite `D2`
//! memory (`R1`–`R6`), separate `personal` vs `project` layers, immutable launch
//! `(workspace, project)` provenance vs `UpdateSessionProject`, `R1` source
//! passage verification, `R6` 14-day unverified expiry, `R3` bounded recall,
//! `R5` supersession + operator-only delete text scrubbing, and `L13 -> Step 9b`
//! additive schema upgrade.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::outbound_guard::OPERATOR_LIST_FILE;
use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, RpcError, RpcRequest};
use rsi_common::seed_memory::{
    ERR_MEMORY_ALREADY_SUPERSEDED, ERR_PERSONAL_CONTAINS_PROJECT, ERR_PROVENANCE_PROJECT_MISMATCH,
    SEED_MEMORY_RECALL_HEADER, SeedMemoryAuthorKind, SeedMemoryCorrectResult,
    SeedMemoryDeleteResult, SeedMemoryKind, SeedMemoryListResult, SeedMemoryNoteResult,
    SeedMemoryRecallResult, SeedMemoryScopeKind, SeedMemoryShowResult, SeedMemoryState,
};
use rsi_common::types::{ConversationEvent, EventType, Project, Role, Session, SessionStatus};
use rsid_store::store::{SEED_SCHEMA_BASELINE_VERSION, SEED_SCHEMA_BASELINE_VERSION_KEY, Store};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use support::{Client, Instance, disk_scratch, git, repository, scratch};
use uuid::Uuid;

// #9598: minimal stand-in Claude provider emitting deterministic init + reply + result.
const CLAUDE_MEMORY_STUB: &str = r#"#!/bin/sh
set -eu
native="native-memory-d2-1"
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
safe_prompt=$(printf '%s' "$prompt" | tr '\r\n' '  ' | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"ack: %s"}]}}\n' "$safe_prompt"
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.01,"result":"done","session_id":"%s"}\n' "$native"
"#;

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

fn refusal_code(err: &RpcError) -> Option<&str> {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
}

fn repo_with_remote(dir: &Path, remote_url: &str) -> std::path::PathBuf {
    let repo = repository(dir);
    git(&repo, &["remote", "add", "origin", remote_url]);
    repo
}

/// #9598 Regression 1: `Personal` vs `Project` layer isolation & fail-closed
/// project-content contamination guard (`D2b`, `R2`, `R4`).
#[test]
fn personal_vs_project_isolation_and_contamination_guard() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "isolation");

    let repo_a = repo_with_remote(
        &one.work.join("cobalt-ledger"),
        "git@github.com:helios-corp/ledger-engine.git",
    );
    let repo_b = repo_with_remote(
        &one.work.join("quartz-portal"),
        "https://github.com/solstice-org/portal-web.git",
    );

    // Operator-local denylist inside this daemon's seed home (never touches any user home).
    fs::write(
        one.home.join(OPERATOR_LIST_FILE),
        "# local operator term\nsecret-codename\n",
    )
    .expect("write operator denylist");

    let mut client = one.client();

    // #9605: skip the CreateProject lifecycle tail inside an already-confined macOS Seatbelt runner.
    let Some(proj_a) = client.create_project_or_skip(
        "personal_vs_project_isolation_and_contamination_guard",
        json!({ "name": "cobalt-app", "path": repo_a }),
    ) else {
        return;
    };
    let proj_b: Project = client.read(
        "CreateProject",
        json!({ "name": "quartz-app", "path": repo_b }),
    );

    // Every project identifier, path, basename, remote token, ticket key, and operator
    // denylist term MUST fail closed on `scope: Personal` writes without echoing the term.
    let contaminated_cases = [
        (
            "project name",
            "Always run smoke tests in cobalt-app.".to_string(),
            "cobalt-app",
        ),
        (
            "project path",
            format!("Check files inside {} before releasing.", repo_a.display()),
            "cobalt-ledger",
        ),
        (
            "path basename",
            "Use strict lints on cobalt-ledger.".to_string(),
            "cobalt-ledger",
        ),
        (
            "remote owner",
            "Ask helios-corp before tagging.".to_string(),
            "helios-corp",
        ),
        (
            "remote repo",
            "Keep ledger-engine schema additive.".to_string(),
            "ledger-engine",
        ),
        (
            "ticket key",
            "Follow up on COBL-404 tomorrow.".to_string(),
            "COBL-404",
        ),
        (
            "cross-project issue ref",
            "See solstice-org/portal-web#19 for details.".to_string(),
            "portal-web",
        ),
        (
            "operator denylist",
            "Do not mention secret-codename anywhere.".to_string(),
            "secret-codename",
        ),
    ];
    for (label, text, forbidden_echo) in &contaminated_cases {
        let err = client
            .call(
                "SeedMemoryNote",
                json!({
                    "scope": { "kind": "personal" },
                    "kind": "fact",
                    "text": text,
                    "claim_operator_direct": true,
                }),
            )
            .expect_err(&format!("{label} must be refused in personal memory"));
        assert_eq!(err.code, INVALID_PARAMS, "{label}: {}", err.message);
        assert_eq!(
            refusal_code(&err),
            Some(ERR_PERSONAL_CONTAINS_PROJECT),
            "{label}: {err:?}"
        );
        assert!(
            !err.message.contains(forbidden_echo),
            "{label}: refusal must never echo matched term: {}",
            err.message
        );
    }

    // Clean personal preference succeeds and recalls across BOTH projects.
    let personal: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "personal" },
            "kind": "decision",
            "text": "Prefer concise diff-first responses with UTF-8 and ISO-8601 timestamps.",
            "claim_operator_direct": true,
        }),
    );
    assert_eq!(personal.item.scope_kind, SeedMemoryScopeKind::Personal);
    assert_eq!(personal.item.scope_project_id, None);
    assert_eq!(personal.item.author_kind, SeedMemoryAuthorKind::Operator);
    assert_eq!(personal.item.state, SeedMemoryState::Verified);
    assert_eq!(personal.item.expires_at, None);

    // SeedMemoryCorrect on a Personal item ALSO refuses project-contaminated replacements.
    let err = client
        .call(
            "SeedMemoryCorrect",
            json!({
                "target_id": personal.item.id,
                "text": "In quartz-app always prefer concise diffs.",
            }),
        )
        .expect_err("contaminated personal correction must be refused");
    assert_eq!(refusal_code(&err), Some(ERR_PERSONAL_CONTAINS_PROJECT));

    // Store distinct Fact, Decision, and Obligation items in project A and project B.
    let a_fact: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "kind": "fact",
            "text": "Project A compiles against SQLite 3.45.",
            "claim_operator_direct": true,
        }),
    );
    let a_decision: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "kind": "decision",
            "text": "Project A keeps migrations strictly additive.",
            "claim_operator_direct": true,
        }),
    );
    let a_obligation: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "kind": "obligation",
            "text": "Project A must rotate signing keys quarterly.",
            "claim_operator_direct": true,
        }),
    );
    let b_fact: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "project", "project_id": proj_b.id },
            "kind": "fact",
            "text": "Project B deploys static assets via CDN.",
            "claim_operator_direct": true,
        }),
    );

    // Recall in Project B sees personal preference + Project B items, NEVER Project A's items.
    let recall_b: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({ "scope": { "kind": "project", "project_id": proj_b.id } }),
    );
    let recall_b_ids: Vec<Uuid> = recall_b.items.iter().map(|i| i.id).collect();
    assert!(recall_b_ids.contains(&personal.item.id));
    assert!(recall_b_ids.contains(&b_fact.item.id));
    assert!(!recall_b_ids.contains(&a_fact.item.id));
    assert!(!recall_b_ids.contains(&a_decision.item.id));
    assert!(!recall_b_ids.contains(&a_obligation.item.id));

    // Recall in Project A filtered by kind = ["obligation"] returns ONLY Project A's obligation (R2).
    let recall_a_obligations: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "kinds": ["obligation"],
        }),
    );
    assert_eq!(recall_a_obligations.items.len(), 1);
    assert_eq!(recall_a_obligations.items[0].id, a_obligation.item.id);
    assert_eq!(
        recall_a_obligations.items[0].kind,
        SeedMemoryKind::Obligation
    );

    // Personal-only recall returns ONLY personal items (never project A or B).
    let recall_personal: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({ "scope": { "kind": "personal" } }),
    );
    assert_eq!(recall_personal.items.len(), 1);
    assert_eq!(recall_personal.items[0].id, personal.item.id);

    // Database stays strictly inside seed home with 0600 permissions, never inside repos.
    let db_path = one.home.join("seed.db");
    let mode = fs::metadata(&db_path)
        .expect("db meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert!(!repo_a.join("seed.db").exists());
    assert!(!repo_b.join("seed.db").exists());

    assert!(one.stop().success());
}

/// #9598 Regressions 2 & 3: Immutable launch provenance vs `UpdateSessionProject`,
/// `R1` exact `Role::User` passage verification & mismatch downgrade, and `R6` 14-day expiry.
#[test]
fn immutable_launch_provenance_r1_passage_check_and_r6_expiry() {
    let scratch = disk_scratch();
    // #1647: short instance name keeps canary socket path well below macOS SUN_LEN.
    let mut one = Instance::start(scratch.path(), "prov-r1");
    one.install_provider(CLAUDE_MEMORY_STUB);
    write_master_login(&one);

    let repo_a = repository(&one.work.join("alpha-repo"));
    let repo_b = repository(&one.work.join("beta-repo"));

    let mut client = one.client();

    // #9605: skip the CreateProject lifecycle tail inside an already-confined macOS Seatbelt runner.
    let Some(proj_a) = client.create_project_or_skip(
        "immutable_launch_provenance_r1_passage_check_and_r6_expiry",
        json!({ "name": "alpha-project", "path": repo_a }),
    ) else {
        return;
    };
    let proj_b: Project = client.read(
        "CreateProject",
        json!({ "name": "beta-project", "path": repo_b }),
    );

    // Launch a real session in project A.
    let launch_reply = reply(send(
        &one,
        "LaunchSession",
        json!({
            "query": "Initial session launch in project A",
            "working_dir": repo_a,
            "provider": "Claude",
            "model": "claude-opus-4-6",
            "effort": "max",
            "project_id": proj_a.id,
            "tags": ["memory-d2"],
        }),
    ));
    assert!(launch_reply.get("error").is_none(), "{launch_reply}");
    let session_id: Uuid =
        serde_json::from_value(launch_reply["result"]["session_id"].clone()).expect("session_id");

    wait_until("initial launch Completed", || {
        let s: Session = client.read("GetSession", json!({ "session_id": session_id }));
        s.status == SessionStatus::Completed
    });

    // Emit a real `Role::User` conversation message via `ContinueSession`.
    let user_prompt = "Context: Keep all schema changes additive during probation.";
    let exact_quote = "Keep all schema changes additive during probation.";
    let byte_start = "Context: ".len();
    let byte_end = user_prompt.len();
    assert_eq!(&user_prompt[byte_start..byte_end], exact_quote);

    let cont_reply = reply(send(
        &one,
        "ContinueSession",
        json!({
            "session_id": session_id,
            "query": user_prompt,
        }),
    ));
    assert!(cont_reply.get("error").is_none(), "{cont_reply}");
    wait_until("continued turn Completed", || {
        let s: Session = client.read("GetSession", json!({ "session_id": session_id }));
        s.status == SessionStatus::Completed
    });

    // Find the exact `Role::User` Message sequence and an `Assistant` Message sequence.
    let events: Vec<ConversationEvent> =
        client.read("GetConversation", json!({ "session_id": session_id }));
    let user_event = events
        .iter()
        .find(|ev| {
            ev.event_type == EventType::Message
                && ev.role == Some(Role::User)
                && ev.content == user_prompt
        })
        .expect("Role::User Message event must exist");
    let assistant_event = events
        .iter()
        .find(|ev| ev.event_type == EventType::Message && ev.role == Some(Role::Assistant))
        .expect("Role::Assistant Message event must exist");

    // Refile mutable `sessions.project_id` from project A -> project B via `UpdateSessionProject`.
    let _: Value = client.read(
        "UpdateSessionProject",
        json!({ "session_id": session_id, "project_id": proj_b.id }),
    );
    let refiled: Session = client.read("GetSession", json!({ "session_id": session_id }));
    assert_eq!(refiled.project_id, Some(proj_b.id));

    // Regression 2: noting into project B citing this session MUST fail closed with
    // `memory_provenance_project_mismatch` even though `sessions.project_id == proj_b.id`!
    let err = client
        .call(
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "project", "project_id": proj_b.id },
                "kind": "decision",
                "text": exact_quote,
                "author_kind": "operator",
                "source_session_id": session_id,
                "source_event_sequence": user_event.sequence,
                "source_byte_start": byte_start,
                "source_byte_end": byte_end,
            }),
        )
        .expect_err("refiled session must be refused for project B");
    assert_eq!(err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&err), Some(ERR_PROVENANCE_PROJECT_MISMATCH));

    // Recalling project B in this session's context MUST ALSO fail closed.
    let err = client
        .call(
            "SeedMemoryRecall",
            json!({
                "scope": { "kind": "project", "project_id": proj_b.id },
                "session_id": session_id,
            }),
        )
        .expect_err("cross-project recall for refiled session must fail closed");
    assert_eq!(refusal_code(&err), Some(ERR_PROVENANCE_PROJECT_MISMATCH));

    // Regression 2 + 3: noting into original launch project A with the exact `Role::User`
    // byte slice SUCCEEDS and verifies as `operator` + `verified` with no expiry!
    let verified: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "kind": "decision",
            "text": exact_quote,
            "author_kind": "operator",
            "source_session_id": session_id,
            "source_event_sequence": user_event.sequence,
            "source_byte_start": byte_start,
            "source_byte_end": byte_end,
        }),
    );
    assert_eq!(verified.item.author_kind, SeedMemoryAuthorKind::Operator);
    assert_eq!(verified.item.state, SeedMemoryState::Verified);
    assert_eq!(verified.item.verified_by.as_deref(), Some("source_passage"));
    assert_eq!(verified.item.expires_at, None);

    // Implicit session-context recall binds to launch project A (never mutable sessions.project_id B).
    let session_recall: SeedMemoryRecallResult =
        client.read("SeedMemoryRecall", json!({ "session_id": session_id }));
    assert_eq!(session_recall.items.len(), 1);
    assert_eq!(session_recall.items[0].id, verified.item.id);

    // #9598: launch a second session in project B and verify a `Personal` note cannot
    // #9598: combine Project A's session as author with Project B's session as source
    // #9598: (even though Project A's session was refiled to Project B via UpdateSessionProject).
    let launch_b = reply(send(
        &one,
        "LaunchSession",
        json!({
            "query": "Initial session launch in project B",
            "working_dir": repo_b,
            "provider": "Claude",
            "model": "claude-opus-4-6",
            "effort": "max",
            "project_id": proj_b.id,
            "tags": ["memory-d2"],
        }),
    ));
    assert!(launch_b.get("error").is_none(), "{launch_b}");
    let session_b_id: Uuid =
        serde_json::from_value(launch_b["result"]["session_id"].clone()).expect("session_b_id");
    wait_until("project B session Completed", || {
        let s: Session = client.read("GetSession", json!({ "session_id": session_b_id }));
        s.status == SessionStatus::Completed
    });
    let personal_msg = "Prefer concise bullet summaries without filler.";
    let cont_b = reply(send(
        &one,
        "ContinueSession",
        json!({
            "session_id": session_b_id,
            "query": personal_msg,
        }),
    ));
    assert!(cont_b.get("error").is_none(), "{cont_b}");
    wait_until("project B continue Completed", || {
        let s: Session = client.read("GetSession", json!({ "session_id": session_b_id }));
        s.status == SessionStatus::Completed
    });
    let events_b: Vec<ConversationEvent> =
        client.read("GetConversation", json!({ "session_id": session_b_id }));
    let user_event_b = events_b
        .iter()
        .find(|ev| {
            ev.event_type == EventType::Message
                && ev.role == Some(Role::User)
                && ev.content == personal_msg
        })
        .expect("Role::User event on session B must exist");

    let err = client
        .call(
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "personal" },
                "kind": "decision",
                "text": personal_msg,
                "author_kind": "operator",
                "author_session_id": session_id,
                "source_session_id": session_b_id,
                "source_event_sequence": user_event_b.sequence,
                "source_byte_start": 0,
                "source_byte_end": personal_msg.len(),
            }),
        )
        .expect_err(
            "cross-project personal (author_session_id, source_session_id) must fail closed",
        );
    assert_eq!(err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&err), Some(ERR_PROVENANCE_PROJECT_MISMATCH));

    // #9598: same-session personal note citing its own verified Role::User passage succeeds.
    let personal_verified: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "personal" },
            "kind": "decision",
            "text": personal_msg,
            "author_kind": "operator",
            "author_session_id": session_b_id,
            "source_session_id": session_b_id,
            "source_event_sequence": user_event_b.sequence,
            "source_byte_start": 0,
            "source_byte_end": personal_msg.len(),
        }),
    );
    assert_eq!(
        personal_verified.item.scope_kind,
        SeedMemoryScopeKind::Personal
    );
    assert_eq!(
        personal_verified.item.author_kind,
        SeedMemoryAuthorKind::Operator
    );
    assert_eq!(personal_verified.item.state, SeedMemoryState::Verified);

    // Regression 3 (R1 mismatch downgrade + R6 14-day TTL):
    // 1) Wrong text for the cited Role::User byte slice -> downgraded to `agent` + `unverified` + 14-day expiry.
    let mismatched: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "kind": "fact",
            "text": "Unverified claim that does not match the user slice.",
            "author_kind": "operator",
            "author_model": "claude-opus-4-6",
            "source_session_id": session_id,
            "source_event_sequence": user_event.sequence,
            "source_byte_start": byte_start,
            "source_byte_end": byte_end,
        }),
    );
    assert_eq!(mismatched.item.author_kind, SeedMemoryAuthorKind::Agent);
    assert_eq!(mismatched.item.state, SeedMemoryState::Unverified);
    assert_eq!(mismatched.item.verified_by, None);
    let created_ts = DateTime::parse_from_rfc3339(&mismatched.item.created_at)
        .expect("parse created_at")
        .with_timezone(&Utc);
    let expires_ts = DateTime::parse_from_rfc3339(
        mismatched
            .item
            .expires_at
            .as_deref()
            .expect("unverified item must carry 14-day expires_at"),
    )
    .expect("parse expires_at")
    .with_timezone(&Utc);
    assert_eq!(expires_ts - created_ts, chrono::Duration::days(14));

    // 2) Exact byte slice of an `Assistant` message (NOT `Role::User`) MUST ALSO downgrade!
    let assistant_slice: SeedMemoryNoteResult = client.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "kind": "fact",
            "text": assistant_event.content,
            "author_kind": "operator",
            "source_session_id": session_id,
            "source_event_sequence": assistant_event.sequence,
            "source_byte_start": 0,
            "source_byte_end": assistant_event.content.len(),
        }),
    );
    assert_eq!(
        assistant_slice.item.author_kind,
        SeedMemoryAuthorKind::Agent
    );
    assert_eq!(assistant_slice.item.state, SeedMemoryState::Unverified);
    assert!(assistant_slice.item.expires_at.is_some());

    // #9598: Unexpired unverified item appears in SeedMemoryRecall, ordered AFTER verified operator item.
    let recall_live: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "include_personal": false,
        }),
    );
    assert_eq!(recall_live.items.len(), 3);
    assert_eq!(recall_live.items[0].id, verified.item.id);
    assert!(recall_live.items.iter().any(|i| i.id == mismatched.item.id));
    // #9598: With default `include_personal: true`, the verified personal note also recalls into project A.
    let recall_live_with_personal: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({ "scope": { "kind": "project", "project_id": proj_a.id } }),
    );
    assert_eq!(recall_live_with_personal.items.len(), 4);
    assert!(
        recall_live_with_personal
            .items
            .iter()
            .any(|i| i.id == personal_verified.item.id)
    );

    // Expire `mismatched` in SQLite (backdating `expires_at` past now) and verify live `seedd`
    // excludes it from `SeedMemoryRecall` and default `SeedMemoryList`, while keeping it visible
    // in `SeedMemoryList { include_expired: true }` and `SeedMemoryShow`.
    {
        let past = (Utc::now() - chrono::Duration::seconds(60))
            .to_rfc3339_opts(SecondsFormat::Nanos, true);
        let conn = Connection::open(one.home.join("seed.db")).expect("open seed.db");
        Store::register_sql_functions(&conn).expect("register sql functions");
        conn.execute(
            "UPDATE seed_memory_items SET expires_at = ?1 WHERE id = ?2",
            params![past, mismatched.item.id.to_string()],
        )
        .expect("backdate expires_at");
    }

    let recall_after_expiry: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({ "scope": { "kind": "project", "project_id": proj_a.id } }),
    );
    assert!(
        !recall_after_expiry
            .items
            .iter()
            .any(|i| i.id == mismatched.item.id),
        "expired unverified item must disappear from SeedMemoryRecall"
    );
    assert!(
        recall_after_expiry
            .items
            .iter()
            .any(|i| i.id == verified.item.id)
    );

    let list_default: SeedMemoryListResult = client.read(
        "SeedMemoryList",
        json!({ "scope": { "kind": "project", "project_id": proj_a.id } }),
    );
    assert!(
        !list_default
            .items
            .iter()
            .any(|i| i.id == mismatched.item.id)
    );

    let list_expired: SeedMemoryListResult = client.read(
        "SeedMemoryList",
        json!({
            "scope": { "kind": "project", "project_id": proj_a.id },
            "include_expired": true,
        }),
    );
    assert!(
        list_expired
            .items
            .iter()
            .any(|i| i.id == mismatched.item.id)
    );

    let shown: SeedMemoryShowResult =
        client.read("SeedMemoryShow", json!({ "id": mismatched.item.id }));
    assert!(shown.is_expired);

    assert!(one.stop().success());
}

/// #9598 Regression 4: `R3` bounded recall (`<= 8` items, `<= 4096` bytes, fixed override
/// header), `R5` `SeedMemoryCorrect` atomic supersession, operator-only `SeedMemoryDelete`
/// SQLite text scrubbing + unauthenticated/worker-scope refusal, and `L13 -> Step 9b`
/// additive schema upgrade.
#[test]
fn bounded_recall_supersession_operator_only_delete_and_l13_additive_upgrade() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let root = base.join("l13-upg");
    let home = root.join("seed-home");
    let work = root.join("work");
    let bin = root.join("bin");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&work).expect("mkdir work");
    fs::create_dir_all(&bin).expect("mkdir bin");
    let repo = repository(&work.join("delta-repo"));

    // Prepare a simulated L13 `seed.db` (38 tables, `seed_schema_baseline_version == "1"`,
    // `user_version == 1`, zero D2 memory tables) with an existing registered project.
    let db_path = home.join("seed.db");
    let existing_project_id = Uuid::new_v4();
    {
        let store = Store::open_seed(&db_path).expect("init seed.db");
        let now = Utc::now();
        store
            .insert_project(&Project {
                id: existing_project_id,
                name: "delta-project".to_string(),
                path: Some(repo.clone()),
                description: Some("Pre-9b L13 project".to_string()),
                color: Project::DEFAULT_COLOR.to_string(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .expect("insert existing project");
        store
            .conn
            .execute_batch(
                "DROP TABLE seed_memory_items;
                 DROP TABLE seed_session_launch_provenance;",
            )
            .expect("drop D2 tables to simulate L13");
        let table_count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM main.sqlite_master
                 WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
                [],
                |row| row.get(0),
            )
            .expect("count L13 tables");
        assert_eq!(table_count, 38);
    }

    // Boot `seedd` directly on the L13 home: must upgrade additively to 40 tables
    // while keeping `SEED_SCHEMA_BASELINE_VERSION == 1` and preserving the existing project.
    let mut one = Instance::start(&base, "l13-upg");
    {
        let conn = Connection::open(&db_path).expect("open upgraded seed.db");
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
            .expect("baseline setting");
        assert_eq!(baseline, "1");
        let table_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM main.sqlite_master
                 WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
                [],
                |row| row.get(0),
            )
            .expect("count upgraded tables");
        assert_eq!(table_count, 40);
    }

    let mut client = one.client();
    let projects: Vec<Project> = client.read("ListProjects", Value::Null);
    assert!(projects.iter().any(|p| p.id == existing_project_id));

    // Insert 10 active items (6 verified operator + 4 unverified agent) to test R3 caps & ordering.
    let mut created_ids = Vec::new();
    for i in 1..=6 {
        let res: SeedMemoryNoteResult = client.read(
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "project", "project_id": existing_project_id },
                "kind": "fact",
                "text": format!("Verified token_gamma fact #{i}: {}", "x".repeat(40)),
                "claim_operator_direct": true,
            }),
        );
        created_ids.push(res.item.id);
    }
    for i in 1..=4 {
        let res: SeedMemoryNoteResult = client.read(
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "project", "project_id": existing_project_id },
                "kind": "obligation",
                "text": format!("Unverified token_gamma note #{i}: {}", "y".repeat(40)),
                "author_kind": "agent",
            }),
        );
        created_ids.push(res.item.id);
    }

    // Requesting limit=50 and max_bytes=99999 MUST hard-cap to <= 8 items and <= 4096 bytes.
    let recall: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({
            "query": "TOKEN_GAMMA",
            "scope": { "kind": "project", "project_id": existing_project_id },
            "limit": 50,
            "max_bytes": 99999,
        }),
    );
    assert_eq!(recall.header, SEED_MEMORY_RECALL_HEADER);
    assert_eq!(
        recall.rendered.lines().next(),
        Some(SEED_MEMORY_RECALL_HEADER)
    );
    assert_eq!(recall.items.len(), 8);
    assert_eq!(recall.total_matched, 10);
    assert!(recall.truncated);
    assert!(recall.byte_len <= 4096);
    assert_eq!(recall.byte_len, recall.rendered.len());
    // Verified operator items MUST precede unverified agent items.
    for item in &recall.items[..6] {
        assert_eq!(item.state, SeedMemoryState::Verified);
        assert_eq!(item.author_kind, SeedMemoryAuthorKind::Operator);
    }
    for item in &recall.items[6..8] {
        assert_eq!(item.state, SeedMemoryState::Unverified);
        assert_eq!(item.author_kind, SeedMemoryAuthorKind::Agent);
    }
    // Every item line carries id, kind, scope, author_kind, state, and created_at.
    for item in &recall.items {
        assert!(recall.rendered.contains(&format!("id={}", item.id)));
        assert!(
            recall
                .rendered
                .contains(&format!("kind={}", item.kind.as_str()))
        );
        assert!(
            recall
                .rendered
                .contains(&format!("scope=project:{existing_project_id}"))
        );
        assert!(
            recall
                .rendered
                .contains(&format!("author_kind={}", item.author_kind.as_str()))
        );
        assert!(
            recall
                .rendered
                .contains(&format!("state={}", item.state.as_str()))
        );
        assert!(
            recall
                .rendered
                .contains(&format!("created_at={}", item.created_at))
        );
    }

    // Test strict 4096-byte truncation with large items.
    for i in 1..=5 {
        let _: SeedMemoryNoteResult = client.read(
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "project", "project_id": existing_project_id },
                "kind": "fact",
                "text": format!("BIG_BUDGET_TOKEN {i} {}", "z".repeat(1200)),
                "claim_operator_direct": true,
            }),
        );
    }
    let big_recall: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({
            "query": "big_budget_token",
            "scope": { "kind": "project", "project_id": existing_project_id },
        }),
    );
    assert_eq!(
        big_recall.rendered.lines().next(),
        Some(SEED_MEMORY_RECALL_HEADER)
    );
    assert!(big_recall.byte_len <= 4096);
    assert!(big_recall.items.len() < 5);
    assert!(big_recall.truncated);

    // R5: SeedMemoryCorrect writes a new verified operator item and atomically supersedes target.
    let target_id = created_ids[0];
    let corrected: SeedMemoryCorrectResult = client.read(
        "SeedMemoryCorrect",
        json!({
            "target_id": target_id,
            "text": "Corrected authoritative fact SUPERSEDE_UNIQUE_MARKER.",
        }),
    );
    assert_eq!(corrected.item.state, SeedMemoryState::Verified);
    assert_eq!(corrected.item.author_kind, SeedMemoryAuthorKind::Operator);
    assert_eq!(corrected.superseded_item.id, target_id);
    assert_eq!(corrected.superseded_item.state, SeedMemoryState::Superseded);
    assert_eq!(
        corrected.superseded_item.superseded_by_id,
        Some(corrected.item.id)
    );
    // Double-superseding fails closed.
    let err = client
        .call(
            "SeedMemoryCorrect",
            json!({ "target_id": target_id, "text": "Second correction" }),
        )
        .expect_err("already superseded target must be refused");
    assert_eq!(refusal_code(&err), Some(ERR_MEMORY_ALREADY_SUPERSEDED));

    // Superseded item disappears from default list & recall, visible with include_superseded=true.
    let list_no_sup: SeedMemoryListResult = client.read(
        "SeedMemoryList",
        json!({ "scope": { "kind": "project", "project_id": existing_project_id } }),
    );
    assert!(!list_no_sup.items.iter().any(|i| i.id == target_id));
    let list_with_sup: SeedMemoryListResult = client.read(
        "SeedMemoryList",
        json!({
            "scope": { "kind": "project", "project_id": existing_project_id },
            "include_superseded": true,
        }),
    );
    assert!(list_with_sup.items.iter().any(|i| i.id == target_id));

    // R5 auth boundary: unauthenticated (keyless), session-tokened, and invalid-key calls
    // to SeedMemory* (including SeedMemoryDelete) MUST all be refused!
    let mut keyless = Client::keyless(&one.socket);
    for (method, params) in [
        (
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "personal" },
                "kind": "fact",
                "text": "Unauthenticated note",
                "claim_operator_direct": true,
            }),
        ),
        ("SeedMemoryRecall", json!({})),
        ("SeedMemoryList", json!({})),
        ("SeedMemoryShow", json!({ "id": corrected.item.id })),
        (
            "SeedMemoryCorrect",
            json!({ "target_id": corrected.item.id, "text": "Unauthenticated edit" }),
        ),
        ("SeedMemoryDelete", json!({ "id": corrected.item.id })),
    ] {
        let err = keyless
            .call(method, params.clone())
            .expect_err(&format!("keyless {method} must be refused"));
        assert_eq!(err.code, INVALID_REQUEST, "{method}: {}", err.message);
        assert_eq!(refusal_code(&err), Some("operator_key_required"));

        // Worker-style session_token without operator_key MUST ALSO be refused.
        let tokened = RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(777)),
            method: method.to_string(),
            params,
            session_token: Some("worker-session-token".into()),
            operator_key: None,
        };
        let err = keyless
            .exchange(&tokened)
            .error
            .expect(&format!("session_token {method} must be refused"));
        assert_eq!(err.code, INVALID_REQUEST);
        // #9635: Tokened requests from an Unrestricted peer receive `tokened_unrestricted_refused`.
        assert_eq!(refusal_code(&err), Some("tokened_unrestricted_refused"));
    }

    // Operator-authenticated SeedMemoryDelete scrubs `text` and `verified_how` in SQLite
    // and leaves only an auditable `deleted_stub`.
    let deleted: SeedMemoryDeleteResult =
        client.read("SeedMemoryDelete", json!({ "id": corrected.item.id }));
    assert!(!deleted.already_deleted);
    assert_eq!(deleted.item.state, SeedMemoryState::DeletedStub);
    assert_eq!(deleted.item.text, "");
    assert_eq!(deleted.item.verified_how, None);
    assert!(deleted.item.deleted_at.is_some());

    // Deleted text must NEVER appear in recall, content queries, or raw SQLite.
    let recall_deleted: SeedMemoryRecallResult = client.read(
        "SeedMemoryRecall",
        json!({
            "query": "SUPERSEDE_UNIQUE_MARKER",
            "scope": { "kind": "project", "project_id": existing_project_id },
        }),
    );
    assert!(recall_deleted.items.is_empty());
    assert!(!recall_deleted.rendered.contains("SUPERSEDE_UNIQUE_MARKER"));

    let list_with_stubs: SeedMemoryListResult = client.read(
        "SeedMemoryList",
        json!({
            "scope": { "kind": "project", "project_id": existing_project_id },
            "include_deleted_stubs": true,
        }),
    );
    let stub = list_with_stubs
        .items
        .iter()
        .find(|i| i.id == corrected.item.id)
        .expect("deleted_stub visible when include_deleted_stubs=true");
    assert_eq!(stub.state, SeedMemoryState::DeletedStub);
    assert_eq!(stub.text, "");
    assert_eq!(stub.verified_how, None);

    {
        let conn = Connection::open(&db_path).expect("open seed.db");
        let (raw_text, raw_how, raw_state, raw_deleted_at): (
            String,
            Option<String>,
            String,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT text, verified_how, state, deleted_at FROM seed_memory_items WHERE id = ?1",
                [corrected.item.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("query scrubbed row");
        assert_eq!(raw_text, "");
        assert_eq!(raw_how, None);
        assert_eq!(raw_state, "deleted_stub");
        assert!(raw_deleted_at.is_some());
    }

    assert!(one.stop().success());
}

/// #9598 Regression 4 (Linux worker-scope peer fence): prove that a peer inside
/// `seed-workers.slice` is refused on all `SeedMemory*` RPCs (including
/// `SeedMemoryDelete`) both keyless and even when presenting the operator key.
#[cfg(target_os = "linux")]
#[test]
fn worker_scope_peer_cannot_mutate_or_delete_memory() {
    let scratch = disk_scratch();
    let root = scratch.path().canonicalize().expect("canonical scratch");
    fs::create_dir(root.join("w-scope")).expect("mkdir w-scope");
    let peer_cgroup = root.join("w-scope/peer-cgroup");
    fs::write(&peer_cgroup, "0::/").expect("init unrestricted peer cgroup");
    let mut one = Instance::start(&root, "w-scope");

    // Seed one personal item as the unrestricted operator first.
    let mut op = one.client();
    let note: SeedMemoryNoteResult = op.read(
        "SeedMemoryNote",
        json!({
            "scope": { "kind": "personal" },
            "kind": "fact",
            "text": "Keep diffs minimal and explicit.",
            "claim_operator_direct": true,
        }),
    );

    // Move the peer view into a Seed worker scope and connect anew.
    fs::write(
        &peer_cgroup,
        "0::/seed-workers.slice/seed-worker-test.scope",
    )
    .expect("set worker cgroup");

    let mut worker_keyless = Client::keyless(&one.socket);
    let mut worker_with_key = one.client();
    for (method, params) in [
        ("SeedMemoryDelete", json!({ "id": note.item.id })),
        (
            "SeedMemoryCorrect",
            json!({ "target_id": note.item.id, "text": "Tampered" }),
        ),
        (
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "personal" },
                "kind": "fact",
                "text": "Worker injected memory",
                "claim_operator_direct": true,
            }),
        ),
        ("SeedMemoryRecall", json!({})),
        ("SeedMemoryList", json!({})),
        ("SeedMemoryShow", json!({ "id": note.item.id })),
    ] {
        let keyless_err = worker_keyless
            .call(method, params.clone())
            .expect_err(&format!("worker-scope keyless {method} must be refused"));
        assert!(
            keyless_err
                .message
                .starts_with("worker_scope_operator_rpc_denied"),
            "{method}: {}",
            keyless_err.message
        );

        let keyed_err = worker_with_key
            .call(method, params)
            .expect_err(&format!("worker-scope keyed {method} must be refused"));
        assert_eq!(keyed_err.code, INVALID_REQUEST);
        assert_eq!(
            refusal_code(&keyed_err),
            Some("operator_key_from_agent_scope")
        );
    }

    // Confirm the item was completely untouched.
    fs::write(&peer_cgroup, "0::/").expect("restore unrestricted cgroup");
    let mut op_after = one.client();
    let shown: SeedMemoryShowResult =
        op_after.read("SeedMemoryShow", json!({ "id": note.item.id }));
    assert_eq!(shown.item.state, SeedMemoryState::Verified);
    assert_eq!(shown.item.text, "Keep diffs minimal and explicit.");

    assert!(one.stop().success());
}
