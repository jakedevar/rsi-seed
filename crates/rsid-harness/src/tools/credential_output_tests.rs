use super::*;
use crate::types::ToolContentBlock;
use rsi_common::credential_file_guard::{CREDENTIAL_FILE_REFUSAL, REGISTRY_CREDENTIAL_MARKER};

/// Synthetic values only; none shares a word with the marker.
const VALUES: [&str; 4] = [
    "fxGITFAKEVALUE0001",
    "fxGITFAKEVALUE0002",
    "fxGITFAKEVALUE0003",
    "fxGITFAKEVALUE0004",
];

fn assert_hidden(text: &str) {
    for value in VALUES {
        assert!(!text.contains(value), "{value} reached the output: {text}");
    }
    assert!(text.contains(REGISTRY_CREDENTIAL_MARKER), "{text}");
}

/// A unified and a combined diff of a `.npmrc`, as `git diff`, `git log -p` and
/// `git show <merge>` print them: every value is replaced, its diff markers and
/// key are kept.
#[test]
fn diff_marked_values_are_redacted() {
    let [one, two, three, four] = VALUES;
    let diff = format!(
        "diff --git a/.npmrc b/.npmrc\n\
         --- a/.npmrc\n\
         +++ b/.npmrc\n\
         @@ -1,2 +1,2 @@\n\
         -_authToken={one}\n\
         +_authToken={two}\n\
         ++npmAuthToken: {three}\n \
         -_password=\"{four}\"\n"
    );
    let redacted = redact_registry_output(&diff);
    assert_hidden(&redacted);
    let marker = REGISTRY_CREDENTIAL_MARKER;
    assert!(
        redacted.contains(&format!("\n-_authToken={marker}\n")),
        "{redacted}"
    );
    assert!(
        redacted.contains(&format!("\n+_authToken={marker}\n")),
        "{redacted}"
    );
    assert!(
        redacted.contains(&format!("\n++npmAuthToken: {marker}\n")),
        "{redacted}"
    );
    assert!(
        redacted.contains(&format!("\n -_password=\"{marker}\"\n")),
        "{redacted}"
    );
    assert!(redacted.starts_with("diff --git a/.npmrc b/.npmrc\n--- a/.npmrc\n+++ b/.npmrc\n"));
    // A second pass finds only the marker: no double redaction.
    assert_eq!(redact_registry_output(&redacted), redacted);
}

/// `git grep -n`, `git show <blob>` and scoped keys go through the shared pass.
#[test]
fn grep_and_blob_output_is_redacted() {
    let [one, two, three, _] = VALUES;
    for text in [
        format!(".npmrc:1://npm.example.test/:_authToken={one}\n.npmrc:2:_auth={two}\n"),
        format!("HEAD:.npmrc:2:_password={three}\n"),
        format!("//npm.example.test/:_authToken={one}\n_auth={two}\n"),
    ] {
        assert_hidden(&redact_registry_output(&text));
    }
}

/// Output with no value, prose that names a key, an environment reference and
/// diff lines without a value are returned borrowed, byte for byte.
#[test]
fn output_without_a_value_is_unchanged() {
    for text in [
        "",
        "commit abc\n+fn main() {}\n-old line\n",
        "+ see the _authToken docs\n- the _password field is required\n",
        "+_authToken=${NPM_TOKEN}\n",
        "+//npm.example.test/:_authToken=[REDACTED:registry-credential]\n",
    ] {
        assert!(
            matches!(redact_registry_output(text), Cow::Borrowed(same) if same == text),
            "{text}"
        );
    }
}

/// The `ToolResult` pass covers the output, the error message and a typed
/// block result (JSON-encoded text), and leaves a result without a value as
/// it was.
#[test]
fn tool_results_are_redacted_in_output_error_and_blocks() {
    let [one, two, ..] = VALUES;
    let text = format!("+_authToken={one}\n.npmrc:2:_auth={two}\n");
    let mut plain = ToolResult {
        success: false,
        output: text.clone(),
        error_msg: Some(text.clone()),
    };
    plain.redact_registry_credentials();
    assert_hidden(&plain.output);
    assert_hidden(plain.error_msg.as_deref().unwrap());

    let mut typed = ToolResult::from_blocks(
        vec![ToolContentBlock::Text {
            text: serde_json::json!({"output": format!("x\n_authToken={one}\n")}).to_string(),
        }],
        false,
    );
    typed.redact_registry_credentials();
    assert!(typed.has_typed_blocks());
    assert_hidden(&typed.output);

    let clean = ToolResult {
        success: true,
        output: "On branch main\n".into(),
        error_msg: None,
    };
    let mut redacted = clean.clone();
    redacted.redact_registry_credentials();
    assert_eq!(redacted.output, clean.output);
    assert_eq!(redacted.error_msg, None);
}

/// #7300 on the `git` tool's argv: a content read that names a credential
/// file is refused before anything runs; other reads are not.
#[test]
fn git_reads_naming_a_credential_file_are_refused() {
    for args in [
        "show HEAD:.npmrc",
        "show HEAD:./.npmrc",
        "show main~1:sub/dir/.yarnrc.yml",
        "show :.npmrc",
        "cat-file -p HEAD:.npmrc",
        "cat-file blob HEAD:.pypirc",
        "-c core.pager=cat show HEAD:.npmrc",
        "--no-pager show HEAD:.npmrc",
        "log -p -- .npmrc",
        "diff HEAD~1 -- .npmrc",
        "grep -n token HEAD -- .npmrc",
        "blame .npmrc",
    ] {
        let parts: Vec<&str> = args.split_whitespace().collect();
        let refused = git_read_refusal(&parts, None).unwrap_or_else(|| panic!("allowed: {args}"));
        assert!(!refused.success);
        assert_eq!(refused.output, "");
        assert_eq!(
            refused.error_msg.as_deref(),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{args}"
        );
    }
    for args in [
        "status",
        "show HEAD:package.json",
        "show HEAD:.npmrc.example",
        "log -p",
        "diff",
        "grep -n _authToken",
        "ls-files .npmrc",
        "commit -m it's;done",
        "log --format=%H;%s",
    ] {
        let parts: Vec<&str> = args.split_whitespace().collect();
        assert!(git_read_refusal(&parts, None).is_none(), "refused: {args}");
    }
}
