//! Which RPC surface a daemon-socket peer gets (hub #6678).
//!
//! The socket is trust-by-ownership. A worker that can connect (including one
//! granted the socket by Landlock) could otherwise drop its session
//! token and reach the whole tokenless operator surface (for example
//! `UpdateDaemonConfig worker_fs_isolation=off`). This module classifies a
//! connected peer once, at accept: on Linux the peer's `SO_PEERCRED` pid names
//! its cgroup in `/proc/<pid>/cgroup`, and a peer inside `seed-workers.slice` is
//! restricted to the declared attributed verbs (`Agent*`, the read verbs and the
//! hook verbs of `rsi_common::rpc_verb_registry`), and without a session token
//! to [`TOKENLESS_WORKER_READS`] only (hub #6842 item 1): an unattributed read
//! is unscoped, so a worker that dropped its token could otherwise read any
//! session's transcript. Everything a worker tree calls today is in that set
//! (the inventory test below), so hooks, `seed-rpc` and `seed-agent-mcp` keep
//! working; tokened calls still pass the daemon's own agent gate afterwards.
//!
//! On a shared host the old harness's workers, jobs and build tools get the
//! worker surface too (#9534). Its job ids convey no authority here. A test
//! client can drive a daemon in its very own unit, never one in a sibling
//! unit or detached from it. The seed refuses to start inside its own worker
//! slice or jobs (see the placement probe in [`PeerClass::from_cgroups`]).
//! Other valid placements, including the operator's shell and TUI, retain
//! the full surface. An unreadable or malformed peer is restricted: failing
//! open would let a worker send a request and exit before the daemon looks.
//!
//! The cgroup is read for the process that holds the peer end, never for a
//! recycled pid (hub #6842 item 5): `SO_PEERPIDFD` must still name a live
//! process with that pid after the read, or the peer is restricted. Residuals:
//! a kernel before 6.5 has no `SO_PEERPIDFD`, so there the `SO_PEERCRED` pid is
//! read unconfirmed; and the classification is the cgroup the peer is in, so a
//! same-UID process that moves itself into a cgroup outside the slice (writing
//! its pid to a writable `cgroup.procs` of the delegated `user@UID.service`
//! subtree, open under `worker_fs_isolation` `off` or `probe`; `enforce` grants
//! `/sys` read-only, `SYSTEM_RO`) is classified by where it moved (hub #6842 item 4).
//!
//! Job units (hub #6638 slice 1, #6842 item 2): a `seed-job-<id>.service` unit
//! runs in `seed-build.slice`, outside the worker slice, yet a `test` or `build`
//! job runs worker-submitted code (a `build.rs`, a `#[test]`) that could
//! connect to the socket and get the whole tokenless operator surface. So a
//! peer inside a job unit is [`PeerClass::JobUnit`] and the daemon resolves the
//! job with [`job_scope`]. A job of a manager-only kind (`landing`,
//! `cloud_gate`, `cloud_sweep`, `bench`) and a `test` or `build` job owned by
//! the appointed manager or an Epic lead keep the full surface, as before;
//! every other job (a worker's `test` or `build`) gets [`PeerScope::Job`]: the
//! worker verb set plus the tokenless governor calls the cargo-slot wrapper
//! makes inside every job ([`JOB_GOVERNOR_METHODS`]). A job unit whose id is
//! malformed, whose job row is gone or whose owner cannot be resolved gets
//! [`PeerScope::Job`] too (fail closed). Residual: units outside `seed-job-*`
//! in `seed-build.slice` (the daemon's own tool builds) still run unrestricted;
//! bwrap containment of Linux test and build payloads is the rest of hub #6638.
//!
//! #1552: macOS reads the `LOCAL_PEERTOKEN` pid and its resource coalition, which only launchd assigns and fork, setsid and double forks keep.
//! #1552: a peer in the daemon's own launchd coalition (every process the daemon started, the daemon excepted) is a worker.
//! #1552: the daemon starts each `seed-job-<id>` service suspended and records its coalition before resuming it; that coalition stays the job's unit until it is empty.
//! #1552: an unrecorded coalition (a job of an earlier daemon) is a job's only while its oldest member is the launchd-started job wrapper.
//! #1552: a missing launchd-started founder, an unreadable founder argv or an incomplete process list restricts the peer and is never cached.
//! #1552: an unreadable or recycled peer (token pid version changed) is a worker, and an unreadable daemon coalition restricts every peer.
//! #1552: a daemon outside its own launchd job (`scripts/dev-daemon.sh`, a test daemon) restricts its own process tree and reparented orphans in its coalition.
//! #1552: there, a peer whose ancestry reaches its coalition founder (the oldest live member, launchd-started) without the daemon keeps the full surface.
//! #1552: residuals (hub #8654): a process launchd starts on a worker's request (`launchctl submit`, LaunchAgents, `open -a`, login items, osascript or XPC helpers) gets a new coalition.
//! #1552: residual (hub #8654): an earlier daemon's job whose wrapper exited reads as no job if its oldest survivor looks launchd-started.
//! #1556: the audit token counts only while its process holds the peer end of the accepted socket, so a peer pid reused before `LOCAL_PEERTOKEN` is read is a worker.
//! #1552: other systems have no peer check, as the residual `daemon_socket_reachable` says (`rsi_common::worker_fs_isolation`).

use rsi_common::canvas::{CanvasError, MAX_FRAME_BYTES, PUBLISH_METHOD, ValidatedCanvas};
use rsi_common::identity::{self, old_harness};
use rsi_common::rpc::{INVALID_PARAMS, RpcError, RpcRequest, RpcResponse};
#[cfg(target_os = "macos")]
pub mod coalition;
mod origin;
pub use origin::{ConnectionOrigin, FileId, OperatorClients, ProcView};

use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_RPC_FRAME: usize = 32 * 1024 * 1024;
// #9621: Bound restricted-peer frames to 256 KiB (<= 2 MiB across 8 concurrent restricted peers).
pub const MAX_RESTRICTED_RPC_FRAME: usize = 256 * 1024;

pub async fn read_rpc_frame<'a>(
    reader: &mut (impl AsyncBufRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &'a mut Vec<u8>,
) -> io::Result<Option<&'a str>> {
    read_rpc_frame_for_peer(PeerScope::Unrestricted, reader, writer, frame).await
}

// #9621: Read one JSON-RPC line frame capped at 32 MiB for Unrestricted peers and 256 KiB for Worker/Job peers.
pub async fn read_rpc_frame_for_peer<'a>(
    peer: PeerScope,
    reader: &mut (impl AsyncBufRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &'a mut Vec<u8>,
) -> io::Result<Option<&'a str>> {
    let limit = match peer {
        PeerScope::Unrestricted => MAX_RPC_FRAME,
        PeerScope::Worker | PeerScope::Job => MAX_RESTRICTED_RPC_FRAME,
    };
    frame.clear();
    if reader
        .take((limit + 1) as u64)
        .read_until(b'\n', frame)
        .await?
        == 0
    {
        return Ok(None);
    }
    if frame.len() > limit {
        let response = RpcResponse::error(
            None,
            RpcError {
                code: INVALID_PARAMS,
                message: "too_large".into(),
                data: Some(serde_json::json!({"code":"too_large"})),
            },
        );
        writer
            .write_all(serde_json::to_string(&response)?.as_bytes())
            .await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        return Ok(None);
    }
    let line =
        std::str::from_utf8(frame).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    Ok(Some(line))
}

/// The systemd slice every worker provider scope runs under
/// (`rsid_ops::process_scope::SCOPE_SLICE`).
pub const WORKER_SLICE: &str = rsi_common::identity::SLICE_WORKERS;
/// Typed refusal code (message prefix and `data.code`).
pub const REASON_WORKER_SCOPE_DENIED: &str = "worker_scope_operator_rpc_denied";
/// Typed refusal for a tokenless attributed call from a worker scope
/// (hub #6842 item 1): the method is not operator-only, but without a token
/// nothing scopes it to the caller (a tokenless `GetConversation` reads any
/// session of any project).
pub const REASON_WORKER_SCOPE_TOKEN_REQUIRED: &str = "worker_scope_token_required";
/// The only methods a worker-scope peer may call WITHOUT a session token: the
/// two target-free reads whose handlers ignore the token entirely, so a
/// tokenless reply equals a tokened one. Callers that make them tokenless:
/// `rsid-health-probe` (`scripts/rsid-health.sh`, a bare `GetHealthStatus`)
/// and the TUI client's capability negotiation (`GetDaemonCapabilities`,
/// `rsi_tui_base::client`, tokenless when `$SEED_SESSION_TOKEN` is unset).
/// A closed list: never derived from the registry, so a new unscoped read is
/// not tokenless from a worker until it is reviewed here.
pub const TOKENLESS_WORKER_READS: [&str; 2] = ["GetHealthStatus", "GetDaemonCapabilities"];

/// The tokenless resource-governor calls the cargo-slot wrapper
/// (`scripts/cargo-slot`) makes from inside every build and test job unit: a
/// lease grants a build slot only. A [`PeerScope::Job`] peer may call them;
/// a [`PeerScope::Worker`] peer may not (hub #6842 item 6).
pub const JOB_GOVERNOR_METHODS: [&str; 2] = ["AcquireAdmission", "ReleaseAdmission"];

/// The RPC surface one connection gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerScope {
    /// The full surface, exactly as before hub #6678.
    Unrestricted,
    /// A peer inside a worker scope: only the declared attributed verbs.
    Worker,
    /// A peer inside a daemon job unit that runs worker-submitted code (hub
    /// #6638): the worker surface plus [`JOB_GOVERNOR_METHODS`].
    Job,
}

/// The classification of a connected peer before a job unit is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerClass {
    /// The scope is known from the cgroup alone.
    Scope(PeerScope),
    /// The peer is inside `seed-job-<id>.service`; `None` when the id is not a
    /// UUID. The daemon resolves it with [`job_scope`] (fail closed to
    /// [`PeerScope::Job`] when the job or its owner cannot be read).
    JobUnit(Option<uuid::Uuid>),
}

// #9635: Accepted peer classification plus exact Linux `seed-worker-*.scope` unit name under `seed-workers.slice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    pub scope: PeerScope,
    pub worker_unit: Option<String>,
}

impl PeerIdentity {
    // #9635: Classify an accepted daemon-socket peer and extract its exact Linux worker unit name (None off Linux).
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn of_stream(stream: &tokio::net::UnixStream) -> Self {
        use std::os::fd::AsFd;
        let pid = stream.peer_cred().ok().and_then(|cred| cred.pid());
        let Some(peer) = peer_cgroup(stream.as_fd(), pid, read_proc_cgroup) else {
            return Self {
                scope: PeerScope::Worker,
                worker_unit: None,
            };
        };
        Self::from_cgroups(Some(&peer), own_cgroup())
    }

    // #9635: macOS peer identity uses launchd coalition classification and carries no Linux scope unit.
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn of_stream(stream: &tokio::net::UnixStream) -> Self {
        let scope = match coalition::of_stream(stream) {
            PeerClass::Scope(scope) => scope,
            PeerClass::JobUnit(_) => PeerScope::Job,
        };
        Self {
            scope,
            worker_unit: None,
        }
    }

    // #9635: Non-Linux/non-macOS Unix carries no cgroup unit identity.
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    #[must_use]
    pub fn of_stream(_stream: &tokio::net::UnixStream) -> Self {
        Self {
            scope: PeerScope::Unrestricted,
            worker_unit: None,
        }
    }

    // #9635: Pure cgroup-based peer identity resolution: extracts `worker_unit` only for
    // #9635: non-foreign `PeerScope::Worker` peers under `seed-workers.slice`. A valid mixed
    // #9635: job+worker cgroup record never receives a `worker_unit` and classifies as `Job`.
    #[must_use]
    pub fn from_cgroups(peer: Option<&str>, own: Option<&str>) -> Self {
        let scope = match PeerClass::from_cgroups(peer, own) {
            PeerClass::Scope(scope) => scope,
            PeerClass::JobUnit(_) => PeerScope::Job,
        };
        if scope != PeerScope::Unrestricted
            && peer.is_some_and(|cgroup| {
                !has_foreign_worker_cgroup(cgroup) && job_unit_in_cgroup(cgroup).is_some()
            })
        {
            return Self {
                scope: PeerScope::Job,
                worker_unit: None,
            };
        }
        let worker_unit = if scope == PeerScope::Worker {
            peer.and_then(|cgroup| {
                if has_foreign_worker_cgroup(cgroup) {
                    None
                } else {
                    worker_unit_in_cgroup(cgroup)
                }
            })
        } else {
            None
        };
        Self { scope, worker_unit }
    }
}

// #9635: True when any valid cgroup line places the peer in an old-harness slice or unit.
fn has_foreign_worker_cgroup(cgroup: &str) -> bool {
    if cgroup.is_empty() || cgroup.contains(['\0', '\r']) {
        return true;
    }
    for line in cgroup.lines() {
        let Some(path) = cgroup_path(line) else {
            return true;
        };
        if path.split('/').any(|name| {
            matches!(name, old_harness::SLICE_WORKERS | old_harness::SLICE_BUILD)
                || old_harness_unit(name)
                || (name.ends_with(".service") && old_harness::owns_unit(name))
        }) {
            return true;
        }
    }
    false
}

// #9635: Extract the exact `seed-worker-*.scope` segment immediately beneath `seed-workers.slice`
// #9635: from a verified `/proc/<pid>/cgroup` file (`None` if malformed, absent, or conflicting across hierarchies).
#[must_use]
pub fn worker_unit_in_cgroup(cgroup: &str) -> Option<String> {
    if cgroup.is_empty() || cgroup.contains(['\0', '\r']) {
        return None;
    }
    let mut found: Option<&str> = None;
    for line in cgroup.lines() {
        let path = cgroup_path(line)?;
        let mut parts = path.split('/');
        while let Some(component) = parts.next() {
            if component == WORKER_SLICE
                && let Some(unit) = parts.next()
                && unit.starts_with(identity::WORKER_UNIT_PREFIX)
                && unit.ends_with(".scope")
            {
                match found {
                    None => found = Some(unit),
                    Some(prev) if prev == unit => {}
                    Some(_) => return None,
                }
            }
        }
    }
    found.map(str::to_string)
}

impl PeerClass {
    /// Classify the peer of an accepted daemon-socket connection.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn of_stream(stream: &tokio::net::UnixStream) -> Self {
        use std::os::fd::AsFd;
        let pid = stream.peer_cred().ok().and_then(|cred| cred.pid());
        let Some(peer) = peer_cgroup(stream.as_fd(), pid, read_proc_cgroup) else {
            return Self::Scope(PeerScope::Worker);
        };
        Self::from_cgroups(Some(&peer), own_cgroup())
    }

    /// #1552: the peer's launchd coalition, failing closed (see [`coalition::classify`]).
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn of_stream(stream: &tokio::net::UnixStream) -> Self {
        coalition::of_stream(stream)
    }

    /// No cgroup identity off Linux: every peer keeps the full surface.
    /// Unix only: there is no daemon socket type elsewhere (hub #6842 item 8).
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    #[must_use]
    pub fn of_stream(_stream: &tokio::net::UnixStream) -> Self {
        Self::Scope(PeerScope::Unrestricted)
    }

    /// Pure classification from the peer's and the daemon's own
    /// `/proc/<pid>/cgroup` contents. With no peer, seedd's startup probe
    /// (`refuse_own_worker_placement`) relies on the historical unrestricted
    /// result to reject a daemon inside a seed worker slice or job. Never
    /// extend that probe to the old harness or use it for a missing live peer.
    #[must_use]
    pub fn from_cgroups(peer: Option<&str>, own: Option<&str>) -> Self {
        let Some(peer) = peer else {
            return if own
                .is_some_and(|own| in_worker_scope(own) || job_unit_in_cgroup(own).is_some())
            {
                Self::Scope(PeerScope::Unrestricted)
            } else {
                Self::Scope(PeerScope::Worker)
            };
        };
        // #9621: Reject NUL or CR before str::lines() strips trailing "\r\n" from malformed records.
        if peer.is_empty() || peer.contains(['\0', '\r']) {
            return Self::Scope(PeerScope::Worker);
        }
        let mut foreign_worker = false;
        let mut concrete_unit = false;
        for line in peer.lines() {
            let Some(path) = cgroup_path(line) else {
                return Self::Scope(PeerScope::Worker);
            };
            foreign_worker |= path.split('/').any(|name| {
                matches!(name, old_harness::SLICE_WORKERS | old_harness::SLICE_BUILD)
                    || old_harness_unit(name)
                    // #9621: Restrict every old-harness service unit while keeping concrete_unit on old_harness_unit.
                    || (name.ends_with(".service") && old_harness::owns_unit(name))
            });
            if let Some((_, unit)) = path.rsplit_once('/') {
                concrete_unit |= old_harness_unit(unit)
                    || (unit.starts_with(identity::WORKER_UNIT_PREFIX) && unit.ends_with(".scope"))
                    || (unit.starts_with(identity::JOB_UNIT_PREFIX) && unit.ends_with(".service"));
            }
        }
        // Compare the complete kernel records, including all hierarchies
        // and ancestors. A common slice, leaf name or prefix proves nothing.
        if concrete_unit && own == Some(peer) {
            return Self::Scope(PeerScope::Unrestricted);
        }
        if foreign_worker || in_worker_scope(peer) {
            return Self::Scope(PeerScope::Worker);
        }
        match job_unit_in_cgroup(peer) {
            Some(unit) => Self::JobUnit(unit),
            None => Self::Scope(PeerScope::Unrestricted),
        }
    }
}

/// Validate every record before trusting an otherwise unknown placement.
/// The unified hierarchy has no controllers. A v1 line may name several.
/// Colons in the path are data.
fn cgroup_path(line: &str) -> Option<&str> {
    let (id, rest) = line.split_once(':')?;
    let (controllers, path) = rest.split_once(':')?;
    let components = path.strip_prefix('/')?;
    if line.contains(['\0', '\r'])
        || (!components.is_empty()
            && components
                .split('/')
                .any(|part| matches!(part, "" | "." | "..")))
    {
        return None;
    }
    if id == "0" {
        return controllers.is_empty().then_some(path);
    }
    if !id.bytes().all(|b| b.is_ascii_digit())
        || id.parse::<u32>().ok()? == 0
        || controllers.contains(['/', ' ', '\t'])
        || controllers.split(',').any(str::is_empty)
    {
        return None;
    }
    Some(path)
}

/// The build slice can be overridden for tool services, and only some job
/// kinds even request it. Recognise their unit components independently.
fn old_harness_unit(name: &str) -> bool {
    (name.ends_with(".scope")
        && (name.starts_with(old_harness::WORKER_UNIT_PREFIX)
            || name.starts_with(old_harness::LANDER_UNIT_PREFIX)))
        || (name.ends_with(".service")
            && (name.starts_with(old_harness::JOB_UNIT_PREFIX)
                || old_harness::TOOL_SERVICE_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))))
}

/// The scope of a job unit's peer once its job is read. A manager-only job
/// kind keeps the full surface, as does a `test` or `build` job whose owner is
/// the appointed manager or an Epic lead (`owner_is_manager_or_lead`: the
/// owner's current authority, `false` when it cannot be read); any other job
/// runs a worker's code and gets [`PeerScope::Job`].
#[must_use]
pub fn job_scope(
    kind: rsi_common::agent_jobs::JobKind,
    owner_is_manager_or_lead: bool,
) -> PeerScope {
    use rsi_common::agent_jobs::JobKind;
    match kind {
        JobKind::Landing | JobKind::CloudGate | JobKind::CloudSweep | JobKind::Bench => {
            PeerScope::Unrestricted
        }
        JobKind::Test | JobKind::Build if owner_is_manager_or_lead => PeerScope::Unrestricted,
        JobKind::Test | JobKind::Build => PeerScope::Job,
    }
}

/// The innermost `seed-job-<id>.service` path segment of a cgroup file:
/// `Some(Some(id))` for a job unit, `Some(None)` for a job-shaped unit whose id
/// is not a UUID, `None` outside every job unit.
#[must_use]
pub fn job_unit_in_cgroup(cgroup: &str) -> Option<Option<uuid::Uuid>> {
    cgroup
        .lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .flat_map(|path| path.rsplit('/'))
        .find(|segment| {
            segment.starts_with(rsi_common::identity::JOB_UNIT_PREFIX)
                && segment.ends_with(".service")
        })
        .map(|segment| {
            segment
                .strip_prefix(rsi_common::identity::JOB_UNIT_PREFIX)
                .and_then(|rest| rest.strip_suffix(".service"))
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
        })
}

fn screen_canvas_frame(line: &str) -> Result<(), RpcResponse> {
    #[derive(serde::Deserialize)]
    struct Header<'a> {
        method: String,
        id: Option<serde_json::Value>,
        #[serde(borrow)]
        params: Option<&'a serde_json::value::RawValue>,
    }
    let Ok(header) = serde_json::from_str::<Header>(line) else {
        return Ok(());
    };
    if header.method != PUBLISH_METHOD {
        return Ok(());
    }
    let result = if rsi_common::canvas::strip_frame_terminator(line).len() > MAX_FRAME_BYTES {
        Err(CanvasError::TooLarge)
    } else {
        ValidatedCanvas::from_json(header.params.map_or("", |raw| raw.get())).map(|_| ())
    };
    result.map_err(|error| {
        RpcResponse::error(
            header.id,
            RpcError {
                code: INVALID_PARAMS,
                message: error.code().into(),
                data: Some(serde_json::json!({"code": error.code()})),
            },
        )
    })
}

impl PeerScope {
    /// The scope the cgroups alone give; a peer inside a job unit is
    /// [`PeerScope::Job`] here (the daemon resolves the job through
    /// [`PeerClass`] and [`job_scope`] instead).
    #[must_use]
    pub fn from_cgroups(peer: Option<&str>, own: Option<&str>) -> Self {
        match PeerClass::from_cgroups(peer, own) {
            PeerClass::Scope(scope) => scope,
            PeerClass::JobUnit(_) => Self::Job,
        }
    }

    /// Parse one request line read from this connection and screen it. `Err`
    /// is the response to send instead of dispatching: the parse failure, or
    /// the [`Self::refusal`] of a request [`Self::admits`] refuses.
    pub fn screen(self, line: &str) -> Result<RpcRequest, RpcResponse> {
        screen_canvas_frame(line)?;
        let request = serde_json::from_str::<RpcRequest>(line).map_err(|e| {
            RpcResponse::error(
                None,
                RpcError {
                    code: INVALID_PARAMS,
                    message: format!("Failed to parse request: {}", e),
                    data: None,
                },
            )
        })?;
        if !self.admits(&request) {
            return Err(Self::refusal(&request));
        }
        Ok(request)
    }

    /// May this connection send `request` (its method, with or without a
    /// session token)?
    #[must_use]
    pub fn admits(self, request: &RpcRequest) -> bool {
        self.may_call(&request.method, request.session_token.is_some())
    }

    /// May this connection call `method`, carrying a token or not? A worker
    /// peer reaches only the declared attributed verbs, and without a token
    /// only [`TOKENLESS_WORKER_READS`] (hub #6842 item 1). A token is checked
    /// afterwards by the daemon's agent gate, so a made-up one is refused
    /// there and never reaches an unscoped read.
    #[must_use]
    pub fn may_call(self, method: &str, has_token: bool) -> bool {
        if self == Self::Unrestricted {
            return true;
        }
        if self == Self::Job && JOB_GOVERNOR_METHODS.contains(&method) {
            return true;
        }
        if rsi_common::rpc_verb_registry::audience_of(method).is_none() {
            return false;
        }
        has_token || TOKENLESS_WORKER_READS.contains(&method)
    }

    /// The typed refusal for a request [`Self::admits`] refuses: operator-only
    /// methods get [`REASON_WORKER_SCOPE_DENIED`], token or not; a declared
    /// verb sent without a token gets [`REASON_WORKER_SCOPE_TOKEN_REQUIRED`].
    #[must_use]
    pub fn refusal(request: &RpcRequest) -> RpcResponse {
        let (code, message) = if rsi_common::rpc_verb_registry::audience_of(&request.method)
            .is_none()
        {
            (
                REASON_WORKER_SCOPE_DENIED,
                format!(
                    "{REASON_WORKER_SCOPE_DENIED}: method `{}` is operator-only and this connection comes from a worker scope ({WORKER_SLICE}); use the Agent* verbs with $SEED_SESSION_TOKEN",
                    request.method
                ),
            )
        } else {
            (
                REASON_WORKER_SCOPE_TOKEN_REQUIRED,
                format!(
                    "{REASON_WORKER_SCOPE_TOKEN_REQUIRED}: method `{}` from a worker scope ({WORKER_SLICE}) must carry the caller's $SEED_SESSION_TOKEN; session transport unavailable: technical_impasse. Stop and hand off this refusal; do not search for credentials or tokens",
                    request.method
                ),
            )
        };
        RpcResponse::error(
            request.id.clone(),
            RpcError {
                code: INVALID_PARAMS,
                message,
                data: Some(serde_json::json!({ "code": code })),
            },
        )
    }
}

/// True when any line of a `/proc/<pid>/cgroup` file places the process under
/// [`WORKER_SLICE`] (an exact path component, cgroup v2 or a v1 hierarchy).
#[must_use]
pub fn in_worker_scope(cgroup: &str) -> bool {
    cgroup
        .lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .any(|path| {
            path.split('/').any(|component| {
                // #9621: Recognize standalone seed-worker-*.scope units symmetrically with concrete_unit.
                component == WORKER_SLICE
                    || (component.starts_with(identity::WORKER_UNIT_PREFIX)
                        && component.ends_with(".scope"))
            })
        })
}

/// The cgroup of the peer of `socket`, whose `SO_PEERCRED` pid is `pid`, read
/// through `read` (`/proc/<pid>/cgroup`), or `None` when it cannot be proven
/// to be that peer's (hub #6842 item 5). The pid was recorded at connect and
/// the read happens later, so the connector may have exited and its pid been
/// recycled by a process outside the slice. `SO_PEERPIDFD` names the peer
/// process itself: the read counts only when that process still holds the
/// same pid after it, since a pid is not reused while its process (or zombie)
/// exists. A pidfd the kernel refuses for any other reason fails closed.
///
/// Residual: a kernel without `SO_PEERPIDFD` (before Linux 6.5) answers
/// `ENOPROTOOPT`, and there the pid is read unconfirmed, as before.
#[cfg(target_os = "linux")]
fn peer_cgroup(
    socket: std::os::fd::BorrowedFd<'_>,
    pid: Option<i32>,
    read: impl Fn(i32) -> Option<String>,
) -> Option<String> {
    let pid = pid.filter(|pid| *pid > 0)?;
    let pidfd = match peer_pidfd(socket) {
        PeerPidfd::Open(pidfd) => pidfd,
        PeerPidfd::Unsupported => return read(pid),
        PeerPidfd::Refused => return None,
    };
    let cgroup = read(pid)?;
    (pidfd_pid(&pidfd) == Some(pid)).then_some(cgroup)
}

/// What `getsockopt(SO_PEERPIDFD)` gave.
#[cfg(target_os = "linux")]
enum PeerPidfd {
    Open(std::os::fd::OwnedFd),
    /// `ENOPROTOOPT`: the kernel predates the option.
    Unsupported,
    /// Any other failure (the peer is gone, no peer pid): fail closed.
    Refused,
}

#[cfg(target_os = "linux")]
fn peer_pidfd(socket: std::os::fd::BorrowedFd<'_>) -> PeerPidfd {
    use nix::libc;
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut fd: libc::c_int = -1;
    // A length that does not fit is 0, which the kernel refuses: fail closed.
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).unwrap_or(0);
    // SAFETY: `socket` is a live borrowed descriptor; `fd` and `len` are valid
    // for writes of the `c_int` and `socklen_t` the option returns.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &raw mut len,
        )
    };
    if rc == 0 && fd >= 0 {
        // SAFETY: on success the kernel installed `fd`, a new descriptor this
        // process owns and nothing else refers to.
        return PeerPidfd::Open(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
    }
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOPROTOOPT) {
        return PeerPidfd::Unsupported;
    }
    PeerPidfd::Refused
}

/// The pid a pidfd names now, from its `fdinfo` (`-1` once it was reaped).
#[cfg(target_os = "linux")]
fn pidfd_pid(pidfd: &std::os::fd::OwnedFd) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()));
    fdinfo_pid(&fdinfo.ok()?)
}

/// The `Pid:` field of a pidfd's `fdinfo`.
#[cfg(target_os = "linux")]
fn fdinfo_pid(fdinfo: &str) -> Option<i32> {
    fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|value| value.trim().parse().ok())
}

#[cfg(target_os = "linux")]
fn read_proc_cgroup(pid: i32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()
}

/// The daemon's own cgroup, read once: it does not move while it runs.
#[cfg(target_os = "linux")]
fn own_cgroup() -> Option<&'static str> {
    static OWN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    OWN.get_or_init(|| std::fs::read_to_string("/proc/self/cgroup").ok())
        .as_deref()
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn rpc_frame_limit_answers_with_the_typed_refusal() {
        let mut frame = Vec::new();
        let mut reply = Vec::new();
        let mut input = vec![b' '; MAX_RPC_FRAME + 1];
        input[MAX_RPC_FRAME - 1] = b'\n';
        let line = read_rpc_frame(&mut &input[..MAX_RPC_FRAME], &mut reply, &mut frame)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.len(), MAX_RPC_FRAME);
        assert!(line.ends_with('\n'));

        input[MAX_RPC_FRAME - 1] = b' ';
        input[MAX_RPC_FRAME] = b'\n';
        assert!(
            read_rpc_frame(&mut input.as_slice(), &mut reply, &mut frame)
                .await
                .unwrap()
                .is_none()
        );
        assert!(reply.ends_with(b"\n"));
        let response: RpcResponse = serde_json::from_slice(&reply).unwrap();
        let error = response.error.unwrap();
        assert_eq!(error.code, INVALID_PARAMS);
        assert_eq!(error.data.unwrap()["code"], "too_large");
    }

    // #9621: Verify read_rpc_frame_for_peer enforces MAX_RESTRICTED_RPC_FRAME on Worker/Job while Unrestricted accepts larger frames.
    #[tokio::test]
    async fn read_rpc_frame_for_peer_caps_restricted_peers_and_allows_unrestricted() {
        assert_eq!(MAX_RESTRICTED_RPC_FRAME, 256 * 1024);

        let mut at_cap = vec![b' '; MAX_RESTRICTED_RPC_FRAME];
        at_cap[MAX_RESTRICTED_RPC_FRAME - 1] = b'\n';

        let mut over_cap = vec![b' '; MAX_RESTRICTED_RPC_FRAME + 1];
        over_cap[MAX_RESTRICTED_RPC_FRAME] = b'\n';

        for peer in [PeerScope::Worker, PeerScope::Job] {
            let mut frame = Vec::new();
            let mut reply = Vec::new();
            let line =
                read_rpc_frame_for_peer(peer, &mut at_cap.as_slice(), &mut reply, &mut frame)
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(line.len(), MAX_RESTRICTED_RPC_FRAME);
            assert!(line.ends_with('\n'));
            assert!(reply.is_empty());

            assert!(
                read_rpc_frame_for_peer(peer, &mut over_cap.as_slice(), &mut reply, &mut frame)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(reply.ends_with(b"\n"));
            let response: RpcResponse = serde_json::from_slice(&reply).unwrap();
            let error = response.error.unwrap();
            assert_eq!(error.code, INVALID_PARAMS);
            assert_eq!(error.message, "too_large");
            assert_eq!(error.data.unwrap()["code"], "too_large");
        }

        let mut frame = Vec::new();
        let mut reply = Vec::new();
        let line = read_rpc_frame_for_peer(
            PeerScope::Unrestricted,
            &mut over_cap.as_slice(),
            &mut reply,
            &mut frame,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(line.len(), MAX_RESTRICTED_RPC_FRAME + 1);
        assert!(line.ends_with('\n'));
        assert!(reply.is_empty());
    }

    #[test]
    fn canvas_frame_refuses_duplicates_and_excess_wire_bytes_before_rpc_decode() {
        let payload = r#"{"idempotency_key":"5d73c05d-1040-49f7-92ab-0123456789ab","title":"Canvas","kind":"html","content":"text"}"#;
        let frame =
            format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{PUBLISH_METHOD}","params":{payload}}}"#);
        assert_eq!(
            PeerScope::Unrestricted.screen(&frame).unwrap().method,
            PUBLISH_METHOD
        );
        let duplicate = frame.replace(
            r#""content":"text""#,
            r#""content":"first","content":"text""#,
        );
        let invalid = PeerScope::Unrestricted.screen(&duplicate).unwrap_err();
        assert_eq!(
            invalid.error.unwrap().data.unwrap()["code"],
            "invalid_content"
        );
        let oversized = format!("{}{}", " ".repeat(MAX_FRAME_BYTES), frame);
        let invalid = PeerScope::Unrestricted.screen(&oversized).unwrap_err();
        assert_eq!(invalid.error.unwrap().data.unwrap()["code"], "too_large");
    }

    use super::*;

    const WORKER: &str = "0::/user.slice/user-1000.slice/user@1000.service/seed.slice/seed-workers.slice/seed-worker-0b1c-3.scope\n";
    const DAEMON: &str =
        "0::/user.slice/user-1000.slice/user@1000.service/seed.slice/seedd.service\n";
    const JOB: &str = "0::/user.slice/user-1000.slice/user@1000.service/seed.slice/seed-build.slice/seed-job-7b6f0d5e-33a1-4a52-9d2e-1f4c8a0b9c11.service\n";
    const TUI: &str = "0::/user.slice/user-1000.slice/session-2.scope\n";

    #[test]
    fn a_worker_scope_peer_is_restricted_and_operator_peers_are_not() {
        assert_eq!(
            PeerScope::from_cgroups(Some(WORKER), Some(DAEMON)),
            PeerScope::Worker
        );
        for outside in [DAEMON, TUI] {
            assert_eq!(
                PeerScope::from_cgroups(Some(outside), Some(DAEMON)),
                PeerScope::Unrestricted,
                "{outside}"
            );
        }
    }

    const JOB_ID: &str = "7b6f0d5e-33a1-4a52-9d2e-1f4c8a0b9c11";

    // #9534: pin the layouts from 54767c1d6148 independently of the slice
    // and unit constants being tested. Only identity supplies the old stem.
    const USER_MANAGER: &str = "0::/user.slice/user-1000.slice/user@1000.service";
    const OLD: &str = old_harness::SLICE_STEM;

    fn old_worker() -> String {
        format!(
            "{USER_MANAGER}/{OLD}.slice/{OLD}-workers.slice/{OLD}-worker-{JOB_ID}-3c475337-841c-4de2-bacd-7752b5a1145b.scope\n"
        )
    }

    fn old_job() -> String {
        format!("{USER_MANAGER}/{OLD}.slice/{OLD}-build.slice/{OLD}-job-{JOB_ID}.service\n")
    }

    #[test]
    fn old_workers_jobs_and_tools_are_workers() {
        // #9621: Pin TOOL_SERVICE_PREFIXES entries including fallback test and repo-guard detach.
        let fallback_prefix = format!("{OLD}-test-fallback-");
        assert!(old_harness::TOOL_SERVICE_PREFIXES.contains(&fallback_prefix.as_str()));
        assert!(old_harness::TOOL_SERVICE_PREFIXES.contains(&"repo-guard-detach-"));

        let build = format!("{USER_MANAGER}/{OLD}.slice/{OLD}-build.slice");
        let mut peers = vec![
            old_worker(),
            old_job(),
            format!("{USER_MANAGER}/{OLD}.slice/{OLD}-workers.slice/other.scope/child\n"),
            format!("{build}/other.service/child\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}-lander-{JOB_ID}.scope\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}-worker-{JOB_ID}-2.scope\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}-job-{JOB_ID}.service/subgroup\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}-job-bad.service\n"),
            format!(
                "{USER_MANAGER}/app.slice/{OLD}-scoped-test-{JOB_ID}-0bdf803fae304a47a6b7987c0bffacc5.service\n"
            ),
            format!("{USER_MANAGER}/app.slice/{OLD}-target-pool-54767c1d6148-42.service\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}-canary-runner-1798128000-42.service\n"),
            // #9621: Pin fallback test service, repo-guard detach, old daemon unit, and auxiliary old services.
            format!("{USER_MANAGER}/app.slice/{OLD}-test-fallback-42.service\n"),
            format!("{USER_MANAGER}/app.slice/repo-guard-detach-42.service\n"),
            format!("{USER_MANAGER}/{OLD}.slice/{}\n", old_harness::DAEMON_UNIT),
            format!("{USER_MANAGER}/app.slice/{}\n", old_harness::DAEMON_UNIT),
            format!("{USER_MANAGER}/app.slice/{OLD}-backup.service\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}-searxng.service\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}-satellite.service\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}d-install-1.service\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}d-recover-1.service\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}d-satellite-1.service\n"),
            format!("12:cpu,cpuacct:/\n1:name=systemd:/{OLD}.slice/{OLD}-workers.slice/a.scope\n"),
            format!("{build}/seed-job-{JOB_ID}.service\n"),
        ];
        for prefix in old_harness::TOOL_SERVICE_PREFIXES {
            peers.push(format!("{USER_MANAGER}/app.slice/{prefix}99.service\n"));
        }
        for peer in peers {
            for own in [Some(DAEMON), None] {
                assert_eq!(
                    PeerClass::from_cgroups(Some(&peer), own),
                    PeerClass::Scope(PeerScope::Worker),
                    "{peer:?} -> {own:?}"
                );
            }
            let scope = PeerScope::from_cgroups(Some(&peer), Some(DAEMON));
            for method in [
                "UpdateDaemonConfig",
                "LaunchSession",
                "ContinueSession",
                "InterruptSession",
                "AcquireAdmission",
                "ReleaseAdmission",
                "GetConversation",
            ] {
                assert!(!scope.may_call(method, false), "{method} from {peer:?}");
            }
            for method in TOKENLESS_WORKER_READS {
                assert!(scope.may_call(method, false));
            }
        }
    }

    #[test]
    fn only_the_exact_unit_can_drive_its_test_daemon() {
        let worker = old_worker();
        let job = old_job();
        for own in [&worker, &job] {
            assert_eq!(
                PeerScope::from_cgroups(Some(own), Some(own)),
                PeerScope::Unrestricted
            );
            // The startup probe must let this test daemon start.
            assert_eq!(PeerScope::from_cgroups(None, Some(own)), PeerScope::Worker);
            for peer in [
                own.replace(JOB_ID, "7b6f0d5e-33a1-4a52-9d2e-1f4c8a0b9c12"),
                own.replace("user-1000", "user-1001"),
                format!("{}/nested.scope\n", own.trim_end()),
                format!("1:name=systemd:/other.scope\n{own}"),
            ] {
                assert_eq!(
                    PeerScope::from_cgroups(Some(&peer), Some(own)),
                    PeerScope::Worker,
                    "{peer:?} -> {own:?}"
                );
            }
            assert_eq!(
                PeerScope::from_cgroups(Some(WORKER), Some(own)),
                PeerScope::Worker
            );
            assert_eq!(
                PeerScope::from_cgroups(Some(JOB), Some(own)),
                PeerScope::Job
            );
        }
        assert_eq!(
            PeerScope::from_cgroups(Some(&worker), Some(&job)),
            PeerScope::Worker
        );
        for slice in [old_harness::SLICE_WORKERS, old_harness::SLICE_BUILD] {
            let bare = format!("{USER_MANAGER}/{OLD}.slice/{slice}\n");
            assert_eq!(
                PeerScope::from_cgroups(Some(&bare), Some(&bare)),
                PeerScope::Worker
            );
        }
        for prefix in old_harness::TOOL_SERVICE_PREFIXES {
            let service = format!("{USER_MANAGER}/app.slice/{prefix}42.service\n");
            // #9621: Tool services keep exact-unit test self-driving while staying Worker at any other daemon.
            assert_eq!(
                PeerScope::from_cgroups(Some(&service), Some(&service)),
                PeerScope::Unrestricted
            );
            assert_eq!(
                PeerScope::from_cgroups(Some(&service), Some(&job)),
                PeerScope::Worker
            );
            assert_eq!(
                PeerScope::from_cgroups(Some(&service), Some(DAEMON)),
                PeerScope::Worker
            );
        }
        // #9621: Non-tool old-harness service units are never self-exempted via concrete_unit.
        for non_tool_service in [
            format!("{USER_MANAGER}/{OLD}.slice/{}\n", old_harness::DAEMON_UNIT),
            format!("{USER_MANAGER}/app.slice/{OLD}-backup.service\n"),
            format!("{USER_MANAGER}/app.slice/{OLD}d-install-1.service\n"),
        ] {
            assert_eq!(
                PeerScope::from_cgroups(Some(&non_tool_service), Some(&non_tool_service)),
                PeerScope::Worker,
                "{non_tool_service:?}"
            );
        }
    }

    #[test]
    fn seed_placement_probe_does_not_exempt_other_workers() {
        for own in [WORKER, JOB] {
            assert_eq!(
                PeerScope::from_cgroups(None, Some(own)),
                PeerScope::Unrestricted
            );
            assert_eq!(
                PeerScope::from_cgroups(Some(own), Some(own)),
                PeerScope::Unrestricted
            );
            assert_eq!(
                PeerScope::from_cgroups(Some(&old_worker()), Some(own)),
                PeerScope::Worker
            );
            assert_eq!(
                PeerScope::from_cgroups(Some(&old_job()), Some(own)),
                PeerScope::Worker
            );
        }
    }

    #[test]
    fn malformed_peer_records_fail_closed() {
        for peer in [
            "",
            "\n",
            "bad",
            "x::/a",
            "0::",
            "0::relative",
            "0:cpu:/x",
            "1::/x",
            "1:cpu,:/x",
            "0::/x//y",
            "0::/../x",
            "0::/ok\nbroken\n",
            "broken\n0::/ok\n",
            "0::/seed-job-7.service\nbad\n",
            // #9621: CR/LF and NUL in peer cgroup records must fail closed before str::lines() strips "\r\n".
            "0::/session-2.scope\r\n",
            "0::/session-2.scope\r",
            "0::/session-2.scope\0\n",
        ] {
            for own in [None, Some(DAEMON), Some(peer)] {
                assert_eq!(
                    PeerScope::from_cgroups(Some(peer), own),
                    PeerScope::Worker,
                    "{peer:?}"
                );
            }
        }
    }

    #[test]
    fn operator_and_unknown_layouts_keep_their_surface() {
        for peer in [
            TUI.to_owned(),
            format!("{USER_MANAGER}/app.slice/app-terminal-42.scope\n"),
            format!("{USER_MANAGER}/{OLD}.slice/manual.scope\n"),
            format!("0::/not-{OLD}-workers.slice/{OLD}-build.slice.d/other.scope\n"),
            format!("0::/not-{OLD}-job-{JOB_ID}.service/{OLD}-job-x.service.d\n"),
            "0::/third.slice/tool:42.service\n".to_owned(),
            "1:name=systemd:/\n2:pids:/session-2.scope\n".to_owned(),
        ] {
            assert_eq!(
                PeerScope::from_cgroups(Some(&peer), Some(DAEMON)),
                PeerScope::Unrestricted,
                "{peer:?}"
            );
        }
    }

    /// hub #6638: a peer inside a job unit is no longer classified by its
    /// cgroup alone; the daemon resolves its job. A malformed job unit id, an
    /// unreadable peer and a worker scope never reach that lookup.
    #[test]
    fn a_job_unit_peer_names_its_job_instead_of_taking_the_full_surface() {
        let id = uuid::Uuid::parse_str(JOB_ID).unwrap();
        assert_eq!(
            PeerClass::from_cgroups(Some(JOB), Some(DAEMON)),
            PeerClass::JobUnit(Some(id))
        );
        // A nested cgroup under the unit is still that unit's peer.
        let nested =
            format!("0::/seed.slice/seed-build.slice/seed-job-{JOB_ID}.service/cargo.scope\n");
        assert_eq!(
            PeerClass::from_cgroups(Some(&nested), Some(DAEMON)),
            PeerClass::JobUnit(Some(id))
        );
        let malformed = "0::/seed.slice/seed-build.slice/seed-job-7.service\n";
        assert_eq!(
            PeerClass::from_cgroups(Some(malformed), Some(DAEMON)),
            PeerClass::JobUnit(None)
        );
        // Unit-shaped names outside the job prefix, and other units in the
        // build slice, keep today's classification.
        for other in [
            DAEMON,
            TUI,
            "0::/seed.slice/seed-build.slice/seed-target-pool-1.service\n",
            "0::/seed.slice/seed-build.slice/seed-lander-1.scope\n",
        ] {
            assert_eq!(
                PeerClass::from_cgroups(Some(other), Some(DAEMON)),
                PeerClass::Scope(PeerScope::Unrestricted),
                "{other}"
            );
        }
        assert_eq!(
            PeerClass::from_cgroups(Some(WORKER), Some(DAEMON)),
            PeerClass::Scope(PeerScope::Worker)
        );
        assert_eq!(
            PeerClass::from_cgroups(None, Some(DAEMON)),
            PeerClass::Scope(PeerScope::Worker)
        );
        // The cgroup-only view fails closed for a job unit.
        assert_eq!(
            PeerScope::from_cgroups(Some(JOB), Some(DAEMON)),
            PeerScope::Job
        );
        // A test daemon inside a worker's job unit has no boundary to keep.
        assert_eq!(
            PeerClass::from_cgroups(Some(JOB), Some(JOB)),
            PeerClass::Scope(PeerScope::Unrestricted)
        );
    }

    /// hub #6638 slice 1: a worker's test or build job gets the job scope;
    /// manager-only kinds and a manager's or Epic lead's own jobs keep the
    /// surface they had before.
    #[test]
    fn a_worker_owned_job_gets_the_job_scope_and_manager_jobs_keep_theirs() {
        use rsi_common::agent_jobs::JobKind;
        for kind in [JobKind::Test, JobKind::Build] {
            assert_eq!(job_scope(kind, false), PeerScope::Job, "{kind:?}");
            assert_eq!(job_scope(kind, true), PeerScope::Unrestricted, "{kind:?}");
        }
        for kind in [
            JobKind::Landing,
            JobKind::CloudGate,
            JobKind::CloudSweep,
            JobKind::Bench,
        ] {
            for owner in [false, true] {
                assert_eq!(job_scope(kind, owner), PeerScope::Unrestricted, "{kind:?}");
            }
        }
    }

    /// The job scope is the worker surface plus the governor calls; an
    /// operator-only method stays refused, token or not, and the worker scope
    /// does not gain the governor calls.
    #[test]
    fn the_job_scope_is_the_worker_surface_plus_the_governor_calls() {
        for method in JOB_GOVERNOR_METHODS {
            for has_token in [false, true] {
                assert!(PeerScope::Job.may_call(method, has_token), "{method}");
                assert!(!PeerScope::Worker.may_call(method, has_token), "{method}");
                assert!(PeerScope::Unrestricted.may_call(method, has_token));
            }
            // Operator-only: never in the worker-facing registry.
            assert_eq!(rsi_common::rpc_verb_registry::audience_of(method), None);
        }
        for operator in [
            "UpdateDaemonConfig",
            "GetDaemonConfig",
            "LaunchSession",
            "Subscribe",
            "MarkPendingArchive",
            "AuthorizeMainPush",
            "EnqueueRollingQueueSource",
            "GetResourceGovernor",
        ] {
            for has_token in [false, true] {
                assert!(!PeerScope::Job.may_call(operator, has_token), "{operator}");
            }
        }
        // Everything the worker scope allows, the job scope allows.
        for declaration in rsi_common::rpc_verb_registry::rpc_verb_declarations() {
            let method = declaration.method;
            for has_token in [false, true] {
                assert_eq!(
                    PeerScope::Job.may_call(method, has_token),
                    PeerScope::Worker.may_call(method, has_token),
                    "{method}"
                );
            }
        }
    }

    #[test]
    fn an_unreadable_peer_fails_closed_unless_the_daemon_is_itself_a_worker() {
        assert_eq!(
            PeerScope::from_cgroups(None, Some(DAEMON)),
            PeerScope::Worker
        );
        assert_eq!(PeerScope::from_cgroups(None, None), PeerScope::Worker);
        assert_eq!(
            PeerScope::from_cgroups(Some(WORKER), Some(WORKER)),
            PeerScope::Unrestricted
        );
        assert_eq!(
            PeerScope::from_cgroups(None, Some(WORKER)),
            PeerScope::Unrestricted
        );
    }

    #[test]
    fn only_an_exact_slice_component_counts() {
        assert!(in_worker_scope(WORKER));
        assert!(in_worker_scope(
            "12:pids:/x\n1:name=systemd:/user.slice/seed.slice/seed-workers.slice/a.scope\n"
        ));
        // #9621: Standalone seed-worker-*.scope units match symmetrically outside seed-workers.slice.
        let standalone_worker = "0::/user.slice/app.slice/seed-worker-0b1c-3.scope\n";
        assert!(in_worker_scope(standalone_worker));
        assert!(in_worker_scope(
            "0::/user.slice/app.slice/seed-worker-0b1c-3.scope/child\n"
        ));
        assert_eq!(
            PeerScope::from_cgroups(Some(standalone_worker), Some(DAEMON)),
            PeerScope::Worker
        );
        assert_eq!(
            PeerScope::from_cgroups(Some(standalone_worker), Some(standalone_worker)),
            PeerScope::Unrestricted
        );
        assert_eq!(
            PeerScope::from_cgroups(None, Some(standalone_worker)),
            PeerScope::Unrestricted
        );
        for near in [
            "0::/user.slice/seed.slice/seed-workers.slice.d/x\n",
            "0::/user.slice/seed.slice/not-seed-workers.slice/x\n",
            "0::/user.slice/app.slice/not-seed-worker-0b1c-3.scope\n",
            "0::/user.slice/app.slice/seed-worker-0b1c-3.scope.d/x\n",
            "0::/user.slice/app.slice/seed-worker-0b1c-3.service\n",
            "seed-workers.slice\n",
            "",
        ] {
            assert!(!in_worker_scope(near), "{near:?}");
        }
    }

    /// The measured inventory (hub #6678): every daemon call a worker tree
    /// makes today. Hooks (`seed-rpc boundary-mail-hook`: mail claim and
    /// confirm, lifecycle record), `seed-agent-mcp` native tools and `seed-rpc
    /// <Agent*>` stay callable from a worker scope; operator-only methods,
    /// config writes and the operator Remote reads do not.
    #[test]
    fn a_worker_scope_keeps_every_inventoried_call_and_loses_operator_methods() {
        let inventoried = [
            rsi_common::boundary_mail_hook::CLAIM_METHOD,
            rsi_common::boundary_mail_hook::CONFIRM_METHOD,
            rsi_common::provider_lifecycle_hooks::RECORD_METHOD,
            "AgentGetAuthorityCatalog",
            "AgentGetIssue",
            "AgentUpdateIssue",
            "AgentSubmitJob",
            "AgentScheduleWake",
            "AgentCodegraphSearch",
        ];
        for method in inventoried
            .into_iter()
            .chain(
                rsi_common::rpc_verb_registry::agent_verb_methods()
                    .iter()
                    .copied(),
            )
            .chain(
                rsi_common::rpc_verb_registry::read_verb_methods()
                    .iter()
                    .copied(),
            )
            .chain(
                rsi_common::rpc_verb_registry::hook_verb_methods()
                    .iter()
                    .copied(),
            )
        {
            assert!(PeerScope::Worker.may_call(method, true), "{method}");
        }
        for operator in [
            "UpdateDaemonConfig",
            "GetDaemonConfig",
            "LaunchSession",
            "Subscribe",
            "RemoteGetInfoV1",
            "MarkPendingArchive",
            "AuthorizeMainPush",
            "EnqueueRollingQueueSource",
        ] {
            for has_token in [false, true] {
                assert!(
                    !PeerScope::Worker.may_call(operator, has_token),
                    "{operator}"
                );
                assert!(
                    PeerScope::Unrestricted.may_call(operator, has_token),
                    "{operator}"
                );
            }
        }
    }

    /// hub #6842 item 1: a worker-scope peer that drops its token reaches
    /// only the two health and capability reads; with a token it keeps every
    /// declared verb; a peer outside the slice keeps everything tokenless.
    #[test]
    fn a_tokenless_worker_call_reaches_only_the_health_and_capability_reads() {
        let declared = rsi_common::rpc_verb_registry::rpc_verb_declarations();
        for declaration in declared {
            let method = declaration.method;
            assert_eq!(
                PeerScope::Worker.may_call(method, false),
                TOKENLESS_WORKER_READS.contains(&method),
                "{method}"
            );
            assert!(PeerScope::Worker.may_call(method, true), "{method}");
            assert!(PeerScope::Unrestricted.may_call(method, false), "{method}");
        }
        for scoped in ["GetConversation", "GetConversationsSince", "GetSession"] {
            assert!(!PeerScope::Worker.may_call(scoped, false), "{scoped}");
        }
        for allowed in TOKENLESS_WORKER_READS {
            assert!(PeerScope::Worker.may_call(allowed, false), "{allowed}");
            // Only target-free reads, whose handlers never consult the token.
            assert_eq!(
                rsi_common::rpc_verb_registry::audience_of(allowed),
                Some(rsi_common::rpc_verb_registry::RpcVerbAudience::UnscopedRead),
                "{allowed}"
            );
        }
    }

    #[test]
    fn admits_reads_the_transport_token_of_the_request() {
        let mut request = RpcRequest::new("GetConversation", serde_json::json!({}));
        assert!(!PeerScope::Worker.admits(&request));
        assert!(PeerScope::Unrestricted.admits(&request));
        request.session_token = Some("token".to_string().into());
        assert!(PeerScope::Worker.admits(&request));
        let health = RpcRequest::new("GetHealthStatus", serde_json::Value::Null);
        assert!(PeerScope::Worker.admits(&health));
    }

    #[test]
    fn a_tokenless_attributed_call_gets_the_token_required_refusal() {
        let mut request = RpcRequest::new("GetConversation", serde_json::json!({}));
        request.id = Some(serde_json::json!(9));
        let response = PeerScope::refusal(&request);
        let error = response.error.expect("refused");
        assert_eq!(response.id, Some(serde_json::json!(9)));
        assert_eq!(error.code, INVALID_PARAMS);
        assert!(
            error
                .message
                .starts_with(REASON_WORKER_SCOPE_TOKEN_REQUIRED),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("technical_impasse"),
            "{}",
            error.message
        );
        assert_eq!(
            error.data.unwrap()["code"],
            REASON_WORKER_SCOPE_TOKEN_REQUIRED
        );
        // An operator-only method keeps the operator refusal, token or not.
        let operator =
            PeerScope::refusal(&RpcRequest::new("GetDaemonConfig", serde_json::json!({})));
        assert!(
            operator
                .error
                .expect("refused")
                .message
                .starts_with(REASON_WORKER_SCOPE_DENIED)
        );
    }

    #[test]
    fn the_refusal_is_typed_and_keeps_the_request_id() {
        let mut request = RpcRequest::new("UpdateDaemonConfig", serde_json::json!({}));
        request.id = Some(serde_json::json!(7));
        let response = PeerScope::refusal(&request);
        let error = response.error.expect("refused");
        assert_eq!(response.id, Some(serde_json::json!(7)));
        assert_eq!(error.code, INVALID_PARAMS);
        assert!(error.message.starts_with(REASON_WORKER_SCOPE_DENIED));
        assert_eq!(error.data.unwrap()["code"], REASON_WORKER_SCOPE_DENIED);
    }

    /// The connection loop's one entry point: a malformed line keeps the
    /// daemon's parse error, a refused request gets its typed refusal and an
    /// admitted one is dispatched.
    #[test]
    fn screen_parses_then_admits_or_answers_the_line() {
        let malformed = PeerScope::Unrestricted
            .screen("{not json")
            .expect_err("parse");
        assert_eq!(malformed.id, None);
        let error = malformed.error.expect("parse error");
        assert_eq!(error.code, INVALID_PARAMS);
        assert!(
            error.message.starts_with("Failed to parse request: "),
            "{}",
            error.message
        );
        assert!(error.data.is_none());
        let line = r#"{"jsonrpc":"2.0","id":3,"method":"GetConversation","params":{}}"#;
        let refused = PeerScope::Worker
            .screen(line)
            .expect_err("tokenless worker");
        assert_eq!(refused.id, Some(serde_json::json!(3)));
        assert_eq!(
            refused.error.expect("refused").data.unwrap()["code"],
            REASON_WORKER_SCOPE_TOKEN_REQUIRED
        );
        let admitted = PeerScope::Unrestricted.screen(line).expect("operator peer");
        assert_eq!(admitted.method, "GetConversation");
        let health = r#"{"jsonrpc":"2.0","id":4,"method":"GetHealthStatus"}"#;
        assert_eq!(
            PeerScope::Worker.screen(health).expect("health").method,
            "GetHealthStatus"
        );
    }

    /// Hub #6842 item 5: a peer is classified from the process that holds the
    /// peer end, never from a recycled pid.
    #[cfg(target_os = "linux")]
    mod peer_identity {
        use super::*;
        use std::os::fd::AsFd;
        use std::os::unix::net::{UnixListener, UnixStream};

        const CONNECT_ENV: &str = "SEED_TEST_PEER_SCOPE_CONNECT";
        const CHILD_TEST: &str = "rpc_peer_scope::tests::peer_identity::connect_and_exit_child";

        /// The child half of the dead-peer test: re-executed with
        /// [`CONNECT_ENV`] set, it connects and exits. A no-op otherwise.
        #[test]
        fn connect_and_exit_child() {
            let Ok(path) = rsi_common::identity::env_var(CONNECT_ENV) else {
                return;
            };
            UnixStream::connect(path).expect("child connects");
        }

        /// A connection whose connector has exited and been reaped, and that
        /// connector's pid.
        fn connection_of_a_reaped_peer() -> (UnixStream, i32) {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("peer.sock");
            let listener = UnixListener::bind(&path).expect("bind");
            let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([CHILD_TEST, "--exact", "--test-threads=1"])
                .env(CONNECT_ENV, &path)
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn the connecting child");
            let pid = i32::try_from(child.id()).expect("pid");
            assert!(child.wait().expect("reap the child").success());
            let (stream, _) = listener.accept().expect("the queued connection");
            (stream, pid)
        }

        /// The connector exited and its pid now names a process outside the
        /// slice (the reader stands in for that recycled pid): the read is not
        /// the peer's, so the connection fails closed.
        #[test]
        fn a_dead_peer_whose_pid_was_reused_classifies_as_a_worker() {
            let (stream, pid) = connection_of_a_reaped_peer();
            if matches!(peer_pidfd(stream.as_fd()), PeerPidfd::Unsupported) {
                eprintln!("SO_PEERPIDFD unavailable (Linux < 6.5): the documented residual");
                return;
            }
            let recycled = |_| Some(JOB.to_string());
            let peer = peer_cgroup(stream.as_fd(), Some(pid), recycled);
            assert_eq!(peer, None, "a recycled pid must not be read as the peer");
            assert_eq!(
                PeerScope::from_cgroups(peer.as_deref(), Some(DAEMON)),
                PeerScope::Worker
            );
        }

        /// A live peer (this process, through a socket pair) is classified by
        /// its own cgroup, inside the slice or out of it.
        #[test]
        fn a_live_peer_is_classified_by_its_cgroup() {
            let (ours, _theirs) = UnixStream::pair().expect("pair");
            let pid = i32::try_from(std::process::id()).expect("pid");
            assert_eq!(
                peer_cgroup(ours.as_fd(), Some(pid), read_proc_cgroup),
                read_proc_cgroup(pid)
            );
            for (cgroup, scope) in [(WORKER, PeerScope::Worker), (JOB, PeerScope::Job)] {
                let peer = peer_cgroup(ours.as_fd(), Some(pid), |_| Some(cgroup.to_string()));
                assert_eq!(peer.as_deref(), Some(cgroup));
                assert_eq!(
                    PeerScope::from_cgroups(peer.as_deref(), Some(DAEMON)),
                    scope
                );
            }
            assert_eq!(peer_cgroup(ours.as_fd(), None, read_proc_cgroup), None);
            assert_eq!(peer_cgroup(ours.as_fd(), Some(0), read_proc_cgroup), None);
            // A live peer whose cgroup cannot be read still fails closed.
            assert_eq!(peer_cgroup(ours.as_fd(), Some(pid), |_| None), None);
        }

        /// The confirmation reads the pidfd's current pid; a reaped process
        /// reads `-1`, which never equals a peer pid.
        #[test]
        fn the_pidfd_pid_comes_from_fdinfo() {
            assert_eq!(
                fdinfo_pid(
                    "pos:\t0\nflags:\t02000002\nmnt_id:\t15\nino:\t1\nPid:\t4242\nNSpid:\t4242\n"
                ),
                Some(4242)
            );
            assert_eq!(fdinfo_pid("Pid:\t-1\nNSpid:\t-1\n"), Some(-1));
            assert_eq!(fdinfo_pid("NSpid:\t17\n"), None);
            assert_eq!(fdinfo_pid("Pid:\tgone\n"), None);
            let (ours, _theirs) = UnixStream::pair().expect("pair");
            let PeerPidfd::Open(pidfd) = peer_pidfd(ours.as_fd()) else {
                eprintln!("SO_PEERPIDFD unavailable on this kernel: residual path");
                return;
            };
            assert_eq!(pidfd_pid(&pidfd), i32::try_from(std::process::id()).ok());
        }
    }

    // #9635: Verify exact `seed-worker-*.scope` extraction under `seed-workers.slice` and fail-closed rejection.
    #[test]
    fn worker_unit_in_cgroup_extracts_exact_seed_worker_scope_and_rejects_others() {
        let valid = "0::/user.slice/user-1000.slice/user@1000.service/seed.slice/seed-workers.slice/seed-worker-0b1c-3.scope\n";
        assert_eq!(
            worker_unit_in_cgroup(valid).as_deref(),
            Some("seed-worker-0b1c-3.scope")
        );
        let child = "0::/user.slice/user-1000.slice/user@1000.service/seed.slice/seed-workers.slice/seed-worker-0b1c-3.scope/sub\n";
        assert_eq!(
            worker_unit_in_cgroup(child).as_deref(),
            Some("seed-worker-0b1c-3.scope")
        );
        let short = "0::/seed-workers.slice/seed-worker-abc-def.scope\n";
        assert_eq!(
            worker_unit_in_cgroup(short).as_deref(),
            Some("seed-worker-abc-def.scope")
        );
        // #9635: Units outside `seed-workers.slice`, non-worker units, malformed lines, or conflicting hierarchies return None.
        for rejected in [
            "",
            "0::/app.slice/seed-worker-outside.scope\n",
            "0::/seed-workers.slice/other.scope\n",
            "0::/seed-workers.slice/seed-worker-notscope.service\n",
            "0::/seed-workers.slice/seed-worker-a.scope\r\n",
            "0::/seed-workers.slice/seed-worker-a.scope\0\n",
            "0::/seed-workers.slice/seed-worker-a.scope\n1:name=systemd:/seed-workers.slice/seed-worker-b.scope\n",
            "bad-line\n0::/seed-workers.slice/seed-worker-a.scope\n",
            DAEMON,
            JOB,
            TUI,
        ] {
            assert_eq!(worker_unit_in_cgroup(rejected), None, "{rejected:?}");
        }

        // #9635: PeerIdentity::from_cgroups attaches worker_unit only for non-foreign Worker peers.
        assert_eq!(
            PeerIdentity::from_cgroups(Some(valid), Some(DAEMON)),
            PeerIdentity {
                scope: PeerScope::Worker,
                worker_unit: Some("seed-worker-0b1c-3.scope".to_string()),
            }
        );
        assert_eq!(
            PeerIdentity::from_cgroups(Some(DAEMON), Some(DAEMON)),
            PeerIdentity {
                scope: PeerScope::Unrestricted,
                worker_unit: None,
            }
        );
        assert_eq!(
            PeerIdentity::from_cgroups(Some(JOB), Some(DAEMON)),
            PeerIdentity {
                scope: PeerScope::Job,
                worker_unit: None,
            }
        );
        assert_eq!(
            PeerIdentity::from_cgroups(Some(&old_worker()), Some(DAEMON)),
            PeerIdentity {
                scope: PeerScope::Worker,
                worker_unit: None,
            }
        );
        // #9635: Mixed old-harness + seed-workers cgroup fails closed to worker_unit=None.
        let mixed = format!(
            "1:name=systemd:/{OLD}.slice/{OLD}-workers.slice/{OLD}-worker-{JOB_ID}-1.scope\n{valid}"
        );
        assert_eq!(
            PeerIdentity::from_cgroups(Some(&mixed), Some(DAEMON)),
            PeerIdentity {
                scope: PeerScope::Worker,
                worker_unit: None,
            }
        );
        // #9635: Mixed seed job + seed worker cgroup classifies as Job with worker_unit=None.
        let mixed_job_worker = format!(
            "1:name=systemd:/seed.slice/seed-build.slice/seed-job-{JOB_ID}.service\n{valid}"
        );
        assert_eq!(
            PeerIdentity::from_cgroups(Some(&mixed_job_worker), Some(DAEMON)),
            PeerIdentity {
                scope: PeerScope::Job,
                worker_unit: None,
            }
        );
        // #9635: Malformed mixed job+bad cgroup still fails closed to Worker with worker_unit=None.
        let malformed_job = format!("0::/seed-job-{JOB_ID}.service\nbad\n");
        assert_eq!(
            PeerIdentity::from_cgroups(Some(&malformed_job), Some(DAEMON)),
            PeerIdentity {
                scope: PeerScope::Worker,
                worker_unit: None,
            }
        );
    }
}
