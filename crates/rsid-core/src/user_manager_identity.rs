//! The user's systemd manager and its `(sd-pam)`, identified by facts only PID
//! 1 or the kernel control (#4491, #4492).
//!
//! A same-UID process can rename itself (`PR_SET_NAME`), move itself within the
//! delegated `user@UID.service` cgroup (its `cgroup.procs` files belong to the
//! user), lead its own session, be adopted by PID 1 and fork children that never
//! execute. So a name, a cgroup, a session lineage or a parent of PID 1 proves
//! nothing. What it cannot change is what the system manager reports as the
//! main process of `user@UID.service`: only PID 1 records it, and that unit
//! (`NotifyAccess=main`) takes a new `MAINPID=` only from its own main process.
//!
//! The rule, one place for every caller (the settlement-quarantine holder proof
//! in `rsid` and the scratch reclaim in `rsid-jobs`):
//!
//! - the manager is exactly the PID that the system manager reports as
//!   `user@UID.service`'s `MainPID`, named `systemd`, with the uid;
//! - `(sd-pam)` is a direct child of that PID (`PPid`), named exactly
//!   `(sd-pam)`, that never executed a binary (`PF_FORKNOEXEC`), with the same
//!   uid as the manager. The manager's pre-exec child forks it before it
//!   executes `systemd --user`; any other direct child has executed its own
//!   image, and a same-UID process cannot become a child of the real manager.
//!
//! PID 1's answer is a PID in the initial PID namespace, so it is used only
//! when this process and the `/proc` it reads are in that namespace too. A
//! scoped test runs under `unshare --pid --mount-proc`, where the same number
//! names another process or none.
//!
//! A lookup failure, a host without systemd, a `MainPID` of 0, another PID
//! namespace, an unreadable or
//! malformed record and every mismatch is untrusted. Untrusted fails each
//! caller's holder proof closed when it needs the exemption. Only Linux has the
//! facts: every other platform is untrusted.

use std::io;
use std::path::Path;

/// One of the two platform processes this module may identify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserManagerProcess {
    /// `systemd --user`: the main process of `user@UID.service`.
    Manager,
    /// The manager's `(sd-pam)` PAM session helper.
    SdPam,
}

/// The exact names the kernel reports in `/proc/<pid>/stat`.
pub const USER_MANAGER_COMM: &str = "systemd";
pub const SD_PAM_COMM: &str = "(sd-pam)";

/// Whether `comm` could name one of the two classes. Lets a caller skip the
/// system-manager lookup for every other process; it proves nothing.
#[must_use]
pub fn may_name_user_manager_process(comm: &str) -> bool {
    comm == USER_MANAGER_COMM || comm == SD_PAM_COMM
}

/// Identify `pid` under `proc_root` as the user manager of `uid` or its
/// `(sd-pam)`, by the rule in the module documentation.
///
/// `Ok(None)` is untrusted: the process is gone, its record is malformed, the
/// system manager gave no answer, or a fact does not match. `Err` is a `/proc`
/// read that failed for another reason, which a caller also treats as
/// untrusted (and may report).
pub fn classify_user_manager_process(
    proc_root: &Path,
    pid: i32,
    uid: u32,
) -> io::Result<Option<UserManagerProcess>> {
    #[cfg(target_os = "linux")]
    {
        linux::classify(proc_root, pid, uid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (proc_root, pid, uid);
        Ok(None)
    }
}

/// The system manager's `MainPID` for `user@<uid>.service`, asked of PID 1
/// (never a `--user` manager). Only the real `/proc` has one: any other
/// `proc_root` is a fixture, answered only by the test seam.
///
/// `Ok(None)`: no main process (`MainPID` 0, an inactive or missing unit).
pub fn system_user_manager_main_pid(proc_root: &Path, uid: u32) -> io::Result<Option<i32>> {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(answer) = test_seam::answer(proc_root, uid) {
        return answer;
    }
    if proc_root != Path::new("/proc") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the system manager answers only for the host /proc",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        linux::require_initial_pid_namespace()?;
        linux::query_system_user_manager_main_pid(uid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = uid;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no systemd system manager on this platform",
        ))
    }
}

/// `systemctl show --value -p MainPID` output: a decimal PID and a newline.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_main_pid(output: &[u8]) -> io::Result<Option<i32>> {
    let text = std::str::from_utf8(output)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "MainPID is not UTF-8"))?
        .trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MainPID is not a process id: {text:?}"),
        ));
    }
    let pid = text
        .parse::<i32>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // 0 is "no main process"; PID 1 is never a user manager.
    Ok((pid > 1).then_some(pid))
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{SD_PAM_COMM, USER_MANAGER_COMM, UserManagerProcess, parse_main_pid};
    use std::io::{self, Read};
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// The system manager binary; [`crate::build_slice::SYSTEMCTL`].
    const SYSTEMCTL: &str = crate::build_slice::SYSTEMCTL;
    /// A lookup past this is a failure (untrusted), never a wait in a proof.
    const MAIN_PID_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
    const MAIN_PID_LOOKUP_POLL: Duration = Duration::from_millis(5);
    const MAIN_PID_MAX_BYTES: u64 = 64;
    const STAT_MAX_BYTES: u64 = 4096;
    const STATUS_MAX_BYTES: u64 = 64 * 1024;
    /// Linux `PF_FORKNOEXEC` (`/proc/<pid>/stat` field 9): set by fork,
    /// cleared by every `execve`. Only the kernel writes it.
    const PF_FORKNOEXEC: u64 = 0x0000_0040;
    /// Linux `PROC_PID_INIT_INO` (`include/linux/proc_ns.h`): the fixed inode
    /// of the initial PID namespace; a namespace created later never has it.
    const PROC_PID_INIT_INO: u64 = 0xEFFF_FFFC;

    /// This process is in the initial PID namespace and `/proc` shows it by
    /// its own PID there, so a PID that PID 1 reports names the same process
    /// under `/proc`. Anything else is `Unsupported`, which is untrusted.
    pub(super) fn require_initial_pid_namespace() -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let namespace = std::fs::metadata("/proc/self/ns/pid")?;
        let shown = std::fs::read_link("/proc/self")?;
        let own = std::process::id().to_string();
        if namespace.ino() != PROC_PID_INIT_INO || shown.as_path() != Path::new(&own) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "not in the initial PID namespace, where PID 1 reports MainPID",
            ));
        }
        Ok(())
    }

    /// The `/proc/<pid>/stat` facts this rule reads, all from one read.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct ProcStat {
        comm: String,
        state: u8,
        parent_pid: i32,
        flags: u64,
        start_time: u64,
    }

    pub(super) fn classify(
        proc_root: &Path,
        pid: i32,
        uid: u32,
    ) -> io::Result<Option<UserManagerProcess>> {
        if pid <= 1 {
            return Ok(None);
        }
        let Some(before) = read_stat(proc_root, pid)? else {
            return Ok(None);
        };
        let class = match before.comm.as_str() {
            USER_MANAGER_COMM => UserManagerProcess::Manager,
            SD_PAM_COMM => UserManagerProcess::SdPam,
            _ => return Ok(None),
        };
        if is_dead(before.state) || !has_only_uid(proc_root, pid, uid)? {
            return Ok(None);
        }
        let main_pid = match super::system_user_manager_main_pid(proc_root, uid) {
            Ok(Some(main_pid)) => main_pid,
            Ok(None) => return Ok(None),
            Err(error) => {
                tracing::debug!(
                    pid,
                    uid,
                    %error,
                    "user manager MainPID lookup failed; the process stays untrusted"
                );
                return Ok(None);
            }
        };
        match class {
            UserManagerProcess::Manager => {
                if pid != main_pid {
                    return Ok(None);
                }
            }
            UserManagerProcess::SdPam => {
                if before.parent_pid != main_pid || before.flags & PF_FORKNOEXEC == 0 {
                    return Ok(None);
                }
                let Some(manager) = read_stat(proc_root, main_pid)? else {
                    return Ok(None);
                };
                if is_dead(manager.state) || !has_only_uid(proc_root, main_pid, uid)? {
                    return Ok(None);
                }
            }
        }
        // The same incarnation, with the same parent, before and after the
        // answer: so it was the main process (or its child) when PID 1
        // answered. A parent that exited in between reparents the child.
        let Some(after) = read_stat(proc_root, pid)? else {
            return Ok(None);
        };
        if after.comm != before.comm
            || after.parent_pid != before.parent_pid
            || after.start_time != before.start_time
            || after.flags & PF_FORKNOEXEC != before.flags & PF_FORKNOEXEC
            || is_dead(after.state)
        {
            return Ok(None);
        }
        Ok(Some(class))
    }

    fn is_dead(state: u8) -> bool {
        matches!(state, b'Z' | b'X' | b'x')
    }

    /// `None` for a process that is gone or a record over `limit`.
    fn read_bounded(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if is_gone(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        match file.take(limit + 1).read_to_end(&mut bytes) {
            Ok(_) => {}
            Err(error) if is_gone(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
        Ok((bytes.len() as u64 <= limit).then_some(bytes))
    }

    fn is_gone(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(nix::libc::ESRCH)
    }

    /// `None` when the process is gone or its stat cannot be parsed.
    fn read_stat(proc_root: &Path, pid: i32) -> io::Result<Option<ProcStat>> {
        let Some(bytes) = read_bounded(
            &proc_root.join(pid.to_string()).join("stat"),
            STAT_MAX_BYTES,
        )?
        else {
            return Ok(None);
        };
        Ok(parse_stat(&bytes))
    }

    fn parse_stat(bytes: &[u8]) -> Option<ProcStat> {
        let stat = std::str::from_utf8(bytes).ok()?;
        let open = stat.find('(')?;
        let (head, tail) = stat.rsplit_once(") ")?;
        let comm = head.get(open + 1..)?.to_string();
        // After the comm: state ppid pgrp session tty_nr tpgid flags ... and
        // field 22 of the record (index 19 here) is the start time.
        let fields = tail.split_whitespace().collect::<Vec<_>>();
        let state = match fields.first()?.as_bytes() {
            [state] => *state,
            _ => return None,
        };
        Some(ProcStat {
            comm,
            state,
            parent_pid: fields.get(1)?.parse().ok()?,
            flags: fields.get(6)?.parse().ok()?,
            start_time: fields.get(19)?.parse().ok()?,
        })
    }

    /// Real, effective, saved and filesystem uids (`/proc/<pid>/status`) are
    /// all `uid`. A missing or malformed record is `false`.
    fn has_only_uid(proc_root: &Path, pid: i32, uid: u32) -> io::Result<bool> {
        let Some(bytes) = read_bounded(
            &proc_root.join(pid.to_string()).join("status"),
            STATUS_MAX_BYTES,
        )?
        else {
            return Ok(false);
        };
        let Ok(status) = std::str::from_utf8(&bytes) else {
            return Ok(false);
        };
        let mut lines = status.lines().filter_map(|line| line.strip_prefix("Uid:"));
        let (Some(uids), None) = (lines.next(), lines.next()) else {
            return Ok(false);
        };
        let uids = uids
            .split_whitespace()
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>();
        Ok(matches!(uids, Ok(uids) if uids.len() == 4 && uids.iter().all(|id| *id == uid)))
    }

    /// Ask PID 1 for `user@<uid>.service`'s main PID: the system instance of
    /// `systemctl` (`--system`, over the system bus), with no inherited
    /// environment, so no user-set bus address or pager is consulted, and a
    /// bounded wait.
    pub(super) fn query_system_user_manager_main_pid(uid: u32) -> io::Result<Option<i32>> {
        use std::process::{Command, Stdio};
        let mut child = Command::new(SYSTEMCTL)
            .args([
                "--system",
                "--no-pager",
                "show",
                "--property=MainPID",
                "--value",
            ])
            .arg(format!("user@{uid}.service"))
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + MAIN_PID_LOOKUP_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(MAIN_PID_LOOKUP_POLL),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the system manager did not report MainPID in time",
                    ));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
        };
        let mut output = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout
                .take(MAIN_PID_MAX_BYTES + 1)
                .read_to_end(&mut output)?;
        }
        if !status.success() {
            return Err(io::Error::other(format!(
                "systemctl show MainPID failed: {status}"
            )));
        }
        if output.len() as u64 > MAIN_PID_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MainPID answer is too long",
            ));
        }
        parse_main_pid(&output)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stat_parser_reads_the_hub_records() {
            // The hub's sd-pam 1503 and manager 1501 (#4478), trimmed to the
            // fields this rule reads.
            let mut fields = vec!["0".to_string(); 20];
            fields[0] = "S".into();
            fields[1] = "1501".into();
            fields[6] = "4194624".into();
            fields[19] = "2531".into();
            let sd_pam = format!("1503 ((sd-pam)) {}\n", fields.join(" "));
            assert_eq!(
                parse_stat(sd_pam.as_bytes()),
                Some(ProcStat {
                    comm: "(sd-pam)".into(),
                    state: b'S',
                    parent_pid: 1501,
                    flags: 4_194_624,
                    start_time: 2531,
                })
            );
            assert_ne!(4_194_624 & PF_FORKNOEXEC, 0);
            assert_eq!(4_194_560 & PF_FORKNOEXEC, 0, "the manager has executed");
            fields[6] = "flags".into();
            let malformed = format!("1503 ((sd-pam)) {}\n", fields.join(" "));
            assert_eq!(parse_stat(malformed.as_bytes()), None);
            assert_eq!(parse_stat(b"1503 ((sd-pam)) S 1501\n"), None);
        }
    }
}

/// Fixture answers for the system manager, keyed by the fixture proc root, so
/// a test on any thread (some scans run on helper threads) sees its own.
#[cfg(any(test, feature = "test-seam"))]
mod test_seam {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    type Answer = Result<i32, io::ErrorKind>;
    static ANSWERS: Mutex<Vec<(PathBuf, u32, Answer)>> = Mutex::new(Vec::new());

    pub(super) fn set(proc_root: &Path, uid: u32, answer: Answer) {
        let mut answers = ANSWERS.lock().unwrap_or_else(|poison| poison.into_inner());
        answers.retain(|(root, id, _)| !(root == proc_root && *id == uid));
        answers.push((proc_root.to_path_buf(), uid, answer));
    }

    pub(super) fn answer(proc_root: &Path, uid: u32) -> Option<io::Result<Option<i32>>> {
        let answers = ANSWERS.lock().unwrap_or_else(|poison| poison.into_inner());
        answers
            .iter()
            .find(|(root, id, _)| root == proc_root && *id == uid)
            .map(|(_, _, answer)| match answer {
                Ok(pid) => Ok((*pid > 1).then_some(*pid)),
                Err(kind) => Err(io::Error::new(
                    *kind,
                    "fixture system manager lookup failure",
                )),
            })
    }
}

/// Test seam: what the system manager reports as `user@<uid>.service`'s
/// `MainPID` for the fixture `proc_root` (0 for none).
#[cfg(any(test, feature = "test-seam"))]
pub fn set_system_user_manager_main_pid_for_tests(proc_root: &Path, uid: u32, main_pid: i32) {
    test_seam::set(proc_root, uid, Ok(main_pid));
}

/// Test seam: the system manager lookup for the fixture `proc_root` fails.
#[cfg(any(test, feature = "test-seam"))]
pub fn fail_system_user_manager_main_pid_for_tests(proc_root: &Path, uid: u32) {
    test_seam::set(proc_root, uid, Err(io::ErrorKind::TimedOut));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_pid_answer_parses_only_a_real_process_id() {
        assert_eq!(parse_main_pid(b"1501\n").unwrap(), Some(1501));
        assert_eq!(parse_main_pid(b"0\n").unwrap(), None, "no main process");
        assert_eq!(
            parse_main_pid(b"1\n").unwrap(),
            None,
            "PID 1 is no user manager"
        );
        for malformed in [
            &b""[..],
            b"\n",
            b"-1\n",
            b"1501 1502\n",
            b"pid\n",
            b"\xff\n",
        ] {
            assert!(parse_main_pid(malformed).is_err(), "{malformed:?}");
        }
    }

    #[test]
    fn a_fixture_proc_root_has_no_system_manager_answer_without_the_seam() {
        let root = tempfile::tempdir().expect("fixture proc root");
        assert!(system_user_manager_main_pid(root.path(), 1000).is_err());
        set_system_user_manager_main_pid_for_tests(root.path(), 1000, 1501);
        assert_eq!(
            system_user_manager_main_pid(root.path(), 1000).unwrap(),
            Some(1501)
        );
        assert!(
            system_user_manager_main_pid(root.path(), 1001).is_err(),
            "keyed by uid"
        );
        fail_system_user_manager_main_pid_for_tests(root.path(), 1000);
        assert!(system_user_manager_main_pid(root.path(), 1000).is_err());
    }

    #[cfg(target_os = "linux")]
    mod linux_fixtures {
        use super::super::*;
        use std::os::unix::fs::MetadataExt;
        use std::path::{Path, PathBuf};

        const MANAGER_FLAGS: u64 = 0x0040_0100;
        const SD_PAM_FLAGS: u64 = 0x0040_0140;

        struct Fixture {
            _temp: tempfile::TempDir,
            root: PathBuf,
            uid: u32,
        }

        impl Fixture {
            fn new() -> Self {
                let temp = tempfile::tempdir().expect("fixture proc root");
                let root = temp.path().to_path_buf();
                let uid = std::fs::metadata(&root).expect("fixture uid").uid();
                Self {
                    _temp: temp,
                    root,
                    uid,
                }
            }

            fn process(&self, pid: i32, comm: &str, parent: i32, flags: u64, start: u64) {
                self.process_with_uid(pid, comm, parent, flags, start, self.uid);
            }

            fn process_with_uid(
                &self,
                pid: i32,
                comm: &str,
                parent: i32,
                flags: u64,
                start: u64,
                uid: u32,
            ) {
                let dir = self.root.join(pid.to_string());
                std::fs::create_dir_all(&dir).unwrap();
                let mut fields = vec!["0".to_string(); 20];
                fields[0] = "S".into();
                fields[1] = parent.to_string();
                fields[2] = pid.to_string();
                fields[3] = pid.to_string();
                fields[6] = flags.to_string();
                fields[19] = start.to_string();
                std::fs::write(
                    dir.join("stat"),
                    format!("{pid} ({comm}) {}\n", fields.join(" ")),
                )
                .unwrap();
                std::fs::write(
                    dir.join("status"),
                    format!("Name:\t{comm}\nPPid:\t{parent}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
                )
                .unwrap();
            }

            fn classify(&self, pid: i32) -> Option<UserManagerProcess> {
                classify_user_manager_process(&self.root, pid, self.uid).unwrap()
            }

            fn main_pid(&self, pid: i32) {
                set_system_user_manager_main_pid_for_tests(&self.root, self.uid, pid);
            }

            fn root(&self) -> &Path {
                &self.root
            }
        }

        /// The hub today: PID 1 reports user@1000.service's MainPID 1501, the
        /// `systemd --user`; its sd-pam 1503 has PPid 1501 and never executed.
        fn hub() -> Fixture {
            let fixture = Fixture::new();
            fixture.process(1501, "systemd", 1, MANAGER_FLAGS, 2530);
            fixture.process(1503, "(sd-pam)", 1501, SD_PAM_FLAGS, 2531);
            fixture.main_pid(1501);
            fixture
        }

        #[test]
        fn the_genuine_hub_lineage_is_trusted_4491() {
            let fixture = hub();
            assert_eq!(fixture.classify(1501), Some(UserManagerProcess::Manager));
            assert_eq!(fixture.classify(1503), Some(UserManagerProcess::SdPam));
        }

        /// #4491: a same-UID executable M led its own session, renamed itself
        /// `systemd`, was adopted by PID 1 and forked H without exec; H renamed
        /// itself `(sd-pam)`. Every kernel fact the old rule read matches, but
        /// PID 1 still reports 1501, so neither is trusted.
        #[test]
        fn a_fake_manager_and_its_never_executed_child_are_not_trusted_4491() {
            let fixture = hub();
            fixture.process(2308, "systemd", 1, MANAGER_FLAGS, 9000);
            fixture.process(2309, "(sd-pam)", 2308, SD_PAM_FLAGS, 9001);
            assert_eq!(fixture.classify(2308), None, "fake manager");
            assert_eq!(fixture.classify(2309), None, "fake sd-pam");
            // The genuine pair is unaffected.
            assert_eq!(fixture.classify(1503), Some(UserManagerProcess::SdPam));
        }

        #[test]
        fn a_child_of_the_real_manager_is_sd_pam_only_if_it_never_executed() {
            let fixture = hub();
            // pipewire 1515, a service the manager started, renamed.
            fixture.process(1515, "(sd-pam)", 1501, 0x0040_0000, 2539);
            assert_eq!(fixture.classify(1515), None, "an executed service");
            // An exact name only.
            fixture.process(1503, "sd-pam", 1501, SD_PAM_FLAGS, 2531);
            assert_eq!(fixture.classify(1503), None, "not the exact comm");
            // A foreign uid is no sd-pam of this manager.
            fixture.process_with_uid(
                1503,
                "(sd-pam)",
                1501,
                SD_PAM_FLAGS,
                2531,
                fixture.uid.wrapping_add(1),
            );
            assert_eq!(fixture.classify(1503), None, "foreign uid");
            // A manager whose uid is not this one admits no sd-pam.
            fixture.process(1503, "(sd-pam)", 1501, SD_PAM_FLAGS, 2531);
            fixture.process_with_uid(
                1501,
                "systemd",
                1,
                MANAGER_FLAGS,
                2530,
                fixture.uid.wrapping_add(1),
            );
            assert_eq!(fixture.classify(1501), None, "foreign manager");
            assert_eq!(fixture.classify(1503), None, "child of a foreign manager");
        }

        #[test]
        fn no_main_pid_or_a_failed_lookup_trusts_nothing_4491() {
            let fixture = hub();
            fixture.main_pid(0);
            assert_eq!(fixture.classify(1501), None, "MainPID 0");
            assert_eq!(fixture.classify(1503), None, "MainPID 0");
            fail_system_user_manager_main_pid_for_tests(fixture.root(), fixture.uid);
            assert_eq!(fixture.classify(1501), None, "lookup error");
            assert_eq!(fixture.classify(1503), None, "lookup error");
            // A fixture root nothing answers for is untrusted too.
            let unanswered = Fixture::new();
            unanswered.process(1501, "systemd", 1, MANAGER_FLAGS, 2530);
            assert_eq!(unanswered.classify(1501), None);
        }

        #[test]
        fn a_dead_gone_or_malformed_process_is_not_trusted() {
            let fixture = hub();
            assert_eq!(fixture.classify(4242), None, "no such process");
            std::fs::write(fixture.root().join("1503/status"), "Name:\t(sd-pam)\n").unwrap();
            assert_eq!(fixture.classify(1503), None, "no Uid line");
            fixture.process(1503, "(sd-pam)", 1501, SD_PAM_FLAGS, 2531);
            std::fs::write(fixture.root().join("1503/stat"), "1503 ((sd-pam)) S 1501\n").unwrap();
            assert_eq!(fixture.classify(1503), None, "truncated stat");
            fixture.process(1503, "(sd-pam)", 1501, SD_PAM_FLAGS, 2531);
            let stat = std::fs::read_to_string(fixture.root().join("1501/stat")).unwrap();
            std::fs::write(
                fixture.root().join("1501/stat"),
                stat.replacen(") S ", ") Z ", 1),
            )
            .unwrap();
            assert_eq!(fixture.classify(1501), None, "zombie manager");
            assert_eq!(fixture.classify(1503), None, "child of a zombie");
        }

        /// The live host, read-only: when PID 1 answers, its MainPID is the
        /// trusted manager. Hosts without a system manager answer skip, and
        /// so does a private PID namespace (the scoped test's `unshare
        /// --pid`), where the lookup is refused rather than misread.
        #[test]
        fn the_live_system_managers_main_pid_is_the_trusted_manager() {
            let proc_root = Path::new("/proc");
            let uid = std::fs::metadata(proc_root.join("self"))
                .expect("live self identity")
                .uid();
            let main_pid = match system_user_manager_main_pid(proc_root, uid) {
                Ok(Some(main_pid)) => main_pid,
                other => {
                    eprintln!("unsupported live host: no user manager MainPID ({other:?})");
                    return;
                }
            };
            assert_eq!(
                classify_user_manager_process(proc_root, main_pid, uid).unwrap(),
                Some(UserManagerProcess::Manager),
                "PID 1 reports MainPID {main_pid}"
            );
        }
    }
}
