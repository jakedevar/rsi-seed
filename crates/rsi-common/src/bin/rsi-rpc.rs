//! `seed-rpc` — minimal JSON-RPC CLI for the rsid Unix socket.
//!
//! Usage:
//!   seed-rpc [--socket PATH] <METHOD> [--params JSON]
//!   seed-rpc [--socket PATH] -- <METHOD> [--params JSON]
//!   seed-rpc [--socket PATH] <AGENT_VERB> --schema
//!   seed-rpc <AGENT_VERB> --params JSON --validate

use std::path::PathBuf;
use std::process::ExitCode;

use rsi_common::agent_control_schema::{AgentControlVerbV1, agent_control_catalog_v1};
use rsi_common::rpc::RpcResponse;
use serde_json::Value;

fn print_usage(writer: &mut impl std::io::Write) -> std::io::Result<()> {
    writeln!(
        writer,
        "usage: seed-rpc [--socket PATH] <METHOD> [--params JSON]\n\
         usage: seed-rpc [--socket PATH] -- <METHOD> [--params JSON]\n\
         usage: seed-rpc [--socket PATH] <AGENT_VERB> --schema\n\
         usage: seed-rpc <AGENT_VERB> --params JSON --validate\n\
         usage: seed-rpc scratch-quota [PATH]   (scratch filesystem quota options and your usage)\n\
         usage: seed-rpc run-bounded SECONDS STDOUT STDERR BINARY [ARGS...]   (local subprocess deadline)\n\
         usage: seed-rpc run-session --operator-key-stdin [OPTIONS]   (run one session and print JSON result)\n\
         --params takes inline JSON, @FILE, or - (stdin; needs no scratch file).\n\
         \n\
         Socket resolution: --socket, then SEED_DAEMON_SOCKET_PATH, then SEED_SOCKET/default.\n\
         Schema discovery is offline and applies only to the closed Agent* catalog.\n\
         Stdout is the full JSON-RPC response object. Exit 2 indicates RPC failure."
    )
}

#[derive(Debug)]
struct Args {
    socket: Option<PathBuf>,
    method: String,
    params: Value,
}

#[derive(Debug)]
enum Operation {
    Advertise,
    // #9635: Advertise strictly the `SEED_VERBS` surface (`seed-rpc --seed agent`).
    SeedAdvertise,
    Help,
    Schema(AgentControlVerbV1),
    // #9635: Offline schema envelope strictly from `SEED_VERBS` (`seed-rpc --seed <VERB> --schema`).
    SeedSchema(&'static rsi_common::seed_verbs::SeedVerb),
    Validate(Args),
    // #9635: Offline parameter validation strictly against `SEED_VERBS`.
    SeedValidate(Args, &'static rsi_common::seed_verbs::SeedVerb),
    Dispatch(Args),
    // #9635: Dispatch under `--seed` mode using `SEED_VERBS` validation when matched.
    SeedDispatch(Args),
}

// #9655: Print strictly the cataloged `SEED_VERBS` surface for `seed-rpc --seed agent`.
// #9655: Excludes `SeedVerbKind::Hook` entries so hook-only verbs stay out of CLI discovery.
fn print_seed_verbs(writer: &mut impl std::io::Write) -> std::io::Result<()> {
    writeln!(
        writer,
        "Start here: seed-rpc --seed AgentGetAuthorityCatalog  (your Seed controls)"
    )?;
    writeln!(writer)?;
    writeln!(writer, "seed-rpc Seed verbs (`SEED_VERBS`):")?;
    for verb in rsi_common::seed_verbs::catalog_verbs() {
        writeln!(writer, "  {:<26} {}", verb.method, verb.summary)?;
    }
    writeln!(writer)?;
    writeln!(
        writer,
        "Invoke a verb:  seed-rpc --seed <Verb> [--params JSON]"
    )?;
    writeln!(writer, "Inspect params: seed-rpc --seed <Verb> --schema")?;
    writeln!(
        writer,
        "Authority token rides $SEED_SESSION_TOKEN (transport-only); never pass it in --params."
    )
}

// #9635: Extract `--seed` flag outside `--socket`/`--params` values and before `--`.
fn extract_seed_flag(raw_args: Vec<String>) -> (bool, Vec<String>) {
    let mut seed_mode = false;
    let mut filtered = Vec::with_capacity(raw_args.len());
    let mut iter = raw_args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            filtered.push(arg);
            filtered.extend(iter);
            break;
        }
        if arg == "--seed" {
            seed_mode = true;
            continue;
        }
        let takes_value = matches!(arg.as_str(), "--socket" | "--params");
        filtered.push(arg);
        if takes_value && let Some(val) = iter.next() {
            filtered.push(val);
        }
    }
    (seed_mode, filtered)
}

/// Print the agent-control verb list. This is the advertise surface reached via
/// `seed-rpc agent` / `seed-rpc list-agent-verbs`.
fn print_agent_verbs(writer: &mut impl std::io::Write) -> std::io::Result<()> {
    writeln!(
        writer,
        "Start here: seed-rpc AgentGetAuthorityCatalog  (your roles, their rules, and the controls you may call now)"
    )?;
    writeln!(writer)?;
    writeln!(
        writer,
        "seed-rpc agent control verbs (the only surface advertised to agents):"
    )?;
    for descriptor in agent_control_catalog_v1()
        .into_iter()
        .filter(|descriptor| descriptor.verb != AgentControlVerbV1::PromoteMain)
    {
        writeln!(
            writer,
            "  {:<18} {}",
            descriptor.method, descriptor.description
        )?;
    }
    writeln!(writer)?;
    writeln!(writer, "Invoke a verb:  seed-rpc <Verb> [--params JSON]")?;
    writeln!(writer, "Inspect params: seed-rpc <Verb> --schema")?;
    writeln!(
        writer,
        "Authority token rides $SEED_SESSION_TOKEN (transport-only); never pass it in --params."
    )
}

/// True when the first positional (non-flag) token requests the agent-verb
/// advertise surface (`agent` or `list-agent-verbs`).
fn is_agent_advertise_request(raw_args: &[String]) -> bool {
    matches!(
        raw_args
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(String::as_str),
        Some("agent" | "list-agent-verbs")
    )
}

// #9655: Match `seed-rpc boundary-mail-hook [args...]` and `seed-rpc --seed boundary-mail-hook [args...]`.
fn boundary_mail_hook_args(raw_args: &[String]) -> Option<&[String]> {
    match raw_args {
        [first, rest @ ..] if first == rsi_common::boundary_mail_hook::HOOK_SUBCOMMAND => {
            Some(rest)
        }
        [first, second, rest @ ..]
            if first == "--seed" && second == rsi_common::boundary_mail_hook::HOOK_SUBCOMMAND =>
        {
            Some(rest)
        }
        _ => None,
    }
}

fn main() -> ExitCode {
    // #9517: first, before anything is read or started: shed the old harness's environment.
    rsi_common::identity::enter_process();
    let raw_args = std::env::args().skip(1).collect::<Vec<_>>();
    if raw_args.first().map(String::as_str) == Some("run-bounded") {
        return ExitCode::from(rsi_common::bounded_command::cli_main(
            &raw_args[1..],
            &mut std::io::stdout().lock(),
        ));
    }
    // #9681: `seed-rpc run-session ...` runs one operator session over the daemon
    // socket using the operator key from stdin and prints one JSON result object.
    if raw_args.first().map(String::as_str) == Some("run-session") {
        let code = rsi_common::seed_run_session::cli_main(
            &raw_args[1..],
            std::io::stdin().lock(),
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        );
        return ExitCode::from(code);
    }
    // #1049/#1097: the Claude PreToolUse/PostToolUse hook (mail delivery and
    // large-output spill). Handled before the verb parser: it is not a verb,
    // reads the hook event from stdin, and always exits 0 (a tool call is never
    // failed or delayed by it).
    // #9655: Accept both `seed-rpc boundary-mail-hook` and `seed-rpc --seed boundary-mail-hook`.
    if let Some(hook_args) = boundary_mail_hook_args(&raw_args) {
        let code = rsi_common::boundary_mail_hook::run_hook_stdin_with_args(
            hook_args,
            &mut std::io::stdout().lock(),
            rsi_common::agent_rpc_client::dispatch_with_timeout,
        );
        return ExitCode::from(code);
    }
    // #1097: `seed-rpc spill ...` is the large-output spill wrapper and reader
    // (`scripts/rsi-spill`); not a daemon verb.
    if raw_args.first().map(String::as_str) == Some("spill") {
        let code = rsi_common::spill::cli_main(
            &raw_args[1..],
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        );
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    // #565: `seed-rpc scratch-quota [PATH]` reads a scratch filesystem's quota
    // options and the caller's usage offline; not a daemon verb.
    if raw_args.first().map(String::as_str) == Some("scratch-quota") {
        let code = rsi_common::scratch_pressure::cli_main(
            &raw_args[1..],
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        );
        return ExitCode::from(code);
    }
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    #[cfg(unix)]
    if raw_args
        .first()
        .is_some_and(|arg| arg == "--operator-key-stdin")
    {
        return ExitCode::from(run(
            raw_args.into_iter().skip(1).collect(),
            &mut stdout.lock(),
            &mut stderr.lock(),
            |socket, method, params| {
                rsi_common::agent_rpc_client::dispatch_for_launcher(
                    socket,
                    method,
                    params,
                    std::io::stdin().lock(),
                )
            },
        ));
    }
    let code = run(raw_args, &mut stdout.lock(), &mut stderr.lock(), dispatch);
    ExitCode::from(code)
}

fn run<F>(
    raw_args: Vec<String>,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
    dispatch_fn: F,
) -> u8
where
    F: FnOnce(&std::path::Path, &str, Value) -> std::io::Result<RpcResponse>,
{
    let operation = match parse_operation(raw_args) {
        Ok(operation) => operation,
        Err(message) => {
            let _ = writeln!(stderr, "error: {message}");
            let _ = print_usage(stderr);
            return 1;
        }
    };

    match operation {
        Operation::Advertise => {
            if let Err(error) = print_agent_verbs(stdout) {
                let _ = writeln!(stderr, "output error: {error}");
                return 1;
            }
            0
        }
        Operation::SeedAdvertise => {
            if let Err(error) = print_seed_verbs(stdout) {
                let _ = writeln!(stderr, "output error: {error}");
                return 1;
            }
            0
        }
        Operation::Help => {
            if let Err(error) = print_usage(stderr) {
                let _ = writeln!(stderr, "output error: {error}");
                return 1;
            }
            0
        }
        Operation::Schema(verb) => {
            if let Err(error) = writeln!(stdout, "{}", verb.descriptor().envelope_json()) {
                let _ = writeln!(stderr, "output error: {error}");
                return 1;
            }
            0
        }
        Operation::SeedSchema(verb) => {
            if let Err(error) = writeln!(stdout, "{}", verb.envelope_json()) {
                let _ = writeln!(stderr, "output error: {error}");
                return 1;
            }
            0
        }
        Operation::Validate(args) => validate_agent_params(&args, stdout),
        Operation::SeedValidate(args, verb) => validate_seed_params(&args, verb, stdout),
        Operation::Dispatch(args) => {
            if AgentControlVerbV1::from_method_name(&args.method).is_some() {
                let code = validate_agent_params(&args, stdout);
                if code != 0 {
                    return code;
                }
            }
            dispatch_after_validation(args, stdout, stderr, dispatch_fn)
        }
        Operation::SeedDispatch(args) => {
            if let Some(verb) = rsi_common::seed_verbs::by_method(&args.method) {
                let code = validate_seed_params(&args, verb, stdout);
                if code != 0 {
                    return code;
                }
            } else if args.method.starts_with("Agent") {
                // #9635: In `--seed` mode, reject `Agent*` verbs outside `SEED_VERBS` locally.
                let envelope = serde_json::json!({
                    "code": rsi_common::seed_verbs::AGENT_VERB_NOT_IN_SEED,
                    "message": format!("`{}` is not in SEED_VERBS", args.method),
                });
                let _ = writeln!(stdout, "{}", serde_json::json!({"error": envelope}));
                return 1;
            }
            dispatch_after_validation(args, stdout, stderr, dispatch_fn)
        }
    }
}

// #9635: Validate parameters strictly against one `SEED_VERBS` entry.
fn validate_seed_params(
    args: &Args,
    verb: &'static rsi_common::seed_verbs::SeedVerb,
    stdout: &mut impl std::io::Write,
) -> u8 {
    match verb.validate_params(&args.params) {
        Ok(()) => 0,
        Err((code, message)) => {
            let envelope = serde_json::json!({
                "code": "invalid_input",
                "reason": code,
                "message": message,
            });
            let _ = writeln!(stdout, "{}", serde_json::json!({"error": envelope}));
            1
        }
    }
}

fn validate_agent_params(args: &Args, stdout: &mut impl std::io::Write) -> u8 {
    let Some(verb) = AgentControlVerbV1::from_method_name(&args.method) else {
        return 0;
    };
    match verb.validate_params(&args.params) {
        Ok(()) => 0,
        Err(error) => {
            let mut envelope = serde_json::json!({"code":"invalid_input"});
            error.enrich(&mut envelope);
            let _ = writeln!(stdout, "{}", serde_json::json!({"error": envelope}));
            1
        }
    }
}

fn dispatch_after_validation<F>(
    args: Args,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
    dispatch_fn: F,
) -> u8
where
    F: FnOnce(&std::path::Path, &str, Value) -> std::io::Result<RpcResponse>,
{
    // #9517: a socket named with `--socket` is checked as the environment's is.
    let socket = match args.socket {
        None => resolve_socket_path(),
        Some(named) => match rsi_common::identity::check_socket(&named) {
            Ok(socket) => socket,
            Err(refusal) => {
                let _ = writeln!(stderr, "seed-rpc: refusing to dispatch: {refusal}");
                return 78;
            }
        },
    };
    if is_pipeline_verify_role() && is_user_default_socket(&socket) {
        let _ = writeln!(
            stderr,
            "refusing to dispatch pipeline-verify RPCs against user daemon socket: {}",
            socket.display()
        );
        return 2;
    }
    let _ = writeln!(stderr, "seed-rpc socket: {}", socket.display());
    let response = match dispatch_fn(&socket, &args.method, args.params) {
        Ok(response) => response,
        Err(error) => return report_transport_error(&error, stderr),
    };
    match serde_json::to_string_pretty(&response) {
        Ok(json) => {
            if let Err(error) = writeln!(stdout, "{json}") {
                let _ = writeln!(stderr, "output error: {error}");
                return 1;
            }
        }
        Err(error) => {
            let _ = writeln!(
                stderr,
                "internal error: failed to serialize response: {error}"
            );
            return 1;
        }
    }
    // #8411: `rsi todo run` keeps stderr only; Agent* callers read the stdout envelope.
    if let Some(error) = &response.error {
        if !args.method.starts_with("Agent") {
            let _ = writeln!(stderr, "seed-rpc error: {}", error.message);
        }
        return 2;
    }
    0
}

/// Exit code for a response timeout (#2357): the request was sent and may have
/// been applied, so it is neither a plain transport failure (1) nor a daemon
/// refusal (2). Callers replay it under the same `idempotency_key`.
const EXIT_RESPONSE_TIMEOUT: u8 = 3;

fn report_transport_error(error: &std::io::Error, stderr: &mut impl std::io::Write) -> u8 {
    let _ = writeln!(stderr, "RPC transport error: {error}");
    if rsi_common::agent_rpc_client::response_timeout(error).is_some() {
        EXIT_RESPONSE_TIMEOUT
    } else {
        1
    }
}

fn parse_operation(raw_args: Vec<String>) -> Result<Operation, String> {
    let (seed_mode, raw_args) = extract_seed_flag(raw_args);
    if raw_args.iter().any(|arg| arg == "--schema") {
        return parse_schema_operation(raw_args, seed_mode);
    }
    if raw_args.iter().any(|arg| arg == "--validate") {
        let args = parse_args(&raw_args, true)?;
        if seed_mode {
            let verb = rsi_common::seed_verbs::by_method(&args.method).ok_or_else(|| {
                if args.method.starts_with("Agent") {
                    format!(
                        "{}: `{}` is not in SEED_VERBS",
                        rsi_common::seed_verbs::AGENT_VERB_NOT_IN_SEED,
                        args.method
                    )
                } else {
                    format!(
                        "--validate with --seed is available only for SEED_VERBS, not `{}`",
                        args.method
                    )
                }
            })?;
            return Ok(Operation::SeedValidate(args, verb));
        }
        AgentControlVerbV1::from_method_name(&args.method).ok_or_else(|| {
            "--validate is available only for an exact advertised Agent* verb".to_string()
        })?;
        return Ok(Operation::Validate(args));
    }
    // Preserve advertise precedence over global help for `seed-rpc agent
    // --help`; schema-form aliases were handled and rejected above.
    if is_agent_advertise_request(&raw_args) {
        return Ok(if seed_mode {
            Operation::SeedAdvertise
        } else {
            Operation::Advertise
        });
    }
    if raw_args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(Operation::Help);
    }
    parse_args(&raw_args, false).map(|args| {
        if seed_mode {
            Operation::SeedDispatch(args)
        } else {
            Operation::Dispatch(args)
        }
    })
}

fn parse_schema_operation(raw_args: Vec<String>, seed_mode: bool) -> Result<Operation, String> {
    let mut method = None;
    let mut schema_seen = false;
    let mut iter = raw_args.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--schema" => {
                if schema_seen {
                    return Err("--schema may be supplied only once".to_string());
                }
                schema_seen = true;
            }
            "--params" => {
                return Err("--schema cannot be combined with --params".to_string());
            }
            "-h" | "--help" => {
                return Err("--schema cannot be combined with --help".to_string());
            }
            "--socket" => {
                let Some(_path) = iter.next() else {
                    return Err("--socket requires a path".to_string());
                };
            }
            "--" => {
                if method.is_some() {
                    return Err("only one method argument is allowed".to_string());
                }
                let Some(value) = iter.next() else {
                    return Err("missing method after `--`".to_string());
                };
                method = Some(value);
            }
            other if other.starts_with("--") => return Err(format!("unknown flag `{other}`")),
            other => {
                if method.is_some() {
                    return Err("only one method argument is allowed".to_string());
                }
                method = Some(other.to_string());
            }
        }
    }

    if !schema_seen {
        return Err("--schema must be supplied as a flag, not a flag value".to_string());
    }
    let method = method.ok_or_else(|| "missing <AGENT_VERB> for --schema".to_string())?;
    if seed_mode {
        let verb = rsi_common::seed_verbs::by_method(&method).ok_or_else(|| {
            if method.starts_with("Agent") {
                format!(
                    "{}: `{method}` is not in SEED_VERBS",
                    rsi_common::seed_verbs::AGENT_VERB_NOT_IN_SEED
                )
            } else {
                format!("--schema with --seed is available only for SEED_VERBS, not `{method}`")
            }
        })?;
        return Ok(Operation::SeedSchema(verb));
    }
    let verb = AgentControlVerbV1::from_method_name(&method).ok_or_else(|| {
        format!("--schema is available only for an exact advertised Agent* verb, not `{method}`")
    })?;
    Ok(Operation::Schema(verb))
}

fn parse_args(args: &[String], allow_validate: bool) -> Result<Args, String> {
    let parsed = rsi_common::rsi_rpc_args::parse_rsi_rpc_args(args, allow_validate)?;
    let Some(method) = parsed.method else {
        return Err("missing <METHOD>".to_string());
    };
    let mut params = match parsed.params {
        Some(value) if method == rsi_common::canvas::PUBLISH_METHOD => parse_canvas_params(&value)?,
        Some(value) => parse_params(&value)?,
        None => Value::Null,
    };
    // Agent verbs take an object; an omitted `--params` means `{}` so
    // `seed-rpc AgentGetAuthorityCatalog` works as written.
    if params.is_null() && AgentControlVerbV1::from_method_name(&method).is_some() {
        params = Value::Object(serde_json::Map::new());
    }

    Ok(Args {
        socket: parsed.socket.map(PathBuf::from),
        method,
        params,
    })
}

fn parse_canvas_params(value: &str) -> Result<Value, String> {
    use std::io::Read;
    let mut raw = String::new();
    let limit = (rsi_common::canvas::MAX_FRAME_BYTES + 1) as u64;
    let raw = if value == "-" {
        std::io::stdin()
            .lock()
            .take(limit)
            .read_to_string(&mut raw)
            .map_err(|_| "invalid_content".to_string())?;
        &raw
    } else if let Some(path) = value.strip_prefix("@") {
        std::fs::File::open(path)
            .and_then(|file| file.take(limit).read_to_string(&mut raw))
            .map_err(|_| "could not read Canvas request file".to_string())?;
        &raw
    } else {
        value
    };
    rsi_common::canvas::ValidatedCanvas::from_json(raw)
        .map_err(|error| error.code().to_string())?;
    serde_json::from_str(raw).map_err(|_| "invalid_content".to_string())
}

fn parse_params(value: &str) -> Result<Value, String> {
    parse_params_from(value, &mut std::io::stdin().lock())
}

/// `--params` is inline JSON, `@FILE`, or `-` (stdin). Stdin needs no scratch
/// file, so a control payload never depends on a quota-limited filesystem
/// (#565). A file that cannot be read says so with the disk-pressure hint.
fn parse_params_from(value: &str, stdin: &mut dyn std::io::Read) -> Result<Value, String> {
    if value == "-" {
        let mut content = String::new();
        stdin
            .read_to_string(&mut content)
            .map_err(|err| format!("failed to read --params from stdin: {err}"))?;
        serde_json::from_str(&content)
            .map_err(|err| format!("--params from stdin is not valid JSON: {err}"))
    } else if let Some(path) = value.strip_prefix('@') {
        let content = std::fs::read_to_string(path).map_err(|err| {
            let hint = match rsi_common::scratch_pressure::classify(&err) {
                Some(kind) => format!(" [{}: {}]", kind.code(), kind.next_action()),
                None if err.kind() == std::io::ErrorKind::NotFound => {
                    " [the file does not exist: if the write that should have created it \
                     failed with `Disk quota exceeded` (EDQUOT) or `No space left on device`, \
                     the cause is the scratch filesystem, not these params; pipe the JSON with \
                     `--params -` or write it under an owned directory outside /tmp]"
                        .to_string()
                }
                None => String::new(),
            };
            format!("failed to read params file `{path}`: {err}{hint}")
        })?;
        serde_json::from_str(&content)
            .map_err(|err| format!("--params file `{path}` is not valid JSON: {err}"))
    } else {
        serde_json::from_str(value).map_err(|err| format!("--params is not valid JSON: {err}"))
    }
}

/// Read `$SEED_SESSION_TOKEN` for out-of-band attribution. Never accept the
/// token via `--params` — it must ride the transport-only `session_token`
/// field so it never appears in a persisted request params blob.
fn resolve_socket_path() -> PathBuf {
    rsi_common::agent_rpc_client::resolve_socket_path()
}

fn is_pipeline_verify_role() -> bool {
    rsi_common::identity::env_var("CLAUDE_AGENT_ROLE").as_deref() == Ok("pipeline-verify")
}

fn is_user_default_socket(socket: &std::path::Path) -> bool {
    let user_default = rsi_common::identity::home().join(rsi_common::identity::SOCKET_FILENAME);
    socket == user_default
}

fn dispatch(socket: &std::path::Path, method: &str, params: Value) -> std::io::Result<RpcResponse> {
    rsi_common::agent_rpc_client::dispatch(socket, method, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn run_offline(args: &[&str]) -> (u8, String, String, bool) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let dispatched = Cell::new(false);
        let code = run(
            args.iter().map(|arg| (*arg).to_string()).collect(),
            &mut stdout,
            &mut stderr,
            |_, _, _| {
                dispatched.set(true);
                Err(std::io::Error::other("unexpected dispatch"))
            },
        );
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
            dispatched.get(),
        )
    }

    #[test]
    fn the_listing_every_caller_sees_never_names_the_manager_only_main_promotion_verb() {
        let (code, stdout, _, dispatched) = run_offline(&["agent"]);
        assert_eq!(code, 0);
        assert!(!dispatched);
        assert!(!stdout.contains("AgentPromoteMain"), "{stdout}");
        assert!(stdout.contains("AgentPublishSource"), "{stdout}");
    }

    #[test]
    fn agent_advertise_lists_only_agent_verbs() {
        let names: Vec<&str> = agent_control_catalog_v1()
            .iter()
            .map(|descriptor| descriptor.method)
            .collect();
        // Derived from the descriptor table (#1116): the listing is checked
        // against the declarations below rather than a hand-pinned roster.
        assert!(names.first() == Some(&"AgentGetAuthorityCatalog"));
        assert!(names.iter().all(|name| name.starts_with("Agent")));
        let wake_description = agent_control_catalog_v1()
            .iter()
            .find_map(|descriptor| {
                (descriptor.method == "AgentScheduleWake").then_some(descriptor.description)
            })
            .expect("AgentScheduleWake description");
        assert!(wake_description.contains("explicit mode is required"));
        assert!(wake_description.contains("resume"));

        let (code, stdout, stderr, dispatched) = run_offline(&["agent"]);
        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert!(!dispatched);
        // #1011: the listing is exactly the declarations flagged `cli`.
        assert_eq!(names, rsi_common::rpc_verb_registry::cli_verb_methods());
        let listed: Vec<&str> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("  "))
            .filter_map(|line| line.split_whitespace().next())
            .filter(|word| word.starts_with("Agent"))
            .collect();
        let shown: Vec<&str> = names
            .iter()
            .copied()
            .filter(|name| *name != "AgentPromoteMain")
            .collect();
        assert_eq!(listed, shown);
        for method in shown {
            assert!(stdout.contains(method));
        }
        assert!(stdout.contains("Inspect params: seed-rpc <Verb> --schema"));
        assert!(!stdout.contains("GetSession"));
        for operator_method in [
            "GetHarnessManager",
            "ConfigureHarnessManager",
            "GetHarnessManagerPolicy",
            "ConfigureHarnessManagerPolicy",
            "GetHarnessManagerState",
            "AnswerHarnessManagerDecision",
            "GetRollingQueue",
            "EnqueueRollingQueueSource",
        ] {
            assert!(!stdout.contains(operator_method));
            let (code, _, _, dispatched) = run_offline(&[operator_method, "--schema"]);
            assert_eq!(code, 1);
            assert!(!dispatched, "operator schema discovery must stay offline");
        }
    }

    #[test]
    fn agent_advertise_request_detects_subcommands() {
        assert!(is_agent_advertise_request(&["agent".to_string()]));
        assert!(is_agent_advertise_request(&[
            "agent".to_string(),
            "--help".to_string()
        ]));
        assert!(is_agent_advertise_request(
            &["list-agent-verbs".to_string()]
        ));
        // A real RPC method must NOT be intercepted as the advertise surface.
        assert!(!is_agent_advertise_request(
            &["GetHealthStatus".to_string()]
        ));
        assert!(!is_agent_advertise_request(&["AgentGetStatus".to_string()]));
    }

    #[test]
    fn every_agent_schema_is_deterministic_versioned_and_offline() {
        for descriptor in agent_control_catalog_v1() {
            let args = [
                "--socket",
                "/definitely/not/a/socket",
                descriptor.method,
                "--schema",
            ];
            let first = run_offline(&args);
            let second = run_offline(&args);
            assert_eq!(first, second, "method: {}", descriptor.method);
            let (code, stdout, stderr, dispatched) = first;
            assert_eq!(code, 0, "method: {}", descriptor.method);
            assert!(stderr.is_empty(), "method: {}", descriptor.method);
            assert!(!dispatched, "method: {}", descriptor.method);
            assert_eq!(stdout, format!("{}\n", descriptor.envelope_json()));
            let envelope: Value = serde_json::from_str(stdout.trim()).unwrap();
            assert_eq!(envelope["schema_version"], 1);
            assert_eq!(envelope["method"], descriptor.method);
            assert_eq!(envelope["parameters"], descriptor.parameters());
        }
    }

    #[test]
    fn params_read_from_stdin_without_a_scratch_file() {
        let mut stdin = std::io::Cursor::new(br#"{"a":1}"#.to_vec());
        assert_eq!(
            parse_params_from("-", &mut stdin).unwrap(),
            serde_json::json!({"a": 1})
        );
        let mut bad = std::io::Cursor::new(b"nope".to_vec());
        assert!(
            parse_params_from("-", &mut bad)
                .unwrap_err()
                .contains("stdin")
        );
    }

    #[test]
    fn missing_params_file_names_the_scratch_filesystem_cause() {
        let mut stdin = std::io::empty();
        let message = parse_params_from("@/nonexistent-dir-565/p.json", &mut stdin).unwrap_err();
        assert!(message.contains("failed to read params file"));
        assert!(message.contains("Disk quota exceeded"));
        assert!(message.contains("--params -"));
    }

    #[test]
    fn schema_form_accepts_the_normal_method_separator() {
        let direct = run_offline(&["AgentGetStatus", "--schema"]);
        let separated = run_offline(&["--", "AgentGetStatus", "--schema"]);
        assert_eq!(direct, separated);
        assert_eq!(direct.0, 0);
        assert!(!direct.3);
    }

    #[test]
    fn malformed_or_non_agent_schema_forms_fail_before_dispatch() {
        let cases: &[&[&str]] = &[
            &[
                "AgentGetStatus",
                "--schema",
                "--params",
                "@/missing/params.json",
            ],
            &["agent", "--schema"],
            &["list-agent-verbs", "--schema"],
            &["agentspawnchild", "--schema"],
            &["UnknownMethod", "--schema"],
            &["AgentGetStatus", "OtherMethod", "--schema"],
            &["AgentGetStatus", "--schema", "--schema"],
            &["--socket", "--schema", "AgentGetStatus"],
        ];
        for args in cases {
            let (code, stdout, stderr, dispatched) = run_offline(args);
            assert_eq!(code, 1, "args: {args:?}");
            assert!(stdout.is_empty(), "args: {args:?}");
            assert!(stderr.contains("error:"), "args: {args:?}");
            assert!(!stderr.contains("seed-rpc socket:"), "args: {args:?}");
            assert!(!dispatched, "args: {args:?}");
        }
    }

    // #9473: the to-do command check reads these words with the same parser, so
    // #9473: the forms refused here are refused when the item is written.
    #[test]
    fn the_equals_flag_forms_are_refused_as_unknown_flags() {
        let cases: &[&[&str]] = &[
            &["--params={}", "AuthorizeMainPush"],
            &["--socket=/tmp/s", "AuthorizeMainPush", "--params", "{}"],
        ];
        for args in cases {
            let (code, stdout, stderr, dispatched) = run_offline(args);
            assert_eq!(code, 1, "args: {args:?}");
            assert!(stdout.is_empty(), "args: {args:?}");
            assert!(stderr.contains("unknown flag `"), "args: {args:?}");
            assert!(!dispatched, "args: {args:?}");
        }
    }

    #[test]
    fn generic_and_operator_methods_have_no_schema_surface() {
        for method in [
            "GetSession",
            "LaunchSession",
            "CreateIssue",
            "ListSourceWorktreeCohorts",
            "UpdateDaemonConfig",
        ] {
            let (code, stdout, stderr, dispatched) = run_offline(&[method, "--schema"]);
            assert_eq!(code, 1, "method: {method}");
            assert!(stdout.is_empty(), "method: {method}");
            assert!(stderr.contains("available only for an exact advertised Agent* verb"));
            assert!(!stderr.contains("seed-rpc socket:"));
            assert!(!dispatched, "method: {method}");
        }
    }

    #[test]
    fn ordinary_rpc_invocation_retains_dispatch_and_exit_behavior() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let dispatched = Cell::new(false);
        // #1612: the code resolves symlinks, and /tmp is one on macOS.
        let expected = std::fs::canonicalize("/tmp")
            .unwrap()
            .join("seed-rpc-test.sock");
        let code = run(
            [
                "--socket",
                "/tmp/seed-rpc-test.sock",
                "GetSession",
                "--params",
                "{\"session_id\":\"5d73c05d-1040-49f7-92ab-0123456789ab\"}",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            &mut stdout,
            &mut stderr,
            |socket, method, params| {
                dispatched.set(true);
                assert_eq!(socket, expected);
                assert_eq!(method, "GetSession");
                assert!(params["session_id"].is_string());
                Ok(RpcResponse::success(
                    Some(Value::Number(1.into())),
                    serde_json::json!({"ok": true}),
                ))
            },
        );
        assert_eq!(code, 0);
        assert!(dispatched.get());
        assert!(String::from_utf8(stdout).unwrap().contains("\"ok\": true"));
        assert!(
            String::from_utf8(stderr)
                .unwrap()
                .contains(&format!("seed-rpc socket: {}", expected.display()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn response_timeout_prints_replay_hint_and_has_its_own_exit_code() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run(
            [
                "--socket",
                "/tmp/seed-rpc-test.sock",
                "GetSession",
                "--params",
                "{}",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            &mut stdout,
            &mut stderr,
            |socket, method, _| {
                // The real client's slow-response path, via a throwaway server.
                let _ = socket;
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("d.sock");
                let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
                let server = std::thread::spawn(move || {
                    let (stream, _) = listener.accept().unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    drop(stream);
                });
                let result = rsi_common::agent_rpc_client::dispatch_with_timeout(
                    &path,
                    method,
                    Value::Null,
                    std::time::Duration::from_millis(150),
                );
                server.join().unwrap();
                result
            },
        );
        assert_eq!(code, EXIT_RESPONSE_TIMEOUT);
        assert!(stdout.is_empty());
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(
            stderr.contains("rpc_response_timeout: GetSession"),
            "{stderr}"
        );
        assert!(stderr.contains("same idempotency_key"), "{stderr}");
        assert!(!stderr.contains("os error 11"), "{stderr}");
    }

    #[test]
    fn plain_transport_errors_keep_exit_code_one() {
        let mut stderr = Vec::new();
        let code = report_transport_error(&std::io::Error::other("boom"), &mut stderr);
        assert_eq!(code, 1);
        assert!(
            String::from_utf8(stderr)
                .unwrap()
                .contains("RPC transport error: boom")
        );
    }

    #[test]
    fn a_daemon_refusal_is_written_to_stderr_with_its_message() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run(
            [
                "--socket",
                "/tmp/seed-rpc-test.sock",
                "AuthorizeMainPush",
                "--params",
                "{}",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            &mut stdout,
            &mut stderr,
            |_, _, _| {
                Ok(RpcResponse::error(
                    Some(Value::Number(1.into())),
                    rsi_common::rpc::RpcError {
                        code: -32602,
                        message: "expires_at must be in the next 24 hours".to_string(),
                        data: None,
                    },
                ))
            },
        );
        assert_eq!(code, 2);
        assert!(
            String::from_utf8(stderr)
                .unwrap()
                .ends_with("seed-rpc error: expires_at must be in the next 24 hours\n")
        );
    }

    #[test]
    fn omitted_agent_params_dispatch_an_empty_object() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let seen = std::cell::RefCell::new(None);
        let code = run(
            vec!["AgentGetAuthorityCatalog".to_string()],
            &mut stdout,
            &mut stderr,
            |_, method, params| {
                *seen.borrow_mut() = Some((method.to_string(), params));
                Ok(RpcResponse::success(
                    Some(Value::Number(1.into())),
                    Value::Null,
                ))
            },
        );
        assert_eq!(code, 0);
        assert_eq!(
            seen.into_inner(),
            Some((
                "AgentGetAuthorityCatalog".to_string(),
                serde_json::json!({})
            ))
        );
        let (_, stdout, _, _) = run_offline(&["agent"]);
        assert!(stdout.starts_with("Start here: seed-rpc AgentGetAuthorityCatalog"));
    }

    #[test]
    fn invalid_agent_input_is_rejected_before_socket_dispatch() {
        let (code, stdout, stderr, dispatched) = run_offline(&[
            "--socket",
            "/definitely/not/a/socket",
            "AgentManagerControl",
            "--params",
            r#"{"fence":{"scope_version":0,"policy_version":1},"idempotency_key":"x","operation":{"action":"create_container","kind":"Group","parent_id":null,"name":"group","tags":[]}}"#,
        ]);
        assert_eq!(code, 1);
        let envelope: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(envelope["error"]["code"], "invalid_input");
        assert_eq!(envelope["error"]["class"], "invalid_input");
        assert_eq!(envelope["error"]["field"], "params");
        assert_eq!(envelope["error"]["path"], "params.fence.scope_version");
        assert_eq!(envelope["error"]["constraint"], "minimum 1");
        assert_eq!(envelope["error"]["value"], 0);
        assert!(stderr.is_empty());
        assert!(!dispatched);
    }

    #[test]
    fn nested_job_limit_is_visible_in_offline_cli_refusal() {
        let (code, stdout, stderr, dispatched) = run_offline(&[
            "AgentSubmitJob",
            "--params",
            r#"{"kind":"test","params":{"package":"rsi","timeout_minutes":181}}"#,
            "--validate",
        ]);
        assert_eq!(code, 1);
        assert!(stderr.is_empty());
        assert!(!dispatched);
        let envelope: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(envelope["error"]["code"], "invalid_input");
        assert_eq!(envelope["error"]["field"], "params");
        assert_eq!(envelope["error"]["path"], "params.params.timeout_minutes");
        assert_eq!(envelope["error"]["constraint"], "maximum 180");
        assert_eq!(envelope["error"]["value"], 181);
    }

    #[test]
    fn validate_mode_is_offline_and_valid_agent_input_dispatches_normally() {
        let (code, stdout, stderr, dispatched) =
            run_offline(&["AgentGetStatus", "--params", "{}", "--validate"]);
        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
        assert!(!dispatched);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let dispatched = Cell::new(false);
        let code = run(
            ["AgentGetStatus", "--params", "{}"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            &mut stdout,
            &mut stderr,
            |_, method, _| {
                dispatched.set(true);
                assert_eq!(method, "AgentGetStatus");
                Ok(RpcResponse::success(
                    Some(Value::Number(1.into())),
                    Value::Null,
                ))
            },
        );
        assert_eq!(code, 0);
        assert!(dispatched.get());
    }

    // #9635: Verify `seed-rpc --seed` advertises, validates, and returns schemas strictly for `SEED_VERBS`.
    #[test]
    fn seed_mode_advertises_validates_and_dispatches_seed_verbs() {
        let (code, stdout, stderr, dispatched) = run_offline(&["--seed", "agent"]);
        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert!(!dispatched);
        for verb in rsi_common::seed_verbs::catalog_verbs() {
            assert!(stdout.contains(verb.method), "{stdout}");
        }
        // #9655: Hook-only verbs stay out of `seed-rpc --seed agent` discovery.
        assert!(!stdout.contains("ClaimBoundaryMail"), "{stdout}");
        assert!(!stdout.contains("ConfirmBoundaryMail"), "{stdout}");
        // #9664: S4a adds `AgentSubmitJob`, `AgentGetJob`, `AgentListJobs`, and `AgentCancelJob`; manager/landing verbs stay excluded.
        assert!(stdout.contains("AgentScheduleWake"), "{stdout}");
        assert!(stdout.contains("AgentListWakes"), "{stdout}");
        assert!(stdout.contains("AgentCancelWake"), "{stdout}");
        assert!(stdout.contains("AgentSubmitJob"), "{stdout}");
        assert!(stdout.contains("AgentGetJob"), "{stdout}");
        assert!(stdout.contains("AgentListJobs"), "{stdout}");
        assert!(stdout.contains("AgentCancelJob"), "{stdout}");
        assert!(!stdout.contains("AgentPublishSource"), "{stdout}");

        for verb in rsi_common::seed_verbs::SEED_VERBS {
            let (code, stdout, stderr, dispatched) =
                run_offline(&["--seed", verb.method, "--schema"]);
            assert_eq!(code, 0, "{}", verb.method);
            assert!(stderr.is_empty());
            assert!(!dispatched);
            let env: Value = serde_json::from_str(stdout.trim()).unwrap();
            assert_eq!(env["method"], verb.method);
            assert_eq!(env["parameters"], verb.parameters());
        }

        let (code, _, stderr, dispatched) =
            run_offline(&["--seed", "AgentPublishSource", "--schema"]);
        assert_eq!(code, 1);
        assert!(
            stderr.contains(rsi_common::seed_verbs::AGENT_VERB_NOT_IN_SEED),
            "{stderr}"
        );
        assert!(!dispatched);

        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentGetAuthorityCatalog",
            "--params",
            r#"{"playbook":"index"}"#,
            "--validate",
        ]);
        assert_eq!(code, 1);
        assert!(!dispatched);
        let err: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(err["error"]["code"], "invalid_input");

        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentGetAuthorityCatalog",
            "--params",
            r#"{"fields":"full"}"#,
            "--validate",
        ]);
        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(!dispatched);

        // #9639: Validate S2 Issue verbs offline via `seed-rpc --seed <Verb> --validate`.
        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentGetIssue",
            "--params",
            r#"{"id":1}"#,
            "--validate",
        ]);
        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(!dispatched);

        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentCreateIssue",
            "--params",
            r#"{"title":"x","idempotency_key":"k1","assignee":"operator"}"#,
            "--validate",
        ]);
        assert_eq!(code, 1);
        assert!(!dispatched);
        let err: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(err["error"]["code"], "invalid_input");

        // #9642: Validate S3/S5 status and event read verbs offline via `seed-rpc --seed <Verb> --validate`.
        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentGetStatus",
            "--params",
            r#"{"session_id":"01234567","fields":"summary"}"#,
            "--validate",
        ]);
        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(!dispatched);

        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentReadSessionEvents",
            "--params",
            r#"{"session_id":"01234567","final_message_full":true}"#,
            "--validate",
        ]);
        assert_eq!(code, 1);
        assert!(!dispatched);
        let err: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(err["error"]["code"], "invalid_input");

        // #9646: Validate S6/S4c child lifecycle verbs offline via `seed-rpc --seed <Verb> --validate`.
        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentSpawnChild",
            "--params",
            r#"{"query":"check tests","idempotency_key":"k1","kind":"Task"}"#,
            "--validate",
        ]);
        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(!dispatched);

        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentSpawnChild",
            "--params",
            r#"{"query":"check tests","idempotency_key":"k1","kind":"Group"}"#,
            "--validate",
        ]);
        assert_eq!(code, 1);
        assert!(!dispatched);
        let err: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            err["error"]["reason"],
            rsi_common::seed_verbs::AGENT_SPAWN_NON_LEAF_KIND
        );

        let (code, stdout, _, dispatched) = run_offline(&[
            "--seed",
            "AgentContinueChild",
            "--params",
            r#"{"session_id":"01234567","query":"continue","idempotency_key":"dropped"}"#,
            "--validate",
        ]);
        assert_eq!(code, 1);
        assert!(!dispatched);
        let err: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(err["error"]["code"], "invalid_input");

        let (code, stdout, _, dispatched) =
            run_offline(&["--seed", "AgentHalt", "--params", r#"{}"#, "--validate"]);
        assert_eq!(code, 1);
        assert!(!dispatched);
        let err: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            err["error"]["reason"],
            rsi_common::seed_verbs::AGENT_HALT_TARGET_REQUIRED
        );

        // #9649: Validate all 4 S2b Issue verbs offline via `seed-rpc --seed <Verb> --validate`.
        for (method, ok_params, bad_params) in [
            (
                "AgentSetIssueDependency",
                r#"{"display_number":2,"blocked_by_display_number":1,"action":"add","idempotency_key":"dep-1"}"#,
                r#"{"display_number":2,"blocked_by_display_number":1,"action":{"add":null},"idempotency_key":"dep-1"}"#,
            ),
            (
                "AgentSetIssueDependency",
                r#"{"display_number":2,"blocked_by_display_number":1,"action":"remove","idempotency_key":"dep-2"}"#,
                r#"{"display_number":2,"blocked_by_display_number":1,"action":"add","idempotency_key":"dep-1","project_id":"12345678-1234-4123-8123-123456789abc"}"#,
            ),
            (
                "AgentListIssueEvents",
                r#"{"display_number":1,"after_sequence":0,"limit":64}"#,
                r#"[null,1,0,64]"#,
            ),
            (
                "AgentArchiveIssue",
                r#"{"display_number":1,"expected_row_version":2,"idempotency_key":"arch-1"}"#,
                r#"{"display_number":1,"expected_row_version":0,"idempotency_key":"arch-1"}"#,
            ),
            (
                "AgentRestoreIssue",
                r#"{"display_number":1,"expected_row_version":3,"idempotency_key":"rest-1"}"#,
                r#"[null,1,3,"rest-1"]"#,
            ),
        ] {
            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", ok_params, "--validate"]);
            assert_eq!(code, 0, "{method} ok");
            assert!(stdout.is_empty(), "{method} ok stdout");
            assert!(!dispatched, "{method} ok dispatched");

            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", bad_params, "--validate"]);
            assert_eq!(code, 1, "{method} bad");
            assert!(!dispatched, "{method} bad dispatched");
            let err: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(err["error"]["code"], "invalid_input", "{method} bad code");
            assert_eq!(
                err["error"]["reason"],
                rsi_common::seed_verbs::AGENT_ISSUE_INVALID_REQUEST,
                "{method} bad reason"
            );
        }

        // #9652: Validate S6b `AgentSendMessage` and `AgentArchiveChild` offline via `seed-rpc --seed <Verb> --validate`.
        for (method, ok_params, bad_params, want_reason) in [
            (
                "AgentSendMessage",
                r#"{"session_id":"01234567","message":"follow up","idempotency_key":"m-1"}"#,
                r#"["01234567","follow up","m-1"]"#,
                rsi_common::seed_verbs::AGENT_SEND_INVALID_REQUEST,
            ),
            (
                "AgentSendMessage",
                r#"{"session_id":"12345678-1234-4123-8123-123456789abc","message":"hi","idempotency_key":"m-2"}"#,
                r#"{"session_id":"01234567","message":"hi","idempotency_key":"m-2","expires_at":"2027-01-01T00:00:00Z"}"#,
                rsi_common::seed_verbs::AGENT_SEND_INVALID_REQUEST,
            ),
            (
                "AgentArchiveChild",
                r#"{"session_id":"01234567","idempotency_key":"a-1"}"#,
                r#"["01234567","a-1"]"#,
                rsi_common::seed_verbs::AGENT_ARCHIVE_INVALID_REQUEST,
            ),
            (
                "AgentArchiveChild",
                r#"{"session_id":"12345678-1234-4123-8123-123456789abc","idempotency_key":"a-2"}"#,
                r#"{"session_id":"01234567","idempotency_key":"a-2","force":true}"#,
                rsi_common::seed_verbs::AGENT_ARCHIVE_INVALID_REQUEST,
            ),
        ] {
            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", ok_params, "--validate"]);
            assert_eq!(code, 0, "{method} ok");
            assert!(stdout.is_empty(), "{method} ok stdout");
            assert!(!dispatched, "{method} ok dispatched");

            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", bad_params, "--validate"]);
            assert_eq!(code, 1, "{method} bad");
            assert!(!dispatched, "{method} bad dispatched");
            let err: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(err["error"]["code"], "invalid_input", "{method} bad code");
            assert_eq!(err["error"]["reason"], want_reason, "{method} bad reason");
        }

        // #9661: Validate S4b wake verbs offline via `seed-rpc --seed <Verb> --validate` with non-echoing unknown-field refusals.
        for (method, ok_params, bad_params) in [
            (
                "AgentScheduleWake",
                r#"{"mode":"resume","in_seconds":60,"name":"w1","message":"wake me"}"#,
                r#"{"mode":"resume","in_seconds":60,"message":"wake me","idempotency_key":"drop","sentinel_unknown_key_9661":true}"#,
            ),
            (
                "AgentScheduleWake",
                r#"{"mode":"on_terminal","watch_session_id":"01234567","message":"child done"}"#,
                r#"["resume",60,null,null,null,"wake me"]"#,
            ),
            (
                "AgentListWakes",
                r#"{"include_disabled":true,"limit":20}"#,
                r#"{"limit":101,"sentinel_unknown_key_9661":true}"#,
            ),
            (
                "AgentCancelWake",
                r#"{"name":"w1"}"#,
                r#"{"job_id":"12345678-1234-4123-8123-123456789abc","name":"w1"}"#,
            ),
            (
                "AgentCancelWake",
                r#"{"job_id":"12345678-1234-4123-8123-123456789abc"}"#,
                r#"{"name":"background-process-1","sentinel_unknown_key_9661":true}"#,
            ),
        ] {
            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", ok_params, "--validate"]);
            assert_eq!(code, 0, "{method} ok");
            assert!(stdout.is_empty(), "{method} ok stdout");
            assert!(!dispatched, "{method} ok dispatched");

            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", bad_params, "--validate"]);
            assert_eq!(code, 1, "{method} bad");
            assert!(!dispatched, "{method} bad dispatched");
            let err: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(err["error"]["code"], "invalid_input", "{method} bad code");
            assert_eq!(
                err["error"]["reason"],
                rsi_common::seed_verbs::AGENT_WAKE_INVALID_REQUEST,
                "{method} bad reason"
            );
            assert!(
                !stdout.contains("sentinel_unknown_key_9661"),
                "{method} must not echo unknown key"
            );
        }

        // #9655: Validate S6c hook-only `ClaimBoundaryMail` and `ConfirmBoundaryMail` offline
        // #9655: via `seed-rpc --seed <Verb> --validate` and verify `--seed boundary-mail-hook` arg matching.
        for (method, ok_params, bad_params) in [
            ("ClaimBoundaryMail", r#"{}"#, r#"{"extra":true}"#),
            (
                "ConfirmBoundaryMail",
                r#"{"message_ids":["12345678-1234-4123-8123-123456789abc"]}"#,
                r#"["12345678-1234-4123-8123-123456789abc"]"#,
            ),
            (
                "ConfirmBoundaryMail",
                r#"{"message_ids":[],"provider_session_id":"p1","transcript_path":"/tmp/t.jsonl"}"#,
                r#"{"message_ids":[],"sentinel_unknown_key_9655":true}"#,
            ),
        ] {
            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", ok_params, "--validate"]);
            assert_eq!(code, 0, "{method} ok");
            assert!(stdout.is_empty(), "{method} ok stdout");
            assert!(!dispatched, "{method} ok dispatched");

            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", bad_params, "--validate"]);
            assert_eq!(code, 1, "{method} bad");
            assert!(!dispatched, "{method} bad dispatched");
            let err: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(err["error"]["code"], "invalid_input", "{method} bad code");
            assert_eq!(
                err["error"]["reason"],
                rsi_common::seed_verbs::BOUNDARY_MAIL_INVALID_REQUEST,
                "{method} bad reason"
            );
            assert!(
                !stdout.contains("sentinel_unknown_key_9655"),
                "{method} must not echo unknown key"
            );
        }

        // #9655: Direct `--seed ClaimBoundaryMail` without `--params` dispatches `Value::Null`.
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let seen = std::cell::RefCell::new(None);
        let code = run(
            vec!["--seed".to_string(), "ClaimBoundaryMail".to_string()],
            &mut stdout,
            &mut stderr,
            |_, method, params| {
                *seen.borrow_mut() = Some((method.to_string(), params));
                Ok(RpcResponse::success(
                    Some(Value::Number(1.into())),
                    serde_json::json!({"messages": []}),
                ))
            },
        );
        assert_eq!(code, 0);
        assert_eq!(
            seen.into_inner(),
            Some(("ClaimBoundaryMail".to_string(), Value::Null))
        );

        assert_eq!(
            boundary_mail_hook_args(&["boundary-mail-hook".to_string(), "--mail-only".to_string()]),
            Some(&["--mail-only".to_string()][..])
        );
        assert_eq!(
            boundary_mail_hook_args(&[
                "--seed".to_string(),
                "boundary-mail-hook".to_string(),
                "--mail-only".to_string()
            ]),
            Some(&["--mail-only".to_string()][..])
        );
        assert_eq!(
            boundary_mail_hook_args(&["--seed".to_string(), "ClaimBoundaryMail".to_string()]),
            None
        );

        // #9664: Validate S4a job verbs and `AgentScheduleWake` `mode: "when"` offline via `seed-rpc --seed <Verb> --validate`.
        for (method, ok_params, bad_params, want_reason) in [
            (
                "AgentSubmitJob",
                r#"{"kind":"build","idempotency_key":"j-1","params":{"command":"check","workspace":true}}"#,
                r#"{"kind":"build","idempotency_key":"j-1","params":{"features":["foo"],"sentinel_unknown_key_9664":true}}"#,
                rsi_common::seed_verbs::AGENT_JOB_INVALID_REQUEST,
            ),
            (
                "AgentSubmitJob",
                r#"{"kind":"test","idempotency_key":"j-2","params":{"package":"seedd","filters":["s4a"]}}"#,
                r#"{"kind":"test","idempotency_key":"j-2","params":{"filters":["--nocapture"]}}"#,
                rsi_common::seed_verbs::AGENT_JOB_INVALID_REQUEST,
            ),
            (
                "AgentGetJob",
                r#"{"job_id":"12345678-1234-4123-8123-123456789abc","log_tail_bytes":4096}"#,
                r#"{"job_id":"12345678-1234-4123-8123-123456789abc","sentinel_unknown_key_9664":true}"#,
                rsi_common::seed_verbs::AGENT_JOB_INVALID_REQUEST,
            ),
            (
                "AgentListJobs",
                r#"{"state":"running","limit":20}"#,
                r#"{"state":"queued","sentinel_unknown_key_9664":true}"#,
                rsi_common::seed_verbs::AGENT_JOB_INVALID_REQUEST,
            ),
            (
                "AgentCancelJob",
                r#"{"job_id":"12345678-1234-4123-8123-123456789abc"}"#,
                r#"["12345678-1234-4123-8123-123456789abc"]"#,
                rsi_common::seed_verbs::AGENT_JOB_INVALID_REQUEST,
            ),
            (
                "AgentScheduleWake",
                r#"{"mode":"when","when":{"jobs_terminal":["12345678-1234-4123-8123-123456789abc"]},"timeout_seconds":30,"message":"jobs done"}"#,
                r#"{"mode":"when","when":{"sentinel_unknown_key_9664":[]},"message":"bad when"}"#,
                rsi_common::seed_verbs::AGENT_WAKE_INVALID_REQUEST,
            ),
        ] {
            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", ok_params, "--validate"]);
            assert_eq!(code, 0, "{method} ok");
            assert!(stdout.is_empty(), "{method} ok stdout");
            assert!(!dispatched, "{method} ok dispatched");

            let (code, stdout, _, dispatched) =
                run_offline(&["--seed", method, "--params", bad_params, "--validate"]);
            assert_eq!(code, 1, "{method} bad");
            assert!(!dispatched, "{method} bad dispatched");
            let err: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(err["error"]["code"], "invalid_input", "{method} bad code");
            assert_eq!(err["error"]["reason"], want_reason, "{method} bad reason");
            assert!(
                !stdout.contains("sentinel_unknown_key_9664"),
                "{method} must not echo unknown key"
            );
        }

        // #9635: Unknown or excluded `Agent*` methods are rejected locally in `--seed` mode.
        let (code, stdout, stderr, dispatched) = run_offline(&["--seed", "AgentPublishSource"]);
        assert_eq!(code, 1);
        assert!(stderr.is_empty());
        assert!(!dispatched);
        let err: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            err["error"]["code"],
            rsi_common::seed_verbs::AGENT_VERB_NOT_IN_SEED
        );
    }
}
