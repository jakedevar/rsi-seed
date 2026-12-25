//! Owned manager launch plan, grant read state and appointment with pure projections.

use std::collections::BTreeSet;

use rsi_common::harness_manager::{ConfigureHarnessManagerRequestV1, HarnessManagerScopeModeV1};
use rsi_common::harness_manager_presets::{
    ManagerPolicyOrigin, ManagerPresetContext, apply_manager_policy_preset,
};
use rsi_common::harness_manager_v2::ManagerPolicyV2;
use uuid::Uuid;

use super::{ManagerGrantContext, ManagerLaunchScope};

/// Operator choice to appoint a new session as its project's manager once
/// the daemon accepts the launch: the appointment scope plus the policy
/// preset granted to it (`ConfigureHarnessManagerWithPolicy`, one atomic
/// step).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagerLaunchPlan {
    /// Project the manager is appointed for (the launch's project).
    pub project_id: uuid::Uuid,
    pub scope: ManagerLaunchScope,
    pub preset: rsi_common::harness_manager_presets::ManagerPolicyPreset,
}

impl ManagerLaunchPlan {
    /// Scope mode of the appointment.
    #[must_use]
    pub fn scope_mode(&self) -> HarnessManagerScopeModeV1 {
        if self.scope == ManagerLaunchScope::Project {
            HarnessManagerScopeModeV1::Project
        } else {
            HarnessManagerScopeModeV1::Selected
        }
    }

    /// The `ConfigureHarnessManager` request appointing `session_id`, in the
    /// shape the `:manager scope` editor builds: project scope omits Epics,
    /// a Group selection sends an explicit empty Epic list.
    #[must_use]
    pub fn scope_request(
        &self,
        session_id: Uuid,
        expected_row_version: i64,
    ) -> ConfigureHarnessManagerRequestV1 {
        let (epic_ids, group_ids) = match self.scope {
            ManagerLaunchScope::Project => (None, Vec::new()),
            ManagerLaunchScope::Group(id) => (Some(Vec::new()), vec![id]),
            ManagerLaunchScope::Epic(id) => (Some(vec![id]), Vec::new()),
        };
        ConfigureHarnessManagerRequestV1 {
            project_id: self.project_id,
            session_id,
            epic_ids,
            group_ids,
            expected_row_version,
        }
    }

    /// The policy granted at launch: the preset applied to a fresh default
    /// policy, exactly as the policy editor applies it to a new draft
    /// (suggested allowances included).
    #[must_use]
    pub fn policy(&self) -> ManagerPolicyV2 {
        preset_over_grant(
            &ManagerPolicyV2::default(),
            self.preset,
            ManagerPolicyOrigin::New,
            self.scope_mode(),
        )
    }

    /// #6927/#6938: the policy a chosen preset grants. Over the project's
    /// saved grant the preset sets authority (mode, capabilities, group
    /// creation) only: every other operator-set field (caps, launch list,
    /// max effort, reviewer tier, pause, provider grants, setting bounds,
    /// succession launch, recovery and retry values) is the saved grant's,
    /// the same rule the grant page applies. A first appointment gets the
    /// preset's defaults.
    #[must_use]
    pub fn policy_over(&self, saved: Option<&ManagerPolicyV2>) -> ManagerPolicyV2 {
        match saved {
            Some(saved) => preset_over_grant(
                saved,
                self.preset,
                ManagerPolicyOrigin::Saved,
                self.scope_mode(),
            ),
            None => self.policy(),
        }
    }
}

/// #6938: the one rule for applying a manager preset to a grant, shared by
/// the launch and appointment dialogs ([`ManagerLaunchPlan::policy_over`])
/// and the grant page (`GrantEditor::apply_preset`) so the two cannot drift.
/// A preset sets authority (mode, capabilities, group creation); a `New`
/// grant also takes the preset's suggested allowances, a `Saved` one keeps
/// every other field of `base`. The launch ceiling (`max_effort`) is never a
/// preset's to change.
#[must_use]
pub fn preset_over_grant(
    base: &ManagerPolicyV2,
    preset: rsi_common::harness_manager_presets::ManagerPolicyPreset,
    origin: ManagerPolicyOrigin,
    scope_mode: HarnessManagerScopeModeV1,
) -> ManagerPolicyV2 {
    let touched = BTreeSet::new();
    let mut policy = apply_manager_policy_preset(
        base,
        preset,
        &ManagerPresetContext {
            origin,
            touched: &touched,
            scope_mode,
        },
    )
    .policy;
    // A preset sets authority, not the launch ceiling.
    policy.max_effort.clone_from(&base.max_effort);
    policy
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum GrantContextState {
    #[default]
    Loading,
    Loaded(ManagerGrantContext),
    Failed {
        reason: String,
    },
}

impl GrantContextState {
    #[must_use]
    pub fn status_message(&self) -> Option<String> {
        match self {
            Self::Loading => Some("Loading saved grant…".into()),
            Self::Loaded(_) => None,
            Self::Failed { reason } => Some(format!(
                "Saved grant unavailable: {reason}. Reopen the grant page to retry."
            )),
        }
    }
}

/// A planned manager appointment ready to run: the scope and preset plus the
/// edited grant, when the operator opened the grant page (#2237).
#[derive(Debug, Clone, PartialEq)]
pub struct ManagerAppointment {
    pub plan: ManagerLaunchPlan,
    /// The policy to grant instead of `plan.policy()`.
    pub grant: Option<rsi_common::harness_manager_v2::ManagerPolicyV2>,
    /// The operator picked `plan.preset` on purpose; without it (and without
    /// an edited `grant`) the appointment re-grants the project's saved grant
    /// when one exists (#3270).
    pub preset_chosen: bool,
    /// #4352: the launched seat's own launch, added to the granted policy's
    /// allowed launches when no entry admits it (the manager appointment
    /// form); `None` sends the policy as is.
    pub seat_launch: Option<rsi_common::harness_manager_v2::ManagerLaunchChoiceV2>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::harness_manager_presets::{ManagerPolicyPreset, classify_manager_policy};
    use rsi_common::harness_manager_v2::{DEFAULT_MAX_CREATED_SESSIONS, ManagerOperatingModeV2};

    fn plan(scope: ManagerLaunchScope, preset: ManagerPolicyPreset) -> ManagerLaunchPlan {
        ManagerLaunchPlan {
            project_id: Uuid::from_u128(1),
            scope,
            preset,
        }
    }

    fn scopes() -> [ManagerLaunchScope; 3] {
        [
            ManagerLaunchScope::Project,
            ManagerLaunchScope::Group(Uuid::from_u128(3)),
            ManagerLaunchScope::Epic(Uuid::from_u128(4)),
        ]
    }

    #[test]
    fn default_grant_context_waits_with_the_exact_loading_message() {
        let state = GrantContextState::default();
        assert_eq!(state, GrantContextState::Loading);
        assert_eq!(
            state.status_message().as_deref(),
            Some("Loading saved grant…")
        );
    }

    #[test]
    fn loaded_grant_context_is_ready_with_or_without_saved_or_ancestor_grants() {
        for saved in [None, Some(ManagerPolicyV2::default())] {
            for ancestor_launches in [
                None,
                Some(vec![]),
                Some(vec![
                    rsi_common::harness_manager_v2::ManagerLaunchChoiceV2 {
                        provider: rsi_common::types::SessionProvider::Codex,
                        model: "fixture-model".into(),
                        effort: Some("high".into()),
                    },
                ]),
            ] {
                let context = ManagerGrantContext {
                    saved: saved.clone(),
                    ancestor_launches,
                };
                let state = GrantContextState::Loaded(context.clone());
                assert_eq!(state.status_message(), None);
                assert_eq!(state.clone(), GrantContextState::Loaded(context));
            }
        }
    }

    #[test]
    fn failed_grant_context_keeps_the_reason_and_exact_retry_message() {
        for reason in ["", "connection refused", "upstream: grant…\ntry again"] {
            let state = GrantContextState::Failed {
                reason: reason.into(),
            };
            assert_eq!(
                state.status_message(),
                Some(format!(
                    "Saved grant unavailable: {reason}. Reopen the grant page to retry."
                ))
            );
            assert_eq!(state.clone(), state);
        }
    }

    #[test]
    fn scope_requests_preserve_project_group_epic_and_concurrency_fields() {
        let session_id = Uuid::from_u128(2);
        for (scope, mode, epics, groups) in [
            (
                ManagerLaunchScope::Project,
                HarnessManagerScopeModeV1::Project,
                None,
                vec![],
            ),
            (
                ManagerLaunchScope::Group(Uuid::from_u128(3)),
                HarnessManagerScopeModeV1::Selected,
                Some(vec![]),
                vec![Uuid::from_u128(3)],
            ),
            (
                ManagerLaunchScope::Epic(Uuid::from_u128(4)),
                HarnessManagerScopeModeV1::Selected,
                Some(vec![Uuid::from_u128(4)]),
                vec![],
            ),
        ] {
            let plan = plan(scope, ManagerPolicyPreset::Execute);
            // Both a new appointment and an update forward their concurrency token.
            for version in [0, 41] {
                let request = plan.scope_request(session_id, version);
                assert_eq!(plan.scope_mode(), mode);
                assert_eq!(request.scope_mode(), mode);
                assert_eq!(request.project_id, plan.project_id);
                assert_eq!(request.session_id, session_id);
                assert_eq!(request.expected_row_version, version);
                assert_eq!(request.epic_ids, epics);
                assert_eq!(request.group_ids, groups);
                assert!(!request.is_revocation());
                assert!(request.validate().is_ok());
            }
        }
    }

    #[test]
    fn observe_starts_from_a_fresh_monitor_policy_with_zero_allowances() {
        for scope in scopes() {
            let plan = plan(scope, ManagerPolicyPreset::Observe);
            let policy = plan.policy();
            assert_eq!(policy.mode, ManagerOperatingModeV2::Monitor);
            assert!(policy.capabilities.is_empty());
            assert_eq!(policy.max_created_containers, 0);
            assert_eq!(policy.max_created_sessions, 0);
            assert_eq!(policy.max_recovery_attempts, 0);
            assert_eq!(policy.allow_create_groups, false);
            assert!(policy.validate().is_ok());
        }
    }

    #[test]
    fn execute_and_full_presets_include_new_origin_suggested_allowances() {
        for scope in scopes() {
            for preset in [
                ManagerPolicyPreset::Execute,
                ManagerPolicyPreset::FullProjectControl,
            ] {
                let plan = plan(scope, preset);
                let policy = plan.policy();
                assert_eq!(policy.mode, ManagerOperatingModeV2::Execute);
                assert_eq!(policy.max_created_containers, 8);
                assert_eq!(policy.max_created_sessions, DEFAULT_MAX_CREATED_SESSIONS);
                assert_eq!(policy.max_recovery_attempts, 3);
                assert_eq!(
                    policy.allow_create_groups,
                    preset == ManagerPolicyPreset::FullProjectControl
                        && scope == ManagerLaunchScope::Project
                );
                assert_eq!(
                    classify_manager_policy(&policy, plan.scope_mode()).preset,
                    preset
                );
                assert!(policy.validate().is_ok());
                // No previous grant/draft state is retained between projections.
                assert_eq!(plan.policy(), policy);
            }
        }
    }

    /// #6927: a chosen preset sets mode and capabilities over the saved
    /// grant's caps; with no saved grant it keeps the preset's defaults.
    #[test]
    fn a_chosen_preset_keeps_the_saved_caps_6927() {
        let saved = ManagerPolicyV2 {
            max_active_sessions: 30,
            max_created_sessions: 500,
            created_sessions_window_hours: 12,
            max_created_containers: 64,
            max_spend_usd: Some(40.0),
            provider_limits: vec![rsi_common::harness_manager_v2::ManagerProviderLimitV2 {
                provider: rsi_common::types::SessionProvider::Claude,
                max_active: 9,
            }],
            ..ManagerPolicyV2::default()
        };
        for scope in scopes() {
            for preset in [
                ManagerPolicyPreset::Observe,
                ManagerPolicyPreset::Execute,
                ManagerPolicyPreset::FullProjectControl,
            ] {
                let plan = plan(scope, preset);
                let policy = plan.policy_over(Some(&saved));
                assert_eq!(policy.mode, plan.policy().mode);
                assert_eq!(policy.capabilities, plan.policy().capabilities);
                assert_eq!(policy.max_active_sessions, 30);
                assert_eq!(policy.max_created_sessions, 500);
                assert_eq!(policy.created_sessions_window_hours, 12);
                assert_eq!(policy.max_created_containers, 64);
                assert_eq!(policy.max_spend_usd, Some(40.0));
                assert_eq!(policy.provider_limits, saved.provider_limits);
                assert!(policy.validate().is_ok());
                assert_eq!(plan.policy_over(None), plan.policy());
            }
        }
    }

    /// #6938: a saved grant with every non-authority field set away from
    /// its default.
    fn rich_saved_grant() -> ManagerPolicyV2 {
        use rsi_common::harness_manager_v2::ManagerLaunchChoiceV2;
        use rsi_common::types::SessionProvider;
        let launch = |model: &str| ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: model.into(),
            effort: None,
        };
        ManagerPolicyV2 {
            mode: ManagerOperatingModeV2::Monitor,
            paused: true,
            paused_epic_ids: vec![Uuid::from_u128(11), Uuid::from_u128(12)],
            group_ids: vec![Uuid::from_u128(21)],
            max_created_containers: 64,
            max_created_sessions: 500,
            created_sessions_window_hours: 12,
            max_active_sessions: 30,
            allowed_launches: vec![
                launch("claude-opus-5-5"),
                launch("claude-sonnet-5"),
                launch("claude-haiku-5"),
            ],
            max_recovery_attempts: 7,
            retry_delay_seconds: 120,
            request_timeout_seconds: 1800,
            max_spend_usd: Some(40.0),
            provider_grants: vec![rsi_common::provider_grant::ManagerProviderGrantV2 {
                provider: SessionProvider::OpenRouter,
                budget_usd: 5.0,
                expires_at: None,
                efforts: vec!["high".into()],
                enable_bench: false,
                granted_at: None,
            }],
            minimum_tier2_reviewer_tier: rsi_common::model_control::ModelTier::Premium,
            daemon_setting_bounds: vec![
                rsi_common::manager_daemon_settings::ManagerDaemonSettingBoundV2 {
                    key: "sandbox_max_source_roots".into(),
                    min: 4096,
                    max: 32768,
                },
            ],
            succession_launch: Some(launch("claude-opus-5-5")),
            max_effort: Some("high".into()),
            ..ManagerPolicyV2::default()
        }
    }

    /// Every preset (over every scope) applied to the rich saved grant.
    fn over_rich_saved() -> Vec<(ManagerLaunchPlan, ManagerPolicyV2, ManagerPolicyV2)> {
        let saved = rich_saved_grant();
        let mut out = Vec::new();
        for scope in scopes() {
            for preset in [
                ManagerPolicyPreset::Observe,
                ManagerPolicyPreset::Execute,
                ManagerPolicyPreset::FullProjectControl,
            ] {
                let plan = plan(scope, preset);
                out.push((plan, plan.policy_over(Some(&saved)), saved.clone()));
            }
        }
        out
    }

    /// #6938: the preset sets authority, and nothing else differs from the
    /// saved grant.
    #[test]
    fn a_chosen_preset_changes_only_authority_over_the_saved_grant_6938() {
        for (plan, policy, saved) in over_rich_saved() {
            assert_eq!(policy.mode, plan.policy().mode);
            assert_eq!(policy.capabilities, plan.policy().capabilities);
            let expected = ManagerPolicyV2 {
                mode: policy.mode,
                capabilities: policy.capabilities.clone(),
                allow_create_groups: policy.allow_create_groups,
                ..saved
            };
            assert_eq!(policy, expected);
            assert!(policy.validate().is_ok());
        }
    }

    #[test]
    fn a_chosen_preset_keeps_the_saved_launch_list_and_succession_launch_6938() {
        for (_, policy, saved) in over_rich_saved() {
            assert_eq!(policy.allowed_launches.len(), 3);
            assert_eq!(policy.allowed_launches, saved.allowed_launches);
            assert_eq!(policy.succession_launch, saved.succession_launch);
        }
    }

    #[test]
    fn a_chosen_preset_keeps_the_saved_effort_ceiling_and_reviewer_tier_6938() {
        for (_, policy, _) in over_rich_saved() {
            assert_eq!(policy.max_effort.as_deref(), Some("high"));
            assert_eq!(
                policy.minimum_tier2_reviewer_tier,
                rsi_common::model_control::ModelTier::Premium
            );
        }
    }

    #[test]
    fn a_chosen_preset_keeps_the_saved_pause_and_groups_6938() {
        for (_, policy, saved) in over_rich_saved() {
            assert!(policy.paused);
            assert_eq!(policy.paused_epic_ids, saved.paused_epic_ids);
            assert_eq!(policy.group_ids, saved.group_ids);
        }
    }

    #[test]
    fn a_chosen_preset_keeps_the_saved_provider_grants_and_setting_bounds_6938() {
        for (_, policy, saved) in over_rich_saved() {
            assert_eq!(policy.provider_grants, saved.provider_grants);
            assert_eq!(policy.daemon_setting_bounds, saved.daemon_setting_bounds);
        }
    }

    #[test]
    fn a_chosen_preset_keeps_the_saved_recovery_retry_and_timeout_6938() {
        for (_, policy, _) in over_rich_saved() {
            assert_eq!(policy.max_recovery_attempts, 7);
            assert_eq!(policy.retry_delay_seconds, 120);
            assert_eq!(policy.request_timeout_seconds, 1800);
        }
    }

    /// #6938: with no saved grant the preset's defaults apply, the launch
    /// ceiling included (none).
    #[test]
    fn without_a_saved_grant_the_preset_defaults_apply_6938() {
        for scope in scopes() {
            for preset in [
                ManagerPolicyPreset::Observe,
                ManagerPolicyPreset::Execute,
                ManagerPolicyPreset::FullProjectControl,
            ] {
                let plan = plan(scope, preset);
                let policy = plan.policy_over(None);
                assert_eq!(policy, plan.policy());
                assert_eq!(policy.max_effort, None);
                assert!(!policy.paused);
                assert_eq!(
                    policy.minimum_tier2_reviewer_tier,
                    rsi_common::model_control::ModelTier::Standard
                );
            }
        }
    }

    /// #6938: stepping presets in any order over the saved grant ends where
    /// one direct pick does, so the result never depends on the order.
    #[test]
    fn preset_over_grant_is_order_independent_over_a_saved_grant_6938() {
        let saved = rich_saved_grant();
        for scope in scopes() {
            for preset in [
                ManagerPolicyPreset::Observe,
                ManagerPolicyPreset::Execute,
                ManagerPolicyPreset::FullProjectControl,
            ] {
                let plan = plan(scope, preset);
                let mut stepped = saved.clone();
                for earlier in [
                    ManagerPolicyPreset::FullProjectControl,
                    ManagerPolicyPreset::Observe,
                    ManagerPolicyPreset::Execute,
                    preset,
                ] {
                    stepped = preset_over_grant(
                        &stepped,
                        earlier,
                        ManagerPolicyOrigin::Saved,
                        plan.scope_mode(),
                    );
                }
                assert_eq!(stepped, plan.policy_over(Some(&saved)));
            }
        }
    }

    #[test]
    fn custom_preset_preserves_the_fresh_default_policy() {
        for scope in scopes() {
            assert_eq!(
                plan(scope, ManagerPolicyPreset::Custom).policy(),
                ManagerPolicyV2::default()
            );
        }
    }
}
