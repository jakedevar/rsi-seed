//! Process-wide worker isolation state (hub #6613 slice 1): the last probe,
//! the host policy it ran under, confined and refused launches. The launch
//! seam and the probe write it; `GetWorkerIsolationStatus` and the
//! `worker_fs_isolation_degraded` health condition read it.

use std::collections::HashSet;
use std::sync::Mutex;

use rsi_common::worker_fs_isolation::{
    ALWAYS_RESIDUALS, CLAIM, LaunchRefusal, ProbeReport, RESIDUAL_SSH_AGENT_REACHABLE,
    RESIDUAL_USER_BUS_REACHABLE, SessionFsPolicy, WorkerFsIsolationMode, WorkerIsolationStatus,
    agent_residual_applies, kernel_residuals,
};
use uuid::Uuid;

#[derive(Debug, Default)]
struct Inner {
    mode: WorkerFsIsolationMode,
    last_probe: Option<ProbeReport>,
    probe_policy: Option<SessionFsPolicy>,
    probe_running: bool,
    confined_sessions: HashSet<Uuid>,
    confined_launches: u64,
    refused_launches: u64,
    last_refusal: Option<LaunchRefusal>,
    /// Hub #7013: the operator-login conditions, one per code, apart from
    /// `last_refusal` so neither hides or overwrites the other.
    login_conditions: Vec<LaunchRefusal>,
    last_fence_build_us: Option<u64>,
}

static STATE: Mutex<Option<Inner>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Inner) -> T) -> T {
    let mut guard = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(guard.get_or_insert_with(Inner::default))
}

/// Record the mode the daemon is running with.
pub fn set_mode(mode: WorkerFsIsolationMode) {
    with(|inner| inner.mode = mode);
}

/// Claim the single probe slot; `false` when a probe is already running.
#[must_use]
pub fn try_begin_probe() -> bool {
    with(|inner| !std::mem::replace(&mut inner.probe_running, true))
}

/// Publish a finished probe and release the slot.
pub fn finish_probe(report: ProbeReport, policy: Option<SessionFsPolicy>) {
    with(|inner| {
        inner.probe_running = false;
        inner.last_probe = Some(report);
        if policy.is_some() {
            inner.probe_policy = policy;
        }
    });
}

/// Release the probe slot without a report (setup could not start).
pub fn abandon_probe() {
    with(|inner| inner.probe_running = false);
}

/// The last probe, if any.
#[must_use]
pub fn last_probe() -> Option<ProbeReport> {
    with(|inner| inner.last_probe.clone())
}

/// One confined provider launch.
pub fn record_confined(session: Option<Uuid>) {
    with(|inner| {
        inner.confined_launches += 1;
        if let Some(session) = session {
            inner.confined_sessions.insert(session);
        }
    });
}

/// The time the last confined launch spent building its policy and ruleset
/// (the launch latency the fence adds).
pub fn record_fence_build(micros: u64) {
    with(|inner| inner.last_fence_build_us = Some(micros));
}

/// The mode last recorded by the launch seam or the supervisor (the health
/// evaluation reads it; it has no runtime config of its own).
#[must_use]
pub fn current_mode() -> WorkerFsIsolationMode {
    with(|inner| inner.mode)
}

/// One refused provider launch under `enforce`.
pub fn record_refusal(refusal: LaunchRefusal) {
    with(|inner| {
        inner.refused_launches += 1;
        inner.last_refusal = Some(refusal);
    });
}

/// Hold an operator-login condition (hub #6921, #6928; its own slot since hub
/// #7013): replaces the held condition with the same code, leaves the last
/// refused launch and every other code alone, and counts no refused launch.
/// It raises the degraded health condition until [`clear_login_condition`]
/// drops it; a green canary does not, because the canary never tests the
/// login.
pub fn record_login_condition(condition: LaunchRefusal) {
    with(|inner| {
        match inner
            .login_conditions
            .iter_mut()
            .find(|held| held.code == condition.code && held.provider == condition.provider)
        {
            Some(held) => *held = condition,
            None => inner.login_conditions.push(condition),
        }
    });
}

/// Drop the login condition with `code`; `true` when one was held.
pub fn clear_login_condition(code: &str) -> bool {
    with(|inner| {
        let before = inner.login_conditions.len();
        inner.login_conditions.retain(|held| held.code != code);
        inner.login_conditions.len() != before
    })
}

pub fn clear_provider_login_condition(provider: &str, code: &str) -> bool {
    with(|inner| {
        let before = inner.login_conditions.len();
        inner
            .login_conditions
            .retain(|held| held.code != code || held.provider != provider);
        inner.login_conditions.len() != before
    })
}

/// The login conditions held now, in the order they were first recorded.
#[must_use]
pub fn login_conditions() -> Vec<LaunchRefusal> {
    with(|inner| inner.login_conditions.clone())
}

/// Test isolation: forget everything.
#[cfg(test)]
pub fn reset_for_test() {
    *STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

// #1624: represent host fence backend explicitly so macOS Seatbelt state classification is unit-testable without nesting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum PlatformFence {
    Linux,
    MacOs {
        already_confined: bool,
        available: bool,
    },
    Other(&'static str),
}

impl PlatformFence {
    fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "macos")]
        {
            let already_confined = crate::worker_fs_isolation::seatbelt::already_confined();
            let available = !already_confined
                && crate::worker_fs_isolation::seatbelt::available()
                && std::path::Path::new("/usr/bin/sandbox-exec").is_file();
            Self::MacOs {
                already_confined,
                available,
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Self::Other(std::env::consts::OS)
        }
    }

    fn os_name(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::MacOs { .. } => "macos",
            Self::Other(os) => os,
        }
    }

    fn seatbelt_fences_unix(self) -> bool {
        matches!(
            self,
            Self::MacOs {
                already_confined: false,
                available: true,
            }
        )
    }
}

/// The status report. `mode` is the configured mode (the caller reads it
/// fresh); `landlock_abi` the kernel's.
#[must_use]
pub fn status(mode: WorkerFsIsolationMode, landlock_abi: Option<i64>) -> WorkerIsolationStatus {
    status_for(mode, landlock_abi, PlatformFence::current())
}

fn status_for(
    mode: WorkerFsIsolationMode,
    landlock_abi: Option<i64>,
    platform: PlatformFence,
) -> WorkerIsolationStatus {
    with(|inner| {
        inner.mode = mode;
        let (state, reason) = classify_for(inner, landlock_abi, platform);
        let policy = inner.probe_policy.clone().unwrap_or_default();
        let mut residuals = policy.residuals.clone();
        let seatbelt_fences = mode != WorkerFsIsolationMode::Off && platform.seatbelt_fences_unix();
        // Hub #7188 N1: the ssh agent is reachable only where nothing fences a
        // Unix connect.
        residuals.retain(|residual| {
            residual != RESIDUAL_SSH_AGENT_REACHABLE
                || (!seatbelt_fences && agent_residual_applies(mode, landlock_abi))
        });
        // Every status carries the always-on residuals, first and in order,
        // even before a probe policy exists (hub #6678).
        for (index, always) in ALWAYS_RESIDUALS.iter().enumerate() {
            if !residuals.iter().any(|residual| residual == always) {
                residuals.insert(index.min(residuals.len()), (*always).to_string());
            }
        }
        // hub #6636: while nothing is confined (`off`) the user bus is open;
        // otherwise it is open only on a kernel that cannot deny a Unix
        // connect (below Landlock ABI 9). It leads the list.
        // hub #6679: a kernel without signal and abstract-socket scoping is
        // named, never silent.
        let kernel = if mode == WorkerFsIsolationMode::Off {
            vec![RESIDUAL_USER_BUS_REACHABLE]
        } else if seatbelt_fences {
            Vec::new()
        } else {
            kernel_residuals(landlock_abi)
        };
        for residual in kernel {
            if residuals.iter().any(|r| r == residual) {
                continue;
            }
            if residual == RESIDUAL_USER_BUS_REACHABLE {
                residuals.insert(0, residual.to_string());
            } else {
                residuals.push(residual.to_string());
            }
        }
        WorkerIsolationStatus {
            mode,
            state: state.to_string(),
            reason,
            os: platform.os_name().to_string(),
            landlock_abi,
            missing_grants: inner
                .last_probe
                .as_ref()
                .map(|probe| probe.missing_grants.clone())
                .unwrap_or_default(),
            last_probe: inner.last_probe.clone(),
            grants: policy.grants,
            unix_sockets: policy.unix_sockets,
            refused_grants: policy.refused,
            confined_sessions: inner.confined_sessions.len() as u64,
            confined_launches: inner.confined_launches,
            refused_launches: inner.refused_launches,
            last_refusal: inner.last_refusal.clone(),
            login_conditions: inner.login_conditions.clone(),
            last_fence_build_us: inner.last_fence_build_us,
            residuals,
            claim: CLAIM.to_string(),
        }
    })
}

fn classify_for(
    inner: &Inner,
    landlock_abi: Option<i64>,
    platform: PlatformFence,
) -> (&'static str, Option<String>) {
    if inner.mode == WorkerFsIsolationMode::Off {
        return ("off", None);
    }
    match platform {
        PlatformFence::Linux => {
            if landlock_abi.unwrap_or(0) < 3 {
                return (
                    "unsupported",
                    Some(format!(
                        "{}: Landlock ABI 3 or newer is required (kernel: {})",
                        rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
                        landlock_abi.map_or_else(|| "none".to_string(), |abi| abi.to_string())
                    )),
                );
            }
        }
        PlatformFence::MacOs {
            already_confined,
            available,
        } => {
            if already_confined {
                return (
                    "unsupported",
                    Some(format!(
                        "{}: macOS Seatbelt is unavailable because this process already runs under a Seatbelt profile",
                        rsi_common::worker_fs_isolation::REASON_UNSUPPORTED
                    )),
                );
            }
            if !available {
                return (
                    "unsupported",
                    Some(format!(
                        "{}: macOS Seatbelt is unavailable on this host",
                        rsi_common::worker_fs_isolation::REASON_UNSUPPORTED
                    )),
                );
            }
        }
        PlatformFence::Other(os) => {
            return (
                "unsupported",
                Some(format!(
                    "{}: no worker filesystem fence on {os} yet",
                    rsi_common::worker_fs_isolation::REASON_UNSUPPORTED
                )),
            );
        }
    }
    match &inner.last_probe {
        Some(probe) if !probe.ok => (
            "probe_failed",
            Some(format!(
                "{}: {}",
                rsi_common::worker_fs_isolation::REASON_PROBE_FAILED,
                probe.error.clone().unwrap_or_else(|| {
                    probe
                        .cases
                        .iter()
                        .filter(|case| !case.ok)
                        .map(|case| case.name.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
            )),
        ),
        _ if inner.mode == WorkerFsIsolationMode::Enforce => ("enforcing", None),
        _ => ("probing", None),
    }
}

/// The degraded condition the health anomaly raises: `Some((state, detail))`
/// while the mode is not `off` and the fence is unsupported, the probe is
/// red, an `enforce` launch was refused since the last green probe
/// (`launch_refused`), or an operator-login condition is held
/// (`login_degraded`, hub #7013; a green probe does not hide it). With both a
/// refused launch and a login condition the state is `launch_refused` and
/// the detail names both.
#[must_use]
pub fn degraded(
    mode: WorkerFsIsolationMode,
    landlock_abi: Option<i64>,
) -> Option<(String, String)> {
    let status = status(mode, landlock_abi);
    match status.state.as_str() {
        "unsupported" | "probe_failed" => Some((
            status.state.clone(),
            status.reason.clone().unwrap_or_default(),
        )),
        "enforcing" => {
            let refused = status
                .last_refusal
                .as_ref()
                .filter(|refusal| {
                    status
                        .last_probe
                        .as_ref()
                        .is_none_or(|probe| refusal.at > probe.at)
                })
                .map(|refusal| {
                    format!(
                        "{} refused a {} launch: {}",
                        refusal.code, refusal.provider, refusal.detail
                    )
                });
            let login = (!status.login_conditions.is_empty()).then(|| {
                status
                    .login_conditions
                    .iter()
                    .map(|condition| {
                        format!(
                            "{} ({} login): {}",
                            condition.code, condition.provider, condition.detail
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            });
            match (refused, login) {
                (Some(refused), Some(login)) => {
                    Some(("launch_refused".to_string(), format!("{refused}; {login}")))
                }
                (Some(refused), None) => Some(("launch_refused".to_string(), refused)),
                (None, Some(login)) => Some(("login_degraded".to_string(), login)),
                (None, None) => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_bus_then_always() -> Vec<String> {
        std::iter::once(RESIDUAL_USER_BUS_REACHABLE.to_string())
            .chain(ALWAYS_RESIDUALS.map(str::to_string))
            .collect()
    }

    fn probe(ok: bool, at: &str) -> ProbeReport {
        ProbeReport {
            at: at.into(),
            trigger: "operator".into(),
            ok,
            wall_ms: 1,
            cases: vec![rsi_common::worker_fs_isolation::ProbeCase {
                name: "outside_read".into(),
                ok,
                detail: String::new(),
            }],
            missing_grants: vec!["/lib64".into()],
            error: None,
        }
    }

    /// One test drives the shared state through every classification, so no
    /// parallel test races on the process-wide value.
    #[test]
    fn state_classifies_off_probe_enforce_and_degraded() {
        reset_for_test();
        let abi = if cfg!(target_os = "linux") {
            Some(6)
        } else {
            None
        };
        let off = status(WorkerFsIsolationMode::Off, abi);
        assert_eq!(off.state, "off");
        // Nothing is confined while off: the user bus is open (hub #6636).
        assert_eq!(off.residuals, user_bus_then_always());
        assert_eq!(off.claim, CLAIM);
        assert_eq!(degraded(WorkerFsIsolationMode::Off, abi), None);
        if cfg!(target_os = "macos") {
            let probe_mode = status(WorkerFsIsolationMode::Probe, abi);
            if crate::worker_fs_isolation::landlock::available() {
                assert_eq!(probe_mode.state, "probing");
                assert_eq!(
                    status(WorkerFsIsolationMode::Enforce, abi).state,
                    "enforcing"
                );
            } else {
                assert_eq!(probe_mode.state, "unsupported");
                assert!(degraded(WorkerFsIsolationMode::Enforce, abi).is_some());
            }
            macos_seatbelt_classification_without_nesting_1624();
            reset_for_test();
            return;
        }
        if !cfg!(target_os = "linux") {
            let probe_mode = status(WorkerFsIsolationMode::Probe, abi);
            assert_eq!(probe_mode.state, "unsupported");
            assert!(degraded(WorkerFsIsolationMode::Enforce, abi).is_some());
            return;
        }
        assert_eq!(
            status(WorkerFsIsolationMode::Probe, Some(2)).state,
            "unsupported"
        );
        assert!(try_begin_probe());
        assert!(!try_begin_probe());
        finish_probe(probe(false, "2026-11-10T00:00:01.000000000Z"), None);
        let red = status(WorkerFsIsolationMode::Enforce, abi);
        assert_eq!(red.state, "probe_failed");
        assert!(red.reason.unwrap().contains("outside_read"));
        assert_eq!(red.missing_grants, vec!["/lib64"]);
        assert!(degraded(WorkerFsIsolationMode::Probe, abi).is_some());
        assert!(try_begin_probe());
        finish_probe(probe(true, "2026-11-10T00:00:02.000000000Z"), None);
        assert_eq!(
            status(WorkerFsIsolationMode::Enforce, abi).state,
            "enforcing"
        );
        assert_eq!(status(WorkerFsIsolationMode::Probe, abi).state, "probing");
        // hub #6679: a kernel below Landlock ABI 6 names the unscoped
        // signals; ABI 6 scopes them.
        assert!(
            status(WorkerFsIsolationMode::Probe, Some(5))
                .residuals
                .contains(&rsi_common::worker_fs_isolation::RESIDUAL_SIGNALS_UNSCOPED.to_string())
        );
        // hub #6636: below ABI 9 the user bus stays a named residual and leads
        // the list; on ABI 9 or newer the fence denies the connect and the
        // residual is gone, in `probe` and `enforce` alike.
        for abi in [6, 8] {
            assert_eq!(
                status(WorkerFsIsolationMode::Probe, Some(abi)).residuals,
                user_bus_then_always(),
                "ABI {abi}"
            );
        }
        for abi in [9, 10] {
            for mode in [WorkerFsIsolationMode::Probe, WorkerFsIsolationMode::Enforce] {
                assert_eq!(
                    status(mode, Some(abi)).residuals,
                    ALWAYS_RESIDUALS,
                    "ABI {abi} {mode:?}"
                );
            }
        }
        assert_eq!(degraded(WorkerFsIsolationMode::Enforce, abi), None);
        let session = Uuid::new_v4();
        record_confined(Some(session));
        record_confined(Some(session));
        record_refusal(LaunchRefusal {
            at: "2026-11-10T00:00:03.000000000Z".into(),
            provider: "Codex".into(),
            code: rsi_common::worker_fs_isolation::REASON_UNSUPPORTED.into(),
            detail: "slice 1 fences Claude CLI only".into(),
        });
        let enforcing = status(WorkerFsIsolationMode::Enforce, abi);
        assert_eq!(
            (
                enforcing.confined_sessions,
                enforcing.confined_launches,
                enforcing.refused_launches
            ),
            (1, 2, 1)
        );
        let (kind, detail) = degraded(WorkerFsIsolationMode::Enforce, abi).unwrap();
        assert_eq!(kind, "launch_refused");
        assert!(detail.contains("Codex"));
        login_conditions_keep_their_own_slot(abi);
        ssh_agent_residual_follows_the_kernel();
        reset_for_test();
    }

    /// Hub #7188 N1, driven from the state above: a probe policy that names
    /// the ssh agent (SSH_AUTH_SOCK set) keeps it below Landlock ABI 9 and in
    /// `off`, and the status drops it where a Unix connect is fenced.
    fn ssh_agent_residual_follows_the_kernel() {
        let agent = RESIDUAL_SSH_AGENT_REACHABLE.to_string();
        let policy = SessionFsPolicy {
            residuals: vec![agent.clone()],
            ..SessionFsPolicy::default()
        };
        finish_probe(probe(true, "2026-11-10T00:00:04.000000000Z"), Some(policy));
        for (mode, abi, named) in [
            (WorkerFsIsolationMode::Enforce, Some(8), true),
            (WorkerFsIsolationMode::Probe, None, true),
            (WorkerFsIsolationMode::Off, Some(9), true),
            (WorkerFsIsolationMode::Enforce, Some(9), false),
            (WorkerFsIsolationMode::Probe, Some(10), false),
        ] {
            assert_eq!(
                status(mode, abi).residuals.contains(&agent),
                named,
                "{mode:?} ABI {abi:?}"
            );
        }
    }

    fn condition(code: &str, at: &str, detail: &str) -> LaunchRefusal {
        LaunchRefusal {
            at: at.into(),
            provider: "Claude".into(),
            code: code.into(),
            detail: detail.into(),
        }
    }

    /// Hub #7013, driven from the state above (a green probe at :02, a
    /// refused Codex launch at :03): a login condition neither overwrites
    /// nor hides a refused launch, survives a later green probe, is replaced
    /// per code, and goes only when its owner clears it.
    fn login_conditions_keep_their_own_slot(abi: Option<i64>) {
        use rsi_common::worker_fs_isolation::{
            REASON_LOGIN_EXPIRING, REASON_LOGIN_REFRESH_FAILED, REASON_UNSUPPORTED,
        };
        let enforce = WorkerFsIsolationMode::Enforce;
        record_login_condition(condition(
            REASON_LOGIN_REFRESH_FAILED,
            "2026-11-10T00:00:04.000000000Z",
            "cause not_renewed",
        ));
        let (kind, detail) = degraded(enforce, abi).unwrap();
        assert_eq!(kind, "launch_refused");
        assert!(detail.contains("refused a Codex launch"), "{detail}");
        assert!(
            detail.contains(
                "worker_fs_isolation_login_refresh_failed (Claude login): cause not_renewed"
            ),
            "{detail}"
        );
        // A green canary after both hides the refused launch, never the login.
        finish_probe(probe(true, "2026-11-10T00:00:05.000000000Z"), None);
        let (kind, detail) = degraded(enforce, abi).unwrap();
        assert_eq!(kind, "login_degraded");
        assert_eq!(
            detail,
            "worker_fs_isolation_login_refresh_failed (Claude login): cause not_renewed"
        );
        let status_now = status(enforce, abi);
        assert_eq!(
            status_now.last_refusal.map(|refusal| refusal.code),
            Some(REASON_UNSUPPORTED.to_string())
        );
        assert_eq!(status_now.refused_launches, 1);
        // One slot per code: a newer failure replaces the older one.
        record_login_condition(condition(
            REASON_LOGIN_REFRESH_FAILED,
            "2026-11-10T00:00:06.000000000Z",
            "cause cli_timed_out",
        ));
        record_login_condition(condition(
            REASON_LOGIN_EXPIRING,
            "2026-11-10T00:00:06.000000000Z",
            "copies withdrawn",
        ));
        let held: Vec<(String, String)> = login_conditions()
            .into_iter()
            .map(|held| (held.code, held.detail))
            .collect();
        assert_eq!(
            held,
            vec![
                (
                    REASON_LOGIN_REFRESH_FAILED.to_string(),
                    "cause cli_timed_out".to_string()
                ),
                (
                    REASON_LOGIN_EXPIRING.to_string(),
                    "copies withdrawn".to_string()
                ),
            ]
        );
        // A launch refused in between stays readable as the last refusal.
        record_refusal(condition(
            REASON_LOGIN_EXPIRING,
            "2026-11-10T00:00:07.000000000Z",
            "expires in 300s",
        ));
        record_login_condition(LaunchRefusal {
            provider: "Codex".into(),
            ..condition(
                REASON_LOGIN_REFRESH_FAILED,
                "2026-11-10T00:00:07.000000000Z",
                "cause not_renewed",
            )
        });
        assert_eq!(login_conditions().len(), 3);
        assert!(clear_provider_login_condition(
            "Claude",
            REASON_LOGIN_REFRESH_FAILED
        ));
        assert!(!clear_provider_login_condition(
            "Claude",
            REASON_LOGIN_REFRESH_FAILED
        ));
        let held: Vec<(String, String)> = login_conditions()
            .into_iter()
            .map(|held| (held.provider, held.code))
            .collect();
        assert_eq!(
            held,
            vec![
                ("Claude".to_string(), REASON_LOGIN_EXPIRING.to_string()),
                ("Codex".to_string(), REASON_LOGIN_REFRESH_FAILED.to_string()),
            ]
        );
        assert!(clear_login_condition(REASON_LOGIN_REFRESH_FAILED));
        assert!(!clear_login_condition(REASON_LOGIN_REFRESH_FAILED));
        let status_now = status(enforce, abi);
        assert_eq!(
            status_now
                .last_refusal
                .map(|refusal| (refusal.code, refusal.detail)),
            Some((
                REASON_LOGIN_EXPIRING.to_string(),
                "expires in 300s".to_string()
            ))
        );
        assert_eq!(status_now.refused_launches, 2);
        assert_eq!(status_now.login_conditions.len(), 1);
        assert!(clear_login_condition(REASON_LOGIN_EXPIRING));
        let (kind, detail) = degraded(enforce, abi).unwrap();
        assert_eq!(kind, "launch_refused");
        assert_eq!(
            detail,
            "worker_fs_isolation_login_expiring refused a Claude launch: expires in 300s"
        );
        finish_probe(probe(true, "2026-11-10T00:00:08.000000000Z"), None);
        assert_eq!(degraded(enforce, abi), None);
    }

    // #1624: exercise macOS Seatbelt state classification directly without applying a Seatbelt profile.
    fn macos_seatbelt_classification_without_nesting_1624() {
        reset_for_test();
        let unconfined = PlatformFence::MacOs {
            already_confined: false,
            available: true,
        };
        let confined = PlatformFence::MacOs {
            already_confined: true,
            available: false,
        };
        let unavailable = PlatformFence::MacOs {
            already_confined: false,
            available: false,
        };
        assert_eq!(
            status_for(WorkerFsIsolationMode::Off, None, confined).state,
            "off"
        );
        let en = status_for(WorkerFsIsolationMode::Enforce, None, unconfined);
        assert_eq!(en.state, "enforcing");
        assert_eq!(en.reason, None);
        assert_eq!(en.residuals, ALWAYS_RESIDUALS);
        assert_eq!(
            status_for(WorkerFsIsolationMode::Probe, None, unconfined).state,
            "probing"
        );
        let red_confined = status_for(WorkerFsIsolationMode::Enforce, None, confined);
        assert_eq!(red_confined.state, "unsupported");
        assert!(
            red_confined
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("already runs under a Seatbelt profile"),
            "{:?}",
            red_confined.reason
        );
        let red_unavail = status_for(WorkerFsIsolationMode::Enforce, None, unavailable);
        assert_eq!(red_unavail.state, "unsupported");
        assert!(
            red_unavail
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("Seatbelt is unavailable"),
            "{:?}",
            red_unavail.reason
        );
        finish_probe(probe(false, "2026-11-10T00:00:01.000000000Z"), None);
        assert_eq!(
            status_for(WorkerFsIsolationMode::Enforce, None, unconfined).state,
            "probe_failed"
        );
        finish_probe(probe(true, "2026-11-10T00:00:02.000000000Z"), None);
        assert_eq!(
            status_for(WorkerFsIsolationMode::Enforce, None, unconfined).state,
            "enforcing"
        );
    }
}
