//! #3566: the wire request of the operator-only main-push consent.
//! #9461: shared by the daemon handler and the operator to-do command check,
//! #9461: so a to-do command is refused when the item is written, not when run.

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use uuid::Uuid;

/// #3566: most a grant may last, in hours.
pub const AUTHORIZE_MAIN_PUSH_MAX_HOURS: i64 = 24;
/// #3566: longest `operator_note`, in bytes.
pub const AUTHORIZE_MAIN_PUSH_MAX_NOTE_BYTES: usize = 4096;
/// #3566: the request fields a refusal may name, in the order they are checked.
pub const AUTHORIZE_MAIN_PUSH_FIELDS: [&str; 6] = [
    "idempotency_key",
    "remote_url",
    "ref",
    "target_sha",
    "expires_at",
    "operator_note",
];

/// #3566: `AuthorizeMainPush {idempotency_key, remote_url, ref, target_sha,
/// #3566: expires_at, operator_note}`, one exact expiring consent for a push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizeMainPushRequestV1 {
    pub idempotency_key: Uuid,
    pub remote_url: String,
    /// #3566: the wire field `ref`.
    pub target_ref: String,
    pub target_sha: String,
    pub expires_at: DateTime<Utc>,
    pub operator_note: String,
}

impl AuthorizeMainPushRequestV1 {
    /// #9461: decode and check one request, naming the first failing field.
    /// #9461: the failing field and why its value is refused.
    pub fn parse(value: &Value, now: DateTime<Utc>) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "params must be a JSON object".to_string())?;
        if let Some(unknown) = object
            .keys()
            .find(|key| !AUTHORIZE_MAIN_PUSH_FIELDS.contains(&key.as_str()))
        {
            return Err(format!(
                "unknown field `{unknown}`; the request takes {}",
                AUTHORIZE_MAIN_PUSH_FIELDS.join(", ")
            ));
        }
        let text = |field: &str| {
            object
                .get(field)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("field `{field}` is required and must be a string"))
        };
        let request = Self {
            idempotency_key: Uuid::parse_str(text("idempotency_key")?).map_err(|_| {
                "field `idempotency_key` must be a UUID (for example \
                 00000000-0000-4000-8000-000000000001)"
                    .to_string()
            })?,
            remote_url: text("remote_url")?.to_string(),
            target_ref: text("ref")?.to_string(),
            target_sha: text("target_sha")?.to_string(),
            expires_at: DateTime::parse_from_rfc3339(text("expires_at")?)
                .map_err(|_| "field `expires_at` must be an RFC3339 timestamp".to_string())?
                .with_timezone(&Utc),
            operator_note: text("operator_note")?.to_string(),
        };
        request.validate_at(now)?;
        Ok(request)
    }

    /// #3566: check a decoded request against the grant's limits at `now`.
    /// #3566: the failing field and why its value is refused.
    pub fn validate_at(&self, now: DateTime<Utc>) -> Result<(), String> {
        if self.remote_url.trim().is_empty()
            || self.remote_url.trim() != self.remote_url
            || self.remote_url.chars().any(char::is_control)
        {
            return Err("field `remote_url` must be the exact nonempty Git push URL".to_string());
        }
        if self.target_ref != "refs/heads/main" {
            return Err("field `ref` must be refs/heads/main".to_string());
        }
        if self.target_sha.len() != 40
            || !self
                .target_sha
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || self.target_sha.bytes().all(|b| b == b'0')
        {
            return Err(
                "field `target_sha` must be a nonzero lowercase 40-hex commit SHA".to_string(),
            );
        }
        if self.expires_at <= now
            || self.expires_at > now + Duration::hours(AUTHORIZE_MAIN_PUSH_MAX_HOURS)
        {
            return Err(format!(
                "field `expires_at` must be in the next {AUTHORIZE_MAIN_PUSH_MAX_HOURS} hours"
            ));
        }
        if self.operator_note.trim().is_empty()
            || self.operator_note.len() > AUTHORIZE_MAIN_PUSH_MAX_NOTE_BYTES
        {
            return Err(format!(
                "field `operator_note` must contain the operator's consent (1-{AUTHORIZE_MAIN_PUSH_MAX_NOTE_BYTES} bytes)"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::SecondsFormat;

    fn valid(now: DateTime<Utc>) -> Value {
        serde_json::json!({
            "idempotency_key": Uuid::new_v4(),
            "remote_url": "git@example.invalid:team/project.git",
            "ref": "refs/heads/main",
            "target_sha": "a".repeat(40),
            "expires_at": (now + Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Nanos, true),
            "operator_note": "Approve this exact main push once",
        })
    }

    #[test]
    fn a_valid_request_round_trips_and_every_field_is_named_when_refused() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let value = valid(now);
        let request = AuthorizeMainPushRequestV1::parse(&value, now).unwrap();
        assert_eq!(request.target_ref, "refs/heads/main");
        for (field, value) in [
            ("idempotency_key", serde_json::json!("main-67eb85fc-r1")),
            ("idempotency_key", serde_json::json!(7)),
            ("remote_url", serde_json::json!("")),
            ("remote_url", serde_json::json!("remote\nother")),
            ("ref", serde_json::json!("refs/heads/rolling")),
            ("target_sha", serde_json::json!("0".repeat(40))),
            ("target_sha", serde_json::json!("A".repeat(40))),
            ("target_sha", serde_json::json!("a".repeat(39))),
            (
                "expires_at",
                serde_json::json!((now - Duration::minutes(1)).to_rfc3339()),
            ),
            (
                "expires_at",
                serde_json::json!((now + Duration::hours(25)).to_rfc3339()),
            ),
            ("expires_at", serde_json::json!("soon")),
            ("operator_note", serde_json::json!(" ")),
            ("unknown", serde_json::json!(true)),
        ] {
            let mut params = valid(now);
            params[field] = value;
            let err = AuthorizeMainPushRequestV1::parse(&params, now).unwrap_err();
            assert!(err.contains(field), "{field}: {err}");
        }
        let mut missing = valid(now);
        missing.as_object_mut().unwrap().remove("expires_at");
        let err = AuthorizeMainPushRequestV1::parse(&missing, now).unwrap_err();
        assert!(err.contains("expires_at"), "{err}");
        assert!(AuthorizeMainPushRequestV1::parse(&Value::Null, now).is_err());
    }
}
