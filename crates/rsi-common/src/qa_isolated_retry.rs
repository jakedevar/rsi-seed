// #9425: the isolated retry lines the QA recipe prints and the daemon reads.

use serde::{Deserialize, Serialize};

pub const LOG_KEY: &str = "qa_isolated_retry=";
pub const SKIPPED_KEY: &str = "qa_isolated_retry_skipped=";
pub const MAX_RETRIED_TESTS: usize = 5;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedRetry {
    pub test: String,
    pub binary: String,
    pub first: String,
    pub alone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panic: Option<String>,
}

impl IsolatedRetry {
    #[must_use]
    pub fn passed_alone(&self) -> bool {
        self.alone == "PASS"
    }

    #[must_use]
    pub fn log_line(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        format!("{LOG_KEY}{json}")
    }

    #[must_use]
    pub fn names(&self, reported: &str) -> bool {
        let words: Vec<&str> = reported
            .split_whitespace()
            .filter(|word| *word != "TIMEOUT" && *word != "FAIL")
            .collect();
        match words.as_slice() {
            [.., binary, test] => *binary == self.binary && *test == self.test,
            [test] => *test == self.test,
            [] => false,
        }
    }

    #[must_use]
    pub fn outcomes(&self) -> String {
        format!("first run {}, alone {}", self.first, self.alone)
    }
}

#[must_use]
pub fn parse_log(text: &str) -> Vec<IsolatedRetry> {
    let mut found: Vec<IsolatedRetry> = Vec::new();
    for line in text.lines() {
        let Some(json) = line.trim().strip_prefix(LOG_KEY) else {
            continue;
        };
        if let Ok(retry) = serde_json::from_str::<IsolatedRetry>(json)
            && !found
                .iter()
                .any(|seen| seen.binary == retry.binary && seen.test == retry.test)
        {
            found.push(retry);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retry(alone: &str) -> IsolatedRetry {
        IsolatedRetry {
            test: "a::b".into(),
            binary: "rsid::bin/rsid".into(),
            first: "FAIL".into(),
            alone: alone.into(),
            panic: None,
        }
    }

    #[test]
    fn a_retry_line_round_trips_through_the_log_9425() {
        let log = format!("noise\n  {}\n{}\n", retry("PASS").log_line(), SKIPPED_KEY);
        assert_eq!(parse_log(&log), [retry("PASS")]);
        assert!(retry("PASS").passed_alone());
        assert!(!retry("FAIL").passed_alone());
    }

    #[test]
    fn a_reported_name_is_matched_by_binary_and_path_9425() {
        let r = retry("PASS");
        assert!(r.names("rsid::bin/rsid a::b"));
        assert!(r.names("TIMEOUT rsid::bin/rsid a::b"));
        assert!(r.names("a::b"));
        assert!(!r.names("rsid-store a::b"));
        assert!(!r.names("rsid::bin/rsid a::c"));
    }
}
