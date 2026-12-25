use super::*;

fn entry(commit: char, project: u128) -> NewQueueEntry {
    NewQueueEntry {
        project_id: Some(Uuid::from_u128(project)),
        repo_path: format!("/sandboxes/{commit}"),
        source_commit: commit.to_string().repeat(40),
        source_session_id: Uuid::new_v4(),
        owner_epic_id: None,
        binding: RollingQueueBinding::Unbound,
        work_key: None,
        migration_version: None,
        hot_files: Vec::new(),
        test_filters: Vec::new(),
        fixes_tests: Vec::new(),
        idempotency_key: format!("docs-turn-{commit}"),
    }
}

const CODE: DocsTurnSeat = DocsTurnSeat {
    docs_only: false,
    touches_docs_tree: false,
};
const DOCS: DocsTurnSeat = DocsTurnSeat {
    docs_only: true,
    touches_docs_tree: true,
};
const CODE_AND_NOTE: DocsTurnSeat = DocsTurnSeat {
    docs_only: false,
    touches_docs_tree: true,
};

fn one_repository(_: &str) -> String {
    "git:/repo".to_owned()
}

fn letters(batch: &ClaimedQueueBatch) -> Vec<String> {
    batch
        .entries
        .iter()
        .map(|entry| entry.source_commit[..1].to_owned())
        .collect()
}

fn seats() -> Vec<(char, DocsTurnSeat)> {
    vec![
        ('a', CODE),
        ('b', DOCS),
        ('c', DOCS),
        ('d', CODE),
        ('e', CODE_AND_NOTE),
    ]
}

fn docs_turn(store: &Store, max: usize) -> Option<ClaimedQueueBatch> {
    turn_with(store, max, &seats())
}

fn turn_with(
    store: &Store,
    max: usize,
    seats: &[(char, DocsTurnSeat)],
) -> Option<ClaimedQueueBatch> {
    store
        .claim_rolling_queue_docs_turn(
            Utc::now(),
            max,
            &"f".repeat(40),
            &one_repository,
            &|source| {
                let letter = source.chars().next()?;
                seats
                    .iter()
                    .find_map(|(key, seat)| (*key == letter).then_some(seat))
            },
        )
        .unwrap()
}
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn one_bounded_docs_batch_opens_only_while_nothing_gates_7942() {
    let store = Store::open_in_memory().unwrap();
    for commit in ['a', 'b', 'c'] {
        store
            .enqueue_rolling_queue_source(&entry(commit, 0x7942), Utc::now())
            .unwrap();
    }
    let turn = docs_turn(&store, 1).expect("b takes the turn past code a");
    assert_eq!(letters(&turn), ["b"]);
    assert!(turn.docs_turn && !turn.parallel_lane);
    assert!(store.rolling_queue_last_batch_was_docs_turn().unwrap());
    assert!(docs_turn(&store, 4).is_none(), "one turn at a time");
    assert_eq!(store.rolling_queue_docs_turn_window(8).unwrap(), None);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn no_code_lane_opens_beside_a_docs_turn_7942() {
    let store = Store::open_in_memory().unwrap();
    for commit in ['a', 'b', 'd'] {
        store
            .enqueue_rolling_queue_source(&entry(commit, 0x7942), Utc::now())
            .unwrap();
    }
    assert_eq!(letters(&docs_turn(&store, 4).unwrap()), ["b"]);
    let docs = LaneFootprint {
        packages: Some(BTreeSet::new()),
        paths: vec!["thoughts/shared/notes/b.md".into()],
    };
    let code = LaneFootprint {
        packages: Some(BTreeSet::from(["rsi".to_owned()])),
        paths: vec!["crates/rsi/src/app.rs".into()],
    };
    let footprint = |source: &str| match source.as_bytes().first() {
        Some(b'b') => Some(&docs),
        Some(b'a' | b'd') => Some(&code),
        _ => None,
    };
    assert!(
        store
            .claim_rolling_queue_batch_lanes(Utc::now(), 4, &one_repository, &footprint)
            .unwrap()
            .is_none()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_turn_never_passes_an_entry_of_another_project_7942() {
    let store = Store::open_in_memory().unwrap();
    store
        .enqueue_rolling_queue_source(&entry('a', 0x5084), Utc::now())
        .unwrap();
    store
        .enqueue_rolling_queue_source(&entry('b', 0x7942), Utc::now())
        .unwrap();
    assert!(docs_turn(&store, 4).is_none());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn each_member_passes_only_earlier_entries_outside_the_docs_tree_7942() {
    let store = Store::open_in_memory().unwrap();
    for commit in ['a', 'b', 'c', 'd'] {
        store
            .enqueue_rolling_queue_source(&entry(commit, 0x7942), Utc::now())
            .unwrap();
    }
    let turn = docs_turn(&store, 4).expect("b and c pass code a");
    assert_eq!(letters(&turn), ["b", "c"]);
    assert_eq!(turn.docs_turn_passed, ["a".repeat(40)]);

    let store = Store::open_in_memory().unwrap();
    for commit in ['a', 'b', 'e', 'c'] {
        store
            .enqueue_rolling_queue_source(&entry(commit, 0x7942), Utc::now())
            .unwrap();
    }
    let turn = docs_turn(&store, 4).expect("b passes code a");
    assert_eq!(letters(&turn), ["b"]);
    assert_eq!(turn.docs_turn_passed, ["a".repeat(40)]);

    let store = Store::open_in_memory().unwrap();
    for commit in ['e', 'b'] {
        store
            .enqueue_rolling_queue_source(&entry(commit, 0x7942), Utc::now())
            .unwrap();
    }
    assert!(docs_turn(&store, 4).is_none());
    let unknown = vec![('b', DOCS)];
    assert!(turn_with(&store, 4, &unknown).is_none());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn an_entry_a_restart_requeued_from_a_docs_turn_never_takes_another_7942() {
    let store = Store::open_in_memory().unwrap();
    for commit in ['a', 'b', 'c'] {
        store
            .enqueue_rolling_queue_source(&entry(commit, 0x7942), Utc::now())
            .unwrap();
    }
    let turn = docs_turn(&store, 1).unwrap();
    assert_eq!(letters(&turn), ["b"]);
    assert!(store.rolling_queue_docs_turn_gating().unwrap());
    let b = turn.entries[0].id;
    assert!(
        store
            .requeue_gating_rolling_queue_entry_after_restart(b, Utc::now(), None)
            .unwrap()
    );
    let window = store.rolling_queue_docs_turn_window(8).unwrap().unwrap();
    let eligible: Vec<(String, bool)> = window
        .into_iter()
        .map(|candidate| (candidate.source[..1].to_owned(), candidate.eligible))
        .collect();
    assert_eq!(
        eligible,
        [("a".into(), true), ("b".into(), false), ("c".into(), true)]
    );
    assert!(
        docs_turn(&store, 4).is_none(),
        "c never passes the returned note, which takes ordinary admission"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_held_docs_turn_shows_its_typed_reason_on_the_gating_entry_until_released_7942() {
    use crate::store::manager_coordinator::tests::fixture;
    let store = Store::open_in_memory().unwrap();
    let (config, _) = fixture(&store, Default::default());
    let seat = config.current_session_id.unwrap();
    for commit in ['a', 'b'] {
        let mut new = entry(commit, 0);
        new.project_id = Some(config.project_id);
        store
            .enqueue_rolling_queue_source(&new, Utc::now())
            .unwrap();
    }
    let b = docs_turn(&store, 1).unwrap().entries[0].id;
    assert!(GATING_TURN_ENTRIES.contains(DOCS_TURN_TAKEN));
    let detail = "held_reason=docs_turn_inherited_lander_unknown unit=rsi-lander-7942.scope";
    assert_eq!(
        store
            .hold_rolling_queue_docs_turn(detail, Utc::now())
            .unwrap(),
        [b]
    );
    assert!(
        store
            .hold_rolling_queue_docs_turn(detail, Utc::now())
            .unwrap()
            .is_empty(),
        "an unchanged reason is recorded once"
    );
    let listed = store
        .list_rolling_queue_for_agent(seat, &AgentListRollingQueueRequestV1::default())
        .unwrap()
        .0;
    let held = listed.iter().find(|row| row.id == b).unwrap();
    assert_eq!(held.state, RollingQueueEntryState::Gating);
    let shown = held.outcome.as_ref().unwrap().detail.clone().unwrap();
    assert!(
        shown.starts_with(detail) && shown.contains(" since="),
        "{shown}"
    );
    let queued = listed.iter().find(|row| row.id != b).unwrap();
    assert_eq!(queued.state, RollingQueueEntryState::Queued);
    let mut board = store.list_rolling_queue_entries(None, 10).unwrap();
    store
        .overlay_rolling_queue_docs_turn_holds(&mut board)
        .unwrap();
    let on_board = board.iter().find(|(row, _)| row.id == b).unwrap();
    assert_eq!(
        on_board.0.outcome.as_ref().unwrap().detail.as_deref(),
        Some(shown.as_str())
    );
    let holds = store.rolling_queue_docs_turn_holds().unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].project_id, Some(config.project_id));

    assert_eq!(
        store
            .release_rolling_queue_docs_turn_hold(Utc::now())
            .unwrap(),
        [b]
    );
    assert!(store.rolling_queue_docs_turn_holds().unwrap().is_empty());
    let listed = store
        .list_rolling_queue_for_agent(seat, &AgentListRollingQueueRequestV1::default())
        .unwrap()
        .0;
    let released = listed.iter().find(|row| row.id == b).unwrap();
    assert_eq!(released.state, RollingQueueEntryState::Gating);
    assert!(released.outcome.is_none());
}
