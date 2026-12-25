//! #9461: an operator to-do's `seed-rpc <Verb> --params '<json>'` lines are checked
//! #9461: against the verb's request schema when the item is written, so the refusal
//! #9461: names the field to the manager who wrote it instead of failing the run.
//! #9461: The check covers `AuthorizeMainPush` (#3566) and every advertised Agent*
//! #9461: verb, whose request `seed-rpc` validates before dispatching anyway. A line
//! #9461: this cannot judge from its text is left to the runner: another program, a
//! #9461: shell operator, `--params @FILE` or `--params -`, a word the shell expands,
//! #9461: a verb outside those two sets, or one of `seed-rpc`'s offline operations.
//! #9473: The words are read by `seed-rpc`'s own parser ([`crate::rsi_rpc_args`]), so
//! #9473: a flag form the binary refuses (`--params=<json>`, `--socket=<path>`) is
//! #9473: refused here too, instead of passing the write and failing at the run.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::agent_control_schema::{AgentControlParamErrorV1, AgentControlVerbV1};
use crate::main_push_consent::AuthorizeMainPushRequestV1;
use crate::operator_todos::OPERATOR_TODO_INVALID_REQUEST;

/// #9461: What the manager changes when a line's params fail the verb's schema.
const REFUSED_RPC_FIX: &str = "fix: correct the `--params` JSON so the verb accepts it; an advertised Agent* verb prints its schema with `seed-rpc <Verb> --schema`";

/// #9461: refuse the first line whose `seed-rpc` command the verb's schema refuses,
/// #9461: naming the code, the line number and text, the failing field and the fix;
/// #9461: `now` is when the item is written, so a grant's window starts there.
pub fn check_rpc_commands_at(commands: &[String], now: DateTime<Utc>) -> Result<(), String> {
    for (i, line) in commands.iter().enumerate() {
        check_line(line, now).map_err(|why| {
            format!(
                "{OPERATOR_TODO_INVALID_REQUEST}: `rsi todo run` would refuse line {} ({line}): {why}; {REFUSED_RPC_FIX}",
                i + 1
            )
        })?;
    }
    Ok(())
}

/// #9461: [`check_rpc_commands_at`] at the current time.
pub fn check_rpc_commands(commands: &[String]) -> Result<(), String> {
    check_rpc_commands_at(commands, Utc::now())
}

/// #9473: the earliest `expires_at` a main-push grant line of one item names,
/// #9473: when this check can read it from the line's text.
#[must_use]
pub fn grant_expiry(commands: &[String]) -> Option<DateTime<Utc>> {
    commands
        .iter()
        .filter_map(|line| invocation(line).ok().flatten())
        .filter(|(method, _)| method == "AuthorizeMainPush")
        .filter_map(|(_, params)| {
            params?
                .get("expires_at")?
                .as_str()?
                .parse::<DateTime<Utc>>()
                .ok()
        })
        .min()
}

fn check_line(line: &str, now: DateTime<Utc>) -> Result<(), String> {
    let Some((method, params)) = invocation(line)? else {
        return Ok(());
    };
    check_params(&method, params.as_ref(), now)
}

fn check_params(method: &str, params: Option<&Value>, now: DateTime<Utc>) -> Result<(), String> {
    if method == "AuthorizeMainPush" {
        let params = params.unwrap_or(&Value::Null);
        AuthorizeMainPushRequestV1::parse(params, now).map(drop)?;
        return Ok(());
    }
    let Some(verb) = AgentControlVerbV1::from_method_name(method) else {
        return Ok(());
    };
    // #9461: `seed-rpc` sends `{}` for an Agent* verb written without `--params`.
    let empty = Value::Object(serde_json::Map::new());
    let params = params.unwrap_or(&empty);
    verb.validate_params(params)
        .map_err(|error| describe(method, &error))
}

fn describe(method: &str, error: &AgentControlParamErrorV1) -> String {
    let detail = error
        .constraint
        .as_deref()
        .unwrap_or("the value does not match the verb's schema");
    match error.path.as_deref() {
        Some(path) => format!("field `{path}` of {method} is invalid: {detail}"),
        None => format!("`--params` for {method} is invalid: {detail}"),
    }
}

/// #9461: the method and static params of one line that is a single `seed-rpc`
/// #9461: command; `None` when this check cannot judge the line from its text.
fn invocation(line: &str) -> Result<Option<(String, Option<Value>)>, String> {
    let Some(words) = crate::todo_command_plan::plain_words(line) else {
        return Ok(None);
    };
    let Some((program, rest)) = words.split_first() else {
        return Ok(None);
    };
    if program.rsplit(['/', '\\']).next() != Some("seed-rpc") {
        return Ok(None);
    }
    // #9461: these operations print or validate offline, so their params never
    // #9461: reach the daemon and cannot fail the run.
    if rest
        .iter()
        .any(|word| matches!(word.as_str(), "--schema" | "--validate" | "-h" | "--help"))
        || matches!(
            rest.iter()
                .find(|word| !word.starts_with('-'))
                .map(String::as_str),
            Some("agent" | "list-agent-verbs")
        )
    {
        return Ok(None);
    }
    let parsed = crate::rsi_rpc_args::parse_rsi_rpc_args(rest, false)
        .map_err(|why| format!("`seed-rpc` refuses these words: {why}"))?;
    let Some(method) = parsed.method else {
        return Ok(None);
    };
    let params = match parsed.params {
        // #9461: the file or stdin is read when the command runs, not now.
        Some(value) if value == "-" || value.starts_with('@') => return Ok(None),
        Some(value) => Some(serde_json::from_str(&value).map_err(|error| {
            format!("`--params` is not valid JSON ({error}), which `seed-rpc` refuses")
        })?),
        None => None,
    };
    Ok(Some((method, params)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use uuid::Uuid;

    // #9473: a fixed clock, so no test here depends on the host's time.
    fn fixed_now() -> DateTime<Utc> {
        "2026-01-02T03:04:05Z".parse().unwrap()
    }

    fn params(now: DateTime<Utc>, expires_in_hours: i64, key: &str) -> String {
        serde_json::json!({
            "idempotency_key": key,
            "remote_url": "git@example.invalid:team/project.git",
            "ref": "refs/heads/main",
            "target_sha": "a".repeat(40),
            "expires_at": (now + Duration::hours(expires_in_hours)).to_rfc3339(),
            "operator_note": "Approve this exact main push once",
        })
        .to_string()
    }

    fn grant(now: DateTime<Utc>, expires_in_hours: i64, key: &str) -> String {
        format!(
            "seed-rpc AuthorizeMainPush --params '{}'",
            params(now, expires_in_hours, key)
        )
    }

    #[test]
    fn a_grant_command_inside_the_window_is_accepted_in_every_shape() {
        let now = fixed_now();
        let key = Uuid::new_v4().to_string();
        let json = params(now, 1, &key);
        for command in [
            grant(now, 1, &key),
            format!("seed-rpc --socket /tmp/s AuthorizeMainPush --params '{json}'"),
            format!("seed-rpc -- AuthorizeMainPush --params '{json}'"),
            format!("seed-rpc AuthorizeMainPush --params '{json}' --socket /tmp/s"),
            format!("/home/operator/.rsi/bin/seed-rpc AuthorizeMainPush --params '{json}'"),
            "seed-rpc AgentGetStatus".to_string(),
        ] {
            assert_eq!(
                check_rpc_commands_at(&[command.clone()], now),
                Ok(()),
                "{command}"
            );
        }
    }

    #[test]
    fn the_flag_forms_rsi_rpc_refuses_are_refused_naming_the_word() {
        let now = fixed_now();
        let key = Uuid::new_v4().to_string();
        let json = params(now, 1, &key);
        for (command, word) in [
            (
                format!("seed-rpc --params='{json}' AuthorizeMainPush"),
                "unknown flag `--params=",
            ),
            (
                format!("seed-rpc --socket=/tmp/s AuthorizeMainPush --params '{json}'"),
                "unknown flag `--socket=",
            ),
            (
                "seed-rpc AuthorizeMainPush --params".to_string(),
                "requires a JSON value",
            ),
        ] {
            let err = check_rpc_commands_at(&[command.clone()], now).unwrap_err();
            assert!(
                err.starts_with(OPERATOR_TODO_INVALID_REQUEST)
                    && err.contains(word)
                    && err.contains(&command)
                    && err.contains("fix: "),
                "{command} -> {err}"
            );
        }
    }

    #[test]
    fn the_grant_expiry_is_the_earliest_one_this_check_can_read() {
        let now = fixed_now();
        let key = Uuid::new_v4().to_string();
        assert_eq!(grant_expiry(&["true".to_string()]), None);
        let later = grant(now, 6, &key);
        let sooner = grant(now, 2, &Uuid::new_v4().to_string());
        let earliest = grant_expiry(&[later, "true".to_string(), sooner]).unwrap();
        assert_eq!(
            earliest,
            (now + Duration::hours(2))
                .to_rfc3339()
                .parse::<DateTime<Utc>>()
                .unwrap()
        );
    }

    #[test]
    fn a_bad_idempotency_key_or_expiry_is_refused_naming_the_field_and_line() {
        let now = fixed_now();
        for (command, field) in [
            (grant(now, 1, "main-67eb85fc-r1"), "idempotency_key"),
            (grant(now, 25, &Uuid::new_v4().to_string()), "expires_at"),
            (grant(now, -1, &Uuid::new_v4().to_string()), "expires_at"),
        ] {
            let err = check_rpc_commands_at(&["true".to_string(), command], now).unwrap_err();
            assert!(
                err.starts_with(OPERATOR_TODO_INVALID_REQUEST)
                    && err.contains("line 2 (seed-rpc AuthorizeMainPush")
                    && err.contains(field)
                    && err.contains("fix: "),
                "{err}"
            );
        }
    }

    #[test]
    fn an_advertised_agent_verb_is_checked_and_a_bad_json_payload_is_refused() {
        let now = fixed_now();
        let err = check_rpc_commands_at(
            &["seed-rpc AgentCreateIssue --params '{\"title\":\"t\"}'".to_string()],
            now,
        )
        .unwrap_err();
        assert!(err.contains("AgentCreateIssue"), "{err}");
        let err = check_rpc_commands_at(
            &["seed-rpc AuthorizeMainPush --params '{\"a\":'".to_string()],
            now,
        )
        .unwrap_err();
        assert!(err.contains("not valid JSON"), "{err}");
    }

    #[test]
    fn lines_this_check_cannot_judge_are_left_to_the_runner() {
        let now = fixed_now();
        for command in [
            "git push origin HEAD".to_string(),
            "echo seed-rpc".to_string(),
            "/usr/bin/true seed-rpc AuthorizeMainPush".to_string(),
            "seed-rpc AuthorizeMainPush --params @grant.json".to_string(),
            "seed-rpc AuthorizeMainPush --params -".to_string(),
            "seed-rpc AuthorizeMainPush --params \"$GRANT\"".to_string(),
            "seed-rpc AuthorizeMainPush --params '{\"idempotency_key\":\"x\"}' > out".to_string(),
            "seed-rpc --schema AuthorizeMainPush".to_string(),
            "seed-rpc SomeOperatorVerb --params '{\"idempotency_key\":\"x\"}'".to_string(),
            "seed-rpc -h".to_string(),
            "seed-rpc agent".to_string(),
        ] {
            assert_eq!(
                check_rpc_commands_at(&[command.clone()], now),
                Ok(()),
                "{command}"
            );
        }
    }
}
