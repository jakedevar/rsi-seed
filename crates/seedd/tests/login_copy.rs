//! The per-sandbox login copies of a running daemon: a live run's copy
//! follows the operator's login, and no copy outlives its run.
//!
//! Every turn here runs under the enforced fence, so the launch writes the
//! copies itself. A runner that already holds a Seatbelt profile cannot nest
//! one, and these tests do nothing there.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use support::{Instance, StartsGuard, disk_scratch, enforce_sandbox_available, repository};

const INTERVAL_ENV: &str = "SEED_LOGIN_SWEEP_INTERVAL_SECS";
const PROVIDERS: [&str; 3] = ["Claude", "Codex", "Antigravity"];

/// Stand-in `claude`, `codex` and `agy`. Each run holds until `.release`
/// appears in its sandbox.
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
    # The item's attributes only, never its secret; only the exit status is kept.
    if [ "$prompt" = keychain ]; then
      HOME="$(eval echo "~$(id -un)")" /usr/bin/security find-generic-password -s 'Claude Code-credentials' >/dev/null 2>&1
      echo "$?" > .keychain
    fi
    printf '{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"0.0.0-fake"}\n' "$native"
    hold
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

fn daemon(base: &Path, name: &str, interval: &str) -> Instance {
    let env = vec![(INTERVAL_ENV.to_string(), interval.to_string())];
    let one = Instance::start_with_env(base, name, env);
    one.install_provider(STAND_IN);
    for bin in ["codex", "agy"] {
        fs::copy(one.bin.join("claude"), one.bin.join(bin)).unwrap();
        support::staged::ready(&one.bin.join(bin));
    }
    fs::create_dir_all(one.user_home.join(".claude")).unwrap();
    fs::write(one.user_home.join(".claude/settings.json"), "{}").unwrap();
    logins(&one, "first-access", 24);
    repository(&one.work);
    one
}

fn logins(one: &Instance, access: &str, claude_hours: i64) {
    claude_login(one, access, claude_hours);
    codex_login(one, access);
    agy_login(one, access);
}

fn call(one: &Instance, method: &str, params: Value) -> Value {
    one.client()
        .call(method, params)
        .unwrap_or_else(|error| panic!("{method}: {error:?}\n{}", one.stderr()))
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

/// A fenced turn that is running and holding, with its copy written.
fn launch(one: &Instance, guard: &mut StartsGuard, provider: &str) -> Launched {
    launch_with(one, guard, provider, "hold")
}

fn launch_with(one: &Instance, guard: &mut StartsGuard, provider: &str, query: &str) -> Launched {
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
    // The first launch into a project can find its object store still being made.
    let mut launched = None;
    wait(one, "the launch", || {
        match one.client().call("LaunchSession", params.clone()) {
            Ok(reply) => launched = Some(reply),
            Err(error) => assert!(
                format!("{error:?}").contains("repository_store_preparing"),
                "{error:?}"
            ),
        }
        launched.is_some()
    });
    let id = launched.unwrap()["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    let sandbox = one.home.join("sandboxes").join(&id);
    guard.track(sandbox.clone());
    wait(one, "the provider to start", || {
        sandbox.join(".starts").exists()
    });
    Launched { id, sandbox }
}

/// The copy of `provider` inside the sandbox.
fn copy_of(session: &Launched, provider: &str) -> PathBuf {
    let (dir, copy) = match provider {
        "Claude" => (CLAUDE_DIR, CLAUDE_COPY),
        "Codex" => (CODEX_DIR, CODEX_COPY),
        _ => (AGY_DIR, AGY_COPY),
    };
    session.sandbox.join(dir).join(copy)
}

fn text(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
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

/// Whether a stand-in this session started still runs.
fn any_provider_alive(session: &Launched) -> bool {
    text(&session.sandbox.join(".starts"))
        .lines()
        .filter_map(|line| line.parse().ok())
        .any(|pid| nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok())
}

/// Long enough for two passes of a one-second interval.
fn two_passes() {
    std::thread::sleep(Duration::from_millis(2500));
}

#[test]
fn a_live_runs_copy_follows_the_login_and_goes_when_the_run_ends() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "follow", "1");
    let sessions = PROVIDERS.map(|provider| (provider, launch(&one, &mut guard, provider)));
    for (provider, session) in &sessions {
        assert!(
            text(&copy_of(session, provider)).contains("first-access"),
            "{provider}"
        );
    }

    logins(&one, "newer-access", 25);
    for (provider, session) in &sessions {
        let copy = copy_of(session, provider);
        wait(&one, &format!("the {provider} copy to follow"), || {
            text(&copy).contains("newer-access")
        });
        assert!(!text(&copy).contains("decoy-refresh"), "{provider}");
        assert_eq!(
            fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    for (provider, session) in &sessions {
        release(session);
        settle(&one, session, "Completed");
        assert_eq!(
            copies(&one, &session.sandbox),
            Vec::<PathBuf>::new(),
            "{provider}"
        );
    }
    assert!(!one.stderr().contains("newer-access"), "a token was logged");
    assert!(one.stop().success());
}

/// The fence is switched off under a live run, and its session plants the
/// other providers' files: only the copy the launch wrote is renewed.
#[test]
fn a_planted_file_of_another_provider_gets_no_login() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "planted", "1");
    let session = launch(&one, &mut guard, "Claude");
    let planted = ["Codex", "Antigravity"].map(|provider| copy_of(&session, provider));
    for path in &planted {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "planted").unwrap();
        fs::write(path.with_file_name(MARKER), "").unwrap();
    }
    call(
        &one,
        "UpdateDaemonConfig",
        json!({"field": "worker_fs_isolation", "value": "off"}),
    );

    logins(&one, "newer-access", 25);
    wait(&one, "the Claude copy to follow", || {
        text(&copy_of(&session, "Claude")).contains("newer-access")
    });
    two_passes();
    for path in &planted {
        assert_eq!(text(path), "planted", "{}", path.display());
    }
    release(&session);
    settle(&one, &session, "Completed");
    assert!(one.stop().success());
}

#[test]
fn a_login_that_cannot_be_read_leaves_the_live_copy() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "unreadable", "1");
    let sessions = PROVIDERS.map(|provider| (provider, launch(&one, &mut guard, provider)));
    let operator = [
        ".claude/.credentials.json",
        ".codex/auth.json",
        ".gemini/antigravity-cli/antigravity-oauth-token",
    ]
    .map(|name| one.user_home.join(name));

    for path in &operator {
        write_atomically(path, "not a login");
    }
    two_passes();
    for path in &operator {
        fs::remove_file(path).unwrap();
    }
    two_passes();
    for (provider, session) in &sessions {
        assert!(
            text(&copy_of(session, provider)).contains("first-access"),
            "{provider}"
        );
    }
    logins(&one, "newer-access", 25);
    for (provider, session) in &sessions {
        wait(&one, &format!("the {provider} copy to follow"), || {
            text(&copy_of(session, provider)).contains("newer-access")
        });
        release(session);
        settle(&one, session, "Completed");
    }
    assert!(one.stop().success());
}

/// A session can leave a hard link where its copy goes: the next launch
/// replaces the name and never opens or chmods the file behind it.
#[test]
fn a_hard_link_at_the_copys_name_keeps_its_mode_and_content() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "linked", "60");
    for provider in PROVIDERS {
        let session = launch(&one, &mut guard, provider);
        let copy = copy_of(&session, provider);
        let held = text(&copy);
        release(&session);
        settle(&one, &session, "Completed");

        let other = one.work.with_file_name(format!("other-{provider}"));
        fs::write(&other, &held).unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&other, &copy).unwrap();
        fs::remove_file(session.sandbox.join(".starts")).unwrap();
        call(
            &one,
            "ContinueSession",
            json!({ "session_id": session.id, "query": "again" }),
        );
        settle(&one, &session, "Completed");
        assert_eq!(text(&other), held, "{provider}");
        assert_eq!(
            fs::metadata(&other).unwrap().permissions().mode() & 0o777,
            0o644,
            "{provider}"
        );
    }
    assert!(one.stop().success());
}

/// The fence keeps a session from the Keychain item the daemon reads.
#[cfg(target_os = "macos")]
#[test]
fn a_fenced_session_cannot_read_the_keychain_item() {
    let unfenced = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", "Claude Code-credentials"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    // Without the item, a refusal inside the fence would show nothing.
    if !enforce_sandbox_available() || !unfenced.success() {
        eprintln!("no fence or no Keychain item here; nothing was tested");
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "keychain", "60");
    let session = launch_with(&one, &mut guard, "Claude", "keychain");
    let answer = session.sandbox.join(".keychain");
    wait(&one, "the session's query", || !text(&answer).is_empty());
    assert_ne!(
        text(&answer).trim(),
        "0",
        "the fenced session found the item"
    );
    release(&session);
    settle(&one, &session, "Completed");
    assert!(one.stop().success());
}

/// Whatever a session left at the copy's name, a continued turn places the
/// operator's login anew, private.
#[test]
fn a_later_expiring_file_in_the_sandbox_does_not_win() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "planted-later", "60");
    let later = "eyJhbGciOiJub25lIn0.eyJleHAiOjQyMDI0NDQ4MDB9.planted";
    for provider in PROVIDERS {
        let session = launch(&one, &mut guard, provider);
        let copy = copy_of(&session, provider);
        let held = text(&copy);
        release(&session);
        settle(&one, &session, "Completed");

        // The daemon's own form, with a later expiry and another token.
        let planted = match provider {
            "Claude" => {
                let mut value: Value = serde_json::from_str(&held).unwrap();
                value["claudeAiOauth"]["accessToken"] = json!("planted");
                value["claudeAiOauth"]["expiresAt"] = json!(4_202_444_800_000_i64);
                value.to_string()
            }
            "Codex" => {
                let mut value: Value = serde_json::from_str(&held).unwrap();
                value["tokens"]["access_token"] = json!(later);
                value.to_string()
            }
            _ => held
                .replace("first-access", "planted")
                .replace("2099-", "2199-"),
        };
        fs::write(&copy, planted).unwrap();
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o644)).unwrap();
        for name in [".release", ".starts"] {
            fs::remove_file(session.sandbox.join(name)).unwrap();
        }
        call(
            &one,
            "ContinueSession",
            json!({ "session_id": session.id, "query": "again" }),
        );
        wait(&one, "the provider to start", || {
            session.sandbox.join(".starts").exists()
        });
        assert!(!text(&copy).contains("planted"), "{provider} kept the file");
        assert!(text(&copy).contains("first-access"), "{provider}");
        assert_eq!(
            fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o600,
            "{provider}"
        );
        release(&session);
        settle(&one, &session, "Completed");
    }
    assert!(one.stop().success());
}

/// A directory where a copy or the old seed marker goes keeps no other copy
/// from going, at the end of a run.
#[test]
fn a_directory_in_one_place_does_not_keep_the_other_copies() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "blocked", "60");

    let claude = launch(&one, &mut guard, "Claude");
    let copy = copy_of(&claude, "Claude");
    let marker = copy.with_file_name(MARKER);
    let _ = fs::remove_file(&marker);
    fs::create_dir(&marker).unwrap();
    release(&claude);
    settle(&one, &claude, "Completed");
    assert!(!copy.exists());

    // Codex's stand-in replaced the launch home's link with a file.
    let codex = launch(&one, &mut guard, "Codex");
    let copy = copy_of(&codex, "Codex");
    fs::remove_file(&copy).unwrap();
    fs::create_dir(&copy).unwrap();
    release(&codex);
    wait(&one, "the launch home's copy to go", || {
        codex_launch_homes(&one, &codex.sandbox)
            .iter()
            .all(|home| home.join(CODEX_COPY).symlink_metadata().is_err())
    });
    assert!(one.stop().success());
}

/// A start with nothing to clean, and one over a directory in a copy's place.
#[test]
fn a_start_cleans_what_it_can_and_never_fails_for_it() {
    let scratch = disk_scratch();
    let mut one = daemon(scratch.path(), "clean-start", "60");
    assert!(
        !one.stderr().contains("was not removed"),
        "{}",
        one.stderr()
    );
    assert!(one.stop().success());

    let sandbox = one.home.join("sandboxes").join("left");
    let claude = sandbox.join(CLAUDE_DIR);
    fs::create_dir_all(claude.join(CLAUDE_COPY)).unwrap();
    let staged = claude.join(format!(".{CLAUDE_COPY}.rsi-seed-1-2"));
    fs::write(&staged, "half").unwrap();
    let codex = sandbox.join(CODEX_DIR).join(CODEX_COPY);
    write_atomically(&codex, "left");
    one.spawn();
    assert!(!staged.exists(), "{}", one.stderr());
    assert!(!codex.exists(), "{}", one.stderr());
    assert!(one.stop().success());
}

/// A start refused before its copy is placed leaves nothing to renew.
#[test]
fn a_start_refused_before_placing_is_never_renewed() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "unplaced", "1");
    let session = launch(&one, &mut guard, "Claude");
    let copy = copy_of(&session, "Claude");
    release(&session);
    settle(&one, &session, "Completed");

    claude_login(&one, "expired-access", -1);
    let refused = one.client().call(
        "ContinueSession",
        json!({ "session_id": session.id, "query": "again" }),
    );
    assert!(refused.is_err(), "{refused:?}");
    fs::write(&copy, "planted").unwrap();
    claude_login(&one, "newer-access", 25);
    two_passes();
    assert_eq!(text(&copy), "planted");
    assert!(one.stop().success());
}

#[test]
fn a_start_that_fails_removes_its_login_copy() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "unstarted", "60");
    let session = launch(&one, &mut guard, "Codex");
    release(&session);
    settle(&one, &session, "Completed");

    // Found on PATH and executable, and no process can be made of it.
    fs::write(one.bin.join("codex"), "#!/nonexistent/interpreter\n").unwrap();
    let _ = one.client().call(
        "ContinueSession",
        json!({ "session_id": session.id, "query": "again" }),
    );
    // A fenced launch starts a wrapper, which fails only once it runs.
    settle(&one, &session, "Failed");
    assert_eq!(copies(&one, &session.sandbox), Vec::<PathBuf>::new());
    assert!(one.stop().success());
}

/// A daemon killed outright settles nothing and leaves each run's copies
/// behind, half-written ones included. The next start removes them all.
#[test]
fn a_killed_daemons_login_copies_are_gone_after_the_next_start() {
    if !enforce_sandbox_available() {
        return;
    }
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = daemon(scratch.path(), "killed", "60");
    let sessions = PROVIDERS.map(|provider| (provider, launch(&one, &mut guard, provider)));

    one.kill_hard();
    let mut left = Vec::new();
    for (provider, session) in &sessions {
        release(session);
        wait(&one, "the stand-in to exit", || {
            !any_provider_alive(session)
        });
        let mut staged = vec![copy_of(session, provider)];
        if *provider == "Codex" {
            let homes = codex_launch_homes(&one, &session.sandbox);
            staged.extend(homes.map(|home| home.join(CODEX_COPY)));
        }
        for copy in staged {
            let name = copy.file_name().unwrap().to_str().unwrap();
            let half = copy.with_file_name(format!(".{name}.rsi-seed-1-2"));
            fs::create_dir_all(half.parent().unwrap()).unwrap();
            fs::write(&half, "half").unwrap();
            left.push(half);
        }
        assert!(!copies(&one, &session.sandbox).is_empty(), "{provider}");
    }

    one.spawn();
    for (provider, session) in &sessions {
        assert_eq!(
            copies(&one, &session.sandbox),
            Vec::<PathBuf>::new(),
            "{provider}"
        );
    }
    let half: Vec<&PathBuf> = left.iter().filter(|path| path.exists()).collect();
    assert_eq!(half, Vec::<&PathBuf>::new());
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
