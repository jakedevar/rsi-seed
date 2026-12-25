//! Bounded malformed-request classification for guarded Issue verbs.
//!
//! This module deliberately exposes only typed, allowlisted evidence.  It
//! never returns serde text, JSON paths, values, or caller-supplied keys.

#[cfg(test)]
use rsi_common::agent_control_schema::AgentControlVerbV1;
use rsi_common::rpc::{
    AgentArchiveIssueRequestV1, AgentCreateIssueResult, AgentGetIssueRequestV1,
    AgentIssueValidationClassV1, AgentIssueValidationFieldV1, AgentIssueValidationV1,
    AgentListIssuesRequestV1, AgentRestoreIssueRequestV1, AgentSetIssueDependencyRequestV1,
    AgentUpdateIssueRequestV1, AgentUpdateIssueStatusRequestV1,
};
use rsi_common::types::{IssueEventPageRequestV1, NewIssue};
use serde::de::DeserializeOwned;
use serde_json::Value;

#[derive(Debug, Clone, Copy)]
pub enum AgentIssueRequestKind {
    List,
    Get,
    Update,
    UpdateStatus,
    Archive,
    Restore,
    ListEvents,
    SetDependency,
}

impl AgentIssueRequestKind {
    #[cfg(test)]
    const fn verb(self) -> AgentControlVerbV1 {
        match self {
            Self::List => AgentControlVerbV1::ListIssues,
            Self::Get => AgentControlVerbV1::GetIssue,
            Self::Update => AgentControlVerbV1::UpdateIssue,
            Self::UpdateStatus => AgentControlVerbV1::UpdateIssueStatus,
            Self::Archive => AgentControlVerbV1::ArchiveIssue,
            Self::Restore => AgentControlVerbV1::RestoreIssue,
            Self::SetDependency => AgentControlVerbV1::SetIssueDependency,
            Self::ListEvents => AgentControlVerbV1::ListIssueEvents,
        }
    }

    const fn allowed(self) -> &'static [&'static str] {
        match self {
            // #1235: every guarded Issue verb takes the optional target
            // project of a global manager seat.
            Self::List => &[
                "project_id",
                "status",
                "archive",
                "cursor",
                "limit",
                "ready",
                "eligible_for_dispatch",
                "order",
                "title_contains",
                "related_to",
                "labels",
                "fields",
            ],
            Self::Get => &[
                "project_id",
                "issue_id",
                "display_number",
                "handoffs_before_sequence",
                "review_assignment_id",
            ],
            Self::Update => &[
                "project_id",
                "issue_id",
                "display_number",
                "expected_row_version",
                "idempotency_key",
                "include_issue",
                "title",
                "body",
                "labels",
                "priority",
                "clear_priority",
                "assignee",
                "clear_assignee",
                "handoff",
                "replace_body",
                "auto_dispatch",
            ],
            Self::UpdateStatus => &[
                "project_id",
                "issue_id",
                "display_number",
                "status",
                "expected_row_version",
                "idempotency_key",
                "include_issue",
                "note",
            ],
            Self::Archive | Self::Restore => &[
                "project_id",
                "issue_id",
                "expected_row_version",
                "idempotency_key",
            ],
            Self::ListEvents => &["project_id", "issue_id", "after_sequence", "limit"],
            Self::SetDependency => &[
                "project_id",
                "issue_id",
                "display_number",
                "blocked_by_issue_id",
                "blocked_by_display_number",
                "action",
                "idempotency_key",
            ],
        }
    }

    const fn required(self) -> &'static [&'static str] {
        match self {
            Self::List | Self::Get => &[],
            Self::ListEvents => &["issue_id"],
            Self::Archive | Self::Restore => {
                &["issue_id", "expected_row_version", "idempotency_key"]
            }
            Self::Update => &["expected_row_version", "idempotency_key"],
            Self::UpdateStatus => &["status", "expected_row_version", "idempotency_key"],
            Self::SetDependency => &["action", "idempotency_key"],
        }
    }
}

fn field(name: &str) -> Option<AgentIssueValidationFieldV1> {
    match name {
        "status" => Some(AgentIssueValidationFieldV1::Status),
        "archive" => Some(AgentIssueValidationFieldV1::Archive),
        "cursor" => Some(AgentIssueValidationFieldV1::Cursor),
        "limit" => Some(AgentIssueValidationFieldV1::Limit),
        "ready" => Some(AgentIssueValidationFieldV1::Ready),
        "eligible_for_dispatch" => Some(AgentIssueValidationFieldV1::EligibleForDispatch),
        "issue_id" => Some(AgentIssueValidationFieldV1::IssueId),
        "expected_row_version" => Some(AgentIssueValidationFieldV1::ExpectedRowVersion),
        "idempotency_key" => Some(AgentIssueValidationFieldV1::IdempotencyKey),
        "title" => Some(AgentIssueValidationFieldV1::Title),
        "body" => Some(AgentIssueValidationFieldV1::Body),
        "labels" => Some(AgentIssueValidationFieldV1::Labels),
        "priority" => Some(AgentIssueValidationFieldV1::Priority),
        "clear_priority" => Some(AgentIssueValidationFieldV1::ClearPriority),
        "assignee" => Some(AgentIssueValidationFieldV1::Assignee),
        "clear_assignee" => Some(AgentIssueValidationFieldV1::ClearAssignee),
        "after_sequence" => Some(AgentIssueValidationFieldV1::AfterSequence),
        "handoffs_before_sequence" => Some(AgentIssueValidationFieldV1::HandoffsBeforeSequence),
        "review_assignment_id" => Some(AgentIssueValidationFieldV1::ReviewAssignmentId),
        "display_number" => Some(AgentIssueValidationFieldV1::DisplayNumber),
        "order" => Some(AgentIssueValidationFieldV1::Order),
        "title_contains" => Some(AgentIssueValidationFieldV1::TitleContains),
        "project_id" => Some(AgentIssueValidationFieldV1::ProjectId),
        "include_issue" => Some(AgentIssueValidationFieldV1::IncludeIssue),
        "note" => Some(AgentIssueValidationFieldV1::Note),
        "fields" => Some(AgentIssueValidationFieldV1::Fields),
        "related_to" => Some(AgentIssueValidationFieldV1::RelatedTo),
        "blocked_by_issue_id" => Some(AgentIssueValidationFieldV1::BlockedByIssueId),
        "blocked_by_display_number" => Some(AgentIssueValidationFieldV1::BlockedByDisplayNumber),
        "action" => Some(AgentIssueValidationFieldV1::Action),
        "replace_body" => Some(AgentIssueValidationFieldV1::ReplaceBody),
        "auto_dispatch" => Some(AgentIssueValidationFieldV1::AutoDispatch),
        _ => None,
    }
}

fn hint(
    class: AgentIssueValidationClassV1,
    field: Option<AgentIssueValidationFieldV1>,
) -> AgentIssueValidationV1 {
    AgentIssueValidationV1 { class, field }
}

/// Decode one existing strict DTO after bounded object/field classification.
/// `List` is the only guarded verb that accepts null as its default request.
pub fn decode<T: DeserializeOwned>(
    kind: AgentIssueRequestKind,
    value: &Value,
) -> Result<T, AgentIssueValidationV1> {
    if value.is_null() && matches!(kind, AgentIssueRequestKind::List) {
        return serde_json::from_value(Value::Object(Default::default()))
            .map_err(|_| hint(AgentIssueValidationClassV1::InvalidShape, None));
    }
    let Some(object) = value.as_object() else {
        return Err(hint(AgentIssueValidationClassV1::InvalidShape, None));
    };
    if object
        .keys()
        .any(|key| !kind.allowed().contains(&key.as_str()))
    {
        return Err(hint(AgentIssueValidationClassV1::UnknownField, None));
    }
    if let Some(missing) = kind
        .required()
        .iter()
        .find(|name| !object.contains_key(**name))
    {
        return Err(hint(
            AgentIssueValidationClassV1::MissingField,
            field(missing),
        ));
    }

    let encoded = serde_json::to_vec(value)
        .map_err(|_| hint(AgentIssueValidationClassV1::InvalidShape, None))?;
    let mut deserializer = serde_json::Deserializer::from_slice(&encoded);
    match serde_path_to_error::deserialize::<_, T>(&mut deserializer) {
        Ok(decoded) => Ok(decoded),
        Err(error) => {
            let public_field = error
                .path()
                .iter()
                .next()
                .and_then(|segment| match segment {
                    serde_path_to_error::Segment::Map { key } => field(key),
                    serde_path_to_error::Segment::Seq { .. }
                    | serde_path_to_error::Segment::Enum { .. }
                    | serde_path_to_error::Segment::Unknown => None,
                });
            Err(hint(
                AgentIssueValidationClassV1::InvalidField,
                public_field,
            ))
        }
    }
}

/// Exactly one of `issue_id` and `display_number`. Both present is an
/// invalid field; neither present is a missing field.
fn require_one_issue_target(
    issue_id: Option<uuid::Uuid>,
    display_number: Option<i64>,
) -> Result<(), AgentIssueValidationV1> {
    match (issue_id, display_number) {
        (Some(_), None) | (None, Some(_)) => Ok(()),
        (Some(_), Some(_)) => Err(hint(
            AgentIssueValidationClassV1::InvalidField,
            Some(AgentIssueValidationFieldV1::DisplayNumber),
        )),
        (None, None) => Err(hint(
            AgentIssueValidationClassV1::MissingField,
            Some(AgentIssueValidationFieldV1::IssueId),
        )),
    }
}

pub fn decode_list(value: &Value) -> Result<AgentListIssuesRequestV1, AgentIssueValidationV1> {
    let mut request: AgentListIssuesRequestV1 = decode(AgentIssueRequestKind::List, value)?;
    // Cursor, title_contains, labels and limit bounds; the hint names the field.
    request
        .validate()
        .map_err(|(field, _)| hint(AgentIssueValidationClassV1::InvalidField, Some(field)))?;
    let mut seen = std::collections::HashSet::with_capacity(request.labels.len());
    request.labels.retain(|label| seen.insert(label.clone()));
    Ok(request)
}
pub fn decode_get(value: &Value) -> Result<AgentGetIssueRequestV1, AgentIssueValidationV1> {
    let request: AgentGetIssueRequestV1 = decode(AgentIssueRequestKind::Get, value)?;
    require_one_issue_target(request.issue_id, request.display_number)?;
    if request.handoffs_before_sequence.is_some_and(|n| n < 1) {
        return Err(hint(
            AgentIssueValidationClassV1::InvalidField,
            Some(AgentIssueValidationFieldV1::HandoffsBeforeSequence),
        ));
    }
    Ok(request)
}
pub fn decode_update(value: &Value) -> Result<AgentUpdateIssueRequestV1, AgentIssueValidationV1> {
    let request: AgentUpdateIssueRequestV1 = decode(AgentIssueRequestKind::Update, value)?;
    require_one_issue_target(request.issue_id, request.display_number)?;
    if let Some(&conflict) = request.handoff_conflicts().first() {
        return Err(hint(
            AgentIssueValidationClassV1::FieldConflict,
            Some(conflict),
        ));
    }
    Ok(request)
}
pub fn decode_update_status(
    value: &Value,
) -> Result<AgentUpdateIssueStatusRequestV1, AgentIssueValidationV1> {
    let request: AgentUpdateIssueStatusRequestV1 =
        decode(AgentIssueRequestKind::UpdateStatus, value)?;
    require_one_issue_target(request.issue_id, request.display_number)?;
    Ok(request)
}
pub fn decode_archive(value: &Value) -> Result<AgentArchiveIssueRequestV1, AgentIssueValidationV1> {
    decode(AgentIssueRequestKind::Archive, value)
}
pub fn decode_restore(value: &Value) -> Result<AgentRestoreIssueRequestV1, AgentIssueValidationV1> {
    decode(AgentIssueRequestKind::Restore, value)
}
pub fn decode_set_dependency(
    value: &Value,
) -> Result<AgentSetIssueDependencyRequestV1, AgentIssueValidationV1> {
    let request: AgentSetIssueDependencyRequestV1 =
        decode(AgentIssueRequestKind::SetDependency, value)?;
    require_one_issue_target(request.issue_id, request.display_number)?;
    match (
        request.blocked_by_issue_id,
        request.blocked_by_display_number,
    ) {
        (Some(_), None) | (None, Some(_)) => Ok(request),
        (Some(_), Some(_)) => Err(hint(
            AgentIssueValidationClassV1::InvalidField,
            Some(AgentIssueValidationFieldV1::BlockedByDisplayNumber),
        )),
        (None, None) => Err(hint(
            AgentIssueValidationClassV1::MissingField,
            Some(AgentIssueValidationFieldV1::BlockedByIssueId),
        )),
    }
}
pub fn decode_list_events(
    value: &Value,
) -> Result<IssueEventPageRequestV1, AgentIssueValidationV1> {
    decode(AgentIssueRequestKind::ListEvents, value)
}

pub fn reads_project(store: &crate::store::Store, caller: uuid::Uuid, project: uuid::Uuid) -> bool {
    let probe = |project_id| {
        let request = AgentListIssuesRequestV1 {
            project_id,
            related_to: Some("x".into()),
            limit: Some(1),
            ..Default::default()
        };
        store.agent_list_issues(caller, &request).is_ok()
    };
    probe(Some(project))
        || (probe(None)
            && store
                .get_session(caller)
                .is_ok_and(|s| s.is_some_and(|s| s.project_id == Some(project))))
}

/// #3442: the `AgentCreateIssue` result, whose advisory `possibly_related` rows
/// go only to a `caller` that holds the `AgentListIssues` read for the new
/// Issue's project (an owning-Epic lead, an approved manager, or the bound
/// worker, topology node or reviewer of that project). They disclose Issue
/// summaries, so any other caller gets none.
pub fn create_result(
    store: &crate::store::Store,
    caller: uuid::Uuid,
    filed_id: uuid::Uuid,
    new: &NewIssue,
    outcome: crate::store::IdempotentIssueCreate,
) -> AgentCreateIssueResult {
    let possibly_related = match reads_project(store, caller, new.project_id) {
        true => store.related_for_create(new, &outcome),
        false => Vec::new(),
    };
    // #8695: only this filing's own Issue names inherited labels; a dedupe discloses no other Issue's.
    let inherited_labels = if outcome.issue.id == filed_id {
        let added = outcome.issue.labels.iter();
        added
            .filter(|label| !new.labels.contains(label))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let excluded_by_scope = outcome.issue.id == filed_id
        && outcome.evidence_added_to.is_none()
        && outcome.recorded_in_overflow.is_none()
        && store.dispatch_scope_excludes_filing(caller, &outcome.issue);
    AgentCreateIssueResult {
        evidence_added_to: outcome.evidence_added_to,
        recorded_in_overflow: outcome.recorded_in_overflow,
        issue: outcome.issue,
        deduplicated: outcome.deduplicated,
        possibly_related,
        inherited_labels,
        excluded_by_scope,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::rpc::{
        AgentIssueValidationClassV1 as Class, AgentIssueValidationFieldV1 as Field,
    };

    #[test]
    fn list_preserves_null_default_and_other_roots_fail_closed() {
        assert!(decode_list(&Value::Null).is_ok());
        let error = decode_get(&Value::Null).unwrap_err();
        assert_eq!(error.class, Class::InvalidShape);
        assert_eq!(error.field, None);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn agent_issue_validation_ready_field_decodes_and_invalid_values_receive_typed_hints() {
        let decoded = decode_list(&serde_json::json!({"ready": true})).unwrap();
        assert!(decoded.ready);

        let error = decode_list(&serde_json::json!({"ready": "yes"})).unwrap_err();
        assert_eq!(error.class, Class::InvalidField);
        assert_eq!(error.field, Some(Field::Ready));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn agent_issue_validation_eligible_for_dispatch_decodes_and_names_its_field_1261() {
        let decoded = decode_list(&serde_json::json!({"eligible_for_dispatch": true})).unwrap();
        assert!(decoded.eligible_for_dispatch);

        let error = decode_list(&serde_json::json!({"eligible_for_dispatch": "yes"})).unwrap_err();
        assert_eq!(error.class, Class::InvalidField);
        assert_eq!(error.field, Some(Field::EligibleForDispatch));
    }

    /// The wire `next_action` of the refusal a list request produces.
    fn list_refusal_next_action(value: &Value) -> (AgentIssueValidationV1, String) {
        let validation = decode_list(value).unwrap_err();
        let error = crate::error::normalize_agent_issue_error(
            crate::error::agent_issue_list_invalid_request(validation.clone()),
        );
        let crate::error::DaemonError::StructuredRpc { data, .. } = error else {
            panic!("list refusal must be a structured Issue envelope");
        };
        let envelope: rsi_common::rpc::AgentIssueErrorV1 = serde_json::from_value(data).unwrap();
        assert_eq!(envelope.validation, Some(validation.clone()));
        (validation, envelope.next_action)
    }

    /// #184: every `AgentListIssues` invalid_request names its field and fix.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn list_refusals_name_their_field_and_fix() {
        // (request, class, field, text the next_action must carry)
        let cases: Vec<(Value, Class, Option<Field>, &[&str])> = vec![
            (
                serde_json::json!({"query": "manager_ledger"}),
                Class::UnknownField,
                None,
                &["an unknown field", "title_contains", "no `query` field"],
            ),
            (
                serde_json::json!([1]),
                Class::InvalidShape,
                None,
                &["JSON object", "title_contains"],
            ),
            (
                serde_json::json!({"status": "open"}),
                Class::InvalidField,
                Some(Field::Status),
                &["params.status", "Open, InProgress, Closed, Cancelled"],
            ),
            (
                serde_json::json!({"archive": "none"}),
                Class::InvalidField,
                Some(Field::Archive),
                &["params.archive", "Active, Archived, All"],
            ),
            (
                serde_json::json!({"limit": 0}),
                Class::InvalidField,
                Some(Field::Limit),
                &["params.limit", "1..=256"],
            ),
            (
                serde_json::json!({"limit": 500}),
                Class::InvalidField,
                Some(Field::Limit),
                &["params.limit", "1..=256"],
            ),
            (
                serde_json::json!({"order": "up"}),
                Class::InvalidField,
                Some(Field::Order),
                &["params.order", "asc or desc"],
            ),
            (
                serde_json::json!({"fields": "everything"}),
                Class::InvalidField,
                Some(Field::Fields),
                &["params.fields", "summary or full"],
            ),
            (
                serde_json::json!({"title_contains": ""}),
                Class::InvalidField,
                Some(Field::TitleContains),
                &["params.title_contains", "1..=128"],
            ),
            (
                serde_json::json!({"labels": [""]}),
                Class::InvalidField,
                Some(Field::Labels),
                &["params.labels", "at most 16"],
            ),
            (
                serde_json::json!({"cursor": {"display_number": 0, "issue_id": uuid::Uuid::nil()}}),
                Class::InvalidField,
                Some(Field::Cursor),
                &["params.cursor", "next_cursor"],
            ),
            (
                serde_json::json!({"project_id": "not-a-uuid"}),
                Class::InvalidField,
                Some(Field::ProjectId),
                &["params.project_id", "UUID"],
            ),
        ];
        for (request, class, field, expected) in cases {
            let (validation, next_action) = list_refusal_next_action(&request);
            assert_eq!(validation.class, class, "{request}");
            assert_eq!(validation.field, field, "{request}");
            assert_ne!(
                next_action, "correct the request fields and retry",
                "{request}"
            );
            for text in expected {
                assert!(next_action.contains(text), "{request}: {next_action}");
            }
            // Static text: the caller's own value is never echoed back.
            assert!(!next_action.contains("manager_ledger"), "{next_action}");
        }
        // An unbound caller's valid requests decode as before.
        for request in [
            serde_json::json!({}),
            serde_json::json!({"status": "Open"}),
            serde_json::json!({"labels": ["kaizen"], "limit": 256}),
        ] {
            assert!(decode_list(&request).is_ok(), "{request}");
        }
    }

    /// The generic (non-list) wording still names the field and the catalog.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn non_list_refusals_name_their_field() {
        let validation = decode_get(&serde_json::json!({})).unwrap_err();
        let text = rsi_common::rpc::agent_issue_invalid_request_next_action(false, &validation);
        assert!(
            text.starts_with("params.issue_id: required; add it and retry"),
            "{text}"
        );
        assert!(text.contains("display_number"), "{text}");
        let validation = decode_get(&serde_json::json!({"nope": 1})).unwrap_err();
        let text = rsi_common::rpc::agent_issue_invalid_request_next_action(false, &validation);
        assert!(text.contains("an unknown field") && text.contains("AgentGetAuthorityCatalog"));
    }

    /// #6234: the dominant AgentUpdateIssue refusal was a call naming both
    /// `issue_id` and `display_number` (or neither); the refusal must say the
    /// rule broken ("exactly one"), not just blame one field.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn update_issue_target_refusals_name_the_exactly_one_rule() {
        let id = "2f751b7a-bd3b-5e7b-bd6e-060493935e93";
        let base =
            serde_json::json!({"expected_row_version": 1, "idempotency_key": "k", "handoff": "h"});
        let mut both = base.clone();
        both["issue_id"] = id.into();
        both["display_number"] = 6233.into();
        let validation = decode_update(&both).unwrap_err();
        assert_eq!(validation.class, Class::InvalidField);
        assert_eq!(validation.field, Some(Field::DisplayNumber));
        let text = rsi_common::rpc::agent_issue_invalid_request_next_action(false, &validation);
        assert!(
            text.contains("exactly one of issue_id and display_number"),
            "{text}"
        );
        let validation = decode_update(&base).unwrap_err();
        assert_eq!(validation.class, Class::MissingField);
        let text = rsi_common::rpc::agent_issue_invalid_request_next_action(false, &validation);
        assert!(text.contains("display_number instead"), "{text}");
        let mut one = base.clone();
        one["display_number"] = 6233.into();
        assert!(decode_update(&one).is_ok());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn update_issue_auto_dispatch_retry_is_sent_alone_8828() {
        let alone = serde_json::json!({
            "display_number": 8828, "expected_row_version": 1,
            "idempotency_key": "k", "auto_dispatch": "retry"
        });
        assert!(decode_update(&alone).is_ok());
        for (name, value) in [
            ("labels", serde_json::json!(["kaizen"])),
            ("handoff", serde_json::json!("h")),
        ] {
            let mut mixed = alone.clone();
            mixed[name] = value;
            let validation = decode_update(&mixed).unwrap_err();
            assert_eq!(
                (validation.class, validation.field),
                (Class::FieldConflict, Some(Field::AutoDispatch))
            );
            let text = rsi_common::rpc::agent_issue_invalid_request_next_action(false, &validation);
            assert!(text.contains("send auto_dispatch alone"), "{text}");
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn update_issue_handoff_with_another_field_names_the_field_and_rule_7951() {
        let alone = serde_json::json!({
            "display_number": 7951, "expected_row_version": 1,
            "idempotency_key": "k", "handoff": "h"
        });
        assert!(decode_update(&alone).is_ok());
        for (name, value, field) in [
            ("title", serde_json::json!("t"), Field::Title),
            ("body", serde_json::json!("b"), Field::Body),
            ("labels", serde_json::json!(["kaizen"]), Field::Labels),
            ("priority", serde_json::json!(2), Field::Priority),
            (
                "clear_priority",
                serde_json::json!(true),
                Field::ClearPriority,
            ),
            ("assignee", serde_json::json!("a"), Field::Assignee),
            (
                "clear_assignee",
                serde_json::json!(true),
                Field::ClearAssignee,
            ),
            ("replace_body", serde_json::json!(true), Field::ReplaceBody),
        ] {
            let mut mixed = alone.clone();
            mixed[name] = value;
            let validation = decode_update(&mixed).unwrap_err();
            assert_eq!(
                (validation.class, validation.field),
                (Class::FieldConflict, Some(field))
            );
            let error = crate::error::normalize_agent_issue_error(
                crate::error::agent_issue_invalid_request(validation),
            );
            let crate::error::DaemonError::StructuredRpc { data, .. } = error else {
                panic!("update refusal must be a structured Issue envelope");
            };
            assert_eq!(data["validation"]["class"], "field_conflict", "{name}");
            assert_eq!(data["validation"]["field"], name);
            let next_action = data["next_action"].as_str().unwrap();
            assert!(
                next_action.starts_with(&format!(
                    "params.{name}: cannot be combined with handoff; send handoff alone"
                )),
                "{next_action}"
            );
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn get_handoffs_before_sequence_is_optional_and_at_least_one() {
        let plain = decode_get(&serde_json::json!({"display_number": 5})).unwrap();
        assert_eq!(plain.handoffs_before_sequence, None);
        let paged =
            decode_get(&serde_json::json!({"display_number": 5, "handoffs_before_sequence": 4}))
                .unwrap();
        assert_eq!(paged.handoffs_before_sequence, Some(4));
        for bad in [
            serde_json::json!(0),
            serde_json::json!(-3),
            serde_json::json!("x"),
        ] {
            let error = decode_get(
                &serde_json::json!({"display_number": 5, "handoffs_before_sequence": bad}),
            )
            .unwrap_err();
            assert_eq!(error.class, Class::InvalidField);
            assert_eq!(error.field, Some(Field::HandoffsBeforeSequence));
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn get_accepts_one_typed_review_selector_8687() {
        let selected = uuid::Uuid::new_v4();
        let request =
            decode_get(&serde_json::json!({"display_number": 5, "review_assignment_id": selected}))
                .unwrap();
        assert_eq!(request.review_assignment_id, Some(selected));
        let error =
            decode_get(&serde_json::json!({"display_number": 5, "review_assignment_id": "x"}))
                .unwrap_err();
        assert_eq!(error.class, Class::InvalidField);
        assert_eq!(error.field, Some(Field::ReviewAssignmentId));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn issue_target_accepts_exactly_one_of_issue_id_and_display_number() {
        let issue_id = uuid::Uuid::new_v4();
        let by_number = decode_get(&serde_json::json!({"display_number": 1039})).unwrap();
        assert_eq!(by_number.display_number, Some(1039));
        assert_eq!(by_number.issue_id, None);
        let by_id = decode_get(&serde_json::json!({"issue_id": issue_id})).unwrap();
        assert_eq!(by_id.issue_id, Some(issue_id));

        let both = decode_get(&serde_json::json!({"issue_id": issue_id, "display_number": 7}))
            .unwrap_err();
        assert_eq!(both.class, Class::InvalidField);
        let neither = decode_get(&serde_json::json!({})).unwrap_err();
        assert_eq!(neither.class, Class::MissingField);
        assert_eq!(neither.field, Some(Field::IssueId));

        let mutation = serde_json::json!({
            "display_number": 12,
            "expected_row_version": 1,
            "idempotency_key": "k",
            "status": "Closed",
            "title": "t",
        });
        let mut status_request = mutation.clone();
        status_request.as_object_mut().unwrap().remove("title");
        assert_eq!(
            decode_update_status(&status_request)
                .unwrap()
                .display_number,
            Some(12)
        );
        let mut update_request = mutation;
        update_request.as_object_mut().unwrap().remove("status");
        assert_eq!(
            decode_update(&update_request).unwrap().display_number,
            Some(12)
        );
        update_request
            .as_object_mut()
            .unwrap()
            .insert("issue_id".into(), serde_json::json!(issue_id));
        assert_eq!(
            decode_update(&update_request).unwrap_err().class,
            Class::InvalidField
        );
        assert_eq!(
            decode_update(&serde_json::json!({
                "expected_row_version": 1,
                "idempotency_key": "k"
            }))
            .unwrap_err()
            .class,
            Class::MissingField
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn list_decodes_order_and_bounds_title_contains() {
        use rsi_common::rpc::IssueListOrderV1;
        let request =
            decode_list(&serde_json::json!({"order": "desc", "title_contains": "cat"})).unwrap();
        assert_eq!(request.order, IssueListOrderV1::Desc);
        assert_eq!(request.title_contains.as_deref(), Some("cat"));
        assert_eq!(
            decode_list(&Value::Null).unwrap().order,
            IssueListOrderV1::Asc
        );
        let bad_order = decode_list(&serde_json::json!({"order": "sideways"})).unwrap_err();
        assert_eq!(bad_order.field, Some(Field::Order));
        for needle in [String::new(), "x".repeat(129)] {
            let error = decode_list(&serde_json::json!({"title_contains": needle})).unwrap_err();
            assert_eq!(error.class, Class::InvalidField);
            assert_eq!(error.field, Some(Field::TitleContains));
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn list_bounds_and_deduplicates_labels() {
        let accepted = (0..16)
            .map(|index| format!("label-{index}"))
            .collect::<Vec<_>>();
        let request = decode_list(&serde_json::json!({"labels": accepted})).unwrap();
        assert_eq!(request.labels.len(), 16);

        let too_many = (0..17)
            .map(|index| format!("label-{index}"))
            .collect::<Vec<_>>();
        let error = decode_list(&serde_json::json!({"labels": too_many})).unwrap_err();
        assert_eq!(error.class, Class::InvalidField);
        assert_eq!(error.field, Some(Field::Labels));

        let error = decode_list(&serde_json::json!({"labels": ["x".repeat(65)]})).unwrap_err();
        assert_eq!(error.class, Class::InvalidField);
        assert_eq!(error.field, Some(Field::Labels));

        let request = decode_list(&serde_json::json!({"labels": ["kaizen", "kaizen"]})).unwrap();
        assert_eq!(request.labels, ["kaizen"]);
    }

    #[test]
    fn classifier_never_echoes_unknown_keys_and_uses_stable_precedence() {
        let error =
            decode_get(&serde_json::json!({"token/secret": "never", "issue_id": 7})).unwrap_err();
        assert_eq!(error.class, Class::UnknownField);
        assert_eq!(error.field, None);
        let encoded = serde_json::to_string(&error).unwrap();
        assert!(!encoded.contains("token/secret"));
        assert!(!encoded.contains("never"));
        let error = decode_update(&serde_json::json!({
            "title": "x",
            "expected_row_version": 1,
            "idempotency_key": "k"
        }))
        .unwrap_err();
        assert_eq!(error.class, Class::MissingField);
        assert_eq!(error.field, Some(Field::IssueId));
    }

    #[test]
    fn all_seven_request_kinds_accept_current_shapes_and_reject_invalid_roots() {
        type Decode = fn(&Value) -> Result<(), AgentIssueValidationV1>;
        let issue_id = uuid::Uuid::new_v4();
        let cases: [(&str, Value, Decode); 7] = [
            ("list", serde_json::json!({}), |value| {
                decode_list(value).map(drop)
            }),
            ("get", serde_json::json!({"issue_id": issue_id}), |value| {
                decode_get(value).map(drop)
            }),
            (
                "update",
                serde_json::json!({
                    "issue_id": issue_id,
                    "expected_row_version": 1,
                    "idempotency_key": "update-1"
                }),
                |value| decode_update(value).map(drop),
            ),
            (
                "update_status",
                serde_json::json!({
                    "issue_id": issue_id,
                    "status": "Open",
                    "expected_row_version": 1,
                    "idempotency_key": "status-1"
                }),
                |value| decode_update_status(value).map(drop),
            ),
            (
                "archive",
                serde_json::json!({
                    "issue_id": issue_id,
                    "expected_row_version": 1,
                    "idempotency_key": "archive-1"
                }),
                |value| decode_archive(value).map(drop),
            ),
            (
                "restore",
                serde_json::json!({
                    "issue_id": issue_id,
                    "expected_row_version": 1,
                    "idempotency_key": "restore-1"
                }),
                |value| decode_restore(value).map(drop),
            ),
            (
                "list_events",
                serde_json::json!({"issue_id": issue_id}),
                |value| decode_list_events(value).map(drop),
            ),
        ];

        for (name, valid, decode) in cases {
            assert!(decode(&valid).is_ok(), "valid {name} request");
            let error = decode(&serde_json::json!([])).unwrap_err();
            assert_eq!(error.class, Class::InvalidShape, "request: {name}");
            assert_eq!(error.field, None, "request: {name}");
        }
    }

    #[test]
    fn all_required_and_known_invalid_fields_map_to_closed_public_names() {
        let issue_id = uuid::Uuid::new_v4();
        for (error, expected_field) in [
            (
                decode_get(&serde_json::json!({})).unwrap_err(),
                Field::IssueId,
            ),
            (
                decode_update(&serde_json::json!({"issue_id": issue_id})).unwrap_err(),
                Field::ExpectedRowVersion,
            ),
            (
                decode_update_status(&serde_json::json!({"issue_id": issue_id})).unwrap_err(),
                Field::Status,
            ),
            (
                decode_archive(&serde_json::json!({"issue_id": issue_id})).unwrap_err(),
                Field::ExpectedRowVersion,
            ),
            (
                decode_restore(&serde_json::json!({
                    "issue_id": issue_id,
                    "expected_row_version": 1
                }))
                .unwrap_err(),
                Field::IdempotencyKey,
            ),
            (
                decode_list_events(&serde_json::json!({})).unwrap_err(),
                Field::IssueId,
            ),
        ] {
            assert_eq!(error.class, Class::MissingField);
            assert_eq!(error.field, Some(expected_field));
        }

        for (error, expected_field) in [
            (
                decode_list(&serde_json::json!({"status": 7})).unwrap_err(),
                Field::Status,
            ),
            (
                decode_get(&serde_json::json!({"issue_id": 7})).unwrap_err(),
                Field::IssueId,
            ),
            (
                decode_update(&serde_json::json!({
                    "issue_id": issue_id,
                    "expected_row_version": "one",
                    "idempotency_key": "update-2"
                }))
                .unwrap_err(),
                Field::ExpectedRowVersion,
            ),
            (
                decode_update_status(&serde_json::json!({
                    "issue_id": issue_id,
                    "status": 7,
                    "expected_row_version": 1,
                    "idempotency_key": "status-2"
                }))
                .unwrap_err(),
                Field::Status,
            ),
            (
                decode_archive(&serde_json::json!({
                    "issue_id": issue_id,
                    "expected_row_version": 1,
                    "idempotency_key": 7
                }))
                .unwrap_err(),
                Field::IdempotencyKey,
            ),
            (
                decode_restore(&serde_json::json!({
                    "issue_id": issue_id,
                    "expected_row_version": "one",
                    "idempotency_key": "restore-2"
                }))
                .unwrap_err(),
                Field::ExpectedRowVersion,
            ),
            (
                decode_list_events(&serde_json::json!({
                    "issue_id": issue_id,
                    "after_sequence": "zero"
                }))
                .unwrap_err(),
                Field::AfterSequence,
            ),
        ] {
            assert_eq!(error.class, Class::InvalidField);
            assert_eq!(error.field, Some(expected_field));
        }
    }

    #[test]
    fn a_dependency_change_names_each_endpoint_exactly_once_8494() {
        let base = serde_json::json!({
            "display_number": 2, "blocked_by_display_number": 1,
            "action": "add", "idempotency_key": "dep-1"
        });
        assert_eq!(
            decode_set_dependency(&base)
                .unwrap()
                .blocked_by_display_number,
            Some(1)
        );
        let mut unblocked = base.clone();
        unblocked
            .as_object_mut()
            .unwrap()
            .remove("blocked_by_display_number");
        let mut doubled = base.clone();
        doubled["blocked_by_issue_id"] = serde_json::json!(uuid::Uuid::new_v4());
        let mut unknown_action = base;
        unknown_action["action"] = serde_json::json!("replace");
        for (value, class, field) in [
            (unblocked, Class::MissingField, Field::BlockedByIssueId),
            (doubled, Class::InvalidField, Field::BlockedByDisplayNumber),
            (unknown_action, Class::InvalidField, Field::Action),
        ] {
            let error = decode_set_dependency(&value).unwrap_err();
            assert_eq!((error.class, error.field), (class, Some(field)));
        }
    }

    #[test]
    fn nested_decode_path_collapses_to_allowlisted_top_level_field() {
        let error =
            decode_list(&serde_json::json!({"cursor": {"issue_id": 7, "display_number": 1}}))
                .unwrap_err();
        assert_eq!(error.class, Class::InvalidField);
        assert_eq!(error.field, Some(Field::Cursor));
    }

    #[test]
    fn classifier_metadata_matches_the_common_catalog_schemas() {
        for kind in [
            AgentIssueRequestKind::List,
            AgentIssueRequestKind::Get,
            AgentIssueRequestKind::Update,
            AgentIssueRequestKind::UpdateStatus,
            AgentIssueRequestKind::Archive,
            AgentIssueRequestKind::Restore,
            AgentIssueRequestKind::ListEvents,
            AgentIssueRequestKind::SetDependency,
        ] {
            let schema = kind.verb().descriptor().parameters();
            let mut properties = schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>();
            let mut allowed = kind.allowed().to_vec();
            properties.sort_unstable();
            allowed.sort_unstable();
            assert_eq!(properties, allowed);

            let required = schema["required"]
                .as_array()
                .map(|fields| {
                    fields
                        .iter()
                        .map(|field| field.as_str().unwrap())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            assert_eq!(required, kind.required());
        }
    }
}
