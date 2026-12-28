//! #9681: End-to-end checks for running one Seed session from the command line
//! (`scripts/seed/run-session.sh` + `seed-rpc run-session`) against the stand-in
//! provider, in own-daemon and attach modes, including failed, timed-out and
//! interrupted sessions plus clean teardown.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use support::bundle::stage_bundle;
use support::{Instance, disk_scratch, repository, runs_scratch};
use uuid::Uuid;

const EXIT_COMPLETED: i32 = 0;
const EXIT_FAILED: i32 = 10;
const EXIT_INTERRUPTED: i32 = 11;
const EXIT_TIMEOUT: i32 = 12;

fn workspace_root() -> PathBuf {
    Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("workspace root is two levels above crates/seedd")
        .to_path_buf()
}

fn run_session_script() -> PathBuf {
    workspace_root().join("scripts/seed/run-session.sh")
}

fn make_runs_dir(scratch: &Path, name: &str) -> PathBuf {
    let dir = scratch.join(name);
    fs::create_dir_all(&dir).expect("create runs dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    dir.canonicalize().expect("canonical runs dir")
}

fn make_provider_script(scratch: &Path, name: &str, body: &str) -> PathBuf {
    let path = scratch.join(name);
    fs::write(&path, body).expect("write custom stand-in provider");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    support::staged::ready(&path);
    path.canonicalize().expect("canonical provider path")
}

fn base_command(runs_dir: Option<&Path>) -> Command {
    let script = run_session_script();
    assert!(
        script.is_file(),
        "run-session command missing at {}",
        script.display()
    );
    let mut cmd = Command::new(&script);
    cmd.env_remove("SEED_HOME")
        .env_remove("SEED_SOCKET")
        .env_remove("SEED_DAEMON_SOCKET_PATH")
        .env_remove("SEED_SANDBOX_BASE")
        .env_remove("SEED_SESSION_TOKEN")
        .env_remove("SEED_SESSION_ID")
        .env("LANG", "C.UTF-8");
    if let Some(dir) = runs_dir {
        cmd.env("SEED_RUN_TMPDIR", dir);
    }
    cmd
}

fn parse_single_json_object(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let trimmed = stdout.trim();
    let parsed: Value = serde_json::from_str(trimmed).unwrap_or_else(|err| {
        panic!(
            "stdout was not one JSON object ({err})\nstatus: {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        )
    });
    assert!(
        parsed.is_object(),
        "stdout JSON must be an object, got: {parsed}\nstderr:\n{stderr}"
    );
    parsed
}

fn assert_dir_empty(dir: &Path) {
    let entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read_dir {}: {err}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    assert!(
        entries.is_empty(),
        "expected no leftover temp root or socket in {}, found: {entries:?}",
        dir.display()
    );
}

#[cfg(target_os = "linux")]
fn assert_no_process_matching(needle: &Path) {
    let needle_str = needle.to_string_lossy();
    let self_pid = std::process::id();
    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return;
    };
    for entry in proc_entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let Ok(raw) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let cmdline = String::from_utf8_lossy(&raw).replace('\0', " ");
        assert!(
            !cmdline.contains(needle_str.as_ref()),
            "leftover process pid={pid} still references {}: {cmdline}",
            needle.display()
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn assert_no_process_matching(_needle: &Path) {}

// The host cache cleanup keeps a whole build directory when it does not know
// one of its top-level entries, so the plain programs go below Cargo's `tmp/`.
// Judge the directory this build returns: what older builds left beside it
// says nothing about this one.
#[test]
fn plain_programs_leave_only_cargo_entries_in_the_build_directory() {
    let programs = support::bundle::plain_programs(Path::new(env!("CARGO_BIN_EXE_seedd")));
    let tmp = env!("CARGO_TARGET_TMPDIR");
    assert!(
        programs.starts_with(tmp),
        "plain programs built outside {tmp}: {}",
        programs.display()
    );
}

#[test]
fn bundle_probe_rejects_a_test_seam_before_staging() {
    let scratch = disk_scratch();
    make_provider_script(
        scratch.path(),
        rsi_common::identity::CLI_BINARY,
        r#"#!/bin/sh
if [ -n "${CARGO_MANIFEST_DIR-}${NEXTEST-}${SEED_TEST_SEAM_BINARY-}" ]; then exit 2; fi
echo 'refusing to start: this binary was built with the test seam' >&2
exit 78
"#,
    );
    let mut build = Command::new("cargo");
    build.args(["build", "--all-targets"]);
    let err = support::bundle::verify_programs(scratch.path(), &build).unwrap_err();
    for detail in ["/seed ", "--all-targets", "test seam", "78"] {
        assert!(err.contains(detail), "missing {detail:?} in {err}");
    }
}

#[test]
fn standin_run_session_completes_prints_json_and_leaves_nothing_behind() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs = runs_scratch();
    let runs_dir = runs.path().to_path_buf();

    let out = base_command(Some(&runs_dir))
        .args([
            "--stand-in",
            "--bundle",
            bundle.to_str().expect("utf-8 bundle"),
            "--project-dir",
            repo.to_str().expect("utf-8 repo"),
            "--prompt",
            "Reply with just PONG.",
            "--provider",
            "Claude",
            "--model",
            "claude-opus-4-6",
            "--effort",
            "low",
            "--timeout",
            "45",
        ])
        .output()
        .expect("run scripts/seed/run-session.sh");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_COMPLETED),
        "expected exit 0\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    let sid = json["session_id"]
        .as_str()
        .expect("session_id string in JSON");
    Uuid::parse_str(sid).expect("session_id is a valid UUID");
    assert_eq!(json["status"], "Completed", "json: {json}");
    assert_eq!(json["reason"], "completed", "json: {json}");
    assert_eq!(json["timed_out"], false, "json: {json}");
    assert_eq!(
        json["last_reply"], "PONG from the stand-in provider",
        "json: {json}"
    );
    assert_eq!(json["provider"], "Claude", "json: {json}");

    // Own-daemon default leaves no temp root, socket, or daemon behind.
    assert_dir_empty(&runs_dir);
    assert_no_process_matching(&runs_dir);
    assert_no_process_matching(&bundle);

    // Asking to keep the root retains the directory while still stopping seedd and removing the socket.
    let kept = runs_scratch();
    let kept_runs = kept.path().to_path_buf();
    let kept_out = base_command(Some(&kept_runs))
        .args([
            "--stand-in",
            "--keep-root",
            "--bundle",
            bundle.to_str().expect("utf-8 bundle"),
            "--project-dir",
            repo.to_str().expect("utf-8 repo"),
            "--prompt",
            "Reply with just PONG.",
            "--provider",
            "Claude",
            "--timeout",
            "45",
        ])
        .output()
        .expect("run scripts/seed/run-session.sh --keep-root");
    assert_eq!(
        kept_out.status.code(),
        Some(EXIT_COMPLETED),
        "keep-root failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&kept_out.stdout),
        String::from_utf8_lossy(&kept_out.stderr)
    );
    let kept_entries: Vec<PathBuf> = fs::read_dir(&kept_runs)
        .expect("read kept_runs")
        .map(|e| e.expect("entry").path())
        .collect();
    assert_eq!(
        kept_entries.len(),
        1,
        "expected exactly one kept root under {}",
        kept_runs.display()
    );
    assert!(
        !kept_entries[0].join("home/daemon.sock").exists(),
        "socket must be removed even when --keep-root is passed"
    );
    assert_no_process_matching(&kept_runs);
}

#[test]
fn standin_run_session_reports_usage_and_null_for_unreported_counters() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let provider = make_provider_script(
        scratch.path(),
        "usage-claude",
        r#"#!/bin/sh
case "$1" in
    auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in)"; exit 0 ;;
esac
id=11111111-2222-4333-8444-555555555555
printf '{"type":"system","subtype":"init","session_id":"%s","model":"stand-in"}\n' "$id"
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}'
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":3,"total_cost_usd":0.125,"usage":{"input_tokens":41,"output_tokens":9},"result":"done","session_id":"%s"}\n' "$id"
"#,
    );
    let out = base_command(Some(scratch.path()))
        .args(["--stand-in", "--stand-in-provider"])
        .arg(provider)
        .arg("--bundle")
        .arg(bundle)
        .arg("--project-dir")
        .arg(repo)
        .args(["--prompt", "Report usage.", "--timeout", "45"])
        .output()
        .expect("run usage stand-in");
    let result = parse_single_json_object(&out);
    assert_eq!(out.status.code(), Some(EXIT_COMPLETED), "{result}");
    assert_eq!(result["num_turns"], 3);
    assert_eq!(result["input_tokens"], 41);
    assert_eq!(result["output_tokens"], 9);
    assert_eq!(result.get("cache_creation_tokens"), Some(&Value::Null));
    assert_eq!(result.get("cache_read_tokens"), Some(&Value::Null));
    assert_eq!(result["cost_usd"], 0.125);
    assert!(result["wall_time_ms"].as_u64().is_some_and(|ms| ms > 0));
}

#[test]
fn standin_run_session_failed_exits_with_failed_code_and_named_reason() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs = runs_scratch();
    let runs_dir = runs.path().to_path_buf();
    let fail_provider = make_provider_script(
        scratch.path(),
        "fail-claude",
        r#"#!/bin/sh
case "$1" in
    auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in-fail)"; exit 0 ;;
esac
id=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || echo "11111111-2222-4333-8444-555555555555")
printf '{"type":"system","subtype":"init","session_id":"%s","model":"stand-in","claude_code_version":"0.0.0-stand-in"}\n' "$id"
printf '{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":1,"total_cost_usd":0,"usage":{"input_tokens":0,"cache_read_input_tokens":0},"result":"synthetic provider failure","session_id":"%s"}\n' "$id"
exit 1
"#,
    );

    let out = base_command(Some(&runs_dir))
        .args([
            "--stand-in",
            "--stand-in-provider",
            fail_provider.to_str().expect("utf-8 fail provider"),
            "--bundle",
            bundle.to_str().expect("utf-8 bundle"),
            "--project-dir",
            repo.to_str().expect("utf-8 repo"),
            "--prompt",
            "trigger failure",
            "--provider",
            "Claude",
            "--timeout",
            "45",
        ])
        .output()
        .expect("run failing stand-in session");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_FAILED),
        "expected failed exit code {EXIT_FAILED}\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    Uuid::parse_str(json["session_id"].as_str().expect("session_id")).expect("valid uuid");
    assert_eq!(json["status"], "Failed", "json: {json}");
    assert_eq!(json["input_tokens"], 0);
    assert_eq!(json.get("output_tokens"), Some(&Value::Null));
    assert_eq!(json["cache_read_tokens"], 0);
    assert_eq!(json.get("cache_creation_tokens"), Some(&Value::Null));
    assert_eq!(json["timed_out"], false, "json: {json}");
    let reason = json["reason"].as_str().expect("named reason string");
    assert!(
        !reason.trim().is_empty() && reason != "completed" && reason != "time_limit_exceeded",
        "unexpected failure reason: {reason:?}"
    );

    assert_dir_empty(&runs_dir);
    assert_no_process_matching(&runs_dir);
    assert_no_process_matching(&bundle);
}

#[test]
fn standin_run_session_timeout_exits_with_timeout_code_and_named_reason() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs = runs_scratch();
    let runs_dir = runs.path().to_path_buf();
    let slow_provider = make_provider_script(
        scratch.path(),
        "slow-claude",
        r#"#!/bin/sh
case "$1" in
    auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in-slow)"; exit 0 ;;
esac
id=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || echo "22222222-3333-4444-8555-666666666666")
printf '{"type":"system","subtype":"init","session_id":"%s","model":"stand-in","claude_code_version":"0.0.0-stand-in"}\n' "$id"
sleep 120
"#,
    );

    let out = base_command(Some(&runs_dir))
        .args([
            "--stand-in",
            "--stand-in-provider",
            slow_provider.to_str().expect("utf-8 slow provider"),
            "--bundle",
            bundle.to_str().expect("utf-8 bundle"),
            "--project-dir",
            repo.to_str().expect("utf-8 repo"),
            "--prompt",
            "slow turn",
            "--provider",
            "Claude",
            "--timeout",
            "2",
        ])
        .output()
        .expect("run timed-out stand-in session");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_TIMEOUT),
        "expected timeout exit code {EXIT_TIMEOUT}\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    Uuid::parse_str(json["session_id"].as_str().expect("session_id")).expect("valid uuid");
    assert_eq!(json["timed_out"], true, "json: {json}");
    assert_eq!(json["reason"], "time_limit_exceeded", "json: {json}");

    assert_dir_empty(&runs_dir);
    assert_no_process_matching(&runs_dir);
    assert_no_process_matching(&bundle);
}

#[test]
fn attach_mode_runs_session_leaves_daemon_running_and_handles_interrupt() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let mut inst = Instance::start(scratch.path(), "attach");
    let key_path = inst.home.join(rsi_common::identity::OPERATOR_KEY_FILENAME);
    let key_bytes = fs::read(&key_path).expect("read operator key");
    let key_hex = hex::encode(&key_bytes);

    let prompt_file = scratch.path().join("prompt.txt");
    fs::write(&prompt_file, "Prompt loaded from file.\n").expect("write prompt file");

    // 1) Attach mode with prompt file and operator key via stdin -> completes, daemon stays alive.
    let key_file = fs::File::open(&key_path).expect("open key for stdin");
    let out = base_command(None)
        .args([
            "--attach",
            "--socket",
            inst.socket.to_str().expect("utf-8 socket"),
            "--bundle",
            bundle.to_str().expect("utf-8 bundle"),
            "--project-dir",
            repo.to_str().expect("utf-8 repo"),
            "--prompt-file",
            prompt_file.to_str().expect("utf-8 prompt file"),
            "--provider",
            "Claude",
            "--timeout",
            "45",
        ])
        .stdin(Stdio::from(key_file))
        .output()
        .expect("run attach mode");

    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_COMPLETED),
        "attach completion failed\nstdout:\n{stdout_text}\nstderr:\n{stderr_text}"
    );
    assert!(
        !stdout_text.contains(&key_hex) && !stderr_text.contains(&key_hex),
        "operator key leaked into output"
    );
    let json = parse_single_json_object(&out);
    assert_eq!(json["num_turns"], 2, "json: {json}");
    assert_eq!(json["cost_usd"], 0.0125);
    assert_eq!(json.get("input_tokens"), Some(&Value::Null));
    assert_eq!(json.get("output_tokens"), Some(&Value::Null));
    assert!(json["wall_time_ms"].as_u64().is_some_and(|ms| ms > 0));
    let first_sid = json["session_id"].as_str().expect("session_id").to_string();
    Uuid::parse_str(&first_sid).expect("valid uuid");
    assert_eq!(json["status"], "Completed", "json: {json}");
    assert_eq!(json["reason"], "completed", "json: {json}");
    assert_eq!(json["timed_out"], false, "json: {json}");
    assert!(
        json["last_reply"]
            .as_str()
            .is_some_and(|reply| reply.contains("Prompt loaded from file.")),
        "unexpected last_reply: {json}"
    );
    // Attached daemon must still be running and answering RPCs.
    let health = inst
        .client()
        .call("GetHealthStatus", Value::Null)
        .expect("attached daemon still answers GetHealthStatus");
    assert!(health.get("daemon_pid").is_some(), "health: {health}");

    // 2) Attach mode with external InterruptSession -> exits 11 with named reason, daemon stays alive.
    let key_file_2 = fs::File::open(&key_path).expect("open key for stdin #2");
    let mut child = base_command(None)
        .args([
            "--attach",
            "--socket",
            inst.socket.to_str().expect("utf-8 socket"),
            "--bundle",
            bundle.to_str().expect("utf-8 bundle"),
            "--project-dir",
            repo.to_str().expect("utf-8 repo"),
            "--prompt",
            "FAKE_CLAUDE_HOLD interrupt test",
            "--provider",
            "Claude",
            "--timeout",
            "45",
        ])
        .stdin(Stdio::from(key_file_2))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn attach interrupt child");

    // Wait for the second session to become Running, then interrupt it.
    let deadline = Instant::now() + Duration::from_secs(20);
    let interrupted_sid = loop {
        support::check_launcher(&mut child);
        assert!(
            Instant::now() < deadline,
            "timed out waiting for held attach session to start"
        );
        let sessions = inst
            .client()
            .call("ListSessions", Value::Null)
            .expect("ListSessions");
        if let Some(id) = sessions.as_array().and_then(|list| {
            list.iter().find_map(|item| {
                let id = item["id"].as_str()?;
                let status = item["status"].as_str()?;
                (id != first_sid && status == "Running").then(|| id.to_string())
            })
        }) {
            break id;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = inst
        .client()
        .call("InterruptSession", json!({ "session_id": interrupted_sid }))
        .expect("InterruptSession");

    let int_out = child.wait_with_output().expect("wait attach interrupt");
    let int_stderr = String::from_utf8_lossy(&int_out.stderr);
    assert_eq!(
        int_out.status.code(),
        Some(EXIT_INTERRUPTED),
        "expected interrupted exit code {EXIT_INTERRUPTED}\nstdout:\n{}\nstderr:\n{int_stderr}",
        String::from_utf8_lossy(&int_out.stdout)
    );
    let int_json = parse_single_json_object(&int_out);
    assert_eq!(int_json["session_id"], interrupted_sid, "json: {int_json}");
    assert_eq!(int_json["status"], "Interrupted", "json: {int_json}");
    assert_eq!(
        int_json["reason"], "operator_interrupted",
        "json: {int_json}"
    );
    assert_eq!(int_json["timed_out"], false, "json: {int_json}");

    // Attached daemon must still be running after the interrupted session.
    let _ = inst
        .client()
        .call("GetHealthStatus", Value::Null)
        .expect("attached daemon still alive after interrupt");
    inst.stop();
}

// A killed script cannot stop its daemon, so the daemon has to notice. These
// look processes up with `ps`, which Linux and macOS both have.

/// Every process as `(pid, command line)`.
fn processes() -> Vec<(i32, String)> {
    let out = Command::new("ps")
        .args(["-A", "-ww", "-o", "pid=,args="])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, args) = line.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, args.trim_start().to_string()))
        })
        .collect()
}

fn pids(matches: impl Fn(&str) -> bool) -> Vec<i32> {
    processes()
        .into_iter()
        .filter_map(|(pid, args)| matches(&args).then_some(pid))
        .collect()
}

fn signal(targets: &[i32], sig: Signal) {
    for &pid in targets {
        // Gone already is fine.
        let _ = kill(Pid::from_raw(pid), sig);
    }
}

fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "{what} (waited {limit:?})");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// An own-daemon run, started as a caller starts it, whose provider waits.
struct HeldRun {
    scratch: tempfile::TempDir,
    runs_dir: PathBuf,
    bundle: PathBuf,
    /// The provider's `sleep`, a command line no other run has.
    sleep: String,
    script: Child,
}

impl HeldRun {
    fn start(timeout_secs: &str, config: Option<&str>) -> Self {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let sleep = format!(
            "sleep {}{}",
            std::process::id(),
            700 + RUNS.fetch_add(1, Ordering::Relaxed)
        );
        let scratch = disk_scratch();
        let bundle = stage_bundle(scratch.path());
        let repo = repository(&scratch.path().join("repo"));
        let runs_dir = make_runs_dir(scratch.path(), "runs-held");
        let provider = make_provider_script(
            scratch.path(),
            "held-claude",
            &format!(
                r#"#!/bin/sh
case "$1" in
    auth) echo '{{"loggedIn":true,"authMethod":"stand-in"}}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in-held)"; exit 0 ;;
esac
printf '{{"type":"system","subtype":"init","session_id":"33333333-4444-4555-8666-777777777777","model":"stand-in","claude_code_version":"0.0.0-stand-in"}}\n'
{sleep}
"#
            ),
        );
        // Files, not pipes: a process that outlives the script would hold a
        // pipe open and hang the test instead of failing it.
        let log = |name: &str| fs::File::create(scratch.path().join(name)).expect("output file");
        let mut command = base_command(Some(&runs_dir));
        command
            .args(["--stand-in", "--stand-in-provider"])
            .arg(provider)
            .arg("--bundle")
            .arg(&bundle)
            .arg("--project-dir")
            .arg(repo)
            .args(["--prompt", "wait", "--provider", "Claude"])
            .args(["--timeout", timeout_secs])
            .stdin(Stdio::null())
            .stdout(log("script.out"))
            .stderr(log("script.err"));
        if let Some(config) = config {
            let path = scratch.path().join("run.json");
            fs::write(&path, config).expect("write config");
            command.arg("--config").arg(path);
        }
        let script = command.spawn().expect("spawn run-session.sh");
        let mut run = Self {
            scratch,
            runs_dir,
            bundle,
            sleep,
            script,
        };
        wait_until("the provider never started", support::DAEMON_WAIT, || {
            if let Some(status) = run.script.try_wait().expect("poll script") {
                let stderr = fs::read_to_string(run.scratch.path().join("script.err"));
                panic!("run-session.sh ended early ({status}):\n{stderr:?}");
            }
            !pids(|args| args == run.sleep).is_empty()
        });
        run
    }

    fn daemon(&self) -> Vec<i32> {
        let seedd = format!("{}/seedd ", self.bundle.display());
        pids(|args| args.starts_with(&seedd))
    }

    fn driver(&self) -> Vec<i32> {
        let driver = format!("{}/seed-rpc run-session ", self.bundle.display());
        pids(|args| args.starts_with(&driver))
    }

    /// The provider and its `sleep`.
    fn provider(&self) -> Vec<i32> {
        let runs = self.runs_dir.to_string_lossy();
        pids(|args| {
            args == self.sleep || (args.contains("/tools/claude ") && args.contains(runs.as_ref()))
        })
    }

    /// Every shell of the script: the one the caller started and, with the
    /// stand-in, the one inside its sandbox.
    fn scripts(&self) -> Vec<i32> {
        let bundle = self.bundle.to_string_lossy();
        pids(|args| {
            args.starts_with("/bin/bash -p ")
                && args.contains("run-session.sh ")
                && args.contains(bundle.as_ref())
        })
    }

    fn root(&self) -> PathBuf {
        fs::read_dir(&self.runs_dir)
            .expect("read runs dir")
            .map(|entry| entry.expect("dir entry").path())
            .next()
            .expect("the run's temporary root")
    }

    /// The daemon and the provider are gone within `bound`, the daemon says why
    /// and the home says the session was interrupted.
    fn assert_daemon_ends_the_run(&self, bound: Duration, why: &str) {
        let deadline = Instant::now() + bound;
        loop {
            let daemon = self.daemon();
            let provider = self.provider();
            if daemon.is_empty() && provider.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "after {bound:?}: seedd={daemon:?} provider={provider:?} still running"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let root = self.root();
        let log = fs::read_to_string(root.join("logs/seedd.log")).expect("daemon log");
        let db = rusqlite::Connection::open(root.join("home/seed.db")).expect("open seed.db");
        let status: String = db
            .query_row("SELECT status FROM sessions", [], |row| row.get(0))
            .expect("the run's one session");
        assert_eq!(status, "Interrupted", "daemon log:\n{log}");
        assert!(log.contains(why), "daemon log lacks {why:?}:\n{log}");
        assert!(log.contains("socket removed"), "daemon log:\n{log}");
    }
}

impl Drop for HeldRun {
    fn drop(&mut self) {
        let scratch = self.scratch.path().to_string_lossy().into_owned();
        let left = pids(|args| args.contains(&scratch) || args == self.sleep);
        signal(&left, Signal::SIGKILL);
        let _ = self.script.wait();
    }
}

#[test]
fn killed_script_and_driver_leave_no_daemon_or_provider() {
    let mut run = HeldRun::start("600", None);
    let mut targets = run.scripts();
    let driver = run.driver();
    assert!(
        !targets.is_empty() && !driver.is_empty(),
        "{targets:?} {driver:?}"
    );
    targets.extend(driver);
    signal(&targets, Signal::SIGKILL);
    run.script.wait().expect("reap script");
    run.assert_daemon_ends_the_run(Duration::from_secs(30), "seedd stopping: owner gone");
}

// Only the caller's process dies: the driver and the stand-in's inner shell go
// on. None of them may keep the daemon's owner alive, and every process that
// names the run's root is gone within `owner_stop_secs`.
#[test]
fn killed_script_alone_ends_the_whole_run() {
    let mut run = HeldRun::start("600", Some(r#"{"owner_stop_secs": 15}"#));
    let root = run.root().to_string_lossy().into_owned();
    run.script.kill().expect("SIGKILL run-session.sh");
    run.script.wait().expect("reap script");
    wait_until(
        "processes of the run are left",
        Duration::from_secs(15),
        || pids(|args| args.contains(&root)).is_empty(),
    );
    run.assert_daemon_ends_the_run(Duration::from_secs(1), "seedd stopping: owner gone");
}

// The daemon dies and cannot end its provider. The script notices, and takes
// the whole sandbox with it when it ends.
#[test]
#[cfg(target_os = "linux")]
fn killed_daemon_leaves_no_provider_behind() {
    let mut run = HeldRun::start("600", None);
    let root = run.root().to_string_lossy().into_owned();
    signal(&run.daemon(), Signal::SIGKILL);
    wait_until(
        "run-session.sh did not end",
        Duration::from_secs(60),
        || run.script.try_wait().expect("poll script").is_some(),
    );
    let left = pids(|args| args.contains(&root) || args == run.sleep);
    assert!(left.is_empty(), "still running after the script: {left:?}");
    assert_dir_empty(&run.runs_dir);
}

// The script is alive but its driver is stuck, so only the daemon can enforce
// the time limit: the run's 8 s plus the configured 5 s, then at most 5 s to exit.
#[test]
fn daemon_enforces_the_time_limit_when_the_driver_cannot() {
    let mut run = HeldRun::start("8", Some(r#"{"owner_stop_secs": 5}"#));
    signal(&run.driver(), Signal::SIGSTOP);
    run.assert_daemon_ends_the_run(
        Duration::from_secs(8 + 5 + 5),
        "seedd stopping: run time limit",
    );
    // The script then ends and cleans up as usual.
    signal(&run.driver(), Signal::SIGKILL);
    wait_until(
        "run-session.sh did not end",
        Duration::from_secs(30),
        || run.script.try_wait().expect("poll script").is_some(),
    );
    assert_dir_empty(&run.runs_dir);
}

// #1678: the macOS CLI finds its login only when USER is set, so the scrubbed
// real-mode environment has to keep the caller's value. Both checks stop before
// a provider launch, which would copy the operator's login into a sandbox.
#[cfg(target_os = "macos")]
mod macos_real_mode_login {
    use super::*;

    const CALLER_USER: &str = "seed-login-probe";
    const UNAVAILABLE: &str = "Claude login unavailable";

    fn login_tools(scratch: &Path) -> PathBuf {
        let tools = make_runs_dir(scratch, "login-tools");
        make_provider_script(
            &tools,
            "claude",
            &format!(
                r#"#!/bin/sh
logged_in=false
[ "${{USER-}}" = {CALLER_USER} ] && logged_in=true
case "$1" in
    auth) printf '{{"loggedIn":%s}}\n' "$logged_in" ;;
    --version) echo "0.0.0 (stand-in)" ;;
    *) exit 1 ;;
esac
"#
            ),
        );
        tools
    }

    // Real mode insists on the login HOME. Nothing else is inherited.
    fn real_mode(script: &str, tools: &Path, user: Option<&str>) -> Command {
        let mut cmd = Command::new(workspace_root().join("scripts/seed").join(script));
        cmd.env_clear()
            .env("HOME", std::env::var_os("HOME").expect("HOME"))
            .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
            .env("LANG", "C.UTF-8");
        if let Some(user) = user {
            cmd.env("USER", user);
        }
        cmd
    }

    #[test]
    fn try_it_preflight_keeps_the_callers_user() {
        let scratch = disk_scratch();
        let bundle = stage_bundle(scratch.path());
        let tools = login_tools(scratch.path());
        let preflight = |demo: &str, user: Option<&str>| {
            real_mode("try-it.sh", &tools, user)
                .env("SEED_DEMO_ROOT", make_runs_dir(scratch.path(), demo))
                .arg("--preflight")
                .arg(&bundle)
                .output()
                .expect("run try-it.sh --preflight")
        };

        let kept = preflight("demo-user", Some(CALLER_USER));
        assert!(
            kept.status.success(),
            "preflight with USER failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&kept.stdout),
            String::from_utf8_lossy(&kept.stderr)
        );

        // No value is made up for a caller that has none.
        let unset = preflight("demo-no-user", None);
        let stderr = String::from_utf8_lossy(&unset.stderr);
        assert!(
            !unset.status.success() && stderr.contains(UNAVAILABLE),
            "preflight without USER: {:?}\nstderr:\n{stderr}",
            unset.status
        );
    }

    #[test]
    fn run_session_probe_keeps_the_callers_user() {
        let scratch = disk_scratch();
        let bundle = stage_bundle(scratch.path());
        let tools = login_tools(scratch.path());
        let project = make_runs_dir(scratch.path(), "no-git-project");
        let runs_dir = make_runs_dir(scratch.path(), "login-runs");
        let run = |user: Option<&str>| {
            let out = real_mode("run-session.sh", &tools, user)
                .env("SEED_RUN_TMPDIR", &runs_dir)
                .arg("--bundle")
                .arg(&bundle)
                .arg("--project-dir")
                .arg(&project)
                .args(["--prompt", "PONG", "--provider", "Claude"])
                .args(["--timeout", "45"])
                .output()
                .expect("run run-session.sh");
            String::from_utf8_lossy(&out.stderr).into_owned()
        };

        // Past the probe, the daemon refuses a project without a Git tree.
        let kept = run(Some(CALLER_USER));
        assert!(
            !kept.contains(UNAVAILABLE) && kept.contains("CreateProject refused"),
            "run-session with USER did not pass the login probe\nstderr:\n{kept}"
        );

        let unset = run(None);
        assert!(
            unset.contains(UNAVAILABLE),
            "run-session without USER\nstderr:\n{unset}"
        );
        assert_dir_empty(&runs_dir);
    }
}
