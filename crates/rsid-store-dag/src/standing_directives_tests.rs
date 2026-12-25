//! #2649: standing operator directives: scope-keyed delivery that outlives the
//! seat, expiry and clearing, the operator-attributed write path, replay and
//! the table-level backstops.

use super::*;
use crate::manager_node_workspace::tests::{area_fixture, area_request};
use rsi_common::harness_manager_v2::{ManagerLaunchChoiceV2, ManagerPolicyV2};
use rsi_common::manager_nodes::ManagerNodeSelectorV1;
use rsi_common::portfolio_nodes::ConfigurePortfolioNodeRequestV1;
use rsi_common::standing_directives::{
    STANDING_DIRECTIVE_IDEMPOTENCY_CONFLICT, STANDING_DIRECTIVE_INVALID_REQUEST,
    STANDING_DIRECTIVE_LIMIT, STANDING_DIRECTIVE_MAX_ACTIVE_PER_SCOPE,
    STANDING_DIRECTIVE_NOT_AUTHORIZED, STANDING_DIRECTIVE_NOT_FOUND, render_standing_directives,
};
use rsi_common::types::{SessionProvider, SessionStatus};
use rsid_store::store::portfolio_nodes::PortfolioGrantor;
use rsid_store::test_support::test_session;
use std::path::PathBuf;

fn code(error: DaemonError) -> String {
    match error {
        DaemonError::InvalidParam(code) => code,
        other => panic!("expected a typed refusal, got {other:?}"),
    }
}

struct Seats {
    store: Store,
    project: Uuid,
    pm: Uuid,
    area: Uuid,
    portfolio: Uuid,
}

fn seats() -> Seats {
    let (store, project, root, group, _epics) = area_fixture(true);
    let area_node = store
        .appoint_area_node(&area_request(
            &store,
            project,
            &root,
            ManagerNodeSelectorV1::Selected {
                group_ids: vec![group],
                epic_ids: vec![],
            },
        ))
        .unwrap();
    let portfolio = Uuid::new_v4();
    let mut row = test_session(portfolio, PathBuf::from("/tmp/standing-directives"));
    row.status = SessionStatus::Completed;
    store.insert_session(&row).unwrap();
    store
        .configure_portfolio_node_confirmed(
            &ConfigurePortfolioNodeRequestV1 {
                node_id: None,
                parent_node_id: None,
                adopt_node_ids: vec![],
                expected_parent_grant_version: None,
                tier_label: "global".into(),
                seat_session_id: portfolio,
                project_ids: vec![project],
                allowed_launches: vec![ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Claude,
                    model: "claude-opus-5-5".into(),
                    effort: None,
                }],
                policy: ManagerPolicyV2::default(),
                child_policy: None,
                max_direct_reports: 5,
                expected_node_grant_version: 0,
                expected_authority_epoch: 0,
                idempotency_key: "directive-portfolio".into(),
            },
            PortfolioGrantor::Operator,
            "operator:test",
            true,
        )
        .unwrap();
    Seats {
        project,
        pm: root.seat_root_session_id,
        area: area_node.seat_root_session_id,
        portfolio,
        store,
    }
}

fn now() -> DateTime<Utc> {
    "2026-10-15T07:35:00Z".parse().unwrap()
}

fn seed_condition(store: &Store, id: Uuid, json: &str) {
    assert_eq!(
        store
            .conn
            .execute(
                "UPDATE standing_directives SET issue_condition_json=?2 WHERE id=?1",
                params![id.to_string(), json],
            )
            .unwrap(),
        1
    );
}

fn condition_bytes(store: &Store, id: Uuid) -> Option<String> {
    store
        .conn
        .query_row(
            "SELECT issue_condition_json FROM standing_directives WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

fn input<'a>(
    scope: ManagerNodeRefV1,
    text: &'a str,
    provenance: Option<&'a str>,
    ttl: Option<u64>,
    key: &'a str,
) -> StandingDirectiveSetInput<'a> {
    StandingDirectiveSetInput {
        scope,
        text,
        provenance,
        kind: Default::default(),
        expires_in_secs: ttl,
        idempotency_key: key,
    }
}

const OVERNIGHT: &str = "Overnight: keep the hub and the laptop busy; resolve blocked runs on the wake that reports them; many small landings, reds first; escalate only real gates via the operator to-do list; send ONE morning summary.";

#[test]
fn operator_directive_is_delivered_verbatim_to_the_scope_seat_and_to_no_other() {
    let s = seats();
    let project = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let write = s
        .store
        .standing_directive_set(
            &StandingDirectiveActor::Operator,
            &input(project, OVERNIGHT, None, None, "op-1"),
            now(),
        )
        .unwrap();
    assert!(!write.deduplicated);
    assert_eq!(write.directive.text, OVERNIGHT, "verbatim, every term");
    assert_eq!(write.directive.author, "operator");
    assert_eq!(write.directive.scope, project.as_ref_text());

    // The project's PM seat reads it; no handoff text is involved.
    let for_pm = s.store.standing_directives_for_seat(s.pm, now()).unwrap();
    assert_eq!(for_pm, vec![write.directive.clone()]);
    // The area seat and the portfolio seat hold other scopes.
    assert!(
        s.store
            .standing_directives_for_seat(s.area, now())
            .unwrap()
            .is_empty()
    );
    assert!(
        s.store
            .standing_directives_for_seat(s.portfolio, now())
            .unwrap()
            .is_empty()
    );
    // A session that holds no manager seat reads nothing.
    assert!(
        s.store
            .standing_directives_for_seat(Uuid::new_v4(), now())
            .unwrap()
            .is_empty()
    );
    // A successor seat is the same scope: the read is keyed on the scope,
    // never on the session that wrote or last read it.
    assert_eq!(
        s.store.active_standing_directives(project, now()).unwrap(),
        for_pm
    );
}

#[test]
fn directive_expires_and_clearing_ends_delivery_but_keeps_the_row() {
    let s = seats();
    let project = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let ops = StandingDirectiveActor::Operator;
    let overnight = s
        .store
        .standing_directive_set(
            &ops,
            &input(project, OVERNIGHT, None, Some(8 * 3600), "a"),
            now(),
        )
        .unwrap()
        .directive;
    let open_ended = s
        .store
        .standing_directive_set(
            &ops,
            &input(project, "Always run the gate.", None, None, "b"),
            now(),
        )
        .unwrap()
        .directive;
    assert_eq!(overnight.expires_at, Some(now() + Duration::hours(8)));
    let at = |hours| now() + Duration::hours(hours);
    assert_eq!(
        s.store
            .active_standing_directives(project, at(7))
            .unwrap()
            .len(),
        2
    );
    let after = s.store.active_standing_directives(project, at(9)).unwrap();
    assert_eq!(
        after,
        vec![open_ended.clone()],
        "the overnight directive expired"
    );

    let cleared = s
        .store
        .standing_directive_clear(&ops, open_ended.id, at(10))
        .unwrap();
    assert!(!cleared.deduplicated);
    assert_eq!(cleared.directive.cleared_by.as_deref(), Some("operator"));
    assert!(
        s.store
            .active_standing_directives(project, at(10))
            .unwrap()
            .is_empty()
    );
    let again = s
        .store
        .standing_directive_clear(&ops, open_ended.id, at(11))
        .unwrap();
    assert!(again.deduplicated);
    assert_eq!(again.directive.cleared_at, cleared.directive.cleared_at);
    let all = s
        .store
        .standing_directive_list(Some(project), true, at(12))
        .unwrap();
    assert_eq!(all.len(), 2, "history keeps cleared and expired rows");
    assert_eq!(
        s.store
            .standing_directive_list(None, false, at(12))
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn a_manager_relays_only_below_its_own_scope_with_provenance() {
    let s = seats();
    let project = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let area = s.store.tier_caller_node(s.area).unwrap().unwrap();
    let gm = s.store.standing_directive_agent_actor(s.portfolio).unwrap();
    let pm = s.store.standing_directive_agent_actor(s.pm).unwrap();
    let area_actor = s.store.standing_directive_agent_actor(s.area).unwrap();

    // The portfolio seat relays to the project it covers; provenance is stored.
    let relayed = s
        .store
        .standing_directive_set(
            &gm,
            &input(
                project,
                OVERNIGHT,
                Some("operator, 2026-10-15 07:35Z, TUI chat"),
                None,
                "r1",
            ),
            now(),
        )
        .unwrap()
        .directive;
    assert_eq!(relayed.author, format!("session:{}", s.portfolio));
    assert_eq!(
        relayed.provenance.as_deref(),
        Some("operator, 2026-10-15 07:35Z, TUI chat")
    );
    assert_eq!(
        s.store.standing_directives_for_seat(s.pm, now()).unwrap(),
        vec![relayed.clone()]
    );

    // A relay without provenance is not an operator-attributed path.
    assert_eq!(
        code(
            s.store
                .standing_directive_set(&gm, &input(project, "x", None, None, "r2"), now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_INVALID_REQUEST
    );
    // A PM cannot write its own scope; an area seat cannot write upward.
    for (actor, scope) in [
        (&pm, project),
        (&area_actor, project),
        (
            &gm,
            ManagerNodeRefV1::Portfolio {
                node_id: portfolio_id(&s),
            },
        ),
    ] {
        assert_eq!(
            code(
                s.store
                    .standing_directive_set(actor, &input(scope, "x", Some("p"), None, "r3"), now())
                    .unwrap_err()
            ),
            STANDING_DIRECTIVE_NOT_AUTHORIZED,
            "{scope:?}"
        );
    }
    // A PM relays down to its area.
    let below = s
        .store
        .standing_directive_set(
            &pm,
            &input(
                area,
                "Area: land small.",
                Some("operator via GM"),
                None,
                "r4",
            ),
            now(),
        )
        .unwrap();
    assert!(below.directive.scope.starts_with("area:"));
    // The author's key space is its own: another author reusing a key is a new row.
    let other = s
        .store
        .standing_directive_set(
            &gm,
            &input(
                area,
                "Area: land small.",
                Some("operator via GM"),
                None,
                "r4",
            ),
            now(),
        )
        .unwrap();
    assert!(!other.deduplicated);
}

fn portfolio_id(s: &Seats) -> Uuid {
    match s.store.tier_caller_node(s.portfolio).unwrap().unwrap() {
        ManagerNodeRefV1::Portfolio { node_id } => node_id,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_manager_clears_what_a_manager_relayed_but_never_what_the_operator_wrote() {
    let s = seats();
    let project = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let gm = s.store.standing_directive_agent_actor(s.portfolio).unwrap();
    let pm = s.store.standing_directive_agent_actor(s.pm).unwrap();
    let relayed = s
        .store
        .standing_directive_set(&gm, &input(project, "a", Some("op"), None, "k"), now())
        .unwrap()
        .directive;
    let by_operator = s
        .store
        .standing_directive_set(
            &StandingDirectiveActor::Operator,
            &input(project, "b", None, None, "k"),
            now(),
        )
        .unwrap()
        .directive;
    let metadata = r#"{"labels_any":["safety"]}"#;
    seed_condition(&s.store, relayed.id, metadata);
    seed_condition(&s.store, by_operator.id, metadata);
    // The PM holds the scope itself, not above it: the row is not visible to it.
    assert_eq!(
        code(
            s.store
                .standing_directive_clear(&pm, relayed.id, now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_NOT_FOUND
    );
    assert_eq!(
        code(
            s.store
                .standing_directive_clear(&gm, by_operator.id, now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_NOT_AUTHORIZED
    );
    let cleared = s
        .store
        .standing_directive_clear(&gm, relayed.id, now())
        .unwrap();
    assert_eq!(
        cleared.directive.cleared_by,
        Some(format!("session:{}", s.portfolio))
    );
    assert_eq!(
        condition_bytes(&s.store, relayed.id).as_deref(),
        Some(metadata)
    );
    assert_eq!(
        condition_bytes(&s.store, by_operator.id).as_deref(),
        Some(metadata)
    );
    assert_eq!(
        code(
            s.store
                .standing_directive_clear(&gm, Uuid::new_v4(), now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_NOT_FOUND
    );
}

#[test]
fn replay_returns_the_first_row_a_changed_request_conflicts_and_the_scope_is_bounded() {
    let s = seats();
    let project = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let ops = StandingDirectiveActor::Operator;
    let first = s
        .store
        .standing_directive_set(&ops, &input(project, "same", None, None, "k"), now())
        .unwrap();
    let metadata = r#"{"labels_any":["safety"]}"#;
    seed_condition(&s.store, first.directive.id, metadata);
    let replay = s
        .store
        .standing_directive_set(&ops, &input(project, "same", None, None, "k"), now())
        .unwrap();
    assert!(replay.deduplicated);
    assert_eq!(replay.directive.id, first.directive.id);
    assert_eq!(
        condition_bytes(&s.store, replay.directive.id).as_deref(),
        Some(metadata)
    );
    assert_eq!(
        code(
            s.store
                .standing_directive_set(&ops, &input(project, "different", None, None, "k"), now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_IDEMPOTENCY_CONFLICT
    );
    for index in 1..STANDING_DIRECTIVE_MAX_ACTIVE_PER_SCOPE {
        s.store
            .standing_directive_set(
                &ops,
                &input(project, "more", None, None, &format!("m{index}")),
                now(),
            )
            .unwrap();
    }
    assert_eq!(
        code(
            s.store
                .standing_directive_set(
                    &ops,
                    &input(project, "one too many", None, None, "z"),
                    now()
                )
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_LIMIT
    );
    // An unknown scope is refused for the operator too.
    assert_eq!(
        code(
            s.store
                .standing_directive_set(
                    &ops,
                    &input(
                        ManagerNodeRefV1::Project {
                            project_id: Uuid::new_v4()
                        },
                        "x",
                        None,
                        None,
                        "u"
                    ),
                    now(),
                )
                .unwrap_err()
        ),
        MANAGER_TIER_TARGET_UNKNOWN
    );
}

#[test]
fn the_table_refuses_a_session_row_without_provenance_and_a_half_cleared_row() {
    let s = seats();
    let scope = format!("project:{}", s.project);
    let insert = |author: &str,
                  provenance: Option<&str>,
                  cleared_at: Option<&str>,
                  cleared_by: Option<&str>| {
        s.store.conn.execute(
            "INSERT INTO standing_directives
                (id,scope,body,author,provenance,idempotency_key,request_digest,created_at,cleared_at,cleared_by)
             VALUES (?1,?2,'t',?3,?4,'k','d','2026-10-15T07:35:00.000000000Z',?5,?6)",
            params![Uuid::new_v4().to_string(), scope, author, provenance, cleared_at, cleared_by],
        )
    };
    let session = format!("session:{}", Uuid::new_v4());
    assert!(
        insert(&session, None, None, None).is_err(),
        "a relay needs provenance"
    );
    assert!(
        insert(
            "operator",
            None,
            Some("2026-10-15T08:00:00.000000000Z"),
            None
        )
        .is_err()
    );
    assert!(insert("operator", None, None, Some("operator")).is_err());
    assert!(insert("stranger", None, None, None).is_err());
    assert!(insert("operator", None, None, None).is_ok());
}

fn ruling<'a>(
    scope: ManagerNodeRefV1,
    text: &'a str,
    note: Option<&'a str>,
    key: &'a str,
) -> StandingDirectiveSetInput<'a> {
    StandingDirectiveSetInput {
        kind: StandingDirectiveKindV1::Manager,
        ..input(scope, text, note, None, key)
    }
}

/// #3736: a manager's own standing ruling is stored with its seat as author and
/// the manager provenance, is delivered to the scope's seat labelled
/// manager-authored, and is cleared only by the scope that wrote it.
#[test]
fn a_manager_ruling_is_manager_authored_scoped_below_the_seat_and_cleared_only_by_its_scope_3736() {
    const THROTTLE: &str = "No new Codex implementers fleet-wide; reviews only.";
    let s = seats();
    let project = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let gm = s.store.standing_directive_agent_actor(s.portfolio).unwrap();
    let pm = s.store.standing_directive_agent_actor(s.pm).unwrap();

    let ruled = s
        .store
        .standing_directive_set(
            &gm,
            &ruling(project, THROTTLE, Some("capacity"), "t"),
            now(),
        )
        .unwrap();
    let directive = ruled.directive;
    let metadata = r#"{"labels_any":["safety"]}"#;
    seed_condition(&s.store, directive.id, metadata);
    assert_eq!(directive.source, StandingDirectiveSourceV1::Manager);
    assert_eq!(directive.author, format!("session:{}", s.portfolio));
    assert_eq!(directive.text, THROTTLE);
    let node = s.store.tier_caller_node(s.portfolio).unwrap().unwrap();
    assert_eq!(
        directive.provenance.as_deref(),
        Some(format!("manager:{} capacity", node.as_ref_text()).as_str())
    );

    // The PM seat reads it, labelled manager-authored; a replay is the same row.
    let for_pm = s.store.standing_directives_for_seat(s.pm, now()).unwrap();
    assert_eq!(for_pm, vec![directive.clone()]);
    let block = render_standing_directives(&for_pm).unwrap();
    assert!(
        block.contains("MANAGER-AUTHORED ruling (not operator words)"),
        "{block}"
    );
    assert!(block.contains(THROTTLE), "{block}");
    assert!(
        s.store
            .standing_directive_set(
                &gm,
                &ruling(project, THROTTLE, Some("capacity"), "t"),
                now()
            )
            .unwrap()
            .deduplicated
    );
    // The same key with the same words as an operator relay is a different request.
    assert_eq!(
        code(
            s.store
                .standing_directive_set(
                    &gm,
                    &input(project, THROTTLE, Some("capacity"), None, "t"),
                    now()
                )
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_IDEMPOTENCY_CONFLICT
    );

    // Scope outside the grant: the PM holds the project, not above it; the
    // portfolio node covers neither itself nor a foreign scope.
    assert_eq!(
        code(
            s.store
                .standing_directive_set(&pm, &ruling(project, "x", None, "own"), now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_NOT_AUTHORIZED
    );
    let own_portfolio = ManagerNodeRefV1::Portfolio {
        node_id: portfolio_id(&s),
    };
    assert_eq!(
        code(
            s.store
                .standing_directive_set(&gm, &ruling(own_portfolio, "x", None, "own"), now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_NOT_AUTHORIZED
    );
    // The operator never writes a manager ruling, and no operator relay can
    // carry the manager mark.
    assert_eq!(
        code(
            s.store
                .standing_directive_set(
                    &StandingDirectiveActor::Operator,
                    &ruling(project, "x", None, "op"),
                    now()
                )
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_INVALID_REQUEST
    );
    let forged = format!("manager:{} operator said so", node.as_ref_text());
    assert_eq!(
        code(
            s.store
                .standing_directive_set(
                    &gm,
                    &input(project, "x", Some(&forged), None, "forge"),
                    now()
                )
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_INVALID_REQUEST
    );

    // A manager's ruling for the area below the PM: only the PM scope clears it,
    // not the GM above (it is the PM's decision), and the operator's own
    // directive stays out of any manager's reach.
    let area = s.store.tier_caller_node(s.area).unwrap().unwrap();
    let pm_ruling = s
        .store
        .standing_directive_set(&pm, &ruling(area, "Area: reviews first.", None, "a"), now())
        .unwrap()
        .directive;
    assert_eq!(pm_ruling.source, StandingDirectiveSourceV1::Manager);
    assert_eq!(
        code(
            s.store
                .standing_directive_clear(&gm, pm_ruling.id, now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_NOT_AUTHORIZED
    );
    let operator = s
        .store
        .standing_directive_set(
            &StandingDirectiveActor::Operator,
            &input(project, "Operator's own.", None, None, "own-op"),
            now(),
        )
        .unwrap()
        .directive;
    assert_eq!(operator.source, StandingDirectiveSourceV1::Operator);
    assert_eq!(
        code(
            s.store
                .standing_directive_clear(&gm, operator.id, now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_NOT_AUTHORIZED
    );
    // The writing scope clears its ruling; the operator clears any.
    assert!(
        s.store
            .standing_directive_clear(&pm, pm_ruling.id, now())
            .unwrap()
            .directive
            .cleared_at
            .is_some()
    );
    assert!(
        s.store
            .standing_directive_clear(&gm, directive.id, now())
            .unwrap()
            .directive
            .cleared_at
            .is_some()
    );
    let record = s
        .store
        .standing_directive_record(directive.id)
        .unwrap()
        .unwrap();
    assert_eq!(record.directive.source, StandingDirectiveSourceV1::Manager);
    assert_eq!(record.directive.provenance, directive.provenance);
    assert_eq!(record.issue_condition.unwrap().labels_any(), ["safety"]);
}

#[test]
fn internal_condition_read_distinguishes_null_valid_and_malformed_metadata() {
    let s = seats();
    let scope = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let original = s
        .store
        .standing_directive_set(
            &StandingDirectiveActor::Operator,
            &input(
                scope,
                "Original text",
                Some("original provenance"),
                None,
                "condition-read",
            ),
            now(),
        )
        .unwrap()
        .directive;
    assert_eq!(
        s.store.standing_directive_record(Uuid::new_v4()).unwrap(),
        None
    );
    let legacy = s
        .store
        .standing_directive_record(original.id)
        .unwrap()
        .unwrap();
    assert_eq!(legacy.directive, original);
    assert_eq!(legacy.issue_condition, None);
    seed_condition(
        &s.store,
        original.id,
        r#"{"labels_any":["safety","Migration","safety"]}"#,
    );
    let typed = s
        .store
        .standing_directive_record(original.id)
        .unwrap()
        .unwrap();
    assert_eq!(typed.directive, original);
    assert_eq!(
        typed.issue_condition.unwrap().labels_any(),
        ["Migration", "safety"]
    );
    for json in [
        "",
        "{",
        "null",
        "{}",
        r#"{"labels_any":[]}"#,
        r#"{"labels_any":[" "]}"#,
        r#"{"labels_any":["safety"],"phase":"worker"}"#,
        r#"{"labels_any":["safety\u0000"]}"#,
        "[]",
        r#"["safety"]"#,
        r#"[["safety"]]"#,
    ] {
        seed_condition(&s.store, original.id, json);
        let error = s.store.standing_directive_record(original.id).unwrap_err();
        assert!(
            matches!(error, DaemonError::Store(ref message)
            if message == &format!("invalid standing directive Issue condition for {}", original.id)),
            "{error:?}"
        );
        // Existing seat and public audit delivery retain their old projection.
        assert_eq!(
            s.store.standing_directives_for_seat(s.pm, now()).unwrap(),
            [original.clone()]
        );
    }
    // Ordinary edits preserve even unreadable bytes, so they cannot silently
    // erase a condition. The replacement still fails the strict internal read.
    let malformed = condition_bytes(&s.store, original.id).unwrap();
    let after = s
        .store
        .standing_directive_update(
            &rsi_common::standing_directives::StandingDirectiveUpdateRequestV1 {
                directive_id: original.id,
                text: "Edited text".into(),
                provenance: original.provenance.clone(),
                expires_in_secs: None,
                clear_expiry: true,
                expire_now: false,
            },
            now(),
        )
        .unwrap()
        .directive;
    assert_eq!(condition_bytes(&s.store, after.id), Some(malformed));
    assert!(s.store.standing_directive_record(after.id).is_err());
    assert_eq!(
        condition_bytes(&s.store, original.id).as_deref(),
        Some(r#"[["safety"]]"#)
    );
    assert_eq!(
        s.store.standing_directives_for_seat(s.pm, now()).unwrap(),
        [after.clone()]
    );
    // SQLite can hold a BLOB even in a TEXT column. It is malformed metadata,
    // while legacy projection and immutable edits must still preserve it.
    let blob = vec![0xff_u8, 0x00];
    s.store
        .conn
        .execute(
            "UPDATE standing_directives SET issue_condition_json=?2 WHERE id=?1",
            params![after.id.to_string(), blob],
        )
        .unwrap();
    assert!(matches!(
        s.store.standing_directive_record(after.id),
        Err(DaemonError::Store(_))
    ));
    assert_eq!(
        s.store.standing_directives_for_seat(s.pm, now()).unwrap(),
        [after.clone()]
    );
    let replacement = s
        .store
        .standing_directive_update(
            &rsi_common::standing_directives::StandingDirectiveUpdateRequestV1 {
                directive_id: after.id,
                text: "Further edit".into(),
                provenance: after.provenance,
                expires_in_secs: None,
                clear_expiry: true,
                expire_now: false,
            },
            now(),
        )
        .unwrap()
        .directive;
    let preserved: Vec<u8> = s
        .store
        .conn
        .query_row(
            "SELECT issue_condition_json FROM standing_directives WHERE id=?1",
            [replacement.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(preserved, blob);
    assert!(matches!(
        s.store.standing_directive_record(replacement.id),
        Err(DaemonError::Store(_))
    ));
}

#[test]
fn legacy_rows_without_a_stored_condition_decode_with_their_audit() {
    let s = seats();
    let active_id = Uuid::new_v4();
    let cleared_id = Uuid::new_v4();
    for (id, author, provenance, cleared_at, cleared_by) in [
        (active_id, "operator".to_string(), None, None, None),
        (
            cleared_id,
            format!("session:{}", s.portfolio),
            Some("original relay"),
            Some("2026-10-15T07:35:00.000000000Z"),
            Some("operator"),
        ),
    ] {
        s.store.conn.execute(
            "INSERT INTO standing_directives
                (id,scope,body,author,provenance,idempotency_key,request_digest,created_at,expires_at,cleared_at,cleared_by)
             VALUES (?1,?2,'Original bytes',?3,?4,?1,'original-digest','2026-10-15T07:35:00.000000000Z',
                '2026-10-15T08:35:00.000000000Z',?5,?6)",
            params![id.to_string(), format!("project:{}", s.project), author, provenance, cleared_at, cleared_by],
        ).unwrap();
    }
    for id in [active_id, cleared_id] {
        assert_eq!(
            s.store
                .standing_directive_record(id)
                .unwrap()
                .unwrap()
                .issue_condition,
            None
        );
    }
    assert_eq!(
        s.store
            .standing_directive_record(cleared_id)
            .unwrap()
            .unwrap()
            .directive
            .cleared_by
            .as_deref(),
        Some("operator")
    );
}

#[test]
fn operator_update_is_atomic_cas_fenced_at_cap_and_retains_linked_history() {
    use rsi_common::standing_directives::{
        STANDING_DIRECTIVE_CONFLICT, StandingDirectiveListRequestV1,
        StandingDirectiveUpdateRequestV1,
    };
    let s = seats();
    let scope = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let mut original = None;
    for i in 0..STANDING_DIRECTIVE_MAX_ACTIVE_PER_SCOPE {
        let write = s
            .store
            .standing_directive_set(
                &StandingDirectiveActor::Operator,
                &input(
                    scope,
                    "Before edit",
                    Some("operator request"),
                    Some(3600),
                    &format!("cap-{i}"),
                ),
                now(),
            )
            .unwrap();
        original.get_or_insert(write.directive);
    }
    let original = original.unwrap();
    let metadata = r#"{ "labels_any": ["safety", "Migration", "safety"] }"#;
    seed_condition(&s.store, original.id, metadata);
    let request = StandingDirectiveUpdateRequestV1 {
        directive_id: original.id,
        text: "After edit\nSecond line".into(),
        provenance: Some("reviewed by operator".into()),
        expires_in_secs: None,
        clear_expiry: false,
        expire_now: false,
    };
    let after = s
        .store
        .standing_directive_update(&request, now() + Duration::seconds(1))
        .unwrap();
    assert_eq!(after.directive.text, "After edit\nSecond line");
    assert_eq!(after.directive.expires_at, original.expires_at);
    assert_eq!(
        condition_bytes(&s.store, original.id).as_deref(),
        Some(metadata)
    );
    assert_eq!(
        condition_bytes(&s.store, after.directive.id).as_deref(),
        Some(metadata)
    );
    assert_eq!(
        s.store
            .standing_directive_record(after.directive.id)
            .unwrap()
            .unwrap()
            .issue_condition
            .unwrap()
            .labels_any(),
        ["Migration", "safety"]
    );
    assert_eq!(
        s.store
            .active_standing_directives(scope, now() + Duration::seconds(1))
            .unwrap()
            .len(),
        8
    );
    let retry = s
        .store
        .standing_directive_update(&request, now() + Duration::seconds(2))
        .unwrap();
    assert!(retry.deduplicated);
    assert_eq!(retry.directive.id, after.directive.id);
    assert_eq!(
        condition_bytes(&s.store, retry.directive.id).as_deref(),
        Some(metadata)
    );
    let conflict = StandingDirectiveUpdateRequestV1 {
        text: "Different edit".into(),
        ..request
    };
    assert_eq!(
        code(
            s.store
                .standing_directive_update(&conflict, now())
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_CONFLICT
    );
    let page = s
        .store
        .standing_directive_page(
            &StandingDirectiveListRequestV1 {
                scope: Some(scope),
                include_inactive: true,
                offset: 0,
            },
            now(),
        )
        .unwrap();
    assert_eq!(page.superseded_by[&original.id], after.directive.id);
    let before = page
        .directives
        .iter()
        .find(|d| d.id == original.id)
        .unwrap();
    assert_eq!(before.text, "Before edit");
    assert_eq!(before.provenance.as_deref(), Some("operator request"));
    assert_eq!(before.cleared_by.as_deref(), Some("operator"));
    assert_eq!(page.directives.len(), 9);
    let expired = s
        .store
        .standing_directive_update(
            &StandingDirectiveUpdateRequestV1 {
                directive_id: after.directive.id,
                text: after.directive.text,
                provenance: after.directive.provenance,
                expires_in_secs: None,
                clear_expiry: false,
                expire_now: true,
            },
            now() + Duration::seconds(3),
        )
        .unwrap();
    assert_eq!(
        expired.directive.expires_at,
        Some(now() + Duration::seconds(3))
    );
    assert_eq!(
        condition_bytes(&s.store, expired.directive.id).as_deref(),
        Some(metadata)
    );
    assert_eq!(
        s.store
            .standing_directive_record(original.id)
            .unwrap()
            .unwrap()
            .directive,
        *before
    );
    assert_eq!(
        s.store
            .active_standing_directives(scope, now() + Duration::seconds(4))
            .unwrap()
            .len(),
        7
    );
}

#[test]
fn failed_replacement_rolls_back_retirement_and_reserved_keys_cannot_forge_history() {
    use rsi_common::standing_directives::StandingDirectiveUpdateRequestV1;
    let s = seats();
    let scope = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    let before = s
        .store
        .standing_directive_set(
            &StandingDirectiveActor::Operator,
            &input(scope, "Preserved directive", None, None, "original"),
            now(),
        )
        .unwrap()
        .directive;
    let forged = format!("__update:{}", before.id);
    assert_eq!(
        code(
            s.store
                .standing_directive_set(
                    &StandingDirectiveActor::Operator,
                    &input(scope, "Forged", None, None, &forged),
                    now()
                )
                .unwrap_err()
        ),
        STANDING_DIRECTIVE_INVALID_REQUEST
    );
    s.store.conn.execute_batch("CREATE TEMP TRIGGER fail_replacement BEFORE INSERT ON standing_directives BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();
    let request = StandingDirectiveUpdateRequestV1 {
        directive_id: before.id,
        text: "Replacement".into(),
        provenance: None,
        expires_in_secs: None,
        clear_expiry: true,
        expire_now: false,
    };
    assert!(s.store.standing_directive_update(&request, now()).is_err());
    let active = s.store.active_standing_directives(scope, now()).unwrap();
    assert_eq!(active, vec![before]);
}

#[test]
fn operator_audit_pagination_reads_history_beyond_256_rows() {
    use rsi_common::standing_directives::StandingDirectiveListRequestV1;
    let s = seats();
    let scope = ManagerNodeRefV1::Project {
        project_id: s.project,
    };
    for i in 0..258 {
        let row = s
            .store
            .standing_directive_set(
                &StandingDirectiveActor::Operator,
                &input(scope, "Audit entry", None, None, &format!("page-{i}")),
                now(),
            )
            .unwrap();
        s.store
            .standing_directive_clear(&StandingDirectiveActor::Operator, row.directive.id, now())
            .unwrap();
    }
    let mut request = StandingDirectiveListRequestV1 {
        scope: Some(scope),
        include_inactive: true,
        offset: 0,
    };
    let first = s.store.standing_directive_page(&request, now()).unwrap();
    assert_eq!(first.directives.len(), 256);
    request.offset = first.next_offset.unwrap();
    let second = s.store.standing_directive_page(&request, now()).unwrap();
    assert_eq!(second.directives.len(), 2);
    assert_eq!(second.next_offset, None);
    assert_eq!(
        first
            .directives
            .iter()
            .chain(&second.directives)
            .map(|d| d.id)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        258
    );
}
