//! Operator-owned per-project Python shell policy (hub #4702, slice L12 of
//! #4689).
//!
//! The no-Python rule is the operator's preference for RSI's own repository
//! and the operator's own projects; RSI must work on any project in any
//! language. A project's policy is `forbid` (the agent shell hook refuses
//! Python, see [`crate::python_guard`]) or `allow` (the hook lets it through).
//! The daemon resolves the policy at launch and stamps it into the provider
//! environment as [`ENV_PYTHON_POLICY`]; the hook reads only that variable.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Launch environment variable carrying the resolved policy to the shell hook.
pub const ENV_PYTHON_POLICY: &str = "SEED_AGENT_PYTHON_POLICY";

/// Prefix of the per-project `daemon_settings` key (`<prefix><project-id>`).
pub const STORE_KEY_PREFIX: &str = "project.python_policy.v1/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PythonPolicy {
    Forbid,
    Allow,
}

impl PythonPolicy {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forbid => "forbid",
            Self::Allow => "allow",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "forbid" => Some(Self::Forbid),
            "allow" => Some(Self::Allow),
            _ => None,
        }
    }

    /// The policy the hook enforces: a missing or unreadable value forbids, so
    /// a session launched before this setting existed keeps the old ban.
    #[must_use]
    pub fn from_env_value(value: Option<&str>) -> Self {
        value.and_then(Self::parse).unwrap_or(Self::Forbid)
    }

    #[must_use]
    pub fn toggled(self) -> Self {
        match self {
            Self::Forbid => Self::Allow,
            Self::Allow => Self::Forbid,
        }
    }
}

/// The `daemon_settings` key holding `project`'s explicit policy.
#[must_use]
pub fn store_key(project: Uuid) -> String {
    format!("{STORE_KEY_PREFIX}{project}")
}

/// The policy a project without an explicit row gets: the harness project, the
/// home project and a session without a project forbid; every other project
/// allows.
#[must_use]
pub fn default_policy(project: Option<Uuid>, harness_project: Option<Uuid>) -> PythonPolicy {
    let Some(project) = project else {
        return PythonPolicy::Forbid;
    };
    if Some(project) == harness_project || crate::types::Project::is_home_id(project) {
        return PythonPolicy::Forbid;
    }
    PythonPolicy::Allow
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetProjectPythonPolicyRequest {
    pub id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetProjectPythonPolicyRequest {
    pub id: Uuid,
    pub policy: PythonPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPythonPolicy {
    pub id: Uuid,
    pub policy: PythonPolicy,
    /// Whether the operator saved this value (else it is the default).
    pub explicit: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_round_trips_through_its_wire_names() {
        for policy in [PythonPolicy::Forbid, PythonPolicy::Allow] {
            assert_eq!(PythonPolicy::parse(policy.as_str()), Some(policy));
            let json = serde_json::to_string(&policy).unwrap();
            assert_eq!(json, format!("\"{}\"", policy.as_str()));
            assert_eq!(serde_json::from_str::<PythonPolicy>(&json).unwrap(), policy);
        }
        assert_eq!(PythonPolicy::parse("Allow"), None);
    }

    #[test]
    fn an_unset_or_unreadable_env_value_forbids() {
        assert_eq!(PythonPolicy::from_env_value(None), PythonPolicy::Forbid);
        assert_eq!(PythonPolicy::from_env_value(Some("")), PythonPolicy::Forbid);
        assert_eq!(
            PythonPolicy::from_env_value(Some("allow ")),
            PythonPolicy::Forbid
        );
        assert_eq!(
            PythonPolicy::from_env_value(Some("allow")),
            PythonPolicy::Allow
        );
    }

    #[test]
    fn the_harness_home_and_unscoped_sessions_default_to_forbid_and_others_to_allow() {
        let harness = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert_eq!(
            default_policy(Some(harness), Some(harness)),
            PythonPolicy::Forbid
        );
        assert_eq!(
            default_policy(Some(crate::types::Project::HOME_ID), Some(harness)),
            PythonPolicy::Forbid
        );
        assert_eq!(default_policy(None, Some(harness)), PythonPolicy::Forbid);
        assert_eq!(
            default_policy(Some(other), Some(harness)),
            PythonPolicy::Allow
        );
        // An unresolved harness project never turns the ban off by itself for
        // an unscoped session.
        assert_eq!(default_policy(None, None), PythonPolicy::Forbid);
    }
}
