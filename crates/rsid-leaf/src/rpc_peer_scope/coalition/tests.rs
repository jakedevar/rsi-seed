use super::*;
use crate::rpc_peer_scope::{REASON_WORKER_SCOPE_DENIED, TOKENLESS_WORKER_READS};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

const DAEMON: i32 = 500;
const UID: u32 = 501;
const DAEMON_COALITION: u64 = 1272;
const TERMINAL_COALITION: u64 = 2231;
const JOB_COALITION: u64 = 23882;
const SSH_COALITION: u64 = 23575;
const JOB_ID: &str = "9f0b6c1e-3c43-4f43-9a55-0e1d7c4f2a10";
const OTHER_JOB_ID: &str = "5b8e2f4a-7d61-4c0e-8f3a-2a9c6d1e0b77";

#[derive(Clone)]
struct Proc {
    coalition: Option<u64>,
    version: i32,
    parent: i32,
    uid: u32,
    unique_id: u64,
    spawner: u64,
    stopped: bool,
    dir: Option<&'static str>,
    argv: Option<Vec<String>>,
    kernel: Option<u64>,
    zombie: bool,
    readable: bool,
    env: Vec<String>,
    exits_after_reads: Option<usize>,
}

fn proc(coalition: u64, parent: i32, unique_id: u64) -> Proc {
    Proc {
        coalition: Some(coalition),
        version: 7,
        parent,
        uid: UID,
        unique_id,
        spawner: if parent == LAUNCHD {
            LAUNCHD_UNIQUE_ID
        } else {
            u64::try_from(parent).unwrap()
        },
        stopped: false,
        dir: Some("/usr/bin"),
        argv: Some(vec!["/bin/zsh".into()]),
        kernel: Some(coalition),
        zombie: false,
        readable: true,
        env: Vec::new(),
        exits_after_reads: None,
    }
}

fn orphan(coalition: u64, spawner: u64, unique_id: u64) -> Proc {
    Proc {
        spawner,
        ..proc(coalition, LAUNCHD, unique_id)
    }
}

fn job_target() -> String {
    format!("gui/501/seed-job-{JOB_ID}")
}

fn job_unit() -> PeerClass {
    PeerClass::JobUnit(Some(Uuid::parse_str(JOB_ID).unwrap()))
}

fn suspended_wrapper(coalition: u64, unique_id: u64, target: &str) -> Proc {
    Proc {
        stopped: true,
        argv: Some(wrapper_argv(target)),
        ..proc(coalition, LAUNCHD, unique_id)
    }
}

fn wrapper_argv(label: &str) -> Vec<String> {
    [
        "/bin/sh",
        "-c",
        "target=$1; timeout=$2; shift 2",
        LAUNCHD_JOB_ARG0,
        label,
        "3600",
    ]
    .map(String::from)
    .to_vec()
}

struct Fake {
    procs: HashMap<i32, Proc>,
    coalition_names: HashMap<u64, String>,
    listable: bool,
    listed_only: Option<Vec<i32>>,
    scans: Cell<usize>,
    counted: bool,
    churning: bool,
    ticks: Cell<u64>,
    reads: RefCell<HashMap<i32, usize>>,
    counts: RefCell<HashMap<u64, VecDeque<Tasks>>>,
}

impl Fake {
    fn host() -> Self {
        let mut procs = HashMap::new();
        let mut socket_hold = proc(DAEMON_COALITION, LAUNCHD, 100);
        socket_hold.dir = Some("/Users/op/.rsi/install");
        procs.insert(100, socket_hold);
        procs.insert(101, proc(DAEMON_COALITION, 100, 101));
        procs.insert(DAEMON, proc(DAEMON_COALITION, 101, 500));
        procs.insert(600, proc(DAEMON_COALITION, DAEMON, 600));
        procs.insert(601, proc(DAEMON_COALITION, 600, 601));
        let mut terminal = proc(TERMINAL_COALITION, LAUNCHD, 200);
        terminal.dir = Some("/Applications/Ghostty.app/Contents/MacOS");
        terminal.argv = Some(vec![
            "/Applications/Ghostty.app/Contents/MacOS/ghostty".into(),
        ]);
        procs.insert(200, terminal);
        procs.insert(201, proc(TERMINAL_COALITION, 200, 201));
        procs.insert(202, proc(TERMINAL_COALITION, 201, 202));
        let mut wrapper = proc(JOB_COALITION, LAUNCHD, 700);
        wrapper.argv = Some(wrapper_argv(&format!("gui/501/seed-job-{JOB_ID}")));
        procs.insert(700, wrapper);
        procs.insert(701, proc(JOB_COALITION, 700, 701));
        let mut sshd = proc(SSH_COALITION, LAUNCHD, 300);
        sshd.uid = 0;
        sshd.argv = None;
        procs.insert(300, sshd);
        procs.insert(301, proc(SSH_COALITION, 300, 301));
        Self {
            procs,
            coalition_names: HashMap::from([(TERMINAL_COALITION, "com.mitchellh.ghostty".into())]),
            listable: true,
            listed_only: None,
            scans: Cell::new(0),
            counted: true,
            churning: false,
            ticks: Cell::new(0),
            reads: RefCell::default(),
            counts: RefCell::default(),
        }
    }

    fn with(mut self, pid: i32, proc: Proc) -> Self {
        self.procs.insert(pid, proc);
        self
    }

    fn counting(self, coalition: u64, counts: &[(u64, u64)]) -> Self {
        self.counts.borrow_mut().insert(
            coalition,
            counts
                .iter()
                .map(|&(started, exited)| Tasks::Counted { started, exited })
                .collect(),
        );
        self
    }

    fn read_count(&self, pid: i32) -> usize {
        self.reads.borrow().get(&pid).copied().unwrap_or(0)
    }

    fn exited_by_reads(&self, pid: i32, proc: &Proc) -> bool {
        proc.exits_after_reads
            .is_some_and(|reads| self.read_count(pid) >= reads)
    }

    fn own(&self) -> DaemonCoalition {
        DaemonCoalition::read(self, DAEMON, Some(Path::new("/Users/op/.rsi/install"))).unwrap()
    }

    fn peer(&self, pid: i32) -> Option<Incarnation> {
        Some(Incarnation {
            pid,
            version: self.procs.get(&pid)?.version,
        })
    }

    fn classify(&self, pid: i32) -> PeerClass {
        classify(
            self.peer(pid),
            Some(&self.own()),
            self,
            &mut JobCoalitions::default(),
        )
    }
}

impl CoalitionView for Fake {
    fn coalition(&self, pid: i32) -> Option<u64> {
        self.procs.get(&pid)?.coalition
    }
    fn coalition_name(&self, coalition: u64) -> Option<String> {
        self.coalition_names.get(&coalition).cloned()
    }
    fn version(&self, pid: i32) -> Option<i32> {
        Some(self.procs.get(&pid)?.version)
    }
    fn member(&self, pid: i32) -> Option<Member> {
        let proc = self.procs.get(&pid).filter(|proc| proc.readable)?;
        Some(Member {
            parent: proc.parent,
            uid: proc.uid,
            unique_id: proc.unique_id,
            spawner_unique_id: proc.spawner,
            stopped: proc.stopped,
        })
    }
    fn exe_dir(&self, pid: i32) -> Option<PathBuf> {
        self.procs.get(&pid)?.dir.map(PathBuf::from)
    }
    fn procargs(&self, pid: i32) -> Option<Procargs> {
        let proc = self.procs.get(&pid)?;
        let exited = self.exited_by_reads(pid, proc);
        *self.reads.borrow_mut().entry(pid).or_default() += 1;
        if exited {
            return None;
        }
        proc.argv.clone().map(|argv| Procargs {
            argv,
            environment: proc.env.clone(),
        })
    }
    fn pids(&self) -> Option<Vec<i32>> {
        self.scans.set(self.scans.get() + 1);
        if let Some(listed) = &self.listed_only {
            return Some(listed.clone());
        }
        self.listable.then(|| self.procs.keys().copied().collect())
    }
    fn exited(&self, pid: i32) -> bool {
        self.procs
            .get(&pid)
            .is_none_or(|proc| proc.zombie || self.exited_by_reads(pid, proc))
    }
    fn tasks(&self, coalition: u64) -> Option<Tasks> {
        let scripted = self
            .counts
            .borrow_mut()
            .get_mut(&coalition)
            .and_then(VecDeque::pop_front);
        if scripted.is_some() {
            return scripted;
        }
        let live = self
            .procs
            .values()
            .filter(|proc| !proc.zombie && proc.kernel == Some(coalition))
            .count();
        let tick = self.ticks.get();
        if self.churning {
            self.ticks.set(tick + 1);
        }
        self.counted.then(|| Tasks::Counted {
            started: tick + 1 + u64::try_from(live).unwrap(),
            exited: tick + 1,
        })
    }
}

fn scope(class: PeerClass) -> PeerScope {
    match class {
        PeerClass::Scope(scope) => scope,
        PeerClass::JobUnit(_) => PeerScope::Job,
    }
}

fn line(method: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{}}}}"#)
}

fn refusal_code(scope: PeerScope, method: &str) -> Option<String> {
    let response = scope.screen(&line(method)).err()?;
    Some(response.error?.data?["code"].as_str()?.to_owned())
}

fn assert_tokenless_worker_surface(scope: PeerScope) {
    for method in ["GetCanvas", "UpdateDaemonConfig"] {
        assert_eq!(
            refusal_code(scope, method).as_deref(),
            Some(REASON_WORKER_SCOPE_DENIED),
            "{method} must be refused tokenless"
        );
    }
    for method in TOKENLESS_WORKER_READS {
        assert!(scope.screen(&line(method)).is_ok(), "{method} stays open");
    }
}

#[test]
fn a_provider_descendant_in_the_daemons_coalition_is_a_tokenless_worker() {
    let host = Fake::host();
    assert_eq!(host.classify(601), PeerClass::Scope(PeerScope::Worker));
    assert_tokenless_worker_surface(scope(host.classify(601)));
}

#[test]
fn a_setsid_double_forked_orphan_in_the_daemons_coalition_stays_a_worker() {
    let host = Fake::host().with(602, orphan(DAEMON_COALITION, 601, 602));
    assert_eq!(host.classify(602), PeerClass::Scope(PeerScope::Worker));
}

#[test]
fn an_operator_shell_in_a_terminal_coalition_keeps_the_full_surface() {
    let host = Fake::host();
    assert_eq!(
        host.classify(202),
        PeerClass::Scope(PeerScope::Unrestricted)
    );
    let operator = scope(host.classify(202));
    for method in ["GetCanvas", "UpdateDaemonConfig", "GetHealthStatus"] {
        assert!(operator.screen(&line(method)).is_ok(), "{method}");
    }
}

#[test]
fn an_ssh_session_whose_founder_is_another_user_is_an_operator() {
    let host = Fake::host();
    assert_eq!(
        host.classify(301),
        PeerClass::Scope(PeerScope::Unrestricted)
    );
}

#[test]
fn the_daemon_itself_keeps_the_full_surface() {
    let host = Fake::host();
    assert_eq!(
        host.classify(DAEMON),
        PeerClass::Scope(PeerScope::Unrestricted)
    );
}

#[test]
fn a_peer_in_a_job_service_coalition_is_that_jobs_unit_even_when_orphaned() {
    let job = Some(Uuid::parse_str(JOB_ID).unwrap());
    let host = Fake::host().with(702, orphan(JOB_COALITION, 701, 702));
    assert_eq!(host.classify(701), PeerClass::JobUnit(job));
    assert_eq!(host.classify(702), PeerClass::JobUnit(job));
}

#[test]
fn a_younger_orphan_forging_another_job_label_does_not_replace_the_founder() {
    let mut forged = proc(JOB_COALITION, LAUNCHD, 703);
    forged.argv = Some(wrapper_argv(&format!("gui/501/seed-job-{OTHER_JOB_ID}")));
    let host = Fake::host().with(703, forged);
    assert_eq!(
        host.classify(703),
        PeerClass::JobUnit(Some(Uuid::parse_str(JOB_ID).unwrap()))
    );
}

#[test]
fn a_job_wrapper_whose_label_is_not_a_uuid_is_a_job_unit_without_an_id() {
    let mut wrapper = proc(JOB_COALITION, LAUNCHD, 700);
    wrapper.argv = Some(wrapper_argv("gui/501/seed-job-not-a-uuid"));
    let host = Fake::host().with(700, wrapper);
    assert_eq!(host.classify(701), PeerClass::JobUnit(None));
}

#[test]
fn an_unreadable_founder_or_process_list_fails_closed_without_being_cached() {
    let mut wrapper = proc(JOB_COALITION, LAUNCHD, 700);
    wrapper.argv = None;
    let mut host = Fake::host().with(700, wrapper);
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    assert_eq!(
        classify(host.peer(701), Some(&own), &host, &mut jobs),
        PeerClass::JobUnit(None)
    );
    host.listable = false;
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        PeerClass::JobUnit(None)
    );
    let host = Fake::host();
    assert_eq!(
        classify(host.peer(701), Some(&own), &host, &mut jobs),
        PeerClass::JobUnit(Some(Uuid::parse_str(JOB_ID).unwrap()))
    );
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        PeerClass::Scope(PeerScope::Unrestricted)
    );
}

#[test]
fn a_coalition_is_scanned_once_and_its_job_kept() {
    let host = Fake::host();
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    let job = PeerClass::JobUnit(Some(Uuid::parse_str(JOB_ID).unwrap()));
    for _ in 0..3 {
        assert_eq!(
            classify(host.peer(202), Some(&own), &host, &mut jobs),
            PeerClass::Scope(PeerScope::Unrestricted)
        );
        assert_eq!(classify(host.peer(701), Some(&own), &host, &mut jobs), job);
    }
    assert_eq!(host.scans.get(), 2);
    let gone = Fake::host().with(700, proc(JOB_COALITION, 1, 700));
    assert_eq!(classify(gone.peer(701), Some(&own), &gone, &mut jobs), job);
}

#[test]
fn an_unreadable_or_recycled_peer_is_a_worker() {
    let mut host = Fake::host();
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    let worker = PeerClass::Scope(PeerScope::Worker);
    assert_eq!(classify(None, Some(&own), &host, &mut jobs), worker);
    let recycled = Incarnation {
        pid: 202,
        version: 8,
    };
    assert_eq!(
        classify(Some(recycled), Some(&own), &host, &mut jobs),
        worker
    );
    host.procs.get_mut(&202).unwrap().coalition = None;
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        worker
    );
    let gone = Incarnation {
        pid: 9999,
        version: 1,
    };
    assert_eq!(classify(Some(gone), Some(&own), &host, &mut jobs), worker);
}

#[test]
fn an_unreadable_daemon_coalition_restricts_every_peer() {
    let host = Fake::host();
    assert_eq!(
        classify(host.peer(202), None, &host, &mut JobCoalitions::default()),
        PeerClass::Scope(PeerScope::Worker)
    );
}

#[test]
fn a_daemon_outside_its_launchd_job_restricts_its_tree_and_keeps_the_token_checks() {
    let host = Fake::host()
        .with(DAEMON, proc(TERMINAL_COALITION, 202, 900))
        .with(600, proc(TERMINAL_COALITION, DAEMON, 901))
        .with(601, proc(TERMINAL_COALITION, 600, 902))
        .with(603, orphan(TERMINAL_COALITION, 902, 903))
        .with(604, proc(TERMINAL_COALITION, LAUNCHD, 904));
    let own = DaemonCoalition::read(&host, DAEMON, Some(Path::new("/Users/op/src/target/debug")))
        .unwrap();
    assert_eq!(
        own,
        DaemonCoalition {
            id: TERMINAL_COALITION,
            pid: DAEMON,
            uid: UID,
            owned: false
        }
    );
    let mut jobs = JobCoalitions::default();
    let mut class = |peer| classify(peer, Some(&own), &host, &mut jobs);
    let worker = PeerClass::Scope(PeerScope::Worker);
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    assert_eq!(class(host.peer(601)), worker);
    assert_eq!(class(host.peer(603)), worker);
    assert_eq!(class(host.peer(604)), worker);
    assert_eq!(class(None), worker);
    let recycled = Incarnation {
        pid: 202,
        version: 8,
    };
    assert_eq!(class(Some(recycled)), worker);
    assert_eq!(class(host.peer(701)), job_unit());
    assert_eq!(class(host.peer(202)), operator);
    assert_eq!(class(host.peer(DAEMON)), operator);
    assert_tokenless_worker_surface(scope(class(host.peer(601))));
}

#[test]
fn a_launched_job_stays_its_unit_after_its_wrapper_exits() {
    let host = Fake::host().with(700, suspended_wrapper(JOB_COALITION, 700, &job_target()));
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    assert_eq!(jobs.launched(&host, JOB_COALITION, &job_target()), Ok(()));
    let mut gone = Fake::host()
        .with(701, proc(JOB_COALITION, LAUNCHD, 701))
        .with(702, orphan(JOB_COALITION, 701, 702));
    gone.procs.remove(&700);
    for pid in [701, 702] {
        assert_eq!(
            classify(gone.peer(pid), Some(&own), &gone, &mut jobs),
            job_unit()
        );
    }
    assert_eq!(gone.scans.get(), 0);
    gone.procs.get_mut(&701).unwrap().spawner = 700;
    let mut unrecorded = JobCoalitions::default();
    for _ in 0..2 {
        assert_eq!(
            classify(gone.peer(702), Some(&own), &gone, &mut unrecorded),
            PeerClass::JobUnit(None)
        );
    }
    assert_eq!(gone.scans.get(), 2);
}

fn wrapper_token(version: i32) -> Incarnation {
    Incarnation { pid: 700, version }
}

#[test]
fn only_a_launchd_started_wrapper_naming_its_target_in_launchds_coalition_is_verified() {
    let target = job_target();
    let other = format!("gui/501/seed-job-{OTHER_JOB_ID}");
    let wrapper = suspended_wrapper(JOB_COALITION, 700, &target);
    let host = Fake::host().with(700, wrapper.clone());
    assert_eq!(
        verify_wrapper(&host, wrapper_token(7), &target, UID, JOB_COALITION),
        Ok(true)
    );
    let running = Proc {
        stopped: false,
        ..wrapper.clone()
    };
    assert_eq!(
        verify_wrapper(
            &Fake::host().with(700, running),
            wrapper_token(7),
            &target,
            UID,
            JOB_COALITION
        ),
        Ok(false)
    );
    let xpcproxy = Proc {
        stopped: false,
        argv: Some(vec!["xpcproxy".into(), target.clone()]),
        ..wrapper.clone()
    };
    let reparented = Proc {
        spawner: 650,
        ..wrapper.clone()
    };
    let another_user = Proc {
        uid: 502,
        ..wrapper.clone()
    };
    let execed_since_the_token = Proc {
        version: 8,
        ..wrapper.clone()
    };
    for (name, proc) in [
        ("xpcproxy still holds the pid", xpcproxy),
        ("reparented", reparented),
        ("another user", another_user),
        ("execed since the token", execed_since_the_token),
        (
            "another job's wrapper",
            suspended_wrapper(JOB_COALITION, 700, &other),
        ),
    ] {
        let host = Fake::host().with(700, proc);
        assert!(
            matches!(
                verify_wrapper(&host, wrapper_token(7), &target, UID, JOB_COALITION),
                Err(WrapperRefusal::Pending(_))
            ),
            "{name}"
        );
    }
    let gone = Incarnation {
        pid: 9999,
        version: 7,
    };
    assert!(verify_wrapper(&host, gone, &target, UID, JOB_COALITION).is_err());
    let mut jobs = JobCoalitions::default();
    assert!(
        jobs.launched(&host, JOB_COALITION, "gui/501/other")
            .is_err()
    );
    assert!(jobs.launched.is_empty());
}

#[test]
fn a_foreign_coalition_is_definitive_only_on_a_readable_execed_wrapper_1561() {
    let target = job_target();
    let execed = Proc {
        coalition: Some(JOB_COALITION + 1),
        ..suspended_wrapper(JOB_COALITION, 700, &target)
    };
    assert_eq!(
        verify_wrapper(
            &Fake::host().with(700, execed.clone()),
            wrapper_token(7),
            &target,
            UID,
            JOB_COALITION
        ),
        Err(WrapperRefusal::Foreign(format!(
            "job process 700 is in coalition {}, launchd names {JOB_COALITION}",
            JOB_COALITION + 1
        )))
    );
    let xpcproxy_as_root = Proc {
        uid: 0,
        stopped: false,
        argv: Some(vec!["xpcproxy".into(), target.clone()]),
        ..execed.clone()
    };
    let xpcproxy_after_setuid = Proc {
        argv: Some(vec!["xpcproxy".into(), target.clone()]),
        ..execed.clone()
    };
    let execed_as_root = Proc {
        uid: 0,
        ..execed.clone()
    };
    let unreadable_argv = Proc {
        argv: None,
        ..execed
    };
    for (name, proc) in [
        ("xpcproxy before exec runs as root", xpcproxy_as_root),
        ("xpcproxy after its setuid", xpcproxy_after_setuid),
        ("a wrong uid", execed_as_root),
        ("an unreadable argv", unreadable_argv),
    ] {
        assert!(
            matches!(
                verify_wrapper(
                    &Fake::host().with(700, proc),
                    wrapper_token(7),
                    &target,
                    UID,
                    JOB_COALITION
                ),
                Err(WrapperRefusal::Pending(_))
            ),
            "{name}"
        );
    }
}

const NEXT_COALITION: u64 = 23990;
const SYSTEM_COALITION: u64 = 31;

fn next_target() -> String {
    format!("gui/501/seed-job-{OTHER_JOB_ID}")
}

fn recorded_job() -> JobCoalitions {
    let host = Fake::host().with(700, suspended_wrapper(JOB_COALITION, 700, &job_target()));
    let mut jobs = JobCoalitions::default();
    jobs.launched(&host, JOB_COALITION, &job_target()).unwrap();
    jobs
}

fn after_the_wrapper_exits() -> Fake {
    let mut later = Fake::host().with(800, suspended_wrapper(NEXT_COALITION, 800, &next_target()));
    later.procs.remove(&700);
    later
}

fn root_zombie(unique_id: u64) -> Proc {
    Proc {
        uid: 0,
        coalition: None,
        kernel: None,
        zombie: true,
        readable: false,
        argv: None,
        ..proc(SYSTEM_COALITION, LAUNCHD, unique_id)
    }
}

fn coalition_denied(proc: Proc) -> Proc {
    Proc {
        coalition: None,
        ..proc
    }
}

#[test]
fn a_coalition_whose_last_listed_member_is_unreadable_is_not_pruned_1557() {
    let mut jobs = recorded_job();
    let mut later = after_the_wrapper_exits();
    later
        .procs
        .insert(701, coalition_denied(proc(JOB_COALITION, LAUNCHD, 701)));
    jobs.launched(&later, NEXT_COALITION, &next_target())
        .unwrap();
    assert!(jobs.launched.contains_key(&JOB_COALITION));
    later.procs.remove(&701);
    later.counted = false;
    jobs.launched(&later, NEXT_COALITION, &next_target())
        .unwrap();
    assert!(jobs.launched.contains_key(&JOB_COALITION));
    assert!(jobs.launched.contains_key(&NEXT_COALITION));
}

#[test]
fn a_job_record_is_pruned_only_with_kernel_proof_that_every_member_exited_1557() {
    let mut jobs = recorded_job();
    let mut later = after_the_wrapper_exits();
    later.listed_only = Some(
        later
            .procs
            .keys()
            .copied()
            .filter(|pid| *pid != 701)
            .collect(),
    );
    jobs.launched(&later, NEXT_COALITION, &next_target())
        .unwrap();
    assert!(
        jobs.launched.contains_key(&JOB_COALITION),
        "a member the process list missed keeps the record"
    );
    later.listed_only = None;
    later.procs.insert(
        701,
        Proc {
            zombie: true,
            kernel: None,
            coalition: None,
            readable: false,
            ..proc(JOB_COALITION, 700, 701)
        },
    );
    jobs.launched(&later, NEXT_COALITION, &next_target())
        .unwrap();
    assert!(!jobs.launched.contains_key(&JOB_COALITION));
    assert!(jobs.launched.contains_key(&NEXT_COALITION));
    assert_eq!(Tasks::Reaped.live(), Some(0));
    assert_eq!(
        Tasks::Counted {
            started: 3,
            exited: 4
        }
        .live(),
        None
    );
}

#[test]
fn an_operator_with_a_readable_launchd_founder_stays_unrestricted_beside_unreadable_root_processes_1557()
 {
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    let old_system = Proc {
        uid: 0,
        argv: None,
        ..coalition_denied(proc(SYSTEM_COALITION, LAUNCHD, 42))
    };
    let opaque = Proc {
        uid: 0,
        readable: false,
        ..coalition_denied(proc(SYSTEM_COALITION, LAUNCHD, 43))
    };
    let host = Fake::host()
        .with(40, root_zombie(40))
        .with(41, root_zombie(41))
        .with(42, old_system)
        .with(43, opaque);
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    for _ in 0..3 {
        assert_eq!(
            classify(host.peer(202), Some(&own), &host, &mut jobs),
            operator
        );
    }
    assert_eq!(jobs.scanned.get(&TERMINAL_COALITION), Some(&None));
    let mut held = JobCoalitions::default();
    held.hold_until(&next_target(), Instant::now() + Duration::from_secs(60));
    for _ in 0..2 {
        assert_eq!(
            classify(host.peer(202), Some(&own), &host, &mut held),
            operator,
            "a steady operator coalition is read whole during a hold"
        );
    }
    assert_eq!(held.scanned.get(&TERMINAL_COALITION), Some(&None));
    assert_eq!(host.classify(701), job_unit());
    let mut building = Fake::host()
        .with(40, root_zombie(40))
        .with(41, root_zombie(41))
        .with(
            900,
            Proc {
                uid: 0,
                ..coalition_denied(proc(SYSTEM_COALITION, LAUNCHD, 900))
            },
        );
    building.churning = true;
    assert_eq!(building.classify(202), operator);
    building.counted = false;
    assert_eq!(building.classify(202), operator);
}

#[test]
fn a_peer_whose_own_founder_or_member_read_fails_is_restricted_uncached_1557() {
    let restricted = PeerClass::JobUnit(None);
    let mut helper = proc(JOB_COALITION, LAUNCHD, 703);
    helper.argv = Some(vec!["/usr/libexec/helper".into()]);
    let mut wrapper = proc(JOB_COALITION, LAUNCHD, 700);
    wrapper.argv = Some(wrapper_argv(&job_target()));
    let mut hidden_wrapper = Fake::host()
        .with(700, coalition_denied(wrapper.clone()))
        .with(703, helper)
        .with(704, proc(JOB_COALITION, 700, 704));
    hidden_wrapper.procs.remove(&701);
    for churning in [false, true] {
        hidden_wrapper.churning = churning;
        let own = hidden_wrapper.own();
        let mut jobs = JobCoalitions::default();
        for pid in [703, 704] {
            assert_eq!(
                classify(
                    hidden_wrapper.peer(pid),
                    Some(&own),
                    &hidden_wrapper,
                    &mut jobs
                ),
                restricted,
                "peer {pid}, churning {churning}"
            );
        }
        assert!(jobs.scanned.is_empty());
    }
    let opaque_wrapper = Fake::host().with(
        700,
        Proc {
            readable: false,
            ..wrapper
        },
    );
    let mut opaque_member = Fake::host();
    opaque_member.procs.get_mut(&201).unwrap().readable = false;
    for (host, pid) in [(&opaque_wrapper, 701), (&opaque_member, 202)] {
        let own = host.own();
        let mut jobs = JobCoalitions::default();
        assert_eq!(
            classify(host.peer(pid), Some(&own), host, &mut jobs),
            restricted
        );
        assert!(jobs.scanned.is_empty());
    }
    let mut exited_member = Fake::host();
    exited_member.procs.get_mut(&201).unwrap().readable = false;
    exited_member.procs.get_mut(&201).unwrap().zombie = true;
    assert_eq!(
        exited_member.classify(202),
        PeerClass::Scope(PeerScope::Unrestricted)
    );
}

fn listing(table: &[i32], buffer: &mut [i32]) -> libc::c_int {
    let found = table.len().min(buffer.len());
    buffer[..found].copy_from_slice(&table[..found]);
    libc::c_int::try_from(found).unwrap()
}

#[test]
fn a_process_list_that_fits_and_names_launchd_is_complete_under_churn_1557() {
    let mut table: Vec<i32> = (0..300).collect();
    let mut reads = 0;
    let list = complete_list(10, |buffer| {
        reads += 1;
        table.push(5000 + reads);
        listing(&table, buffer)
    })
    .unwrap();
    assert_eq!(reads, 2, "only the full first buffer is read again");
    assert_eq!(list.len(), 302);
    assert!(list.contains(&LAUNCHD) && list.contains(&5002));
    let mut shrinking: Vec<i32> = (0..900).collect();
    let list = complete_list(890, |buffer| {
        shrinking.truncate(shrinking.len() - 50);
        listing(&shrinking, buffer)
    })
    .unwrap();
    assert_eq!(list.len(), 850);
    let without_launchd: Vec<i32> = (2..40).collect();
    assert_eq!(
        complete_list(40, |buffer| listing(&without_launchd, buffer)),
        None
    );
    assert_eq!(complete_list(0, |_| 0), None);
    assert_eq!(complete_list(10, |_| -1), None);
    let mut attempts = 0;
    assert_eq!(
        complete_list(10, |buffer| {
            attempts += 1;
            buffer.fill(1);
            libc::c_int::try_from(buffer.len()).unwrap()
        }),
        None
    );
    assert_eq!(attempts, PID_LIST_ATTEMPTS);
}

#[test]
fn an_empty_or_short_process_list_fails_closed_without_being_cached() {
    let mut host = Fake::host();
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    for listed in [vec![], vec![200, 201]] {
        host.listed_only = Some(listed);
        assert_eq!(
            classify(host.peer(202), Some(&own), &host, &mut jobs),
            PeerClass::JobUnit(None)
        );
    }
    host.listed_only = None;
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        PeerClass::Scope(PeerScope::Unrestricted)
    );
    assert_eq!(host.scans.get(), 3);
}

#[test]
fn a_coalition_whose_oldest_member_launchd_did_not_start_is_restricted_uncached() {
    let host = Fake::host()
        .with(200, orphan(TERMINAL_COALITION, 150, 200))
        .with(700, orphan(JOB_COALITION, 650, 700));
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    for pid in [202, 701] {
        assert_eq!(
            classify(host.peer(pid), Some(&own), &host, &mut jobs),
            PeerClass::JobUnit(None)
        );
    }
    assert!(jobs.scanned.is_empty());
}

#[test]
fn ownership_needs_the_coalition_top_beside_the_daemon_binary() {
    let host = Fake::host();
    let install = Path::new("/Users/op/.rsi/install");
    assert!(host.own().owned);
    let test_binary = Path::new("/Users/op/sandbox/target/debug/deps");
    assert!(!owns_coalition(
        &host,
        DAEMON,
        DAEMON_COALITION,
        Some(test_binary)
    ));
    assert!(owns_coalition(&host, DAEMON, DAEMON_COALITION, None));
    let broken = Fake::host().with(101, {
        let mut supervisor = proc(DAEMON_COALITION, 100, 101);
        supervisor.coalition = None;
        supervisor
    });
    assert!(owns_coalition(
        &broken,
        DAEMON,
        DAEMON_COALITION,
        Some(test_binary)
    ));
    let mut hidden = Fake::host();
    hidden.procs.get_mut(&100).unwrap().dir = None;
    assert!(owns_coalition(
        &hidden,
        DAEMON,
        DAEMON_COALITION,
        Some(install)
    ));
}

#[test]
fn the_job_label_is_read_from_the_wrapper_argv_before_and_after_exec() {
    let label = format!("gui/501/seed-job-{JOB_ID}");
    let job = Some(Some(Uuid::parse_str(JOB_ID).unwrap()));
    assert_eq!(launchd_job_of_argv(&wrapper_argv(&label)), job);
    let mut env = ["/usr/bin/env", "-u", "SEED_SESSION_TOKEN"]
        .map(String::from)
        .to_vec();
    env.extend(wrapper_argv(&label));
    assert_eq!(launchd_job_of_argv(&env), job);
    assert_eq!(launchd_job_of_argv(&["/bin/zsh".to_owned()]), None);
}

#[test]
fn procargs_parse_skips_the_exec_path_and_its_padding() {
    let mut raw = 2_i32.to_ne_bytes().to_vec();
    raw.extend(b"/bin/sh\0\0\0\0/bin/sh\0-c\0SHELL=/bin/zsh\0");
    assert_eq!(
        parse_procargs(&raw),
        Some(Procargs {
            argv: vec!["/bin/sh".to_owned(), "-c".to_owned()],
            environment: vec!["SHELL=/bin/zsh".to_owned()],
        })
    );
    assert_eq!(parse_procargs(&3_i32.to_ne_bytes()), None);
    let mut short = 4_i32.to_ne_bytes().to_vec();
    short.extend(b"/bin/sh\0\0/bin/sh\0-c\0");
    assert_eq!(parse_procargs(&short), None);
}

fn live_own() -> DaemonCoalition {
    let pid = i32::try_from(std::process::id()).unwrap();
    DaemonCoalition {
        id: LiveView.coalition(pid).expect("own coalition"),
        pid,
        uid: LiveView.member(pid).expect("own member").uid,
        owned: true,
    }
}

#[test]
fn the_audit_token_names_the_connecting_incarnation() {
    use std::os::fd::AsFd;
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    let pid = i32::try_from(std::process::id()).unwrap();
    let incarnation = Incarnation {
        pid,
        version: LiveView.version(pid).unwrap(),
    };
    assert_eq!(peer_incarnation(ours.as_fd()), Some(incarnation));
    assert_eq!(peer_holder(ours.as_fd()), Some(incarnation));
    drop(theirs);
}

struct Holder(std::process::Child);

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const HOLDER_FILLERS: usize = 300;
const HOLDER_FIRST_HELD_FD: libc::c_int = 1024;
const HOLDER_FD_LIMIT: libc::rlim_t = 2048;

fn ends(pid: i32, socket: &impl std::os::fd::AsRawFd) -> (u64, u64) {
    let info = SocketFdInfo::read(pid, socket.as_raw_fd()).expect("a unix socket's info");
    (
        info.socket().expect("its own end"),
        info.connected_to().expect("its peer end"),
    )
}

fn spawn_holder(held: Vec<std::os::fd::RawFd>) -> Holder {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new("/bin/sleep");
    command.arg("30").stdin(std::process::Stdio::null());
    // SAFETY: getrlimit, setrlimit and fcntl are async-signal-safe and change only the forked child.
    unsafe {
        command.pre_exec(move || {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if limit.rlim_cur < HOLDER_FD_LIMIT {
                limit.rlim_cur = HOLDER_FD_LIMIT.min(limit.rlim_max);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            for _ in 0..HOLDER_FILLERS {
                if libc::fcntl(0, libc::F_DUPFD, 3) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            for fd in &held {
                if libc::fcntl(*fd, libc::F_DUPFD, HOLDER_FIRST_HELD_FD) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Holder(command.spawn().unwrap())
}

#[test]
fn a_token_naming_a_process_that_no_longer_holds_the_peer_end_is_no_peer_1556() {
    use std::os::fd::{AsFd, AsRawFd};
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("peer.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let client = std::os::unix::net::UnixStream::connect(&path).unwrap();
    let (accepted, _) = listener.accept().unwrap();
    let sibling = std::os::unix::net::UnixStream::connect(&path).unwrap();
    let (sibling_accepted, _) = listener.accept().unwrap();
    let (left, right) = std::os::unix::net::UnixStream::pair().unwrap();
    let pid = i32::try_from(std::process::id()).unwrap();
    let ours = Incarnation {
        pid,
        version: LiveView.version(pid).unwrap(),
    };
    let (own_end, peer_end) = ends(pid, &accepted);
    let (sibling_own_end, sibling_peer_end) = ends(pid, &sibling_accepted);
    let (left_end, right_end) = ends(pid, &left);
    assert_eq!(peer_holder(accepted.as_fd()), Some(ours));
    assert!(holds_socket(pid, peer_end, own_end));
    let holder = spawn_holder(vec![
        client.as_raw_fd(),
        sibling.as_raw_fd(),
        left.as_raw_fd(),
        right.as_raw_fd(),
    ]);
    drop((client, sibling, left, right));
    let holder_pid = i32::try_from(holder.0.id()).unwrap();
    assert_eq!(peer_incarnation(accepted.as_fd()), Some(ours));
    assert!(holds_socket(holder_pid, peer_end, own_end));
    assert!(holds_socket(holder_pid, sibling_peer_end, sibling_own_end));
    assert!(holds_socket(holder_pid, left_end, right_end));
    assert!(!holds_socket(holder_pid, peer_end, sibling_own_end));
    assert!(!holds_socket(holder_pid, sibling_peer_end, own_end));
    assert!(!holds_socket(holder_pid, left_end, own_end));
    assert!(!holds_socket(pid, peer_end, own_end));
    assert_eq!(peer_holder(accepted.as_fd()), None);
    assert_eq!(peer_holder(sibling_accepted.as_fd()), None);
    let table = descriptors(holder_pid).expect("the holder's descriptor table");
    assert!(table.len() > FD_LIST_INITIAL, "{} descriptors", table.len());
    let at = table
        .iter()
        .position(|fd| {
            SocketFdInfo::read(holder_pid, fd.proc_fd)
                .is_some_and(|info| info.socket() == Some(peer_end))
        })
        .expect("the holder lists the peer end");
    assert!(at >= FD_LIST_INITIAL, "the peer end is entry {at}");
    assert_eq!(
        classify(
            peer_holder(accepted.as_fd()),
            Some(&live_own()),
            &LiveView,
            &mut JobCoalitions::default()
        ),
        PeerClass::Scope(PeerScope::Worker)
    );
}

#[test]
fn a_descriptor_table_is_read_with_a_growing_buffer_and_fails_closed_full_at_the_cap_1556() {
    let entry = libc::c_int::try_from(std::mem::size_of::<libc::proc_fdinfo>()).unwrap();
    let table = 3000;
    let mut sizes = Vec::new();
    let fds = listed_fds(|buffer| {
        sizes.push(buffer.len());
        let listed = buffer.len().min(table);
        for (fd, slot) in buffer.iter_mut().take(listed).enumerate() {
            slot.proc_fd = i32::try_from(fd).unwrap();
        }
        libc::c_int::try_from(listed).unwrap() * entry
    })
    .unwrap();
    assert_eq!(sizes, [256, 1024, 4096]);
    assert_eq!(fds.len(), table);
    assert_eq!(fds.last().map(|fd| fd.proc_fd), Some(2999));
    let mut reads = Vec::new();
    let full = listed_fds(|buffer| {
        reads.push(buffer.len());
        libc::c_int::try_from(buffer.len()).unwrap() * entry
    });
    assert!(full.is_none());
    assert_eq!(reads.last(), Some(&MAX_LISTED_FDS));
    assert_eq!(reads.len(), 7);
    assert!(listed_fds(|_| -1).is_none());
    assert!(listed_fds(|_| 0).is_none());
}

#[test]
fn a_test_binary_does_not_own_its_coalition_and_lists_itself() {
    let pid = i32::try_from(std::process::id()).unwrap();
    let exe_dir = std::env::current_exe()
        .unwrap()
        .canonicalize()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let own = DaemonCoalition::read(&LiveView, pid, Some(&exe_dir)).unwrap();
    assert!(!own.owned, "{own:?}");
    assert!(LiveView.pids().unwrap().contains(&pid));
}

#[test]
fn the_kernel_proves_a_zombie_exited_and_counts_a_live_coalition_1557() {
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = i32::try_from(child.id()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !LiveView.exited(pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "child {pid} never became a zombie"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(LiveView.coalition(pid), None);
    child.wait().unwrap();
    let own = i32::try_from(std::process::id()).unwrap();
    assert!(!LiveView.exited(own));
    let coalition = LiveView.coalition(own).unwrap();
    assert!(
        LiveView
            .tasks(coalition)
            .and_then(Tasks::live)
            .is_some_and(|live| live >= 1)
    );
    assert_eq!(LiveView.tasks(u64::MAX), Some(Tasks::Reaped));
    let pids = LiveView.pids().unwrap();
    assert!(pids.contains(&LAUNCHD) && pids.contains(&own));
}

#[test]
fn the_test_process_coalition_is_not_restricted_by_unrelated_unreadable_processes_1557() {
    let pid = i32::try_from(std::process::id()).unwrap();
    let peer = Incarnation {
        pid,
        version: LiveView.version(pid).unwrap(),
    };
    let elsewhere = DaemonCoalition {
        id: u64::MAX,
        pid: LAUNCHD,
        uid: LiveView.member(pid).unwrap().uid,
        owned: true,
    };
    let class = classify(
        Some(peer),
        Some(&elsewhere),
        &LiveView,
        &mut JobCoalitions::default(),
    );
    eprintln!("1557 live coalition class: {class:?}");
    assert!(
        matches!(
            class,
            PeerClass::Scope(PeerScope::Unrestricted) | PeerClass::JobUnit(_)
        ),
        "{class:?}"
    );
    if class == PeerClass::JobUnit(None) {
        let coalition = LiveView.coalition(pid).unwrap();
        let (oldest_pid, oldest) = LiveView
            .pids()
            .unwrap()
            .into_iter()
            .filter(|pid| LiveView.coalition(*pid) == Some(coalition))
            .filter_map(|pid| LiveView.member(pid).map(|member| (pid, member)))
            .min_by_key(|(_, member)| member.unique_id)
            .unwrap();
        // #1638: a readable launchd job wrapper with a foreign label fails closed as JobUnit(None).
        assert!(
            !oldest.spawned_by_launchd()
                || LiveView
                    .procargs(oldest_pid)
                    .is_some_and(|procargs| launchd_job_of_argv(&procargs.argv) == Some(None)),
            "restricted although the oldest readable member {oldest:?} (pid {oldest_pid}) is launchd-started and not a foreign job wrapper"
        );
    }
}

#[test]
fn a_real_setsid_double_forked_child_without_a_token_is_a_worker() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("peer.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args(["-c", "( /bin/sleep 5 | /usr/bin/nc -U \"$0\" & ) ; exit 0"])
        .arg(&path)
        .stdin(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches only the forked child.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()?;
            Ok(())
        });
    }
    let status = command.status().unwrap();
    assert!(status.success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(std::time::Instant::now() < deadline, "nc never connected");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => panic!("accept: {error}"),
        }
    };
    use std::os::fd::AsFd;
    let peer = peer_incarnation(stream.as_fd()).expect("peer token");
    while LiveView.member(peer.pid).map(|member| member.parent) != Some(LAUNCHD) {
        assert!(
            std::time::Instant::now() < deadline,
            "peer never reparented"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let own = live_own();
    assert_eq!(LiveView.coalition(peer.pid), Some(own.id));
    let class = classify(
        Some(peer),
        Some(&own),
        &LiveView,
        &mut JobCoalitions::default(),
    );
    assert_eq!(class, PeerClass::Scope(PeerScope::Worker));
    assert_tokenless_worker_surface(scope(class));
    let unowned = DaemonCoalition {
        owned: false,
        ..own
    };
    assert_eq!(
        classify(
            Some(peer),
            Some(&unowned),
            &LiveView,
            &mut JobCoalitions::default()
        ),
        PeerClass::Scope(PeerScope::Worker)
    );
}

struct BootOut(String);

impl Drop for BootOut {
    fn drop(&mut self) {
        let _ = std::process::Command::new("/bin/launchctl")
            .args(["bootout", &self.0])
            .output();
    }
}

fn launchctl(args: &[&str]) -> std::process::Output {
    std::process::Command::new("/bin/launchctl")
        .args(args)
        .output()
        .unwrap()
}

#[tokio::test]
async fn a_real_job_service_is_recorded_while_suspended_and_its_socket_peer_is_its_unit() {
    let domain = format!("gui/{}", nix::unistd::getuid().as_raw());
    let reachable = std::process::Command::new("/bin/launchctl")
        .args(["print", &domain])
        .output()
        .is_ok_and(|output| output.status.success());
    if !reachable {
        eprintln!(
            "launchctl cannot reach {domain} here (no login session, or a sandboxed test job): skipped"
        );
        return;
    }
    let id = Uuid::new_v4();
    let target = format!("{domain}/{LAUNCHD_JOB_LABEL_PREFIX}{id}");
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("peer.sock");
    let ran = dir.path().join("ran");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let mut program = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        r#"touch "$3"; /bin/sleep 20 | /usr/bin/nc -U "$2""#.to_owned(),
        LAUNCHD_JOB_ARG0.to_owned(),
        target.clone(),
    ];
    program.extend([&socket, &ran].map(|path| path.display().to_string()));
    let arguments: String = program
        .iter()
        .map(|arg| format!("<string>{arg}</string>"))
        .collect();
    let plist = dir.path().join("job.plist");
    std::fs::write(
        &plist,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Label</key><string>{LAUNCHD_JOB_LABEL_PREFIX}{id}</string><key>ProgramArguments</key><array>{arguments}</array><key>RunAtLoad</key><false/></dict></plist>"#
        ),
    )
    .unwrap();
    let plist = plist.display().to_string();
    assert!(launchctl(&["bootstrap", &domain, &plist]).status.success());
    let _service = BootOut(target.clone());
    let started = launchctl(&["kickstart", "-s", "-p", &target]);
    assert!(started.status.success(), "{started:?}");
    let pid: i32 = String::from_utf8_lossy(&started.stdout)
        .trim()
        .parse()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(
        !ran.exists(),
        "the payload ran before its coalition was recorded"
    );
    let coalition = LiveView.coalition(pid).unwrap();
    let job = Incarnation {
        pid,
        version: LiveView.version(pid).unwrap(),
    };
    let uid = nix::unistd::geteuid().as_raw();
    assert_eq!(verify_job_wrapper(job, &target, uid, coalition), Ok(true));
    record_launched_job(coalition, &target).unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGCONT,
    )
    .unwrap();
    let pid_now = i32::try_from(std::process::id()).unwrap();
    assert_ne!(Some(coalition), LiveView.coalition(pid_now));
    let (stream, _) = tokio::time::timeout(std::time::Duration::from_secs(20), listener.accept())
        .await
        .expect("the resumed job never connected")
        .unwrap();
    assert!(ran.exists());
    let class = of_stream(&stream);
    assert_eq!(class, PeerClass::JobUnit(Some(id)));
    assert_tokenless_worker_surface(scope(class));
}

fn held_host() -> (Fake, String) {
    const ORPHANS: u64 = 24001;
    const FORKS: u64 = 24002;
    let other = format!("gui/501/seed-job-{OTHER_JOB_ID}");
    let marked = Proc {
        argv: Some(vec!["/usr/bin/cargo".into(), "test".into()]),
        env: vec![
            "HOME=/Users/op".into(),
            format!("{JOB_MARKER_ENV}=seed-job-{OTHER_JOB_ID}"),
        ],
        ..orphan(ORPHANS, LAUNCHD_UNIQUE_ID, 800)
    };
    let bootout = Proc {
        argv: Some(vec![
            "/bin/launchctl".into(),
            "bootout".into(),
            other.clone(),
        ]),
        ..orphan(FORKS, LAUNCHD_UNIQUE_ID, 900)
    };
    let fork = Proc {
        argv: Some(wrapper_argv(&other)),
        ..proc(FORKS, 900, 901)
    };
    let mut host = Fake::host()
        .with(800, marked)
        .with(801, proc(ORPHANS, 800, 801))
        .with(900, bootout)
        .with(901, fork)
        .with(902, proc(FORKS, 901, 902));
    host.coalition_names.insert(ORPHANS, "other.service".into());
    host.coalition_names.insert(FORKS, "other.forks".into());
    (host, other)
}

#[test]
fn a_held_recovery_restricts_only_coalitions_with_a_member_naming_the_held_job_1557() {
    let (host, other) = held_host();
    let own = host.own();
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    let held_job = PeerClass::JobUnit(None);
    let mut jobs = JobCoalitions::default();
    let class = |jobs: &mut JobCoalitions, pid| classify(host.peer(pid), Some(&own), &host, jobs);
    assert_eq!(class(&mut jobs, 202), operator);
    assert_eq!(class(&mut jobs, 801), operator);
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    for _ in 0..2 {
        assert_eq!(
            class(&mut jobs, 202),
            operator,
            "an operator coalition keeps its scope while another job's recovery is held"
        );
        assert_eq!(
            class(&mut jobs, 801),
            held_job,
            "a member marked by the held job ties its coalition to an unnamed job"
        );
        assert_eq!(
            class(&mut jobs, 902),
            held_job,
            "a member running the held job's wrapper ties its coalition to an unnamed job"
        );
    }
    assert_eq!(class(&mut jobs, 701), job_unit());
    assert_eq!(class(&mut jobs, DAEMON), operator);
    assert_eq!(jobs.held(), [other.clone()]);
    jobs.release(&other);
    assert_eq!(class(&mut jobs, 801), operator);
    let wrapper = Fake::host().with(700, suspended_wrapper(JOB_COALITION, 700, &job_target()));
    let mut recorded = JobCoalitions::default();
    recorded.hold_until(&job_target(), Instant::now() + Duration::from_secs(60));
    recorded
        .launched(&wrapper, JOB_COALITION, &job_target())
        .unwrap();
    assert!(
        recorded.held().is_empty(),
        "a verified record ends its hold"
    );
}

#[test]
fn a_member_marked_with_another_held_job_is_classified_as_an_unnamed_job_1557() {
    const FORGED: u64 = 24003;
    let (host, other) = held_host();
    let forger = Proc {
        argv: Some(vec!["/bin/sh".into()]),
        env: vec![
            "HOME=/Users/op".into(),
            format!("{JOB_MARKER_ENV}=seed-job-{JOB_ID}"),
        ],
        ..orphan(FORGED, LAUNCHD_UNIQUE_ID, 1000)
    };
    let mut host = host.with(1000, forger).with(1001, proc(FORGED, 1000, 1001));
    host.coalition_names.insert(FORGED, "other.service".into());
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    jobs.hold_until(&job_target(), Instant::now() + Duration::from_secs(60));
    assert_eq!(
        classify(host.peer(1001), Some(&own), &host, &mut jobs),
        PeerClass::JobUnit(None),
        "a held coalition is a job unit that names no job"
    );
}

#[test]
fn a_held_resource_coalition_restricts_descendants_with_only_argv_visible_1568() {
    let (mut host, target) = held_host();
    let coalition = host.coalition(801).unwrap();
    host.procs.get_mut(&800).unwrap().env.clear();
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    let class =
        |host: &Fake, jobs: &mut JobCoalitions| classify(host.peer(801), Some(&own), host, jobs);
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    assert_eq!(class(&host, &mut jobs), operator);
    jobs.hold_until(&target, Instant::now() + Duration::from_secs(60));
    let label = format!("seed-job-{OTHER_JOB_ID}");
    host.coalition_names.remove(&coalition);
    assert_eq!(class(&host, &mut jobs), PeerClass::JobUnit(None));
    assert!(jobs.scanned.is_empty());
    host.coalition_names
        .insert(TERMINAL_COALITION, format!("{label}-other"));
    host.coalition_names.insert(coalition, label);
    assert_eq!(class(&host, &mut jobs), PeerClass::JobUnit(None));
    assert!(jobs.scanned.is_empty());
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        operator
    );
    jobs.release(&target);
    assert_eq!(class(&host, &mut jobs), operator);
    assert_eq!(jobs.scanned.get(&coalition), Some(&None));
}

#[test]
fn a_held_recovery_scan_reuses_the_founder_process_snapshot_1557() {
    let (host, other) = held_host();
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    for (pid, job) in [(801, Some(None)), (902, Some(None)), (202, None)] {
        let coalition = host.coalition(pid).unwrap();
        let scans = host.scans.get();
        assert_eq!(jobs.of(coalition, UID, pid, &host), job, "peer {pid}");
        assert_eq!(
            host.scans.get(),
            scans + 1,
            "peer {pid}: the founder and the held-job check share one process list"
        );
    }
}

#[test]
fn a_recovery_hold_is_never_renewed_and_restricts_nothing_once_expired_1557() {
    let (host, other) = held_host();
    let own = host.own();
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    let now = Instant::now();
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(&other, now + Duration::from_secs(60));
    jobs.hold_until(&other, now + Duration::from_secs(3600));
    assert!(jobs.expire(now + Duration::from_secs(59)).is_empty());
    assert_eq!(jobs.expire(now + Duration::from_secs(60)), [other.clone()]);
    assert!(jobs.held().is_empty());
    assert_eq!(
        classify(host.peer(801), Some(&own), &host, &mut jobs),
        operator
    );
    let mut lapsed = JobCoalitions::default();
    lapsed.hold_until(&other, Instant::now());
    assert!(lapsed.held().is_empty());
    assert_eq!(
        classify(host.peer(902), Some(&own), &host, &mut lapsed),
        operator,
        "a lapsed hold no longer ties a coalition before the recheck sweeps it"
    );
}

#[test]
fn procargs_environment_follows_the_arguments_and_stops_at_the_apple_strings_1557() {
    let mut raw = 2_i32.to_ne_bytes().to_vec();
    raw.extend(
        b"/bin/sh\0\0\0\0/bin/sh\0-c\0SEED_JOB_UNIT=seed-job-x\0HOME=/h\0\0executable_path=/bin/sh\0",
    );
    assert_eq!(
        parse_procargs(&raw).map(|args| args.environment),
        Some(vec![
            "SEED_JOB_UNIT=seed-job-x".to_owned(),
            "HOME=/h".to_owned()
        ])
    );
    let mut bare = 1_i32.to_ne_bytes().to_vec();
    bare.extend(b"/bin/sh\0/bin/sh\0");
    assert_eq!(
        parse_procargs(&bare),
        Some(Procargs {
            argv: vec!["/bin/sh".to_owned()],
            environment: Vec::new(),
        })
    );
}

#[test]
fn a_dying_counted_member_does_not_stand_in_for_an_unreadable_live_member_1564() {
    let opaque_root = Proc {
        uid: 0,
        readable: false,
        ..coalition_denied(proc(SYSTEM_COALITION, LAUNCHD, 43))
    };
    let dying = Proc {
        readable: false,
        zombie: true,
        kernel: None,
        ..proc(TERMINAL_COALITION, 201, 203)
    };
    let hidden = Proc {
        readable: false,
        ..coalition_denied(proc(TERMINAL_COALITION, 201, 204))
    };
    let host = Fake::host()
        .with(43, opaque_root.clone())
        .with(203, dying.clone())
        .with(204, hidden);
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    for _ in 0..2 {
        assert_eq!(
            classify(host.peer(202), Some(&own), &host, &mut jobs),
            PeerClass::JobUnit(None),
            "a member the kernel no longer counts must not cover a live member read in no coalition"
        );
    }
    assert!(jobs.scanned.is_empty());
    let dying_alone = Fake::host().with(43, opaque_root).with(203, dying);
    assert_eq!(
        dying_alone.classify(202),
        PeerClass::Scope(PeerScope::Unrestricted)
    );
}

#[test]
fn a_procargs_failure_during_a_hold_restricts_uncached_until_a_read_succeeds_1564() {
    const ORPHANS: u64 = 24001;
    let (mut host, other) = held_host();
    let own = host.own();
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    let restricted = PeerClass::JobUnit(None);
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    let marked_argv = host.procs[&800].argv.clone();
    host.procs.get_mut(&201).unwrap().argv = None;
    host.procs.get_mut(&800).unwrap().argv = None;
    for _ in 0..2 {
        for pid in [202, 801] {
            assert_eq!(
                classify(host.peer(pid), Some(&own), &host, &mut jobs),
                restricted,
                "peer {pid}"
            );
        }
        assert!(jobs.scanned.is_empty());
    }
    host.procs.get_mut(&201).unwrap().argv = Some(vec!["/bin/zsh".into()]);
    host.procs.get_mut(&800).unwrap().argv = marked_argv;
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        operator
    );
    assert_eq!(jobs.scanned.get(&TERMINAL_COALITION), Some(&None));
    assert_eq!(
        classify(host.peer(801), Some(&own), &host, &mut jobs),
        restricted
    );
    assert!(!jobs.scanned.contains_key(&ORPHANS));
    assert_eq!(jobs.held(), [other.clone()]);
    let login = Proc {
        uid: 0,
        argv: None,
        ..proc(TERMINAL_COALITION, 200, 203)
    };
    let beside = Fake::host()
        .with(203, login.clone())
        .counting(TERMINAL_COALITION, &[(4, 0), (4, 0), (4, 0)]);
    let mut held = JobCoalitions::default();
    held.hold_until(&other, Instant::now() + Duration::from_secs(60));
    assert_eq!(
        classify(beside.peer(202), Some(&beside.own()), &beside, &mut held),
        operator,
        "another user's unreadable procargs restrict nothing in a steady coalition"
    );
    assert_eq!(held.scanned.get(&TERMINAL_COALITION), Some(&None));
    assert!(beside.counts.borrow()[&TERMINAL_COALITION].is_empty());
    for (reads, since, why) in [
        (
            0,
            (5, 0),
            "a same-user member whose procargs read fails restricts even once it has exited",
        ),
        (
            1,
            (5, 1),
            "a member that exits after a clean read restricts once the kernel counts its exit",
        ),
    ] {
        let exiting = Proc {
            exits_after_reads: Some(reads),
            ..proc(TERMINAL_COALITION, 201, 204)
        };
        let racing = Fake::host()
            .with(203, login.clone())
            .with(204, exiting)
            .counting(TERMINAL_COALITION, &[(5, 0), (5, 0), since]);
        let mut held = JobCoalitions::default();
        held.hold_until(&other, Instant::now() + Duration::from_secs(60));
        assert_eq!(
            classify(racing.peer(202), Some(&racing.own()), &racing, &mut held),
            restricted,
            "{why}"
        );
        assert!(held.scanned.is_empty(), "{why}");
    }
}

#[test]
fn a_procargs_read_that_outgrows_its_sizing_is_retried_once_1564() {
    let mut needed = 16;
    let mut reads = 0;
    let read = sized_read(|buffer| match buffer {
        None => Ok(needed),
        Some(buffer) => {
            reads += 1;
            if reads == 1 {
                needed = 32;
            }
            if buffer.len() < needed {
                return Err(libc::ENOMEM);
            }
            buffer.fill(7);
            Ok(needed)
        }
    });
    assert_eq!(read, Some(vec![7; 32]));
    assert_eq!(reads, 2);
    for (error, attempts) in [(libc::ENOMEM, PROCARGS_ATTEMPTS), (libc::EINVAL, 1)] {
        let mut reads = 0;
        let read = sized_read(|buffer| match buffer {
            None => Ok(8),
            Some(_) => {
                reads += 1;
                Err(error)
            }
        });
        assert_eq!(read, None, "error {error}");
        assert_eq!(reads, attempts, "error {error}");
    }
    assert_eq!(sized_read(|_| Ok(0)), None);
    assert_eq!(sized_read(|_| Err(libc::EINVAL)), None);
}

#[test]
fn a_child_names_its_held_job_and_restricts_once_it_exits_1564() {
    let uid = nix::unistd::getuid().as_raw();
    let target = format!("gui/{uid}/seed-job-{JOB_ID}");
    let other = format!("gui/{uid}/seed-job-{OTHER_JOB_ID}");
    let argv: Vec<String> = ["/bin/sh", "-c", "read _", LAUNCHD_JOB_ARG0, &target]
        .map(String::from)
        .to_vec();
    let mut child = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = i32::try_from(child.id()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while LiveView.procargs(pid).map(|args| args.argv).as_ref() != Some(&argv) {
        assert!(Instant::now() < deadline, "child {pid} argv never read");
        std::thread::sleep(Duration::from_millis(10));
    }
    let live = LiveView.procargs(pid);
    assert!(names_held_job(live.as_ref(), &[target.as_str()]));
    assert!(!names_held_job(live.as_ref(), &[other.as_str()]));
    child.kill().unwrap();
    while !LiveView.exited(pid) {
        assert!(Instant::now() < deadline, "child {pid} never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    let exited = LiveView.procargs(pid);
    assert_eq!(exited, None);
    assert!(names_held_job(exited.as_ref(), &[other.as_str()]));
    child.wait().unwrap();
}

const FORKS: u64 = 24002;

#[test]
fn a_hold_restricts_uncached_while_a_live_younger_member_is_read_in_no_coalition_1564() {
    let (host, other) = held_host();
    let hidden = coalition_denied(host.procs[&901].clone());
    let host = host.with(901, hidden);
    let own = host.own();
    let mut unheld = JobCoalitions::default();
    assert_eq!(
        classify(host.peer(902), Some(&own), &host, &mut unheld),
        PeerClass::Scope(PeerScope::Unrestricted),
        "without a hold an unplaced younger process keeps the existing path"
    );
    assert_eq!(unheld.scanned.get(&FORKS), Some(&None));
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    for _ in 0..2 {
        assert_eq!(
            classify(host.peer(902), Some(&own), &host, &mut jobs),
            PeerClass::JobUnit(None),
            "the marked member 901 is live but missing from the snapshot"
        );
    }
    assert!(jobs.scanned.is_empty());
}

#[test]
fn a_hold_restricts_uncached_when_a_member_forks_a_marked_child_and_exits_during_the_scan_1564() {
    let (host, other) = held_host();
    let fork = host.procs[&901].clone();
    let exited = Proc {
        coalition: None,
        zombie: true,
        kernel: None,
        ..fork.clone()
    };
    let mut host = host
        .with(901, exited)
        .with(
            903,
            Proc {
                argv: fork.argv,
                ..orphan(FORKS, 901, 903)
            },
        )
        .counting(FORKS, &[(3, 0), (4, 1)]);
    host.listed_only = Some(
        host.procs
            .keys()
            .copied()
            .filter(|pid| *pid != 903)
            .collect(),
    );
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    for _ in 0..2 {
        assert_eq!(
            classify(host.peer(902), Some(&own), &host, &mut jobs),
            PeerClass::JobUnit(None),
            "the kernel count changed under the scan, which never listed 903"
        );
    }
    assert!(jobs.scanned.is_empty());
}

#[test]
fn a_held_member_that_forks_and_exits_before_its_procargs_read_restricts_uncached_1564() {
    const ORPHANS: u64 = 24001;
    let (host, other) = held_host();
    let marked = host.procs[&800].clone();
    let forked = Proc {
        env: marked.env.clone(),
        ..orphan(ORPHANS, 800, 802)
    };
    let mut host = host
        .with(
            800,
            Proc {
                exits_after_reads: Some(1),
                ..marked
            },
        )
        .with(802, forked)
        .counting(ORPHANS, &[(2, 0), (2, 0), (3, 1)]);
    host.listed_only = Some(
        host.procs
            .keys()
            .copied()
            .filter(|pid| *pid != 802)
            .collect(),
    );
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    assert_eq!(
        classify(host.peer(801), Some(&own), &host, &mut jobs),
        PeerClass::JobUnit(None),
        "800 exited after the founder read and its coalition started a task since the snapshot"
    );
    assert_eq!(host.read_count(800), 1);
    assert!(host.exited(800));
    assert!(jobs.scanned.is_empty());
}

fn forked_after_the_snapshot(
    member: impl FnOnce(Proc) -> Proc,
    child_parent: i32,
    counts: &[(u64, u64)],
) -> (Fake, String) {
    let (host, other) = held_host();
    let fork = host.procs[&901].clone();
    let marked = fork.argv.clone();
    let mut host = host
        .with(901, member(fork))
        .with(
            903,
            Proc {
                parent: child_parent,
                argv: marked,
                ..proc(FORKS, 901, 903)
            },
        )
        .counting(FORKS, &[counts, counts].concat());
    host.listed_only = Some(
        host.procs
            .keys()
            .copied()
            .filter(|pid| *pid != 903)
            .collect(),
    );
    (host, other)
}

fn assert_held_restricts_uncached(host: &Fake, other: &str, coalition: u64, pid: i32, why: &str) {
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(other, Instant::now() + Duration::from_secs(60));
    for _ in 0..2 {
        assert_eq!(
            classify(host.peer(pid), Some(&own), host, &mut jobs),
            PeerClass::JobUnit(None),
            "{why}"
        );
        assert!(jobs.scanned.is_empty(), "{why}");
    }
    assert!(host.counts.borrow()[&coalition].is_empty(), "{why}");
}

#[test]
fn a_hold_restricts_uncached_when_a_member_forks_a_marked_child_then_execs_clean_before_its_read_1564()
 {
    let execed = |fork: Proc| Proc {
        argv: Some(vec!["/usr/bin/make".into()]),
        ..fork
    };
    let (host, other) = forked_after_the_snapshot(execed, 901, &[(3, 0), (3, 0), (4, 0)]);
    assert_held_restricts_uncached(
        &host,
        &other,
        FORKS,
        902,
        "901 read clean after its exec, but the kernel started 903 since the snapshot",
    );
}

#[test]
fn a_hold_restricts_uncached_when_a_stranger_reuses_a_members_pid_before_its_read_1564() {
    let stranger = |fork: Proc| Proc {
        version: 8,
        argv: Some(vec!["/usr/bin/vim".into()]),
        ..fork
    };
    let (host, other) = forked_after_the_snapshot(stranger, LAUNCHD, &[(3, 0), (3, 0), (4, 1)]);
    assert_held_restricts_uncached(
        &host,
        &other,
        FORKS,
        902,
        "901 forked 903 and exited, and pid 901 now reads as a stranger; the live count is unchanged",
    );
}

#[test]
fn a_hold_restricts_uncached_when_its_marked_founder_exits_after_the_founder_read_1564() {
    const ORPHANS: u64 = 24001;
    let (host, other) = held_host();
    let dying = Proc {
        exits_after_reads: Some(1),
        ..host.procs[&800].clone()
    };
    let host = host
        .with(800, dying)
        .counting(ORPHANS, &[(2, 0), (2, 0), (2, 1)]);
    let own = host.own();
    let mut jobs = JobCoalitions::default();
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    assert_eq!(
        classify(host.peer(801), Some(&own), &host, &mut jobs),
        PeerClass::JobUnit(None),
        "the founder read returned 800's marker; 800 exited before any second read"
    );
    assert!(jobs.scanned.is_empty());
    assert_eq!(
        host.read_count(800),
        1,
        "the founder's procargs are read once"
    );
    assert!(host.exited(800));
}

fn unowned_host_with_opaque_root() -> (Fake, DaemonCoalition) {
    // #1652: include an opaque root process so unplaced contains None and churn forces fail-closed scans.
    let opaque_root = Proc {
        uid: 0,
        readable: false,
        ..coalition_denied(proc(SYSTEM_COALITION, LAUNCHD, 43))
    };
    let host = Fake::host()
        .with(43, opaque_root)
        .with(DAEMON, proc(TERMINAL_COALITION, 202, 900))
        .with(600, proc(TERMINAL_COALITION, DAEMON, 901))
        .with(601, proc(TERMINAL_COALITION, 600, 902))
        .with(603, orphan(TERMINAL_COALITION, 902, 903));
    let own = DaemonCoalition {
        id: TERMINAL_COALITION,
        pid: DAEMON,
        uid: UID,
        owned: false,
    };
    (host, own)
}

#[test]
fn verified_founder_cache_reuses_founder_under_churn_without_rescanning_1652() {
    let (mut host, own) = unowned_host_with_opaque_root();
    let mut jobs = JobCoalitions::default();
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    let worker = PeerClass::Scope(PeerScope::Worker);

    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        operator
    );
    assert_eq!(host.scans.get(), 1);
    assert_eq!(
        jobs.founders.get(&TERMINAL_COALITION),
        Some(&VerifiedFounder {
            pid: 200,
            unique_id: 200,
            uid: UID,
            parent: LAUNCHD,
        })
    );

    host.churning = true;
    for _ in 0..16 {
        assert_eq!(
            classify(host.peer(202), Some(&own), &host, &mut jobs),
            operator
        );
    }
    assert_eq!(host.scans.get(), 1);
    assert_eq!(
        classify(host.peer(601), Some(&own), &host, &mut jobs),
        worker
    );
    assert_eq!(
        classify(host.peer(603), Some(&own), &host, &mut jobs),
        worker
    );
    assert_eq!(
        classify(host.peer(DAEMON), Some(&own), &host, &mut jobs),
        operator
    );
    assert_eq!(host.scans.get(), 1);

    let mut cold = JobCoalitions::default();
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut cold),
        worker
    );
    assert_eq!(host.scans.get(), 1 + COALITION_SCAN_ATTEMPTS);
    assert!(cold.founders.is_empty());
}

fn warm_unowned_founder() -> (Fake, DaemonCoalition, JobCoalitions) {
    let (host, own) = unowned_host_with_opaque_root();
    let mut jobs = JobCoalitions::default();
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        PeerClass::Scope(PeerScope::Unrestricted)
    );
    assert_eq!(host.scans.get(), 1);
    (host, own, jobs)
}

#[test]
fn verified_founder_cache_invalidates_and_rescans_on_founder_changes_1652() {
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    let worker = PeerClass::Scope(PeerScope::Worker);

    let (mut host, own, mut jobs) = warm_unowned_founder();
    host.procs.remove(&200);
    if let Some(child) = host.procs.get_mut(&201) {
        child.parent = LAUNCHD;
    }
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        worker,
        "exited founder must invalidate cache and rescan"
    );
    assert_eq!(host.scans.get(), 2);
    assert!(!jobs.founders.contains_key(&TERMINAL_COALITION));

    let (mut host, own, mut jobs) = warm_unowned_founder();
    if let Some(founder) = host.procs.get_mut(&200) {
        founder.unique_id = 950;
    }
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        worker,
        "reused founder pid with newer unique_id must invalidate cache and rescan"
    );
    assert_eq!(host.scans.get(), 2);
    assert!(!jobs.founders.contains_key(&TERMINAL_COALITION));

    let (mut host, own, mut jobs) = warm_unowned_founder();
    if let Some(founder) = host.procs.get_mut(&200) {
        founder.unique_id = 199;
    }
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        operator,
        "different unique_id still forces eviction and rescan before caching new founder"
    );
    assert_eq!(host.scans.get(), 2);
    assert_eq!(
        jobs.founders
            .get(&TERMINAL_COALITION)
            .map(|cached| cached.unique_id),
        Some(199)
    );

    let (mut host, own, mut jobs) = warm_unowned_founder();
    if let Some(founder) = host.procs.get_mut(&200) {
        founder.coalition = Some(JOB_COALITION);
        founder.kernel = Some(JOB_COALITION);
    }
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        worker,
        "founder pid in another coalition must invalidate cache and rescan"
    );
    assert_eq!(host.scans.get(), 2);
    assert!(!jobs.founders.contains_key(&TERMINAL_COALITION));

    let (mut host, own, mut jobs) = warm_unowned_founder();
    if let Some(founder) = host.procs.get_mut(&200) {
        founder.spawner = 150;
    }
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        worker,
        "founder no longer spawned_by_launchd must invalidate cache and rescan"
    );
    assert_eq!(host.scans.get(), 2);
    assert!(!jobs.founders.contains_key(&TERMINAL_COALITION));

    let (mut host, own, mut jobs) = warm_unowned_founder();
    if let Some(founder) = host.procs.get_mut(&200) {
        founder.uid = 0;
    }
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        operator,
        "founder uid change must invalidate cache and rescan"
    );
    assert_eq!(host.scans.get(), 2);
    assert_eq!(
        jobs.founders
            .get(&TERMINAL_COALITION)
            .map(|cached| cached.uid),
        Some(0)
    );

    let (mut host, own, mut jobs) = warm_unowned_founder();
    host.procs.insert(150, proc(SYSTEM_COALITION, LAUNCHD, 150));
    if let Some(founder) = host.procs.get_mut(&200) {
        founder.parent = 150;
    }
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        worker,
        "founder parent change must invalidate cache and rescan"
    );
    assert_eq!(host.scans.get(), 2);
    assert!(!jobs.founders.contains_key(&TERMINAL_COALITION));
}

#[test]
fn failed_first_scan_is_never_cached_in_founder_cache_1652() {
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    let worker = PeerClass::Scope(PeerScope::Worker);

    let (mut host, own) = unowned_host_with_opaque_root();
    host.churning = true;
    let mut jobs = JobCoalitions::default();
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        worker
    );
    assert_eq!(host.scans.get(), COALITION_SCAN_ATTEMPTS);
    assert!(jobs.founders.is_empty());

    host.churning = false;
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        operator
    );
    assert_eq!(host.scans.get(), COALITION_SCAN_ATTEMPTS + 1);
    assert!(jobs.founders.contains_key(&TERMINAL_COALITION));

    host.churning = true;
    assert_eq!(
        classify(host.peer(202), Some(&own), &host, &mut jobs),
        operator
    );
    assert_eq!(host.scans.get(), COALITION_SCAN_ATTEMPTS + 1);

    let (mut unreadable, own) = unowned_host_with_opaque_root();
    if let Some(member) = unreadable.procs.get_mut(&601) {
        member.readable = false;
    }
    let mut jobs = JobCoalitions::default();
    assert_eq!(
        classify(unreadable.peer(202), Some(&own), &unreadable, &mut jobs),
        worker
    );
    assert_eq!(unreadable.scans.get(), 1);
    assert!(jobs.founders.is_empty());

    let (mut uncounted, own) = unowned_host_with_opaque_root();
    uncounted.counted = false;
    let mut jobs = JobCoalitions::default();
    assert_eq!(
        classify(uncounted.peer(202), Some(&own), &uncounted, &mut jobs),
        worker
    );
    assert_eq!(uncounted.scans.get(), 1);
    assert!(jobs.founders.is_empty());

    let (mut non_launchd, own) = unowned_host_with_opaque_root();
    if let Some(founder) = non_launchd.procs.get_mut(&200) {
        founder.spawner = 150;
    }
    let mut jobs = JobCoalitions::default();
    assert_eq!(
        classify(non_launchd.peer(202), Some(&own), &non_launchd, &mut jobs),
        worker
    );
    assert_eq!(non_launchd.scans.get(), 1);
    assert!(jobs.founders.is_empty());
}

#[test]
fn founder_cache_is_bounded_and_never_bypasses_recovery_holds_1652() {
    const ORPHANS: u64 = 24001;
    let (host, other) = held_host();
    let own = host.own();
    let operator = PeerClass::Scope(PeerScope::Unrestricted);
    let held_job = PeerClass::JobUnit(None);
    let mut jobs = JobCoalitions::default();

    assert_eq!(
        classify(host.peer(801), Some(&own), &host, &mut jobs),
        operator
    );
    assert_eq!(
        classify(host.peer(902), Some(&own), &host, &mut jobs),
        operator
    );
    assert!(jobs.founders.contains_key(&ORPHANS));
    assert!(jobs.founders.contains_key(&FORKS));
    let scans_before_hold = host.scans.get();

    // #1652: a cached verified founder must never skip full member scanning during an active recovery hold.
    jobs.hold_until(&other, Instant::now() + Duration::from_secs(60));
    assert_eq!(
        classify(host.peer(801), Some(&own), &host, &mut jobs),
        held_job
    );
    assert_eq!(
        classify(host.peer(902), Some(&own), &host, &mut jobs),
        held_job
    );
    assert_eq!(host.scans.get(), scans_before_hold + 2);
    assert!(!jobs.scanned.contains_key(&ORPHANS));
    assert!(!jobs.scanned.contains_key(&FORKS));

    let (mut bounded_host, bounded_own) = unowned_host_with_opaque_root();
    let mut bounded = JobCoalitions::default();
    for offset in 0..JOB_CACHE_LIMIT {
        let id = 100_000 + u64::try_from(offset).unwrap_or(0);
        bounded.founders.insert(
            id,
            VerifiedFounder {
                pid: 99_999,
                unique_id: id,
                uid: UID,
                parent: LAUNCHD,
            },
        );
    }
    assert_eq!(
        classify(
            bounded_host.peer(202),
            Some(&bounded_own),
            &bounded_host,
            &mut bounded
        ),
        operator
    );
    assert_eq!(bounded.founders.len(), 1);
    assert!(bounded.founders.contains_key(&TERMINAL_COALITION));

    let mut live_bounded = JobCoalitions::default();
    for offset in 0..JOB_CACHE_LIMIT {
        let offset_i32 = i32::try_from(offset).unwrap_or(0);
        let pid = 20_000 + offset_i32;
        let coalition = 200_000 + u64::try_from(offset).unwrap_or(0);
        let unique_id = coalition;
        bounded_host
            .procs
            .insert(pid, proc(coalition, LAUNCHD, unique_id));
        live_bounded.founders.insert(
            coalition,
            VerifiedFounder {
                pid,
                unique_id,
                uid: UID,
                parent: LAUNCHD,
            },
        );
    }
    assert_eq!(
        classify(
            bounded_host.peer(202),
            Some(&bounded_own),
            &bounded_host,
            &mut live_bounded
        ),
        operator
    );
    assert_eq!(live_bounded.founders.len(), 1);
    assert!(live_bounded.founders.contains_key(&TERMINAL_COALITION));
}
