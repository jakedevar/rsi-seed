//! Bringing `seed-workers.slice` to the configured limits (#1116, hub #7308).
//!
//! A stop and start of a host (a cloud satellite, a reboot) leaves the user
//! slice inactive and drops every runtime-only limit; rsid then came up and
//! refused each worker launch with a generic mismatch until someone re-ran a
//! launcher by hand. Now rsid itself provisions the slice at startup, before it
//! admits a launch: it persists the limits as a systemd drop-in so the next
//! boot restores them, applies them and starts the slice. When that fails, the
//! refusal names the problem and the exact command that fixes it.

use super::{SCOPE_SLICE, WorkerScopeLimits};
use std::io;
use std::path::Path;
use std::process::Output;

/// The drop-in file under `~/.config/systemd/user/seed-workers.slice.d/` that
/// persists the limits. `scripts/rsid-scope.sh` writes the same bytes.
const DROPIN_FILE: &str = "limits.conf";
const MIB: u64 = 1024 * 1024;

/// `systemctl --user <args>` as the caller runs it (replaced by tests).
type Systemctl<'a> = &'a dyn Fn(&[&str]) -> io::Result<Output>;

/// One cgroup limit that is not what the settings ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LimitMismatch {
    file: &'static str,
    expected: u64,
    /// The file's text (`max` or a number), or `missing`.
    actual: String,
}

/// How the slice's cgroup stands against the configured limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SliceState {
    Matches,
    /// The slice's cgroup directory does not exist: the slice is not running.
    Inactive,
    Differs(Vec<LimitMismatch>),
}

/// How rsid startup left `seed-workers.slice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupOutcome {
    /// Active with the configured limits already; nothing was written.
    Ready,
    /// Started and/or reconciled, and verified. `persist_warning` is why the
    /// drop-in could not be written (this boot works; the next one would not).
    Provisioned { persist_warning: Option<String> },
    /// Left alone on purpose (another daemon's home, no slice on this host).
    #[cfg(target_os = "linux")]
    Skipped(String),
    /// Not usable: every worker launch is refused with this text, which names
    /// the problem and the exact command that fixes it.
    Refused(String),
}

impl WorkerScopeLimits {
    /// #9516: the four cgroup files of the slice and the value each must hold.
    #[must_use]
    pub fn expected_files(self) -> [(&'static str, u64); 4] {
        [
            ("memory.high", self.memory_high_mib * MIB),
            ("memory.max", self.memory_max_mib * MIB),
            ("memory.swap.max", self.memory_swap_max_mib * MIB),
            ("cpu.weight", self.cpu_weight),
        ]
    }

    /// Read the slice's four cgroup files; no D-Bus, so it is safe on the
    /// launch path (see `verify_parent`).
    pub(super) fn inspect_parent_files(self, path: &Path) -> SliceState {
        if !path.is_dir() {
            return SliceState::Inactive;
        }
        let mismatches: Vec<LimitMismatch> = self
            .expected_files()
            .into_iter()
            .filter_map(|(file, expected)| mismatch_of(path, file, expected))
            .collect();
        if mismatches.is_empty() {
            return SliceState::Matches;
        }
        SliceState::Differs(mismatches)
    }

    /// The unit properties the slice is configured with.
    fn slice_properties(self) -> [String; 4] {
        [
            format!("MemoryHigh={}M", self.memory_high_mib),
            format!("MemoryMax={}M", self.memory_max_mib),
            format!("MemorySwapMax={}M", self.memory_swap_max_mib),
            format!("CPUWeight={}", self.cpu_weight),
        ]
    }

    /// The one command that applies the configured limits and starts the slice.
    pub(super) fn remedy_command(self) -> String {
        format!(
            "systemctl --user set-property --runtime {SCOPE_SLICE} {} && systemctl --user start {SCOPE_SLICE}",
            self.slice_properties().join(" ")
        )
    }

    /// What is wrong with `state`, `None` when the slice matches.
    fn problem(self, state: &SliceState, path: &Path) -> Option<String> {
        match state {
            SliceState::Matches => None,
            SliceState::Inactive => Some(format!(
                "{SCOPE_SLICE} is not active (no cgroup at {}), so no worker can launch",
                path.display()
            )),
            SliceState::Differs(mismatches) => {
                let listed: Vec<String> = mismatches
                    .iter()
                    .map(|m| format!("{} expected {} actual {}", m.file, m.expected, m.actual))
                    .collect();
                Some(format!(
                    "{SCOPE_SLICE} aggregate limits differ from settings: {}",
                    listed.join("; ")
                ))
            }
        }
    }

    /// The launch refusal for `state`: the problem and the exact remedy.
    pub(super) fn refusal_message(self, state: &SliceState, path: &Path) -> Option<String> {
        let problem = self.problem(state, path)?;
        Some(format!(
            "{problem}. Run: {} (a slice that still holds workers needs them stopped first)",
            self.remedy_command()
        ))
    }

    /// The drop-in bytes: the configured limits, in the order and spelling
    /// `scripts/rsid-scope.sh` writes them.
    pub(super) fn dropin_contents(self) -> String {
        let [high, max, swap, weight] = self.slice_properties();
        format!(
            "# Written by rsid and the rsid launchers (#1116): the aggregate limits of {SCOPE_SLICE},\n\
             # so a reboot restores them. Change them through the rsid settings, not this file.\n\
             [Slice]\n{high}\n{max}\n{swap}\n{weight}\n"
        )
    }
}

fn mismatch_of(dir: &Path, file: &'static str, expected: u64) -> Option<LimitMismatch> {
    let actual = std::fs::read_to_string(dir.join(file))
        .ok()
        .map(|text| text.trim().to_string());
    if actual.as_deref().and_then(|text| text.parse::<u64>().ok()) == Some(expected) {
        return None;
    }
    Some(LimitMismatch {
        file,
        expected,
        actual: actual.unwrap_or_else(|| "missing".to_string()),
    })
}

/// Whether nothing runs in the slice: reconciling a busy slice would lower the
/// live limits under its workers (the shell provisioner's rule too). A file
/// that cannot be read counts as busy.
fn slice_is_idle(cgroup: &Path) -> bool {
    let field = |file: &str, key: &str| -> Option<u64> {
        let text = std::fs::read_to_string(cgroup.join(file)).ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.trim().parse().ok())
    };
    field("cgroup.events", "populated ") == Some(0)
        && field("cgroup.stat", "nr_descendants ") == Some(0)
}

/// Write the drop-in unless it already holds these bytes; `Ok(true)` when it
/// changed. The temporary name is not `*.conf`, so systemd never reads a
/// half-written file.
pub(super) fn write_limits_dropin(dir: &Path, limits: WorkerScopeLimits) -> io::Result<bool> {
    let wanted = limits.dropin_contents();
    let path = dir.join(DROPIN_FILE);
    if std::fs::read_to_string(&path).is_ok_and(|current| current == wanted) {
        return Ok(false);
    }
    std::fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{DROPIN_FILE}.tmp"));
    std::fs::write(&temp, wanted)?;
    std::fs::rename(&temp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })?;
    Ok(true)
}

fn run_ok(systemctl: Systemctl<'_>, args: &[&str]) -> Result<(), String> {
    let command = format!("systemctl --user {}", args.join(" "));
    let output = systemctl(args).map_err(|error| format!("cannot run {command}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    let start = (stderr.len().saturating_sub(300)..=stderr.len())
        .find(|at| stderr.is_char_boundary(*at))
        .unwrap_or(stderr.len());
    Err(format!(
        "{command} exited {}: {}",
        output.status,
        &stderr[start..]
    ))
}

/// Persist the drop-in and make systemd re-read it. A failure is a warning:
/// the runtime properties still make this boot's launches work.
fn persist_dropin(
    limits: WorkerScopeLimits,
    dropin_dir: Option<&Path>,
    systemctl: Systemctl<'_>,
) -> Option<String> {
    let Some(dir) = dropin_dir else {
        return Some("no user config directory for the persisted limits drop-in".into());
    };
    let changed = match write_limits_dropin(dir, limits) {
        Ok(changed) => changed,
        Err(error) => {
            return Some(format!(
                "cannot persist the {SCOPE_SLICE} limits in {}: {error}",
                dir.display()
            ));
        }
    };
    if !changed {
        return None;
    }
    run_ok(systemctl, &["daemon-reload"]).err()
}

/// Apply the configured limits to the (possibly not yet loaded) slice, then
/// start it. `--runtime` takes effect now; the drop-in covers the next boot.
fn apply_and_start(limits: WorkerScopeLimits, systemctl: Systemctl<'_>) -> Result<(), String> {
    let properties = limits.slice_properties();
    let mut set = vec!["set-property", "--runtime", SCOPE_SLICE];
    set.extend(properties.iter().map(String::as_str));
    run_ok(systemctl, &set)?;
    run_ok(systemctl, &["start", SCOPE_SLICE])
}

/// Bring the slice whose cgroup is `cgroup` to `limits`: nothing when it
/// already matches; otherwise persist the drop-in, apply the properties and
/// start it, then verify. A slice that holds workers and differs is left
/// unchanged and refused.
pub(super) fn provision(
    limits: WorkerScopeLimits,
    cgroup: &Path,
    dropin_dir: Option<&Path>,
    systemctl: Systemctl<'_>,
) -> StartupOutcome {
    let state = limits.inspect_parent_files(cgroup);
    let Some(problem) = limits.problem(&state, cgroup) else {
        return StartupOutcome::Ready;
    };
    let remedy = limits.remedy_command();
    if state != SliceState::Inactive && !slice_is_idle(cgroup) {
        return StartupOutcome::Refused(format!(
            "{problem}; the slice holds running workers, so rsid left its limits unchanged. \
             Stop them, then run: {remedy}"
        ));
    }
    let persist_warning = persist_dropin(limits, dropin_dir, systemctl);
    if let Err(detail) = apply_and_start(limits, systemctl) {
        return StartupOutcome::Refused(format!(
            "{problem}; startup provisioning failed: {detail}. Run: {remedy}"
        ));
    }
    let after = limits.inspect_parent_files(cgroup);
    match limits.problem(&after, cgroup) {
        None => StartupOutcome::Provisioned { persist_warning },
        Some(still) => StartupOutcome::Refused(format!(
            "startup provisioning ran but {still}. Run: {remedy}"
        )),
    }
}

/// Provision `seed-workers.slice` before rsid admits a worker launch (#1116).
/// Blocking `systemctl` work runs off the async threads; the outcome is logged
/// and returned. Never fails the start: a refused slice refuses launches, with
/// the remedy, instead.
#[cfg(target_os = "linux")]
pub async fn ensure_worker_slice_at_startup(data_dir: &Path) -> StartupOutcome {
    let data_dir = data_dir.to_path_buf();
    let outcome = tokio::task::spawn_blocking(move || startup_blocking(&data_dir))
        .await
        .unwrap_or_else(|error| {
            StartupOutcome::Refused(format!("{SCOPE_SLICE} startup task failed: {error}"))
        });
    log_outcome(&outcome);
    outcome
}

#[cfg(target_os = "linux")]
fn log_outcome(outcome: &StartupOutcome) {
    match outcome {
        StartupOutcome::Ready => {
            tracing::info!("{SCOPE_SLICE} is active with the configured limits");
        }
        StartupOutcome::Provisioned { persist_warning } => {
            tracing::info!("{SCOPE_SLICE} was provisioned to the configured limits at startup");
            persist_warning.iter().for_each(|warning| {
                tracing::warn!(%warning, "{SCOPE_SLICE} limits are not persisted for the next boot");
            });
        }
        StartupOutcome::Skipped(reason) => {
            tracing::info!(%reason, "{SCOPE_SLICE} startup provisioning skipped");
        }
        StartupOutcome::Refused(message) => {
            tracing::error!(%message, "{SCOPE_SLICE} is unusable; worker launches are refused until it is fixed");
        }
    }
}

/// The real host. Test builds never touch the user's systemd manager, and a
/// daemon whose data directory is not the user's own `~/.rsi-seed` (a throwaway
/// fixture sharing the manager) leaves the shared slice alone.
#[cfg(all(target_os = "linux", not(any(test, feature = "test-seam"))))]
fn startup_blocking(data_dir: &Path) -> StartupOutcome {
    use rsid_core::build_slice;

    if !build_slice::owns_user_slices(data_dir) {
        return StartupOutcome::Skipped(format!(
            "{} is not the user's own ~/.rsi-seed; the shared {SCOPE_SLICE} stays as it is",
            data_dir.display()
        ));
    }
    let limits = match WorkerScopeLimits::memory_limits_from_launcher_snapshot() {
        Ok(limits) => limits,
        Err(error) => return StartupOutcome::Refused(error.to_string()),
    };
    let cgroup = match super::own_worker_slice_cgroup_path() {
        Ok(cgroup) => cgroup,
        Err(error) => return StartupOutcome::Refused(error.to_string()),
    };
    let dropin_dir = dirs::config_dir().map(|dir| {
        dir.join("systemd")
            .join("user")
            .join(format!("{SCOPE_SLICE}.d"))
    });
    let systemctl = build_slice::user_manager_runner(Path::new(build_slice::SYSTEMCTL));
    provision(limits, &cgroup, dropin_dir.as_deref(), &systemctl)
}

/// #9516: bring `seed-workers.slice` to `limits` for this boot only: runtime
/// properties, no drop-in and no file in the user's home. For a seed whose
/// home is not the user's default one (a trial beside another instance, a
/// test), which [`ensure_worker_slice_at_startup`] leaves alone on purpose.
/// The slice is the seed's own, so sharing it between seed instances is
/// intended; a slice that holds workers and differs is refused as before.
#[cfg(target_os = "linux")]
pub async fn ensure_worker_slice_for_this_boot(limits: WorkerScopeLimits) -> StartupOutcome {
    let outcome = tokio::task::spawn_blocking(move || this_boot_blocking(limits))
        .await
        .unwrap_or_else(|error| {
            StartupOutcome::Refused(format!("{SCOPE_SLICE} provisioning task failed: {error}"))
        });
    log_outcome(&outcome);
    outcome
}

#[cfg(all(target_os = "linux", not(any(test, feature = "test-seam"))))]
fn this_boot_blocking(limits: WorkerScopeLimits) -> StartupOutcome {
    use rsid_core::build_slice;

    let cgroup = match super::own_worker_slice_cgroup_path() {
        Ok(cgroup) => cgroup,
        Err(error) => return StartupOutcome::Refused(error.to_string()),
    };
    let systemctl = build_slice::user_manager_runner(Path::new(build_slice::SYSTEMCTL));
    provision(limits, &cgroup, None, &systemctl)
}

#[cfg(all(target_os = "linux", any(test, feature = "test-seam")))]
fn this_boot_blocking(_limits: WorkerScopeLimits) -> StartupOutcome {
    StartupOutcome::Skipped("test build: the user's systemd manager is never touched".into())
}

#[cfg(all(target_os = "linux", any(test, feature = "test-seam")))]
fn startup_blocking(_data_dir: &Path) -> StartupOutcome {
    StartupOutcome::Skipped("test build: the user's systemd manager is never touched".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::process::ExitStatusExt;
    use std::path::PathBuf;

    fn limits() -> WorkerScopeLimits {
        WorkerScopeLimits::new(512, 1024, 0, 50).unwrap()
    }

    fn output(code: i32, stderr: &str) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn write_slice(dir: &Path, high: &str, max: &str, populated: u32) {
        std::fs::create_dir_all(dir).unwrap();
        let files = [
            ("memory.high", high.to_string()),
            ("memory.max", max.to_string()),
            ("memory.swap.max", "0".to_string()),
            ("cpu.weight", "50".to_string()),
            ("cgroup.events", format!("populated {populated}\nfrozen 0")),
            ("cgroup.stat", format!("nr_descendants {populated}")),
        ];
        for (name, text) in files {
            std::fs::write(dir.join(name), format!("{text}\n")).unwrap();
        }
    }

    /// A user manager over a fake cgroup root: `set-property --runtime` writes
    /// the limits into the slice's cgroup files when it exists, and `start`
    /// creates the cgroup from them, as the real manager would.
    struct FakeManager {
        cgroup: PathBuf,
        calls: RefCell<Vec<String>>,
        fail_start: bool,
        pending: RefCell<Vec<(&'static str, String)>>,
    }

    impl FakeManager {
        fn new(cgroup: &Path) -> Self {
            Self {
                cgroup: cgroup.to_path_buf(),
                calls: RefCell::default(),
                fail_start: false,
                pending: RefCell::default(),
            }
        }

        fn run(&self, args: &[&str]) -> io::Result<Output> {
            self.calls.borrow_mut().push(args.join(" "));
            match args {
                ["set-property", "--runtime", _slice, props @ ..] => {
                    *self.pending.borrow_mut() = props.iter().map(|p| property_file(p)).collect();
                    self.write_pending_if_active();
                    Ok(output(0, ""))
                }
                ["start", _slice] if self.fail_start => {
                    Ok(output(1, "Failed to start seed-workers.slice: no bus"))
                }
                ["start", _slice] => {
                    std::fs::create_dir_all(&self.cgroup).unwrap();
                    self.write_pending_if_active();
                    Ok(output(0, ""))
                }
                _ => Ok(output(0, "")),
            }
        }

        fn write_pending_if_active(&self) {
            if !self.cgroup.is_dir() {
                return;
            }
            for (file, value) in self.pending.borrow().iter() {
                std::fs::write(self.cgroup.join(file), format!("{value}\n")).unwrap();
            }
            for idle in [
                ("cgroup.events", "populated 0\n"),
                ("cgroup.stat", "nr_descendants 0\n"),
            ] {
                std::fs::write(self.cgroup.join(idle.0), idle.1).unwrap();
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    /// `MemoryHigh=512M` -> (`memory.high`, bytes); `CPUWeight=50` -> (`cpu.weight`, 50).
    fn property_file(property: &str) -> (&'static str, String) {
        let (name, value) = property.split_once('=').unwrap();
        let mib =
            |text: &str| (text.trim_end_matches('M').parse::<u64>().unwrap() * MIB).to_string();
        match name {
            "MemoryHigh" => ("memory.high", mib(value)),
            "MemoryMax" => ("memory.max", mib(value)),
            "MemorySwapMax" => ("memory.swap.max", mib(value)),
            _ => ("cpu.weight", value.to_string()),
        }
    }

    #[test]
    fn inactive_slice_is_provisioned_at_startup_and_then_verifies() {
        let root = tempfile::tempdir().unwrap();
        let cgroup = root.path().join("seed.slice/seed-workers.slice");
        let dropin_dir = root.path().join("config/systemd/user/seed-workers.slice.d");
        assert!(!cgroup.exists());
        let refusal = limits()
            .verify_parent_files(&cgroup)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("seed-workers.slice is not active"),
            "{refusal}"
        );

        let manager = FakeManager::new(&cgroup);
        let outcome = provision(limits(), &cgroup, Some(&dropin_dir), &|args| {
            manager.run(args)
        });

        assert_eq!(
            outcome,
            StartupOutcome::Provisioned {
                persist_warning: None
            }
        );
        assert_eq!(
            manager.calls(),
            [
                "daemon-reload",
                "set-property --runtime seed-workers.slice MemoryHigh=512M MemoryMax=1024M MemorySwapMax=0M CPUWeight=50",
                "start seed-workers.slice",
            ]
        );
        assert!(limits().verify_parent_files(&cgroup).is_ok());
        assert_eq!(
            std::fs::read_to_string(dropin_dir.join("limits.conf")).unwrap(),
            limits().dropin_contents()
        );
    }

    #[test]
    fn a_matching_slice_is_left_untouched() {
        let root = tempfile::tempdir().unwrap();
        let cgroup = root.path().join("seed-workers.slice");
        write_slice(&cgroup, "536870912", "1073741824", 1);
        let dropin_dir = root.path().join("dropin");
        let manager = FakeManager::new(&cgroup);

        let outcome = provision(limits(), &cgroup, Some(&dropin_dir), &|args| {
            manager.run(args)
        });

        assert_eq!(outcome, StartupOutcome::Ready);
        assert!(manager.calls().is_empty());
        assert!(!dropin_dir.exists());
    }

    #[test]
    fn an_idle_slice_with_other_limits_is_reconciled() {
        let root = tempfile::tempdir().unwrap();
        let cgroup = root.path().join("seed-workers.slice");
        write_slice(&cgroup, "536870912", "max", 0);
        let manager = FakeManager::new(&cgroup);

        let outcome = provision(limits(), &cgroup, None, &|args| manager.run(args));

        assert!(matches!(
            outcome,
            StartupOutcome::Provisioned {
                persist_warning: Some(_)
            }
        ));
        assert!(limits().verify_parent_files(&cgroup).is_ok());
    }

    #[test]
    fn differing_limits_refuse_with_expected_actual_and_the_remedy() {
        let root = tempfile::tempdir().unwrap();
        let cgroup = root.path().join("seed-workers.slice");
        write_slice(&cgroup, "536870912", "max", 2);

        let refusal = limits()
            .verify_parent_files(&cgroup)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("memory.max expected 1073741824 actual max"),
            "{refusal}"
        );
        assert!(!refusal.contains("memory.high expected"), "{refusal}");
        assert!(refusal.contains(&limits().remedy_command()), "{refusal}");
        assert_eq!(
            limits().remedy_command(),
            "systemctl --user set-property --runtime seed-workers.slice MemoryHigh=512M MemoryMax=1024M MemorySwapMax=0M CPUWeight=50 && systemctl --user start seed-workers.slice"
        );

        // A slice that holds workers is not touched at startup; the refusal says so.
        let manager = FakeManager::new(&cgroup);
        let StartupOutcome::Refused(message) =
            provision(limits(), &cgroup, None, &|args| manager.run(args))
        else {
            panic!("a busy slice with other limits must be refused");
        };
        assert!(manager.calls().is_empty());
        assert!(
            message.contains("memory.max expected 1073741824 actual max"),
            "{message}"
        );
        assert!(message.contains("holds running workers"), "{message}");
        assert!(message.contains(&limits().remedy_command()), "{message}");
    }

    #[test]
    fn a_missing_limit_file_is_named_missing() {
        let root = tempfile::tempdir().unwrap();
        let cgroup = root.path().join("seed-workers.slice");
        write_slice(&cgroup, "536870912", "1073741824", 0);
        std::fs::remove_file(cgroup.join("cpu.weight")).unwrap();
        let refusal = limits()
            .verify_parent_files(&cgroup)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("cpu.weight expected 50 actual missing"),
            "{refusal}"
        );
    }

    #[test]
    fn a_failed_start_refuses_launches_with_the_exact_remedy() {
        let root = tempfile::tempdir().unwrap();
        let cgroup = root.path().join("seed-workers.slice");
        let mut manager = FakeManager::new(&cgroup);
        manager.fail_start = true;

        let StartupOutcome::Refused(message) =
            provision(limits(), &cgroup, None, &|args| manager.run(args))
        else {
            panic!("a failed start must be refused");
        };
        assert!(
            message.contains("systemctl --user start seed-workers.slice exited"),
            "{message}"
        );
        assert!(message.contains("no bus"), "{message}");
        assert!(message.contains(&limits().remedy_command()), "{message}");
        // The launch path then refuses with the accurate state and the same remedy.
        let launch = limits()
            .verify_parent_files(&cgroup)
            .unwrap_err()
            .to_string();
        assert!(
            launch.contains("seed-workers.slice is not active"),
            "{launch}"
        );
        assert!(launch.contains(&limits().remedy_command()), "{launch}");
    }

    #[test]
    fn the_dropin_is_written_once_and_rewritten_when_the_limits_change() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("systemd/user/seed-workers.slice.d");
        assert!(write_limits_dropin(&dir, limits()).unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join("limits.conf")).unwrap(),
            "# Written by rsid and the rsid launchers (#1116): the aggregate limits of seed-workers.slice,\n\
             # so a reboot restores them. Change them through the rsid settings, not this file.\n\
             [Slice]\nMemoryHigh=512M\nMemoryMax=1024M\nMemorySwapMax=0M\nCPUWeight=50\n"
        );
        assert!(!write_limits_dropin(&dir, limits()).unwrap());
        let other = WorkerScopeLimits::new(1024, 2048, 0, 20).unwrap();
        assert!(write_limits_dropin(&dir, other).unwrap());
        let text = std::fs::read_to_string(dir.join("limits.conf")).unwrap();
        assert!(
            text.contains("MemoryMax=2048M") && text.contains("CPUWeight=20"),
            "{text}"
        );
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["limits.conf"]);
    }

    #[test]
    fn an_unwritable_dropin_does_not_stop_this_boots_provisioning() {
        let root = tempfile::tempdir().unwrap();
        let cgroup = root.path().join("seed-workers.slice");
        let blocker = root.path().join("not-a-dir");
        std::fs::write(&blocker, "file").unwrap();
        let manager = FakeManager::new(&cgroup);

        let outcome = provision(limits(), &cgroup, Some(&blocker.join("dropin")), &|args| {
            manager.run(args)
        });

        let StartupOutcome::Provisioned {
            persist_warning: Some(warning),
        } = outcome
        else {
            panic!("provisioning must still succeed: {outcome:?}");
        };
        assert!(warning.contains("cannot persist"), "{warning}");
        assert!(!manager.calls().iter().any(|call| call == "daemon-reload"));
        assert!(limits().verify_parent_files(&cgroup).is_ok());
    }
}
