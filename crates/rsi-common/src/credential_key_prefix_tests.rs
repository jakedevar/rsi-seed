//! #7596, #7598: a registry auth key behind the text a tool puts before a
//! file's line: diff markers, `git log --graph` columns, a `--line-prefix`,
//! an output indicator, word-diff brackets, a comment sign, a tar header's
//! NUL padding. Every shape was captured from git 2.56 over a synthetic
//! repository in `/tmp`; the values are fixtures, never real tokens.

use super::*;

const ESC: &str = "\x1b";

/// Fixture values; none shares a word with the marker.
const VALUES: [&str; 4] = [
    "fx7596PREFIXvalue0001",
    "fx7596PREFIXvalue0002",
    "fx7596PREFIXvalue0003",
    "fx7596PREFIXvalue0004",
];

fn redact(text: &str) -> String {
    redact_registry_credentials(text).into_owned()
}

/// `text` redacted holds no fixture value and every `expected` line, and a
/// second pass changes nothing.
fn assert_lines(case: &str, text: &str, expected: &[String]) {
    let redacted = redact(text);
    for value in VALUES {
        assert!(!redacted.contains(value), "{case}: {value} in {redacted:?}");
    }
    for line in expected {
        assert!(
            redacted.split('\n').any(|seen| seen == line),
            "{case}: no line {line:?} in {redacted:?}"
        );
    }
    assert_eq!(redact(&redacted), redacted, "{case}: not idempotent");
}

/// #7596: `git diff`, `git log -p` and `git show <merge>` of a changed
/// `.npmrc` or `.yarnrc.yml` whose key is bare.
#[test]
fn diff_marked_bare_keys_are_redacted() {
    let [one, two, three, four] = VALUES;
    let marker = REGISTRY_CREDENTIAL_MARKER;
    let diff = format!(
        "diff --git a/.npmrc b/.npmrc\n\
         --- a/.npmrc\n\
         +++ b/.npmrc\n\
         @@ -1,2 +1,2 @@\n \
         registry=https://r.example.invalid/\n\
         -_password={one}\n\
         +_authToken={two}\n\
         ++npmAuthToken: {three}\n \
         -_auth={four}\n\
         - _authToken={one}\n\
         +_authToken {two}\n"
    );
    assert_lines(
        "unified and combined diff",
        &diff,
        &[
            " registry=https://r.example.invalid/".to_string(),
            format!("-_password={marker}"),
            format!("+_authToken={marker}"),
            format!("++npmAuthToken: {marker}"),
            format!(" -_auth={marker}"),
            format!("- _authToken={marker}"),
            // Yarn classic: an unquoted key and value.
            format!("+_authToken {marker}"),
        ],
    );
}

/// #7596: the same diff as the store writer and the Harness typed result see
/// it, where a line starts at `\n` and its marker follows.
#[test]
fn diff_marked_bare_keys_are_redacted_in_json_encoded_text() {
    let [one, two, three, four] = VALUES;
    let marker = REGISTRY_CREDENTIAL_MARKER;
    let diff = format!(
        "@@ -1 +1 @@\n-_password={one}\n+_authToken={two}\n++npmAuthToken: {three}\n -_auth={four}\n\
         | | +_authToken={one}\n+_authToken {two}\n"
    );
    let encoded = serde_json::json!({"output": diff, "exit_code": 0}).to_string();
    let redacted = redact(&encoded);
    for value in VALUES {
        assert!(!redacted.contains(value), "{value} in {redacted}");
    }
    let decoded: Value = serde_json::from_str(&redacted).expect("still JSON");
    assert_eq!(
        decoded["output"],
        format!(
            "@@ -1 +1 @@\n-_password={marker}\n+_authToken={marker}\n++npmAuthToken: {marker}\n \
             -_auth={marker}\n| | +_authToken={marker}\n+_authToken {marker}\n"
        )
    );
    // JSON text inside a JSON string: the line start is `\\n`. One key line
    // only: there a value also takes the `\\n` after it as its own encoded
    // backslash, which is how the pattern read such text before this change.
    let inner = serde_json::json!({"output": format!("@@ -1 +1 @@\n+_authToken={one}")});
    let nested = serde_json::json!({"content": inner.to_string()}).to_string();
    let redacted = redact(&nested);
    assert!(!redacted.contains(one), "{redacted}");
    assert!(
        redacted.contains(&format!("+_authToken={marker}")),
        "{redacted}"
    );
    // The value pass over a parsed result reaches the same strings.
    let mut value = serde_json::json!({"output": diff});
    assert!(redact_registry_credentials_in_json(&mut value));
    for fixture in VALUES {
        assert!(!value.to_string().contains(fixture), "{value}");
    }
}

/// #7598: `git log --graph -p` over linear and merge history, `--line-prefix`,
/// `--output-indicator-*`, `--word-diff` (plain, porcelain and colour) and a
/// coloured graph.
#[test]
fn keys_behind_graph_prefix_indicator_and_word_diff_are_redacted() {
    let [one, two, three, four] = VALUES;
    let marker = REGISTRY_CREDENTIAL_MARKER;
    let graph = format!(
        "* 4046c08 three\n\
         | \n\
         | diff --git a/.npmrc b/.npmrc\n\
         | @@ -1,2 +1,2 @@\n\
         | +_authToken={one}\n\
         |  registry=https://r.example.invalid/\n\
         | -_authToken={two}\n\
         *   bb845ee merge\n\
         |\\  \n\
         | | @@@ -1,2 -1,2 +1,2 @@@\n\
         | | - _authToken={three}\n\
         | |  -_authToken={four}\n\
         | | ++_authToken={one}\n\
         * | fcb5ecc two\n\
         |/  \n\
         |   -_authToken={two}\n\
         |   +_authToken={three}\n"
    );
    assert_lines(
        "git log --graph -p --cc",
        &graph,
        &[
            "* 4046c08 three".to_string(),
            format!("| +_authToken={marker}"),
            "|  registry=https://r.example.invalid/".to_string(),
            format!("| -_authToken={marker}"),
            format!("| | - _authToken={marker}"),
            format!("| |  -_authToken={marker}"),
            format!("| | ++_authToken={marker}"),
            format!("|   -_authToken={marker}"),
            format!("|   +_authToken={marker}"),
        ],
    );
    let prefixed = format!(
        ":+_authToken={one}\n\
         :-_authToken={two}\n\
         >_authToken={three}\n\
         <_authToken={four}\n\
         #registry=https://r.example.invalid/\n\
         >npmAuthToken: {one}\n"
    );
    assert_lines(
        "--line-prefix=: and --output-indicator-*",
        &prefixed,
        &[
            format!(":+_authToken={marker}"),
            format!(":-_authToken={marker}"),
            format!(">_authToken={marker}"),
            format!("<_authToken={marker}"),
            "#registry=https://r.example.invalid/".to_string(),
            format!(">npmAuthToken: {marker}"),
        ],
    );
    let word_diff = format!(
        "registry=https://r.example.invalid/\n\
         [-_authToken={one}-]{{+_authToken={two}+}}\n\
         //r.example.invalid/:_authToken=[-{three}-]{{+{four}+}}\n\
         npmAuthToken: [-{one}-]{{+{two}+}}\n"
    );
    assert_lines(
        "git log -p --word-diff",
        &word_diff,
        &[
            format!("[-_authToken={marker}"),
            format!("//r.example.invalid/:_authToken={marker}"),
            format!("npmAuthToken: {marker}"),
        ],
    );
    let porcelain = format!("+_authToken={one}\n~\n registry=x\n~\n-_authToken={two}\n~\n");
    assert_lines(
        "--word-diff=porcelain",
        &porcelain,
        &[
            format!("+_authToken={marker}"),
            format!("-_authToken={marker}"),
        ],
    );
    let coloured = format!(
        "{ESC}[31m|{ESC}[m {ESC}[32m+{ESC}[m{ESC}[32m_authToken={one}{ESC}[m\n\
         {ESC}[31m|{ESC}[m {ESC}[31m-_authToken={two}{ESC}[m\n\
         {ESC}[31m_authToken={three}{ESC}[m{ESC}[32m_authToken={four}{ESC}[m\n"
    );
    assert_lines(
        "git log --graph -p --color, --word-diff=color",
        &coloured,
        &[
            format!("| +_authToken={marker}"),
            format!("| -_authToken={marker}"),
            format!("_authToken={marker}"),
        ],
    );
}

/// A commented-out key, a list bullet, and `git archive`: a tar puts a file's
/// first line right after the header's NUL padding (#7596).
#[test]
fn keys_behind_a_comment_sign_or_tar_padding_are_redacted() {
    let [one, two, three, four] = VALUES;
    let marker = REGISTRY_CREDENTIAL_MARKER;
    let commented = format!("#_authToken={one}\n; _auth={two}\n* _password: {three}\n");
    assert_lines(
        "comment and bullet",
        &commented,
        &[
            format!("#_authToken={marker}"),
            format!("; _auth={marker}"),
            format!("* _password: {marker}"),
        ],
    );
    let tar = format!(
        ".npmrc\0\0\x000000644\0ustar\0\0\0\0_authToken={one}\nregistry=x\n\0\0\0\
         .yarnrc\0\0\0\0_authToken {four}\n\0\0"
    );
    assert_lines(
        "git archive",
        &tar,
        &[format!(
            ".npmrc\0\0\x000000644\0ustar\0\0\0\0_authToken={marker}"
        )],
    );
    let encoded = serde_json::json!({"output": tar}).to_string();
    let redacted = redact(&encoded);
    for value in VALUES {
        assert!(!redacted.contains(value), "{value} in {redacted}");
    }
    assert!(
        redacted.contains(&format!("\\u0000_authToken={marker}")),
        "{redacted}"
    );
}

/// A word character before the key still keeps the line: a key inside an
/// expression, a sentence or a longer name is not a config line.
#[test]
fn a_key_after_a_word_character_is_kept() {
    for text in [
        "self._password = password\n",
        "+    self._password = password\n",
        "| +    this._auth = auth;\n",
        "+ see the _authToken docs\n",
        "- the _password field is required\n",
        "my_password=notakey\n",
        "x_authToken=notakey\n",
        "+_authToken=${NPM_TOKEN}\n",
        "| -_authToken=${NPM_TOKEN}\n",
        "+_authToken is required\n",
        "> the `_auth` key: see the docs\n",
        "{\"output\":\"+ see the _authToken docs\\n- self._password = x\\n\"}",
    ] {
        assert_eq!(redact(text), text, "{text:?}");
    }
}

/// The run the patterns read past before a key, which the git guard uses to
/// refuse a `--line-prefix` it cannot be read past (#7598).
#[test]
fn key_prefix_runs_hold_no_word_quote_or_control_character() {
    for prefix in [
        "", " ", "\t", "+", "++", " -", "| | ", ":", ">", "<", "[-", "{+", "#", "│ ",
    ] {
        assert!(is_registry_key_prefix(prefix), "{prefix:?}");
    }
    for prefix in ["x", "_", "a>", "> 1", "'", "\"", "\u{1}", "\n", "é"] {
        assert!(!is_registry_key_prefix(prefix), "{prefix:?}");
    }
}
