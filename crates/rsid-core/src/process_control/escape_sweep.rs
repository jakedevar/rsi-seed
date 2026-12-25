//! Termination of descendants that left their process group (#3900, #7310).
//!
//! `ProcessContainment::Group` lets a descendant call `setsid`/`setpgid` (Docker's `ssh://`
//! connection helper does, #3890), so signalling the leader's group no longer reaches it. An
//! [`EscapeSweep`] closes that gap on Linux without a cgroup (which needs delegation the daemon
//! may not have): it tags the command's environment with a unique marker and makes the leader a
//! child subreaper, and [`EscapeSweep::sweep`] SIGKILLs every live process that either carries
//! the marker or descends from the leader. On macOS (#7310) there is no subreaper: the same unique
//! marker is read from each process's environment (`KERN_PROCARGS2`) and a process is signalled only
//! as the incarnation (pid plus start time) the table read named; [`EscapeSweep::sweep_report`]
//! says what it could not rule out. Elsewhere it is a no-op and the group kill remains the only
//! containment.
//!
//! A turn adopted after a daemon restart (#7350 W1) re-arms from the surviving shim: its marker is
//! read back from the shim's environment ([`EscapeSweep::readopt`]), fenced by the start time its
//! custody recorded, and when that cannot be proven the caller logs that the turn has no sweep.
//!
//! Limits: a descendant that both clears its environment and has its parent die after the leader
//! is already gone is not found (on macOS the sweep cannot tell, and its report says only what it
//! read; orphans of system services or older sessions are counted as set aside, not listed). The
//! sweep is a best-effort `/proc` scan, not a kernel guarantee.

use std::process::Command;

/// Which processes one table read owns; pure, so tested on every host (unused off macOS).
mod claim;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::SweepReport;

/// Environment variable that carries the per-run marker into every descendant.
pub const ESCAPE_SWEEP_ENV: &str = "SEED_ESCAPE_SWEEP_ID";

/// Remove an inherited launch marker from the daemon's own environment (#7350 N2). A daemon
/// started from inside a worker (a dev daemon, a restart helper) carries that worker's marker,
/// and every unarmed child it then spawns would inherit it, tying unrelated processes to a
/// run whose sweep would reap them. Each launch is armed with its own fresh marker, so nothing
/// legitimate reads this one from the daemon. Call it while single-threaded, before any
/// worker, job or helper mode that must keep its marker runs; macOS only (a no-op elsewhere).
pub fn strip_inherited_marker() {
    #[cfg(target_os = "macos")]
    // SAFETY: the caller is single-threaded startup, like the supervisor-marker scrub.
    unsafe {
        std::env::remove_var(ESCAPE_SWEEP_ENV);
    }
}

/// One armed command's escape sweep. Cheap to hold; scans only when [`sweep`](Self::sweep) runs.
#[derive(Debug, Clone)]
pub struct EscapeSweep {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    marker: String,
    /// Descendants recorded while they linked to the leader (macOS, #7310).
    #[cfg(target_os = "macos")]
    recorded: macos::Recorded,
    /// No descendant started before this (epoch microseconds), macOS.
    #[cfg(target_os = "macos")]
    not_before: u64,
    /// The surviving process a re-armed sweep (a turn adopted after a daemon restart) hangs on,
    /// as the incarnation (pid, start micros) its custody row recorded (macOS, #7350 W1).
    #[cfg(target_os = "macos")]
    adopted: Option<(i32, u64)>,
}

impl EscapeSweep {
    /// Tag `command` so its descendants can be found later, and (Linux) make the spawned leader a
    /// child subreaper so a descendant orphaned while the leader lives stays below it.
    pub fn arm(command: &mut Command) -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let marker = format!(
                "{}-{}-{nanos}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            command.env(ESCAPE_SWEEP_ENV, &marker);
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::process::CommandExt;
                // SAFETY: the callback makes one async-signal-safe `prctl` syscall after fork.
                unsafe {
                    command.pre_exec(|| {
                        // Best effort: a kernel or sandbox that refuses it still has the marker scan.
                        nix::libc::prctl(nix::libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
                        Ok(())
                    });
                }
            }
            Self {
                marker,
                #[cfg(target_os = "macos")]
                recorded: macos::Recorded::default(),
                #[cfg(target_os = "macos")]
                not_before: u64::try_from(nanos / 1000).unwrap_or(0),
                #[cfg(target_os = "macos")]
                adopted: None,
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = command;
            Self {}
        }
    }

    /// macOS (#7350 W1, #1369): re-arm the sweep of a turn adopted after a daemon restart. The
    /// marker the restart lost is still in the environment of the surviving shim (it was armed
    /// on the shim's command and the shim passes its environment on), so it is read back from
    /// there, only while `pid` still names the incarnation that started at `started` (the start
    /// time the turn's custody recorded). The shim is the sweep's leader anchor and every later
    /// read is fenced by that start time. `Err` names why no sweep could be armed (the shim has
    /// exited, was recorded without a start time, or withholds its environment); the caller logs
    /// it, and then the adopted turn has no sweep.
    ///
    /// # Errors
    /// The reason the surviving shim's marker could not be proven.
    #[cfg(target_os = "macos")]
    pub fn readopt(pid: u32, started: Option<u64>) -> Result<Self, String> {
        let started = started.ok_or_else(|| {
            "its custody recorded no start time, so the shim cannot be told from a reused pid"
                .to_string()
        })?;
        let pid = i32::try_from(pid).map_err(|_| format!("pid {pid} is out of range"))?;
        let marker = macos::read_marker(pid, started)?;
        Ok(Self {
            marker,
            recorded: macos::Recorded::default(),
            // Nothing the shim started can predate the shim.
            not_before: started,
            adopted: Some((pid, started)),
        })
    }

    /// macOS: the sweep of [`sweep`](Self::sweep), reporting what it signalled and why it cannot
    /// claim every descendant gone (#7310). `leader` is the leader's pid while the caller still
    /// holds it unreaped, else `None`; the leader's incarnation is read when the sweep starts.
    #[cfg(target_os = "macos")]
    pub fn sweep_report(&self, leader: Option<nix::unistd::Pid>) -> SweepReport {
        macos::sweep(
            &self.marker,
            &self.recorded,
            self.not_before,
            leader.map(nix::unistd::Pid::as_raw),
            self.adopted,
        )
    }

    /// macOS: record the descendants that link to `leader` now (a cheap read, no environment), so
    /// a later sweep can still own one after it was orphaned. `leader` must be unreaped.
    #[cfg(target_os = "macos")]
    pub fn note_descendants(&self, leader: nix::unistd::Pid) {
        macos::note(
            &self.recorded,
            self.not_before,
            Some(leader.as_raw()),
            self.adopted,
        );
    }

    /// SIGKILL every live process that carries this run's marker or descends from `leader`
    /// (pass `None` once the leader is reaped, because its numeric id may name something else).
    /// Repeats until a scan finds nothing alive, so a process forked during the sweep is caught.
    pub fn sweep(&self, leader: Option<nix::unistd::Pid>) {
        #[cfg(target_os = "macos")]
        {
            let _ = self.sweep_report(leader);
        }
        #[cfg(target_os = "linux")]
        {
            let me = std::process::id();
            for _ in 0..64 {
                let targets = linux::live_targets(&self.marker, leader, me);
                if targets.is_empty() {
                    return;
                }
                for pid in targets {
                    // SAFETY: plain `kill(2)` of a pid just observed carrying our marker or
                    // descending from our child.
                    unsafe {
                        nix::libc::kill(pid as nix::libc::pid_t, nix::libc::SIGKILL);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = leader;
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{HashMap, HashSet};

    /// `(state, ppid)` from `/proc/<pid>/stat`; the command name may hold spaces and parentheses,
    /// so parse after the last `)`.
    fn state_and_parent(pid: u32) -> Option<(u8, u32)> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let close = stat.iter().rposition(|byte| *byte == b')')?;
        let mut fields = stat.get(close + 1..)?.split(|byte| *byte == b' ').skip(1);
        let state = *fields.next()?.first()?;
        let ppid = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
        Some((state, ppid))
    }

    fn carries_marker(pid: u32, marker: &str) -> bool {
        let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
            return false;
        };
        let needle = format!("{}={marker}", super::ESCAPE_SWEEP_ENV);
        environ
            .split(|byte| *byte == 0)
            .any(|entry| entry == needle.as_bytes())
    }

    /// Live (non-zombie) pids to kill: marker carriers plus the leader's descendant tree.
    pub(super) fn live_targets(
        marker: &str,
        leader: Option<nix::unistd::Pid>,
        me: u32,
    ) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut state = HashMap::new();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if let Some((letter, parent)) = state_and_parent(pid) {
                state.insert(pid, letter);
                children.entry(parent).or_default().push(pid);
            }
        }
        let mut found = HashSet::new();
        if let Some(root) = leader.map(|pid| pid.as_raw() as u32) {
            let mut stack = vec![root];
            while let Some(pid) = stack.pop() {
                for child in children.get(&pid).into_iter().flatten() {
                    if found.insert(*child) {
                        stack.push(*child);
                    }
                }
            }
            if state.contains_key(&root) {
                found.insert(root);
            }
        }
        for pid in state.keys() {
            if !found.contains(pid) && carries_marker(*pid, marker) {
                found.insert(*pid);
            }
        }
        found.remove(&me);
        found
            .into_iter()
            .filter(|pid| state.get(pid).is_some_and(|letter| *letter != b'Z'))
            .collect()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|stat| {
                !stat
                    .rsplit(')')
                    .next()
                    .unwrap_or("")
                    .trim_start()
                    .starts_with('Z')
            })
            .unwrap_or(false)
    }

    #[test]
    fn sweep_kills_a_setsid_descendant_that_left_the_group() {
        let dir = tempfile::tempdir().expect("pid file directory");
        let pid_file = dir.path().join("escaped.pid");
        let mut command = Command::new("sh");
        command
            .env("PID_FILE", &pid_file)
            .args([
                "-c",
                "setsid sh -c 'echo $$ > \"$PID_FILE\"; exec sleep 30' & wait",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let sweep = EscapeSweep::arm(&mut command);
        let mut leader = command.spawn().expect("spawn");
        let escaped: u32 = (0..200)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(25));
                std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
            })
            .expect("escaped child published its pid");
        assert!(alive(escaped));
        sweep.sweep(Some(nix::unistd::Pid::from_raw(leader.id() as i32)));
        let _ = leader.wait();
        let dead = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(25));
            !alive(escaped)
        });
        assert!(dead, "setsid descendant {escaped} survived the sweep");
    }
}
