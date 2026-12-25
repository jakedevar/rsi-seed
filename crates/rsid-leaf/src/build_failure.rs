//! Conservative recognition of sccache transport failures (#4307).

/// A failed build with this class may be retried without charging a code defect.
pub const SCCACHE_TRANSPORT: &str = "infrastructure_sccache_transport";

/// Incremental so callers can inspect the whole log without retaining it.
#[derive(Default)]
pub struct SccacheTransportFailure {
    wrapper_error: bool,
    transport: bool,
    other_error: bool,
}

impl SccacheTransportFailure {
    /// Observe one complete, untruncated diagnostic/log line. Unknown errors
    /// and compiler diagnostics veto recovery, even alongside a transport error.
    pub fn observe(&mut self, line: &str) {
        // Cargo normally renders ANSI diagnostics. Strip escape sequences before
        // testing prefixes, so a colored rustc error cannot qualify for retry.
        let mut escape = false;
        let plain: String = line
            .chars()
            .filter(|ch| {
                if *ch == '\u{1b}' {
                    escape = true;
                    return false;
                }
                if escape {
                    if ch.is_ascii_alphabetic() {
                        escape = false;
                    }
                    return false;
                }
                true
            })
            .collect();
        let line = plain.trim_start().to_ascii_lowercase();
        if line.starts_with("sccache: error:") {
            if self.wrapper_error && !self.transport {
                self.other_error = true;
            }
            self.wrapper_error = true;
            self.transport = false;
        }
        if line.starts_with("sccache:") {
            if line.starts_with("sccache: error: permission denied (os error 13)") {
                self.transport = true;
            }
            self.transport |= [
                "connection reset",
                "connection refused",
                "failed to read response header",
            ]
            .iter()
            .any(|signature| line.contains(signature));
        } else if (line.starts_with("error") && !line.starts_with("error: could not compile `"))
            || line.starts_with("warning:")
            || line.starts_with("warning[")
            || line.starts_with("fatal error:")
            || line.starts_with("thread '")
            || (line.starts_with("seed-build-rustc:")
                && !line.starts_with("seed-build-rustc: retrying rustc once"))
            || serde_json::from_str::<serde_json::Value>(&line).is_ok_and(|value| {
                value["$message_type"] == "diagnostic" || value["reason"] == "compiler-message"
            })
        {
            self.other_error = true;
        }
    }

    /// Positive evidence of a wrapper failure, with no compiler/other failure.
    #[must_use]
    pub fn is_transport_only(&self) -> bool {
        self.wrapper_error && self.transport && !self.other_error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_errors_qualify_but_compiler_and_mixed_errors_keep_their_cause() {
        for cause in [
            "Connection reset by peer (os error 104)",
            "Connection refused (os error 111)",
            "Failed to read response header",
        ] {
            let transport = format!(
                "sccache: error: failed to execute compile\nsccache: caused by: {cause}\nerror: could not compile `rsid` (bin \"rsid\")\n"
            );
            let mut evidence = SccacheTransportFailure::default();
            for line in transport.lines() {
                evidence.observe(line);
            }
            assert!(evidence.is_transport_only());
            for diagnostic in [
                "error[E0308]: mismatched types",
                "\u{1b}[1;31merror\u{1b}[0m: linking with `cc` failed",
                r#"{"$message_type":"diagnostic","level":"error","message":"bad type"}"#,
                r#"{"reason":"compiler-message","message":{"level":"error"}}"#,
                "warning: unused variable",
                "thread 'rustc' panicked at compiler.rs:1",
                "sccache: error: compiler not supported",
                "seed-build-rustc: direct rustc retry failed",
            ] {
                let mut mixed = SccacheTransportFailure::default();
                for line in transport.lines().chain(std::iter::once(diagnostic)) {
                    mixed.observe(line);
                }
                assert!(!mixed.is_transport_only(), "{diagnostic}");
            }
        }
    }

    #[test]
    fn denied_sccache_connection_retries_without_masking_compiler_errors() {
        let mut evidence = SccacheTransportFailure::default();
        evidence.observe("sccache: error: Permission denied (os error 13)");
        assert!(evidence.is_transport_only());
        evidence.observe("error[E0308]: mismatched types");
        assert!(!evidence.is_transport_only());
    }
}
