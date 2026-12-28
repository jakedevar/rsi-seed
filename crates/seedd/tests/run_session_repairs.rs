//! #9681 repair round (T2): focused fail-first integration checks reproducing
//! each repaired follow-up from the review of 9e394fe8f3:
//! - F1: an unrelated second Seed daemon's worker unit appearing during a run
//! - F2: a daemon paused (SIGSTOP) across the time limit in attach mode, and
//!       SIGTERM to an attached client
//! - F4: a config file naming another provider (`Codex`) and an unknown provider (`Nope`)
//! - F5: SIGTERM sent only to `run-session.sh`'s own PID
//! - F6: a failing `smoke-session.sh` printing nothing
//! - F7: `smoke-session.sh` refusing an incomplete bundle that `try-it.sh` refuses
//! - F9: stale socket and operator key after an interrupted run with `--home`
//! - F11a: stand-in mode masking `agy` from data
//! - F11b: `try-it.sh` started through a symbolic link

mod support;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use support::bundle::{stage_bundle, stage_bundle_with};
use support::staged::StagedCommand;
use support::{Instance, disk_scratch, repository};
use uuid::Uuid;

const EXIT_COMPLETED: i32 = 0;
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

fn smoke_session_script() -> PathBuf {
    workspace_root().join("scripts/seed/smoke-session.sh")
}

fn make_private_dir(scratch: &Path, name: &str) -> PathBuf {
    let dir = scratch.join(name);
    fs::create_dir_all(&dir).expect("create private dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    dir.canonicalize().expect("canonical private dir")
}

fn make_exec_script(scratch: &Path, name: &str, body: &str) -> PathBuf {
    let path = scratch.join(name);
    fs::write(&path, body).expect("write script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    support::staged::ready(&path);
    path.canonicalize().expect("canonical script")
}

fn clean_run_cmd(script: &Path, runs_dir: Option<&Path>) -> Command {
    let mut cmd = Command::new(script);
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
    let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!(
            "stdout was not one JSON object ({err})\nstatus: {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        )
    });
    assert!(parsed.is_object(), "expected JSON object: {parsed}");
    parsed
}

fn assert_dir_empty(dir: &Path) {
    let entries: Vec<_> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").path())
        .collect();
    assert!(
        entries.is_empty(),
        "expected empty dir {}, found: {entries:?}",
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

/// F1: When an unrelated second Seed daemon starts a worker unit during a real-mode
/// run, our completed run must still exit 0 and print its JSON result.
#[cfg(target_os = "linux")]
#[test]
fn f1_unrelated_worker_unit_does_not_fail_completed_run() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs_dir = make_private_dir(scratch.path(), "f1-runs");
    let tools_dir = make_private_dir(scratch.path(), "f1-tools");
    let scripts_dir = make_private_dir(scratch.path(), "f1-scripts");
    let state_dir = make_private_dir(scratch.path(), "f1-state");

    // Copy run-session.sh and seed-env.sh outside $HOME so bwrap's tmpfs on $HOME doesn't hide them.
    for name in ["run-session.sh", "seed-env.sh"] {
        let dst = scripts_dir.join(name);
        fs::copy(workspace_root().join("scripts/seed").join(name), &dst).expect("copy script");
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        support::staged::ready(&dst);
    }

    // Generate the stand-in tools & slice fixture via seed-env.sh.
    let tools_gen = Command::new("/bin/bash")
        .args([
            "-euo",
            "pipefail",
            "-c",
            "source \"$1\" && seed_write_standin_tools Linux \"$2\"",
            "_",
            scripts_dir.join("seed-env.sh").to_str().unwrap(),
            tools_dir.to_str().unwrap(),
        ])
        .output()
        .expect("generate stand-in tools");
    assert!(
        tools_gen.status.success(),
        "seed_write_standin_tools failed: {}",
        String::from_utf8_lossy(&tools_gen.stderr)
    );

    // Replace systemctl with a stub whose 1st list-units is empty and 2nd list-units
    // reports an unrelated second daemon's worker scope.
    let counter_file = state_dir.join("list_calls");
    let stub_systemctl = make_exec_script(
        scratch.path(),
        "f1-systemctl",
        &format!(
            r#"#!/bin/sh
case " $* " in
    *" list-units "*)
        n=$(cat "{counter}" 2>/dev/null || echo 0)
        n=$((n + 1))
        echo "$n" > "{counter}"
        if [ "$n" -ge 2 ]; then
            echo "seed-worker-unrelated-other-daemon.scope loaded active running unrelated"
        fi
        exit 0
        ;;
esac
exit 0
"#,
            counter = counter_file.display()
        ),
    );

    let uid = nix::unistd::getuid().as_raw();
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .expect("lookup passwd")
        .expect("passwd entry");
    let account = user.dir;
    let manager = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service");
    let runtime = format!("/run/user/{uid}");

    // Run real-mode `run-session.sh` inside bwrap with our stubbed systemctl + stand-in claude.
    let inner_cmd = format!(
        "mkdir -p \"$HOME/.claude\" && : >\"$HOME/.claude.json\" && exec \"{script}\" --bundle \"{bundle}\" --project-dir \"{repo}\" --prompt \"Reply with just PONG.\" --provider Claude --timeout 45",
        script = scripts_dir.join("run-session.sh").display(),
        bundle = bundle.display(),
        repo = repo.display(),
    );
    let out = Command::new("bwrap")
        .args([
            "--dev-bind",
            "/",
            "/",
            "--die-with-parent",
            "--unshare-net",
            "--unshare-pid",
            "--proc",
            "/proc",
            "--tmpfs",
            account.to_str().unwrap(),
            "--tmpfs",
            &runtime,
            "--tmpfs",
            "/tmp",
            "--ro-bind",
            stub_systemctl.to_str().unwrap(),
            "/usr/bin/systemctl",
            "--ro-bind",
            tools_dir.join("systemd-run").to_str().unwrap(),
            "/usr/bin/systemd-run",
            "--ro-bind",
            tools_dir.join("view").to_str().unwrap(),
            &manager,
            "/usr/bin/env",
            "-i",
            &format!("HOME={}", account.display()),
            &format!("PATH={}:/usr/bin:/bin", tools_dir.display()),
            &format!("SEED_RUN_TMPDIR={}", runs_dir.display()),
            "LANG=C.UTF-8",
            "/bin/bash",
            "-euo",
            "pipefail",
            "-c",
            &inner_cmd,
        ])
        .output()
        .expect("run F1 real-mode bwrap scenario");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_COMPLETED),
        "F1: unrelated worker unit must not fail a completed run\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    assert_eq!(json["status"], "Completed", "json: {json}");
    assert_eq!(
        json["last_reply"], "PONG from the stand-in provider",
        "json: {json}"
    );
    assert_dir_empty(&runs_dir);
}

/// F2a: A daemon paused (SIGSTOP) across the time limit in attach mode must
/// still exit 12, print JSON with session_id and reason="time_limit_exceeded",
/// and interrupt the session once the daemon resumes.
#[cfg(target_os = "linux")]
#[test]
fn f2_paused_daemon_across_timeout_returns_12_json_and_interrupts() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let mut inst = Instance::start(scratch.path(), "f2-paused");
    let key_path = inst.home.join(rsi_common::identity::OPERATOR_KEY_FILENAME);

    let key_file = fs::File::open(&key_path).expect("open operator key");
    let mut child = clean_run_cmd(&run_session_script(), None)
        .args([
            "--attach",
            "--socket",
            inst.socket.to_str().unwrap(),
            "--bundle",
            bundle.to_str().unwrap(),
            "--project-dir",
            repo.to_str().unwrap(),
            "--prompt",
            "FAKE_CLAUDE_HOLD paused daemon across limit",
            "--provider",
            "Claude",
            "--timeout",
            "3",
        ])
        .stdin(Stdio::from(key_file))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn attach runner");

    // Wait for the session to be Running.
    let deadline = Instant::now() + Duration::from_secs(20);
    let sid = loop {
        support::check_launcher(&mut child);
        assert!(Instant::now() < deadline, "session never became Running");
        let sessions = inst
            .client()
            .call("ListSessions", Value::Null)
            .expect("ListSessions");
        if let Some(id) = sessions.as_array().and_then(|list| {
            list.iter().find_map(|item| {
                (item["status"].as_str() == Some("Running"))
                    .then(|| item["id"].as_str().map(str::to_string))
                    .flatten()
            })
        }) {
            break id;
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    // Pause the daemon across the 3s timeout, then resume it.
    let daemon_pid = Pid::from_raw(i32::try_from(inst.pid()).expect("pid"));
    kill(daemon_pid, Signal::SIGSTOP).expect("SIGSTOP daemon");
    std::thread::sleep(Duration::from_secs(4));
    kill(daemon_pid, Signal::SIGCONT).expect("SIGCONT daemon");

    let out = child.wait_with_output().expect("wait attach runner");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_TIMEOUT),
        "F2: expected exit 12 after paused daemon across timeout\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    assert_eq!(json["session_id"], sid, "json: {json}");
    assert_eq!(json["timed_out"], true, "json: {json}");
    assert_eq!(json["reason"], "time_limit_exceeded", "json: {json}");

    // The session on the daemon must have been interrupted, not left Running.
    let sess = inst
        .client()
        .call("GetSession", json!({ "session_id": sid }))
        .expect("GetSession after resume");
    assert_eq!(
        sess["status"], "Interrupted",
        "F2: provider was left running instead of interrupted: {sess}"
    );
    inst.stop();
}

/// F2b: Sending SIGTERM to an attached client interrupts the session on the
/// daemon, prints the JSON object with session_id, and exits 11.
#[cfg(target_os = "linux")]
#[test]
fn f2_sigterm_to_attached_client_interrupts_session_and_prints_json() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let mut inst = Instance::start(scratch.path(), "f2-sigterm");
    let key_path = inst.home.join(rsi_common::identity::OPERATOR_KEY_FILENAME);

    let key_file = fs::File::open(&key_path).expect("open operator key");
    let mut child = clean_run_cmd(&run_session_script(), None)
        .args([
            "--attach",
            "--socket",
            inst.socket.to_str().unwrap(),
            "--bundle",
            bundle.to_str().unwrap(),
            "--project-dir",
            repo.to_str().unwrap(),
            "--prompt",
            "FAKE_CLAUDE_HOLD sigterm attach client",
            "--provider",
            "Claude",
            "--timeout",
            "30",
        ])
        .stdin(Stdio::from(key_file))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn attach runner");

    let deadline = Instant::now() + Duration::from_secs(20);
    let sid = loop {
        support::check_launcher(&mut child);
        assert!(Instant::now() < deadline, "session never became Running");
        let sessions = inst
            .client()
            .call("ListSessions", Value::Null)
            .expect("ListSessions");
        if let Some(id) = sessions.as_array().and_then(|list| {
            list.iter().find_map(|item| {
                (item["status"].as_str() == Some("Running"))
                    .then(|| item["id"].as_str().map(str::to_string))
                    .flatten()
            })
        }) {
            break id;
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let started_term = Instant::now();
    kill(
        Pid::from_raw(i32::try_from(child.id()).expect("child pid")),
        Signal::SIGTERM,
    )
    .expect("SIGTERM attached client");

    let out = child.wait_with_output().expect("wait attached client");
    let elapsed = started_term.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        elapsed < Duration::from_secs(10),
        "SIGTERM took {elapsed:?} to stop attached client"
    );
    assert_eq!(
        out.status.code(),
        Some(EXIT_INTERRUPTED),
        "F2: expected exit 11 on SIGTERM to attached client\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    assert_eq!(json["session_id"], sid, "json: {json}");
    assert_eq!(json["status"], "Interrupted", "json: {json}");

    let sess = inst
        .client()
        .call("GetSession", json!({ "session_id": sid }))
        .expect("GetSession after SIGTERM");
    assert_eq!(
        sess["status"], "Interrupted",
        "session must be interrupted on daemon: {sess}"
    );
    inst.stop();
}

/// F4: A config file naming another provider (`Codex`) must be honoured (not
/// silently run on Claude), and an unknown provider (`Nope`) must be refused.
#[test]
fn f4_config_provider_is_honoured_and_unknown_provider_is_refused() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs_dir = make_private_dir(scratch.path(), "f4-runs");

    // 1) Unknown provider in config must be refused by name (non-zero exit).
    let cfg_nope = scratch.path().join("cfg-nope.json");
    fs::write(
        &cfg_nope,
        serde_json::to_string(&json!({
            "project_dir": repo,
            "prompt": "hello",
            "provider": "Nope"
        }))
        .unwrap(),
    )
    .unwrap();
    let out_nope = clean_run_cmd(&run_session_script(), Some(&runs_dir))
        .args([
            "--stand-in",
            "--bundle",
            bundle.to_str().unwrap(),
            "--config",
            cfg_nope.to_str().unwrap(),
        ])
        .output()
        .expect("run with unknown config provider");
    assert!(
        !out_nope.status.success(),
        "F4: unknown config provider `Nope` must be refused, got exit 0\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_nope.stdout),
        String::from_utf8_lossy(&out_nope.stderr)
    );
    let stderr_nope = String::from_utf8_lossy(&out_nope.stderr);
    assert!(
        stderr_nope.contains("Nope"),
        "F4: refusal must name unknown provider `Nope`, stderr:\n{stderr_nope}"
    );

    // 2) Valid non-default provider (`Codex`) in config must NOT silently run on Claude.
    let cfg_codex = scratch.path().join("cfg-codex.json");
    fs::write(
        &cfg_codex,
        serde_json::to_string(&json!({
            "project_dir": repo,
            "prompt": "hello",
            "provider": "Codex",
            "model": "some-codex-model"
        }))
        .unwrap(),
    )
    .unwrap();
    let out_codex = clean_run_cmd(&run_session_script(), Some(&runs_dir))
        .args([
            "--stand-in",
            "--bundle",
            bundle.to_str().unwrap(),
            "--config",
            cfg_codex.to_str().unwrap(),
        ])
        .output()
        .expect("run with Codex config provider");
    let stdout_codex = String::from_utf8_lossy(&out_codex.stdout);
    let stderr_codex = String::from_utf8_lossy(&out_codex.stderr);
    assert!(
        !out_codex.status.success() && !stdout_codex.contains("\"Claude\""),
        "F4: Codex config must not silently run on Claude\nstatus: {:?}\nstdout:\n{stdout_codex}\nstderr:\n{stderr_codex}",
        out_codex.status
    );
    assert!(
        stderr_codex.contains("Codex") || stderr_codex.contains("codex"),
        "F4: expected refusal naming Codex availability, stderr:\n{stderr_codex}"
    );
    assert_dir_empty(&runs_dir);
}

/// #9737: the macOS stand-in stage still refuses any provider CLI but its own
/// stand-in `claude` and the one the run stands in for, and refuses a provider
/// it has no offline stand-in for. The stage is entered directly, with the
/// layout the outer script hands it, so that a second CLI can be planted.
#[cfg(target_os = "macos")]
#[test]
fn standin_stage_still_refuses_a_real_provider_cli_on_its_path() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    for (case, provider, planted, refusal) in [
        (
            "a",
            "Codex",
            Some("agy"),
            "Refusing real provider CLI on stand-in PATH: agy",
        ),
        (
            "b",
            "Codex",
            Some("gemini"),
            "Refusing real provider CLI on stand-in PATH: gemini",
        ),
        (
            "c",
            "Claude",
            Some("codex"),
            "Refusing real provider CLI on stand-in PATH: codex",
        ),
        (
            "d",
            "Harness",
            None,
            "No offline stand-in on macOS for provider Harness",
        ),
    ] {
        let root = make_private_dir(scratch.path(), case);
        let tools = make_private_dir(&root, "tools");
        let ran = root.join("ran");
        let body = format!("#!/bin/sh\n: >'{}'\n", ran.display());
        make_exec_script(&tools, "claude", &body);
        if let Some(name) = planted {
            make_exec_script(&tools, name, &body);
        }
        let out = Command::new(run_session_script())
            .args([
                "--stand-in",
                "--provider",
                provider,
                "--bundle",
                bundle.to_str().expect("utf-8 bundle"),
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", root.join("user"))
            .env("SEED_RUN_INNER", "1")
            .env("SEED_RUN_ROOT", &root)
            .env("SEED_RUN_TOOLS", &tools)
            .env("SEED_RUN_HOME", root.join("home"))
            .output()
            .expect("run the stand-in stage");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{provider}: {stderr}");
        assert!(stderr.contains(refusal), "{provider}: {stderr}");
        assert!(
            !ran.exists() && !root.join("home").exists(),
            "{provider}: the refusal must come before any CLI or daemon runs"
        );
    }
}

/// F5: Sending SIGTERM only to `run-session.sh`'s own PID must stop promptly
/// (not wait out the session timeout) and leave no temp root or daemon behind.
#[cfg(target_os = "linux")]
#[test]
fn f5_sigterm_to_run_session_pid_stops_promptly_and_cleans_up() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs_dir = make_private_dir(scratch.path(), "f5-runs");
    let slow_provider = make_exec_script(
        scratch.path(),
        "f5-slow-claude",
        r#"#!/bin/sh
case "$1" in
    auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in-slow)"; exit 0 ;;
esac
id=$(cat /proc/sys/kernel/random/uuid)
printf '{"type":"system","subtype":"init","session_id":"%s","model":"stand-in","claude_code_version":"0.0.0-stand-in"}\n' "$id"
sleep 120
"#,
    );

    let mut child = clean_run_cmd(&run_session_script(), Some(&runs_dir))
        .args([
            "--stand-in",
            "--stand-in-provider",
            slow_provider.to_str().unwrap(),
            "--bundle",
            bundle.to_str().unwrap(),
            "--project-dir",
            repo.to_str().unwrap(),
            "--prompt",
            "slow turn for sigterm",
            "--provider",
            "Claude",
            "--timeout",
            "25",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn slow run-session.sh");

    // Wait until seedd has started inside runs_dir (a temp root with seedd.log appears).
    let wait_start = Instant::now();
    loop {
        support::check_launcher(&mut child);
        assert!(
            wait_start.elapsed() < Duration::from_secs(15),
            "run-session.sh never created its run root"
        );
        let ready = fs::read_dir(&runs_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| entry.path().join("home/daemon.sock").exists());
        if ready {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Give LaunchSession a brief moment to enter the slow provider turn.
    std::thread::sleep(Duration::from_millis(800));

    let term_sent = Instant::now();
    kill(
        Pid::from_raw(i32::try_from(child.id()).expect("pid")),
        Signal::SIGTERM,
    )
    .expect("send SIGTERM to run-session.sh pid");

    let status = child.wait().expect("wait run-session.sh");
    let elapsed = term_sent.elapsed();
    assert!(
        !status.success(),
        "SIGTERM run must not exit 0 (status={status:?})"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "F5: SIGTERM to script PID waited {elapsed:?} instead of stopping promptly"
    );
    assert_dir_empty(&runs_dir);
    assert_no_process_matching(&runs_dir);
    assert_no_process_matching(&bundle);
}

/// F6: A failing smoke check must print the runner's JSON result (never silence).
#[test]
fn f6_failing_smoke_session_prints_result_and_exits_nonzero() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let smoke_dir = make_private_dir(scratch.path(), "f6-smoke");

    // Copy smoke-session.sh and seed-env.sh alongside a stubbed failing run-session.sh.
    for name in ["smoke-session.sh", "seed-env.sh"] {
        let dst = smoke_dir.join(name);
        fs::copy(workspace_root().join("scripts/seed").join(name), &dst).expect("copy script");
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        support::staged::ready(&dst);
    }
    let stub_runner = smoke_dir.join("run-session.sh");
    fs::write(
        &stub_runner,
        "#!/bin/sh\necho '{\"session_id\":\"11111111-2222-4333-8444-555555555555\",\"status\":\"Failed\",\"reason\":\"synthetic_fail\",\"timed_out\":false,\"last_reply\":null}'\nexit 10\n",
    )
    .expect("write stub runner");
    fs::set_permissions(&stub_runner, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    support::staged::ready(&stub_runner);

    let out = clean_run_cmd(&smoke_dir.join("smoke-session.sh"), None)
        .arg(&bundle)
        .output_staged()
        .expect("run failing smoke-session.sh");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(10),
        "expected exit 10, stderr:\n{stderr}"
    );
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("synthetic_fail"),
        "F6: failing smoke check printed nothing useful\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

/// F7: `smoke-session.sh` must refuse an incomplete bundle that `try-it.sh` would refuse.
#[test]
fn f7_smoke_session_refuses_incomplete_bundle() {
    let scratch = disk_scratch();
    let incomplete = stage_bundle_with(scratch.path(), "bundle-incomplete", ["seedd", "seed-rpc"]);
    let runs_dir = make_private_dir(scratch.path(), "f7-runs");

    let out = clean_run_cmd(&smoke_session_script(), Some(&runs_dir))
        .arg(&incomplete)
        .output()
        .expect("run smoke-session.sh on incomplete bundle");

    assert!(
        !out.status.success(),
        "F7: smoke-session.sh must refuse a bundle missing seed/seed-agent-mcp/seed-turn-shim\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("seed") && stderr.contains("Expected a plain executable"),
        "F7: refusal should name missing executable, stderr:\n{stderr}"
    );
    assert_dir_empty(&runs_dir);
}

/// F9: After an interrupted run with `--home` leaves a stale socket and stale
/// operator key on disk, the very next run on `--home` must succeed without
/// reading the stale key (`operator_key_invalid`).
#[test]
fn f9_stale_socket_and_key_with_home_succeeds_on_next_run() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs_dir = make_private_dir(scratch.path(), "f9-runs");
    let home = make_private_dir(scratch.path(), "f9-home");

    // Plant a stale 0600 socket (bound and dropped) and stale 0600 32-byte key.
    let stale_sock = home.join(rsi_common::identity::SOCKET_FILENAME);
    let listener = UnixListener::bind(&stale_sock).expect("bind stale socket");
    fs::set_permissions(&stale_sock, fs::Permissions::from_mode(0o600)).expect("chmod stale sock");
    drop(listener);
    let stale_key = home.join(rsi_common::identity::OPERATOR_KEY_FILENAME);
    fs::write(&stale_key, [0x11u8; 32]).expect("write stale key");
    fs::set_permissions(&stale_key, fs::Permissions::from_mode(0o600)).expect("chmod stale key");

    let out = clean_run_cmd(&run_session_script(), Some(&runs_dir))
        .args([
            "--stand-in",
            "--bundle",
            bundle.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
            "--project-dir",
            repo.to_str().unwrap(),
            "--prompt",
            "Reply with just PONG.",
            "--provider",
            "Claude",
            "--timeout",
            "45",
        ])
        .output()
        .expect("run on --home with stale socket and key");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_COMPLETED),
        "F9: run on --home with stale socket/key must succeed on first try\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    Uuid::parse_str(json["session_id"].as_str().expect("session_id")).expect("valid uuid");
    assert_eq!(json["status"], "Completed", "json: {json}");
    assert_eq!(
        json["last_reply"], "PONG from the stand-in provider",
        "json: {json}"
    );
    assert!(
        !stale_sock.exists(),
        "socket must be removed after clean stop"
    );
    assert_dir_empty(&runs_dir);
}

/// F11a: Stand-in mode must mask `agy` (the real Antigravity CLI name) taken
/// from data (`seed-rpc run-session --describe-provider`), not a hardcoded list
/// omitting `agy`.
#[test]
fn f11a_standin_masks_agy_from_data() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let seed_rpc = bundle.join("seed-rpc");

    let out = Command::new(&seed_rpc)
        .args([
            "run-session",
            "--describe-provider",
            "--provider",
            "Antigravity",
        ])
        .output_staged()
        .expect("run seed-rpc run-session --describe-provider");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "F11a: --describe-provider failed\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    assert_eq!(json["provider"], "Antigravity", "json: {json}");
    assert_eq!(json["primary_cli"], "agy", "json: {json}");
    let mask_clis: Vec<&str> = json["mask_clis"]
        .as_array()
        .expect("mask_clis array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        mask_clis.contains(&"agy") && mask_clis.contains(&"claude") && mask_clis.contains(&"codex"),
        "F11a: mask_clis must contain agy, claude, codex; got {mask_clis:?}"
    );
}

/// F11b: Starting `try-it.sh` through a symbolic link must still find
/// `seed-env.sh` beside the real script and succeed in `--stand-in --preflight`.
#[test]
fn f11b_try_it_starts_through_symlink() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let real_scripts = make_private_dir(scratch.path(), "real-scripts");
    let link_dir = make_private_dir(scratch.path(), "link-dir");
    let demo_root = make_private_dir(scratch.path(), "demo-root");

    for name in ["try-it.sh", "seed-env.sh"] {
        let dst = real_scripts.join(name);
        fs::copy(workspace_root().join("scripts/seed").join(name), &dst).expect("copy script");
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        support::staged::ready(&dst);
    }
    let sym = link_dir.join("try-seed");
    symlink(real_scripts.join("try-it.sh"), &sym).expect("create symlink to try-it.sh");

    let out = Command::new(&sym)
        .args(["--stand-in", "--preflight", bundle.to_str().unwrap()])
        .env_remove("SEED_HOME")
        .env_remove("SEED_SOCKET")
        .env_remove("SEED_DAEMON_SOCKET_PATH")
        .env_remove("SEED_SANDBOX_BASE")
        .env_remove("SEED_SESSION_TOKEN")
        .env_remove("SEED_SESSION_ID")
        .env("SEED_DEMO_ROOT", &demo_root)
        .env("LANG", "C.UTF-8")
        .output_staged()
        .expect("run symlinked try-it.sh --stand-in --preflight");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "F11b: try-it.sh through symlink failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
}
