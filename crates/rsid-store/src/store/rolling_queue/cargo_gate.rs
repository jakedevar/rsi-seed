//! #4452 S2: tests of the store side of a `generic_cargo` queue entry: the
//! `gate` and `cargo_selection_json` columns the shared insert
//! ([`Store::enqueue_rolling_queue_source_gated`]) writes under
//! [`RollingQueueEntryV1::gate_refusal`], and the end of a deriving entry
//! ([`Store::record_generic_cargo_selection`]).

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    use super::super::*;
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    use rsi_common::rolling_queue::QUEUE_FILTER_DERIVATION_FAILED;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn new_entry(session: Uuid, commit: char, key: &str) -> NewQueueEntry {
        NewQueueEntry {
            project_id: Some(Uuid::from_u128(0x4504)),
            repo_path: "/tmp/generic".into(),
            source_commit: commit.to_string().repeat(40),
            source_session_id: session,
            owner_epic_id: None,
            binding: RollingQueueBinding::Unbound,
            work_key: None,
            migration_version: None,
            hot_files: Vec::new(),
            test_filters: Vec::new(),
            fixes_tests: Vec::new(),
            idempotency_key: key.into(),
        }
    }

    /// An ordinary RSI entry, as every enqueue path records it today.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn rsi_entry(session: Uuid, commit: char, key: &str) -> NewQueueEntry {
        NewQueueEntry {
            test_filters: vec!["rsid=rolling_queue".into()],
            ..new_entry(session, commit, key)
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn selection(commit: char) -> CargoPackageSelectionV1 {
        CargoPackageSelectionV1 {
            base: "0".repeat(40),
            head: commit.to_string().repeat(40),
            packages: vec!["cli".into(), "core".into()],
            all_members: false,
            global_paths: Vec::new(),
            tool_sha256: "e".repeat(64),
        }
    }

    /// A `generic_cargo` entry recorded with `selection`, or deriving.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn enqueue_generic(
        store: &Store,
        new: &NewQueueEntry,
        selection: Option<&CargoPackageSelectionV1>,
    ) -> Result<(RollingQueueEntryV1, bool)> {
        store.enqueue_rolling_queue_source_gated(
            new,
            None,
            None,
            selection.is_none(),
            None,
            &[],
            None,
            false,
            RollingQueueGate::GenericCargo,
            selection,
            Utc::now(),
        )
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn entry_count(store: &Store) -> i64 {
        store
            .conn
            .query_row("SELECT COUNT(*) FROM rolling_queue_entries", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn refusal(error: DaemonError) -> String {
        match error {
            DaemonError::InvalidParam(text) => text,
            other => panic!("not a refusal: {other:?}"),
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn queue_gate_migration_upgrades_existing_entries_to_rsi_and_replays_the_catalog() {
        let version = crate::store::tests::QUEUE_GATE_SCHEMA_VERSION;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("queue-gate-upgrade.sqlite");
        let store = Store::open_test_fixture(&path).unwrap();
        let legacy = rsi_entry(Uuid::new_v4(), 'a', "legacy");
        let before = store
            .enqueue_rolling_queue_source(&legacy, Utc::now())
            .unwrap()
            .0;
        crate::store::tests::rewind_post_v121_tail_to(&store.conn, version - 1);
        let columns: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('rolling_queue_entries') \
                 WHERE name IN ('gate','cargo_selection_json')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(columns, 0, "the rewind removed the V{version} columns");
        let catalog = crate::store::catalog_sql_by_name(&store.conn);
        drop(store);

        let store = Store::open(&path).unwrap();
        let upgraded = store.get_rolling_queue_entry(before.id).unwrap().unwrap();
        assert_eq!(
            upgraded, before,
            "an existing entry reads exactly as before"
        );
        assert_eq!(upgraded.gate, RollingQueueGate::Rsi);
        assert_eq!(upgraded.cargo_selection, None);
        let stored: (String, Option<String>) = store
            .conn
            .query_row(
                "SELECT gate, cargo_selection_json FROM rolling_queue_entries WHERE id=?1",
                [before.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, ("rsi".to_owned(), None));
        crate::store::assert_catalog_preserved_across_replay(&catalog, &store.conn, version - 1);

        let generic = new_entry(legacy.source_session_id, 'b', "generic");
        let recorded = enqueue_generic(&store, &generic, Some(&selection('b')))
            .unwrap()
            .0;
        drop(store);
        let reopened = Store::open(&path).unwrap();
        let read = reopened
            .get_rolling_queue_entry(recorded.id)
            .unwrap()
            .unwrap();
        assert_eq!(read.gate, RollingQueueGate::GenericCargo);
        assert_eq!(read.cargo_selection, Some(selection('b')));
        assert_eq!(read.test_filters, Vec::<String>::new());
        assert_eq!(read.filters_state, None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_schema_refuses_a_selection_on_an_rsi_row_and_an_unknown_gate() {
        let store = Store::open_in_memory().unwrap();
        let rsi = store
            .enqueue_rolling_queue_source(&rsi_entry(Uuid::new_v4(), 'a', "rsi"), Utc::now())
            .unwrap()
            .0;
        let selection_json = serde_json::to_string(&selection('a')).unwrap();
        assert!(
            store
                .conn
                .execute(
                    "UPDATE rolling_queue_entries SET cargo_selection_json=?2 WHERE id=?1",
                    params![rsi.id.to_string(), selection_json],
                )
                .is_err(),
            "the CHECK keeps a selection off an rsi row"
        );
        assert!(
            store
                .conn
                .execute(
                    "UPDATE rolling_queue_entries SET gate='cargo' WHERE id=?1",
                    [rsi.id.to_string()],
                )
                .is_err()
        );
        assert!(
            store
                .conn
                .execute(
                    "UPDATE rolling_queue_entries SET gate='generic_cargo', cargo_selection_json='{' WHERE id=?1",
                    [rsi.id.to_string()],
                )
                .is_err(),
            "the selection is valid JSON"
        );
        assert_eq!(store.get_rolling_queue_entry(rsi.id).unwrap().unwrap(), rsi);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_store_refuses_each_breach_of_the_gate_rule_and_records_nothing() {
        let store = Store::open_in_memory().unwrap();
        let owner = Uuid::new_v4();
        let filtered = NewQueueEntry {
            test_filters: vec!["rsid=rolling_queue".into()],
            ..new_entry(owner, 'a', "filtered")
        };
        let claims = NewQueueEntry {
            fixes_tests: vec!["core::tests::red".into()],
            ..new_entry(owner, 'b', "claims")
        };
        let cases: Vec<(&str, Result<(RollingQueueEntryV1, bool)>)> = vec![
            (
                "filters-unsupported",
                enqueue_generic(&store, &filtered, Some(&selection('a'))),
            ),
            (
                "filters-unsupported",
                enqueue_generic(&store, &claims, Some(&selection('b'))),
            ),
            (
                "filters-unsupported",
                store.enqueue_rolling_queue_source_gated(
                    &new_entry(owner, 'c', "derived"),
                    None,
                    None,
                    false,
                    None,
                    &["rsid=rolling_queue".to_owned()],
                    None,
                    false,
                    RollingQueueGate::GenericCargo,
                    Some(&selection('c')),
                    Utc::now(),
                ),
            ),
            (
                "either deriving",
                store.enqueue_rolling_queue_source_gated(
                    &new_entry(owner, 'd', "neither"),
                    None,
                    None,
                    false,
                    None,
                    &[],
                    None,
                    false,
                    RollingQueueGate::GenericCargo,
                    None,
                    Utc::now(),
                ),
            ),
            (
                "either deriving",
                store.enqueue_rolling_queue_source_gated(
                    &new_entry(owner, 'e', "both"),
                    None,
                    None,
                    true,
                    None,
                    &[],
                    None,
                    false,
                    RollingQueueGate::GenericCargo,
                    Some(&selection('e')),
                    Utc::now(),
                ),
            ),
            (
                "head",
                enqueue_generic(
                    &store,
                    &new_entry(owner, 'f', "other-head"),
                    Some(&selection('9')),
                ),
            ),
            (
                "tool_sha256",
                enqueue_generic(
                    &store,
                    &new_entry(owner, '1', "malformed"),
                    Some(&CargoPackageSelectionV1 {
                        tool_sha256: String::new(),
                        ..selection('1')
                    }),
                ),
            ),
            (
                "rsi entry",
                store.enqueue_rolling_queue_source_gated(
                    &new_entry(owner, '2', "rsi-selection"),
                    None,
                    None,
                    false,
                    None,
                    &[],
                    None,
                    false,
                    RollingQueueGate::Rsi,
                    Some(&selection('2')),
                    Utc::now(),
                ),
            ),
        ];
        for (needle, outcome) in cases {
            let error = outcome.unwrap_err();
            // The schema CHECK refuses an rsi row with a selection first.
            if needle == "rsi entry" && !matches!(error, DaemonError::InvalidParam(_)) {
                continue;
            }
            let text = refusal(error);
            if needle == "filters-unsupported" {
                assert!(
                    text.starts_with(
                        rsi_common::rolling_queue::QUEUE_GENERIC_CARGO_FILTERS_UNSUPPORTED
                    ),
                    "{text}"
                );
                continue;
            }
            assert!(
                text.starts_with(QUEUE_INVALID_REQUEST) && text.contains(needle),
                "{needle}: {text}"
            );
        }
        assert_eq!(entry_count(&store), 0, "no breach recorded an entry");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_deriving_generic_entry_records_its_selection_once_and_keeps_its_markers() {
        // record_generic_cargo_selection names the deriving marker as an SQL literal.
        assert_eq!(
            rsi_common::rolling_queue::FILTERS_DERIVING_MARKER,
            "filters_state=deriving"
        );
        let store = Store::open_in_memory().unwrap();
        let owner = Uuid::new_v4();
        let new = new_entry(owner, 'a', "deriving");
        let (deriving, _) = store
            .enqueue_rolling_queue_source_gated(
                &new,
                None,
                None,
                true,
                None,
                &[],
                Some(&ExpediteAdmission {
                    reason: "manager".into(),
                    automatic: false,
                }),
                false,
                RollingQueueGate::GenericCargo,
                None,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(deriving.gate, RollingQueueGate::GenericCargo);
        assert_eq!(deriving.filters_state, Some(QueueFiltersState::Deriving));
        assert_eq!(deriving.cargo_selection, None);
        assert!(
            store
                .rolling_queue_entries_deriving_filters()
                .unwrap()
                .iter()
                .any(|(id, _, _)| *id == deriving.id),
            "the background sweep re-attaches a deriving generic entry"
        );
        // The RSI writers never touch it: their CAS reads only `rsi` rows.
        assert!(
            !store
                .finish_rolling_queue_filter_derivation(deriving.id, &["rsid=x".into()])
                .unwrap()
        );
        assert!(
            !store
                .mark_rolling_queue_filters_lander_selects(deriving.id, true)
                .unwrap()
        );
        let untouched = store.get_rolling_queue_entry(deriving.id).unwrap().unwrap();
        assert_eq!(untouched.filters_state, Some(QueueFiltersState::Deriving));
        assert_eq!(untouched.test_filters, Vec::<String>::new());
        // A CAS on the source commit.
        assert!(
            !store
                .record_generic_cargo_selection(deriving.id, &"f".repeat(40), &selection('f'))
                .unwrap()
        );
        // A selection for another head writes nothing.
        assert!(
            !store
                .record_generic_cargo_selection(deriving.id, &new.source_commit, &selection('f'))
                .unwrap()
        );
        assert_eq!(
            store.get_rolling_queue_entry(deriving.id).unwrap().unwrap(),
            deriving
        );
        assert!(
            store
                .record_generic_cargo_selection(deriving.id, &new.source_commit, &selection('a'))
                .unwrap()
        );
        let recorded = store.get_rolling_queue_entry(deriving.id).unwrap().unwrap();
        assert_eq!(recorded.cargo_selection, Some(selection('a')));
        assert_eq!(recorded.filters_state, None);
        assert_eq!(recorded.expedite_reason.as_deref(), Some("manager"));
        assert_eq!(recorded.test_filters, Vec::<String>::new());
        assert!(
            !store
                .record_generic_cargo_selection(deriving.id, &new.source_commit, &selection('a'))
                .unwrap(),
            "a second record is a no-op"
        );
        assert!(
            !store
                .rolling_queue_entries_deriving_filters()
                .unwrap()
                .iter()
                .any(|(id, _, _)| *id == deriving.id)
        );
        // An rsi deriving entry is never given a Cargo selection.
        let (rsi, _) = store
            .enqueue_rolling_queue_source_deriving(
                &rsi_entry(owner, 'c', "rsi-deriving"),
                None,
                None,
                Utc::now(),
            )
            .unwrap();
        assert!(
            !store
                .record_generic_cargo_selection(rsi.id, &rsi.source_commit, &selection('c'))
                .unwrap()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_failed_generic_derivation_settles_the_entry_refused_once() {
        let store = Store::open_in_memory().unwrap();
        let (deriving, _) =
            enqueue_generic(&store, &new_entry(Uuid::new_v4(), 'a', "k"), None).unwrap();
        let wake = store
            .refuse_rolling_queue_filter_derivation(
                deriving.id,
                QUEUE_FILTER_DERIVATION_FAILED,
                "no trusted seed-repo-guard is installed",
                Utc::now(),
            )
            .unwrap();
        assert!(wake.is_some());
        let settled = store.get_rolling_queue_entry(deriving.id).unwrap().unwrap();
        assert_eq!(settled.state, RollingQueueEntryState::Refused);
        assert_eq!(
            settled.outcome.unwrap().refusal.as_deref(),
            Some(QUEUE_FILTER_DERIVATION_FAILED)
        );
        assert_eq!(settled.gate, RollingQueueGate::GenericCargo);
        assert!(
            !store
                .record_generic_cargo_selection(
                    deriving.id,
                    &deriving.source_commit,
                    &selection('a')
                )
                .unwrap(),
            "a settled entry is never recorded"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_gate_is_part_of_the_replay_identity_and_the_list_names_the_selection() {
        let store = Store::open_in_memory().unwrap();
        let owner = Uuid::new_v4();
        let new = new_entry(owner, 'a', "same-key");
        let (generic, replayed) = enqueue_generic(&store, &new, Some(&selection('a'))).unwrap();
        assert!(!replayed);
        let (again, replayed) = enqueue_generic(&store, &new, Some(&selection('a'))).unwrap();
        assert!(replayed);
        assert_eq!(again, generic);
        assert_eq!(
            refusal(
                store
                    .enqueue_rolling_queue_source(&new, Utc::now())
                    .unwrap_err()
            ),
            "queue_idempotency_conflict"
        );
        let rsi = store
            .enqueue_rolling_queue_source(&rsi_entry(owner, 'b', "rsi"), Utc::now())
            .unwrap()
            .0;
        let listed = store
            .list_rolling_queue_for_agent(
                owner,
                &AgentListRollingQueueRequestV1 {
                    fields: Some(rsi_common::rolling_queue::RollingQueueFieldsV1::Full),
                    limit: Some(10),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
        let view = |id: Uuid| listed.iter().find(|entry| entry.id == id).unwrap().clone();
        let generic_view = view(generic.id);
        assert_eq!(generic_view.gate, RollingQueueGate::GenericCargo);
        let summary = generic_view.cargo_selection.clone().unwrap();
        assert_eq!(summary.package_count, 2);
        assert_eq!(summary.packages, vec!["cli".to_owned(), "core".to_owned()]);
        let json = serde_json::to_value(&generic_view).unwrap();
        assert_eq!(json["gate"], "generic_cargo");
        assert_eq!(json["cargo_selection"]["package_count"], 2);
        let rsi_json = serde_json::to_value(view(rsi.id)).unwrap();
        assert!(
            rsi_json.get("gate").is_none() && rsi_json.get("cargo_selection").is_none(),
            "an rsi row lists as before: {rsi_json}"
        );
        assert_eq!(
            serde_json::to_value(&rsi).unwrap()["gate"],
            "rsi",
            "the full entry names its gate"
        );
    }

    /// #4452 S5 (D10): the generic lander gate takes one source, so a
    /// `generic_cargo` entry is claimed alone: as the head nothing joins it,
    /// behind an RSI head it ends that batch, and it never opens a lane beside
    /// a gating batch nor lets one open beside it.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_generic_cargo_entry_is_claimed_alone_and_never_in_a_lane() {
        let store = Store::open_in_memory().unwrap();
        let owner = Uuid::new_v4();
        let generic = enqueue_generic(&store, &new_entry(owner, 'a', "g1"), Some(&selection('a')))
            .unwrap()
            .0;
        let rsi = store
            .enqueue_rolling_queue_source(&rsi_entry(owner, 'b', "r1"), Utc::now())
            .unwrap()
            .0;
        let second = enqueue_generic(&store, &new_entry(owner, 'c', "g2"), Some(&selection('c')))
            .unwrap()
            .0;
        let ids = |batch: Option<ClaimedQueueBatch>| -> Vec<Uuid> {
            batch
                .unwrap()
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect()
        };
        let empty = LaneFootprint {
            packages: Some(BTreeSet::new()),
            paths: Vec::new(),
        };
        let lane = |store: &Store| {
            store
                .claim_rolling_queue_batch_lanes(Utc::now(), 8, &|path| path.to_owned(), &|_| {
                    Some(&empty)
                })
                .unwrap()
        };
        assert_eq!(
            ids(store.claim_rolling_queue_batch(Utc::now(), 8).unwrap()),
            vec![generic.id]
        );
        assert!(
            lane(&store).is_none(),
            "no lane opens beside a gating generic entry"
        );
        settle_published(&store, &[generic.id]);
        let core = LaneFootprint {
            packages: Some(BTreeSet::from(["core".to_owned()])),
            paths: Vec::new(),
        };
        let batch = store
            .claim_rolling_queue_batch_lanes(Utc::now(), 8, &|path| path.to_owned(), &|_| {
                Some(&core)
            })
            .unwrap();
        assert_eq!(
            ids(batch),
            vec![rsi.id],
            "the generic entry behind ends the batch"
        );
        assert!(lane(&store).is_none(), "a generic entry never joins a lane");
        settle_published(&store, &[rsi.id]);
        assert_eq!(
            ids(store.claim_rolling_queue_batch(Utc::now(), 8).unwrap()),
            vec![second.id]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn settle_published(store: &Store, ids: &[Uuid]) {
        let settled: Vec<_> = ids
            .iter()
            .map(|id| {
                (
                    *id,
                    RollingQueueEntryState::Published,
                    RollingQueueOutcome {
                        landed_sha: Some("9".repeat(40)),
                        ..RollingQueueOutcome::default()
                    },
                )
            })
            .collect();
        store
            .settle_rolling_queue_entries(&settled, Utc::now())
            .unwrap();
    }
}
