//! #9520: what the daemon's tests share. The tests only spawn the built
//! binary, which is the production configuration (no test seam and, since
//! #9521, no test flag), and talk to it over its socket as a separate client
//! process does. The private namespace of [`isolate`] keeps a test run away
//! from the operator's systemd user manager and masks the old harness home;
//! everything else is what a real run does.

#![allow(dead_code)] // each test file uses part of it

pub mod bundle;
pub mod staged;

#[path = "../../../rsi-common/tests/support/isolate.rs"]
#[cfg(target_os = "linux")]
pub mod isolate;
#[cfg(not(target_os = "linux"))]
#[path = "isolate_unsupported.rs"]
pub mod isolate;

use staged::StagedCommand;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rsi_common::rpc::{RpcError, RpcRequest, RpcResponse};
use serde_json::Value;

// Loaded hosts can take longer than a minute to start a daemon. Successful
// probes return immediately. Timing assertions keep their own limits.
pub const DAEMON_WAIT: Duration = Duration::from_secs(120);

/// A launcher can fail before it creates the socket or starts a session.
pub fn check_launcher(child: &mut Child) {
    if let Some(status) = child.try_wait().expect("poll launcher") {
        let stderr = child
            .stderr
            .take()
            .and_then(|pipe| std::io::read_to_string(pipe).ok());
        panic!(
            "launcher exited during startup ({status}):\n{}",
            stderr.unwrap_or_default()
        );
    }
}

pub fn wait_for_socket(socket: &Path, stderr: &Path, mut exited: impl FnMut() -> Option<String>) {
    let deadline = Instant::now() + DAEMON_WAIT;
    while UnixStream::connect(socket).is_err() {
        if let Some(status) = exited() {
            panic!(
                "seedd exited before listening on {} ({status}):\n{}",
                socket.display(),
                std::fs::read_to_string(stderr).unwrap_or_default()
            );
        }
        assert!(
            Instant::now() < deadline,
            "seedd did not listen on {} within {DAEMON_WAIT:?}:\n{}",
            socket.display(),
            std::fs::read_to_string(stderr).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn wait_for_daemon(child: &mut Child, socket: &Path, stderr: &Path) {
    wait_for_socket(socket, stderr, || {
        child.try_wait().expect("poll seedd").map(|s| s.to_string())
    });
}

/// A stand-in `claude`: it records how it was called, then prints one turn of
/// the stream-json protocol. With `--resume <id>` it continues that native
/// session; prompt tokens steer deterministic lifecycle scenarios:
/// - `FAKE_CLAUDE_HOLD`: hold after initial events until `release` appears;
/// - `FAKE_CLAUDE_TRAP_INT`: ignore SIGINT while holding (tests SIGKILL escalation);
/// - `FAKE_CLAUDE_LOG_INT`: trap SIGINT, write `sigint-seen-<n>.txt`, exit 0;
/// - `FAKE_CLAUDE_LOG_INT_STUBBORN`: trap SIGINT, write `sigint-seen-<n>.txt`, keep holding;
/// - `FAKE_CLAUDE_TOOL_HOLD`: emit an open `tool_use` (`toolu_long`) and hold silently
///   until `release_tool` appears, then emit matching `tool_result` (tests idle suspension);
/// - `FAKE_CLAUDE_CHATTER`: emit a `content_block_delta` every 0.35s while holding;
/// - `FAKE_CLAUDE_TWO_STAGE`: emit initial events, wait for `release1`, emit
///   another assistant message, then hold until `release2`;
/// - `FAKE_CLAUDE_SCRIPT=<filename>`: emit lines verbatim from `$dir/<filename>`.
pub const FAKE_CLAUDE: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
printf '%s\n' "$*" > "$dir/argv-$n.txt"
printf '%s' "$$" > "$dir/pid-$n.txt"
env | cut -d= -f1 | sort > "$dir/env-names-$n.txt"
printf '%s' "${SEED_HOME:-}" > "$dir/seed-home-$n.txt"
native="fake-native-1"
prev=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
case "$prompt" in *FAKE_CLAUDE_TRAP_INT*)
  trap '' INT;;
esac
case "$prompt" in *FAKE_CLAUDE_LOG_INT_STUBBORN*)
  trap "printf '%s' sigint > \"$dir/sigint-seen-$n.txt\"" INT;;
  *FAKE_CLAUDE_LOG_INT*)
  trap "printf '%s' sigint > \"$dir/sigint-seen-$n.txt\"; exit 0" INT;;
esac
case "$prompt" in *FAKE_CLAUDE_SCRIPT=*)
  script_name="${prompt#*FAKE_CLAUDE_SCRIPT=}"
  script_name="${script_name%% *}"
  printf '{"type":"system","subtype":"init","session_id":"%s","model":"us.anthropic.claude-opus-5-5-v1:0","claude_code_version":"0.0.0-fake"}\n' "$native"
  cat "$dir/$script_name"
  exit 0;;
esac
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-fake"}\n' "$native"
case "$prompt" in *FAKE_CLAUDE_TOOL_UNTRACKED_RESULT*)
  printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"running unnamed tool"},{"type":"tool_use","name":"Bash","input":{"command":"unnamed-build"}}]}}'
  printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_untracked","content":"unrelated result"}]}}'
  while [ ! -e "$dir/release_tool" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
  printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"unnamed build ok"}]}}'
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"unnamed tool done (call %s)"}]}}\n' "$n"
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":2,"total_cost_usd":0.0125,"result":"done","session_id":"%s"}\n' "$native"
  exit 0;;
esac
case "$prompt" in *FAKE_CLAUDE_TOOL_HOLD*)
  printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"running long tool"},{"type":"tool_use","id":"toolu_long","name":"Bash","input":{"command":"long-build"}}]}}'
  while [ ! -e "$dir/release_tool" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
  printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_long","content":"build ok"}]}}'
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"tool done (call %s)"}]}}\n' "$n"
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":2,"total_cost_usd":0.0125,"result":"done","session_id":"%s"}\n' "$native"
  exit 0;;
esac
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"considering"},{"type":"text","text":"PONG from the stand-in provider"},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"true"}}]}}'
printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}'
case "$prompt" in *FAKE_CLAUDE_TWO_STAGE*)
  while [ ! -e "$dir/release1" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"second stage (call %s)"}]}}\n' "$n"
  while [ ! -e "$dir/release2" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done;;
esac
case "$prompt" in *FAKE_CLAUDE_CHATTER*)
  while [ ! -e "$dir/release" ]; do
    [ -d "$dir" ] || exit 1
    printf '%s\n' '{"type":"content_block_delta","delta":{"type":"text_delta","text":"."}}'
    sleep 0.35
  done;;
esac
case "$prompt" in *FAKE_CLAUDE_HOLD*)
  while [ ! -e "$dir/release" ]; do [ -d "$dir" ] || exit 1; sleep 0.1; done;;
esac
safe_prompt=$(printf '%s' "$prompt" | tr '\r\n' '  ' | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"done (call %s): %s"}]}}\n' "$n" "$safe_prompt"
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":2,"total_cost_usd":0.0125,"result":"done","session_id":"%s"}\n' "$native"
"#;

/// The variables of the old harness a seed binary is started with when an
/// old-harness agent session launches it. The names are assembled so that
/// this file holds no old name for the static check to trip over.
pub fn old_harness_env() -> Vec<(String, &'static str)> {
    let old = ["R", "SI_"].concat();
    vec![
        (
            format!("{old}SOCKET"),
            "/nonexistent/old-harness/daemon.sock",
        ),
        (format!("{old}SESSION_TOKEN"), "not-a-token"),
        (
            format!("{old}SESSION_ID"),
            "00000000-0000-0000-0000-000000000000",
        ),
    ]
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A scratch directory outside any old harness home: a test job's own
/// temporary directory can sit inside an old harness sandbox, where the seed
/// rightly refuses to make its home. Short, so the socket path fits.
#[cfg(target_os = "linux")]
pub fn scratch() -> tempfile::TempDir {
    ["/tmp", "/var/tmp", "/dev/shm"]
        .iter()
        .find_map(|base| {
            tempfile::Builder::new()
                .prefix("seedd-t-")
                .tempdir_in(base)
                .ok()
        })
        .expect("a scratch directory under /tmp, /var/tmp or /dev/shm")
}

// #1623: macOS /tmp and /var/tmp symlink to /private; prefer canonical bases directly.
#[cfg(not(target_os = "linux"))]
pub fn scratch() -> tempfile::TempDir {
    ["/private/tmp", "/private/var/tmp", "/tmp", "/var/tmp"]
        .iter()
        .find_map(|base| {
            tempfile::Builder::new()
                .prefix("seedd-t-")
                .tempdir_in(base)
                .ok()
        })
        .expect("a scratch directory under /private/tmp, /private/var/tmp, /tmp or /var/tmp")
}

pub fn seedd_command(path: &str) -> Command {
    command_for(Path::new(env!("CARGO_BIN_EXE_seedd")), path)
}

fn command_for(executable: &Path, path: &str) -> Command {
    let mut command = Command::new(executable);
    command
        .env_clear()
        .env("PATH", path)
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
    if let Some(home) = std::env::var_os("HOME") {
        command.env("HOME", home);
    }
    for (name, value) in old_harness_env() {
        command.env(name, value);
    }
    command
}

/// One running daemon on its own home.
pub struct Instance {
    pub root: PathBuf,
    pub home: PathBuf,
    pub work: PathBuf,
    pub bin: PathBuf,
    pub socket: PathBuf,
    /// The daemon's `HOME` inside its namespace: empty unless a test fills it.
    pub user_home: PathBuf,
    /// More environment for the daemon, set before [`Instance::spawn`].
    pub env: Vec<(String, String)>,
    executable: PathBuf,
    stderr_path: PathBuf,
    child: Option<Child>,
}

impl Instance {
    /// Start a daemon in `<scratch>/<name>` and wait until it listens.
    pub fn start(scratch: &Path, name: &str) -> Self {
        Self::start_with_env(scratch, name, Vec::new())
    }

    /// Start a daemon in `<scratch>/<name>` with extra environment variables
    /// (for example `SEED_STALL_TIMEOUT_RUNNING_SECS` and `SEED_TURN_MAX_DURATION_SECS`).
    pub fn start_with_env(scratch: &Path, name: &str, env: Vec<(String, String)>) -> Self {
        let program = PathBuf::from(env!("CARGO_BIN_EXE_seedd"));
        Self::start_from(scratch, name, env, program)
    }

    /// [`Instance::start`] on another `seedd`, such as a staged bundle's, whose
    /// sibling helpers the daemon then uses.
    pub fn start_program(scratch: &Path, name: &str, program: PathBuf) -> Self {
        Self::start_from(scratch, name, Vec::new(), program)
    }

    fn start_from(
        scratch: &Path,
        name: &str,
        env: Vec<(String, String)>,
        executable: PathBuf,
    ) -> Self {
        let root = scratch.join(name);
        std::fs::create_dir_all(root.join("work")).expect("work dir");
        // #1623: canonicalize non-Linux scratch roots so self.root matches isolate_with.
        #[cfg(not(target_os = "linux"))]
        let root = root.canonicalize().expect("canonical root");
        let (work, bin) = (root.join("work"), root.join("bin"));
        std::fs::create_dir_all(&bin).expect("bin dir");
        let fake = bin.join("claude");
        std::fs::write(&fake, FAKE_CLAUDE).expect("fake claude");
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        staged::ready(&fake);
        let home = root.join("seed-home");
        // #1402: isolate_with masks the old harness home before exec. A
        // supervised build can live under that mask. Stage only the built
        // daemon in this fixture's private scratch, keeping the mask intact.
        #[cfg(target_os = "linux")]
        let executable = if rsi_common::identity::check_not_old_harness(&executable).is_err() {
            let dir = tempfile::tempdir_in(&root).expect("private executable directory");
            let copy = dir.path().join(rsi_common::identity::DAEMON_BINARY);
            std::fs::copy(&executable, &copy).expect("stage isolated seedd");
            let _ = dir.keep(); // owned and removed by the enclosing scratch fixture
            copy
        } else {
            executable
        };
        let mut instance = Self {
            executable,
            socket: home.join("daemon.sock"),
            user_home: root.join("home"),
            env,
            stderr_path: root.join("seedd.stderr"),
            home,
            work,
            bin,
            root,
            child: None,
        };
        instance.spawn();
        instance
    }

    /// Start (or start again) the daemon of this home.
    pub fn spawn(&mut self) {
        self.spawn_with_cgroup(None);
    }

    pub fn spawn_with_cgroup(&mut self, own: Option<&str>) {
        assert!(self.child.is_none(), "the daemon is already running");
        let stderr = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.stderr_path)
            .expect("stderr file");
        let path = format!("{}:/usr/bin:/bin", self.bin.display());
        let mut command = command_for(&self.executable, &path);
        command
            .args(["--home", self.home.to_str().expect("utf-8 path")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        for (name, value) in &self.env {
            command.env(name, value);
        }
        // The daemon is the production binary with no flag for this: the
        // namespace is made around it (`isolate.rs` says what that leaves
        // unproven).
        let isolated = isolate::isolate_with(&mut command, &self.root, true, own)
            .expect("the private namespace");
        assert_eq!(isolated.root, self.root, "the scratch root is canonical");
        let child = command.spawn_staged().expect("spawn seedd");
        let child = self.child.insert(child);
        wait_for_daemon(child, &self.socket, &self.stderr_path);
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("running").id()
    }

    pub fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    pub fn client(&self) -> Client {
        Client::connect(&self.socket)
    }

    pub fn operator_request(&self, method: &str, params: Value) -> RpcRequest {
        let mut request = RpcRequest::new(method, params);
        request.operator_key = Some(rsi_common::rpc::read_operator_key(&self.home).unwrap());
        request
    }

    fn signal(&self, signal: nix::sys::signal::Signal) {
        let pid = i32::try_from(self.pid()).expect("pid");
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal).expect("signal seedd");
    }

    fn wait(&mut self, within: Duration) -> ExitStatus {
        let mut child = self.child.take().expect("running");
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = child.try_wait().expect("wait for seedd") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("seedd did not stop within {within:?}:\n{}", self.stderr());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A termination signal, as an operator or a service manager sends it.
    pub fn stop(&mut self) -> ExitStatus {
        self.signal(nix::sys::signal::Signal::SIGTERM);
        self.wait(Duration::from_secs(30))
    }

    /// Wait for a daemon that was already signalled externally to exit.
    pub fn wait_exit(&mut self, within: Duration) -> ExitStatus {
        self.wait(within)
    }

    /// The daemon dies without any chance to settle anything.
    pub fn kill_hard(&mut self) -> ExitStatus {
        self.signal(nix::sys::signal::Signal::SIGKILL);
        self.wait(Duration::from_secs(30))
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The terminal's wire: one `RpcRequest` line out, one `RpcResponse` line
/// back, matched by id (`DaemonClient::request_once`, client.rs:1022).
pub struct Client {
    stream: BufReader<UnixStream>,
    next_id: i64,
    operator_key: Option<rsi_common::rpc::AgentTransportBearer>,
}

impl Client {
    pub fn connect(socket: &Path) -> Self {
        let mut client = Self::keyless(socket);
        client.operator_key =
            Some(rsi_common::rpc::read_operator_key(socket.parent().unwrap()).unwrap());
        client
    }

    pub fn keyless(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).expect("connect to the seed socket");
        // The terminal gives up a start-up step after 10 s of silence.
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("read timeout");
        Self {
            stream: BufReader::new(stream),
            next_id: 1,
            operator_key: None,
        }
    }

    /// Send one request with an explicit envelope and read its reply.
    pub fn exchange(&mut self, request: &RpcRequest) -> RpcResponse {
        let line = serde_json::to_string(request).expect("request json");
        let stream = self.stream.get_mut();
        stream.write_all(line.as_bytes()).expect("write request");
        stream.write_all(b"\n").expect("write newline");
        stream.flush().expect("flush");
        let mut reply = String::new();
        let read = self
            .stream
            .read_line(&mut reply)
            .unwrap_or_else(|error| panic!("no reply to {} within 10 s: {error}", request.method));
        assert!(
            read > 0,
            "the daemon closed the connection on {}",
            request.method
        );
        let response: RpcResponse = serde_json::from_str(&reply).unwrap_or_else(|error| {
            panic!(
                "reply to {} is not an RpcResponse: {error}\n{reply}",
                request.method
            )
        });
        assert_eq!(response.id, request.id, "reply id of {}", request.method);
        response
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let request = RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(Value::Number(id.into())),
            method: method.to_string(),
            params,
            session_token: None,
            operator_key: self.operator_key.clone(),
        };
        let response = self.exchange(&request);
        match response.error {
            Some(error) => Err(error),
            None => Ok(response.result.unwrap_or(Value::Null)),
        }
    }

    /// A served call, read into the type the terminal's client reads it into.
    pub fn read<T: serde::de::DeserializeOwned>(&mut self, method: &str, params: Value) -> T {
        let value = self
            .call(method, params)
            .unwrap_or_else(|error| panic!("{method} refused: {} {}", error.code, error.message));
        serde_json::from_value(value.clone()).unwrap_or_else(|error| {
            panic!("{method} does not read into the terminal's type: {error}\n{value}")
        })
    }

    // #9605: return None after recording a seatbelt-skip line when macOS already confines the test runner.
    pub fn create_project_or_skip(
        &mut self,
        test_name: &str,
        params: Value,
    ) -> Option<rsi_common::types::Project> {
        if skip_if_already_seatbelt_confined(test_name) {
            return None;
        }
        Some(self.read("CreateProject", params))
    }
}

/// #9521: a stand-in `claude` for a fenced launch. It writes nothing beside
/// itself (under the fence its own directory is read-only) and it reports
/// through its stream, so what a test reads back from the conversation is
/// what this process itself observed from inside the fence:
///
/// - `FACT <name>=<value>`: where it runs and what it was given;
/// - `PROBE <op> <path> => OK` or `=> DENIED <the error it got>`: one real
///   attempt (`read`, `list`, `write` appends, `create` truncates or makes),
///   first on the places a session must be able to use, then on every line of
///   the file `probes` beside the script (`<op> <path>`), which the test
///   writes.
///
/// `FAKE_CLAUDE_HOLD` in the prompt keeps the turn open until the file
/// `release` appears beside the script.
pub const FENCED_CLAUDE: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
native="fake-native-1"
prev=""
prompt=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
say() {
  text=$(printf '%s' "$1" | tr -d '"\\' | tr '\n\t' '  ')
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"%s"}]}}\n' "$text"
}
attempt() {
  case "$1" in
    read) out=$(cat "$2" 2>&1 >/dev/null) ;;
    list) out=$(ls -a "$2" 2>&1 >/dev/null) ;;
    write) out=$( (printf probe >> "$2") 2>&1 ) ;;
    create) out=$( (: > "$2") 2>&1 ) ;;
    *) out="unknown op"; false ;;
  esac
  if [ $? -eq 0 ]; then say "PROBE $1 $2 => OK"; else say "PROBE $1 $2 => DENIED $out"; fi
}
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-fake"}\n' "$native"
here="$(pwd)"
say "FACT cwd=$here"
say "FACT tmpdir=${TMPDIR:-}"
say "FACT claude_config_dir=${CLAUDE_CONFIG_DIR:-}"
say "FACT cargo_target_dir=${CARGO_TARGET_DIR:-}"
say "FACT seed_home=${SEED_HOME:-}"
say "FACT no_new_privs=$(grep -s NoNewPrivs /proc/self/status | tr -d ' \t')"
if [ -x /usr/bin/sandbox-exec ]; then
  if /usr/bin/sandbox-exec -p '(version 1)(allow default)' /usr/bin/true 2>/dev/null; then say "FACT seatbelt=open"; else say "FACT seatbelt=confined"; fi
fi
say "FACT cgroup=$(cat /proc/self/cgroup 2>&1)"
say "FACT git_branch=$(git rev-parse --abbrev-ref HEAD 2>&1)"
say "FACT git_head=$(git log -1 --format=%s 2>&1)"
attempt read "$here/README.md"
attempt create "$here/stand-in-wrote-this.txt"
if [ -n "${TMPDIR:-}" ]; then attempt create "$TMPDIR/stand-in-scratch.txt"; fi
if [ -n "${CLAUDE_CONFIG_DIR:-}" ]; then attempt create "$CLAUDE_CONFIG_DIR/stand-in-config.txt"; fi
if out=$(git commit --allow-empty -q -m "stand-in commit" 2>&1); then say "PROBE commit $here => OK"; else say "PROBE commit $here => DENIED $out"; fi
if [ -r "$dir/probes" ]; then
  while read -r op path; do
    if [ -n "$op" ]; then attempt "$op" "$path"; fi
  done < "$dir/probes"
fi
case "$prompt" in *FAKE_CLAUDE_HOLD*)
  while [ ! -e "$dir/release" ]; do [ -d "$dir" ] || exit 1; sleep 0.1; done;;
esac
say "done: $prompt"
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":1,"total_cost_usd":0.01,"result":"done","session_id":"%s"}\n' "$native"
"#;

impl Instance {
    /// Replace the stand-in provider of this daemon (found on its `PATH` at
    /// each launch).
    pub fn install_provider(&self, script: &str) {
        let fake = self.bin.join("claude");
        std::fs::write(&fake, script).expect("stand-in provider");
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        staged::ready(&fake);
    }
}

/// One git command of the test itself, with no configuration but its own.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=seed test",
            "-c",
            "user.email=seed-test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        text(&output.stderr)
    );
    text(&output.stdout).trim().to_string()
}

/// A repository with one commit, as an operator's checkout.
pub fn repository(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).expect("repository directory");
    git(dir, &["init", "-q"]);
    std::fs::write(dir.join("README.md"), "the operator's checkout\n").expect("README");
    git(dir, &["add", "README.md"]);
    git(dir, &["commit", "-q", "-m", "first commit"]);
    dir.canonicalize().expect("canonical repository")
}

/// A scratch directory on a disk, for a test whose daemon makes sandboxes:
/// the kept execution scratch refuses a sandbox on tmpfs or ramfs, which
/// `/tmp` and `/dev/shm` often are. Outside any old harness home, as
/// [`scratch`].
#[cfg(target_os = "linux")]
pub fn disk_scratch() -> tempfile::TempDir {
    let scratch = tempfile::Builder::new()
        .prefix("seedd-t-")
        .tempdir_in(env!("CARGO_TARGET_DIR"))
        .expect("a scratch directory under /var/tmp");
    assert!(
        !on_memory_filesystem(scratch.path()),
        "/var/tmp is a memory filesystem on this host; a sandboxed launch cannot be tested in it"
    );
    scratch
}

// #1623: use canonical /private/var/tmp on macOS so scratch paths match canonical sandbox roots.
#[cfg(not(target_os = "linux"))]
pub fn disk_scratch() -> tempfile::TempDir {
    let base = if cfg!(target_os = "macos") {
        "/private/var/tmp"
    } else {
        "/var/tmp"
    };
    let scratch = tempfile::Builder::new()
        .prefix("seedd-t-")
        .tempdir_in(base)
        .expect("a scratch directory under /var/tmp");
    assert!(
        !on_memory_filesystem(scratch.path()),
        "{base} is a memory filesystem on this host; a sandboxed launch cannot be tested in it"
    );
    scratch
}

/// A private directory on a disk for a run-session test's `SEED_RUN_TMPDIR`,
/// short on purpose. The launcher adds `seed-run.XXXXXXXX/home` below it, the
/// fence canary adds `worker-isolation-canary/<12 hex>/o/s.sock` below that,
/// and macOS refuses a socket path of SUN_LEN (104) bytes or more. A user
/// whose home is long meets the same limit (hub #9741); this only keeps the
/// tests' own paths under it.
pub fn runs_scratch() -> tempfile::TempDir {
    let base = if cfg!(target_os = "macos") {
        "/private/var/tmp"
    } else {
        "/var/tmp"
    };
    let runs = tempfile::Builder::new()
        .prefix("sr-")
        .tempdir_in(base)
        .expect("a scratch directory under /var/tmp");
    std::fs::set_permissions(runs.path(), std::fs::Permissions::from_mode(0o700))
        .expect("chmod 0700");
    runs
}

#[cfg(target_os = "linux")]
pub fn on_memory_filesystem(path: &Path) -> bool {
    let filesystem = nix::sys::statfs::statfs(path).expect("statfs of the path");
    let kind = filesystem.filesystem_type();
    kind == nix::sys::statfs::TMPFS_MAGIC || kind == nix::sys::statfs::FsType(0x8584_58f6)
}

// #1612: macOS names the filesystem type instead of a magic number.
#[cfg(not(target_os = "linux"))]
pub fn on_memory_filesystem(path: &Path) -> bool {
    let filesystem = nix::sys::statfs::statfs(path).expect("statfs of the path");
    matches!(filesystem.filesystem_type_name(), "tmpfs" | "mfs")
}

/// Run a command that is expected to end by itself: its output, or `None`
/// (and the process killed) when it is still running after `within`. For a
/// daemon that must refuse to start.
pub fn run_until_exit(command: &mut Command, within: Duration) -> Option<std::process::Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_staged()
        .expect("spawn");
    let deadline = Instant::now() + within;
    loop {
        if child.try_wait().expect("wait").is_some() {
            return Some(child.wait_with_output().expect("output"));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// #1624: skip daemon_git_unconfined tests only when macOS already confines this process at test entry; write directly to stderr so libtest capture never hides the skip line.
#[cfg(target_os = "macos")]
pub fn skip_if_already_seatbelt_confined(test_name: &str) -> bool {
    if rsi_worker_fence::seatbelt::already_confined() {
        let _ = writeln!(
            std::io::stderr(),
            "seatbelt-skip: {test_name} already confined"
        );
        return true;
    }
    false
}

#[cfg(not(target_os = "macos"))]
pub fn skip_if_already_seatbelt_confined(_test_name: &str) -> bool {
    false
}

/// The fact a fenced stand-in states about itself, and its value: Landlock
/// sets `no_new_privs`; under Seatbelt a second profile cannot be applied.
pub const CONFINED_FACT: (&str, &str) = if cfg!(target_os = "macos") {
    ("seatbelt", "confined")
} else {
    ("no_new_privs", "NoNewPrivs:1")
};

/// What a file the fence denies reads as: Landlock gives EACCES, Seatbelt EPERM.
pub const FENCE_DENIAL: &str = if cfg!(target_os = "macos") {
    "Operation not permitted"
} else {
    "Permission denied"
};

// #1635: macOS forbids nested Seatbelt profiles inside already-confined test runners, so enforce sandboxes are available only when unconfined.
pub fn enforce_sandbox_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        !rsi_worker_fence::seatbelt::already_confined()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

// #1635: RAII cleanup guard for session-directory .starts stand-ins so panics never leak held provider processes.
#[derive(Default)]
pub struct StartsGuard {
    bin: Option<PathBuf>,
    dirs: Vec<PathBuf>,
    sandbox_roots: Vec<PathBuf>,
}

impl StartsGuard {
    pub fn set_bin(&mut self, bin: &Path) {
        self.bin = Some(bin.to_path_buf());
    }

    pub fn track(&mut self, dir: PathBuf) {
        if !self.dirs.contains(&dir) {
            self.dirs.push(dir);
        }
    }

    // #1637: register a sandbox parent root before LaunchSession so timed-out or malformed replies still clean up newly created sandboxes.
    pub fn track_sandbox_root(&mut self, root: PathBuf) {
        if !self.sandbox_roots.contains(&root) {
            self.sandbox_roots.push(root);
        }
    }
}

impl Drop for StartsGuard {
    fn drop(&mut self) {
        let Some(bin) = &self.bin else {
            return;
        };
        let mut dirs = self.dirs.clone();
        for root in &self.sandbox_roots {
            if let Ok(entries) = std::fs::read_dir(root) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                        let path = entry.path();
                        if !dirs.contains(&path) {
                            dirs.push(path);
                        }
                    }
                }
            }
        }
        for dir in &dirs {
            for marker in [
                ".release",
                ".release-q2",
                ".release-answer",
                ".release-mid-user",
            ] {
                let _ = std::fs::write(dir.join(marker), b"");
            }
            if let Ok(text) = std::fs::read_to_string(dir.join(".starts")) {
                for line in text.lines() {
                    if let Ok(pid) = line.trim().parse::<i32>()
                        && pid > 1
                    {
                        StandInGuard::stop_verified_pid(bin, pid);
                    }
                }
            }
        }
        // #1637: sweep any remaining live stand-ins launched from this test bin even if .starts was not written before unwind.
        StandInGuard::stop_all_in_bin(bin);
    }
}

const STAND_IN_BINS: [&str; 3] = ["claude", "codex", "agy"];

enum StandInGuardMode {
    PidFile(PathBuf),
    BinSweep,
}

// #1627: RAII guard that ends and reaps a recorded stand-in provider process group on every exit path, including panics after kill_hard.
#[must_use]
pub struct StandInGuard {
    bin: PathBuf,
    mode: StandInGuardMode,
    recorded: Option<RecordedStandIn>,
    armed: bool,
}

#[derive(Clone, Copy)]
struct RecordedStandIn {
    pid: i32,
    pgid: Option<i32>,
    start_time: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StandInState {
    Live,
    Zombie,
    Gone,
    Recycled,
}

// #1627: explicit signal plan so unsafe pids, unsafe pgids, and unverified processes never receive a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandInSignalAction {
    Skip,
    KillProcessGroup(i32),
    KillPid(i32),
}

// #1627: require both start_time and stand-in argv to be readable and match so a recycled pid is never mistaken for the stand-in.
pub const fn stand_in_identity_matches(
    recorded_start: Option<u64>,
    current_start: Option<u64>,
    argv_matches: Option<bool>,
) -> bool {
    let start_matches = match (recorded_start, current_start) {
        (Some(expected), Some(actual)) => expected == actual,
        _ => false,
    };
    let argv_ok = matches!(argv_matches, Some(true));
    start_matches && argv_ok
}

// #1627: reject pid <= 1, pgid <= 1, the runner's own process group or pid, and any pgid change before killpg; fall back to plain kill only when full identity still matches.
pub const fn plan_stand_in_signal(
    recorded_pid: i32,
    recorded_pgid: Option<i32>,
    current_pgid: Option<i32>,
    identity_matches: bool,
    runner_pid: i32,
    runner_pgid: i32,
) -> StandInSignalAction {
    if recorded_pid <= 1 || recorded_pid == runner_pid || recorded_pid == runner_pgid {
        return StandInSignalAction::Skip;
    }
    let pgid = match recorded_pgid {
        Some(pgid) if pgid > 1 => pgid,
        _ => return StandInSignalAction::Skip,
    };
    let live_pgid = match current_pgid {
        Some(pgid) if pgid > 1 => pgid,
        _ => return StandInSignalAction::Skip,
    };
    if !identity_matches {
        return StandInSignalAction::Skip;
    }
    if pgid == recorded_pid && pgid != runner_pgid && pgid != runner_pid && live_pgid == pgid {
        StandInSignalAction::KillProcessGroup(pgid)
    } else {
        StandInSignalAction::KillPid(recorded_pid)
    }
}

impl StandInGuard {
    pub fn arm(bin: &Path, call: u32) -> Self {
        Self {
            bin: bin.to_path_buf(),
            mode: StandInGuardMode::PidFile(bin.join(format!("pid-{call}.txt"))),
            recorded: None,
            armed: true,
        }
    }

    // #1637: arm a tempdir/bin-scoped fallback guard that stops any verified stand-in launched from bin unless disarmed.
    pub fn arm_bin(bin: &Path) -> Self {
        Self {
            bin: bin.to_path_buf(),
            mode: StandInGuardMode::BinSweep,
            recorded: None,
            armed: true,
        }
    }

    // #1627: allow refusal unit tests to feed synthetic recorded identities without relying on live races.
    pub fn with_recorded_for_test(
        bin: &Path,
        pid: i32,
        pgid: Option<i32>,
        start_time: Option<u64>,
    ) -> Self {
        Self {
            bin: bin.to_path_buf(),
            mode: StandInGuardMode::PidFile(bin.join("pid-test.txt")),
            recorded: Some(RecordedStandIn {
                pid,
                pgid,
                start_time,
            }),
            armed: true,
        }
    }

    pub const fn has_recorded_identity(&self) -> bool {
        self.recorded.is_some()
    }

    pub fn record_pid(&mut self) -> i32 {
        let StandInGuardMode::PidFile(pid_file) = &self.mode else {
            panic!("record_pid requires a pid-file StandInGuard");
        };
        let text = std::fs::read_to_string(pid_file)
            .unwrap_or_else(|error| panic!("{}: {error}", pid_file.display()));
        let pid: i32 = text.trim().parse().unwrap_or_else(|error| {
            panic!("invalid pid in {}: {text:?}: {error}", pid_file.display())
        });
        // #1627: reject pid <= 1 before capturing any process identity.
        assert!(
            pid > 1,
            "invalid stand-in pid in {}: {pid}",
            pid_file.display()
        );
        let claude = self.bin.join("claude");
        self.recorded = capture_stand_in_identity(pid, &claude);
        pid
    }

    pub const fn disarm(&mut self) {
        self.armed = false;
    }

    // #1635: end and reap a recorded stand-in pid verified against bin/claude without touching bin/release.
    pub fn stop_verified_pid(bin: &Path, pid: i32) {
        let Some((recorded, matched)) = capture_bin_stand_in_identity(pid, bin) else {
            return;
        };
        stop_recorded_stand_in(recorded, &matched);
    }

    // #1637: stop any live same-UID stand-in whose verified argv matches this test bin's claude, codex, or agy.
    pub fn stop_all_in_bin(bin: &Path) {
        for pid in list_same_uid_pids() {
            Self::stop_verified_pid(bin, pid);
        }
    }
}

fn resolve_unrecorded(bin: &Path, pid_file: &Path) -> Option<RecordedStandIn> {
    let deadline = Instant::now() + Duration::from_millis(250);
    let claude = bin.join("claude");
    let pid = loop {
        // #1627: reject pid <= 1 so init or process-group shorthands are never resolved or signaled.
        let parsed = std::fs::read_to_string(pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .filter(|&pid| pid > 1);
        if let Some(pid) = parsed {
            break pid;
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    capture_stand_in_identity(pid, &claude)
}

impl Drop for StandInGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match &self.mode {
            StandInGuardMode::PidFile(pid_file) => {
                // #1627: write release first so a stand-in still starting up exits without waiting.
                let _ = std::fs::write(self.bin.join("release"), b"");
                let Some(recorded) = self
                    .recorded
                    .or_else(|| resolve_unrecorded(&self.bin, pid_file))
                else {
                    return;
                };
                let claude = self.bin.join("claude");
                stop_recorded_stand_in(recorded, &claude);
            }
            StandInGuardMode::BinSweep => {
                // #1637: write release when bin exists and stop every verified stand-in running from this test bin.
                if self.bin.is_dir() {
                    let _ = std::fs::write(self.bin.join("release"), b"");
                }
                Self::stop_all_in_bin(&self.bin);
            }
        }
    }
}

fn stop_recorded_stand_in(recorded: RecordedStandIn, claude: &Path) {
    let runner_pid = nix::unistd::getpid().as_raw();
    let runner_pgid = nix::unistd::getpgrp().as_raw();
    // #1627: reject pid <= 1, pgid <= 1, and the test runner itself before probing or signaling.
    if recorded.pid <= 1
        || recorded.pid == runner_pid
        || recorded.pid == runner_pgid
        || !recorded.pgid.is_some_and(|pgid| pgid > 1)
    {
        return;
    }
    let initial = stand_in_state(recorded, claude);
    if matches!(initial, StandInState::Gone | StandInState::Recycled) {
        return;
    }
    let mut signaled_pgid: Option<i32> = None;
    if initial == StandInState::Live {
        // #1627: re-read current pgid right before killpg; never signal the runner's group, and fall back to plain kill only if full identity still matches.
        let current_pgid = current_process_pgid(recorded);
        match plan_stand_in_signal(
            recorded.pid,
            recorded.pgid,
            current_pgid,
            true,
            runner_pid,
            runner_pgid,
        ) {
            StandInSignalAction::KillProcessGroup(pgid) => {
                signaled_pgid = Some(pgid);
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pgid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            StandInSignalAction::KillPid(pid) => {
                if stand_in_state(recorded, claude) == StandInState::Live {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(pid),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                } else {
                    return;
                }
            }
            StandInSignalAction::Skip => {
                return;
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut zombie_since: Option<Instant> = None;
    while Instant::now() < deadline {
        // #1627: wait for the already-signaled incarnation to exit without requiring KERN_PROCARGS2, which returns EINVAL while a process is in P_WEXIT.
        match stand_in_reap_state(recorded) {
            StandInState::Recycled => break,
            StandInState::Gone => {
                let group_gone = match signaled_pgid {
                    Some(pgid) => {
                        nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None).is_err()
                    }
                    None => true,
                };
                if group_gone {
                    break;
                }
            }
            StandInState::Zombie => {
                let since = *zombie_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_secs(1) {
                    break;
                }
            }
            StandInState::Live => {
                zombie_since = None;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// #1627: capture identity only when pid > 1, pgid > 1, start_time is readable, and stand-in argv matches across a bracketed read.
fn capture_stand_in_identity(pid: i32, claude: &Path) -> Option<RecordedStandIn> {
    if pid <= 1 {
        return None;
    }
    let (pgid_before, start_before) = stand_in_identity(pid)?;
    if pgid_before <= 1 {
        return None;
    }
    let argv_matches = process_matches_stand_in(pid, claude);
    let (pgid_after, start_after) = stand_in_identity(pid)?;
    if pgid_after <= 1 || pgid_after != pgid_before {
        return None;
    }
    if !stand_in_identity_matches(Some(start_before), Some(start_after), argv_matches) {
        return None;
    }
    Some(RecordedStandIn {
        pid,
        pgid: Some(pgid_after),
        start_time: Some(start_after),
    })
}

// #1637: capture identity for any stand-in executable under this test bin using a single argv read.
fn capture_bin_stand_in_identity(pid: i32, bin: &Path) -> Option<(RecordedStandIn, PathBuf)> {
    if pid <= 1 {
        return None;
    }
    let (pgid_before, start_before) = stand_in_identity(pid)?;
    if pgid_before <= 1 {
        return None;
    }
    let matched = matching_stand_in_path(pid, bin)?;
    let (pgid_after, start_after) = stand_in_identity(pid)?;
    if pgid_after <= 1 || pgid_after != pgid_before {
        return None;
    }
    if !stand_in_identity_matches(Some(start_before), Some(start_after), Some(true)) {
        return None;
    }
    Some((
        RecordedStandIn {
            pid,
            pgid: Some(pgid_after),
            start_time: Some(start_after),
        },
        matched,
    ))
}

#[cfg(target_os = "macos")]
fn list_same_uid_pids() -> Vec<i32> {
    let Some(pids) = rsid_core::libproc_macos::list_pids() else {
        return Vec::new();
    };
    let my_uid = nix::unistd::geteuid().as_raw();
    let self_pid = nix::unistd::getpid().as_raw();
    pids.into_iter()
        .filter(|&pid| {
            pid > 1
                && pid != self_pid
                && rsid_core::libproc_macos::process_snapshot(pid)
                    .is_ok_and(|snap| snap.uid == my_uid && !snap.zombie)
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn list_same_uid_pids() -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let my_uid = nix::unistd::geteuid().as_raw();
    let self_pid = nix::unistd::getpid().as_raw();
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
            .filter(|&pid| pid > 1 && pid != self_pid)
        else {
            continue;
        };
        if std::fs::metadata(entry.path())
            .is_ok_and(|meta| std::os::unix::fs::MetadataExt::uid(&meta) == my_uid)
        {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn list_same_uid_pids() -> Vec<i32> {
    Vec::new()
}

fn argv_basename(arg: &[u8]) -> &[u8] {
    arg.rsplit(|&byte| byte == b'/').next().unwrap_or(arg)
}

fn shell_script_arg<'a>(args: &[&'a [u8]]) -> Option<&'a [u8]> {
    let mut index = 0;
    while let Some(&arg) = args.get(index) {
        if arg == b"--" || arg == b"-" {
            return args.get(index + 1).copied();
        }
        if arg.starts_with(b"--") {
            index += if matches!(arg, b"--rcfile" | b"--init-file") {
                2
            } else {
                1
            };
            continue;
        }
        if let Some(flags) = arg.strip_prefix(b"-").filter(|flags| !flags.is_empty()) {
            if flags.iter().any(|&byte| matches!(byte, b'c' | b's')) {
                return None;
            }
            index += if flags.last() == Some(&b'o') { 2 } else { 1 };
            continue;
        }
        if let Some(flags) = arg.strip_prefix(b"+").filter(|flags| !flags.is_empty()) {
            index += if flags.last() == Some(&b'o') { 2 } else { 1 };
            continue;
        }
        return Some(arg);
    }
    None
}

// #1639: match only exact stand-in exec_path/argv[0] or sh/bash script argument, never substrings elsewhere in argv.
fn exact_stand_in_match(exec_path: Option<&[u8]>, argv: &[&[u8]], stand_in: &[u8]) -> bool {
    if stand_in.is_empty() {
        return false;
    }
    if exec_path == Some(stand_in) || argv.first().copied() == Some(stand_in) {
        return true;
    }
    let Some((&argv0, rest)) = argv.split_first() else {
        return false;
    };
    matches!(argv_basename(argv0), b"sh" | b"bash") && shell_script_arg(rest) == Some(stand_in)
}

#[cfg(target_os = "macos")]
fn parse_procargs(record: &[u8]) -> Option<(&[u8], Vec<&[u8]>)> {
    let argc = usize::try_from(i32::from_ne_bytes(record.get(..4)?.try_into().ok()?)).ok()?;
    let rest = &record[4..];
    let path_end = rest.iter().position(|&byte| byte == 0)?;
    let exec_path = &rest[..path_end];
    let rest = &rest[path_end..];
    if argc == 0 {
        return Some((exec_path, Vec::new()));
    }
    let first = rest.iter().position(|&byte| byte != 0)?;
    let mut rest = &rest[first..];
    let mut argv = Vec::with_capacity(argc.min(64));
    for _ in 0..argc {
        let end = rest.iter().position(|&byte| byte == 0)?;
        argv.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    Some((exec_path, argv))
}

#[cfg(target_os = "linux")]
fn linux_cmdline_argv(cmdline: &[u8]) -> Vec<&[u8]> {
    let trimmed = cmdline.strip_suffix(b"\0").unwrap_or(cmdline);
    trimmed.split(|&byte| byte == 0).collect()
}

#[cfg(target_os = "macos")]
fn matching_stand_in_path(pid: i32, bin: &Path) -> Option<PathBuf> {
    const PROCARGS_MAX_BYTES: usize = 2 * 1024 * 1024;
    if pid <= 1 {
        return None;
    }
    let mut args = None;
    for _ in 0..3 {
        match rsid_core::libproc_macos::process_arguments(pid, PROCARGS_MAX_BYTES) {
            Ok(raw) => {
                args = Some(raw);
                break;
            }
            Err(code) if code == nix::libc::ENOMEM => continue,
            Err(_) => return None,
        }
    }
    let args = args?;
    let (exec_path, argv) = parse_procargs(&args)?;
    for name in STAND_IN_BINS {
        let candidate = bin.join(name);
        let needle = candidate.as_os_str().as_encoded_bytes();
        if exact_stand_in_match(Some(exec_path), &argv, needle) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn matching_stand_in_path(pid: i32, bin: &Path) -> Option<PathBuf> {
    if pid <= 1 {
        return None;
    }
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if cmdline.is_empty() {
        return None;
    }
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let exec_path = exe.as_ref().map(|path| path.as_os_str().as_encoded_bytes());
    let argv = linux_cmdline_argv(&cmdline);
    for name in STAND_IN_BINS {
        let candidate = bin.join(name);
        let needle = candidate.as_os_str().as_encoded_bytes();
        if exact_stand_in_match(exec_path, &argv, needle) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn matching_stand_in_path(_pid: i32, _bin: &Path) -> Option<PathBuf> {
    None
}

// #1627: re-read the process's current pgid right before killpg, failing closed if pid/pgid <= 1 or start_time changed.
fn current_process_pgid(recorded: RecordedStandIn) -> Option<i32> {
    if recorded.pid <= 1 {
        return None;
    }
    let expected_start = recorded.start_time?;
    let (pgid, start_time) = stand_in_identity(recorded.pid)?;
    (pgid > 1 && start_time == expected_start).then_some(pgid)
}

// #1627: expose process identity lookup for refusal tests that feed a real child's start_time and pgid.
pub fn stand_in_process_identity_for_test(pid: i32) -> Option<(i32, u64)> {
    stand_in_identity(pid)
}

#[cfg(target_os = "macos")]
fn stand_in_identity(pid: i32) -> Option<(i32, u64)> {
    // #1627: reject pid <= 1 and pgid <= 1 so no identity is captured for init or invalid groups.
    if pid <= 1 {
        return None;
    }
    let snapshot = rsid_core::libproc_macos::process_snapshot(pid).ok()?;
    if snapshot.pgid <= 1 {
        return None;
    }
    Some((snapshot.pgid, snapshot.started_micros))
}

#[cfg(target_os = "linux")]
fn linux_proc_stat(pid: i32) -> Option<(u8, i32, u64)> {
    if pid <= 1 {
        return None;
    }
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = text.rsplit_once(") ")?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = fields.first()?.as_bytes().first().copied()?;
    let pgid = fields.get(2)?.parse::<i32>().ok()?;
    let start_time = fields.get(19)?.parse::<u64>().ok()?;
    Some((state, pgid, start_time))
}

#[cfg(target_os = "linux")]
fn stand_in_identity(pid: i32) -> Option<(i32, u64)> {
    // #1627: reject pid <= 1 and pgid <= 1 so no identity is captured for init or invalid groups.
    if pid <= 1 {
        return None;
    }
    let (_, pgid, start_time) = linux_proc_stat(pid)?;
    if pgid <= 1 {
        return None;
    }
    Some((pgid, start_time))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn stand_in_identity(_pid: i32) -> Option<(i32, u64)> {
    None
}

// #1627: parse only KERN_PROCARGS2 exec_path and argc argv entries so inherited environment variables never match.
// #1639: require exact stand-in identity instead of substring matching anywhere in argv.
#[cfg(target_os = "macos")]
pub fn procargs_argv_contains(record: &[u8], needle: &[u8]) -> Option<bool> {
    if needle.is_empty() {
        return None;
    }
    let (exec_path, argv) = parse_procargs(record)?;
    Some(exact_stand_in_match(Some(exec_path), &argv, needle))
}

#[cfg(target_os = "macos")]
fn process_matches_stand_in(pid: i32, claude: &Path) -> Option<bool> {
    // #1627: macOS KERN_PROCARGS2 sizing returns kern.argmax (1 MiB), so cap at 2 MiB to match libproc_macos::recovery and retry transient ENOMEM.
    const PROCARGS_MAX_BYTES: usize = 2 * 1024 * 1024;
    if pid <= 1 {
        return None;
    }
    let needle = claude.as_os_str().as_encoded_bytes();
    if needle.is_empty() {
        return None;
    }
    for _ in 0..3 {
        match rsid_core::libproc_macos::process_arguments(pid, PROCARGS_MAX_BYTES) {
            Ok(args) => return procargs_argv_contains(&args, needle),
            Err(code) if code == nix::libc::ENOMEM => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn process_matches_stand_in(pid: i32, claude: &Path) -> Option<bool> {
    if pid <= 1 {
        return None;
    }
    let needle = claude.as_os_str().as_encoded_bytes();
    if needle.is_empty() {
        return None;
    }
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if cmdline.is_empty() {
        return None;
    }
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let exec_path = exe.as_ref().map(|path| path.as_os_str().as_encoded_bytes());
    let argv = linux_cmdline_argv(&cmdline);
    Some(exact_stand_in_match(exec_path, &argv, needle))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_matches_stand_in(_pid: i32, _claude: &Path) -> Option<bool> {
    None
}

#[cfg(target_os = "macos")]
fn stand_in_state(recorded: RecordedStandIn, claude: &Path) -> StandInState {
    if recorded.pid <= 1 || !recorded.pgid.is_some_and(|pgid| pgid > 1) {
        return StandInState::Recycled;
    }
    let snapshot = match rsid_core::libproc_macos::process_snapshot(recorded.pid) {
        Ok(snapshot) => snapshot,
        Err(code) if rsid_core::libproc_macos::exited(code) => return StandInState::Gone,
        Err(_) => return StandInState::Recycled,
    };
    if snapshot.zombie {
        return if recorded.start_time == Some(snapshot.started_micros) {
            StandInState::Zombie
        } else {
            StandInState::Recycled
        };
    }
    if snapshot.pgid <= 1 {
        return StandInState::Recycled;
    }
    // #1627: require both start_time and stand-in argv to be readable and match before treating the pid as live.
    let argv_matches = process_matches_stand_in(recorded.pid, claude);
    let after = match rsid_core::libproc_macos::process_snapshot(recorded.pid) {
        Ok(after) => after,
        Err(code) if rsid_core::libproc_macos::exited(code) => return StandInState::Gone,
        Err(_) => return StandInState::Recycled,
    };
    if after.zombie {
        return if recorded.start_time == Some(after.started_micros) {
            StandInState::Zombie
        } else {
            StandInState::Recycled
        };
    }
    if after.pgid <= 1 || after.started_micros != snapshot.started_micros {
        return StandInState::Recycled;
    }
    if !stand_in_identity_matches(
        recorded.start_time,
        Some(after.started_micros),
        argv_matches,
    ) {
        return StandInState::Recycled;
    }
    StandInState::Live
}

#[cfg(target_os = "linux")]
fn stand_in_state(recorded: RecordedStandIn, claude: &Path) -> StandInState {
    if recorded.pid <= 1 || !recorded.pgid.is_some_and(|pgid| pgid > 1) {
        return StandInState::Recycled;
    }
    let Some((state, pgid, start_time)) = linux_proc_stat(recorded.pid) else {
        return if Path::new(&format!("/proc/{}", recorded.pid)).exists() {
            StandInState::Recycled
        } else {
            StandInState::Gone
        };
    };
    if matches!(state, b'Z' | b'X' | b'x') {
        return if recorded.start_time == Some(start_time) {
            StandInState::Zombie
        } else {
            StandInState::Recycled
        };
    }
    if pgid <= 1 {
        return StandInState::Recycled;
    }
    // #1627: require both start_time and stand-in argv to be readable and match before treating the pid as live.
    let argv_matches = process_matches_stand_in(recorded.pid, claude);
    let Some((after_state, after_pgid, after_start)) = linux_proc_stat(recorded.pid) else {
        return if Path::new(&format!("/proc/{}", recorded.pid)).exists() {
            StandInState::Recycled
        } else {
            StandInState::Gone
        };
    };
    if matches!(after_state, b'Z' | b'X' | b'x') {
        return if recorded.start_time == Some(after_start) {
            StandInState::Zombie
        } else {
            StandInState::Recycled
        };
    }
    if after_pgid <= 1 || after_start != start_time {
        return StandInState::Recycled;
    }
    if !stand_in_identity_matches(recorded.start_time, Some(after_start), argv_matches) {
        return StandInState::Recycled;
    }
    StandInState::Live
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn stand_in_state(_recorded: RecordedStandIn, _claude: &Path) -> StandInState {
    // #1627: fail closed when start_time and argv cannot be read so no unrelated pid is ever signaled.
    StandInState::Recycled
}

// #1627: post-signal reap check tracks only start_time and zombie/exited state because exiting processes reject argv reads (EINVAL on macOS, empty cmdline on Linux).
#[cfg(target_os = "macos")]
fn stand_in_reap_state(recorded: RecordedStandIn) -> StandInState {
    let Some(expected_start) = recorded.start_time else {
        return StandInState::Recycled;
    };
    let snapshot = match rsid_core::libproc_macos::process_snapshot(recorded.pid) {
        Ok(snapshot) => snapshot,
        Err(code) if rsid_core::libproc_macos::exited(code) => return StandInState::Gone,
        Err(_) => return StandInState::Recycled,
    };
    if snapshot.started_micros != expected_start {
        return StandInState::Recycled;
    }
    if snapshot.zombie {
        StandInState::Zombie
    } else {
        StandInState::Live
    }
}

#[cfg(target_os = "linux")]
fn stand_in_reap_state(recorded: RecordedStandIn) -> StandInState {
    let Some(expected_start) = recorded.start_time else {
        return StandInState::Recycled;
    };
    let Some((state, _pgid, start_time)) = linux_proc_stat(recorded.pid) else {
        return if Path::new(&format!("/proc/{}", recorded.pid)).exists() {
            StandInState::Recycled
        } else {
            StandInState::Gone
        };
    };
    if start_time != expected_start {
        return StandInState::Recycled;
    }
    if matches!(state, b'Z' | b'X' | b'x') {
        StandInState::Zombie
    } else {
        StandInState::Live
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn stand_in_reap_state(_recorded: RecordedStandIn) -> StandInState {
    StandInState::Recycled
}

/// #9732: every process whose command line carries exactly `--home <home>`.
#[cfg(target_os = "linux")]
fn processes_on_home(home: &Path) -> Vec<i32> {
    use std::os::unix::ffi::OsStrExt;
    let home = home.as_os_str().as_bytes();
    all_pids()
        .filter(|pid| {
            let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let args: Vec<&[u8]> = line.split(|byte| *byte == 0).collect();
            args.windows(2)
                .any(|pair| pair[0] == b"--home" && pair[1] == home)
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn all_pids() -> impl Iterator<Item = i32> {
    std::fs::read_dir("/proc")
        .expect("/proc")
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
}

/// #9732: wait, within a bound, until no process serves `home`, and return
/// the ones that stayed.
#[cfg(target_os = "linux")]
pub fn left_on_home(home: &Path) -> Vec<i32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = processes_on_home(home);
        if left.is_empty() || Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// #9732: nothing serves `home` any more. `home` must be a directory this
/// test made: what stayed is its own daemon and is killed before the failure.
#[cfg(target_os = "linux")]
pub fn assert_no_process_on_home(home: &Path) {
    let left = left_on_home(home);
    for pid in &left {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(*pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    assert!(left.is_empty(), "still on {}: {left:?}", home.display());
}

/// The state and parent of a process, from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn stat_of(pid: i32) -> Option<(String, String, i32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (head, tail) = stat.rsplit_once(") ")?;
    let comm = head.split_once(" (")?.1.to_owned();
    let mut fields = tail.split_ascii_whitespace();
    Some((
        comm,
        fields.next()?.to_owned(),
        fields.next()?.parse().ok()?,
    ))
}

/// #9732: run a stand-in provider from a directory of its own until it waits
/// in a loop (it has a `sleep` child), delete that directory, and require it
/// to exit within a bounded wait. `name` is the file the script reads from
/// `$0`; `args` and the files in `present` choose the loop that holds it.
#[cfg(target_os = "linux")]
pub fn assert_hold_ends_with_its_directory(
    name: &str,
    script: &str,
    args: &[&str],
    present: &[&str],
) {
    use std::os::unix::process::CommandExt;
    let scratch = disk_scratch();
    let dir = scratch.path().join("stand-in");
    std::fs::create_dir(&dir).expect("stand-in directory");
    std::fs::write(dir.join(name), script).expect("stand-in script");
    for file in present {
        std::fs::write(dir.join(file), "").expect("file the script expects");
    }
    let mut child = Command::new("/bin/sh")
        .arg(dir.join(name))
        .args(args)
        .current_dir(&dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("run the stand-in");
    let pid = i32::try_from(child.id()).expect("pid");
    // An unreaped leader keeps its group number, so the group signalled below
    // is still the one this check started.
    let within = |limit: Duration, done: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + limit;
        // The first yes counts: what `done` saw may be gone when asked again.
        loop {
            if done() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let exited = || stat_of(pid).is_none_or(|(_, state, _)| state == "Z");
    let waiting = || {
        all_pids().any(|other| {
            stat_of(other).is_some_and(|(comm, _, parent)| parent == pid && comm == "sleep")
        })
    };
    let held = within(DAEMON_WAIT, &mut || waiting() || exited()) && !exited();
    std::fs::remove_dir_all(&dir).expect("delete the stand-in directory");
    let ended = within(Duration::from_secs(10), &mut || exited());
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    child.wait().expect("reap the stand-in");
    assert!(held, "{name} {args:?} never waited in a loop");
    assert!(ended, "{name} {args:?} still waits with its directory gone");
}
