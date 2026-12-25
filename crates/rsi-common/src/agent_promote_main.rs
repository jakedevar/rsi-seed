use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const PROMOTE_MANAGER_REQUIRED: &str = "promote_main_manager_required";
pub const PROMOTE_CAPABILITY_REQUIRED: &str = "promote_main_capability_required";
pub const PROMOTE_EXECUTE_REQUIRED: &str = "promote_main_execute_required";
pub const PROMOTE_NO_PROJECT: &str = "promote_main_no_project";
pub const PROMOTE_SHA_NOT_ON_ROLLING: &str = "promote_main_sha_not_on_rolling";
pub const PROMOTE_NOTHING_TO_PROMOTE: &str = "promote_main_nothing_to_promote";
pub const PROMOTE_MAIN_ABSENT: &str = "promote_main_main_absent";
pub const PROMOTE_NOT_FAST_FORWARD: &str = "promote_main_not_fast_forward";
pub const PROMOTE_NOT_QA_GREEN: &str = "promote_main_not_qa_green";
pub const PROMOTE_SOAK_INVALID: &str = "promote_main_soak_invalid";
pub const PROMOTE_SOAK_NOT_MET: &str = "promote_main_soak_not_met";
pub const PROMOTE_NO_ORIGIN: &str = "promote_main_no_origin";
pub const PROMOTE_GRANT_SPENT: &str = "promote_main_grant_spent";
pub const PROMOTE_PUSH_FAILED: &str = "promote_main_push_failed";
pub const PROMOTE_NOT_CONFIRMED: &str = "promote_main_not_confirmed";
pub const PROMOTE_UNAVAILABLE: &str = "promote_main_unavailable";
pub const PROMOTE_NO_REPOSITORY: &str = "promote_main_no_repository";

pub const PROMOTE_MIN_SOAK_HOURS: u32 = 12;
pub const PROMOTE_MAX_SOAK_HOURS: u32 = 168;
pub const PROMOTE_MAX_HOSTS: usize = 8;
pub const PROMOTE_REASON_MAX_BYTES: usize = 4096;
pub const PROMOTE_HOST_MAX_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPromoteMainRequestV1 {
    pub sha: String,
    pub reason: String,
    pub idempotency_key: Uuid,
    pub soak_hours: u32,
    pub hosts: Vec<String>,
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && sha.bytes().any(|byte| byte != b'0')
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= PROMOTE_HOST_MAX_BYTES
        && host.trim() == host
        && !host.chars().any(char::is_control)
}

impl AgentPromoteMainRequestV1 {
    /// # Errors
    /// A refusal code naming the first field that fails.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !valid_sha(&self.sha) {
            return Err(PROMOTE_SHA_NOT_ON_ROLLING);
        }
        if self.reason.trim().is_empty()
            || self.reason.trim() != self.reason
            || self.reason.len() > PROMOTE_REASON_MAX_BYTES
            || self.reason.chars().any(char::is_control)
        {
            return Err("promote_main_reason_invalid");
        }
        if self.idempotency_key.is_nil() {
            return Err("promote_main_idempotency_key_invalid");
        }
        if !(PROMOTE_MIN_SOAK_HOURS..=PROMOTE_MAX_SOAK_HOURS).contains(&self.soak_hours) {
            return Err(PROMOTE_SOAK_INVALID);
        }
        if self.hosts.is_empty()
            || self.hosts.len() > PROMOTE_MAX_HOSTS
            || !self.hosts.iter().all(|host| valid_host(host))
        {
            return Err("promote_main_hosts_invalid");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPromoteMainReceiptV1 {
    pub previous_main: String,
    pub new_main: String,
    pub grant_id: Uuid,
    pub qa_green_sha: String,
    pub soak_hours: u32,
    pub hosts: Vec<String>,
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

#[must_use]
pub fn operator_notice(receipt: &AgentPromoteMainReceiptV1, reason: &str) -> String {
    format!(
        "main promoted: {} -> {} by the project manager\n\
         Operator: veto by reverting {} on main if it is wrong\n\
         Changed:\n\
         - origin/main moved {} -> {}\n\
         Watch:\n\
         - QA green on {}; the daemon read {} run that build (or a content-identical descendant) for at least {} h\n\
         Detail:\n\
         Reason: {reason}",
        short(&receipt.previous_main),
        short(&receipt.new_main),
        receipt.new_main,
        receipt.previous_main,
        receipt.new_main,
        receipt.qa_green_sha,
        receipt.hosts.join(", "),
        receipt.soak_hours,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_operator_notice_passes_the_report_opening_check() {
        let receipt = AgentPromoteMainReceiptV1 {
            previous_main: "a".repeat(40),
            new_main: "b".repeat(40),
            grant_id: Uuid::new_v4(),
            qa_green_sha: "b".repeat(40),
            soak_hours: 24,
            hosts: vec!["hub".into(), "laptop".into()],
        };
        let body = operator_notice(&receipt, "soaked two days");
        assert_eq!(crate::manager_report::check_report_opening(&body), Ok(()));
        assert!(body.contains(&receipt.new_main));
    }

    fn request() -> AgentPromoteMainRequestV1 {
        AgentPromoteMainRequestV1 {
            sha: "a".repeat(40),
            reason: "QA green for twelve hours on both hosts".into(),
            idempotency_key: Uuid::new_v4(),
            soak_hours: PROMOTE_MIN_SOAK_HOURS,
            hosts: vec!["hub".into(), "laptop".into()],
        }
    }

    #[test]
    fn the_request_refuses_a_bad_sha_a_short_soak_and_no_host() {
        assert!(request().validate().is_ok());
        for sha in [
            String::new(),
            "A".repeat(40),
            "a".repeat(39),
            "0".repeat(40),
            "g".repeat(40),
        ] {
            let mut bad = request();
            bad.sha = sha.clone();
            assert_eq!(bad.validate(), Err(PROMOTE_SHA_NOT_ON_ROLLING), "{sha}");
        }
        for soak_hours in [0, PROMOTE_MIN_SOAK_HOURS - 1] {
            let mut short = request();
            short.soak_hours = soak_hours;
            assert_eq!(short.validate(), Err(PROMOTE_SOAK_INVALID), "{soak_hours}");
        }
        let mut long = request();
        long.soak_hours = PROMOTE_MAX_SOAK_HOURS + 1;
        assert_eq!(long.validate(), Err(PROMOTE_SOAK_INVALID));
        for hosts in [vec![], vec![String::new()], vec![" hub".into()]] {
            let mut bad = request();
            bad.hosts = hosts.clone();
            assert_eq!(
                bad.validate(),
                Err("promote_main_hosts_invalid"),
                "{hosts:?}"
            );
        }
        let mut many = request();
        many.hosts = (0..=PROMOTE_MAX_HOSTS).map(|i| format!("h{i}")).collect();
        assert_eq!(many.validate(), Err("promote_main_hosts_invalid"));
        let mut blank = request();
        blank.reason = "  ".into();
        assert_eq!(blank.validate(), Err("promote_main_reason_invalid"));
        let mut nil = request();
        nil.idempotency_key = Uuid::nil();
        assert_eq!(nil.validate(), Err("promote_main_idempotency_key_invalid"));
    }

    #[test]
    fn no_request_field_names_a_ref_a_remote_or_a_url() {
        for field in ["ref", "remote", "url", "branch", "force", "target_sha"] {
            let refused = serde_json::from_value::<AgentPromoteMainRequestV1>(
                serde_json::json!({"sha": "a".repeat(40), field: "x"}),
            );
            assert!(refused.is_err(), "{field} must not be a request field");
        }
    }
}
