use super::*;
use serde_json::json;

fn apply(ledger: &mut PlanLedger, args: Value) -> Result<(), String> {
    ledger.apply(&LedgerUpdate::parse(args)?)
}

fn plan_row(session: Uuid, sequence: i32, metadata: Value) -> ConversationEvent {
    ConversationEvent {
        id: i64::from(sequence),
        session_id: session,
        sequence,
        event_type: EventType::Plan,
        role: None,
        created_at: chrono::Utc::now(),
        content: "Plan updated.".into(),
        tool_name: None,
        tool_input: None,
        offload_id: None,
        tool_use_id: None,
        metadata: Some(Box::new(metadata)),
    }
}

#[test]
fn each_update_replaces_only_the_sections_it_names() {
    let mut ledger = PlanLedger::default();
    apply(
        &mut ledger,
        json!({
            "objective": " Fix the port ",
            "plan": [{"step": "Read net.rs", "status": "done"}],
            "facts": ["PORT is 4417 (src/net.rs:12)"],
            "rules": ["Never push main"],
        }),
    )
    .unwrap();
    apply(
        &mut ledger,
        json!({"facts": ["PORT is 4418 after the fix"], "checks": ["cargo test net: green"]}),
    )
    .unwrap();
    assert_eq!(ledger.objective, "Fix the port");
    assert_eq!(ledger.plan.len(), 1);
    assert_eq!(ledger.facts, ["PORT is 4418 after the fix"]);
    assert_eq!(ledger.rules, ["Never push main"]);
    assert_eq!(
        ledger.render(),
        "Objective: Fix the port\nPlan:\n- [done] Read net.rs\nFacts:\n- PORT is 4418 after the \
         fix\nChecks:\n- cargo test net: green\nRules:\n- Never push main"
    );

    apply(&mut ledger, json!({"rules": [], "objective": ""})).unwrap();
    assert!(ledger.rules.is_empty() && ledger.objective.is_empty());
    assert!(!ledger.is_empty());
}

#[test]
fn bad_updates_are_refused_and_leave_the_ledger_as_it_was() {
    let mut ledger = PlanLedger::default();
    apply(&mut ledger, json!({"facts": ["kept"]})).unwrap();
    let before = ledger.clone();
    let refused = [
        (
            json!({}),
            "update_plan needs `plan`, `objective` or a ledger list",
        ),
        (
            json!({"plan": [{"step": " ", "status": "pending"}]}),
            "update_plan steps and statuses must be nonempty",
        ),
        (
            json!({"plan": []}),
            "update_plan steps and statuses must be nonempty",
        ),
        (
            json!({"facts": ["ok", " "]}),
            "update_plan `facts` entries must be nonempty",
        ),
        (
            json!({"pointers": vec!["p"; MAX_ITEMS + 1]}),
            "update_plan `pointers` has 33 entries",
        ),
        (
            json!({"checks": ["x".repeat(MAX_ITEM_CHARS + 1)]}),
            "update_plan `checks` entry is 601 characters",
        ),
        (json!({"notes": ["x"]}), "invalid update_plan arguments"),
    ];
    for (args, reason) in refused {
        let error = apply(&mut ledger, args).unwrap_err();
        assert!(error.starts_with(reason), "{error}");
        assert_eq!(ledger, before);
    }
    let long = vec!["y".repeat(MAX_ITEM_CHARS); MAX_ITEMS];
    let error = apply(&mut ledger, json!({"facts": long.clone(), "changes": long})).unwrap_err();
    assert!(
        error.contains(&format!("over {MAX_LEDGER_BYTES}")),
        "{error}"
    );
    assert_eq!(ledger, before);
}

#[test]
fn a_launch_restores_the_newest_ledger_of_its_own_session() {
    let own = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    let ledger = PlanLedger {
        objective: "ship it".into(),
        rules: vec!["Never push main".into()],
        ..PlanLedger::default()
    };
    let rows = [
        plan_row(own, 1, json!({"plan": [{"step": "old", "status": "done"}]})),
        plan_row(own, 2, json!({"plan": [], "ledger": ledger})),
        plan_row(foreign, 3, json!({"ledger": {"objective": "foreign"}})),
    ];
    assert_eq!(PlanLedger::from_events(Some(own), &rows), ledger);
    let legacy = PlanLedger::from_events(Some(own), &rows[..1]);
    assert_eq!(legacy.plan[0].step, "old");
    assert_eq!(PlanLedger::from_events(None, &rows), PlanLedger::default());

    let state = LedgerState::default();
    state.restore(Some(own), &rows);
    assert_eq!(state.snapshot(), ledger);
}
