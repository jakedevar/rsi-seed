//! The grant caps the operator edits directly (#4228 slice 4): `CapField`,
//! `GrantCaps` and the first-appointment default policy and launches.
//! `rsi::overlay::global_manager_command` re-exports them and keeps the `:manager global` commands.

use std::collections::BTreeSet;

use rsi_common::harness_manager::HarnessManagerScopeModeV1;
use rsi_common::harness_manager_presets::{
    ManagerPolicyOrigin, ManagerPolicyPreset, ManagerPresetContext, apply_manager_policy_preset,
};
use rsi_common::harness_manager_v2::{ManagerLaunchChoiceV2, ManagerPolicyV2};
use rsi_common::types::SessionProvider;

/// The caps of a grant's per-project policy the operator edits directly
/// (#1401): the same fields the `:manager tree` editor and `:manager global
/// set` change, with the bounds `ManagerPolicyV2::validate` enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapField {
    Active,
    Sessions,
    Containers,
    Spend,
    Groups,
}

impl CapField {
    pub const ALL: [Self; 5] = [
        Self::Active,
        Self::Sessions,
        Self::Containers,
        Self::Spend,
        Self::Groups,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "max active sessions",
            Self::Sessions => "max created sessions",
            Self::Containers => "max created containers",
            Self::Spend => "max spend (USD)",
            Self::Groups => "may create groups",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word.to_ascii_lowercase().as_str() {
            "active" | "max_active_sessions" => Some(Self::Active),
            "sessions" | "created" | "max_created_sessions" => Some(Self::Sessions),
            "containers" | "max_created_containers" => Some(Self::Containers),
            "spend" | "max_spend_usd" => Some(Self::Spend),
            "groups" | "allow_create_groups" => Some(Self::Groups),
            _ => None,
        }
    }
}

/// The editable cap values of one policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GrantCaps {
    pub max_active_sessions: u16,
    pub max_created_sessions: u16,
    pub max_created_containers: u16,
    pub max_spend_usd: Option<f64>,
    pub allow_create_groups: bool,
}

/// One `+`/`-` step of the spend cap, in USD.
pub const SPEND_STEP_USD: f64 = 5.0;

impl GrantCaps {
    pub fn from_policy(policy: &ManagerPolicyV2) -> Self {
        Self {
            max_active_sessions: policy.max_active_sessions,
            max_created_sessions: policy.max_created_sessions,
            max_created_containers: policy.max_created_containers,
            max_spend_usd: policy.max_spend_usd,
            allow_create_groups: policy.allow_create_groups,
        }
    }

    /// Write these caps into `policy`, leaving every other field alone.
    pub fn apply(&self, policy: &mut ManagerPolicyV2) {
        policy.max_active_sessions = self.max_active_sessions;
        policy.max_created_sessions = self.max_created_sessions;
        policy.max_created_containers = self.max_created_containers;
        policy.max_spend_usd = self.max_spend_usd;
        policy.allow_create_groups = self.allow_create_groups;
    }

    pub fn describe(&self, field: CapField) -> String {
        match field {
            CapField::Active => self.max_active_sessions.to_string(),
            CapField::Sessions => self.max_created_sessions.to_string(),
            CapField::Containers => self.max_created_containers.to_string(),
            CapField::Spend => self
                .max_spend_usd
                .map_or_else(|| "none".to_string(), |usd| format!("{usd}")),
            CapField::Groups => if self.allow_create_groups {
                "on"
            } else {
                "off"
            }
            .to_string(),
        }
    }

    /// Step `field` by `delta` within the policy bounds (a boolean flips, and
    /// the spend cap steps by $5 with `none` below the lowest step).
    pub fn adjust(&mut self, field: CapField, delta: i32) {
        let step = |value: u16, low: u16, high: u16| {
            u16::try_from((i32::from(value) + delta).clamp(i32::from(low), i32::from(high)))
                .unwrap_or(low)
        };
        match field {
            CapField::Active => self.max_active_sessions = step(self.max_active_sessions, 1, 100),
            CapField::Sessions => {
                self.max_created_sessions = step(self.max_created_sessions, 0, 1024);
            }
            CapField::Containers => {
                self.max_created_containers = step(self.max_created_containers, 0, 64);
            }
            CapField::Spend => {
                let next = self.max_spend_usd.unwrap_or(0.0) + f64::from(delta) * SPEND_STEP_USD;
                self.max_spend_usd = (next > 0.0).then_some(next);
            }
            CapField::Groups => self.allow_create_groups = delta > 0,
        }
    }

    /// Set `field` from operator text, refusing values the policy would refuse.
    pub fn set_from_text(&mut self, field: CapField, value: &str) -> Result<(), String> {
        let value = value.trim();
        let number = |low: u16, high: u16| {
            value
                .parse::<u16>()
                .ok()
                .filter(|parsed| (low..=high).contains(parsed))
                .ok_or_else(|| format!("{} must be a whole number {low}-{high}.", field.label()))
        };
        match field {
            CapField::Active => self.max_active_sessions = number(1, 100)?,
            CapField::Sessions => self.max_created_sessions = number(0, 1024)?,
            CapField::Containers => self.max_created_containers = number(0, 64)?,
            CapField::Spend => {
                self.max_spend_usd = if matches!(value, "none" | "off" | "unlimited") {
                    None
                } else {
                    let usd = value
                        .trim_start_matches('$')
                        .parse::<f64>()
                        .ok()
                        .filter(|usd| usd.is_finite() && *usd > 0.0)
                        .ok_or("Spend must be a positive USD amount, or none.")?;
                    Some(usd)
                };
            }
            CapField::Groups => {
                self.allow_create_groups = match value.to_ascii_lowercase().as_str() {
                    "on" | "true" | "yes" => true,
                    "off" | "false" | "no" => false,
                    _ => return Err("Groups must be on or off.".into()),
                };
            }
        }
        Ok(())
    }
}

/// The operator's 2026-10-02 model directive: managers on Claude Opus 5.5, and
/// (#1412) the launches an appointed PM hands to its workers: the routing
/// classes of `orchestration_router` (Sonnet for implementation, Codex for
/// cross-family review and lookup). The grant's list is the ceiling every PM
/// below it inherits, so a manager-only list left PMs unable to start a
/// worker on any other model or family.
pub fn default_allowed_launches() -> Vec<ManagerLaunchChoiceV2> {
    let launch = |provider, model: &str, effort: &str| ManagerLaunchChoiceV2 {
        provider,
        model: model.into(),
        effort: Some(effort.into()),
    };
    vec![
        launch(SessionProvider::Claude, "claude-opus-5-5", "high"),
        launch(SessionProvider::Claude, "claude-opus-5-5", "xhigh"),
        launch(SessionProvider::Claude, "claude-sonnet-5-5", "high"),
        launch(SessionProvider::Codex, "gpt-6-astra", "xhigh"),
        launch(SessionProvider::Codex, "gpt-6-astra", "high"),
        launch(SessionProvider::Codex, "gpt-6-astra", "low"),
        launch(SessionProvider::Codex, "gpt-6.1-sol", "high"),
        launch(SessionProvider::Codex, "gpt-6.1-sol", "xhigh"),
        launch(SessionProvider::Codex, "gpt-6-luna", "high"),
        launch(SessionProvider::Codex, "gpt-6-luna", "xhigh"),
    ]
}

/// The Execute preset applied to a new policy, for the PMs the seat appoints.
pub fn default_project_policy() -> ManagerPolicyV2 {
    let touched = BTreeSet::new();
    apply_manager_policy_preset(
        &ManagerPolicyV2::default(),
        ManagerPolicyPreset::Execute,
        &ManagerPresetContext {
            origin: ManagerPolicyOrigin::New,
            touched: &touched,
            scope_mode: HarnessManagerScopeModeV1::Project,
        },
    )
    .policy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_caps_round_trip_through_a_policy() {
        let mut policy = ManagerPolicyV2::default();
        let caps = GrantCaps::from_policy(&policy);
        caps.apply(&mut policy);
        assert_eq!(GrantCaps::from_policy(&policy), caps);
        assert_eq!(CapField::ALL.len(), 5);
    }
}
