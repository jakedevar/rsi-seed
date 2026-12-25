use super::*;
use rsi_common::sandbox_storage::SANDBOX_BUILD_CACHE_RECLAIM_MAX_CANDIDATES_MAX as MAX_PAGE_SIZE;
use rsi_common::types::SessionStatus;
use rsid_store::store::target_reclaim_sweep::test_fixtures::*;
use rsid_store::test_support::{disk_backed_tempdir, make_test_session};
use std::time::Duration;

#[test]
fn finished_worker_walk_covers_over_64_targets_without_consuming_ordinary_pages_4091() {
    let fixture = disk_backed_tempdir("finished-worker-private-sweep");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..96)
        .map(|ordinal| {
            let id = seed_candidate(&mut store, fixture.path(), ordinal);
            std::fs::create_dir_all(fixture.path().join(format!("sandbox-{ordinal}/target")))
                .unwrap();
            id
        })
        .collect::<Vec<_>>();
    store
        .reserve_terminal_reclaim_page_filtered(64, true, true)
        .unwrap();
    let ordinary_next = store
        .preview_terminal_reclaim_page_filtered(64, true, true)
        .unwrap();
    let mut cursor = TerminalReclaimSweepCursor::default();
    let mut seen = std::collections::HashSet::new();
    let mut wrapped = false;
    for _ in 0..6 {
        let page = store.finished_worker_reclaim_page(64, &mut cursor).unwrap();
        seen.extend(page.candidates.iter().map(|candidate| candidate.session_id));
        wrapped |= page.evidence.wrapped;
        assert_eq!(
            store
                .preview_terminal_reclaim_page_filtered(64, true, true)
                .unwrap(),
            ordinary_next
        );
    }
    assert!(wrapped);
    assert_eq!(seen, ids.into_iter().collect());
    let ordinary = store
        .reserve_terminal_reclaim_page_filtered(64, true, true)
        .unwrap();
    assert_eq!(ordinary.candidates, ordinary_next.candidates);
}

fn seed_terminal_without_custody(store: &Store, fixture: &Path, ordinal: u32) -> Uuid {
    let mut session = make_test_session();
    session.id = Uuid::from_u128(u128::from(ordinal) + 100_000);
    session.status = SessionStatus::Completed;
    session.created_at = chrono::DateTime::parse_from_rfc3339("2026-09-13T11:00:00.000000000Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        + chrono::Duration::seconds(i64::from(ordinal));
    session.updated_at = session.created_at;
    session.working_dir = fixture.join("repository");
    store.insert_session(&session).unwrap();
    session.id
}

fn seed_custodyless_terminal_rows(store: &Store, fixture: &Path, count: u32) {
    let template = seed_terminal_without_custody(store, fixture, 0);
    let columns = store
        .conn
        .prepare("SELECT name FROM pragma_table_info('sessions')")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let names = columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(",");
    let values = columns
        .iter()
        .map(|column| match column.as_str() {
            "id" => "printf('00000000-0000-4000-8000-%012x',n.i)".to_owned(),
            _ => format!("s.\"{column}\""),
        })
        .collect::<Vec<_>>()
        .join(",");
    let inserted = store
        .conn
        .execute(
            &format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?2)
                 INSERT INTO sessions({names}) SELECT {values} FROM sessions s JOIN n
                 WHERE s.id=?1"
            ),
            params![template.to_string(), i64::from(count - 1)],
        )
        .unwrap();
    assert_eq!(inserted, count as usize - 1);
}

#[test]
fn walk_statement_work_is_bounded_by_live_custody_not_terminal_history_7861() {
    let page_work = |custodyless: u32| {
        let fixture = disk_backed_tempdir("target-reclaim-sweep-work-bound");
        let mut store = Store::open_in_memory().unwrap();
        seed_custodyless_terminal_rows(&store, fixture.path(), custodyless);
        let present = seed_candidate(&mut store, fixture.path(), 20);
        std::fs::create_dir_all(fixture.path().join("sandbox-20/target")).unwrap();
        [(false, false), (false, true), (true, true)].map(|(recent, skip_absent)| {
            let (page, steps) =
                crate::efficiency_metrics::tests::vm_ops_during(&mut store, |store| {
                    store
                        .preview_terminal_reclaim_page_filtered(4, recent, skip_absent)
                        .unwrap()
                });
            assert_eq!(
                page.candidates
                    .iter()
                    .map(|candidate| candidate.session_id)
                    .collect::<Vec<_>>(),
                vec![present],
                "recent={recent} skip_absent={skip_absent}: {page:?}"
            );
            steps
        })
    };
    let small = page_work(ABSENT_SCAN_CAP);
    let large = page_work(ABSENT_SCAN_CAP * 16);
    for (small, large) in small.into_iter().zip(large) {
        assert!(
            large <= small + small / 4,
            "16x the custodyless history must not grow page work: {small} -> {large} VM steps"
        );
    }
}

#[test]
fn terminal_custody_reclaim_candidates_feed_durable_sweep_and_survive_reopen() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-reopen");
    let database = fixture.path().join("reclaim.db");
    let mut store = Store::open_test_fixture(&database).unwrap();
    let ids = (0..5)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();

    let preview = store.preview_terminal_reclaim_page(2).unwrap();
    assert!(!preview.evidence.reserved);
    assert_eq!(preview.evidence.cycle_before, 0);
    assert_eq!(preview.evidence.cycle_after, 0);
    assert_eq!(
        preview.evidence.cursor_before,
        preview.evidence.cursor_after
    );
    assert!(!preview.evidence.wrapped);
    assert_eq!(
        preview
            .candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>(),
        ids[..2]
    );
    assert_eq!(store.preview_terminal_reclaim_page(2).unwrap(), preview);

    let reserved = store.reserve_terminal_reclaim_page(2).unwrap();
    assert!(reserved.evidence.reserved);
    assert_eq!(reserved.candidates, preview.candidates);
    drop(store);

    let reopened = Store::open(&database).unwrap();
    let second = reopened.reserve_terminal_reclaim_page(2).unwrap();
    assert_eq!(second.evidence.cycle_before, 1);
    assert_eq!(
        second
            .candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>(),
        ids[2..4]
    );
    let third = reopened.reserve_terminal_reclaim_page(2).unwrap();
    assert_eq!(third.candidates[0].session_id, ids[4]);
    assert!(!third.has_more);
    let wrap = reopened.reserve_terminal_reclaim_page(2).unwrap();
    assert!(wrap.candidates.is_empty());
    assert!(wrap.evidence.wrapped);
    let next_cycle = reopened.reserve_terminal_reclaim_page(2).unwrap();
    assert_eq!(next_cycle.evidence.cycle_before, 1);
    assert_eq!(next_cycle.evidence.cycle_after, 2);
    assert_eq!(next_cycle.candidates[0].session_id, ids[0]);
}

#[test]
fn pressure_page_takes_terminal_rows_newer_than_the_frozen_upper_bound_first() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-recent-first");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..4)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    // A long cycle is in progress: upper bound frozen at ids[3].
    let first = store.reserve_terminal_reclaim_page(1).unwrap();
    assert_eq!(first.candidates[0].session_id, ids[0]);
    // A session becomes terminal after the cycle started.
    let late = seed_candidate(&mut store, fixture.path(), 5);

    // Without pressure the fair walk defers it until the cycle wraps.
    let preview = store.preview_terminal_reclaim_page(1).unwrap();
    assert_eq!(preview.candidates[0].session_id, ids[1]);
    assert!(preview.candidates.iter().all(|c| c.session_id != late));

    // Under pressure the late session is examined first; the walk
    // cursor, cycle and upper bound are untouched by the extra rows.
    let pressure_preview = store.preview_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(pressure_preview.candidates[0].session_id, late);
    assert_eq!(pressure_preview.candidates[1].session_id, ids[1]);
    let pressure = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(pressure.candidates[0].session_id, late);
    assert_eq!(pressure.candidates[1].session_id, ids[1]);
    assert_eq!(pressure.evidence.upper_bound, first.evidence.upper_bound);
    assert_eq!(pressure.evidence.cycle_after, first.evidence.cycle_after);
    assert_eq!(
        pressure
            .evidence
            .cursor_after
            .as_ref()
            .map(|k| k.session_id),
        Some(ids[1])
    );
}

/// #1607: ~1,500 finished sandboxes whose `target/` was already reclaimed
/// sat ahead of the real targets and used every pass's whole budget.
#[test]
fn pressure_page_skips_absent_targets_without_spending_budget() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-absent-skip");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..40)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    // Only the oldest and one middle row still own a target.
    let present = [0usize, 20];
    for ordinal in present {
        std::fs::create_dir_all(fixture.path().join(format!("sandbox-{ordinal}/target"))).unwrap();
    }

    // Unfiltered: the page of 4 is spent on absent rows (the defect).
    let preview = store.preview_terminal_reclaim_page_with(4, true).unwrap();
    assert_eq!(preview.absent_skipped, 0);

    let page = store
        .reserve_terminal_reclaim_page_filtered(4, true, true)
        .unwrap();
    let reached = page
        .candidates
        .iter()
        .map(|candidate| candidate.session_id)
        .collect::<Vec<_>>();
    assert_eq!(
        reached,
        vec![ids[20], ids[0]],
        "present targets are tried, newest first, in the first pass"
    );
    assert_eq!(page.absent_skipped, 38);
    // Every row was walked past, so the next pass does not revisit them.
    let again = store
        .reserve_terminal_reclaim_page_filtered(4, true, true)
        .unwrap();
    assert!(again.candidates.is_empty(), "{again:?}");
}

#[test]
fn unfiltered_pages_are_unchanged_by_absent_targets() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-absent-unfiltered");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..6)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    let page = store.reserve_terminal_reclaim_page_with(3, false).unwrap();
    assert_eq!(page.absent_skipped, 0);
    assert_eq!(
        page.candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>(),
        vec![ids[0], ids[1], ids[2]]
    );
}

#[test]
fn pressure_page_reaches_newest_rows_inside_the_frozen_window_without_moving_the_walk() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-recent-inside");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..6)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    // The walk starts at the oldest row; the newest rows sit at the end of
    // the frozen window, one full cycle away.
    let first = store.reserve_terminal_reclaim_page(1).unwrap();
    assert_eq!(first.candidates[0].session_id, ids[0]);

    let pressure = store.reserve_terminal_reclaim_page_with(4, true).unwrap();
    let reached = pressure
        .candidates
        .iter()
        .map(|candidate| candidate.session_id)
        .collect::<Vec<_>>();
    // Two newest rows lead; the walk continues from its own cursor.
    assert_eq!(reached, vec![ids[5], ids[4], ids[1], ids[2]]);
    assert_eq!(
        pressure
            .evidence
            .cursor_after
            .as_ref()
            .map(|k| k.session_id),
        Some(ids[2])
    );
    assert_eq!(pressure.evidence.upper_bound, first.evidence.upper_bound);

    // A row reached by both sources is attempted once.
    let overlap = store.reserve_terminal_reclaim_page_with(8, true).unwrap();
    let mut seen = overlap
        .candidates
        .iter()
        .map(|candidate| candidate.session_id)
        .collect::<Vec<_>>();
    let total = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), total);
}

#[test]
fn pressure_page_keeps_walking_when_recent_rows_have_no_reclaim_event() {
    let fixture = disk_backed_tempdir("target-reclaim-recent-refusals");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..6)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    // Refusals leave no intent/event. The recent lane rotates while the
    // fair walk retains at least half the page and finishes its cycle.
    for (ordinal, owner) in ids.iter().enumerate() {
        let page = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
        assert_eq!(page.candidates[0].session_id, ids[5 - ordinal]);
        assert_eq!(
            page.evidence.cursor_after.as_ref().unwrap().session_id,
            *owner
        );
        assert!(
            page.candidates
                .iter()
                .any(|candidate| candidate.session_id == *owner)
        );
        assert!(page.evidence.inspected_terminal_rows <= 2);
    }
    let wrapped = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert!(wrapped.evidence.wrapped);
}

/// #1737: the recent lane's descending cursor sat below a worker that
/// finished after the descent began, so a fresh finisher stayed unseen
/// under disk pressure until the next fair cycle. It is examined first.
#[test]
fn pressure_page_sees_a_worker_that_finished_after_the_recent_cursor_passed() {
    let fixture = disk_backed_tempdir("target-reclaim-recent-arrival");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..6)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    let first = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(first.candidates[0].session_id, ids[5]);
    let second = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(second.candidates[0].session_id, ids[4]);

    let late = seed_candidate(&mut store, fixture.path(), 7);
    let preview = store.preview_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(preview.candidates[0].session_id, late);
    let third = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(third.candidates[0].session_id, late);
    // The descent resumes below the arrival rather than looping on it.
    let fourth = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert_ne!(fourth.candidates[0].session_id, late);
}

#[test]
fn pressure_page_advances_past_absent_targets_durably_and_retries_next_cycle() {
    let fixture = disk_backed_tempdir("target-reclaim-absent-rotation");
    let database = fixture.path().join("rotation.db");
    let mut store = Store::open_test_fixture(&database).unwrap();
    let ids = (0..6)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    let absent_target = fixture.path().join("sandbox-5/target");
    std::fs::create_dir_all(absent_target.parent().unwrap()).unwrap();
    assert_eq!(
        std::fs::metadata(&absent_target).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    std::fs::create_dir_all(fixture.path().join("sandbox-4/target")).unwrap();

    let first = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(first.candidates[0].session_id, ids[5]);
    // TargetAbsent creates no reclaim intent/event. Closing the store
    // models a restart after that refusal, before another pressure pass.
    drop(store);
    let store = Store::open(&database).unwrap();
    let preview = store.preview_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(preview.candidates[0].session_id, ids[4]);
    assert_eq!(
        store.preview_terminal_reclaim_page_with(2, true).unwrap(),
        preview
    );
    let next = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(next.candidates, preview.candidates);
    assert_eq!(next.evidence.upper_bound, first.evidence.upper_bound);
    assert_eq!(
        next.evidence.cursor_after.as_ref().unwrap().session_id,
        ids[1]
    );

    for _ in 0..4 {
        store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    }
    assert!(
        store
            .reserve_terminal_reclaim_page_with(2, true)
            .unwrap()
            .evidence
            .wrapped
    );
    // A rebuilt target remains eligible in the next recent cycle without
    // changing custody generation or manufacturing a deletion event.
    std::fs::create_dir_all(&absent_target).unwrap();
    let retry = store.reserve_terminal_reclaim_page_with(2, true).unwrap();
    assert_eq!(retry.candidates[0].session_id, ids[5]);
    assert_eq!(retry.evidence.cycle_after, first.evidence.cycle_after + 1);
    assert_eq!(store.target_reclaim_intent_counts().unwrap().completed, 0);
}

#[test]
fn target_reclaim_sweep_upper_bound_defers_new_rows_and_forward_guards_reject_rewind() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-upper");
    let mut store = Store::open_in_memory().unwrap();
    seed_candidate(&mut store, fixture.path(), 0);
    seed_candidate(&mut store, fixture.path(), 1);
    let first = store.reserve_terminal_reclaim_page(1).unwrap();
    seed_candidate(&mut store, fixture.path(), 2);
    let second = store.reserve_terminal_reclaim_page(2).unwrap();
    assert_eq!(second.candidates.len(), 1);
    assert_eq!(second.evidence.upper_bound, first.evidence.upper_bound);

    assert!(
        store
            .conn
            .execute(
                "UPDATE sandbox_reclaim_sweeps SET cycle=0 WHERE sweep_id=1",
                []
            )
            .is_err()
    );
    assert!(
        store
            .conn
            .execute(
                "UPDATE sandbox_reclaim_sweeps SET upper_session_id=?1 WHERE sweep_id=1",
                [Uuid::new_v4().to_string()],
            )
            .is_err()
    );
    assert!(
        store
            .conn
            .execute("DELETE FROM sandbox_reclaim_sweeps WHERE sweep_id=1", [])
            .is_err()
    );
}

#[test]
fn target_reclaim_sweep_walks_past_custodyless_rows_without_spending_the_page_budget() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-raw-bound");
    let mut store = Store::open_in_memory().unwrap();
    for ordinal in 0..40 {
        seed_terminal_without_custody(&store, fixture.path(), ordinal);
    }
    let eligible = seed_candidate(&mut store, fixture.path(), 50);

    // Rows with no live custody never become candidates, so they must not
    // use up the page: the first pass reaches the later candidate (#1933),
    // and the raw-row scan stays bounded by `ABSENT_SCAN_CAP`.
    let page = store.reserve_terminal_reclaim_page(8).unwrap();
    assert_eq!(page.candidates.len(), 1);
    assert_eq!(page.candidates[0].session_id, eligible);
    assert_eq!(page.evidence.inspected_terminal_rows, 1);
    assert_eq!(page.evidence.custody_lookups, 1);
    assert!(!page.has_more);
}

#[test]
fn walk_reaches_targets_behind_more_custodyless_rows_than_the_scan_cap_7861() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-custodyless-cap");
    let mut store = Store::open_in_memory().unwrap();
    for ordinal in 0..ABSENT_SCAN_CAP + 8 {
        seed_terminal_without_custody(&store, fixture.path(), ordinal);
    }
    let absent = (10..16)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    let present = seed_candidate(&mut store, fixture.path(), 20);
    std::fs::create_dir_all(fixture.path().join("sandbox-20/target")).unwrap();
    let limit = 4;
    assert!(absent.len() > limit as usize);

    let walk = store
        .reserve_terminal_reclaim_page_filtered(limit, false, true)
        .unwrap();
    assert_eq!(
        walk.candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>(),
        vec![present]
    );
    assert_eq!(walk.absent_skipped, absent.len() as u32);
    assert_eq!(
        walk.evidence.inspected_terminal_rows,
        absent.len() as u32 + 1
    );
    assert!(!walk.has_more, "{walk:?}");
    assert_eq!(walk.evidence.cursor_after, walk.evidence.upper_bound);
    assert_eq!(
        walk.evidence.upper_bound.as_ref().unwrap().session_id,
        present
    );
    let cycle = walk.evidence.cycle_after;

    let wrap = store
        .reserve_terminal_reclaim_page_filtered(limit, false, true)
        .unwrap();
    assert!(wrap.candidates.is_empty(), "{wrap:?}");
    assert!(wrap.evidence.wrapped, "{wrap:?}");
    assert_eq!(wrap.evidence.cycle_after, cycle);

    let first = store.reserve_terminal_reclaim_page(limit).unwrap();
    assert_eq!(first.evidence.cycle_after, cycle + 1);
    assert_eq!(
        first
            .candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>(),
        absent[..4]
    );
    assert!(first.has_more);
    assert_eq!(
        first.evidence.cursor_after.as_ref().unwrap().session_id,
        absent[3]
    );
    let second = store.reserve_terminal_reclaim_page(limit).unwrap();
    assert_eq!(second.evidence.cursor_before, first.evidence.cursor_after);
    assert_eq!(
        second
            .candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>(),
        vec![absent[4], absent[5], present]
    );
    assert!(!second.has_more, "{second:?}");
}

/// #2682: an Archived session that still owns a live, verified custody
/// root and a `target/` is a pressure candidate, in the recent lane.
#[test]
fn pressure_page_reaches_an_archived_session_holding_a_target() {
    let fixture = disk_backed_tempdir("target-reclaim-archived-target");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..3)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    store
        .conn
        .execute(
            "UPDATE sessions SET status='Archived' WHERE id=?1",
            params![ids[0].to_string()],
        )
        .unwrap();
    std::fs::create_dir_all(fixture.path().join("sandbox-0/target")).unwrap();

    let preview = store
        .preview_terminal_reclaim_page_filtered(4, true, true)
        .unwrap();
    assert_eq!(
        preview
            .candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>(),
        vec![ids[0]],
        "the Archived session's target is the only one on disk"
    );
    assert_eq!(preview.absent_skipped, 2);
}

/// #2682: a worker whose `target/` was reclaimed once, then resumed in the
/// same custody generation and rebuilt it, stayed invisible to the recent
/// lane (its recorded reclaim event excluded it) while the disk was 98%
/// full; only the oldest-first walk of a later cycle reached it. The
/// pressure lane now takes it again when its `target/` is on disk.
#[test]
fn pressure_page_sees_a_target_regrown_after_a_recorded_reclaim() {
    let fixture = disk_backed_tempdir("target-reclaim-regrown-target");
    let mut store = Store::open_in_memory().unwrap();
    seed_candidate(&mut store, fixture.path(), 1);
    // Freeze a cycle whose upper bound is the older row.
    let first = store
        .reserve_terminal_reclaim_page_filtered(4, true, true)
        .unwrap();
    assert!(first.candidates.is_empty(), "{first:?}");

    // A worker finishes after the cycle started, is reclaimed once, then
    // rebuilds its target.
    let intent = seed_intent(&mut store, fixture.path(), 5);
    let owner = Uuid::from_u128(6);
    let staged = store.mark_target_reclaim_staged(&intent).unwrap();
    let deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
    store.complete_target_reclaim_intent(&deleting).unwrap();
    std::fs::create_dir_all(fixture.path().join("sandbox-5/target")).unwrap();

    let page = store
        .reserve_terminal_reclaim_page_filtered(4, true, true)
        .unwrap();
    assert_eq!(
        page.candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>(),
        vec![owner],
        "the regrown target is a candidate again, ahead of the walk"
    );
}

fn assert_continuation_protects_target(store: &Store, custody: Uuid) {
    for pressure in [false, true] {
        let page = store
            .preview_terminal_reclaim_page_with(4, pressure)
            .unwrap();
        assert!(
            page.candidates.is_empty(),
            "continuation must retain target: {page:?}"
        );
    }
    assert!(!has_reclaim_target(store, custody));
    assert!(
        store
            .prepare_target_reclaim_intent(custody, 1, 1, 1)
            .is_err()
    );
    assert!(store.target_reclaim_intent(custody, 1).unwrap().is_none());
}

#[test]
fn target_reclaim_continuation_wakes_fence_both_lanes_and_preparation() {
    use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};
    use rsi_common::wake_predicate::{WakePredicate, WakeWhenState};
    let fixture = disk_backed_tempdir("target-continuation-wakes");
    for (mode, predicate) in [
        (WakeMode::Resume, false),
        (WakeMode::Resume, true),
        (WakeMode::OnTerminal(Uuid::new_v4()), false),
    ] {
        let mut store = Store::open_in_memory().unwrap();
        let owner = seed_candidate(&mut store, fixture.path(), 0);
        let custody = Uuid::from_u128(10_000);
        let now = Utc::now();
        let job = ScheduledJob {
            id: Uuid::new_v4(),
            name: "continuation".into(),
            message: "continue after work settles".into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: now,
            },
            last_fired_at: None,
            next_fire_at: now,
            enabled: true,
            working_dir: None,
            provider: None,
            model: None,
            project_id: None,
            created_at: now,
            updated_at: now,
            wake_mode: mode,
            wake_session_id: Some(owner),
        };
        if predicate {
            store
                .insert_wake_when(
                    &job,
                    &WakeWhenState {
                        predicate: WakePredicate {
                            jobs_terminal: None,
                            sha_on_rolling: Some("a".repeat(40)),
                            shas_on_rolling: None,
                            issue_closed: None,
                            todo_closed: None,
                            topology_execution_settled: None,
                            health_anomaly: None,
                            settlement_run_settled: None,
                            sha_deployed: None,
                            project_id: None,
                            qa_green: None,
                            fire: None,
                        },
                        armed_at: now,
                        deadline: None,
                        repo_dir: Some(fixture.path().display().to_string()),
                        delivered_shas: Vec::new(),
                    },
                    false,
                )
                .unwrap();
        } else {
            store.insert_scheduled_job(&job).unwrap();
        }
        assert_continuation_protects_target(&store, custody);
        // Cancelling the continuation restores eligibility in both lanes.
        store
            .cancel_owned_scheduled_jobs(owner, Some(job.id), None)
            .unwrap();
        for pressure in [false, true] {
            let page = store
                .preview_terminal_reclaim_page_with(4, pressure)
                .unwrap();
            assert_eq!(page.candidates.len(), 1);
            assert_eq!(page.candidates[0].session_id, owner);
        }
        assert!(has_reclaim_target(&store, custody));
    }
}

/// #4047: a session parked on a wake (plain or deferred predicate) further
/// away than the horizon is reclaimable (it rebuilds on resume); a near
/// wake and a terminal watch still fence, and a running job blocks it even
/// behind a far wake.
#[test]
fn a_wake_beyond_the_horizon_does_not_fence_the_target_4047() {
    use chrono::Duration;
    use rsi_common::types::WakeMode;
    let fixture = disk_backed_tempdir("target-parked-wake-4047");
    let mut store = Store::open_in_memory().unwrap();
    let owner = seed_candidate(&mut store, fixture.path(), 0);
    let custody = Uuid::from_u128(10_000);
    let beyond = parked_wake_horizon() + Duration::hours(1);
    let inside = parked_wake_horizon() - Duration::hours(1);
    let fenced = |expected: Option<&'static str>, label: &str| {
        assert_eq!(
            store.target_reclaim_live_consumer(custody, 1).unwrap(),
            expected,
            "{label}"
        );
    };

    // Eligible: only a plain resume wake days away.
    arm_wake_in(&store, owner, WakeMode::Resume, Duration::days(5), false);
    fenced(None, "a wake five days away");
    let page = store.preview_terminal_reclaim_page_with(4, true).unwrap();
    assert!(
        page.candidates.iter().any(|c| c.session_id == owner),
        "{page:?}"
    );

    // Still blocked: a nearer wake (plain or predicate), a terminal watch.
    let near = arm_wake_in(&store, owner, WakeMode::Resume, inside, false);
    fenced(Some("enabled_wake"), "a wake inside the horizon");
    store
        .cancel_owned_scheduled_jobs(owner, Some(near), None)
        .unwrap();
    fenced(None, "the near wake is cancelled");
    let near_predicate = arm_wake_in(&store, owner, WakeMode::Resume, inside, true);
    fenced(Some("enabled_wake"), "a predicate wake inside the horizon");
    store
        .cancel_owned_scheduled_jobs(owner, Some(near_predicate), None)
        .unwrap();
    // A deferred predicate wake (provider hold: far next_fire_at) does not
    // fence, with the far plain wake still armed or alone.
    let deferred = arm_wake_in(&store, owner, WakeMode::Resume, beyond, true);
    fenced(None, "a predicate wake deferred beyond the horizon");
    store
        .cancel_owned_scheduled_jobs(owner, Some(deferred), None)
        .unwrap();
    let watch = arm_wake_in(
        &store,
        owner,
        WakeMode::OnTerminal(Uuid::new_v4()),
        beyond,
        false,
    );
    fenced(Some("enabled_wake"), "a terminal watch");
    store
        .cancel_owned_scheduled_jobs(owner, Some(watch), None)
        .unwrap();
    fenced(None, "back to the far wake alone");

    // A far wake never hides a running job of the owner.
    store
        .conn
        .execute(
            "INSERT INTO agent_jobs(id,owner_session_id,kind,params_json,cwd,unit_name,
                log_path,status_path,state,created_at,row_version)
             VALUES(?1,?2,'test','{\"wake\":\"none\"}','/tmp',?3,'/tmp/l','/tmp/s','running',
                '2026-10-01T00:00:00.000000000Z',1)",
            params![Uuid::new_v4().to_string(), owner.to_string(), "unit-4047"],
        )
        .unwrap();
    fenced(Some("running_job"), "a running job behind the far wake");
}

/// #3364: rows with a live consumer are walked past without spending the
/// page's candidate budget, in the unfiltered and the pressure lane, and
/// every one is still reported with its named consumer.
#[test]
fn fenced_rows_spend_no_candidate_budget_and_are_all_named_3364() {
    let fixture = disk_backed_tempdir("target-reclaim-fenced-budget");
    let mut store = Store::open_in_memory().unwrap();
    let ids = (0..8)
        .map(|ordinal| seed_candidate(&mut store, fixture.path(), ordinal))
        .collect::<Vec<_>>();
    for ordinal in 0..8 {
        std::fs::create_dir_all(fixture.path().join(format!("sandbox-{ordinal}/target"))).unwrap();
    }
    // The four oldest rows are held by an enabled continuation wake.
    for owner in &ids[..4] {
        arm_enabled_resume_wake(&store, *owner);
    }
    for pressure in [false, true] {
        let page = store
            .preview_terminal_reclaim_page_with(2, pressure)
            .unwrap();
        let reached = page
            .candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>();
        assert!(
            !reached.is_empty() && reached.iter().all(|id| !ids[..4].contains(id)),
            "pressure={pressure}: eligible rows are reached behind the fenced ones: {page:?}"
        );
        let mut fenced = page
            .fenced
            .iter()
            .map(|fenced| {
                assert_eq!(fenced.consumer, "enabled_wake");
                fenced.candidate.session_id
            })
            .collect::<Vec<_>>();
        fenced.sort();
        assert_eq!(fenced, ids[..4].to_vec(), "pressure={pressure}");
    }
}

/// #3364: a finished worker's moot message-delivery watch does not pin its
/// build cache; the same watch on a worker that has not reported still does.
#[test]
fn finished_workers_message_watch_does_not_fence_its_target_3364() {
    use rsi_common::types::{ConversationEvent, EventType, Role};
    let fixture = disk_backed_tempdir("target-reclaim-moot-watch");
    let mut store = Store::open_in_memory().unwrap();
    let reviewer = seed_candidate(&mut store, fixture.path(), 0);
    let parent = seed_candidate(&mut store, fixture.path(), 1);
    let watched = Uuid::new_v4();
    store
        .conn
        .execute(
            "UPDATE sessions SET parent_id=?2 WHERE id=?1",
            params![reviewer.to_string(), parent.to_string()],
        )
        .unwrap();
    let custody = Uuid::from_u128(10_000);
    arm_message_watch(&store, reviewer, watched);
    let say = |sequence: i32, role: Role, content: &str| {
        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: reviewer,
                sequence,
                event_type: EventType::Message,
                role: Some(role),
                content: content.into(),
                tool_name: None,
                tool_input: None,
                created_at: Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .unwrap();
    };
    // Not reported: the watch can still resume the worker, so it fences.
    say(1, Role::Assistant, "still reviewing");
    assert_eq!(
        store.target_reclaim_live_consumer(custody, 1).unwrap(),
        Some("enabled_wake")
    );
    // Reported: the watch is retired on fire without a resume, so the
    // finished reviewer's target is eligible.
    say(2, Role::Assistant, "PIPELINE HANDOFF — REVIEW:");
    assert_eq!(
        store.target_reclaim_live_consumer(custody, 1).unwrap(),
        None
    );
    let page = store.preview_terminal_reclaim_page_with(4, true).unwrap();
    assert!(
        page.candidates
            .iter()
            .any(|candidate| candidate.session_id == reviewer),
        "{page:?}"
    );
    // Any other enabled wake of the finished worker still fences.
    arm_enabled_resume_wake(&store, reviewer);
    assert_eq!(
        store.target_reclaim_live_consumer(custody, 1).unwrap(),
        Some("enabled_wake")
    );
}

/// #582: a finished worker's terminal watch on its launcher (a session in
/// its parent chain) does not pin its build cache once its final handoff is
/// on record; a watch on anything else still does.
#[test]
fn finished_workers_watch_on_its_manager_does_not_fence_its_target_582() {
    use rsi_common::types::{
        ConversationEvent, EventType, Recurrence, Role, ScheduleSpec, ScheduledJob, WakeMode,
    };
    let fixture = disk_backed_tempdir("target-reclaim-manager-watch");
    let mut store = Store::open_in_memory().unwrap();
    let worker = seed_candidate(&mut store, fixture.path(), 0);
    let manager = seed_candidate(&mut store, fixture.path(), 1);
    store
        .conn
        .execute(
            "UPDATE sessions SET parent_id=?2 WHERE id=?1",
            params![worker.to_string(), manager.to_string()],
        )
        .unwrap();
    let custody = Uuid::from_u128(10_000);
    let arm_watch = |watched: Uuid| {
        let now = Utc::now();
        store
            .insert_scheduled_job(&ScheduledJob {
                id: Uuid::new_v4(),
                name: format!("terminal-watch-{watched}"),
                message: "watched session ended".into(),
                schedule: ScheduleSpec {
                    recurrence: Recurrence::Once,
                    anchor: now,
                },
                last_fired_at: None,
                next_fire_at: now,
                enabled: true,
                working_dir: None,
                provider: None,
                model: None,
                project_id: None,
                created_at: now,
                updated_at: now,
                wake_mode: WakeMode::OnTerminal(watched),
                wake_session_id: Some(worker),
            })
            .unwrap();
    };
    let say = |sequence: i32, content: &str| {
        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: worker,
                sequence,
                event_type: EventType::Message,
                role: Some(Role::Assistant),
                content: content.into(),
                tool_name: None,
                tool_input: None,
                created_at: Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .unwrap();
    };
    arm_watch(manager);
    // Not reported: the watch can still resume the worker, so it fences.
    say(1, "still working");
    assert_eq!(
        store.target_reclaim_live_consumer(custody, 1).unwrap(),
        Some("enabled_wake")
    );
    // Reported: the manager watch is moot, so the finished worker's target
    // is no longer fenced and the sweep reaches it.
    say(2, "PIPELINE HANDOFF — IMPLEMENTATION:");
    assert_eq!(
        store.target_reclaim_live_consumer(custody, 1).unwrap(),
        None
    );
    let page = store.preview_terminal_reclaim_page_with(4, true).unwrap();
    assert!(
        page.candidates
            .iter()
            .any(|candidate| candidate.session_id == worker),
        "{page:?}"
    );
    // A watch on something outside its parent chain still fences.
    arm_watch(Uuid::new_v4());
    assert_eq!(
        store.target_reclaim_live_consumer(custody, 1).unwrap(),
        Some("enabled_wake")
    );
}

#[test]
fn target_reclaim_pending_and_claimed_restart_intents_retain_target() {
    let fixture = disk_backed_tempdir("target-restart-intent");
    let mut store = Store::open_in_memory().unwrap();
    let owner = seed_candidate(&mut store, fixture.path(), 0);
    let custody = Uuid::from_u128(10_000);
    let invocation = Uuid::new_v4();
    store
        .conn
        .execute(
            "INSERT INTO model_invocations
         (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
          trigger_source,session_id,created_at)
         VALUES(?1,'session.launch','session','foreground','paid','admitted','running',
                'launch_session',?2,?3)",
            params![
                invocation.to_string(),
                owner.to_string(),
                Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
            ],
        )
        .unwrap();
    store
        .set_session_model_invocation(owner, Some(invocation))
        .unwrap();
    store
        .update_session_status(owner, SessionStatus::Running)
        .unwrap();
    let boot = Uuid::new_v4();
    assert!(store.record_restart_intent(owner, boot).unwrap());
    store.mark_restart_interrupt_sent(owner, boot).unwrap();
    store
        .update_session_status(owner, SessionStatus::Interrupted)
        .unwrap();
    assert_continuation_protects_target(&store, custody);
    let intent = store.next_restart_intent(None).unwrap().unwrap();
    assert!(store.claim_restart_intent(&intent, Uuid::new_v4()).unwrap());
    assert_continuation_protects_target(&store, custody);
    store
        .conn
        .execute(
            "UPDATE daemon_restart_intents SET state='failed' WHERE id=?1",
            [intent.id.to_string()],
        )
        .unwrap();
    let page = store.preview_terminal_reclaim_page_with(4, true).unwrap();
    assert_eq!(page.candidates.len(), 1);
    assert_eq!(page.candidates[0].session_id, owner);
}

#[test]
fn target_reclaim_live_job_fences_selection_and_preparation() {
    use rsi_common::agent_jobs::{BuildCommand, BuildJobParams, JobParams, JobWake};
    use rsid_store::store::agent_jobs::NewAgentJob;
    let fixture = disk_backed_tempdir("target-live-job");
    let mut store = Store::open_in_memory().unwrap();
    let owner = seed_candidate(&mut store, fixture.path(), 0);
    let custody = Uuid::from_u128(10_000);
    assert!(has_reclaim_target(&store, custody));
    let id = Uuid::new_v4();
    store
        .insert_agent_job(
            &NewAgentJob {
                id,
                owner_session_id: owner,
                project_id: None,
                name: None,
                params: JobParams::Build(BuildJobParams {
                    release_members: Vec::new(),
                    command: BuildCommand::Check,
                    package: None,
                    workspace: false,
                    all_targets: false,
                    release: false,
                    no_default_features: false,
                    features: Vec::new(),
                    shards: Vec::new(),
                    bins: Vec::new(),
                    cpu_quota_percent: None,
                    sha: None,
                }),
                // The job belongs to the owner even if it builds from a gate clone.
                cwd: fixture.path().join("gate").display().to_string(),
                unit_name: format!("rsi-test-{id}"),
                log_path: "/tmp/job.log".into(),
                status_path: "/tmp/job.status".into(),
                idempotency_key: None,
                wake: JobWake::None,
            },
            Utc::now(),
        )
        .unwrap();
    assert_continuation_protects_target(&store, custody);
    assert!(!has_reclaim_target(&store, custody));
    assert!(
        store
            .prepare_target_reclaim_intent(custody, 1, 1, 1)
            .is_err()
    );
    assert!(store.target_reclaim_intent(custody, 1).unwrap().is_none());
    // Reverse writer order: Prepared wins, so a new job cannot enter.
    let next_owner = seed_candidate(&mut store, fixture.path(), 1);
    let next_custody = Uuid::from_u128(10_001);
    store
        .prepare_target_reclaim_intent(next_custody, 1, 1, 2)
        .unwrap();
    let row = store.get_agent_job(id).unwrap().unwrap();
    let next_id = Uuid::new_v4();
    let mut next_job = NewAgentJob {
        id: next_id,
        owner_session_id: next_owner,
        project_id: None,
        name: None,
        params: row.job.params.clone(),
        cwd: fixture.path().join("sandbox-1").display().to_string(),
        unit_name: format!("rsi-test-{next_id}"),
        log_path: "/tmp/job2.log".into(),
        status_path: "/tmp/job2.status".into(),
        idempotency_key: None,
        wake: JobWake::None,
    };
    assert!(
        store
            .insert_agent_job(&next_job, Utc::now())
            .unwrap_err()
            .to_string()
            .contains("sandbox_reclaim_prepared")
    );
    // The other session's job is protected by cwd as well as owner id.
    next_job.owner_session_id = owner;
    assert!(store.insert_agent_job(&next_job, Utc::now()).is_err());
    assert!(store.get_agent_job(next_id).unwrap().is_none());
    let prepared = store
        .target_reclaim_intent(next_custody, 1)
        .unwrap()
        .unwrap();
    store.mark_target_reclaim_staged(&prepared).unwrap();
    assert!(store.insert_agent_job(&next_job, Utc::now()).is_ok());
}

#[test]
fn target_reclaim_sweep_clamps_future_observation_and_rejects_non_rfc3339_cursor() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-clock");
    let mut store = Store::open_in_memory().unwrap();
    seed_candidate(&mut store, fixture.path(), 0);
    seed_candidate(&mut store, fixture.path(), 1);
    seed_candidate(&mut store, fixture.path(), 2);
    let first = store.reserve_terminal_reclaim_page(1).unwrap();
    let second_key = TerminalReclaimSweepKey {
        updated_at: "2026-09-13T12:01:00+00:00".into(),
        session_id: Uuid::from_u128(2),
    };
    let future = "2999-01-01T00:00:00.000000000Z";
    store
        .conn
        .execute(
            "UPDATE sandbox_reclaim_sweeps
             SET after_updated_at=?1,after_session_id=?2,updated_at=?3
             WHERE sweep_id=1",
            params![
                second_key.updated_at,
                second_key.session_id.to_string(),
                future
            ],
        )
        .unwrap();

    let third = store.reserve_terminal_reclaim_page(1).unwrap();
    assert_eq!(third.candidates[0].session_id, Uuid::from_u128(3));
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT updated_at FROM sandbox_reclaim_sweeps WHERE sweep_id=1",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        future
    );
    assert!(
        store
            .reserve_terminal_reclaim_page(1)
            .unwrap()
            .evidence
            .wrapped
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT updated_at FROM sandbox_reclaim_sweeps WHERE sweep_id=1",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        future
    );

    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT rsi_rfc3339_is_valid(?1)",
                [second_key.updated_at],
                |row| { row.get::<_, i64>(0) }
            )
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT rsi_rfc3339_is_valid('2026-09-13 12:00:00.123456')",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert!(first.evidence.upper_bound.is_some());
}

#[test]
fn target_reclaim_sweep_limits_and_catalog_indexes_are_bounded() {
    let store = Store::open_in_memory().unwrap();
    assert!(store.preview_terminal_reclaim_page(0).is_err());
    assert!(
        store
            .reserve_terminal_reclaim_page(MAX_PAGE_SIZE + 1)
            .is_err()
    );
    let plan = store
        .conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT id,updated_at FROM sessions
             WHERE status IN ('Completed','Failed','Interrupted','Archived','Deleted')
             ORDER BY updated_at,id LIMIT 32",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join(" ");
    assert!(
        plan.contains("idx_sessions_terminal_reclaim_page_v119"),
        "terminal sweep must use bounded page index: {plan}"
    );

    for (sql, parameters) in [
        (
            SELECT_TERMINAL_KEYS_FROM_START_SQL,
            params![
                "2026-09-13T12:00:02+00:00",
                Uuid::from_u128(3).to_string(),
                32_i64
            ],
        ),
        (
            SELECT_TERMINAL_KEYS_AFTER_SQL,
            params![
                "2026-09-13T12:00:00+00:00",
                Uuid::from_u128(1).to_string(),
                "2026-09-13T12:00:02+00:00",
                Uuid::from_u128(3).to_string(),
                32_i64
            ],
        ),
    ] {
        let query_plan = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(parameters, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join(" ");
        assert!(
            query_plan
                .starts_with("SEARCH r USING INDEX idx_sandbox_custody_roots_state (state=?)")
                && query_plan.contains("SEARCH s USING")
                && !query_plan.contains("SCAN"),
            "production terminal page must be driven by live custody roots: {query_plan}"
        );
    }

    let lookup_plan = store
        .conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {SELECT_CANDIDATE_FOR_KEY_SQL}"
        ))
        .unwrap()
        .query_map(
            params![Uuid::from_u128(1).to_string(), "2026-09-13T12:00:00+00:00"],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join(" ");
    assert!(
        lookup_plan.contains("sqlite_autoindex_sandbox_custody_roots_3 (owner_session_id=?)")
            && (lookup_plan
                .contains("idx_sessions_sandbox_custody_id_id (sandbox_custody_id=? AND id=?)")
                || lookup_plan
                    .contains("idx_swc_v120_custody_participants (sandbox_custody_id=? AND id=?)"))
            && !lookup_plan.contains("SCAN"),
        "custody lookup must use bounded custody indexes: {lookup_plan}"
    );
}

#[test]
fn target_reclaim_sweep_write_contention_is_bounded_and_restores_timeout() {
    let fixture = disk_backed_tempdir("target-reclaim-sweep-busy");
    let database = fixture.path().join("reclaim.db");
    let mut store = Store::open_test_fixture(&database).unwrap();
    seed_candidate(&mut store, fixture.path(), 0);
    let blocker = Connection::open(&database).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

    let started = std::time::Instant::now();
    let error = store
        .reserve_terminal_reclaim_page(1)
        .expect_err("competing writer must return bounded contention");
    assert!(
        matches!(
            error,
            DaemonError::Database(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::DatabaseBusy
                        | rusqlite::ErrorCode::DatabaseLocked
                )
        ),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "sweep contention exceeded bounded wait: {:?}",
        started.elapsed()
    );
    assert_eq!(
        store
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u64>(0))
            .unwrap(),
        10_000
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT cycle,after_updated_at FROM sandbox_reclaim_sweeps WHERE sweep_id=1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .unwrap(),
        (0, None)
    );

    blocker.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        store
            .reserve_terminal_reclaim_page(1)
            .unwrap()
            .candidates
            .len(),
        1
    );
}
