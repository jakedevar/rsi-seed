//! The per-sandbox login copies of a running daemon: a live session's copy
//! follows the operator's login, a turn refused for its login gets one renewed
//! copy and one more try, and a finished session keeps no copy.
//!
//! Under the enforced fence the launch writes the copies itself. A runner that
//! already holds a Seatbelt profile cannot nest one, so there the turns start
//! unfenced and the test writes the copies a fenced launch leaves.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use support::{Instance, StartsGuard, disk_scratch, enforce_sandbox_available, repository};
use uuid::Uuid;

const INTERVAL_ENV: &str = "SEED_LOGIN_SWEEP_INTERVAL_SECS";

/// Stand-in `claude`, `codex` and `agy`. Each run holds until `.release`
/// appears in its sandbox. A `claude` run whose prompt says `REVOKED` then
/// refuses the login unless its copy holds the text in `.works-with`.
const STAND_IN: &str = r#"#!/bin/sh
case "${1:-}" in
  --help) echo '--output-format --input-format --dangerously-skip-permissions --print-timeout --model --effort --conversation'; exit 0 ;;
  --version) echo 'codex-cli 0.1.0'; exit 0 ;;
esac
native=native-login
prev=""
prompt=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
case "$0" in
  */claude) if [ "$prompt" = "--" ]; then prompt="$(cat)"; fi ;;
  *) cat >/dev/null ;;
esac
echo "$$" >> .starts
printf '%s\n' "$prompt" >> .prompts
hold() { while [ ! -e .release ]; do sleep 0.05; done; }
case "$0" in
  */codex)
    thread=c637e97a-e1da-4004-8e2a-ff4b63abfa40
    home="${CODEX_HOME:-$HOME/.codex}"
    mkdir -p "$home/sessions"
    printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s"}}\n' "$thread" "$PWD" > "$home/sessions/rollout-$thread.jsonl"
    # A CLI that replaces its login by rename leaves a file where the launch put a link.
    if [ -L "$home/auth.json" ]; then cat "$home/auth.json" > "$home/auth.new" && mv "$home/auth.new" "$home/auth.json"; fi
    printf '{"type":"thread.started","thread_id":"%s"}\n' "$thread"
    echo '{"type":"turn.started"}'
    hold
    echo '{"type":"item.completed","item":{"type":"agent_message","text":"codex-ok"}}'
    echo '{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":2}}' ;;
  */agy)
    echo '{"event":"init","conversation_id":"agy-login","init":{"model":"gemini-4-neon-medium"}}'
    hold
    echo '{"event":"step_update","step_update":{"step_index":0,"step_type":"agent_response","state":"DONE","text_delta":"agy-ok"}}'
    echo '{"event":"result","result":{"conversation_id":"agy-login","status":"SUCCESS","response":"agy-ok","num_turns":1}}' ;;
  *)
    printf '{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"0.0.0-fake"}\n' "$native"
    hold
    case "$prompt" in
      *REVOKED*)
        if ! grep -q "$(cat .works-with)" .rsi-tmp/claude-config/.credentials.json; then
          refused='Failed to authenticate: OAuth token revoked. Log in again.'
          printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"%s"}]}}\n' "$refused"
          printf '{"type":"result","subtype":"success","is_error":true,"num_turns":1,"result":"%s","session_id":"%s"}\n' "$refused" "$native"
          exit 1
        fi ;;
    esac
    printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"claude-ok"}]}}'
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"claude-ok","session_id":"%s"}\n' "$native" ;;
esac
"#;

/// Where each provider's copy and seed marker are, below a sandbox.
const CLAUDE_DIR: &str = ".rsi-tmp/claude-config";
const CLAUDE_COPY: &str = ".credentials.json";
const CODEX_DIR: &str = ".rsi-tmp/codex-home";
const CODEX_COPY: &str = "auth.json";
const AGY_DIR: &str = ".rsi-tmp/agy-home/.gemini/antigravity-cli";
const AGY_COPY: &str = "antigravity-oauth-token";
const MARKER: &str = ".rsi-login-seeded";

fn write_atomically(path: &Path, bytes: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let staged = path.with_extension("new");
    fs::write(&staged, bytes).unwrap();
    fs::rename(&staged, path).unwrap();
}

/// The operator's Claude login, as the operator's CLI writes it. A later
/// `life` is a later token.
fn claude_login(one: &Instance, access: &str, life_hours: i64) -> String {
    let login = json!({"claudeAiOauth":{
        "accessToken":access, "refreshToken":"decoy-refresh",
        "expiresAt":chrono::Utc::now().timestamp_millis() + life_hours * 3_600_000,
        "scopes":["user:inference"], "subscriptionType":"max"
    }})
    .to_string();
    write_atomically(&one.user_home.join(".claude/.credentials.json"), &login);
    login
}

fn codex_login(one: &Instance, access: &str) {
    // An unsigned token whose `exp` is in 2100; the suffix tells two apart.
    let token = format!("eyJhbGciOiJub25lIn0.eyJleHAiOjQxMDI0NDQ4MDB9.{access}");
    let login = json!({"OPENAI_API_KEY":null, "last_refresh":"2026-01-01T00:00:00Z", "tokens":{
        "access_token":token, "id_token":token, "account_id":"stand-in",
        "refresh_token":"decoy-refresh"
    }});
    write_atomically(&one.user_home.join(".codex/auth.json"), &login.to_string());
}

fn agy_login(one: &Instance, access: &str) {
    let login = json!({"token":{
        "access_token":access, "refresh_token":"decoy-refresh",
        "expiry":"2099-01-01T00:00:00Z"
    }});
    write_atomically(
        &one.user_home
            .join(".gemini/antigravity-cli/antigravity-oauth-token"),
        &login.to_string(),
    );
}

fn daemon(base: &Path, name: &str, interval: Option<&str>) -> Instance {
    let env = interval
        .map(|secs| vec![(INTERVAL_ENV.to_string(), secs.to_string())])
        .unwrap_or_default();
    let one = Instance::start_with_env(base, name, env);
    one.install_provider(STAND_IN);
    for bin in ["codex", "agy"] {
        fs::copy(one.bin.join("claude"), one.bin.join(bin)).unwrap();
        support::staged::ready(&one.bin.join(bin));
    }
    fs::create_dir_all(one.user_home.join(".claude")).unwrap();
    fs::write(one.user_home.join(".claude/settings.json"), "{}").unwrap();
    claude_login(&one, "first-access", 24);
    codex_login(&one, "first-access");
    agy_login(&one, "first-access");
    repository(&one.work);
    one
}

fn call(one: &Instance, method: &str, params: Value) -> Value {
    one.client()
        .call(method, params)
        .unwrap_or_else(|error| panic!("{method}: {error:?}\n{}", one.stderr()))
}

fn set_fence(one: &Instance, mode: &str) {
    call(
        one,
        "UpdateDaemonConfig",
        json!({"field": "worker_fs_isolation", "value": mode}),
    );
}

fn wait(one: &Instance, what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(
            Instant::now() < end,
            "timed out waiting for {what}:\n{}",
            one.stderr()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct Launched {
    id: String,
    sandbox: PathBuf,
}

/// A turn that is running and holding. Where the runner can fence it, it is
/// fenced and the launch has written its copy.
fn launch(one: &Instance, guard: &mut StartsGuard, provider: &str, query: &str) -> Launched {
    if !enforce_sandbox_available() {
        set_fence(one, "off");
    }
    let (model, effort) = match provider {
        "Claude" => ("claude-opus-4-6", Some("max")),
        "Codex" => ("gpt-5.4", Some("high")),
        _ => ("gemini-4-neon-medium", None),
    };
    let mut params = json!({
        "query": query,
        "working_dir": one.work,
        "provider": provider,
        "model": model,
        "tags": ["login"],
    });
    if let Some(effort) = effort {
        params["effort"] = json!(effort);
    }
    guard.set_bin(&one.bin);
    guard.track_sandbox_root(one.home.join("sandboxes"));
    let id = call(one, "LaunchSession", params)["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    let sandbox = one.home.join("sandboxes").join(&id);
    guard.track(sandbox.clone());
    wait(one, "the provider to start", || {
        sandbox.join(".starts").exists()
    });
    if !enforce_sandbox_available() {
        set_fence(one, "enforce");
    }
    Launched { id, sandbox }
}

/// The two launch homes of a sandbox: the second for a launch whose shell runs
/// unsandboxed.
fn codex_launch_homes(one: &Instance, sandbox: &Path) -> [PathBuf; 2] {
    let state = sandbox.join(CODEX_DIR);
    let digest = Sha256::digest(state.as_os_str().as_encoded_bytes());
    let name = format!("codex-home-{}", hex::encode(&digest[..16]));
    let turns = one.home.join("turns");
    [turns.join(&name), turns.join(format!("{name}-open"))]
}

/// What a fenced launch leaves in a sandbox, where no launch could write it.
fn plant(sandbox: &Path, dir: &str, copy: &str, contents: &str) {
    let dir = sandbox.join(dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(copy), contents).unwrap();
    fs::write(dir.join(MARKER), "").unwrap();
}

fn plant_claude(sandbox: &Path) {
    let copy = json!({"claudeAiOauth":{
        "accessToken":"first-access",
        "expiresAt":chrono::Utc::now().timestamp_millis() + 3_600_000,
        "scopes":["user:inference"], "subscriptionType":"max"
    }});
    plant(sandbox, CLAUDE_DIR, CLAUDE_COPY, &copy.to_string());
}

/// The copy of `provider` in the sandbox and, for Codex, in its launch home.
fn plant_copies(one: &Instance, sandbox: &Path, provider: &str) {
    if enforce_sandbox_available() {
        return;
    }
    match provider {
        "Claude" => plant_claude(sandbox),
        "Codex" => {
            plant(sandbox, CODEX_DIR, CODEX_COPY, "{\"tokens\":{}}");
            let [_, home] = codex_launch_homes(one, sandbox);
            fs::create_dir_all(&home).unwrap();
            fs::write(home.join(CODEX_COPY), "{\"tokens\":{}}").unwrap();
        }
        _ => plant(sandbox, AGY_DIR, AGY_COPY, "{\"token\":{}}"),
    }
}

/// Every login copy left for this sandbox.
fn copies(one: &Instance, sandbox: &Path) -> Vec<PathBuf> {
    let [fenced, open] = codex_launch_homes(one, sandbox);
    [
        sandbox.join(CLAUDE_DIR).join(CLAUDE_COPY),
        sandbox.join(CODEX_DIR).join(CODEX_COPY),
        sandbox.join(AGY_DIR).join(AGY_COPY),
        fenced.join(CODEX_COPY),
        open.join(CODEX_COPY),
    ]
    .into_iter()
    .filter(|path| path.symlink_metadata().is_ok())
    .collect()
}

fn status(one: &Instance, id: &str) -> String {
    call(one, "GetSession", json!({ "session_id": id }))["status"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn settle(one: &Instance, session: &Launched, want: &str) -> Value {
    wait(one, &format!("status {want}"), || {
        status(one, &session.id) == want
    });
    call(one, "GetSession", json!({ "session_id": session.id }))
}

fn release(session: &Launched) {
    fs::write(session.sandbox.join(".release"), "").unwrap();
}

fn starts(session: &Launched) -> usize {
    fs::read_to_string(session.sandbox.join(".starts"))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn copy_text(session: &Launched, dir: &str, copy: &str) -> String {
    fs::read_to_string(session.sandbox.join(dir).join(copy)).unwrap_or_default()
}

/// Everything the daemon said about a session, to look for a leaked token.
fn said(one: &Instance, id: &str) -> String {
    let events = call(one, "GetConversation", json!({ "session_id": id }));
    let session = call(one, "GetSession", json!({ "session_id": id }));
    format!("{events}\n{session}\n{}", one.stderr())
}

fn assert_no_token(text: &str) {
    for secret in ["first-access", "newer-access", "decoy-refresh"] {
        assert!(!text.contains(secret), "{secret} leaked:\n{text}");
    }
}

#[test]
fn a_live_sessions_copy_follows_the_login_and_goes_when_the_session_ends() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "follow", Some("1"));
    let session = launch(&one, &mut guard, "Claude", "hold");
    plant_copies(&one, &session.sandbox, "Claude");
    assert!(copy_text(&session, CLAUDE_DIR, CLAUDE_COPY).contains("first-access"));

    let operator = claude_login(&one, "newer-access", 25);
    wait(&one, "the copy to follow the operator's login", || {
        copy_text(&session, CLAUDE_DIR, CLAUDE_COPY).contains("newer-access")
    });
    let copy = copy_text(&session, CLAUDE_DIR, CLAUDE_COPY);
    assert!(
        !copy.contains("decoy-refresh"),
        "a refresh token was copied"
    );
    assert!(!copy.contains("refreshToken"), "a refresh token was copied");

    release(&session);
    settle(&one, &session, "Completed");
    wait(&one, "the copy of the ended session to go", || {
        copies(&one, &session.sandbox).is_empty()
    });
    assert_eq!(
        fs::read_to_string(one.user_home.join(".claude/.credentials.json")).unwrap(),
        operator,
        "the operator's login was written"
    );
    assert!(one.stop().success());
}

#[test]
fn a_turn_refused_for_a_revoked_token_is_retried_once_with_a_renewed_copy() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    // The default interval: no sweep falls between the change and the refusal.
    let mut one = daemon(scratch.path(), "retry", None);
    let session = launch(&one, &mut guard, "Claude", "REVOKED work");
    plant_copies(&one, &session.sandbox, "Claude");
    if !enforce_sandbox_available() {
        // The second process starts unfenced here, as the first did.
        set_fence(&one, "off");
    }
    fs::write(session.sandbox.join(".works-with"), "newer-access").unwrap();
    let operator = claude_login(&one, "newer-access", 25);
    assert!(copy_text(&session, CLAUDE_DIR, CLAUDE_COPY).contains("first-access"));

    release(&session);
    let done = settle(&one, &session, "Completed");
    assert_eq!(starts(&session), 2, "{done}");
    let said = said(&one, &session.id);
    assert!(said.contains("claude-ok"), "{said}");
    assert!(said.contains("renewed"), "the retry is not told: {said}");
    assert_no_token(&said);
    assert!(
        copies(&one, &session.sandbox).is_empty(),
        "the ended session kept {:?}",
        copies(&one, &session.sandbox)
    );
    assert_eq!(
        fs::read_to_string(one.user_home.join(".claude/.credentials.json")).unwrap(),
        operator
    );
    assert!(one.stop().success());
}

#[test]
fn a_login_still_refused_after_the_retry_fails_and_says_what_to_do() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "refused", None);
    let session = launch(&one, &mut guard, "Claude", "REVOKED work");
    plant_copies(&one, &session.sandbox, "Claude");
    if !enforce_sandbox_available() {
        set_fence(&one, "off");
    }
    fs::write(session.sandbox.join(".works-with"), "no-such-token").unwrap();

    release(&session);
    let failed = settle(&one, &session, "Failed");
    assert_eq!(starts(&session), 2, "one retry and no more: {failed}");
    assert_eq!(
        failed["stop_reason"], "provider_error:provider_auth_invalid",
        "{failed}"
    );
    let said = said(&one, &session.id);
    assert!(said.contains("/login"), "no remedy is named: {said}");
    assert_no_token(&said);
    assert!(copies(&one, &session.sandbox).is_empty());
    assert!(one.stop().success());
}

/// The operator's own retry budget still holds: none allowed, none started.
#[test]
fn a_retry_the_budget_refuses_leaves_the_turn_failed_and_no_copy() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "noretry", None);
    let session = launch(&one, &mut guard, "Claude", "REVOKED work");
    plant_copies(&one, &session.sandbox, "Claude");
    if !enforce_sandbox_available() {
        set_fence(&one, "off");
    }
    fs::write(session.sandbox.join(".works-with"), "newer-access").unwrap();
    claude_login(&one, "newer-access", 25);
    let conn = rusqlite::Connection::open(one.home.join("seed.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(10)).unwrap();
    let added = conn
        .execute(
            "INSERT INTO model_budget_policies \
             (policy_key, scope_kind, scope_id, max_retries, updated_at) \
             SELECT 'no-retry', 'retry', id, 0, ?2 \
             FROM model_invocations WHERE session_id = ?1",
            rusqlite::params![session.id, chrono::Utc::now().to_rfc3339()],
        )
        .unwrap();
    assert_eq!(added, 1);

    release(&session);
    let failed = settle(&one, &session, "Failed");
    assert_eq!(starts(&session), 1, "{failed}");
    let said = said(&one, &session.id);
    assert!(said.contains("The retry did not start"), "{said}");
    assert!(said.contains("/login"), "no remedy is named: {said}");
    assert_no_token(&said);
    assert!(copies(&one, &session.sandbox).is_empty());
    assert!(one.stop().success());
}

/// Rule 4 for the other providers, at the end of the turn itself: the default
/// interval leaves no sweep to do it.
#[test]
fn codex_and_antigravity_copies_go_when_the_session_ends() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "ends", None);
    for provider in ["Codex", "Antigravity"] {
        let session = launch(&one, &mut guard, provider, "hold");
        plant_copies(&one, &session.sandbox, provider);
        assert!(!copies(&one, &session.sandbox).is_empty(), "{provider}");
        release(&session);
        settle(&one, &session, "Completed");
        assert_eq!(
            copies(&one, &session.sandbox),
            Vec::<PathBuf>::new(),
            "{provider}"
        );
    }
    assert!(one.stop().success());
}

#[test]
fn a_start_that_fails_removes_its_login_copy() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "unstarted", None);
    let session = launch(&one, &mut guard, "Codex", "hold");
    release(&session);
    settle(&one, &session, "Completed");

    plant_copies(&one, &session.sandbox, "Codex");
    if !enforce_sandbox_available() {
        set_fence(&one, "off");
    }
    // Found on PATH and executable, and no process can be made of it.
    fs::write(one.bin.join("codex"), "#!/nonexistent/interpreter\n").unwrap();
    let refused = one.client().call(
        "ContinueSession",
        json!({ "session_id": session.id, "query": "again" }),
    );
    // A fenced launch starts a wrapper, which fails only once it runs.
    if !enforce_sandbox_available() {
        assert!(refused.is_err(), "{refused:?}");
    }
    wait(&one, "the failed start to remove its copy", || {
        copies(&one, &session.sandbox).is_empty()
    });
    assert!(one.stop().success());
}

/// A session row that holds a sandbox, with no launch behind it. The sweep
/// works from these rows, so this runs where no provider can be started.
fn sandbox_row(one: &Instance, status: &str) -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let sandbox = one.home.join("sandboxes").join(&id);
    fs::create_dir_all(&sandbox).unwrap();
    let conn = rusqlite::Connection::open(one.home.join("seed.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(10)).unwrap();
    conn.execute(
        "INSERT INTO sessions (id, query, working_dir, status, created_at, updated_at, \
         sandbox_root, sandbox_cleanup_state) VALUES (?1, 'row', ?2, ?3, ?4, ?4, ?2, 'Live')",
        rusqlite::params![
            id,
            sandbox.to_str().unwrap(),
            status,
            chrono::Utc::now().to_rfc3339()
        ],
    )
    .unwrap();
    plant_claude(&sandbox);
    plant(&sandbox, CODEX_DIR, CODEX_COPY, "{\"tokens\":{}}");
    plant(&sandbox, AGY_DIR, AGY_COPY, "{\"token\":{}}");
    let [_, home] = codex_launch_homes(one, &sandbox);
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(CODEX_COPY), "{\"tokens\":{}}").unwrap();
    sandbox
}

/// The loop runs from the daemon's start: every provider's live copy follows
/// the operator's login within the interval, and what a finished session left
/// behind goes.
#[test]
fn the_daemon_renews_live_copies_and_removes_finished_ones() {
    let scratch = disk_scratch();
    let mut one = daemon(scratch.path(), "sweep", Some("1"));
    // Waiting for an answer: live, with no process for start-up to recover.
    let live = sandbox_row(&one, "WaitingApproval");
    let finished = sandbox_row(&one, "Completed");

    claude_login(&one, "newer-access", 25);
    codex_login(&one, "newer-access");
    agy_login(&one, "newer-access");
    let operator = [
        ".claude/.credentials.json",
        ".codex/auth.json",
        ".gemini/antigravity-cli/antigravity-oauth-token",
    ]
    .map(|name| one.user_home.join(name))
    .map(|path| (path.clone(), fs::read_to_string(path).unwrap()));

    let renewed = [
        live.join(CLAUDE_DIR).join(CLAUDE_COPY),
        live.join(CODEX_DIR).join(CODEX_COPY),
        live.join(AGY_DIR).join(AGY_COPY),
    ];
    let holds_new =
        |path: &PathBuf| fs::read_to_string(path).is_ok_and(|copy| copy.contains("newer-access"));
    wait(&one, "the live copies to follow the operator", || {
        renewed.iter().all(&holds_new)
    });
    for path in &renewed {
        let copy = fs::read_to_string(path).unwrap();
        assert!(!copy.contains("decoy-refresh"), "{}", path.display());
    }
    wait(&one, "the finished session's copies to go", || {
        copies(&one, &finished).is_empty()
    });
    for (path, login) in operator {
        assert_eq!(fs::read_to_string(&path).unwrap(), login, "{path:?}");
    }
    assert_no_token(&one.stderr());
    assert!(one.stop().success());

    // What was left while no daemon ran goes with the first sweep of the next.
    // Reopening the database stages a copy of it in the temporary directory.
    let temp = scratch.path().display().to_string();
    one.env.push(("TMPDIR".to_string(), temp));
    plant(&finished, CODEX_DIR, CODEX_COPY, "{\"tokens\":{}}");
    plant(&finished, AGY_DIR, AGY_COPY, "{\"token\":{}}");
    one.spawn();
    wait(&one, "the first sweep", || {
        copies(&one, &finished).is_empty()
    });
    assert!(one.stop().success());
}

#[test]
fn an_unusable_sweep_interval_refuses_to_start() {
    let scratch = disk_scratch();
    let home = scratch.path().join("seed-home");
    let mut child = support::seedd_command("/usr/bin:/bin")
        .env(INTERVAL_ENV, "0")
        .env("HOME", scratch.path())
        .args(["--home", home.to_str().unwrap()])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(25));
    }
    let served = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!served, "the daemon served with a zero interval: {said}");
    assert!(!output.status.success(), "{said}");
    assert!(said.contains(INTERVAL_ENV), "{said}");
}
