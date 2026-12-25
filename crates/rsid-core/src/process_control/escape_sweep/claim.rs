#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! Which processes of one table read an [`EscapeSweep`](super::EscapeSweep) owns
//! (#7310). Pure decisions over rows the macOS shell reads; the unit tests run on
//! every host.
//!
//! Every row is one incarnation (pid plus start time). The kernel withholds the
//! environment of a platform binary (`/bin/sh`, `/bin/sleep`), so the run's
//! marker alone cannot find the very processes a worker's shell leaves behind.
//! A process is the sweep's when any of these proves it, anchored on an
//! incarnation the sweep owns (the leader, or one it recorded while it linked
//! to the leader):
//! - it carries the run's unique marker in its environment;
//! - it is an incarnation the sweep recorded earlier, still alive;
//! - it names an anchor as its parent and started no earlier than that parent
//!   (a pid number given to a later process is never a link);
//! - it is in the anchor's process group or session, and started no earlier than
//!   the anchor. A group or session id stays the anchor's number while any member
//!   lives, so it names the anchor's group unless the table holds a *different*
//!   incarnation under that number (the number was reused).
//!
//! The daemon's own pid is never claimed, however a row reaches it.

use std::collections::HashSet;

/// What the environment read of one process said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Marked {
    Yes,
    No,
    /// The kernel withheld the environment (or no read was made): the process
    /// may carry the marker.
    Unreadable,
}

/// One live process of the daemon's uid, bound to one incarnation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) pid: i32,
    pub(super) ppid: i32,
    pub(super) pgid: i32,
    pub(super) sid: i32,
    /// Start time in microseconds.
    pub(super) started: u64,
    pub(super) marked: Marked,
    /// The executable lives in a system-service directory (`/System`, `/usr/libexec`, ...):
    /// what launchd starts on demand, not what a worker's shell leaves behind. Read only
    /// for a row whose environment is withheld.
    pub(super) system: bool,
}

/// A leader the caller keeps unreaped, so its pid still names this incarnation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Leader {
    pub(super) pid: i32,
    pub(super) started: u64,
}

/// The decision over one table.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Claim {
    /// `(pid, started)` of each live process the sweep owns.
    pub(super) owned: Vec<(i32, u64)>,
    /// Pids that could descend from the worker yet cannot be ruled out: owned by
    /// nothing, environment withheld, started no earlier than `not_before` and
    /// orphaned (parent is launchd or gone), so no link or group names them.
    pub(super) unproven: Vec<i32>,
    /// Orphans with a withheld environment that are plainly not the worker's: a system
    /// service, or a member of a session that predates the launch. Counted, never listed.
    pub(super) unrelated: usize,
}

/// Whether `row` is in `anchor`'s group or session.
fn in_anchor_group(row: &Row, anchor: (i32, u64), table: &[Row]) -> bool {
    (row.pgid == anchor.0 || row.sid == anchor.0)
        && row.started >= anchor.1
        && !table
            .iter()
            .any(|other| other.pid == anchor.0 && other.started != anchor.1)
}

/// Pids the sweep must never claim: the daemon, its ancestors (a link only counts when the
/// parent started no later than the child, so a reused number is no link) and the descendants
/// it reaches without passing through an anchor. The worker's own tree hangs off an anchor (the
/// leader or a recorded incarnation), so it stays claimable.
fn shielded_pids(table: &[Row], anchors: &HashSet<(i32, u64)>, own_pid: i32) -> HashSet<i32> {
    let mut shielded: HashSet<i32> = HashSet::from([own_pid]);
    let Some(own) = table.iter().find(|row| row.pid == own_pid) else {
        return shielded;
    };
    let mut child = own;
    for _ in 0..table.len() {
        let Some(parent) = table
            .iter()
            .find(|row| row.pid == child.ppid && row.pid > 1 && row.started <= child.started)
        else {
            break;
        };
        if !shielded.insert(parent.pid) {
            break;
        }
        child = parent;
    }
    let mut pending = vec![own];
    while let Some(parent) = pending.pop() {
        for row in table.iter().filter(|row| {
            row.ppid == parent.pid
                && row.started >= parent.started
                && row.pid != parent.pid
                && !anchors.contains(&(row.pid, row.started))
        }) {
            if shielded.insert(row.pid) {
                pending.push(row);
            }
        }
    }
    shielded
}

pub(super) fn claim(
    table: &[Row],
    leader: Option<Leader>,
    recorded: &[(i32, u64)],
    not_before: u64,
    own_pid: i32,
) -> Claim {
    // Incarnations whose group, session and children this sweep owns, whether
    // or not they are alive: the leader and everything recorded.
    let mut anchors: HashSet<(i32, u64)> = recorded.iter().copied().collect();
    if let Some(leader) = leader {
        anchors.insert((leader.pid, leader.started));
    }
    anchors.retain(|(pid, _)| *pid > 1 && *pid != own_pid);
    // The daemon, its ancestors and its descendants outside the worker's own tree are never
    // claimed, whatever marker they carry (#7364): a daemon restarted from a worker's shell
    // (`SEED_LAUNCHD_AGENT=0`) leaves its socket holder and supervisor inside that tree.
    let shielded = shielded_pids(table, &anchors, own_pid);
    let mut owned: HashSet<(i32, u64)> = table
        .iter()
        .filter(|row| row.marked == Marked::Yes && !shielded.contains(&row.pid))
        .map(|row| (row.pid, row.started))
        .chain(
            table
                .iter()
                .map(|row| (row.pid, row.started))
                .filter(|incarnation| {
                    anchors.contains(incarnation) && !shielded.contains(&incarnation.0)
                }),
        )
        .collect();
    // Fixed point: an owned row is itself an anchor for its children, group and
    // session. The table is finite and each incarnation is added once.
    loop {
        let before = owned.len();
        for row in table {
            let incarnation = (row.pid, row.started);
            if shielded.contains(&row.pid) || owned.contains(&incarnation) {
                continue;
            }
            let linked = table.iter().any(|parent| {
                parent.pid == row.ppid
                    && parent.started <= row.started
                    && owned.contains(&(parent.pid, parent.started))
            });
            let grouped = owned
                .iter()
                .chain(anchors.iter())
                .any(|anchor| in_anchor_group(row, *anchor, table));
            if linked || grouped {
                owned.insert(incarnation);
            }
        }
        if owned.len() == before {
            break;
        }
    }
    let mut owned: Vec<_> = owned.into_iter().collect();
    owned.sort_unstable();
    // The session the daemon (and so a worker that never called `setsid`) lives in.
    let own_sid = table
        .iter()
        .find(|row| row.pid == own_pid)
        .map(|row| row.sid)
        .filter(|sid| *sid > 0);
    let mut unproven: Vec<i32> = Vec::new();
    let mut unrelated = 0_usize;
    for row in table.iter().filter(|row| {
        row.marked == Marked::Unreadable
            && !shielded.contains(&row.pid)
            && row.started >= not_before
            && (row.ppid <= 1 || !table.iter().any(|parent| parent.pid == row.ppid))
            && !owned.contains(&(row.pid, row.started))
    }) {
        if row.system || in_older_foreign_session(row, table, &owned, &anchors, own_sid, not_before)
        {
            unrelated += 1;
        } else {
            unproven.push(row.pid);
        }
    }
    unproven.sort_unstable();
    Claim {
        owned,
        unproven,
        unrelated,
    }
}

/// Whether `row` belongs to a session that was already there when the worker launched and is
/// neither the daemon's own nor an owned process's: a descendant cannot join an existing
/// session (only `setsid` makes one), so it cannot be the worker's. A row that leads its own
/// session, or whose session leader is gone or newer, is not decided by this.
fn in_older_foreign_session(
    row: &Row,
    table: &[Row],
    owned: &[(i32, u64)],
    anchors: &HashSet<(i32, u64)>,
    own_sid: Option<i32>,
    not_before: u64,
) -> bool {
    let Some(own_sid) = own_sid else {
        return false;
    };
    row.sid > 1
        && row.sid != row.pid
        && row.sid != own_sid
        && !owned.iter().any(|(pid, _)| *pid == row.sid)
        && !anchors.iter().any(|(pid, _)| *pid == row.sid)
        && table
            .iter()
            .any(|leader| leader.pid == row.sid && leader.started < not_before)
}

/// Executable directories of what launchd starts on demand rather than what a worker's shell
/// leaves behind. An orphan from one of these is set aside (counted, not listed as a gap).
pub(super) fn is_system_service_path(path: &std::path::Path) -> bool {
    const PREFIXES: [&str; 5] = [
        "/System/",
        "/usr/libexec/",
        "/usr/sbin/",
        "/sbin/",
        "/Library/Apple/",
    ];
    path.to_str()
        .is_some_and(|path| PREFIXES.iter().any(|prefix| path.starts_with(prefix)))
}

/// `pids` for a report: the count, then at most [`MAX_LISTED_PIDS`] of them.
pub(super) fn pid_list(pids: &[i32]) -> String {
    let shown: Vec<String> = pids
        .iter()
        .take(MAX_LISTED_PIDS)
        .map(ToString::to_string)
        .collect();
    let more = pids.len().saturating_sub(MAX_LISTED_PIDS);
    if more == 0 {
        shown.join(", ")
    } else {
        format!("{} and {more} more", shown.join(", "))
    }
}

/// Most pids one report line names, however many processes the host runs.
pub(super) const MAX_LISTED_PIDS: usize = 5;

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: i32 = 10;

    const fn row(pid: i32, ppid: i32, pgid: i32, sid: i32, started: u64, marked: Marked) -> Row {
        Row {
            pid,
            ppid,
            pgid,
            sid,
            started,
            marked,
            system: false,
        }
    }

    /// A row that shares the daemon's group and session and names `ppid`.
    const fn plain(pid: i32, ppid: i32, started: u64, marked: Marked) -> Row {
        row(pid, ppid, OWN, OWN, started, marked)
    }

    const LEADER: Leader = Leader {
        pid: 100,
        started: 1000,
    };

    fn run(table: &[Row], leader: Option<Leader>, recorded: &[(i32, u64)]) -> Claim {
        claim(table, leader, recorded, 0, OWN)
    }

    #[test]
    fn a_marked_orphan_is_owned_and_an_unmarked_stranger_is_not() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            // Orphaned to launchd, left its group and session, kept the marker.
            row(300, 1, 300, 300, 2000, Marked::Yes),
            // Another same-user process: unmarked, parented to the daemon.
            plain(400, OWN, 2100, Marked::No),
        ];
        let claim = run(&table, None, &[]);
        assert_eq!(claim.owned, [(300, 2000)]);
        assert!(claim.unproven.is_empty());
    }

    #[test]
    fn descendants_follow_parent_links_from_the_leader_incarnation_only() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            row(100, OWN, 100, 100, 1000, Marked::No),
            // Cleared its environment but still linked: leader -> 101 -> 102.
            row(101, 100, 101, 101, 1100, Marked::No),
            row(102, 101, 102, 102, 1200, Marked::No),
            // Names the leader's pid but started before it: a reused number.
            row(103, 100, 103, 103, 900, Marked::No),
        ];
        let claim = run(&table, Some(LEADER), &[]);
        assert_eq!(claim.owned, [(100, 1000), (101, 1100), (102, 1200)]);
    }

    #[test]
    fn a_leader_pid_now_naming_another_process_claims_nothing() {
        // pid 100 now started later than the incarnation the caller pinned.
        let table = [
            plain(OWN, 1, 5, Marked::No),
            row(100, OWN, 100, 100, 7000, Marked::No),
            row(101, 100, 100, 100, 7100, Marked::No),
        ];
        assert!(run(&table, Some(LEADER), &[]).owned.is_empty());
    }

    #[test]
    fn without_a_leader_or_record_links_prove_nothing() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            plain(101, 100, 1100, Marked::No),
        ];
        assert!(run(&table, None, &[]).owned.is_empty());
    }

    #[test]
    fn the_daemon_is_never_owned_even_when_it_carries_the_marker() {
        let table = [
            row(OWN, 1, OWN, OWN, 5, Marked::Yes),
            row(100, OWN, 100, 100, 1000, Marked::No),
            plain(500, OWN, 3000, Marked::No),
        ];
        assert_eq!(run(&table, Some(LEADER), &[]).owned, [(100, 1000)]);
    }

    /// #7364: a daemon restarted from the worker's shell (`SEED_LAUNCHD_AGENT=0`) runs under the
    /// holder and supervisor inside the worker's tree, and they keep the launch marker. They are
    /// the daemon's ancestors, so nothing of that chain is claimed, while an unrelated marked
    /// orphan still is.
    #[test]
    fn a_marked_ancestor_of_the_daemon_is_never_claimed() {
        let table = [
            // leader -> socket holder (110) -> supervisor (120) -> daemon.
            row(100, 1, 100, 100, 1000, Marked::Yes),
            row(110, 100, 110, 110, 1100, Marked::Yes),
            row(120, 110, 110, 110, 1200, Marked::Yes),
            row(OWN, 120, 110, 110, 1300, Marked::Yes),
            // A marked orphan elsewhere: the positive control.
            row(300, 1, 300, 300, 2000, Marked::Yes),
        ];
        let claim = run(&table, Some(LEADER), &[]);
        assert_eq!(claim.owned, [(300, 2000)]);
    }

    /// #7364: a marked descendant of the daemon that hangs off no anchor is the daemon's own
    /// child (a supervisor or socket holder it started), never the worker's. The leader and its
    /// tree, which also descend from the daemon, stay claimable.
    #[test]
    fn a_marked_descendant_of_the_daemon_outside_the_worker_is_never_claimed() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            row(500, OWN, 500, 500, 1500, Marked::Yes),
            row(510, 500, 500, 500, 1510, Marked::Yes),
            // The worker: leader 100 (an anchor) with a marked child that left for launchd.
            row(100, OWN, 100, 100, 1000, Marked::No),
            row(110, 100, 100, 100, 1100, Marked::Yes),
            row(300, 1, 300, 300, 2000, Marked::Yes),
        ];
        let claim = run(&table, Some(LEADER), &[]);
        assert_eq!(claim.owned, [(100, 1000), (110, 1100), (300, 2000)]);
    }

    /// A reused parent number is no link: an "ancestor" that started after the daemon is not one.
    #[test]
    fn a_parent_number_naming_a_later_process_does_not_shield_it() {
        let table = [
            row(OWN, 120, OWN, OWN, 1300, Marked::No),
            row(120, 1, 120, 120, 9000, Marked::Yes),
        ];
        assert_eq!(run(&table, None, &[]).owned, [(120, 9000)]);
    }

    /// #7310: a platform binary's environment is withheld, so it is found by the
    /// group of a shell the sweep recorded while it was linked: the shell is gone
    /// and the `sleep` it started was orphaned to launchd.
    #[test]
    fn an_orphan_in_the_group_of_a_recorded_dead_process_is_owned() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            row(100, OWN, 100, 100, 1000, Marked::No),
            // Recorded shell 150 is gone; its orphan names its group and session.
            row(160, 1, 150, 150, 1600, Marked::Unreadable),
            // A stranger orphan in nobody's group.
            row(170, 1, 170, 170, 1700, Marked::Unreadable),
        ];
        let claim = run(&table, Some(LEADER), &[(150, 1500)]);
        assert_eq!(claim.owned, [(100, 1000), (160, 1600)]);
        assert_eq!(claim.unproven, [170], "the stranger cannot be ruled out");
    }

    /// The group number of a recorded process now naming another incarnation is
    /// not the recorded process's group: nothing in it is owned (#349 rule).
    #[test]
    fn a_group_number_reused_by_another_process_claims_no_members() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            // pid 150 is a different process now (started later) and leads a group.
            row(150, 1, 150, 150, 9000, Marked::No),
            row(160, 150, 150, 150, 9100, Marked::No),
        ];
        let claim = run(&table, None, &[(150, 1500)]);
        assert!(claim.owned.is_empty());
    }

    /// A pid the sweep recorded as one start time and the table shows as another
    /// is not that process, and a member older than its anchor is not its member.
    #[test]
    fn a_recorded_pid_with_a_different_start_is_not_owned() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            plain(150, 1, 9000, Marked::No),
            // Older than the recorded anchor: cannot be in its group.
            row(160, 1, 150, 150, 1400, Marked::No),
        ];
        assert!(run(&table, None, &[(150, 1500)]).owned.is_empty());
    }

    #[test]
    fn a_recorded_process_still_alive_is_owned_and_so_are_its_children() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            row(150, 1, 150, 150, 1500, Marked::Unreadable),
            row(151, 150, 150, 150, 1510, Marked::Unreadable),
        ];
        assert_eq!(
            run(&table, None, &[(150, 1500)]).owned,
            [(150, 1500), (151, 1510)]
        );
    }

    #[test]
    fn unproven_means_orphaned_after_the_launch_with_a_withheld_environment() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            // Orphaned, withheld, after the launch.
            row(200, 1, 200, 200, 2000, Marked::Unreadable),
            // Older than the launch: cannot descend from the worker.
            row(210, 1, 210, 210, 500, Marked::Unreadable),
            // Has a live parent that is not the worker's: not orphaned.
            row(220, 400, 220, 220, 2200, Marked::Unreadable),
            plain(400, 1, 300, Marked::No),
        ];
        let claim = claim(&table, None, &[], 1000, OWN);
        assert_eq!(claim.unproven, [200]);
        assert_eq!(claim.unrelated, 0);
    }

    /// W2 (#7350): an orphan started after the launch but plainly not the worker's is counted,
    /// not listed as a gap: a launchd service, or a member of an older foreign session.
    #[test]
    fn plainly_unrelated_orphans_are_counted_and_not_listed_as_unproven() {
        let service = Row {
            system: true,
            ..row(300, 1, 300, 300, 3000, Marked::Unreadable)
        };
        let table = [
            plain(OWN, 1, 5, Marked::No),
            service,
            // Session 700 led an older session (started before the launch), not the daemon's.
            row(700, 1, 700, 700, 100, Marked::No),
            row(310, 1, 700, 700, 3100, Marked::Unreadable),
            // An orphan that leads its own session after the launch cannot be set aside.
            row(320, 1, 320, 320, 3200, Marked::Unreadable),
            // In the daemon's own session (where a worker without setsid lives): undecided.
            plain(330, 1, 3300, Marked::Unreadable),
            // In a session whose leader is gone: undecided.
            row(340, 1, 650, 650, 3400, Marked::Unreadable),
        ];
        let claim = claim(&table, None, &[], 1000, OWN);
        assert_eq!(claim.unrelated, 2);
        assert_eq!(claim.unproven, [320, 330, 340]);
    }

    #[test]
    fn a_session_the_worker_owns_is_never_set_aside_as_foreign() {
        let table = [
            plain(OWN, 1, 5, Marked::No),
            // The worker leads session 100 (started before `not_before`): the session is owned,
            // so a straggler in it is claimed, never set aside as foreign.
            row(100, OWN, 100, 100, 100, Marked::No),
            row(350, 1, 100, 100, 3500, Marked::Unreadable),
        ];
        let claim = claim(
            &table,
            Some(Leader {
                pid: 100,
                started: 100,
            }),
            &[],
            1000,
            OWN,
        );
        assert!(claim.owned.contains(&(350, 3500)));
        assert_eq!(claim.unrelated, 0);
    }

    #[test]
    fn the_pid_list_in_a_report_is_bounded() {
        assert_eq!(pid_list(&[]), "");
        assert_eq!(pid_list(&[4, 9]), "4, 9");
        let many: Vec<i32> = (1..=40).collect();
        assert_eq!(pid_list(&many), "1, 2, 3, 4, 5 and 35 more");
    }

    #[test]
    fn system_service_paths_are_recognised_and_user_commands_are_not() {
        use std::path::Path;
        assert!(is_system_service_path(Path::new(
            "/System/Library/CoreServices/x"
        )));
        assert!(is_system_service_path(Path::new("/usr/libexec/trustd")));
        assert!(!is_system_service_path(Path::new("/bin/sleep")));
        assert!(!is_system_service_path(Path::new("/usr/bin/env")));
        assert!(!is_system_service_path(Path::new("/opt/homebrew/bin/node")));
    }
}
