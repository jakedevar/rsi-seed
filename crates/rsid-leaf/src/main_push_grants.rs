//! The main-push grants that back a closed operator to-do (#5985).
//!
//! `AuthorizeMainPush` writes one JSON grant per file under the consent
//! directory. A to-do about a main push is closed once the operator wrote the
//! grant, so the PM's close notice names the grant's exact SHA.

use std::path::Path;

use chrono::{DateTime, Utc};
use rsi_common::operator_todos::OperatorTodoV1;

/// The most grant SHAs one notice names.
const MAX_NOTICE_GRANT_SHAS: usize = 4;

/// Whether an item is about a main push: its words name the consent.
#[must_use]
pub fn operator_todo_concerns_main_push(todo: &OperatorTodoV1) -> bool {
    let text = format!("{} {} {}", todo.title, todo.how, todo.todo_key).to_lowercase();
    ["authorizemainpush", "main push", "main-push", "main_push"]
        .iter()
        .any(|needle| text.contains(needle))
}

fn grant_time(grant: &serde_json::Value, key: &str) -> Option<DateTime<Utc>> {
    let text = grant[key].as_str()?;
    Some(DateTime::parse_from_rfc3339(text).ok()?.with_timezone(&Utc))
}

/// The SHAs of the unexpired grants the operator wrote while a main-push to-do
/// was open (created between the item's creation and its close), newest first.
/// Empty for an item that is not about a main push, an unreadable directory, or
/// a SHA the close note already carries, or no consent directory.
#[must_use]
pub fn main_push_grant_shas(consent_dir: Option<&Path>, todo: &OperatorTodoV1) -> Vec<String> {
    let now = Utc::now();
    let (true, Some(closed_at), Some(Ok(entries))) = (
        operator_todo_concerns_main_push(todo),
        todo.closed_at,
        consent_dir.map(std::fs::read_dir),
    ) else {
        return Vec::new();
    };
    let evidence = todo.evidence.as_deref().unwrap_or_default();
    let mut found: Vec<(DateTime<Utc>, String)> = Vec::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(grant) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        else {
            continue;
        };
        if grant.get("main_promotion").is_some() {
            continue;
        }
        let (Some(created), Some(expires), Some(sha)) = (
            grant_time(&grant, "created_at"),
            grant_time(&grant, "expires_at"),
            grant["target_sha"].as_str(),
        ) else {
            continue;
        };
        if created < todo.created_at || created > closed_at || expires <= now {
            continue;
        }
        if !evidence.contains(sha) && !found.iter().any(|(_, seen)| seen == sha) {
            found.push((created, sha.to_string()));
        }
    }
    found.sort_by(|a, b| b.cmp(a));
    found
        .into_iter()
        .take(MAX_NOTICE_GRANT_SHAS)
        .map(|(_, sha)| sha)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, SecondsFormat};
    use rsi_common::operator_todos::OperatorTodoStatusV1;
    use uuid::Uuid;

    #[test]
    fn main_push_grant_shas_name_the_grants_written_while_the_todo_was_open_5985() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let grant = |name: &str, sha: &str, created: DateTime<Utc>, hours: i64| {
            let body = serde_json::json!({
                "version": 1,
                "target_sha": sha,
                "created_at": created.to_rfc3339_opts(SecondsFormat::Nanos, true),
                "expires_at": (now + Duration::hours(hours))
                    .to_rfc3339_opts(SecondsFormat::Nanos, true),
            });
            std::fs::write(dir.path().join(name), body.to_string()).unwrap();
        };
        let backing = "1".repeat(40);
        grant("a.json", &backing, now - Duration::minutes(5), 1);
        grant("b.json", &"2".repeat(40), now - Duration::days(2), 1); // before the item
        grant("c.json", &"3".repeat(40), now - Duration::minutes(5), -1); // expired
        let promoted = "4".repeat(40);
        let body = serde_json::json!({
            "version": 1,
            "target_sha": promoted,
            "created_at": (now - Duration::minutes(5)).to_rfc3339_opts(SecondsFormat::Nanos, true),
            "expires_at": (now + Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Nanos, true),
            "main_promotion": {},
        });
        std::fs::write(dir.path().join("d.json"), body.to_string()).unwrap();
        std::fs::write(dir.path().join("a.json.used"), "{}").unwrap();
        let todo = OperatorTodoV1 {
            id: Uuid::new_v4(),
            scope: "operator".into(),
            project_id: None,
            todo_key: "main-push".into(),
            title: "authorize the main push".into(),
            how: "seed-rpc AuthorizeMainPush".into(),
            commands: Vec::new(),
            link: None,
            priority: 2,
            added_by: "operator".into(),
            status: OperatorTodoStatusV1::Done,
            evidence: Some("done".into()),
            evidence_observed: false,
            closed_by: Some("operator".into()),
            created_at: now - Duration::hours(1),
            updated_at: now,
            closed_at: Some(now),
        };
        assert_eq!(
            main_push_grant_shas(Some(dir.path()), &todo),
            vec![backing.clone()]
        );
        // A close note that already carries the SHA needs no repeat.
        let noted = OperatorTodoV1 {
            evidence: Some(format!("pushed {backing}")),
            ..todo.clone()
        };
        assert!(main_push_grant_shas(Some(dir.path()), &noted).is_empty());
        // An item that is not about a main push never reads the grants.
        let other = OperatorTodoV1 {
            title: "log in".into(),
            how: "codex login".into(),
            commands: Vec::new(),
            todo_key: "login".into(),
            ..todo
        };
        assert!(main_push_grant_shas(Some(dir.path()), &other).is_empty());
    }
}
