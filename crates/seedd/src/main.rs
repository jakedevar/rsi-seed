//! #9520: `seedd`, the seed's daemon. New and thin: it owns one seed home
//! (`--home`, else `SEED_HOME`, else `~/.rsi-seed`), listens on the socket
//! inside it and answers the terminal's first calls from the seed's own
//! database through the kept crates. `rsi_common::identity` resolves the home
//! and refuses the old harness's; nothing here names a path of its own.
//!
//! #9521: the binary has no test flag. The private namespace its tests need
//! (`--isolate`, `--stub-systemd-run` until then) is made by the test harness
//! around this unchanged binary (`tests/support/isolate.rs`): with the
//! stand-in `systemd-run` a launched provider stays in the daemon's cgroup,
//! where the peer floor alone cannot restrict it. That must not be something
//! a production binary can be asked to do.

mod agent; // #9635: closed SEED_VERBS agent RPC dispatcher.
mod agent_boundary_mail; // #9655: S6c mid-turn tool-boundary mail delivery (ClaimBoundaryMail & ConfirmBoundaryMail).
mod agent_controls; // #9635: R2 sessions.parent_id ancestry walk.
mod agent_issues; // #9639: S2 Seed agent Issue binding, Reach/Creator authority, and handlers.
mod agent_jobs; // #9664: S4a Seed bounded jobs runner & Agent{Submit,Get,List,Cancel}Job.
mod agent_lifecycle; // #9646: S6/S4c Seed agent child lifecycle controls (Agent{SpawnChild,ContinueChild,Halt}).
mod agent_reads; // #9642: S3/S5 Seed agent session status & event reads under R2 seed_controls.
mod agent_wakes; // #9661: S4b Seed wakes runner & Agent{ScheduleWake,ListWakes,CancelWake}.
mod authority;
mod build_output;
mod daemon;
mod daemon_git;
mod goal_tree; // #9707: project goal tree validation, bounded check runner, operator answers.
mod harness_keys;
mod issues;
mod launch;
mod lifecycle;
mod live;
mod memory; // #9598: inspectable Seed D2 memory RPC handlers.
mod model_control;
mod model_policy;
mod owner;
mod probation_gate; // #9604: D3c seed-gate candidate & DB-copy probation verifier.
mod projects;
mod questions;
mod reading;
mod recovery;
mod repository;
mod sandbox;
mod server;
mod session_edits;
mod startup_calls;
mod tokens; // #9635: verifier-only in-memory session token registry and RAII guards.
mod tool_server;
mod unfenced; // #9680: what was started unfenced and may still run.
// #9512: `crates/rsid-jobs/src/persistence.rs` lifted unchanged (it came here
// from the spike, which #9520 removed); these three facades are the whole of
// what it needs from its old crate root.
mod error {
    pub use rsid_core::error::*;
}
mod store {
    pub use rsid_store::store::*;
}
mod store_lock {
    pub use rsid_core::store_lock::*;
}
#[allow(
    dead_code,
    unused_imports,
    clippy::all,
    clippy::pedantic,
    clippy::nursery
)]
mod persistence;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use rsi_common::identity;

const USAGE: &str = "usage:\n  seedd [--home <dir>] [--owner-stdin --run-limit-secs <n> --stop-within-secs <n>]\n  seedd --check [--home <dir>]\n  seedd --probation-gate --candidate <path> [--home <dir>]\n\n  --home            the seed home (else SEED_HOME, else ~/.rsi-seed); an old harness home is refused\n  --check           resolve and check the home, print it, create nothing, exit\n  --probation-gate  verify a candidate seedd binary against an isolated DB copy before probation\n  --candidate       candidate seedd executable to verify (required with --probation-gate)\n  --owner-stdin     standard input is a pipe from the owner of this daemon; stop at its end of file\n  --run-limit-secs  with --owner-stdin: stop this long after the first launch\n  --stop-within-secs  with --owner-stdin: exit at most this long after having to stop";

struct Args {
    home: Option<PathBuf>,
    check: bool,
    probation_gate: bool,
    candidate: Option<PathBuf>,
    owner: Option<owner::Limits>,
}

fn parse_args() -> Result<Args, String> {
    let mut raw = std::env::args_os().skip(1);
    let mut args = Args {
        home: None,
        check: false,
        probation_gate: false,
        candidate: None,
        owner: None,
    };
    let (mut owner_stdin, mut run_limit, mut stop_within) = (false, None, None);
    while let Some(arg) = raw.next() {
        match arg.to_str() {
            Some("--home") => {
                let value = raw.next().ok_or(format!("--home needs a value\n{USAGE}"))?;
                args.home = Some(PathBuf::from(value));
            }
            Some("--owner-stdin") => owner_stdin = true,
            Some(flag @ "--run-limit-secs") => run_limit = Some(seconds(flag, raw.next())?),
            Some(flag @ "--stop-within-secs") => stop_within = Some(seconds(flag, raw.next())?),
            Some("--check") => args.check = true,
            Some("--probation-gate") => args.probation_gate = true,
            Some("--candidate") => {
                let value = raw
                    .next()
                    .ok_or(format!("--candidate needs a value\n{USAGE}"))?;
                args.candidate = Some(PathBuf::from(value));
            }
            _ => return Err(format!("unknown argument {arg:?}\n{USAGE}")),
        }
    }
    if args.check && args.probation_gate {
        return Err(format!(
            "--check and --probation-gate cannot be combined\n{USAGE}"
        ));
    }
    if args.probation_gate && args.candidate.is_none() {
        return Err(format!(
            "--probation-gate requires --candidate <path>\n{USAGE}"
        ));
    }
    if !args.probation_gate && args.candidate.is_some() {
        return Err(format!(
            "--candidate is valid only with --probation-gate\n{USAGE}"
        ));
    }
    args.owner = match (owner_stdin, run_limit, stop_within) {
        (false, None, None) => None,
        (true, Some(run), Some(stop)) => Some(owner::Limits { run, stop }),
        _ => {
            return Err(format!(
                "--owner-stdin, --run-limit-secs and --stop-within-secs go together\n{USAGE}"
            ));
        }
    };
    Ok(args)
}

fn seconds(flag: &str, value: Option<std::ffi::OsString>) -> Result<Duration, String> {
    value
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
        .filter(|&seconds| seconds > 0)
        .map(Duration::from_secs)
        .ok_or(format!(
            "{flag} needs a positive number of seconds\n{USAGE}"
        ))
}

fn names(names: &[std::ffi::OsString]) -> String {
    let mut names: Vec<String> = names
        .iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.join(",")
}

fn main() -> ExitCode {
    // #9517: first, before anything is read or started: shed the old harness's environment.
    let removed = identity::enter_process();
    // The two helper modes of the daemon binary, by name from the old daemon's
    // `main`. The worker fence reaches this binary through `/proc/<pid>/exe`:
    // inside the worker's scope it installs the Landlock ruleset and execs the
    // provider (hub #6636), or execs a program with only the environment the
    // launcher carried (#7810). Without them every enforced launch fails its
    // canary. No thread exists yet: the fence helper may unshare a namespace.
    {
        let raw: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        if let Some((mode, rest)) = raw.split_first() {
            if mode == rsid_leaf::worker_fs_isolation::landlock::HELPER_FLAG {
                std::process::exit(rsid_providers::worker_isolation::exec_helper_main(rest));
            }
            if mode == rsid_providers::worker_isolation::scoped_env::FLAG {
                std::process::exit(rsid_providers::worker_isolation::scoped_env::exec_main(
                    rest,
                ));
            }
        }
    }
    // Review b1ee156d: the daemon gives git no way around the walk of
    // `repository.rs`. After the helper modes (a provider's own command
    // carries git variables the launch stamped on it) and before anything is
    // resolved, every `GIT_*` variable this process inherited is removed, so
    // no git the daemon starts, and no session it launches, is redirected by
    // the environment the daemon happened to be started in.
    let git_removed = shed_git_environment();
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let bound = match identity::enter(args.home.as_deref()) {
        Ok(bound) => bound,
        Err(refusal) => {
            eprintln!("seedd: refusing to start: {refusal}");
            return ExitCode::from(u8::try_from(identity::HOME_REFUSAL_EXIT_CODE).unwrap_or(78));
        }
    };
    // Read before the bound home replaces the environment's name for it.
    let named = identity::home_as_named(args.home.as_deref(), &bound.home);
    eprintln!(
        "seedd identity: home={} socket={} database={} slice={} build={} test_seam={} old_harness_env_removed=[{}] old_harness_valued_removed=[{}] path_entries_dropped={} git_env_removed=[{}]",
        bound.home.display(),
        bound.socket.display(),
        identity::database_path().display(),
        identity::SLICE_WORKERS,
        daemon::BUILD_SHA,
        identity::TEST_SEAM_BUILD,
        names(&removed.old_names),
        names(&removed.foreign_valued),
        removed.path_entries_dropped,
        git_removed.join(","),
    );
    if args.check {
        return ExitCode::SUCCESS;
    }
    if args.probation_gate {
        let Some(candidate) = args.candidate.as_deref() else {
            eprintln!("--probation-gate requires --candidate <path>\n{USAGE}");
            return ExitCode::from(2);
        };
        return probation_gate::run(bound, candidate);
    }
    // #9517 left this open: the provider child, and any helper an agent runs
    // inside it, must resolve this daemon's home and not the default one. Every
    // child inherits the daemon's environment, so the home it bound is put
    // there once.
    // SAFETY: no thread exists yet; the runtime is built below.
    unsafe {
        std::env::set_var(identity::ENV_HOME, &bound.home);
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .init();
    // After the last `set_var`: watching the owner starts the first thread.
    let owner = match args.owner.map(owner::Owner::watch_stdin).transpose() {
        Ok(owner) => owner,
        Err(error) => {
            eprintln!("seedd: cannot watch the owner's pipe: {error}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("seedd: no async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(daemon::run(bound, &named, owner)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("seedd: {error}");
            ExitCode::FAILURE
        }
    };
    // Every task has ended; a blocking read left behind must not keep the
    // process alive after its socket is gone.
    runtime.shutdown_timeout(Duration::from_secs(2));
    eprintln!(
        "seedd env: read=[{}] refused=[{}]",
        identity::env_names_read().join(","),
        identity::env_names_refused().join(","),
    );
    code
}

/// Remove every `GIT_*` variable from this process's environment and name
/// them, sorted. All of them, not a list of the ones known to redirect a
/// repository (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`,
/// `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`,
/// `GIT_INDEX_FILE`, `GIT_NAMESPACE`, `GIT_CEILING_DIRECTORIES`,
/// `GIT_CONFIG*`, `GIT_EXEC_PATH`, `GIT_TEMPLATE_DIR`, `GIT_TRACE*`, ...): a
/// list of what git may follow is never complete. What a session needs is
/// stamped on its own command by the launch.
fn shed_git_environment() -> Vec<String> {
    let mut removed: Vec<String> = identity::env_names()
        .into_iter()
        .filter(|name| name.to_string_lossy().starts_with("GIT_"))
        .map(|name| {
            // SAFETY: no thread exists yet; the runtime is built later.
            unsafe {
                std::env::remove_var(&name);
            }
            name.to_string_lossy().into_owned()
        })
        .collect();
    removed.sort();
    removed
}
