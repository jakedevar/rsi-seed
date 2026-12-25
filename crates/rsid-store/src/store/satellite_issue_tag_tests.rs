//! #1058 (hub #7194): tests of the hub Issue link gate on an ENQUEUE report
//! (`rsid_config::store_support::satellite_issue_tag`, called by
//! `insert_enqueue_intake`) and of the snapshot renderer it trusts
//! (`render_issue_ref`, `rsi_common::satellite_issue_snapshot`), on a real Store.

use super::Store;
use uuid::Uuid;

/// A registered satellite peer labelled `label` (shared with the landing tests).
pub(crate) fn register_test_peer(store: &Store, label: &str) -> Uuid {
    use rsi_common::satellite::{
        SatellitePeerConfigV1, SatellitePutPeerRequestV1, SatelliteUuidV1,
    };
    let peer = Uuid::new_v4();
    store
        .put_satellite_peer(
            &SatellitePutPeerRequestV1 {
                expected_registry_revision: store.satellite_registry_revision().unwrap(),
                peer: SatellitePeerConfigV1 {
                    peer_id: SatelliteUuidV1(peer),
                    label: label.into(),
                    expected_installation_id: Some(SatelliteUuidV1(Uuid::new_v4())),
                    enabled: true,
                    read_enabled: true,
                    dispatch_enabled: true,
                },
                repair_quarantine: false,
            },
            std::path::Path::new("/tmp/satellites"),
        )
        .unwrap();
    peer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::satellite_dispatch::render_issue_ref;
    use chrono::Utc;
    use rsi_common::satellite::SatelliteUuidV1;
    use rsi_common::satellite_dispatch::{
        AgentSendSatelliteMessageRequestV1, SATELLITE_ISSUE_SNAPSHOT_FENCE,
    };
    use rsi_common::satellite_intake::{
        DroppedIssueClaimV1, IntakeStateV1, IssueTagDropV1, IssueTagDropsV1, parse_enqueue_claim,
    };
    use rsi_common::satellite_issue_snapshot::{SNAPSHOT_HEADER_OPEN, snapshot_issue_numbers};
    use rsi_common::types::{Issue, IssueStatus, NewIssue};
    use rsid_config::store_support::satellite_issue_tag::{IssueTagVerdict, issue_tag_verdict};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const LABEL: &str = "arch-laptop";

    struct World {
        store: Store,
        project: Uuid,
        manager: Uuid,
        peer: Uuid,
        remote: Uuid,
    }

    fn project(store: &Store, name: &str) -> Uuid {
        let project = rsi_common::types::Project {
            id: Uuid::new_v4(),
            name: name.into(),
            path: None,
            description: None,
            color: rsi_common::types::Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.insert_project(&project).unwrap();
        project.id
    }

    /// An appointed manager of `project` holding issue-coordinate authority.
    fn manager(store: &Store, project: Uuid) -> Uuid {
        use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
        use rsi_common::harness_manager_v2::{
            ConfigureHarnessManagerPolicyRequestV2, ManagerCapabilityV2, ManagerPolicyV2,
        };
        let mut seat = crate::store::tests::make_test_session();
        seat.project_id = Some(project);
        seat.session_kind = rsi_common::types::SessionKind::Standard;
        seat.status = rsi_common::SessionStatus::Running;
        store.insert_session(&seat).unwrap();
        let scope = store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                group_ids: Vec::new(),
                project_id: project,
                session_id: seat.id,
                epic_ids: None,
                expected_row_version: 0,
            })
            .unwrap();
        let policy_version = store
            .get_harness_manager_policy(project)
            .unwrap()
            .map_or(0, |policy| policy.row_version);
        store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: project,
                expected_scope_version: scope.row_version,
                expected_policy_version: policy_version,
                idempotency_key: "issue-tag-manager".into(),
                policy: ManagerPolicyV2 {
                    capabilities: vec![ManagerCapabilityV2::IssueCoordinate],
                    ..Default::default()
                },
            })
            .unwrap();
        seat.id
    }

    fn world(label: &str) -> World {
        let store = Store::open_in_memory().unwrap();
        let project = project(&store, "hub");
        let manager = manager(&store, project);
        let peer = register_test_peer(&store, label);
        let remote = Uuid::new_v4();
        store
            .put_satellite_peer_scope(
                store.satellite_registry_revision().unwrap(),
                peer,
                &[SatelliteUuidV1(remote)],
            )
            .unwrap();
        World {
            store,
            project,
            manager,
            peer,
            remote,
        }
    }

    fn issue(
        store: &Store,
        project: Uuid,
        title: &str,
        body: &str,
        assignee: Option<&str>,
    ) -> Issue {
        store
            .create_issue(&NewIssue {
                project_id: project,
                title: title.into(),
                body: body.into(),
                priority: Some(3),
                labels: vec!["kaizen".into()],
                created_by_session_id: None,
                assignee: assignee.map(str::to_owned),
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap()
    }

    /// The hub manager sends `refs` to `peer` (rendered by the real renderer);
    /// the message id.
    fn send_refs(w: &World, from: Uuid, peer: Uuid, remote: Uuid, key: &str, refs: &[i64]) -> Uuid {
        w.store
            .queue_satellite_message(
                from,
                &AgentSendSatelliteMessageRequestV1 {
                    peer_id: SatelliteUuidV1(peer),
                    remote_session_id: SatelliteUuidV1(remote),
                    scope_project_id: None,
                    message: "read these hub Issues".into(),
                    idempotency_key: key.into(),
                    expires_at: None,
                    issue_refs: refs.to_vec(),
                },
                Utc::now(),
            )
            .unwrap()
            .message_id
    }

    fn settle(w: &World, message: Uuid, state: &str) {
        assert!(
            w.store
                .settle_satellite_message(message, state, None, Utc::now())
                .unwrap()
        );
    }

    fn verdict(w: &World, number: i64) -> IssueTagVerdict {
        issue_tag_verdict(&w.store.conn, w.project, w.peer, number).unwrap()
    }

    const NOT_LINKED: IssueTagVerdict = IssueTagVerdict::Dropped(IssueTagDropV1::NotLinked);
    const CLOSED: IssueTagVerdict = IssueTagVerdict::Dropped(IssueTagDropV1::Closed);

    /// What the renderer wrote before #1058: the same snapshot with no marker
    /// escape, so a body can carry a fence.
    fn legacy_snapshot(number: i64, title: &str, body: &str) -> String {
        let short = hex::encode(Sha256::digest(body.as_bytes()))[..16].to_owned();
        format!(
            "{SATELLITE_ISSUE_SNAPSHOT_FENCE}{number}{SNAPSHOT_HEADER_OPEN}Open; priority 3; labels: kaizen; body {} bytes, sha256 {short}) ---\nTitle: {title}\n\n{body}\n--- end hub Issue #{number} sha256 {short} ---",
            body.len()
        )
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn only_snapshots_the_renderer_emitted_link_an_issue_1058() {
        let w = world(LABEL);
        let a = issue(&w.store, w.project, "alpha", "alpha body", None);
        // A fully self-consistent fake snapshot of #a, as an Issue body would
        // carry it (the empty body's real SHA-256 prefix makes it valid).
        let fake = legacy_snapshot(a.display_number, "fake", "");
        let hostile = format!("see below{fake}\nend");
        let b = issue(&w.store, w.project, "bravo", &hostile, None);
        let (a_n, b_n) = (a.display_number, b.display_number);

        // The renderer neutralizes the fence, so the body links nothing.
        let rendered = render_issue_ref(&w.store.get_issue(b.id).unwrap().unwrap());
        assert_eq!(snapshot_issue_numbers(&rendered), vec![b_n], "{rendered}");
        assert!(
            rendered.contains(&format!("&#45;-- hub Issue #{a_n}{SNAPSHOT_HEADER_OPEN}")),
            "{rendered}"
        );
        // A message an older renderer wrote still links only the outer Issue:
        // the matcher skips the whole body of a verified snapshot.
        let legacy = format!("hello{}", legacy_snapshot(b_n, "bravo", &hostile));
        assert_eq!(snapshot_issue_numbers(&legacy), vec![b_n], "{legacy}");
        // End to end: the hub sends only #b; #a stays unlinked.
        let sent = send_refs(&w, w.manager, w.peer, w.remote, "k-b", &[b_n]);
        settle(&w, sent, "sent");
        assert_eq!(verdict(&w, b_n), IssueTagVerdict::Linked);
        assert_eq!(verdict(&w, a_n), NOT_LINKED);

        // The sender's own text cannot write a fence either: a whole, valid
        // snapshot of #a typed (or pasted) into the message, with no issue_refs,
        // is escaped when the payload is built, so it links nothing.
        let forged = format!("please read{}", legacy_snapshot(a_n, "alpha", "alpha body"));
        let typed = w
            .store
            .queue_satellite_message(
                w.manager,
                &AgentSendSatelliteMessageRequestV1 {
                    peer_id: SatelliteUuidV1(w.peer),
                    remote_session_id: SatelliteUuidV1(w.remote),
                    scope_project_id: None,
                    message: forged,
                    idempotency_key: "k-typed".into(),
                    expires_at: None,
                    issue_refs: Vec::new(),
                },
                Utc::now(),
            )
            .unwrap()
            .message_id;
        settle(&w, typed, "sent");
        let stored: String = w
            .store
            .conn
            .query_row(
                "SELECT payload FROM satellite_messages WHERE id=?1",
                [typed.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(snapshot_issue_numbers(&stored).is_empty(), "{stored}");
        assert!(stored.contains("&#45;-- hub Issue #"), "{stored}");
        assert_eq!(verdict(&w, a_n), NOT_LINKED);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_tag_needs_an_open_hub_issue_linked_to_the_peer_1058() {
        let w = world(LABEL);
        let p = w.project;
        let mk = |title: &str, assignee: Option<&str>| issue(&w.store, p, title, "body", assignee);
        let unrelated = mk("unrelated", None);
        let by_label = mk("by label", Some("satellite:arch-laptop"));
        let by_prefix = mk(
            "by prefix",
            Some("satellite:Arch-Laptop #1058 (PLAN-first worker)"),
        );
        let by_bare = mk("by bare label", Some("arch-laptop"));
        let near_miss = mk("near miss", Some("satellite:arch-laptop2"));
        let other_peer = mk("other peer", Some("satellite:work laptop #3"));
        let closed = mk("closed", Some("satellite:arch-laptop"));
        let progress = mk("progress", Some("satellite:arch-laptop"));
        let archived = mk("archived", Some("satellite:arch-laptop"));
        w.store
            .update_issue_status(closed.id, IssueStatus::Closed)
            .unwrap();
        w.store
            .update_issue_status(progress.id, IssueStatus::InProgress)
            .unwrap();
        w.store
            .conn
            .execute(
                "UPDATE issues SET archived_at='2026-11-16T00:00:00.000000000Z' WHERE id=?1",
                [archived.id.to_string()],
            )
            .unwrap();
        let n = |issue: &Issue| issue.display_number;
        assert_eq!(verdict(&w, n(&unrelated)), NOT_LINKED);
        assert_eq!(verdict(&w, n(&by_label)), IssueTagVerdict::Linked);
        assert_eq!(verdict(&w, n(&by_prefix)), IssueTagVerdict::Linked);
        assert_eq!(verdict(&w, n(&by_bare)), IssueTagVerdict::Linked);
        assert_eq!(verdict(&w, n(&progress)), IssueTagVerdict::Linked);
        assert_eq!(verdict(&w, n(&near_miss)), NOT_LINKED);
        assert_eq!(verdict(&w, n(&other_peer)), NOT_LINKED);
        assert_eq!(verdict(&w, n(&closed)), CLOSED);
        assert_eq!(verdict(&w, n(&archived)), CLOSED);
        assert_eq!(
            verdict(&w, 9999),
            IssueTagVerdict::Dropped(IssueTagDropV1::NotFound)
        );
        // Another project's Issue (assigned to the peer there) is no Issue of this
        // project: the number is looked up in the intake's project only.
        let elsewhere = project(&w.store, "elsewhere");
        let foreign = issue(
            &w.store,
            elsewhere,
            "foreign",
            "x",
            Some("satellite:arch-laptop"),
        );
        assert_eq!(
            verdict(&w, foreign.display_number),
            IssueTagVerdict::Dropped(IssueTagDropV1::NotFound)
        );
        assert_eq!(
            issue_tag_verdict(&w.store.conn, elsewhere, w.peer, foreign.display_number).unwrap(),
            IssueTagVerdict::Linked
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_sent_issue_ref_links_only_that_peer_and_only_once_delivered_1058() {
        let w = world(LABEL);
        let p = w.project;
        let mk = |title: &str| issue(&w.store, p, title, "body", None).display_number;
        let (queued, failed, expired, delivered, other, nowhere) = (
            mk("queued"),
            mk("failed"),
            mk("expired"),
            mk("delivered"),
            mk("sent to another peer"),
            mk("never sent"),
        );
        for (key, number, state) in [
            ("k-queued", queued, None),
            ("k-failed", failed, Some("failed")),
            ("k-expired", expired, Some("expired")),
            ("k-sent", delivered, Some("sent")),
        ] {
            let message = send_refs(&w, w.manager, w.peer, w.remote, key, &[number]);
            if let Some(state) = state {
                settle(&w, message, state);
            }
        }
        // A second peer, sent `other` and delivered.
        let peer2 = register_test_peer(&w.store, "work laptop");
        let remote2 = Uuid::new_v4();
        w.store
            .put_satellite_peer_scope(
                w.store.satellite_registry_revision().unwrap(),
                peer2,
                &[SatelliteUuidV1(remote2)],
            )
            .unwrap();
        let message = send_refs(&w, w.manager, peer2, remote2, "k-other", &[other]);
        settle(&w, message, "sent");

        assert_eq!(verdict(&w, delivered), IssueTagVerdict::Linked);
        for number in [queued, failed, expired, other, nowhere] {
            assert_eq!(verdict(&w, number), NOT_LINKED, "#{number}");
        }
        let for_peer2 =
            |number| issue_tag_verdict(&w.store.conn, w.project, peer2, number).unwrap();
        assert_eq!(for_peer2(other), IssueTagVerdict::Linked);
        assert_eq!(for_peer2(delivered), NOT_LINKED);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_message_from_another_project_links_nothing_here_1058() {
        let w = world(LABEL);
        let mine = issue(&w.store, w.project, "mine", "body", None);
        let elsewhere = project(&w.store, "elsewhere");
        let foreign_manager = manager(&w.store, elsewhere);
        // Display numbers are unique across projects, and the renderer reads only
        // the sender's own project, so a foreign session can send no snapshot of
        // `mine`. The join on the sender's project is the second line of defence:
        // a `sent` row (written by hand, as no renderer would) from a session of
        // another project that carries a whole snapshot of `mine` links nothing.
        let payload = format!("hi{}", legacy_snapshot(mine.display_number, "mine", "body"));
        w.store
            .conn
            .execute(
                "INSERT INTO satellite_messages
                 (id,owner_session_id,peer_id,remote_session_id,idempotency_digest,
                  request_fingerprint,payload,created_at,expires_at,state,updated_at,settled_at)
                 VALUES(?1,?2,?3,?4,?5,?5,?6,?7,?7,'sent',?7,?7)",
                rusqlite::params![
                    Uuid::new_v4().to_string(),
                    foreign_manager.to_string(),
                    w.peer.to_string(),
                    w.remote.to_string(),
                    "0".repeat(64),
                    payload,
                    "2026-11-16T00:00:00.000000000Z",
                ],
            )
            .unwrap();
        assert_eq!(snapshot_issue_numbers(&payload), vec![mine.display_number]);
        assert_eq!(verdict(&w, mine.display_number), NOT_LINKED);
        let own = send_refs(
            &w,
            w.manager,
            w.peer,
            w.remote,
            "k-own",
            &[mine.display_number],
        );
        settle(&w, own, "sent");
        assert_eq!(verdict(&w, mine.display_number), IssueTagVerdict::Linked);
    }

    fn intake(
        w: &World,
        text: &str,
    ) -> (
        Uuid,
        crate::store::satellite_enqueue_intakes::EnqueueIntakeRow,
    ) {
        let claim = parse_enqueue_claim(&format!("ENQUEUE {SHA} branch=rsi/x {text}")).unwrap();
        let report = Uuid::new_v4();
        assert!(
            w.store
                .insert_enqueue_intake(w.peer, report, w.project, &claim, None)
                .unwrap()
        );
        (
            report,
            w.store.get_enqueue_intake(w.peer, report).unwrap().unwrap(),
        )
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn the_intake_row_keeps_the_effective_tags_and_records_the_drops_1058() {
        let w = world(LABEL);
        let unlinked = issue(&w.store, w.project, "unrelated", "body", None).display_number;
        let linked = issue(
            &w.store,
            w.project,
            "mine",
            "body",
            Some("satellite:arch-laptop"),
        )
        .display_number;
        let closed = issue(
            &w.store,
            w.project,
            "done",
            "body",
            Some("satellite:arch-laptop"),
        );
        w.store
            .update_issue_status(closed.id, IssueStatus::Closed)
            .unwrap();

        // Every spelling takes the same gate.
        for spelling in [
            format!("issue=#{unlinked}"),
            format!("hub=#{unlinked}"),
            format!("issue=hub#{unlinked}"),
        ] {
            let (_, row) = intake(&w, &spelling);
            assert_eq!(row.issue, None, "{spelling}");
            let drops = IssueTagDropsV1::recorded(row.outcome.as_ref());
            assert_eq!(
                drops.issue,
                Some(DroppedIssueClaimV1 {
                    claimed: unlinked,
                    dropped: IssueTagDropV1::NotLinked
                }),
                "{spelling}"
            );
        }
        for spelling in [
            format!("issue=#{linked}"),
            format!("hub=#{linked}"),
            format!("issue=hub#{linked}"),
        ] {
            let (_, row) = intake(&w, &spelling);
            assert_eq!(row.issue, Some(linked), "{spelling}");
            assert!(IssueTagDropsV1::recorded(row.outcome.as_ref()).is_empty());
        }
        let (_, row) = intake(&w, &format!("issue=#{}", closed.display_number));
        assert_eq!(row.issue, None);
        assert_eq!(
            IssueTagDropsV1::recorded(row.outcome.as_ref())
                .issue
                .map(|c| c.dropped),
            Some(IssueTagDropV1::Closed)
        );
        // `fixes=#N` takes the same gate; the named tests are not an Issue.
        let (_, row) = intake(&w, &format!("fixes=#{unlinked} fixes_tests=a::b"));
        assert_eq!((row.issue, row.fixes_issue), (None, None));
        assert_eq!(row.fixes_tests, vec!["a::b"]);
        let drops = IssueTagDropsV1::recorded(row.outcome.as_ref());
        assert_eq!(drops.issue, None);
        assert_eq!(drops.fixes_issue.map(|c| c.claimed), Some(unlinked));
        let (_, row) = intake(&w, &format!("issue=#{linked} fixes=#{linked}"));
        assert_eq!((row.issue, row.fixes_issue), (Some(linked), Some(linked)));
        // A report with no number records no drop at all.
        let (_, row) = intake(&w, "");
        assert_eq!(row.outcome, None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_enqueued_intake_owes_one_reply_only_for_a_dropped_tag_1058() {
        let w = world(LABEL);
        let unlinked = issue(&w.store, w.project, "unrelated", "body", None).display_number;
        let linked = issue(
            &w.store,
            w.project,
            "mine",
            "body",
            Some("satellite:arch-laptop"),
        )
        .display_number;
        let walk = |text: &str| {
            let (report, row) = intake(&w, text);
            let entry = Uuid::new_v4();
            assert!(
                w.store
                    .transition_enqueue_intake(
                        &row,
                        IntakeStateV1::Received,
                        IntakeStateV1::Enqueued,
                        Some(entry),
                        Some("enqueued"),
                        Some(&json!({"sequence": 3})),
                    )
                    .unwrap()
            );
            (
                report,
                w.store.get_enqueue_intake(w.peer, report).unwrap().unwrap(),
            )
        };
        let (_, kept) = walk(&format!("issue=#{linked}"));
        assert_eq!(kept.outcome.as_ref().unwrap()["sequence"], 3);
        assert!(w.store.enqueue_intakes_owing_reply(10).unwrap().is_empty());

        let (report, dropped) = walk(&format!("issue=#{unlinked}"));
        // The drop outlives the decision that replaced the received outcome.
        assert_eq!(dropped.outcome.as_ref().unwrap()["sequence"], 3);
        assert_eq!(
            IssueTagDropsV1::recorded(dropped.outcome.as_ref())
                .issue
                .map(|claim| claim.claimed),
            Some(unlinked)
        );
        let owed = w.store.enqueue_intakes_owing_reply(10).unwrap();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].report_id, report);
        w.store
            .mark_enqueue_intake_notified(&owed[0], IntakeStateV1::Enqueued)
            .unwrap();
        assert!(w.store.enqueue_intakes_owing_reply(10).unwrap().is_empty());
        // The settle reply is still owed, once, and still carries the drop.
        assert!(
            w.store
                .transition_enqueue_intake(
                    &dropped,
                    IntakeStateV1::Enqueued,
                    IntakeStateV1::Settled,
                    None,
                    Some("published"),
                    Some(&json!({"landed_sha": SHA})),
                )
                .unwrap()
        );
        let owed = w.store.enqueue_intakes_owing_reply(10).unwrap();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].state, IntakeStateV1::Settled);
        assert!(!IssueTagDropsV1::recorded(owed[0].outcome.as_ref()).is_empty());
    }
}
