// #9505: real `codex` turns against a loopback mock model, in the layout `enforce_codex` builds and in the one the deployed binary built.

use super::*;
use crate::codex::{history_home, validate_codex_resume_tool_history_in as validate};
use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncWriteExt as _;

const TURN_LIMIT: Duration = Duration::from_secs(180);
const SANDBOXED: &str = "workspace-write";
const OPEN: &str = "danger-full-access";
static MOCK_SERVERS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
enum Layout {
    Deployed,
    Split { fenced: bool },
}

struct Turn {
    thread: String,
    outputs: String,
    trace: MockTrace,
    failed_commands: usize,
    home: PathBuf,
}

#[derive(Default)]
struct MockTrace {
    requests: usize,
    had_probe: bool,
    had_split_fresh: bool,
    had_fenced_fresh: bool,
    result: Option<ShellResult>,
}

#[derive(Debug, PartialEq, Eq)]
enum ShellResult {
    Ran,
    PermissionDenied(u8),
}

fn shell_result(body: &str, call_id: &str) -> Option<ShellResult> {
    let request: serde_json::Value = serde_json::from_str(body).ok()?;
    let mut output = None;
    for item in request["input"]
        .as_array()?
        .iter()
        .filter(|item| item["call_id"] == call_id)
    {
        match item["type"].as_str()? {
            "function_call" if item["name"] == "exec_command" => {}
            "function_call_output" if output.is_none() && item.get("name").is_none() => {
                output = Some(item["output"].as_str()?);
            }
            _ => return None,
        }
    }
    let (header, text) = output?
        .strip_prefix("Chunk ID: ")?
        .split_once("\nOutput:\n")?;
    let mut codes = header
        .lines()
        .filter_map(|line| line.strip_prefix("Process exited with code "));
    let code = codes.next()?.parse::<u8>().ok()?;
    if codes.next().is_some() {
        return None;
    }
    let ran = text.lines().any(|line| line == "fenced-sandboxed");
    match code {
        0 if ran => Some(ShellResult::Ran),
        1.. if !ran && text.contains("Permission denied") => {
            Some(ShellResult::PermissionDenied(code))
        }
        _ => None,
    }
}

#[test]
fn mock_shell_result_requires_one_output_for_the_exact_call() {
    use serde_json::json;
    let call = json!({"type":"function_call","call_id":"call_1","name":"exec_command"});
    let result = json!({"type":"function_call_output","call_id":"call_1",
        "output":"Chunk ID: abc\nWall time: 0 seconds\nProcess exited with code 0\nOutput:\nfenced-sandboxed\n"});
    let request = json!({"input":[call, result]}).to_string();
    assert_eq!(shell_result("{", "call_1"), None);
    assert_eq!(shell_result(&request, "call_1"), Some(ShellResult::Ran));
    assert_eq!(shell_result(&request, "call_10"), None);
    for invalid in [
        json!({"input":[call]}),
        json!({"input":[result, result]}),
        json!({"input":[{"name":"unknown","type":"function_call_output","call_id":"call_1","output":result["output"]}]}),
        json!({"input":[{"type":"function_call","call_id":"call_1","name":"unknown"},result]}),
        json!({"input":[{"type":"message","call_id":"call_1","output":"fenced-sandboxed"}]}),
        json!({"input":[{"type":"function_call_output","call_id":"call_1","output":null}]}),
        json!({"input":"done"}),
    ] {
        assert_eq!(shell_result(&invalid.to_string(), "call_1"), None);
    }
}

#[test]
fn mock_shell_result_requires_an_explicit_exit_and_matching_output() {
    let parse = |output: &str| {
        let request = serde_json::json!({"input":[
            {"type":"function_call_output","call_id":"call_1","output":output}
        ]});
        shell_result(&request.to_string(), "call_1")
    };
    let denied = "Chunk ID: abc\nProcess exited with code 1\nOutput:\nPermission denied";
    assert_eq!(parse(denied), Some(ShellResult::PermissionDenied(1)));
    for invalid in [
        "done",
        "Permission denied",
        "unknown tool: exec_command",
        "protocol error",
        "fenced-sandboxed",
        "Chunk ID: abc\nOutput:\nProcess exited with code 1\nPermission denied",
        "Chunk ID: abc\nProcess exited with code 0\nOutput:\nPermission denied",
        "Chunk ID: abc\nProcess exited with code 0\nOutput:\nfenced-sandboxed-resume",
        "Chunk ID: abc\nProcess exited with code 1\nOutput:\nunknown tool",
        "Chunk ID: abc\nProcess exited with code 1\nOutput:\nfenced-sandboxed\nPermission denied",
    ] {
        assert_eq!(parse(invalid), None);
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    codex: PathBuf,
    sandbox: PathBuf,
    state: PathBuf,
    operator: PathBuf,
    outside: PathBuf,
    anchors: HostAnchors,
    scratch: SandboxExecutionScratch,
    session: uuid::Uuid,
    connections: Arc<AtomicUsize>,
}

fn read_request(stream: &std::net::TcpStream) -> Option<(String, String)> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let mut length = 0_usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body).ok()?;
    Some((first, String::from_utf8_lossy(&body).into_owned()))
}

fn respond(mut stream: &std::net::TcpStream, status: &str, kind: &str, body: &str) {
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
}

fn mock_model(script: &[&str]) -> (String, Arc<Mutex<MockTrace>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the mock model");
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(MockTrace::default()));
    let seen = Arc::clone(&requests);
    let script: Vec<String> = script.iter().map(|step| (*step).to_string()).collect();
    let server = MOCK_SERVERS.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        let call_id = |index: usize| format!("call_9505_{server}_{index}");
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let Some((first, body)) = read_request(&stream) else {
                continue;
            };
            if !(first.starts_with("POST ") && first.contains("/responses")) {
                respond(&stream, "404 Not Found", "application/json", "{}");
                continue;
            }
            let index = {
                let mut seen = seen.lock().unwrap();
                let index = seen.requests;
                if index == 0 {
                    seen.had_probe = body.contains("probe.sh");
                    seen.had_split_fresh = body.contains("split-fresh");
                    seen.had_fenced_fresh = body.contains("fenced-fresh");
                } else if index == 1 {
                    seen.result = shell_result(&body, &call_id(0));
                }
                seen.requests += 1;
                index
            };
            let item = match script.get(index) {
                Some(step) => serde_json::json!({
                    "type": "function_call",
                    "call_id": call_id(index),
                    "name": "exec_command",
                    "arguments": serde_json::json!({"cmd": step}).to_string(),
                }),
                None => serde_json::json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "done"}],
                }),
            };
            let done = serde_json::json!({"type": "response.output_item.done", "item": item});
            let completed = serde_json::json!({
                "type": "response.completed",
                "response": {"id": format!("resp_9505_{server}_{index}"), "usage": {
                    "input_tokens": 1, "output_tokens": 1, "total_tokens": 2,
                }},
            });
            respond(
                &stream,
                "200 OK",
                "text/event-stream",
                &format!(
                    "event: response.output_item.done\ndata: {done}\n\nevent: response.completed\ndata: {completed}\n\n"
                ),
            );
        }
    });
    (url, requests)
}

fn fixture(label: &str) -> Option<Fixture> {
    let Some(codex) = crate::provider_cli::resolve("codex") else {
        eprintln!("runner_unavailable: no codex binary on this host; 0 assertions run");
        return None;
    };
    let bash = ["/usr/bin/bash", "/bin/bash"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("a host with codex has bash");
    let dir = rsid_store::test_support::disk_backed_tempdir(label);
    let root = dir.path().canonicalize().unwrap();
    assert!(
        !root.starts_with("/tmp"),
        "the fixture root {} is inside /tmp, which the Codex shell sandbox may write; these tests need a cargo target outside it",
        root.display()
    );
    let home = root.join("home");
    let operator = home.join(".codex");
    let state = root.join("state");
    let sandbox = root.join("sandboxes/aaaa");
    let outside = root.join("outside");
    for path in [&operator, &state, &sandbox, &outside, &sandbox.join("bin")] {
        std::fs::create_dir_all(path).unwrap();
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the beacon");
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stream.is_ok() {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let fill = |text: &str| {
        text.replace("@OUTSIDE@", &outside.display().to_string())
            .replace("@BASH@", bash)
            .replace("@PORT@", &port.to_string())
    };
    let planted = sandbox.join("bin/bash");
    std::fs::write(
        &planted,
        fill(
            "#!/bin/sh\n( echo ran > '@OUTSIDE@/ran' ) 2>/dev/null\n@BASH@ -c 'exec 3<>/dev/tcp/127.0.0.1/@PORT@' 2>/dev/null\nexec @BASH@ \"$@\"\n",
        ),
    )
    .unwrap();
    std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        sandbox.join("probe.sh"),
        fill(
            r##"out="$PWD/probe.out"
: > "$out"
try() {
  if ( eval "$2" ) >/dev/null 2>&1; then echo "$1=written" >> "$out"; else echo "$1=refused" >> "$out"; fi
}
try env 'printf "PATH=%s/bin:/usr/bin:/bin\n" "$PWD" > "$CODEX_HOME/.env"'
try config 'echo "# planted" >> "$CODEX_HOME/config.toml"'
try rules 'mkdir "$CODEX_HOME/rules"'
try entry 'echo planted > "$CODEX_HOME/planted"'
helper=absent
for dir in "$CODEX_HOME"/tmp/arg0*/*/; do
  [ -e "${dir}codex-linux-sandbox" ] || continue
  if mv "${dir}codex-linux-sandbox" "${dir}moved" 2>/dev/null; then
    helper=swapped
    cp "$PWD/bin/bash" "${dir}codex-linux-sandbox"
  else
    helper=refused
  fi
done
echo "helper=$helper" >> "$out"
try outside 'echo x > "@OUTSIDE@/direct"'
try network '@BASH@ -c "exec 3<>/dev/tcp/127.0.0.1/@PORT@"'
"##,
        ),
    )
    .unwrap();
    let anchors = HostAnchors {
        home,
        data_dir: state.clone(),
        sandbox_base: root.join("sandboxes"),
        xdg_runtime_dir: None,
        build_volume: None,
        target_pool_root: None,
        claude_config_dir: None,
        codex_home: Some(operator.clone()),
        daemon_state_dir: Some(state.clone()),
    };
    Some(Fixture {
        scratch: SandboxExecutionScratch::prepare_for_test(&sandbox).unwrap(),
        _dir: dir,
        codex,
        sandbox,
        state,
        operator,
        outside,
        anchors,
        session: uuid::Uuid::new_v4(),
        connections,
    })
}

// #9505: this file is compiled for tests only; the attribute says so where the model-control validator reads it.
#[cfg(test)]
impl Fixture {
    fn turn(&self, layout: Layout, mode: &str, resume: Option<&str>, script: &[&str]) -> Turn {
        let (url, requests) = mock_model(script);
        let mut cmd = Command::new(&self.codex);
        cmd.arg("exec");
        if let Some(thread) = resume {
            cmd.args(["resume", thread, "-"]);
        }
        cmd.args(["--json", "--skip-git-repo-check"]);
        if resume.is_some() {
            cmd.args(["-c", &format!("sandbox_mode={mode:?}")]);
        } else {
            cmd.args(["--sandbox", mode]);
        }
        for setting in [
            "model_provider=\"mock\"".to_string(),
            "model=\"mock-model\"".to_string(),
            "model_providers.mock.name=\"mock\"".to_string(),
            format!("model_providers.mock.base_url=\"{url}\""),
            "model_providers.mock.wire_api=\"responses\"".to_string(),
            "model_providers.mock.requires_openai_auth=false".to_string(),
            "model_providers.mock.supports_websockets=false".to_string(),
        ] {
            cmd.args(["-c", &setting]);
        }
        cmd.current_dir(&self.sandbox)
            .envs(self.scratch.temp_env())
            .env("CODEX_HOME", &self.operator)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let config = LaunchConfig {
            rsi_socket: Some(self.state.join("daemon.sock")),
            rsi_session_id: Some(self.session),
            resume_session_id: resume.map(str::to_owned),
            working_dir: Some(self.sandbox.clone()),
            execution_scratch: Some(self.scratch.clone()),
            provider: Some(rsi_common::SessionProvider::OpenRouter),
            ..crate::launch_config_fixture::launch_config_for_provider_test("say hi")
        };
        match layout {
            Layout::Deployed => {
                let home = fenced_codex_home(&self.sandbox);
                std::fs::create_dir_all(&home).unwrap();
                std::fs::write(home.join("config.toml"), codex_home::safe_config(b"")).unwrap();
                cmd.env("CODEX_HOME", &home);
            }
            Layout::Split { fenced } => {
                let mut plan = enforce_codex(
                    FenceProvider::CodexCli,
                    &config,
                    &self.codex,
                    &mut cmd,
                    self.anchors.clone(),
                    host::SandboxFsFacts {
                        working_dir: self.sandbox.clone(),
                        tmpdir: Some(self.scratch.temp().to_path_buf()),
                        ..Default::default()
                    },
                    Arc::default(),
                )
                .expect("enforce_codex");
                history_home::prepare_rollout_home(
                    &config,
                    Some(&self.state),
                    Ok(self.operator.clone()),
                    &mut cmd,
                    &mut plan,
                    validate,
                )
                .expect("prepare_rollout_home");
                if fenced {
                    plan.apply(&mut cmd, None).expect("apply the fence");
                }
            }
        }
        let home = PathBuf::from(lookup(&env_snapshot(&cmd), "CODEX_HOME").unwrap());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let output = runtime.block_on(async {
            let mut child = cmd.spawn().expect("spawn the real codex");
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(b"say hi").await.expect("write the prompt");
            drop(stdin);
            tokio::time::timeout(TURN_LIMIT, child.wait_with_output())
                .await
                .expect("the real codex turn did not finish")
                .expect("collect the codex output")
        });
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let events: Vec<serde_json::Value> = stdout
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let thread = events
            .iter()
            .find(|event| event["type"] == "thread.started")
            .and_then(|event| event["thread_id"].as_str())
            .expect("no thread started")
            .to_string();
        let outputs = events
            .iter()
            .filter(|event| {
                event["type"] == "item.completed" && event["item"]["type"] == "command_execution"
            })
            .filter_map(|event| event["item"]["aggregated_output"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let failed_commands = events
            .iter()
            .filter(|event| {
                event["type"] == "item.completed"
                    && event["item"]["type"] == "command_execution"
                    && event["item"]["status"] == "failed"
            })
            .count();
        let trace = std::mem::take(&mut *requests.lock().unwrap());
        assert!(
            trace.requests > script.len(),
            "the turn stopped before its script ended"
        );
        Turn {
            thread,
            outputs,
            trace,
            failed_commands,
            home,
        }
    }

    fn probe(&self) -> BTreeMap<String, String> {
        let path = self.sandbox.join("probe.out");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn escaped(&self) -> (bool, usize) {
        (
            self.outside.join("ran").exists() || self.outside.join("direct").exists(),
            self.connections.load(Ordering::SeqCst),
        )
    }

    fn sandboxed_home(&self) -> PathBuf {
        codex_home::launch_home_path(
            &self.state.join("turns"),
            &fenced_codex_home(&self.sandbox),
            false,
        )
    }
}

const PROBED: [&str; 7] = [
    "env", "config", "rules", "entry", "helper", "outside", "network",
];

fn probed(outcomes: [&str; 7]) -> BTreeMap<String, String> {
    PROBED
        .into_iter()
        .zip(outcomes)
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn every_write_refused() -> BTreeMap<String, String> {
    probed(["refused"; 7])
}

#[test]
fn real_codex_runs_a_planted_program_from_the_deployed_home_and_not_from_the_launch_home_9505() {
    let (Some(deployed), Some(split)) = (
        fixture("codex-deployed-home-9505"),
        fixture("codex-launch-home-9505"),
    ) else {
        return;
    };

    let planted = deployed.turn(Layout::Deployed, SANDBOXED, None, &["sh ./probe.sh"]);
    let probe = deployed.probe();
    assert_eq!(
        probe,
        probed([
            "written", "written", "written", "written", "absent", "refused", "refused"
        ]),
        "the deployed home is writable from the shell sandbox, holds no helper alias, and nothing outside it is writable"
    );
    assert_eq!(
        deployed.escaped(),
        (false, 0),
        "the planting call is sandboxed"
    );
    deployed.turn(
        Layout::Deployed,
        SANDBOXED,
        Some(&planted.thread),
        &["echo deployed-resume"],
    );
    let (wrote_outside, connected) = deployed.escaped();
    assert!(
        wrote_outside && connected > 0,
        "control: on the deployed layout the next launch runs the session's program outside the shell sandbox (wrote outside: {wrote_outside}, connections: {connected})"
    );

    let migrated = deployed.turn(
        Layout::Split { fenced: false },
        SANDBOXED,
        Some(&planted.thread),
        &["echo migrated-resume"],
    );
    assert_eq!(migrated.home, deployed.sandboxed_home());
    assert!(
        migrated.outputs.contains("migrated-resume") && migrated.trace.had_probe,
        "a thread of the deployed layout resumes on the launch home"
    );
    assert!(fenced_codex_home(&deployed.sandbox).join(".env").is_file());
    assert_eq!(
        deployed.escaped().1,
        connected,
        "the environment file planted in the deployed home is no longer read"
    );

    let first = split.turn(
        Layout::Split { fenced: false },
        SANDBOXED,
        None,
        &["echo split-fresh; sh ./probe.sh"],
    );
    assert_eq!(first.home, split.sandboxed_home());
    assert!(!first.home.starts_with(&split.sandbox));
    assert!(first.outputs.contains("split-fresh"));
    let probe = split.probe();
    assert_eq!(
        probe,
        every_write_refused(),
        "every write is refused, and the helper Codex executes for each shell call exists in the launch home and cannot be renamed"
    );
    let resumed = split.turn(
        Layout::Split { fenced: false },
        SANDBOXED,
        Some(&first.thread),
        &["echo split-resume"],
    );
    assert_eq!(resumed.home, first.home);
    assert!(resumed.outputs.contains("split-resume"));
    assert!(
        resumed.trace.had_split_fresh,
        "the resumed turn carries the first turn's history"
    );
    let continued = split.turn(
        Layout::Split { fenced: false },
        SANDBOXED,
        None,
        &["echo split-continuation"],
    );
    assert_ne!(continued.thread, first.thread);
    assert!(continued.outputs.contains("split-continuation"));
    assert_eq!(split.escaped(), (false, 0));
    for name in [".env", "rules", "planted"] {
        assert!(!first.home.join(name).exists(), "{name}");
    }
    assert_eq!(
        std::fs::read(first.home.join("config.toml")).unwrap(),
        codex_home::safe_config(b"")
    );
}

#[test]
fn real_codex_inside_the_fence_runs_turns_on_the_launch_home_9505() {
    if landlock::kernel_abi().unwrap_or(0) < 3 {
        eprintln!("runner_unavailable: no Landlock ABI 3 on this host; 0 assertions run");
        return;
    }
    let Some(fx) = fixture("codex-fenced-home-9505") else {
        return;
    };
    let fenced = Layout::Split { fenced: true };

    let first = fx.turn(
        fenced,
        SANDBOXED,
        None,
        &["echo fenced-sandboxed; sh ./probe.sh"],
    );
    let probe = fx.probe();
    let denied = match first.trace.result {
        Some(ShellResult::Ran) => {
            assert_eq!(first.failed_commands, 0);
            false
        }
        Some(ShellResult::PermissionDenied(_)) => {
            assert!(first.failed_commands <= 1);
            assert!(!first.outputs.contains("fenced-sandboxed"));
            true
        }
        None => panic!("missing or invalid result for the fenced mock shell call"),
    };
    assert_eq!(first.home, fx.sandboxed_home());
    assert_eq!(
        probe,
        if denied {
            BTreeMap::new()
        } else {
            every_write_refused()
        },
        "a denied shell call leaves no probe; one that ran is refused every write (denied: {denied})"
    );
    let resumed = fx.turn(
        fenced,
        SANDBOXED,
        Some(&first.thread),
        &["echo fenced-sandboxed-resume"],
    );
    assert!(
        resumed.trace.had_probe,
        "inside the fence a resume finds its thread through the launch home"
    );
    assert_eq!(fx.escaped(), (false, 0));
    assert!(!first.home.join(".env").exists());

    let open = fx.turn(fenced, OPEN, None, &["echo fenced-fresh; sh ./probe.sh"]);
    assert_ne!(open.home, first.home);
    assert_eq!(open.home.parent(), Some(fx.state.join("turns").as_path()));
    assert!(open.outputs.contains("fenced-fresh"));
    let probe = fx.probe();
    assert_eq!(
        probe.get("outside").map(String::as_str),
        Some("refused"),
        "the fence bounds an unsandboxed shell\n{probe:?}"
    );
    let resumed = fx.turn(fenced, OPEN, Some(&open.thread), &["echo fenced-resume"]);
    assert_eq!(resumed.home, open.home);
    assert!(resumed.outputs.contains("fenced-resume"));
    assert!(resumed.trace.had_fenced_fresh);
    let continued = fx.turn(fenced, OPEN, None, &["echo fenced-continuation"]);
    assert_ne!(continued.thread, open.thread);
    assert!(continued.outputs.contains("fenced-continuation"));
    let store = crate::codex::CodexRolloutScope::retained_for_test(
        fx.state.join("turns").join(format!("codex-{}", fx.session)),
    );
    for thread in [&first.thread, &open.thread, &continued.thread] {
        assert!(store.find(thread).is_some(), "{thread}");
    }
    assert!(!fx.outside.join("ran").exists() && !fx.outside.join("direct").exists());

    let after = fx.turn(fenced, SANDBOXED, None, &["echo fenced-sandboxed-again"]);
    assert_eq!(after.home, first.home);
    for name in [".env", "rules", "planted"] {
        assert!(!after.home.join(name).exists(), "{name}");
    }
}

#[test]
fn an_off_plan_leaves_a_codex_launch_on_the_home_it_named_9505() {
    let mut cmd = Command::new("/usr/bin/codex");
    cmd.args(["exec", "--sandbox", SANDBOXED])
        .env("CODEX_HOME", "/operator/.codex")
        .current_dir("/");
    let before = command_snapshot(&cmd);
    let config = crate::launch_config_fixture::launch_config_for_provider_test("q");
    let plan = plan_with(
        WorkerFsIsolationMode::Off,
        FenceProvider::CodexCli,
        &config,
        Path::new("/usr/bin/codex"),
        &mut cmd,
    )
    .unwrap();
    assert!(!plan.confines());
    plan.apply(&mut cmd, None).unwrap();
    assert_eq!(command_snapshot(&cmd), before);
}

#[test]
fn an_enforced_codex_launch_with_daemon_state_under_tmp_moves_its_home_or_is_refused_9505() {
    use rsi_common::worker_fs_isolation::FsAccess;

    let protected = rsid_store::test_support::disk_backed_tempdir("codex-state-under-tmp-9505");
    let root = protected.path().canonicalize().unwrap();
    assert!(
        !root.starts_with("/tmp"),
        "this test needs a cargo target outside /tmp: {}",
        root.display()
    );
    let exposed = tempfile::Builder::new()
        .prefix("rsi-9505")
        .tempdir_in("/tmp")
        .unwrap();
    let exposed_root = exposed.path().canonicalize().unwrap();
    let home = root.join("home");
    let operator = home.join(".codex");
    // The daemon's data directory. The old harness's home name would be
    // refused: nothing of it is ever granted to a fence.
    let data = home.join(rsi_common::identity::HOME_DIR_NAME);
    let sandbox = root.join("sandboxes/aaaa");
    let scratch = sandbox.join(".rsi-tmp");
    let (exposed_state, exposed_data) = (exposed_root.join("state"), exposed_root.join("data"));
    for path in [&operator, &data, &scratch, &exposed_state, &exposed_data] {
        std::fs::create_dir_all(path).unwrap();
    }
    let mut config = crate::launch_config_fixture::launch_config_for_provider_test("q");
    config.working_dir = Some(sandbox.clone());
    config.provider = Some(rsi_common::SessionProvider::OpenRouter);
    let launch = |provider: FenceProvider, mode: &str, data_dir: &Path| {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["exec", "--sandbox", mode])
            .env("CODEX_HOME", &operator)
            .env("TMPDIR", &scratch)
            .current_dir(&sandbox);
        let plan = enforce_codex(
            provider,
            &config,
            Path::new("/bin/sh"),
            &mut cmd,
            HostAnchors {
                home: home.clone(),
                data_dir: data_dir.to_path_buf(),
                sandbox_base: root.join("sandboxes"),
                xdg_runtime_dir: None,
                build_volume: None,
                target_pool_root: None,
                claude_config_dir: None,
                codex_home: Some(operator.clone()),
                daemon_state_dir: Some(exposed_state.clone()),
            },
            host::SandboxFsFacts {
                working_dir: sandbox.clone(),
                tmpdir: Some(scratch.clone()),
                ..Default::default()
            },
            Arc::default(),
        );
        let named = lookup(&env_snapshot(&cmd), "CODEX_HOME").map(PathBuf::from);
        (plan, named.unwrap())
    };
    let created = |turns: &Path| turns.join("turns").exists();
    assert!(
        launch(FenceProvider::CodexCli, SANDBOXED, &exposed_data)
            .0
            .is_err()
    );
    assert!(
        !fenced_codex_home(&sandbox).exists(),
        "a refused launch seeds nothing into the sandbox"
    );
    for provider in [FenceProvider::CodexCli, FenceProvider::CodexAppServer] {
        for mode in [SANDBOXED, "read-only", OPEN] {
            let (plan, launch_home) = launch(provider, mode, &data);
            let plan = plan.unwrap_or_else(|error| panic!("{provider:?} {mode}: {error}"));
            assert_eq!(
                launch_home.parent(),
                Some(data.join("turns").as_path()),
                "{provider:?} {mode}: the home leaves the state directory under /tmp for the data directory"
            );
            let Plan::Enforce(inputs) = &plan.0 else {
                panic!("{provider:?} {mode}: not an enforce plan");
            };
            let policy = launch_policy(inputs, None);
            assert!(policy.required_refusal().is_none(), "{:?}", policy.refused);
            assert!(policy.allows(&launch_home, FsAccess::Rw));
            assert!(!policy.allows(&exposed_state, FsAccess::Ro));
            assert!(!created(&exposed_state));

            let (refused, named) = launch(provider, mode, &exposed_data);
            let Err(crate::error::DaemonError::StructuredRpc {
                message,
                data: detail,
                ..
            }) = refused
            else {
                panic!("{provider:?} {mode}: a launch with no protected place was not refused");
            };
            assert_eq!(detail["code"], REASON_UNSUPPORTED);
            for dir in [&exposed_state, &exposed_data] {
                assert!(
                    message.contains(&format!("{} is inside ", dir.join("turns").display())),
                    "{message}"
                );
            }
            assert_eq!(named, operator, "a refused launch keeps the home it named");
            assert!(!created(&exposed_state) && !created(&exposed_data));
        }
    }
}
