//! #9473: the one `seed-rpc` flag parser, shared by the binary and the operator
//! #9473: to-do command check. `seed-rpc` refuses `--params=<json>` and
//! #9473: `--socket=<path>` as `unknown flag`, and the check used to accept
//! #9473: them, so a to-do line in that form passed the write and failed when
//! #9473: the operator ran it. Both callers now read the words here.

/// #9473: what `seed-rpc`'s flags name before the params source is read: the
/// #9473: socket, the positional method and the raw `--params` value exactly as
/// #9473: written (`@FILE` and `-` are read by the caller, never here).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RsiRpcArgs {
    pub socket: Option<String>,
    pub method: Option<String>,
    pub params: Option<String>,
}

/// #9473: read one `seed-rpc` invocation's words exactly as the binary does;
/// #9473: `allow_validate` accepts `--validate`, and every refusal is the
/// #9473: binary's own text, so both callers refuse a word with one message.
pub fn parse_rsi_rpc_args(words: &[String], allow_validate: bool) -> Result<RsiRpcArgs, String> {
    let mut socket = None;
    let mut method = None;
    let mut params = None;
    let mut i = 0;
    while i < words.len() {
        match words[i].as_str() {
            "--" => {
                method = words.get(i + 1).cloned();
                if method.is_none() {
                    return Err("missing method after `--`".to_string());
                }
                i += 2;
            }
            "--socket" => {
                let Some(value) = words.get(i + 1) else {
                    return Err("--socket requires a path".to_string());
                };
                socket = Some(value.clone());
                i += 2;
            }
            "--params" => {
                let Some(value) = words.get(i + 1) else {
                    return Err("--params requires a JSON value".to_string());
                };
                params = Some(value.clone());
                i += 2;
            }
            "--validate" if allow_validate => i += 1,
            other if other.starts_with("--") => return Err(format!("unknown flag `{other}`")),
            other => {
                if method.is_some() {
                    return Err("only one method argument is allowed".to_string());
                }
                method = Some(other.to_string());
                i += 1;
            }
        }
    }
    Ok(RsiRpcArgs {
        socket,
        method,
        params,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &[&str]) -> Vec<String> {
        line.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn the_separate_flag_forms_are_read_and_the_equals_forms_are_unknown_flags() {
        let parsed = parse_rsi_rpc_args(
            &words(&[
                "--socket",
                "/tmp/s",
                "AuthorizeMainPush",
                "--params",
                "{\"a\":1}",
            ]),
            false,
        )
        .unwrap();
        assert_eq!(
            parsed,
            RsiRpcArgs {
                socket: Some("/tmp/s".into()),
                method: Some("AuthorizeMainPush".into()),
                params: Some("{\"a\":1}".into()),
            }
        );
        for line in [
            &["--params={\"a\":1}", "AuthorizeMainPush"][..],
            &["--socket=/tmp/s", "AuthorizeMainPush", "--params", "{}"][..],
            &["AuthorizeMainPush", "--params"][..],
        ] {
            assert!(parse_rsi_rpc_args(&words(line), false).is_err(), "{line:?}");
        }
    }

    #[test]
    fn one_method_after_the_separator_and_no_more_and_validate_only_when_allowed() {
        let parsed = parse_rsi_rpc_args(
            &words(&["--", "AuthorizeMainPush", "--params", "{}"]),
            false,
        )
        .unwrap();
        assert_eq!(parsed.method.as_deref(), Some("AuthorizeMainPush"));
        for line in [
            &["--"][..],
            &["First", "Second"][..],
            &["AuthorizeMainPush", "--validate"][..],
        ] {
            assert!(parse_rsi_rpc_args(&words(line), false).is_err(), "{line:?}");
        }
        let validating =
            parse_rsi_rpc_args(&words(&["AgentGetStatus", "--validate"]), true).unwrap();
        assert_eq!(validating.method.as_deref(), Some("AgentGetStatus"));
        assert_eq!(
            parse_rsi_rpc_args(&words(&["-h"]), false)
                .unwrap()
                .method
                .as_deref(),
            Some("-h")
        );
    }
}
