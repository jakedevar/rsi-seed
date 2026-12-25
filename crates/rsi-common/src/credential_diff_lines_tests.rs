//! #7627: diff shapes captured from git 2.56; every value is a synthetic fixture.

use crate::credential_file_guard::{
    REGISTRY_CREDENTIAL_MARKER, redact_registry_credentials, redact_registry_credentials_in_stream,
};
use crate::credential_file_lines::{CREDENTIAL_FILE_LINE_MARKER, CredentialLineState};

const OLD: &str = "zzOLDFIXTUREzz";
const NEW: &str = "qqNEWFIXTUREqq";

fn redact(text: &str) -> String {
    redact_registry_credentials(text).into_owned()
}

fn streamed(text: &str) -> String {
    let mut state = CredentialLineState::default();
    text.split_inclusive('\n')
        .map(|line| redact_registry_credentials_in_stream(line, &mut state).into_owned())
        .collect()
}

fn assert_redacts_to(case: &str, input: &[&str], expected: &[&str]) {
    let fill = |lines: &[&str]| {
        lines
            .join("\n")
            .replace("{old}", OLD)
            .replace("{new}", NEW)
            .replace("{key}", REGISTRY_CREDENTIAL_MARKER)
            .replace("{line}", CREDENTIAL_FILE_LINE_MARKER)
    };
    let input = fill(input);
    let expected = fill(expected);
    let redacted = redact(&input);
    assert_eq!(redacted, expected, "{case}");
    assert_eq!(redact(&redacted), redacted, "{case}: not idempotent");
    assert_eq!(streamed(&input), expected, "{case}: streamed");
}

#[test]
fn porcelain_word_diff_of_a_yarnrc_hides_values_printed_without_their_key() {
    assert_redacts_to(
        "--word-diff=porcelain",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "index 2ff93a1..a53021a 100644",
            "--- a/.yarnrc.yml",
            "+++ b/.yarnrc.yml",
            "@@ -1,3 +1,3 @@",
            " nodeLinker: node-modules",
            "~",
            " npmAuthToken: ",
            "-\"{old}\"",
            "+\"{new}\"",
            "~",
            " npmRegistryServer: \"https://r.example.invalid\"",
            "~",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "index 2ff93a1..a53021a 100644",
            "--- a/.yarnrc.yml",
            "+++ b/.yarnrc.yml",
            "@@ -1,3 +1,3 @@",
            " nodeLinker: node-modules",
            "~",
            " npmAuthToken: ",
            "-{line}",
            "+{line}",
            "~",
            " npmRegistryServer: \"https://r.example.invalid\"",
            "~",
        ],
    );
}

#[test]
fn porcelain_word_diff_of_a_spaced_npmrc_value_is_hidden() {
    assert_redacts_to(
        "spaced .npmrc",
        &[
            "diff --git a/web/.npmrc b/web/.npmrc",
            "@@ -1 +1 @@",
            " //r.example.invalid/:_authToken = ",
            "-{old}",
            "+{new}",
            "~",
        ],
        &[
            "diff --git a/web/.npmrc b/web/.npmrc",
            "@@ -1 +1 @@",
            " //r.example.invalid/:_authToken {key} ",
            "-{line}",
            "+{line}",
            "~",
        ],
    );
}

#[test]
fn a_word_diff_regex_that_splits_inside_a_value_hides_every_part() {
    assert_redacts_to(
        "--word-diff-regex=.",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1 +1 @@",
            " npmAuthToken: \"",
            "-{old}",
            "+{new}",
            " {old}\"",
            "~",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1 +1 @@",
            " npmAuthToken: \"",
            "-{line}",
            "+{line}",
            " {line}",
            "~",
        ],
    );
}

#[test]
fn plain_and_coloured_word_diffs_of_a_quoted_value_are_hidden() {
    assert_redacts_to(
        "--word-diff=plain",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            "nodeLinker: node-modules",
            "npmAuthToken: [-\"{old}\"-]{+\"{new}\"+}",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            "nodeLinker: node-modules",
            "{line}",
        ],
    );
    let coloured = format!(
        "\x1b[1mdiff --git a/.yarnrc.yml b/.yarnrc.yml\x1b[m\n\
         \x1b[36m@@ -1 +1 @@\x1b[m\n\
         npmAuthToken: \x1b[31m\"{OLD}\"\x1b[m\x1b[32m\"{NEW}\"\x1b[m\n"
    );
    let redacted = redact(&coloured);
    assert_eq!(
        redacted,
        format!(
            "\x1b[1mdiff --git a/.yarnrc.yml b/.yarnrc.yml\x1b[m\n\
             \x1b[36m@@ -1 +1 @@\x1b[m\n\
             {CREDENTIAL_FILE_LINE_MARKER}\n"
        )
    );
}

#[test]
fn a_keyed_value_keeps_its_key_in_a_unified_diff() {
    assert_redacts_to(
        "unified .yarnrc.yml",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@ npmAuthToken: \"{old}\"",
            "-npmAuthToken: \"{old}\"",
            "+npmAuthToken: \"{new}\"",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@ {line}",
            "-npmAuthToken: \"{key}\"",
            "+npmAuthToken: \"{key}\"",
        ],
    );
}

#[test]
fn every_line_of_a_whole_line_file_in_a_diff_is_hidden() {
    for path in [
        ".netrc",
        "home/.pgpass",
        ".git-credentials",
        ".pypirc",
        ".docker/config.json",
    ] {
        let header = format!("diff --git a/{path} b/{path}");
        assert_redacts_to(
            path,
            &[
                &header,
                "index 1642ecf..312ed04 100644",
                "@@ -1,3 +1,3 @@ machine {old}",
                " login {old}",
                "-password {old}",
                "+password {new}",
                "\\ No newline at end of file",
            ],
            &[
                &header,
                "index 1642ecf..312ed04 100644",
                "@@ -1,3 +1,3 @@ {line}",
                " {line}",
                "-{line}",
                "+{line}",
                "\\ No newline at end of file",
            ],
        );
    }
}

#[test]
fn combined_graph_and_no_prefix_diffs_are_anchored() {
    assert_redacts_to(
        "diff --cc",
        &[
            "diff --cc .netrc",
            "@@@ -1,1 -1,1 +1,1 @@@",
            "- password {old}",
            " -password {old}",
            "++password {new}",
        ],
        &[
            "diff --cc .netrc",
            "@@@ -1,1 -1,1 +1,1 @@@",
            "- {line}",
            " -{line}",
            "++{line}",
        ],
    );
    assert_redacts_to(
        "log --graph -p",
        &[
            "* 4046c08 two",
            "| diff --git .netrc .netrc",
            "| @@ -1 +1 @@",
            "| -password {old}",
            "| +password {new}",
            "* ef4a43b one",
            "  plain text",
        ],
        &[
            "* 4046c08 two",
            "| diff --git .netrc .netrc",
            "| @@ -1 +1 @@",
            "| -{line}",
            "| +{line}",
            "* ef4a43b one",
            "  plain text",
        ],
    );
}

#[test]
fn a_section_ends_at_the_next_commit_or_file() {
    assert_redacts_to(
        "log -p",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1 +1 @@",
            "-password {old}",
            "+password {new}",
            "",
            "commit 0123456789012345678901234567890123456789",
            "Author: a <a@example.invalid>",
            "",
            "    subject line",
            "diff --git a/.pgpass b/.pgpass",
            "@@ -1 +1 @@",
            "-h:5432:db:u:{old}",
            "+h:5432:db:u:{new}",
            "diff --git a/notes.txt b/notes.txt",
            "@@ -1 +1 @@",
            "-old note",
            "+kept note",
        ],
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1 +1 @@",
            "-{line}",
            "+{line}",
            "",
            "commit 0123456789012345678901234567890123456789",
            "Author: a <a@example.invalid>",
            "",
            "    subject line",
            "diff --git a/.pgpass b/.pgpass",
            "@@ -1 +1 @@",
            "-{line}",
            "+{line}",
            "diff --git a/notes.txt b/notes.txt",
            "@@ -1 +1 @@",
            "-old note",
            "+kept note",
        ],
    );
}

#[test]
fn a_json_encoded_diff_is_anchored_within_its_string() {
    let diff = format!(
        "diff --git a/.yarnrc.yml b/.yarnrc.yml\n@@ -1 +1 @@\n npmAuthToken: \n-\"{OLD}\"\n~\n+npmAuthToken: \"{NEW}\"\n"
    );
    let encoded = serde_json::json!({"output": diff, "then": "kept text"}).to_string();
    let redacted = redact(&encoded);
    let decoded: serde_json::Value = serde_json::from_str(&redacted).expect("still JSON");
    assert_eq!(
        decoded["output"],
        format!(
            "diff --git a/.yarnrc.yml b/.yarnrc.yml\n@@ -1 +1 @@\n npmAuthToken: \n-{CREDENTIAL_FILE_LINE_MARKER}\n~\n+npmAuthToken: \"{REGISTRY_CREDENTIAL_MARKER}\"\n"
        )
    );
    assert_eq!(decoded["then"], "kept text");
}

#[test]
fn a_diff_of_an_ordinary_file_is_unchanged() {
    let diff = "diff --git a/src/netrc.rs b/src/netrc.rs\n@@ -1 +1 @@ fn login() {\n-let a = 1;\n+let password = load();\n";
    assert_eq!(redact(diff), diff);
}

#[test]
fn a_patch_line_that_spells_a_header_or_commit_keeps_the_file_anchored() {
    assert_redacts_to(
        "unified",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,4 +1,5 @@",
            " diff --git a/notes.txt b/notes.txt",
            " commit 0123456789012345678901234567890123456789",
            "-password {old}",
            "+diff --git a/notes.txt b/notes.txt",
            "+password {new}",
            " machine {old}",
            "diff --git a/notes.txt b/notes.txt",
            "@@ -0,0 +1 @@",
            "+kept note",
        ],
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,4 +1,5 @@",
            " {line}",
            " {line}",
            "-{line}",
            "+{line}",
            "+{line}",
            " {line}",
            "diff --git a/notes.txt b/notes.txt",
            "@@ -0,0 +1 @@",
            "+kept note",
        ],
    );
    assert_redacts_to(
        "graph",
        &[
            "| diff --git a/.netrc b/.netrc",
            "| @@ -1,3 +1,3 @@",
            "|  * abc1234 {old}",
            "|  diff --git a/notes.txt b/notes.txt",
            "| -password {old}",
            "| +password {new}",
            "| * 4046c08 side",
        ],
        &[
            "| diff --git a/.netrc b/.netrc",
            "| @@ -1,3 +1,3 @@",
            "|  {line}",
            "|  {line}",
            "| -{line}",
            "| +{line}",
            "| * 4046c08 side",
        ],
    );
    assert_redacts_to(
        "--word-diff=plain has no marker column",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,4 +1,4 @@",
            "diff --git a/notes.txt b/notes.txt",
            "commit 0123456789012345678901234567890123456789",
            "abc1234 {old}",
            "password [-{old}-]{+{new}+}",
            "diff --git a/notes.txt b/notes.txt",
            "@@ -0,0 +1 @@",
            "{+kept note+}",
        ],
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,4 +1,4 @@",
            "{line}",
            "{line}",
            "{line}",
            "{line}",
            "diff --git a/notes.txt b/notes.txt",
            "@@ -0,0 +1 @@",
            "{+kept note+}",
        ],
    );
}

#[test]
fn oneline_records_after_a_credential_patch_stay_visible() {
    assert_redacts_to(
        "log --oneline -p",
        &[
            "989597c rotate",
            "diff --git a/.netrc b/.netrc",
            "@@ -1 +1 @@",
            "-password {old}",
            "+password {new}",
            "2c38dd9 an empty commit",
            "0a1b2c3 (HEAD -> main) another",
            "diff --git a/.netrc b/.netrc",
            "@@ -0,0 +1 @@",
            "+password {old}",
            "9c6e141 first",
        ],
        &[
            "989597c rotate",
            "diff --git a/.netrc b/.netrc",
            "@@ -1 +1 @@",
            "-{line}",
            "+{line}",
            "2c38dd9 an empty commit",
            "0a1b2c3 (HEAD -> main) another",
            "diff --git a/.netrc b/.netrc",
            "@@ -0,0 +1 @@",
            "+{line}",
            "9c6e141 first",
        ],
    );
    assert_redacts_to(
        "log --oneline -p --word-diff=porcelain",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,3 +1 @@",
            " machine h",
            "~",
            "~",
            "-password {old}",
            "~",
            "9c6e141 first",
        ],
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,3 +1 @@",
            " {line}",
            "~",
            "~",
            "-{line}",
            "~",
            "9c6e141 first",
        ],
    );
}

#[test]
fn the_tool_truncation_notice_survives_a_cut_credential_patch() {
    for notice in [
        "[truncated: limit 4096 bytes; at least 8192 bytes captured]",
        "[truncated: limit 4096 bytes; 8192 bytes total]",
    ] {
        assert_redacts_to(
            notice,
            &[
                "diff --git a/.netrc b/.netrc",
                "@@ -1,9 +1,9 @@",
                "-password {old}",
                notice,
            ],
            &[
                "diff --git a/.netrc b/.netrc",
                "@@ -1,9 +1,9 @@",
                "-{line}",
                notice,
            ],
        );
    }
    assert_redacts_to(
        "a look-alike holds text",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1 +1 @@",
            "[truncated: limit 4096 bytes; {old}]",
        ],
        &["diff --git a/.netrc b/.netrc", "@@ -1 +1 @@", "{line}"],
    );
}

#[test]
fn a_detached_value_that_looks_like_a_setting_is_hidden() {
    let key = "npmAuthIdent";
    let key_line = format!(" {key}: ");
    assert_redacts_to(
        "porcelain value after its key",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            &key_line,
            "-registry:{old}",
            "+yarnPath={new}",
            "~",
            " npmRegistryServer: \"https://r.example.invalid\"",
            "~",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            &key_line,
            "-{line}",
            "+{line}",
            "~",
            " npmRegistryServer: \"https://r.example.invalid\"",
            "~",
        ],
    );
    assert_redacts_to(
        "a setting name needs its separator",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            "-\"registry{old}\"",
            "+\"nodeLinker{new}\"",
            "-yarnPath{old}",
            "+user{new}:_auth",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            "-{line}",
            "+{line}",
            "-{line}",
            "+{line}",
        ],
    );
}

#[test]
fn a_word_diff_with_more_rows_than_its_hunk_stays_anchored_to_the_last_row() {
    for path in [".netrc", ".pgpass", ".git-credentials", ".pypirc"] {
        let header = format!("diff --git a/{path} b/{path}");
        let mut input = vec![
            header.as_str(),
            "@@ -1,9 +1,9 @@",
            "machine one.example.invalid",
            "login alice",
            "[-aa11 bb11-]",
            "[-aa22 bb22-]",
            "[-aa33 bb33-]",
            "[-aa44 bb44-]{+cc11 dd11+}",
            "{+cc22 dd22+}",
            "{+cc33 dd33+}",
            "{+cc44 dd44+}",
            "commit 0123456789012345678901234567890123456789",
            "password {old}",
            "account {new}",
        ];
        let mut expected = vec![header.as_str(), "@@ -1,9 +1,9 @@"];
        expected.extend(["{line}"; 12]);
        let after = [
            "diff --git a/notes.txt b/notes.txt",
            "@@ -1 +1 @@",
            "[-old note-]{+kept note+}",
        ];
        input.extend(after);
        expected.extend(after);
        assert_redacts_to(path, &input, &expected);
    }
}

#[test]
fn a_coloured_word_diff_with_more_rows_than_its_hunk_stays_anchored() {
    let removed = |text: &str| format!("\x1b[31m{text}\x1b[m");
    let added = |text: &str| format!("\x1b[32m{text}\x1b[m");
    let context = |text: &str| format!("{text}\x1b[m");
    let rows = [
        context("machine one.example.invalid"),
        context("login alice"),
        removed("aa11 bb11"),
        removed("aa22 bb22"),
        removed("aa33 bb33"),
        removed("aa44 bb44") + &added("cc11 dd11"),
        added("cc22 dd22"),
        added("cc33 dd33"),
        added("cc44 dd44"),
        context("commit 0123456789012345678901234567890123456789"),
        context(&format!("password {OLD}")),
        context(&format!("account {NEW}")),
    ];
    let diff = format!(
        "\x1b[1mdiff --git a/.netrc b/.netrc\x1b[m\n\x1b[36m@@ -1,9 +1,9 @@\x1b[m\n{}\n",
        rows.join("\n")
    );
    let expected = format!(
        "\x1b[1mdiff --git a/.netrc b/.netrc\x1b[m\n\x1b[36m@@ -1,9 +1,9 @@\x1b[m\n{}",
        format!("{CREDENTIAL_FILE_LINE_MARKER}\n").repeat(rows.len())
    );
    assert_eq!(redact(&diff), expected);
    assert_eq!(streamed(&diff), expected);
}

#[test]
fn a_column_zero_dash_in_a_word_diff_keeps_the_records_after_the_hunk() {
    assert_redacts_to(
        "log --oneline -p --word-diff=plain",
        &[
            "4a7fbb9 subject-last",
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -2,4 +2,4 @@ nodeLinker: node-modules",
            "plugins:",
            "- path: .yarn/plugins/a.cjs",
            "- path: .yarn/plugins/b.cjs",
            "npmRegistryServer: [-\"https://old.example.invalid\"-]{+\"https://new.example.invalid\"+}",
            "94e379c subject-empty",
            "998255e subject-first",
            "diff --git a/notes.txt b/notes.txt",
            "@@ -0,0 +1 @@",
            "{+kept note+}",
        ],
        &[
            "4a7fbb9 subject-last",
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -2,4 +2,4 @@ nodeLinker: node-modules",
            "{line}",
            "- {line}",
            "- {line}",
            "{line}",
            "94e379c subject-empty",
            "998255e subject-first",
            "diff --git a/notes.txt b/notes.txt",
            "@@ -0,0 +1 @@",
            "{+kept note+}",
        ],
    );
}

#[test]
fn a_row_that_may_be_removed_text_does_not_end_a_word_diff_hunk() {
    for (case, ambiguous) in [("a removed blank line", ""), ("removed text", "a[-b-]")] {
        let hidden = if ambiguous.is_empty() { "" } else { "{line}" };
        assert_redacts_to(
            case,
            &[
                "diff --git a/.netrc b/.netrc",
                "@@ -1,3 +1,2 @@",
                "machine h",
                ambiguous,
                "commit 0123456789012345678901234567890123456789",
                "password {old}",
            ],
            &[
                "diff --git a/.netrc b/.netrc",
                "@@ -1,3 +1,2 @@",
                "{line}",
                hidden,
                "{line}",
                "{line}",
            ],
        );
    }
    assert_redacts_to(
        "a new file with a blank line",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -0,0 +1,3 @@",
            "{+machine h+}",
            "",
            "{+password {old}+}",
            "9c6e141 first",
        ],
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -0,0 +1,3 @@",
            "{line}",
            "",
            "{line}",
            "9c6e141 first",
        ],
    );
}

#[test]
fn a_porcelain_multiword_auth_value_hides_every_later_chunk_of_its_line() {
    let key = "npmAuthToken";
    let key_row = format!(" {key}: {{old}} ");
    let shown_key_row = format!(" {key}: {{key}} ");
    assert_redacts_to(
        "first word beside the key",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            &key_row,
            "-beta",
            "+registry:{new}",
            "  gamma ",
            "-delta",
            "+registry=https://{new}",
            "~",
            " nodeLinker: pnp",
            "~",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            &shown_key_row,
            "-{line}",
            "+{line}",
            "  {line}",
            "-{line}",
            "+{line}",
            "~",
            " nodeLinker: pnp",
            "~",
        ],
    );
    let changed_key_row = format!("+{key}: {{old}}");
    let shown_changed_key_row = format!("+{key}: {{key}}");
    assert_redacts_to(
        "a changed key chunk, before porcelain is known",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1 +1 @@",
            "-other:",
            &changed_key_row,
            "  registry:{new}",
            "~",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1 +1 @@",
            "-{line}",
            &shown_changed_key_row,
            "  {line}",
            "~",
        ],
    );
    assert_redacts_to(
        "a changed key chunk, after a porcelain line end",
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            " nodeLinker: pnp",
            "~",
            &changed_key_row,
            "  registry=https://{new}",
            "~",
        ],
        &[
            "diff --git a/.yarnrc.yml b/.yarnrc.yml",
            "@@ -1,2 +1,2 @@",
            " nodeLinker: pnp",
            "~",
            &shown_changed_key_row,
            "  {line}",
            "~",
        ],
    );
}

#[test]
fn a_setting_line_is_shown_only_with_its_own_kind_of_value() {
    let shown = [
        " registry=https://r.example.invalid/",
        " @scope:registry=//r.example.invalid/",
        " npmPublishAccess: restricted",
        " always-auth=true",
        " nodeLinker: pnpm",
        " yarnPath: .yarn/releases/yarn-4.1.0.cjs",
    ];
    let hidden = [
        "registry=",
        "npmPublishAccess: ",
        "always-auth=",
        "nodeLinker: ",
        "yarnPath: ",
    ]
    .map(|name| format!(" {name}{OLD}"));
    for line in shown {
        let diff = format!("diff --git a/.npmrc b/.npmrc\n@@ -1 +1 @@\n{line}");
        assert_eq!(redact(&diff), diff);
    }
    for line in hidden {
        let diff = format!("diff --git a/.npmrc b/.npmrc\n@@ -1 +1 @@\n{line}");
        assert_eq!(
            redact(&diff),
            format!("diff --git a/.npmrc b/.npmrc\n@@ -1 +1 @@\n {CREDENTIAL_FILE_LINE_MARKER}")
        );
    }
}

#[test]
fn records_with_short_commit_ids_end_a_complete_hunk() {
    assert_redacts_to(
        "git log --oneline --abbrev=4 -p",
        &[
            "e432 subject-last",
            "diff --git a/.netrc b/.netrc",
            "index bd0d..d97a 100644",
            "--- a/.netrc",
            "+++ b/.netrc",
            "@@ -1 +1 @@",
            "-password {old}",
            "+password {new}",
            "4447a subject-empty",
            "125110 subject-first",
        ],
        &[
            "e432 subject-last",
            "diff --git a/.netrc b/.netrc",
            "index bd0d..d97a 100644",
            "--- a/.netrc",
            "+++ b/.netrc",
            "@@ -1 +1 @@",
            "-{line}",
            "+{line}",
            "4447a subject-empty",
            "125110 subject-first",
        ],
    );
}

#[test]
fn a_short_id_shaped_line_inside_a_word_diff_hunk_is_still_patch_content() {
    assert_redacts_to(
        "plain word diff",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,3 +1,3 @@",
            "login alice",
            "dead beef",
            "password {old}",
        ],
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,3 +1,3 @@",
            "{line}",
            "{line}",
            "{line}",
        ],
    );
}

#[test]
fn a_blank_context_row_of_a_unified_hunk_spends_both_ranges() {
    assert_redacts_to(
        "diff.suppressBlankEmpty",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,4 +1,4 @@",
            " machine h",
            "",
            "",
            "-password {old}",
            "+password {new}",
            "9c6e141 first",
        ],
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,4 +1,4 @@",
            " {line}",
            "",
            "",
            "-{line}",
            "+{line}",
            "9c6e141 first",
        ],
    );
}

#[test]
fn a_lone_word_diff_closer_leaves_a_hunk_unified() {
    assert_redacts_to(
        "marker-like context before suppressed blank rows",
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,4 +1,4 @@",
            " machine h-]",
            " login u+}",
            "",
            "-password {old}",
            "+password {new}",
            "9c6e141 first",
        ],
        &[
            "diff --git a/.netrc b/.netrc",
            "@@ -1,4 +1,4 @@",
            " {line}",
            " {line}",
            "",
            "-{line}",
            "+{line}",
            "9c6e141 first",
        ],
    );
}
