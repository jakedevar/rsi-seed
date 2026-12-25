//! #7428, #7585: hostile fixtures for the file-anchored pass. Every output
//! shape below was captured from the real tool (GNU grep 3, ripgrep 14, git
//! 2.4x) over a synthetic tree in `/tmp`; the values are fixtures assembled
//! from parts, never real tokens.

use super::*;
use crate::credential_file_guard::{
    CREDENTIAL_FILES, REGISTRY_CREDENTIAL_MARKER, may_hold_registry_credentials,
    redact_registry_credentials, redact_registry_credentials_in_stream,
};

/// A fixture value; no real credential has this shape.
fn fixture(tag: &str) -> String {
    ["fx7428", tag, "Qz9w"].concat()
}

const ESC: &str = "\x1b";

fn redact(text: &str) -> String {
    redact_registry_credentials(text).into_owned()
}

/// `output` redacted keeps none of `values` and holds `expected` lines.
fn assert_redacted(case: &str, output: &str, values: &[String], expected: &[&str]) {
    let redacted = redact(output);
    for value in values {
        // No 8-byte window of the value survives, so a value split by a
        // colour escape is caught too.
        let kept = value
            .as_bytes()
            .windows(8)
            .any(|window| redacted.as_bytes().windows(8).any(|seen| seen == window));
        assert!(!kept, "{case}: kept part of {value:?} in {redacted:?}");
    }
    for line in expected {
        assert!(
            redacted.split('\n').any(|seen| seen == *line),
            "{case}: no line {line:?} in {redacted:?}"
        );
    }
    // Redacting twice gives the same text.
    assert_eq!(redact(&redacted), redacted, "{case}: not idempotent");
}

/// `grep -rn`, `grep -r`, `git grep REV`, `grep -rZ`, `rg -C1 -n`,
/// `rg --vimgrep`, absolute and Windows paths: the line after the anchor is
/// replaced, the anchor is kept.
#[test]
fn path_prefixed_search_lines_of_a_credential_file_are_redacted() {
    let netrc = fixture("NETRC");
    let pypirc = fixture("PYPIRC");
    let docker = fixture("DOCKER");
    let gitcred = fixture("GITCRED");
    let marker = CREDENTIAL_FILE_LINE_MARKER;
    let values = [
        netrc.clone(),
        pypirc.clone(),
        docker.clone(),
        gitcred.clone(),
    ];

    let grep_rn = format!(
        ".netrc:1:machine example.invalid login u password {netrc}\n\
         pkg/.pypirc:3:password = {pypirc}\n\
         .git-credentials:1:https://u:{gitcred}@example.invalid\n\
         .docker/config.json:4:      \"auth\": \"{docker}\"\n\
         notes.txt:1:password here\n"
    );
    assert_redacted(
        "grep -rn",
        &grep_rn,
        &values,
        &[
            &format!(".netrc:1:{marker}"),
            &format!("pkg/.pypirc:3:{marker}"),
            &format!(".git-credentials:1:{marker}"),
            &format!(".docker/config.json:4:{marker}"),
            // An ordinary file keeps its line, generic key and all.
            "notes.txt:1:password here",
        ],
    );

    let grep_r = format!(
        "./.netrc:machine example.invalid login u password {netrc}\n\
         ./pkg/.pypirc:password = {pypirc}\n"
    );
    assert_redacted(
        "grep -r",
        &grep_r,
        &values,
        &[
            &format!("./.netrc:{marker}"),
            &format!("./pkg/.pypirc:{marker}"),
        ],
    );

    let git_grep_rev = format!(
        "HEAD:.docker/config.json:      \"auth\": \"{docker}\"\n\
         HEAD:.netrc:machine example.invalid login u password {netrc}\n"
    );
    assert_redacted(
        "git grep fx HEAD",
        &git_grep_rev,
        &values,
        &[
            &format!("HEAD:.docker/config.json:{marker}"),
            &format!("HEAD:.netrc:{marker}"),
        ],
    );

    let grep_z = format!("./.netrc\0machine example.invalid login u password {netrc}\n");
    assert_redacted(
        "grep -rZ",
        &grep_z,
        &values,
        &[&format!("./.netrc\0{marker}")],
    );

    let rg_context = format!(
        ".docker/config.json-1-{{\n\
         .docker/config.json:2:  \"auths\": {{\n\
         .docker/config.json-3-    \"registry.example.invalid\": {{\n\
         .docker/config.json:4:      \"auth\": \"{docker}\"\n\
         .docker/config.json-5-    }}\n"
    );
    assert_redacted(
        "rg -n -C1",
        &rg_context,
        &values,
        &[
            &format!(".docker/config.json-1-{marker}"),
            &format!(".docker/config.json:4:{marker}"),
            &format!(".docker/config.json-5-{marker}"),
        ],
    );

    let vimgrep = format!("./pkg/.pypirc:3:12:password = {pypirc}\n");
    assert_redacted(
        "rg --vimgrep",
        &vimgrep,
        &values,
        &[&format!("./pkg/.pypirc:3:12:{marker}")],
    );

    let absolute = format!(
        "/home/u/work/.netrc:1:machine h password {netrc}\r\n\
         C:\\Users\\u\\.docker\\config.json:4:\"auth\": \"{docker}\"\r\n"
    );
    let redacted = redact(&absolute);
    assert_eq!(
        redacted,
        format!(
            "/home/u/work/.netrc:1:{marker}\r\nC:\\Users\\u\\.docker\\config.json:4:{marker}\r\n"
        )
    );
}

/// ripgrep on a terminal (the Harness `exec` PTY), `rg --heading -n`, ag's
/// groups: the path is a heading and the lines under it carry only a number.
#[test]
fn lines_under_a_credential_file_heading_are_redacted() {
    let netrc = fixture("NETRC");
    let pypirc = fixture("PYPIRC");
    let docker = fixture("DOCKER");
    let marker = CREDENTIAL_FILE_LINE_MARKER;
    let values = [netrc.clone(), pypirc.clone(), docker.clone()];
    let rg_tty = format!(
        "./.netrc\r\n\
         1:machine example.invalid login u password {netrc}\r\n\
         \r\n\
         ./src/main.rs\r\n\
         3:let password = \"not a credential file\";\r\n\
         \r\n\
         ./pkg/.pypirc\r\n\
         2-username = __token__\r\n\
         3:password = {pypirc}\r\n\
         --\r\n\
         9:password = {pypirc}\r\n\
         \r\n\
         ./.docker/config.json\r\n\
         4:      \"auth\": \"{docker}\"\r\n"
    );
    assert_redacted(
        "rg on a tty",
        &rg_tty,
        &values,
        &[
            "./.netrc\r",
            &format!("1:{marker}\r"),
            "3:let password = \"not a credential file\";\r",
            &format!("2-{marker}\r"),
            &format!("3:{marker}\r"),
            &format!("9:{marker}\r"),
            &format!("4:{marker}\r"),
        ],
    );
    // A listing that names a credential file keeps the lines after it.
    let listing = "./.npmrc\n./src/main.rs\n12 files\n";
    assert_eq!(redact(listing), listing);
}

/// #7585: `grep --color=always`, `git grep --color=always -n`, colourized
/// `rg` on a terminal and `rg -i auth` (the highlight splits the npm key).
#[test]
fn coloured_search_output_is_matched_without_its_escapes() {
    let netrc = fixture("NETRC");
    let npm = fixture("NPM");
    let pypirc = fixture("PYPIRC");
    let marker = CREDENTIAL_FILE_LINE_MARKER;
    let values = [netrc.clone(), npm.clone(), pypirc.clone()];
    // GNU grep: path, separator and match are each coloured.
    let grep_colour = format!(
        "{ESC}[1;35m{ESC}[K.netrc{ESC}[m{ESC}[K{ESC}[36m{ESC}[K:{ESC}[m{ESC}[Kmachine h password \
         {ESC}[01;31m{ESC}[K{netrc}{ESC}[m{ESC}[K\n"
    );
    assert_redacted(
        "grep --color=always",
        &grep_colour,
        &values,
        &[&format!(".netrc:{marker}")],
    );
    let git_colour = format!(
        "{ESC}[35mpkg/.pypirc{ESC}[m{ESC}[36m:{ESC}[m{ESC}[32m3{ESC}[m{ESC}[36m:{ESC}[mpassword = \
         {ESC}[1;31mfx{ESC}[m{}\n",
        &pypirc[2..]
    );
    assert_redacted(
        "git grep --color=always -n",
        &git_colour,
        &values,
        &[&format!("pkg/.pypirc:3:{marker}")],
    );
    let rg_tty_colour = format!(
        "{ESC}[0m{ESC}[35m.netrc{ESC}[0m\r\n\
         {ESC}[0m{ESC}[32m1{ESC}[0m:machine h password {ESC}[0m{ESC}[1m{ESC}[31mfx{ESC}[0m{}\r\n\
         \r\n\
         {ESC}[0m{ESC}[35m.npmrc{ESC}[0m\r\n\
         {ESC}[0m{ESC}[32m1{ESC}[0m:_{ESC}[0m{ESC}[1m{ESC}[31mauth{ESC}[0mToken={npm}\r\n",
        &netrc[2..]
    );
    assert_redacted(
        "rg on a tty, coloured",
        &rg_tty_colour,
        &values,
        &[
            &format!("{ESC}[0m{ESC}[35m.netrc{ESC}[0m\r"),
            &format!("1:{marker}\r"),
            // The npm file keeps its key; the highlight that split it is
            // removed and the value replaced (#7585).
            &format!("1:_authToken={REGISTRY_CREDENTIAL_MARKER}\r"),
        ],
    );
    // The key highlight alone, outside any credential file group: the npm
    // pattern still sees `_authToken` once the escapes are removed.
    let highlighted = format!(
        "{ESC}[0m{ESC}[35mweb/settings.ini{ESC}[0m:7://registry.example/:_{ESC}[0m{ESC}[1m\
         {ESC}[31mauth{ESC}[0mToken={npm}\n"
    );
    assert_eq!(
        redact(&highlighted),
        format!("web/settings.ini:7://registry.example/:_authToken={REGISTRY_CREDENTIAL_MARKER}\n")
    );
    // A coloured line with nothing to redact keeps its colours.
    let plain = format!("{ESC}[35msrc/main.rs{ESC}[m:1:fn main() {{}}\n");
    assert_eq!(redact(&plain), plain);
}

/// #7437: the store writer sees a tool result as JSON text, where a line ends
/// at `\n` or a closing quote.
#[test]
fn json_encoded_search_output_is_redacted() {
    let netrc = fixture("NETRC");
    let pypirc = fixture("PYPIRC");
    let marker = CREDENTIAL_FILE_LINE_MARKER;
    let output = format!(
        ".netrc:1:machine h password {netrc}\nsrc/a.rs:2:ok\n./pkg/.pypirc\n3:password = {pypirc}\n"
    );
    let encoded = serde_json::json!({"stdout": output, "exit": 0}).to_string();
    let redacted = redact(&encoded);
    assert!(
        !redacted.contains(&netrc) && !redacted.contains(&pypirc),
        "{redacted}"
    );
    let decoded: serde_json::Value = serde_json::from_str(&redacted).expect("still JSON");
    assert_eq!(
        decoded["stdout"],
        format!(".netrc:1:{marker}\nsrc/a.rs:2:ok\n./pkg/.pypirc\n3:{marker}\n")
    );
    let quoted = format!(r#"{{"line":".netrc:machine h password {netrc}","n":1}}"#);
    assert_eq!(
        redact(&quoted),
        format!(r#"{{"line":".netrc:{marker}","n":1}}"#)
    );
}

/// A stream hands its lines over in parts: the heading in one, the lines
/// under it in the next, which name no file.
#[test]
fn a_heading_group_carries_across_stream_parts() {
    let netrc = fixture("NETRC");
    let mut state = CredentialLineState::default();
    let first = redact_registry_credentials_in_stream("./.netrc\n", &mut state);
    assert_eq!(first, "./.netrc\n");
    assert!(state.in_credential_block());
    let second_text = format!("1:machine h password {netrc}\n");
    let second = redact_registry_credentials_in_stream(&second_text, &mut state);
    assert_eq!(second, format!("1:{CREDENTIAL_FILE_LINE_MARKER}\n"));
    let third = redact_registry_credentials_in_stream("\nsrc/a.rs:1:ok\n", &mut state);
    assert_eq!(third, "\nsrc/a.rs:1:ok\n");
    assert!(!state.in_credential_block());
    // An unterminated credential line is reported so a stream drops its rest.
    let part = format!(".netrc:1:machine h password {}", &netrc[..4]);
    let redacted = redact_registry_credentials_in_stream(&part, &mut state);
    assert_eq!(redacted, format!(".netrc:1:{CREDENTIAL_FILE_LINE_MARKER}"));
    assert!(state.rest_of_line_redacted());
}

/// Lines that only mention a credential file, or name a look-alike, are kept.
#[test]
fn ordinary_output_is_kept() {
    for text in [
        "see .netrc for the login\n",
        ".npmrc.example:1:_registry=https://registry.example\n",
        "docs/npmrc.md:3:password = described here\n",
        "-rw------- 1 u u 52 Nov 20 10:00 .netrc\n",
        "warning: .pypirc: not used\n",
        "src/guard.rs:12:    \".netrc\",\n",
        "  File: .netrc\n",
        "./.npmrc\n./web/.npmrc\n",
        "",
    ] {
        assert_eq!(redact(text), text, "{text:?}");
    }
}

/// The pre-check holds every credential file name, so a borrowed result
/// never skips a line the file-anchored pass would redact.
#[test]
fn the_pre_check_names_every_credential_file() {
    for file in CREDENTIAL_FILES {
        let base = file.rsplit('/').next().unwrap_or(file);
        let line = format!("x/{file}:1:value");
        if !KEY_REDACTED_FILES.contains(&base) {
            assert!(may_hold_registry_credentials(base), "{file}");
            assert!(
                may_hold_registry_credentials(&base.to_uppercase()),
                "{file}"
            );
        }
        if KEY_REDACTED_FILES.contains(&base) {
            // npm and Yarn lines keep everything but a keyed value.
            assert_eq!(redact(&line), line, "{file}");
        } else {
            assert_eq!(
                redact(&line),
                format!("x/{file}:1:{CREDENTIAL_FILE_LINE_MARKER}"),
                "{file}"
            );
        }
    }
    assert!(may_hold_registry_credentials("\x1b[31mx"));
    assert!(may_hold_registry_credentials("\\u001b[31mx"));
}

/// #7611 item 1: `git grep -p` and `-W` print the function line with `=`
/// (`PATH=LINE`, `PATH=N=LINE`, `N=LINE` under a heading), and `git grep -z`
/// puts a NUL after the number too. Shapes from git 2.56.
#[test]
fn git_grep_function_context_lines_are_redacted() {
    let netrc = fixture("NETRC");
    let marker = CREDENTIAL_FILE_LINE_MARKER;
    let values = [netrc.clone()];
    let show_function = format!(
        ".netrc=machine a.invalid login u password {netrc}\n\
         .netrc:machine b.invalid login w password {netrc}\n"
    );
    assert_redacted(
        "git grep -p",
        &show_function,
        &values,
        &[&format!(".netrc={marker}"), &format!(".netrc:{marker}")],
    );
    let numbered = format!(
        "pkg/_netrc=1=machine a.invalid login u password {netrc}\n\
         pkg/_netrc:2:machine b.invalid login w password {netrc}\n\
         HEAD:.netrc=1=machine a.invalid login u password {netrc}\n"
    );
    assert_redacted(
        "git grep -n -p",
        &numbered,
        &values,
        &[
            &format!("pkg/_netrc=1={marker}"),
            &format!("pkg/_netrc:2:{marker}"),
            &format!("HEAD:.netrc=1={marker}"),
        ],
    );
    let function_context = format!(
        "_netrc-  login u\n\
         _netrc-  password {netrc}\n\
         _netrc=machine b.invalid\n\
         _netrc:  login w\n\
         _netrc-  password {netrc}\n"
    );
    assert_redacted(
        "git grep -W",
        &function_context,
        &values,
        &[
            &format!("_netrc-{marker}"),
            &format!("_netrc={marker}"),
            &format!("_netrc:{marker}"),
        ],
    );
    let heading = format!(
        "_netrc\n\
         2-  login u\n\
         3-  password {netrc}\n\
         4=machine b.invalid\n\
         5:  login w\n\
         6-  password {netrc}\n\
         \n\
         src/a.rs\n\
         4=fn main() {{\n"
    );
    assert_redacted(
        "git grep --heading -n -W",
        &heading,
        &values,
        &[
            &format!("3-{marker}"),
            &format!("4={marker}"),
            &format!("6-{marker}"),
            // A function line of an ordinary file is kept.
            "4=fn main() {",
        ],
    );
    let nul = format!(".netrc\x002\0machine b.invalid login w password {netrc}\n");
    assert_redacted(
        "git grep -z -n",
        &nul,
        &values,
        &[&format!(".netrc\x002\0{marker}")],
    );
}

/// #7611 items 2 and 3: a context line without `-n` is `PATH-LINE` (GNU grep,
/// `git grep -C`, `rg -C` into a pipe), `grep -T` pads the number
/// (`PATH-     5-<TAB>LINE`) and `grep -b` prints an offset. The multi-line
/// `.netrc` layout puts the password on a context line of its own.
#[test]
fn context_lines_without_a_line_number_are_redacted() {
    let netrc = fixture("NETRC");
    let gitcred = fixture("GITCRED");
    let pgpass = fixture("PGPASS");
    let marker = CREDENTIAL_FILE_LINE_MARKER;
    let values = [netrc.clone(), gitcred.clone(), pgpass.clone()];
    let grep_after = format!(
        "_netrc:machine c.invalid\n\
         _netrc-  login z\n\
         _netrc-  password {netrc}\n\
         --\n\
         .git-credentials-https://u:{gitcred}@h.invalid\n\
         .git-credentials:https://w:{gitcred}@c.invalid\n\
         my-app/.pgpass-h.invalid:5432:db:u:{pgpass}\n"
    );
    assert_redacted(
        "grep -r -A2",
        &grep_after,
        &values,
        &[
            &format!("_netrc:{marker}"),
            &format!("_netrc-{marker}"),
            // A `.git-credentials` or `.pgpass` line is one word, like a name.
            &format!(".git-credentials-{marker}"),
            &format!(".git-credentials:{marker}"),
            &format!("my-app/.pgpass-{marker}"),
        ],
    );
    let rg_piped = format!(
        "./.netrc-machine a.invalid login u password {netrc}\n\
         ./.netrc:machine b.invalid login w password {netrc}\n\
         --\n\
         ./src/a-b.rs-fn main() {{}}\n"
    );
    assert_redacted(
        "rg -C1 into a pipe",
        &rg_piped,
        &values,
        &[
            &format!("./.netrc-{marker}"),
            &format!("./.netrc:{marker}"),
            "./src/a-b.rs-fn main() {}",
        ],
    );
    let aligned = format!(
        "_netrc:     4:\tmachine b.invalid\n\
         _netrc-     5-\t  login w\n\
         _netrc-     6-\t  password {netrc}\n\
         _netrc-\t  password {netrc}\n\
         _netrc-146-  password {netrc}\n"
    );
    assert_redacted(
        "grep -rnT -A2, grep -rT, grep -rb",
        &aligned,
        &values,
        &[
            &format!("_netrc:     4:{marker}"),
            &format!("_netrc-     6-{marker}"),
            &format!("_netrc-{marker}"),
            &format!("_netrc-146-{marker}"),
        ],
    );
    // The store writer's JSON image of the same output, and of `grep -rZ`.
    let encoded = serde_json::json!({
        "stdout": format!("_netrc-  password {netrc}\n./.netrc\0machine h password {netrc}\n"),
    })
    .to_string();
    let redacted = redact(&encoded);
    assert!(!redacted.contains(&netrc), "{redacted}");
    let decoded: serde_json::Value = serde_json::from_str(&redacted).expect("still JSON");
    assert_eq!(
        decoded["stdout"],
        format!("_netrc-{marker}\n./.netrc\0{marker}\n")
    );
}

/// The limit `PATH-` brings, kept explicit: a longer name that starts with a
/// credential file name loses its tail in a listing. Everything else with a
/// hyphen, an `=` or a date in it is kept.
#[test]
fn hyphenated_and_assigned_text_is_kept() {
    let marker = CREDENTIAL_FILE_LINE_MARKER;
    assert_eq!(redact(".netrc-old\n"), format!(".netrc-{marker}\n"));
    for text in [
        "my-app/src/main.rs:1:fn main() {}\n",
        "a-b-c=d-e\n",
        "NETRC=/home/u/.netrc curl -n https://h.invalid\n",
        "--netrc-file=/home/u/.netrc\n",
        "2026-11-22,2026-11-23,2026-11-24\n",
        "src/pip-conf.rs-12-let x = 1;\n",
        // A quote is no path character.
        "it's/.netrc-quoted\n",
        ".npmrc-old\n",
        ".npmrc=registry\n",
        ".netrc-\n",
        ".netrc=\n",
    ] {
        assert_eq!(redact(text), text, "{text:?}");
    }
}

/// #7613 item 1: the anchor scan is one pass. A megabyte line of dates, or of
/// credential file names behind a quote, has a separator every few bytes and
/// no blank; a scan that reread the line at each one would take minutes.
#[test]
fn a_long_line_without_blanks_is_scanned_once() {
    let started = std::time::Instant::now();
    for unit in ["2026-11-22,", "\"x/.netrc-", "x.netrc/-", "config.json="] {
        let line = unit.repeat(2 * 1024 * 1024 / unit.len());
        assert_eq!(file_anchored_lead(&line), None, "{unit:?}");
        // The whole pass, as the store writer runs it.
        assert_eq!(redact(&line), line, "{unit:?}");
    }
    // A credential path at the end of such a line is still found.
    let line = format!("{}/.netrc:secret", "a-b=".repeat(256 * 1024));
    assert_eq!(file_anchored_lead(&line), Some(line.len() - "secret".len()));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "anchor scan took {:?}",
        started.elapsed()
    );
}
