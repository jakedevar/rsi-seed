//! #9681 round 2 repair checks (T3): fail-first integration tests reproducing
//! blocker B1 and follow-ups R1, R2, R4, R5, R6, and R7 at F2 (7ea24ff9cc):
//! - B1 (run-session.sh): never calls `systemctl stop` on shared slices; a shared
//!   slice appearing during the run still ends clean.
//! - B1/R6 (try-it.sh): never calls `systemctl stop` on shared slices; a shared
//!   slice appearing during preflight still ends clean.
//! - R1: outer stop timeout exceeds inner total so a paused `seedd` on SIGTERM is
//!   not orphaned.
//! - R2: SIGHUP and SIGQUIT to an attached client interrupt the session and print JSON.
//! - R4: a failed cleanup check keeps the session's exit code (0/10/11/12), marks
//!   the JSON with `cleanup_ok: false` + `cleanup_error`, and causes `smoke-session.sh`
//!   to fail with its own exit code (`13`).
//! - R5: SIGTERM sent to `smoke-session.sh`'s own PID stops the run promptly.
//! - R7: an exited/zombie worker PID in `cgroup.procs` emits no `/proc/.../environ`
//!   error text to stderr.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use support::bundle::stage_bundle;
use support::staged::StagedCommand;
use support::{Instance, disk_scratch, repository};

const EXIT_COMPLETED: i32 = 0;
const EXIT_INTERRUPTED: i32 = 11;
const EXIT_SMOKE_CLEANUP_FAILED: i32 = 13;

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

fn copy_scripts(dest: &Path, names: &[&str]) {
    for name in names {
        let dst = dest.join(name);
        fs::copy(workspace_root().join("scripts/seed").join(name), &dst).expect("copy script");
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        support::staged::ready(&dst);
    }
}

fn generate_standin_tools(scripts_dir: &Path, tools_dir: &Path) {
    let out = Command::new("/bin/bash")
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
        out.status.success(),
        "seed_write_standin_tools failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn clean_cmd(script: &Path, runs_dir: Option<&Path>) -> Command {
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

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = kill(
                Pid::from_raw(i32::try_from(c.id()).unwrap_or(0)),
                Signal::SIGCONT,
            );
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct PidGuard(Option<i32>);
impl Drop for PidGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = kill(Pid::from_raw(pid), Signal::SIGCONT);
            let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        }
    }
}

/// Shared stub systemctl for B1 tests: logs every invocation, fails if `stop` is
/// ever called, returns empty on the 1st `list-units` and returns both shared
/// slices (`seed.slice`, `seed-workers.slice`) on subsequent `list-units` calls.
fn make_b1_systemctl(scratch: &Path, name: &str, log_file: &Path, counter_file: &Path) -> PathBuf {
    make_exec_script(
        scratch,
        name,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
case " $* " in
    *" stop "*)
        echo "REFUSED: systemctl stop called: $*" >&2
        exit 99
        ;;
    *" list-units "*)
        n=$(cat "{counter}" 2>/dev/null || echo 0)
        n=$((n + 1))
        echo "$n" > "{counter}"
        if [ "$n" -ge 2 ]; then
            echo "seed.slice loaded active active Seed"
            echo "seed-workers.slice loaded active active Seed Workers"
        fi
        exit 0
        ;;
esac
exit 0
"#,
            log = log_file.display(),
            counter = counter_file.display(),
        ),
    )
}

#[cfg(target_os = "linux")]
fn linux_user_paths() -> (PathBuf, String, String) {
    let uid = nix::unistd::getuid().as_raw();
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .expect("lookup passwd")
        .expect("passwd entry");
    let manager = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service");
    let runtime = format!("/run/user/{uid}");
    (user.dir, manager, runtime)
}

/// B1 (run-session.sh): Stub systemctl must never receive `stop`, and a shared
/// slice appearing (with `populated 0`) during the run must still end clean.
#[cfg(target_os = "linux")]
#[test]
fn b1_run_session_never_stops_shared_slices_and_accepts_new_shared_slice() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs_dir = make_private_dir(scratch.path(), "b1-run-runs");
    let tools_dir = make_private_dir(scratch.path(), "b1-run-tools");
    let scripts_dir = make_private_dir(scratch.path(), "b1-run-scripts");
    let state_dir = make_private_dir(scratch.path(), "b1-run-state");

    copy_scripts(&scripts_dir, &["run-session.sh", "seed-env.sh"]);
    generate_standin_tools(&scripts_dir, &tools_dir);
    // Mark both shared slices as `populated 0` so any slice-stop code path triggers.
    fs::write(
        tools_dir.join("view/seed.slice/cgroup.events"),
        "populated 0\n",
    )
    .unwrap();
    fs::write(
        tools_dir.join("view/seed.slice/seed-workers.slice/cgroup.events"),
        "populated 0\n",
    )
    .unwrap();

    let log_file = state_dir.join("systemctl.log");
    let counter_file = state_dir.join("list.count");
    let stub_systemctl =
        make_b1_systemctl(scratch.path(), "b1-run-systemctl", &log_file, &counter_file);
    let (account, manager, runtime) = linux_user_paths();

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
        .expect("run B1 run-session scenario");

    let log_text = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        !log_text
            .lines()
            .any(|line| line.split_whitespace().any(|tok| tok == "stop")),
        "B1: run-session.sh must NEVER call `systemctl stop` on shared slices!\nsystemctl.log:\n{log_text}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(EXIT_COMPLETED),
        "B1: run-session.sh must exit 0 when shared slices appear during run\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_single_json_object(&out);
    assert_eq!(json["status"], "Completed", "json: {json}");
    assert_dir_empty(&runs_dir);
}

/// B1/R6 (try-it.sh): Stub systemctl must never receive `stop`, and a shared
/// slice appearing (with `populated 0`) during `try-it.sh --preflight` must
/// still end clean.
#[cfg(target_os = "linux")]
#[test]
fn b1_try_it_never_stops_shared_slices_and_accepts_new_shared_slice() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let demo_root = make_private_dir(scratch.path(), "b1-tryit-demo");
    let tools_dir = make_private_dir(scratch.path(), "b1-tryit-tools");
    let scripts_dir = make_private_dir(scratch.path(), "b1-tryit-scripts");
    let state_dir = make_private_dir(scratch.path(), "b1-tryit-state");

    copy_scripts(&scripts_dir, &["try-it.sh", "seed-env.sh"]);
    generate_standin_tools(&scripts_dir, &tools_dir);
    fs::write(
        tools_dir.join("view/seed.slice/cgroup.events"),
        "populated 0\n",
    )
    .unwrap();
    fs::write(
        tools_dir.join("view/seed.slice/seed-workers.slice/cgroup.events"),
        "populated 0\n",
    )
    .unwrap();

    let log_file = state_dir.join("systemctl.log");
    let counter_file = state_dir.join("list.count");
    let stub_systemctl = make_b1_systemctl(
        scratch.path(),
        "b1-tryit-systemctl",
        &log_file,
        &counter_file,
    );
    let (account, manager, runtime) = linux_user_paths();

    let inner_cmd = format!(
        "mkdir -p \"$HOME/.claude\" && : >\"$HOME/.claude.json\" && exec \"{script}\" --preflight \"{bundle}\"",
        script = scripts_dir.join("try-it.sh").display(),
        bundle = bundle.display(),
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
            &format!("SEED_DEMO_ROOT={}", demo_root.display()),
            "LANG=C.UTF-8",
            "/bin/bash",
            "-euo",
            "pipefail",
            "-c",
            &inner_cmd,
        ])
        .output()
        .expect("run B1 try-it.sh preflight scenario");

    let log_text = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        !log_text
            .lines()
            .any(|line| line.split_whitespace().any(|tok| tok == "stop")),
        "B1/R6: try-it.sh must NEVER call `systemctl stop` on shared slices!\nsystemctl.log:\n{log_text}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "B1/R6: try-it.sh --preflight must exit 0 when shared slices appear during run\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// R1: In real mode, if `seedd` is paused (SIGSTOP) for 14s when SIGTERM arrives
/// at `run-session.sh`'s own PID, the outer timeout must exceed the inner stop
/// budget (12s client + 30s daemon) so `seedd` is cleanly stopped after resuming
/// rather than orphaned.
#[cfg(target_os = "linux")]
#[test]
fn r1_outer_stop_timeout_exceeds_inner_total_and_does_not_orphan_daemon() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs_dir = make_private_dir(scratch.path(), "r1-runs");
    let tools_dir = make_private_dir(scratch.path(), "r1-tools");
    let scripts_dir = make_private_dir(scratch.path(), "r1-scripts");
    let state_dir = make_private_dir(scratch.path(), "r1-state");

    copy_scripts(&scripts_dir, &["run-session.sh", "seed-env.sh"]);
    generate_standin_tools(&scripts_dir, &tools_dir);
    // Replace stand-in claude with a slow provider so the session stays active.
    let slow_claude = tools_dir.join("claude");
    fs::write(
        &slow_claude,
        r#"#!/bin/sh
case "$1" in
    auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in-slow)"; exit 0 ;;
esac
id=$(cat /proc/sys/kernel/random/uuid)
printf '{"type":"system","subtype":"init","session_id":"%s","model":"stand-in","claude_code_version":"0.0.0-stand-in"}\n' "$id"
sleep 120
"#,
    )
    .expect("write slow claude");
    fs::set_permissions(&slow_claude, fs::Permissions::from_mode(0o700)).expect("chmod");
    support::staged::ready(&slow_claude);

    let (account, manager, runtime) = linux_user_paths();
    let script_pid_file = state_dir.join("script.pid");

    // No --unshare-pid here so we can observe & SIGSTOP the real seedd PID directly.
    let inner_cmd = format!(
        "mkdir -p \"$HOME/.claude\" && : >\"$HOME/.claude.json\" && echo $$ >\"{pidfile}\" && exec \"{script}\" --bundle \"{bundle}\" --project-dir \"{repo}\" --prompt \"slow r1\" --provider Claude --timeout 60",
        pidfile = script_pid_file.display(),
        script = scripts_dir.join("run-session.sh").display(),
        bundle = bundle.display(),
        repo = repo.display(),
    );
    let child = Command::new("bwrap")
        .args([
            "--dev-bind",
            "/",
            "/",
            "--die-with-parent",
            "--unshare-net",
            "--tmpfs",
            account.to_str().unwrap(),
            "--tmpfs",
            &runtime,
            "--tmpfs",
            "/tmp",
            "--ro-bind",
            tools_dir.join("systemctl").to_str().unwrap(),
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
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn R1 bwrap");
    let mut bwrap_guard = ChildGuard(Some(child));

    // Wait for run-session.sh PID and seedd listening PID in seedd.log.
    let wait_deadline = Instant::now() + Duration::from_secs(20);
    let (script_pid, seedd_pid) = loop {
        support::check_launcher(bwrap_guard.0.as_mut().unwrap());
        assert!(Instant::now() < wait_deadline, "R1: seedd never started");
        let spid = fs::read_to_string(&script_pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        let dpid = fs::read_dir(&runs_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .find_map(|entry| {
                let log = fs::read_to_string(entry.path().join("logs/seedd.log")).ok()?;
                log.lines().find_map(|line| {
                    let rest = line.strip_prefix("seedd listening: ")?;
                    rest.split_whitespace()
                        .find_map(|tok| tok.strip_prefix("pid="))?
                        .parse::<i32>()
                        .ok()
                })
            });
        if let (Some(sp), Some(dp)) = (spid, dpid) {
            break (sp, dp);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut seedd_guard = PidGuard(Some(seedd_pid));

    // Give LaunchSession a moment to enter the slow turn.
    std::thread::sleep(Duration::from_millis(800));

    // Pause seedd, send SIGTERM to run-session.sh, hold pause for 14s (> old 12s outer limit), then resume.
    kill(Pid::from_raw(seedd_pid), Signal::SIGSTOP).expect("SIGSTOP seedd");
    kill(Pid::from_raw(script_pid), Signal::SIGTERM).expect("SIGTERM run-session.sh");
    std::thread::sleep(Duration::from_secs(14));
    kill(Pid::from_raw(seedd_pid), Signal::SIGCONT).expect("SIGCONT seedd");

    let out = bwrap_guard
        .0
        .take()
        .unwrap()
        .wait_with_output()
        .expect("wait R1 bwrap");
    // Give seedd a brief moment if it was already exiting; if orphaned it will stay alive.
    std::thread::sleep(Duration::from_secs(1));
    let alive = kill(Pid::from_raw(seedd_pid), None).is_ok();
    if !alive {
        seedd_guard.0 = None;
    }
    assert!(
        !alive,
        "R1: seedd (pid={seedd_pid}) was orphaned after 14s pause when outer killed inner at 12s!\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_dir_empty(&runs_dir);
}

/// R2: Sending SIGHUP or SIGQUIT to an attached client must interrupt the session
/// on the daemon, print JSON with `session_id`, and exit 11.
#[cfg(target_os = "linux")]
#[test]
fn r2_sighup_and_sigquit_to_attached_client_interrupt_session_and_print_json() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let mut inst = Instance::start(scratch.path(), "r2-signals");
    let key_path = inst.home.join(rsi_common::identity::OPERATOR_KEY_FILENAME);

    let mut seen_ids = std::collections::BTreeSet::new();
    for (label, sig) in [("SIGHUP", Signal::SIGHUP), ("SIGQUIT", Signal::SIGQUIT)] {
        let key_file = fs::File::open(&key_path).expect("open operator key");
        let mut child = clean_cmd(&run_session_script(), None)
            .args([
                "--attach",
                "--socket",
                inst.socket.to_str().unwrap(),
                "--bundle",
                bundle.to_str().unwrap(),
                "--project-dir",
                repo.to_str().unwrap(),
                "--prompt",
                &format!("FAKE_CLAUDE_HOLD r2 {label}"),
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
            assert!(
                Instant::now() < deadline,
                "R2 {label}: session never Running"
            );
            let sessions = inst
                .client()
                .call("ListSessions", Value::Null)
                .expect("ListSessions");
            if let Some(id) = sessions.as_array().and_then(|list| {
                list.iter().find_map(|item| {
                    let id = item["id"].as_str()?;
                    let status = item["status"].as_str()?;
                    (!seen_ids.contains(id) && status == "Running").then(|| id.to_string())
                })
            }) {
                break id;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        seen_ids.insert(sid.clone());

        kill(
            Pid::from_raw(i32::try_from(child.id()).expect("child pid")),
            sig,
        )
        .expect("send signal to attached client");

        let out = child.wait_with_output().expect("wait attached client");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(EXIT_INTERRUPTED),
            "R2: {label} to attached client must exit 11\nstdout:\n{}\nstderr:\n{stderr}",
            String::from_utf8_lossy(&out.stdout)
        );
        let json = parse_single_json_object(&out);
        assert_eq!(json["session_id"], sid, "R2 {label} json: {json}");
        assert_eq!(json["status"], "Interrupted", "R2 {label} json: {json}");

        let sess = inst
            .client()
            .call("GetSession", json!({ "session_id": sid }))
            .expect("GetSession");
        assert_eq!(
            sess["status"], "Interrupted",
            "R2 {label}: session stayed running on daemon: {sess}"
        );
    }
    inst.stop();
}

/// R4: A failed cleanup check on a completed session must preserve exit code 0,
/// mark the JSON with `cleanup_ok: false` and a non-empty `cleanup_error`, and
/// `smoke-session.sh` must treat `cleanup_ok: false` as a failed smoke (exit 13).
#[cfg(target_os = "linux")]
#[test]
fn r4_cleanup_failure_preserves_session_exit_code_marks_json_and_fails_smoke() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs_dir = make_private_dir(scratch.path(), "r4-runs");
    let home = make_private_dir(scratch.path(), "r4-home");
    let tools_dir = make_private_dir(scratch.path(), "r4-tools");
    let scripts_dir = make_private_dir(scratch.path(), "r4-scripts");

    copy_scripts(&scripts_dir, &["run-session.sh", "seed-env.sh"]);
    generate_standin_tools(&scripts_dir, &tools_dir);

    // Create a fake own scope under seed-build.slice; spawn the leftover process
    // inside the same bwrap user namespace so /proc/<pid>/environ is readable by
    // check_own_units without tripping seedd's worker-slice startup recovery.
    let scope = tools_dir.join("view/seed.slice/seed-build.slice/seed-job-leftover.scope");
    fs::create_dir_all(&scope).unwrap();

    let (account, manager, runtime) = linux_user_paths();
    let inner_cmd = format!(
        "mkdir -p \"$HOME/.claude\" && : >\"$HOME/.claude.json\"; \
         env SEED_HOME=\"{home}\" sleep 60 </dev/null >/dev/null 2>&1 & lp=$!; \
         trap 'kill -KILL $lp 2>/dev/null || :' EXIT; \
         printf '%s\\n' \"$lp\" >\"{scope}/cgroup.procs\"; \
         rc=0; \"{script}\" --bundle \"{bundle}\" --home \"{home}\" --project-dir \"{repo}\" --prompt \"Reply with just PONG.\" --provider Claude --timeout 45 || rc=$?; \
         exit $rc",
        script = scripts_dir.join("run-session.sh").display(),
        bundle = bundle.display(),
        home = home.display(),
        repo = repo.display(),
        scope = scope.display(),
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
            tools_dir.join("systemctl").to_str().unwrap(),
            "/usr/bin/systemctl",
            "--ro-bind",
            tools_dir.join("systemd-run").to_str().unwrap(),
            "/usr/bin/systemd-run",
            "--bind",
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
        .expect("run R4 cleanup-failure scenario");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_COMPLETED),
        "R4: completed session must still exit 0 when cleanup fails\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_single_json_object(&out);
    assert_eq!(json["status"], "Completed", "json: {json}");
    assert_eq!(
        json["cleanup_ok"], false,
        "R4: JSON must set cleanup_ok=false: {json}"
    );
    assert!(
        json["cleanup_error"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()),
        "R4: JSON must include non-empty cleanup_error: {json}"
    );
    assert!(
        !stderr.trim().is_empty(),
        "R4: cleanup failure must also be reported on stderr"
    );

    // Part B: smoke-session.sh treats cleanup_ok=false as a failed smoke with exit code 13.
    let smoke_dir = make_private_dir(scratch.path(), "r4-smoke");
    copy_scripts(&smoke_dir, &["smoke-session.sh", "seed-env.sh"]);
    let stub_runner = smoke_dir.join("run-session.sh");
    fs::write(
        &stub_runner,
        "#!/bin/sh\necho '{\"session_id\":\"11111111-2222-4333-8444-555555555555\",\"status\":\"Completed\",\"reason\":\"completed\",\"timed_out\":false,\"last_reply\":\"PONG from the stand-in provider\",\"reply_status\":\"present\",\"cleanup_ok\":false,\"cleanup_error\":\"own_units_leftover\"}'\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&stub_runner, fs::Permissions::from_mode(0o755)).unwrap();
    support::staged::ready(&stub_runner);

    let smoke_out = clean_cmd(&smoke_dir.join("smoke-session.sh"), None)
        .arg(&bundle)
        .output_staged()
        .expect("run smoke-session.sh with cleanup_ok=false");
    assert_eq!(
        smoke_out.status.code(),
        Some(EXIT_SMOKE_CLEANUP_FAILED),
        "R4: smoke-session.sh must exit {EXIT_SMOKE_CLEANUP_FAILED} on cleanup_ok=false\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&smoke_out.stdout),
        String::from_utf8_lossy(&smoke_out.stderr)
    );
    let smoke_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&smoke_out.stdout),
        String::from_utf8_lossy(&smoke_out.stderr)
    );
    assert!(
        smoke_combined.contains("own_units_leftover"),
        "R4: smoke output should surface cleanup failure: {smoke_combined}"
    );
}

/// R5: Sending SIGTERM to `smoke-session.sh`'s own PID must stop the run promptly
/// (not wait out the inner run) and remove its temporary directory.
#[cfg(target_os = "linux")]
#[test]
fn r5_sigterm_to_smoke_session_pid_stops_promptly_and_cleans_up() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let smoke_dir = make_private_dir(scratch.path(), "r5-smoke");
    let runs_dir = make_private_dir(scratch.path(), "r5-runs");

    copy_scripts(&smoke_dir, &["smoke-session.sh", "seed-env.sh"]);
    let stub_runner = smoke_dir.join("run-session.sh");
    fs::write(
        &stub_runner,
        "#!/bin/bash\ntrap 'kill $sp 2>/dev/null || :; exit 143' TERM\nsleep 25 &\nsp=$!\nwait $sp\n",
    )
    .unwrap();
    fs::set_permissions(&stub_runner, fs::Permissions::from_mode(0o755)).unwrap();
    support::staged::ready(&stub_runner);

    let mut child = clean_cmd(&smoke_dir.join("smoke-session.sh"), Some(&runs_dir))
        .arg(&bundle)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_staged()
        .expect("spawn smoke-session.sh");

    std::thread::sleep(Duration::from_millis(600));
    let term_sent = Instant::now();
    kill(
        Pid::from_raw(i32::try_from(child.id()).expect("pid")),
        Signal::SIGTERM,
    )
    .expect("SIGTERM smoke-session.sh");

    let status = child.wait().expect("wait smoke-session.sh");
    let elapsed = term_sent.elapsed();
    assert!(!status.success(), "SIGTERM smoke must exit non-zero");
    assert!(
        elapsed < Duration::from_secs(5),
        "R5: SIGTERM to smoke-session.sh PID waited {elapsed:?} instead of stopping promptly"
    );
    assert_dir_empty(&runs_dir);
}

/// R7: A zombie/exited worker PID listed in `cgroup.procs` during `check_own_units`
/// must not print `/proc/<pid>/environ` or `No such process` error text to stderr.
#[cfg(target_os = "linux")]
#[test]
fn r7_exited_worker_during_unit_check_emits_no_proc_error_text() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));
    let runs_dir = make_private_dir(scratch.path(), "r7-runs");
    let tools_dir = make_private_dir(scratch.path(), "r7-tools");
    let scripts_dir = make_private_dir(scratch.path(), "r7-scripts");

    copy_scripts(&scripts_dir, &["run-session.sh", "seed-env.sh"]);
    generate_standin_tools(&scripts_dir, &tools_dir);

    // Create a deterministic zombie child (exited, unreaped): /proc/<pid>/environ exists
    // and passes `[[ -r ]]` but opening it returns ESRCH ("No such process")!
    let mut zombie = Command::new("/bin/true").spawn().expect("spawn zombie");
    let zpid = zombie.id();
    std::thread::sleep(Duration::from_millis(200));

    let scope = tools_dir.join("view/seed.slice/seed-workers.slice/seed-worker-exited.scope");
    fs::create_dir_all(&scope).unwrap();
    fs::write(scope.join("cgroup.procs"), format!("{zpid}\n")).unwrap();

    let (account, manager, runtime) = linux_user_paths();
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
            "--tmpfs",
            account.to_str().unwrap(),
            "--tmpfs",
            &runtime,
            "--tmpfs",
            "/tmp",
            "--ro-bind",
            tools_dir.join("systemctl").to_str().unwrap(),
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
        .expect("run R7 exited-worker scenario");

    let _ = zombie.wait();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(EXIT_COMPLETED),
        "R7: run must succeed\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        !stderr.contains("/proc/")
            && !stderr.contains("No such process")
            && !stderr.contains("No such file"),
        "R7: exited worker during check leaked proc error text to stderr:\n{stderr}"
    );
    assert_dir_empty(&runs_dir);
}
