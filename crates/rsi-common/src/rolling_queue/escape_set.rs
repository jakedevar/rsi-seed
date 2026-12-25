//! #6645 item 2: the QA escape set in the gate. The merge queue names every
//! test a full-library QA run failed recently (`--escape-test`, derived from
//! the QA receipts); the gate resolves each name to its exact filter at the
//! candidate with the verified tool's claim inventory (`resolve-fix-claims`)
//! and runs it on top of whatever it selected, like a claimed fix's filter.
//! It only adds runs. When the queue could not read the set
//! (`--escape-set-unavailable`) or the gate cannot resolve it, the gate widens
//! instead (every affected crate also runs unfiltered): never fewer tests.
//! The queue (`rsid-jobs`) writes these flags and the lander reads them.

/// The lander flag that names one escape-set test (repeated).
pub const ESCAPE_TEST_FLAG: &str = "--escape-test";
/// The lander flag that reports an escape set the queue could not read.
pub const ESCAPE_SET_UNAVAILABLE_FLAG: &str = "--escape-set-unavailable";

/// What the queue asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    /// Exact libtest names, at most [`MAX_TESTS`].
    pub tests: Vec<String>,
    /// Why the queue could not read the set.
    pub unavailable: Option<String>,
}

/// The most names one gate accepts (the queue caps the set at 60).
pub const MAX_TESTS: usize = 128;

/// The receipt and gate-log line prefix.
pub const LINE_PREFIX: &str = "qa_escape_set";

impl Request {
    /// Parse one escape-set flag; `Ok(false)` when `argument` is not one.
    pub fn parse_flag(
        &mut self,
        argument: &str,
        next: impl FnOnce() -> Result<String, String>,
    ) -> Result<bool, String> {
        match argument {
            ESCAPE_TEST_FLAG => {
                let value = next()?;
                if !super::valid_test_name(&value) {
                    return Err(format!("--escape-test expects a test name: {value}"));
                }
                if !self.tests.contains(&value) {
                    if self.tests.len() >= MAX_TESTS {
                        return Err(format!("--escape-test accepts at most {MAX_TESTS} names"));
                    }
                    self.tests.push(value);
                }
                Ok(true)
            }
            ESCAPE_SET_UNAVAILABLE_FLAG => {
                self.unavailable = Some(next()?);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tests.is_empty() && self.unavailable.is_none()
    }

    /// The `resolve-fix-claims` arguments that resolve the names at `candidate`.
    pub fn probe_args(&self, worktree: &str, candidate: &str) -> Vec<String> {
        let mut args: Vec<String> = [
            "resolve-fix-claims",
            "--repo",
            worktree,
            "--source",
            candidate,
            "--candidate",
            candidate,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        for name in &self.tests {
            args.extend(["--claim".to_owned(), name.clone()]);
        }
        args
    }
}

/// What the gate does with the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// No set was handed over (a manual landing, or no member).
    Empty,
    /// Run these exact filters; `unresolved` names no test at the candidate
    /// (renamed or deleted since QA failed it) and is only reported.
    Filters {
        filters: Vec<String>,
        unresolved: Vec<String>,
    },
    /// Widen the gate instead (fail closed).
    Widen(String),
}

#[derive(serde::Deserialize)]
struct Receipt {
    candidate: String,
    filters: Vec<String>,
    unresolved: Vec<String>,
}

impl Resolution {
    /// Decide from the request and the probe's exit code and stdout (`None`
    /// when the verified tool did not run).
    pub fn decide(request: &Request, candidate: &str, probe: Option<(Option<i32>, &[u8])>) -> Self {
        if let Some(reason) = &request.unavailable {
            return Self::Widen(format!("the queue could not read the set: {reason}"));
        }
        if request.tests.is_empty() {
            return Self::Empty;
        }
        let Some((code, stdout)) = probe else {
            return Self::Widen("no verified Rust tool resolved the names".into());
        };
        let receipt = match serde_json::from_slice::<Receipt>(stdout) {
            Ok(receipt) if code == Some(0) && receipt.candidate == candidate => receipt,
            Ok(_) => {
                return Self::Widen(format!(
                    "claim inventory exited {code:?} or answered for another candidate"
                ));
            }
            Err(error) => {
                return Self::Widen(format!(
                    "claim inventory exited {code:?} without a receipt: {error}"
                ));
            }
        };
        if receipt
            .filters
            .iter()
            .any(|filter| !super::valid_test_filter(filter))
        {
            return Self::Widen("claim inventory printed an invalid filter".into());
        }
        Self::Filters {
            filters: receipt.filters,
            unresolved: receipt.unresolved,
        }
    }

    /// The filters to add (none unless resolved).
    pub fn filters(&self) -> &[String] {
        match self {
            Self::Filters { filters, .. } => filters,
            _ => &[],
        }
    }

    pub fn widens(&self) -> bool {
        matches!(self, Self::Widen(_))
    }

    /// The one gate-log and receipt line, `None` when there was no set.
    pub fn line(&self, requested: usize) -> Option<String> {
        match self {
            Self::Empty => None,
            Self::Filters {
                filters,
                unresolved,
            } => Some(format!(
                "{LINE_PREFIX}_json={}",
                serde_json::json!({
                    "requested": requested,
                    "filters": filters,
                    "unresolved": unresolved,
                })
            )),
            Self::Widen(reason) => Some(format!(
                "{LINE_PREFIX}=widen reason={}",
                reason.replace(['\n', '\r'], " ")
            )),
        }
    }
}

/// #6739 item 1: hand the gate's resolved escape filters to `add` one at a
/// time, so a filter the gate cannot add skips only itself and the filters
/// after it still run. Returns each refused filter with its reason; `add`
/// must leave the gate unchanged when it refuses a filter.
pub fn add_each<E>(
    filters: &[String],
    mut add: impl FnMut(&String) -> Result<(), E>,
) -> Vec<(String, E)> {
    let refused = filters.iter().map(|filter| (filter, add(filter)));
    let refused = refused.filter_map(|(filter, added)| Some((filter.clone(), added.err()?)));
    refused.collect()
}

/// The gate-log and receipt line naming each skipped escape filter and why
/// (#6739 item 1), so the receipt never lists it as run without saying so;
/// `None` when nothing was skipped.
pub fn skipped_line(skipped: &[(String, String)]) -> Option<String> {
    let skipped: Vec<serde_json::Value> = skipped
        .iter()
        .map(|(filter, reason)| serde_json::json!({ "filter": filter, "reason": reason }))
        .collect();
    (!skipped.is_empty()).then(|| {
        format!(
            "{LINE_PREFIX}_skipped_json={}",
            serde_json::json!({ "skipped": skipped })
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #6739 item 1: a refused filter skips only itself, and the receipt line
    /// names it with its reason.
    #[test]
    fn a_refused_escape_filter_skips_only_itself_and_is_named_6739() {
        let filters = ["a=test(=x)", "outside=test(=y)", "a=test(=z)"].map(str::to_owned);
        let mut added = Vec::new();
        let skipped = add_each(&filters, |filter| {
            if filter.starts_with("outside=") {
                return Err(format!("invalid claim filter: {filter}"));
            }
            added.push(filter.clone());
            Ok(())
        });
        assert_eq!(added, ["a=test(=x)", "a=test(=z)"]);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, "outside=test(=y)");
        assert_eq!(skipped_line(&[]), None);
        let line = skipped_line(&skipped).unwrap();
        let json = line.strip_prefix("qa_escape_set_skipped_json=").unwrap();
        let json: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(json["skipped"][0]["filter"], "outside=test(=y)");
        assert_eq!(
            json["skipped"][0]["reason"],
            "invalid claim filter: outside=test(=y)"
        );
    }

    fn request(names: &[&str]) -> Request {
        let mut request = Request::default();
        for name in names {
            let name = (*name).to_owned();
            assert!(request.parse_flag("--escape-test", || Ok(name)).unwrap());
        }
        request
    }

    /// A QA-red test is resolved at the candidate and runs by exact name
    /// whatever the diff; a name that no longer exists is only reported.
    #[test]
    fn escape_tests_resolve_to_exact_filters_at_the_candidate_6645() {
        let request = request(&[
            "test_file_viewer_wrapped_cursor_scrolls_viewport",
            "gone::t",
        ]);
        let candidate = "c".repeat(40);
        let stdout = format!(
            r#"{{"source":"{candidate}","candidate":"{candidate}","filters":["rsi=test:tui_integration:test(=test_file_viewer_wrapped_cursor_scrolls_viewport)"],"unresolved":["gone::t"]}}"#
        );
        let resolved = Resolution::decide(&request, &candidate, Some((Some(0), stdout.as_bytes())));
        assert_eq!(
            resolved.filters(),
            ["rsi=test:tui_integration:test(=test_file_viewer_wrapped_cursor_scrolls_viewport)"]
        );
        assert!(!resolved.widens());
        let line = resolved.line(2).unwrap();
        assert!(line.starts_with("qa_escape_set_json="), "{line}");
        assert!(line.contains("\"unresolved\":[\"gone::t\"]"), "{line}");
        let args = request.probe_args("/w", &candidate);
        assert_eq!(&args[..2], ["resolve-fix-claims", "--repo"]);
        assert!(args.ends_with(&["--claim".into(), "gone::t".into()]));
    }

    /// A broken record source, a missing tool, a failed or foreign probe all
    /// widen the gate; nothing handed over changes nothing.
    #[test]
    fn an_unreadable_or_unresolvable_set_widens_the_gate_6645() {
        let candidate = "c".repeat(40);
        let mut broken = Request::default();
        assert!(
            broken
                .parse_flag("--escape-set-unavailable", || Ok("store error".into()))
                .unwrap()
        );
        assert!(!broken.is_empty());
        assert!(Resolution::decide(&broken, &candidate, None).widens());
        let named = request(&["a::red"]);
        assert!(Resolution::decide(&named, &candidate, None).widens());
        let failed = br#"{"inventory_error":"missing mounted source"}"#;
        assert!(Resolution::decide(&named, &candidate, Some((Some(2), failed))).widens());
        let foreign = format!(
            r#"{{"source":"x","candidate":"{}","filters":[],"unresolved":[]}}"#,
            "d".repeat(40)
        );
        assert!(
            Resolution::decide(&named, &candidate, Some((Some(0), foreign.as_bytes()))).widens()
        );
        let none = Request::default();
        assert!(none.is_empty());
        assert_eq!(
            Resolution::decide(&none, &candidate, None),
            Resolution::Empty
        );
        assert_eq!(Resolution::Empty.line(0), None);
        assert!(
            named
                .clone()
                .parse_flag("--other", || unreachable!())
                .is_ok_and(|hit| !hit)
        );
        assert!(
            Request::default()
                .parse_flag("--escape-test", || Ok("bad name".into()))
                .is_err()
        );
    }
}
