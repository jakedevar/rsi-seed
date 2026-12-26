//! Bounded, redacted assertion evidence shared by the landing gates and queue.
use serde_json::Value;
use std::io::Read;
use std::path::Path;

/// One failing test's excerpt: header plus both captured streams (#5382).
pub const GATE_FAILURE_EXCERPT_BYTES: usize = 8 * 1024;
/// Every excerpt of one gate in the queue outcome and the refusal wake (#5382).
pub const GATE_FAILURE_TOTAL_BYTES: usize = 64 * 1024;
/// One stream of one test: two of them and the header fit one excerpt.
const TEST_STREAM_BYTES: usize = 4000;
/// Lines of one stream of one test: the first and last halves around a marker.
const TEST_STREAM_LINES: usize = 78;
pub const GATE_FAILURE_EXCERPT_KEY: &str = "gate_failure_excerpt";

fn newest_bytes(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Keep both the test/log reference and its concluding assertion on a cut.
fn bounded_excerpt(text: &str, limit: usize) -> String {
    const MARKER: &str = "\n[output elided]\n";
    if text.len() <= limit {
        return text.to_owned();
    }
    if limit <= MARKER.len() {
        return newest_bytes(text, limit).to_owned();
    }
    let edge = (limit - MARKER.len()) / 2;
    let mut end = edge;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MARKER}{}", &text[..end], newest_bytes(text, edge))
}

/// Share a fixed queue-outcome budget without cutting short excerpts to make
/// room for another excerpt's unused allowance. Every full record stays in
/// the lander log, including those omitted from this bounded summary.
pub fn summarize_failure_excerpts(mut excerpts: Vec<String>, limit: usize) -> String {
    if excerpts.is_empty() {
        return String::new();
    }
    let omitted = excerpts.len().saturating_sub(32);
    excerpts.truncate(32);
    if omitted > 0 {
        excerpts.push(format!(
            "(+{omitted} further failure excerpts in queue gate log)"
        ));
    }
    excerpts.sort_by_key(String::len);
    let count = excerpts.len();
    let mut budget = limit.saturating_sub(count - 1);
    excerpts
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            let kept = bounded_excerpt(&text, budget / (count - index));
            budget -= kept.len();
            kept
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One JSON-escaped line for the lander log and the queue outcome. Reserve
/// equal room for both streams so verbose stdout cannot crowd out a panic on
/// stderr. Escaping keeps test output from becoming lander receipt fields.
pub fn gate_failure_excerpt_line(test: &str, stdout: &str, stderr: &str) -> String {
    let header = format!("failing test: {}\nstdout tail:\n", newest_bytes(test, 256));
    const STDERR_HEADER: &str = "\nstderr tail:\n";
    let stream_bytes = (GATE_FAILURE_EXCERPT_BYTES - header.len() - STDERR_HEADER.len()) / 2;
    let excerpt = format!(
        "{header}{}{STDERR_HEADER}{}",
        newest_bytes(&test_failure_output(test, stdout), stream_bytes),
        newest_bytes(&test_failure_output(test, stderr), stream_bytes),
    );
    format!("{GATE_FAILURE_EXCERPT_KEY}={}", serde_json::json!(excerpt))
}

/// This test's captured section, with at most 80 lines and 4000 bytes of redacted
/// output. Cached base evidence may start directly at `panicked at`; keep it
/// usable too. Stop at the next test so one red never borrows another's panic.
pub fn test_failure_output(test: &str, output: &str) -> String {
    let header = format!("---- {test} stdout ----");
    let stderr_header = format!("---- {test} stderr ----");
    let thread = format!("thread '{test}'");
    let nextest_header = |line: &str| {
        line.trim_start().starts_with("---")
            && (line.contains("STDOUT:") || line.contains("STDERR:"))
    };
    let owns_nextest_header =
        |line: &str| nextest_header(line) && line.split_whitespace().any(|word| word == test);
    let mut offset = 0;
    let nextest_start = output.split_inclusive('\n').find_map(|line| {
        let start = offset;
        offset += line.len();
        owns_nextest_header(line).then_some(start)
    });
    let section_start = output
        .find(&header)
        .or_else(|| output.find(&stderr_header))
        .or(nextest_start);
    let start = section_start.or_else(|| output.find(&thread));
    if start.is_none()
        && !output.starts_with("panicked at ")
        && (output.contains("---- ") || output.contains("thread '"))
    {
        return "no captured output for this test".into();
    }
    let section = start.map_or(output, |start| &output[start..]);
    let lines: Vec<_> = section
        .lines()
        .enumerate()
        .take_while(|(at, line)| {
            *at == 0
                || !((line.starts_with("---- ") || nextest_header(line))
                    && !owns_nextest_header(line)
                    || section_start.is_none()
                        && line.starts_with("thread '")
                        && !line.starts_with(&thread)
                    || line.trim() == "failures:"
                    || line.starts_with("test result:"))
        })
        .map(|(_, line)| line)
        .collect();
    let text = rsi_common::satellite_qa::redact_failure_output(&lines.join("\n"));
    let lines: Vec<_> = text.lines().collect();
    // Byte clipping can split one line and add its own elision line. Leave
    // room for those two lines so both bounds hold together.
    let text = if lines.len() > TEST_STREAM_LINES {
        format!(
            "{}\n[output elided]\n{}",
            lines[..TEST_STREAM_LINES / 2 - 1].join("\n"),
            lines[lines.len() - TEST_STREAM_LINES / 2..].join("\n")
        )
    } else {
        text
    };
    bounded_excerpt(&text, TEST_STREAM_BYTES)
}

/// The panic or error lines of a failed isolated retry, bounded, so a refusal
/// receipt names the failing assertion and not only the test. Flakes such as
/// #926 were refused repeatedly with no assertion on record.
pub fn retry_failure_evidence(report: &crate::integration::GuardCommandReport) -> String {
    const LIMIT: usize = 2048;
    /// Lines of one panic message kept verbatim; the rest are counted.
    const PANIC_LINES: usize = 4;
    /// Room kept for the elision marker so the result stays within `LIMIT`.
    const MARKER_RESERVE: usize = 96;
    let mut evidence = String::new();
    let mut full = false;
    let mut omitted = 0usize;
    for stream in [&report.stderr_tail, &report.stdout_tail] {
        let stream = rsi_common::satellite_qa::redact_failure_output(stream);
        let lines: Vec<&str> = stream.lines().map(str::trim).collect();
        for (index, line) in lines.iter().enumerate() {
            let details: Vec<&str> = if line.contains("panicked at") {
                // The whole message, up to the next panic, the backtrace note
                // or the libtest summary: a multi-line list is one message.
                lines[index..]
                    .iter()
                    .enumerate()
                    .take_while(|(offset, text)| {
                        *offset == 0
                            || !(text.contains("panicked at")
                                || text.starts_with("stack backtrace")
                                || text.starts_with("---- ")
                                || text.starts_with("failures:"))
                    })
                    .map(|(_, text)| *text)
                    .filter(|text| !text.is_empty() && !text.starts_with("note: run with"))
                    .collect()
            } else if line.starts_with("Error: ") {
                vec![*line]
            } else {
                continue;
            };
            let cap = if line.contains("panicked at") {
                PANIC_LINES
            } else {
                1
            };
            for (position, detail) in details.iter().enumerate() {
                if full || position >= cap {
                    omitted += 1;
                    continue;
                }
                if evidence.len() + detail.len() + 3 > LIMIT - MARKER_RESERVE {
                    full = true;
                    omitted += 1;
                    continue;
                }
                if !evidence.is_empty() {
                    evidence.push_str(" | ");
                }
                evidence.push_str(detail);
            }
        }
    }
    if omitted > 0 {
        // The lander does not know the queue log path; the refusal is stored
        // beside it, so name the log by role.
        evidence.push_str(&format!(
            " (+{omitted} more lines; bounded output in the queue gate log)"
        ));
    }
    evidence
}

/// Read the runner's retained package logs before checking its verdict.
/// A green baseline-red receipt needs the same evidence as a refused one.
pub fn generic_failure_lines(receipt: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    for package in receipt["packages"].as_array().into_iter().flatten() {
        if package["status"] != "failed" {
            continue;
        }
        let name = package["package"].as_str().unwrap_or("unknown package");
        let path = package["log"].as_str();
        let output = path
            .and_then(|path| {
                let mut bytes = Vec::new();
                std::fs::File::open(Path::new(path))
                    .ok()?
                    .take(512 * 1024 + 1024)
                    .read_to_end(&mut bytes)
                    .ok()?;
                Some(String::from_utf8_lossy(&bytes).into_owned())
            })
            .unwrap_or_else(|| "retained package log unavailable".into());
        let tests: Vec<_> = package["failed_tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|failure| failure["test"].as_str())
            .collect();
        for test in if tests.is_empty() { vec!["*"] } else { tests } {
            let redacted_log = match path {
                Some(path) => match Path::new(path).strip_prefix(rsi_common::identity::home()) {
                    Ok(rel) => {
                        // #1660: keep leading-slash context and redact before 512-byte truncation while keeping uppercase $SEED_HOME outside redaction.
                        let rel = rel.display().to_string();
                        let rel = if std::path::MAIN_SEPARATOR == '/' {
                            rel
                        } else {
                            rel.replace(std::path::MAIN_SEPARATOR, "/")
                        };
                        let slashed = format!("/{rel}");
                        let redacted = rsi_common::satellite_qa::redact_failure_output(
                            newest_bytes(&slashed, 4096),
                        );
                        let joined = if redacted.starts_with('/') {
                            format!("$SEED_HOME{redacted}")
                        } else {
                            format!("$SEED_HOME/{redacted}")
                        };
                        newest_bytes(&joined, 512).to_owned()
                    }
                    Err(_) => {
                        // #1660: redact bounded external log paths before applying the 512-byte tail cap.
                        let redacted = rsi_common::satellite_qa::redact_failure_output(
                            newest_bytes(path, 4096),
                        );
                        newest_bytes(&redacted, 512).to_owned()
                    }
                },
                None => "unavailable".into(),
            };
            let output = format!(
                "failing test: {}\npackage: {}\npackage_log={}\n{}",
                rsi_common::satellite_qa::redact_failure_output(newest_bytes(test, 256)),
                rsi_common::satellite_qa::redact_failure_output(newest_bytes(name, 256)),
                redacted_log,
                test_failure_output(test, &output)
            );
            // Redact values independently: an opaque path can otherwise absorb
            // the package_log= label into the same secret-shaped word.
            lines.push(format!(
                "{GATE_FAILURE_EXCERPT_KEY}={}",
                serde_json::json!(output)
            ));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn long_failure_keeps_its_assertion_and_tail_after_redaction() {
        let output = format!(
            "---- demo::red stdout ----\nthread 'demo::red' panicked at demo.rs:1:1:\nassertion failed: initial evidence\n{}\napi_key=fixture-secret\nfinal context",
            "界".repeat(8192)
        );
        let evidence = test_failure_output("demo::red", &output);
        assert!(evidence.len() <= TEST_STREAM_BYTES);
        assert!(
            evidence.contains("assertion failed: initial evidence"),
            "{evidence}"
        );
        assert!(
            evidence.ends_with("[REDACTED]\nfinal context"),
            "{evidence}"
        );
        assert!(evidence.contains("[output elided]"), "{evidence}");
        let blank_lines = format!(
            "---- demo::red stdout ----\n{}{}",
            "\n".repeat(37),
            "界".repeat(8192)
        );
        let clipped = test_failure_output("demo::red", &blank_lines);
        assert!(clipped.len() <= TEST_STREAM_BYTES && clipped.lines().count() <= 80);
    }

    #[test]
    fn generic_receipt_keeps_each_tests_output_and_retained_log_reference() {
        // #1660: root the fixture inside identity::home() so job TMPDIR under /Users/ does not trigger user-path redaction.
        let home = rsi_common::identity::home();
        std::fs::create_dir_all(&home).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("GateEvidence012345678901234567890123456789.")
            .tempdir_in(&home)
            .unwrap();
        let path = dir.path().join("demo.head.log");
        std::fs::write(&path, "---- first stdout ----\nthread 'first' panicked at demo.rs:1:1:\nfirst assertion failed\napi_key=fixture-secret\n---- second stdout ----\nthread 'second' panicked at demo.rs:2:1:\nsecond assertion failed").unwrap();
        // Baseline-only reds also have a green receipt: verdicts are independent.
        let receipt = serde_json::json!({"ok":true, "packages":[{
            "package":"demo", "status":"failed", "log":path,
            "failed_tests":[{"test":"first"},{"test":"second"}]
        }]});
        let lines = generic_failure_lines(&receipt);
        assert_eq!(lines.len(), 2);
        for (line, test) in lines.iter().zip(["first", "second"]) {
            let excerpt: String = serde_json::from_str(line.split_once('=').unwrap().1).unwrap();
            assert!(
                excerpt.contains(&format!("{test} assertion failed")),
                "{excerpt}"
            );
            assert!(
                excerpt.contains("package_log=$SEED_HOME/[REDACTED]."),
                "{excerpt}"
            );
            assert!(excerpt.contains("demo.head.log"), "{excerpt}");
            assert!(excerpt.len() <= GATE_FAILURE_EXCERPT_BYTES);
        }
        assert!(lines[0].contains("[REDACTED]"));
    }

    // #1660: verify $SEED_HOME job paths survive while user, secret, and boundary-straddling paths still redact.
    #[test]
    fn generic_receipt_preserves_seed_home_job_log_and_redacts_external_user_path_1660() {
        let home = rsi_common::identity::home();
        let job_dir = home
            .join("jobs")
            .join("a1b2c3d4-e5f6-4a7b-8c9d-0e1f2a3b4c5d");
        std::fs::create_dir_all(&job_dir).unwrap();
        let log_path = job_dir.join("demo.head.log");
        std::fs::write(
            &log_path,
            "---- first stdout ----\nthread 'first' panicked at demo.rs:1:1:\nfirst assertion failed",
        )
        .unwrap();
        let rel = log_path
            .strip_prefix(&home)
            .unwrap()
            .display()
            .to_string()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let receipt = serde_json::json!({"ok": false, "packages": [{
            "package": "demo", "status": "failed", "log": log_path,
            "failed_tests": [{"test": "first"}]
        }]});
        let lines = generic_failure_lines(&receipt);
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_dir(&job_dir);
        assert_eq!(lines.len(), 1);
        let excerpt: String = serde_json::from_str(lines[0].split_once('=').unwrap().1).unwrap();
        assert!(
            excerpt.contains(&format!("package_log=$SEED_HOME/{rel}\n")),
            "{excerpt}"
        );

        let external = serde_json::json!({"ok": false, "packages": [{
            "package": "demo", "status": "failed", "log": "/Users/fixture/private/demo.head.log",
            "failed_tests": [{"test": "first"}]
        }]});
        let external_lines = generic_failure_lines(&external);
        let external_excerpt: String =
            serde_json::from_str(external_lines[0].split_once('=').unwrap().1).unwrap();
        assert!(
            external_excerpt.contains("package_log=[REDACTED]\n"),
            "{external_excerpt}"
        );
        assert!(!external_excerpt.contains("fixture"), "{external_excerpt}");

        // #1660: keep leading-slash user-home redaction active under $SEED_HOME/Users and $SEED_HOME/home.
        for user_root in ["Users", "home"] {
            let user_log = home.join(user_root).join("alice").join("demo.log");
            let user_receipt = serde_json::json!({"ok": false, "packages": [{
                "package": "demo", "status": "failed", "log": user_log,
                "failed_tests": [{"test": "first"}]
            }]});
            let user_lines = generic_failure_lines(&user_receipt);
            let user_excerpt: String =
                serde_json::from_str(user_lines[0].split_once('=').unwrap().1).unwrap();
            assert!(!user_excerpt.contains("alice"), "{user_excerpt}");
            assert!(
                user_excerpt.contains("package_log=$SEED_HOME/[REDACTED]\n"),
                "{user_excerpt}"
            );
        }

        // #1660: redact before 512-byte truncation so a token= secret straddling the old ~501-byte cut cannot leak.
        let mut straddle_seed = home.join("p").join("token=mysecretvalue123");
        for _ in 0..235 {
            straddle_seed = straddle_seed.join("a");
        }
        let straddle_seed = straddle_seed.join("demo.head.log");
        let straddle_rel_len = straddle_seed
            .strip_prefix(&home)
            .unwrap()
            .display()
            .to_string()
            .len();
        assert!(
            (504..=512).contains(&straddle_rel_len),
            "expected ~505-byte relative path, got {straddle_rel_len}"
        );
        let straddle_receipt = serde_json::json!({"ok": false, "packages": [{
            "package": "demo", "status": "failed", "log": straddle_seed,
            "failed_tests": [{"test": "first"}]
        }]});
        let straddle_lines = generic_failure_lines(&straddle_receipt);
        let straddle_excerpt: String =
            serde_json::from_str(straddle_lines[0].split_once('=').unwrap().1).unwrap();
        assert!(
            !straddle_excerpt.contains("mysecretvalue123"),
            "{straddle_excerpt}"
        );
        assert!(
            straddle_excerpt.contains("package_log=$SEED_HOME/p/[REDACTED]\n"),
            "{straddle_excerpt}"
        );

        // #1660: redact external paths before 512-byte truncation as well.
        let external_straddle = format!(
            "/tmp/p/token=mysecretvalue123/{}demo.head.log",
            "a/".repeat(239)
        );
        assert!(external_straddle.len() > 512);
        let external_straddle_receipt = serde_json::json!({"ok": false, "packages": [{
            "package": "demo", "status": "failed", "log": external_straddle,
            "failed_tests": [{"test": "first"}]
        }]});
        let external_straddle_lines = generic_failure_lines(&external_straddle_receipt);
        let external_straddle_excerpt: String =
            serde_json::from_str(external_straddle_lines[0].split_once('=').unwrap().1).unwrap();
        assert!(
            !external_straddle_excerpt.contains("mysecretvalue123"),
            "{external_straddle_excerpt}"
        );
        assert!(
            external_straddle_excerpt.contains("package_log=/tmp/p/[REDACTED]\n"),
            "{external_straddle_excerpt}"
        );

        let secret_dir = home.join("sk-test0123456789abcdef0123456789");
        let secret_receipt = serde_json::json!({"ok": false, "packages": [{
            "package": "demo", "status": "failed", "log": secret_dir.join("demo.head.log"),
            "failed_tests": [{"test": "first"}]
        }]});
        let secret_lines = generic_failure_lines(&secret_receipt);
        let secret_excerpt: String =
            serde_json::from_str(secret_lines[0].split_once('=').unwrap().1).unwrap();
        let expected_secret_rel = Path::new("[REDACTED]")
            .join("demo.head.log")
            .display()
            .to_string()
            .replace(std::path::MAIN_SEPARATOR, "/");
        assert!(
            secret_excerpt.contains(&format!("package_log=$SEED_HOME/{expected_secret_rel}\n")),
            "{secret_excerpt}"
        );
    }
    #[test]
    fn retry_failure_evidence_names_the_failing_assertion() {
        let stderr = concat!(
            "thread 'session::rotation::fence_tests::moved_tip' (4242) panicked at crates/rsid/src/session/rotation/fence_tests.rs:929:5:\n",
            "assertion `left == right` failed\n",
            "  left: 0\n",
            " right: 1\n",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
        );
        let report = crate::integration::GuardCommandReport {
            program: "cargo".into(),
            args: vec!["test".into()],
            status: crate::integration::GuardStatus::Failed { code: Some(101) },
            stdout_tail:
                "test session::rotation::fence_tests::moved_tip ... FAILED\nError: settle refused\n"
                    .into(),
            stderr_tail: stderr.into(),
            output_truncated: false,
            duration: Duration::from_secs(5),
        };
        assert_eq!(
            retry_failure_evidence(&report),
            "thread 'session::rotation::fence_tests::moved_tip' (4242) panicked at \
             crates/rsid/src/session/rotation/fence_tests.rs:929:5: | \
             assertion `left == right` failed | left: 0 | right: 1 | Error: settle refused"
        );
        let flood = crate::integration::GuardCommandReport {
            stderr_tail: "thread 't' panicked at x.rs:1:1:\nboom\n".repeat(400),
            ..report
        };
        let flooded = retry_failure_evidence(&flood);
        assert!(flooded.len() <= 2048, "{}", flooded.len());
        assert!(
            flooded.contains("more lines; bounded output in the queue gate log)"),
            "{flooded}"
        );
    }
    #[test]
    fn retry_failure_evidence_reports_the_cut_of_a_long_panic_list() {
        let mut stderr = String::from(
            "thread 't' (1) panicked at scan.rs:9:5:\nclassified sites that no longer name x: [\n",
        );
        for site in 0..30 {
            stderr.push_str(&format!("    site_{site}.rs::f,\n"));
        }
        stderr.push_str("]\nnote: run with `RUST_BACKTRACE=1` environment variable\n");
        let report = crate::integration::GuardCommandReport {
            program: "cargo".into(),
            args: vec!["test".into()],
            status: crate::integration::GuardStatus::Failed { code: Some(101) },
            stdout_tail: String::new(),
            stderr_tail: stderr,
            output_truncated: false,
            duration: Duration::from_secs(1),
        };
        let evidence = retry_failure_evidence(&report);
        assert!(
            evidence.starts_with("thread 't' (1) panicked at scan.rs:9:5: | classified sites"),
            "{evidence}"
        );
        // 33 message lines (panic line, opener, 30 sites, closer); 4 kept, 29 cut.
        assert!(
            evidence.ends_with("(+29 more lines; bounded output in the queue gate log)"),
            "{evidence}"
        );
    }
}
