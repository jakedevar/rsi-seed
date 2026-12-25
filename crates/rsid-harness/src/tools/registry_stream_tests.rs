//! #7427 hostile tests for [`RegistryStreamRedactor`]. Every value is a
//! fixture; no real file or credential is read.

use super::*;
use rsi_common::credential_file_guard::{REGISTRY_CREDENTIAL_MARKER, redact_registry_credentials};

/// A fixture registry value, assembled from parts; never a real token. It
/// shares no 8-byte window with the marker or the fixture paths.
fn fixture_value() -> String {
    ["fx7427", "q9Zk", "W3vN", "p0Lm"].join("-")
}

fn run_chunks(input: &[u8], chunk: usize) -> Vec<u8> {
    let mut redactor = RegistryStreamRedactor::default();
    let mut out = Vec::new();
    for piece in input.chunks(chunk) {
        out.extend(redactor.push(piece));
    }
    out.extend(redactor.finish());
    out
}

/// No 8-byte window of `value` survives in `rendered`.
fn assert_no_fragment(rendered: &[u8], value: &str, case: &str) {
    let leaked = value
        .as_bytes()
        .windows(8)
        .any(|window| rendered.windows(8).any(|seen| seen == window));
    assert!(!leaked, "{case}: output kept a fragment of the value");
}

const CHUNKS: [usize; 9] = [1, 2, 3, 5, 7, 13, 64, 4096, 8192];

/// Inputs that hold a fixture value the whole-text pass redacts.
fn credential_corpus(value: &str) -> Vec<String> {
    vec![
        format!("pkg/.npmrc://registry.example/:_authToken={value}\nsrc/main.rs:fn main() {{}}\n"),
        format!("./.yarnrc.yml:npmAuthToken: \"{value}\"\n"),
        format!("./.yarnrc:_authToken {value}\n"),
        format!("{{\"out\":\"x\\n_authToken={value}\\n\"}}\n"),
        format!("  _password = {value}\r\nnext\n"),
        format!("_auth={value}"),
        format!("line \u{3b1} \u{17f}\n//host/:_pa\u{17f}\u{17f}word={value}\n"),
        format!("Password: _authToken={value}\n"),
        format!("x:{}\t_authToken =   {value}\n", " ".repeat(9000)),
    ]
}

/// The stream redacts exactly as the whole-text pass would, at every chunk
/// size, and keeps no fragment of the value.
#[test]
fn stream_matches_the_whole_text_pass_at_every_chunk_size() {
    let value = fixture_value();
    for input in credential_corpus(&value) {
        let expected = redact_registry_credentials(&input).into_owned();
        assert!(
            expected.contains(REGISTRY_CREDENTIAL_MARKER),
            "fixture must redact"
        );
        for chunk in CHUNKS.into_iter().chain(1..40) {
            let out = run_chunks(input.as_bytes(), chunk);
            assert_no_fragment(&out, &value, &format!("chunk {chunk}"));
            assert!(
                out == expected.as_bytes(),
                "chunk {chunk}: {:?}",
                String::from_utf8_lossy(&out)
            );
        }
    }
}

/// Text the whole-text pass keeps (prose, environment references, binary
/// bytes, split multi-byte characters) passes through byte-identical.
#[test]
fn ordinary_output_passes_unchanged_at_every_chunk_size() {
    let mut inputs: Vec<Vec<u8>> = vec![
        b"see the _authToken docs for details\n".to_vec(),
        b"_authToken=${NPM_TOKEN}\n//host/:_auth=$NPM_AUTH\n".to_vec(),
        b"ok \xff\xfe bytes \xe2\x82\xac euro\nprogress 50%".to_vec(),
        "line \u{3b1}\n0123456789abcdef\n".repeat(40).into_bytes(),
        b"no newline at all, then a partial key _aut".to_vec(),
    ];
    inputs.push(format!("{}\n", "word ".repeat(5000)).into_bytes());
    for input in inputs {
        for chunk in CHUNKS {
            assert!(
                run_chunks(&input, chunk) == input,
                "chunk {chunk}: {:?}",
                String::from_utf8_lossy(&input)
            );
        }
    }
}

/// An incomplete line with no key word is shown at once (a prompt stays
/// visible while a process waits); a key word holds the line until its value
/// is decided.
#[test]
fn only_a_line_that_may_hold_a_value_is_held() {
    let value = fixture_value();
    let mut redactor = RegistryStreamRedactor::default();
    assert!(redactor.push(b"Password: ") == b"Password: ");
    assert!(!redactor.has_pending());
    assert!(redactor.push(b"_authToken=").is_empty());
    assert!(redactor.push(value.as_bytes()).is_empty());
    assert!(redactor.has_pending());
    let rest = redactor.push(b"\n");
    assert!(rest == format!("_authToken={REGISTRY_CREDENTIAL_MARKER}\n").as_bytes());
    assert!(!redactor.has_pending());
}

/// A key word split across reads after an emitted line start is still seen
/// with its lead, and only the value is replaced.
#[test]
fn a_key_split_after_emitted_context_is_redacted() {
    let value = fixture_value();
    let mut redactor = RegistryStreamRedactor::default();
    let mut out = redactor.push(b"pkg/.npmrc:_au");
    assert!(out == b"pkg/.npmrc:_au", "no key word yet");
    out.extend(redactor.push(format!("thToken={value}\n").as_bytes()));
    assert!(out == format!("pkg/.npmrc:_authToken={REGISTRY_CREDENTIAL_MARKER}\n").as_bytes());
}

/// A held line longer than the hold bound is cut at a blank, never between a
/// key and its value, wherever the reads end; values on both sides of a cut
/// are redacted, and the result matches the whole-text pass.
#[test]
fn a_long_held_line_is_cut_without_separating_a_key_from_its_value() {
    let value = fixture_value();
    let words = "w ".repeat(6000);
    let inputs = [
        format!("x:_authToken={value} {words}\t_password={value} end\n"),
        format!("{words}pkg/.npmrc:_authToken = {value} tail words\n"),
        format!("{{\"blob\":\"{words}\\n_authToken={value}\\n\"}}\n"),
        format!("x:_authToken={value} {words}x:_auth={value}"),
        format!("x:_auth {words}{}\t_authToken={value}\n", "  ".repeat(9000)),
    ];
    for input in inputs {
        let expected = redact_registry_credentials(&input).into_owned();
        for chunk in CHUNKS {
            let out = run_chunks(input.as_bytes(), chunk);
            assert_no_fragment(&out, &value, &format!("chunk {chunk}"));
            assert!(out == expected.as_bytes(), "chunk {chunk}");
        }
    }
}

/// Held bytes stay bounded on a line that never ends; the value at its start
/// is redacted.
#[test]
fn a_line_that_never_ends_holds_bounded_bytes() {
    let mut redactor = RegistryStreamRedactor::default();
    let mut out = redactor.push(b"x:_authToken=");
    let filler = vec![b'v'; 8192];
    for _ in 0..40 {
        out.extend(redactor.push(&filler));
        assert!(redactor.pending.len() <= MAX_HELD_BYTES + filler.len());
    }
    out.extend(redactor.finish());
    assert!(out.starts_with(format!("x:_authToken={REGISTRY_CREDENTIAL_MARKER}").as_bytes()));
}

/// A settled view shows held bytes as end of stream would, and changes
/// nothing: a later read still completes the line.
#[test]
fn settled_after_previews_without_ending_the_line() {
    let value = fixture_value();
    let mut redactor = RegistryStreamRedactor::default();
    assert!(
        redactor
            .push(format!("x:_authToken={}", &value[..10]).as_bytes())
            .is_empty()
    );
    let preview = redactor.settled_after(b"");
    assert!(preview == format!("x:_authToken={REGISTRY_CREDENTIAL_MARKER}").as_bytes());
    let mut out = redactor.push(format!("{}\n", &value[10..]).as_bytes());
    out.extend(redactor.finish());
    assert!(out == format!("x:_authToken={REGISTRY_CREDENTIAL_MARKER}\n").as_bytes());
}

#[test]
fn debug_shows_no_held_bytes() {
    let value = fixture_value();
    let mut redactor = RegistryStreamRedactor::default();
    let _ = redactor.push(format!("x:_authToken={value}").as_bytes());
    let debug = format!("{redactor:?}");
    assert!(debug.contains("pending_len"));
    assert_no_fragment(debug.as_bytes(), &value, "debug");
}

/// The exec chain redacts a bearer and a registry value in one stream at every
/// chunk size, and its settled view matches what `finish` emits.
#[test]
fn exec_chain_redacts_bearer_and_registry_value_at_every_chunk_size() {
    let value = fixture_value();
    let bearer = ["bearer", "fx", "Lq8T", "zR4m"].join("-");
    let key = ["_auth", "Token"].concat();
    let input = format!("token {bearer}\n./.npmrc:{key}={value}");
    let expected = format!(
        "token {}\n./.npmrc:{key}={REGISTRY_CREDENTIAL_MARKER}",
        super::super::secret_stream::REDACTED_MARKER
    );
    for chunk in CHUNKS.into_iter().chain(1..40) {
        let mut redactor = ExecStreamRedactor::new(Some(&bearer));
        let mut out = Vec::new();
        for piece in input.as_bytes().chunks(chunk) {
            out.extend(redactor.push(piece));
        }
        let mut settled = out.clone();
        settled.extend(redactor.settled_pending().unwrap_or_default());
        out.extend(redactor.finish());
        assert_eq!(String::from_utf8_lossy(&out), expected, "chunk {chunk}");
        assert_eq!(settled, out, "chunk {chunk}: settled view");
        assert_no_fragment(&out, &value, &format!("chunk {chunk}"));
        assert_no_fragment(&out, &bearer, &format!("chunk {chunk} bearer"));
        assert!(
            redactor.settled_pending().is_none(),
            "chunk {chunk}: drained"
        );
    }
}

/// #7428, #7585: search output that reaches a `.netrc`, `.pypirc` or docker
/// `config.json` (the shapes `grep -r`, `git grep`, and `rg` on a terminal
/// print, plain and coloured) streams exactly as the whole-text pass redacts
/// it, at every read size: a heading group carries across reads, and a
/// coloured line is held until it is complete.
#[test]
fn credential_file_search_output_streams_like_the_whole_text_pass() {
    use rsi_common::credential_file_lines::CREDENTIAL_FILE_LINE_MARKER;
    let value = fixture_value();
    let esc = "\x1b";
    let inputs = [
        format!(".netrc:1:machine h login u password {value}\nsrc/a.rs:2:ok\n"),
        format!("HEAD:pkg/.pypirc:password = {value}\n"),
        format!(
            "./.docker/config.json\r\n4:      \"auth\": \"{value}\"\r\n--\r\n9:{value}\r\n\r\n\
             ./src/a.rs\r\n3:ok\r\n"
        ),
        format!(
            "{esc}[0m{esc}[35m.netrc{esc}[0m\r\n{esc}[0m{esc}[32m1{esc}[0m:password \
             {esc}[1m{esc}[31m{value}{esc}[0m\r\n"
        ),
        format!(
            "{esc}[0m{esc}[35mpkg/.npmrc{esc}[0m\r\n{esc}[0m{esc}[32m1{esc}[0m:_{esc}[0m\
             {esc}[1m{esc}[31mauth{esc}[0mToken={value}\r\n"
        ),
        format!("{esc}[1;35m.git-credentials{esc}[m{esc}[36m:{esc}[mhttps://u:{value}@h\n"),
    ];
    for input in inputs {
        let expected = redact_registry_credentials(&input).into_owned();
        assert!(
            expected.contains(CREDENTIAL_FILE_LINE_MARKER)
                || expected.contains(REGISTRY_CREDENTIAL_MARKER),
            "fixture must redact: {input:?}"
        );
        for chunk in CHUNKS.into_iter().chain(1..40) {
            let out = run_chunks(input.as_bytes(), chunk);
            assert_eq!(
                String::from_utf8_lossy(&out),
                expected,
                "chunk {chunk}: {input:?}"
            );
            assert_no_fragment(&out, &value, &format!("chunk {chunk}"));
        }
    }
}

/// #7428: a credential file line longer than the held-line bound is shown as
/// the marker once, and nothing of the rest of the line follows.
#[test]
fn a_cut_credential_file_line_drops_its_rest() {
    use rsi_common::credential_file_lines::CREDENTIAL_FILE_LINE_MARKER;
    let value = fixture_value();
    let input = format!(
        ".docker/config.json:{}{value}{}\nsrc/a.rs:1:ok\n",
        "{\"auths\":{\"h\":{\"auth\":\"".repeat(400),
        "x".repeat(70_000)
    );
    for chunk in [512, 4096, 8192, 100_000] {
        let out = run_chunks(input.as_bytes(), chunk);
        let text = String::from_utf8_lossy(&out);
        assert_eq!(
            text,
            format!(".docker/config.json:{CREDENTIAL_FILE_LINE_MARKER}\nsrc/a.rs:1:ok\n"),
            "chunk {chunk}"
        );
    }
}

/// #7596, #7598: a bare registry key behind diff markers, graph columns, a
/// line prefix, an output indicator or word-diff brackets is redacted by the
/// stream as by the whole-text pass, wherever a read splits the line. The
/// prefix is emitted as context before the key arrives, so the key is matched
/// against the start of its line, not the start of its chunk.
#[test]
fn diff_marked_keys_stream_like_the_whole_text_pass() {
    let value = fixture_value();
    let diff = format!(
        "diff --git a/.npmrc b/.npmrc\n\
         @@ -1,2 +1,2 @@\n \
         registry=https://r.example.invalid/\n\
         -_password={value}\n\
         +_authToken={value}\n\
         ++npmAuthToken: {value}\n \
         -_auth={value}\n\
         | | +_authToken={value}\n\
         |   -_authToken={value}\n\
         :+_authToken={value}\n\
         >_authToken={value}\n\
         [-_authToken={value}-]{{+_authToken={value}+}}\n\
         +_authToken {value}\n\
         diff --git a/src/auth.py b/src/auth.py\n\
         +    self._password = password\n\
         + see the _authToken docs\n"
    );
    let expected = redact_registry_credentials(&diff).into_owned();
    assert_eq!(
        expected.matches(REGISTRY_CREDENTIAL_MARKER).count(),
        10,
        "{expected}"
    );
    assert!(expected.contains("+    self._password = password\n"));
    assert!(expected.contains("+ see the _authToken docs\n"));
    for chunk in CHUNKS.into_iter().chain(1..40) {
        let out = run_chunks(diff.as_bytes(), chunk);
        assert_no_fragment(&out, &value, &format!("chunk {chunk}"));
        assert!(
            out == expected.as_bytes(),
            "chunk {chunk}: {:?}",
            String::from_utf8_lossy(&out)
        );
    }
    // The exec chain puts the streamed text into a typed JSON result, which
    // the final whole-result pass reads again: it finds only markers.
    let encoded = serde_json::json!({"output": expected}).to_string();
    assert_eq!(redact_registry_credentials(&encoded), encoded);
}

/// A long line cut by the stream keeps its cut a barrier: a key after the
/// cut is not read as the start of a line, whatever punctuation precedes it.
#[test]
fn a_cut_line_does_not_start_a_new_key_prefix() {
    let line = format!("{} +_authToken is described here\n", "word ".repeat(4000));
    for chunk in [64, 4096, 8192] {
        let out = run_chunks(line.as_bytes(), chunk);
        assert!(out == line.as_bytes(), "chunk {chunk}");
    }
}
