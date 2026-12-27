//! #8630: Variants, Experiments and Ledger tabs; the operator may decide any variant and pause or stop any experiment.
use chrono::{DateTime, Utc};
use rsi_common::topology_experiment::{
    ArmRoleV1, ExperimentControlActionV1, ExperimentStateV1, ProjectGuardsV1,
    TopologyExperimentLedgerV1, TopologyExperimentV1, TopologyVariantV1, VariantDecisionV1,
    VariantStateV1,
};

pub const LIST_HINTS: &str =
    "Tab experiments · j/k move · a approve · r reject · R revoke · u refresh · q close";
pub const EXPERIMENT_HINTS: &str =
    "Tab ledger · j/k move · p pause/resume · s stop · u refresh · q close";
pub const LEDGER_HINTS: &str = "Tab variants · j/k experiment · u refresh · q close";
pub const CONFIRM_HINTS: &str = "type a note · Enter confirm · Esc cancel";

/// The tabs of the overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExperimentsTab {
    #[default]
    Variants,
    Experiments,
    Ledger,
}

impl ExperimentsTab {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Variants => "Variants",
            Self::Experiments => "Experiments",
            Self::Ledger => "Ledger",
        }
    }

    /// The next tab, wrapping.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Variants => Self::Experiments,
            Self::Experiments => Self::Ledger,
            Self::Ledger => Self::Variants,
        }
    }
}

/// An experiment control awaiting its confirm.
pub struct PendingControl {
    pub experiment: TopologyExperimentV1,
    pub action: ExperimentControlActionV1,
}

/// A decision awaiting its confirm and optional note.
pub struct PendingDecision {
    pub variant: TopologyVariantV1,
    pub decision: VariantDecisionV1,
    pub note: String,
}

#[derive(Default)]
pub struct TopologyExperimentsState {
    pub tab: ExperimentsTab,
    pub variants: Vec<TopologyVariantV1>,
    pub selected: usize,
    pub confirm: Option<PendingDecision>,
    pub experiments: Vec<TopologyExperimentV1>,
    pub guards: Vec<ProjectGuardsV1>,
    pub experiment_selected: usize,
    pub control: Option<PendingControl>,
    /// The selected experiment's ledger, read when the Ledger tab opens.
    pub ledger: Option<TopologyExperimentLedgerV1>,
    pub status: Option<String>,
    pub error: Option<String>,
}

impl TopologyExperimentsState {
    /// Install a fresh read, keeping the selection on the same variant when it
    /// is still listed.
    pub fn install(&mut self, variants: Vec<TopologyVariantV1>) {
        let keep = self.selected_variant().map(|variant| variant.id);
        self.variants = variants;
        self.selected = keep
            .and_then(|id| self.variants.iter().position(|variant| variant.id == id))
            .unwrap_or(self.selected)
            .min(self.variants.len().saturating_sub(1));
        self.error = None;
    }

    #[must_use]
    pub fn selected_variant(&self) -> Option<&TopologyVariantV1> {
        self.variants.get(self.selected)
    }

    /// Whether `decision` is legal for `variant` (the daemon checks it again).
    #[must_use]
    pub const fn decision_applies(state: VariantStateV1, decision: VariantDecisionV1) -> bool {
        matches!(
            (state, decision),
            (
                VariantStateV1::Proposed,
                VariantDecisionV1::Approve | VariantDecisionV1::Reject
            ) | (VariantStateV1::Approved, VariantDecisionV1::Revoke)
        )
    }

    /// Open the confirm for `decision` on the selected variant, or say why not.
    pub fn begin(&mut self, decision: VariantDecisionV1) {
        let Some(variant) = self.selected_variant().cloned() else {
            self.status = Some("No variant selected.".into());
            return;
        };
        if !Self::decision_applies(variant.state, decision) {
            self.status = Some(format!(
                "A {} variant cannot be {}.",
                variant.state.as_str(),
                match decision {
                    VariantDecisionV1::Approve => "approved",
                    VariantDecisionV1::Reject => "rejected",
                    VariantDecisionV1::Revoke => "revoked",
                }
            ));
            return;
        }
        self.status = None;
        self.confirm = Some(PendingDecision {
            variant,
            decision,
            note: String::new(),
        });
    }

    /// Install a fresh experiment read, keeping the selection on the same
    /// experiment when it is still listed.
    pub fn install_experiments(
        &mut self,
        experiments: Vec<TopologyExperimentV1>,
        guards: Vec<ProjectGuardsV1>,
    ) {
        let keep = self.selected_experiment().map(|experiment| experiment.id);
        self.experiments = experiments;
        self.guards = guards;
        self.experiment_selected = keep
            .and_then(|id| self.experiments.iter().position(|e| e.id == id))
            .unwrap_or(self.experiment_selected)
            .min(self.experiments.len().saturating_sub(1));
        self.error = None;
    }

    #[must_use]
    pub fn selected_experiment(&self) -> Option<&TopologyExperimentV1> {
        self.experiments.get(self.experiment_selected)
    }

    /// Open the confirm for pausing (or resuming) or stopping the selected
    /// experiment, or say why not (the daemon checks it again).
    pub fn begin_control(&mut self, stop: bool) {
        let Some(experiment) = self.selected_experiment().cloned() else {
            self.status = Some("No experiment selected.".into());
            return;
        };
        let action = match (stop, experiment.state) {
            (
                true,
                ExperimentStateV1::Draft | ExperimentStateV1::Running | ExperimentStateV1::Paused,
            ) => ExperimentControlActionV1::Stop,
            (false, ExperimentStateV1::Running) => ExperimentControlActionV1::Pause,
            (false, ExperimentStateV1::Paused) => ExperimentControlActionV1::Resume,
            (_, state) => {
                self.status = Some(format!(
                    "A {} experiment cannot be {}.",
                    state.as_str(),
                    if stop { "stopped" } else { "paused" }
                ));
                return;
            }
        };
        self.status = None;
        self.control = Some(PendingControl { experiment, action });
    }
}

/// The verb of a control action.
#[must_use]
pub const fn control_verb(action: ExperimentControlActionV1) -> &'static str {
    match action {
        ExperimentControlActionV1::Pause => "Pause",
        ExperimentControlActionV1::Resume => "Resume",
        ExperimentControlActionV1::Stop => "Stop",
    }
}

/// One line per experiment: name, state, kind, class, and each arm with its
/// weight, state and assigned count.
#[must_use]
pub fn experiment_row_text(experiment: &TopologyExperimentV1) -> String {
    let arms: Vec<String> = experiment
        .arms
        .iter()
        .map(|arm| {
            let status = experiment
                .arm_state
                .get(&arm.arm)
                .map_or("?", |state| state.status.as_str());
            format!(
                "{} {}bp {} n={}",
                arm.arm,
                arm.weight_bp,
                status,
                experiment.assigned.get(&arm.arm).copied().unwrap_or(0)
            )
        })
        .collect();
    format!(
        "{:<24} {:<9} {:<7} {:<9} cap {}bp · {}",
        experiment.name,
        experiment.state.as_str(),
        experiment.kind.as_str(),
        experiment.issue_class.as_str(),
        experiment.max_share_bp,
        arms.join(" · ")
    )
}

/// The detail lines of the selected experiment: its project's guard readings
/// and its last ten decisions with reasons.
#[must_use]
pub fn experiment_detail_lines(
    experiment: &TopologyExperimentV1,
    guards: &[ProjectGuardsV1],
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut lines = Vec::new();
    match guards
        .iter()
        .find(|g| g.project_id == experiment.project_id)
    {
        Some(reading) => {
            let g = &reading.guards;
            lines.push(format!(
                "Guards: QA red {}m (pause at {}m) · median queue wait {}m (pause above {}m)",
                g.qa_red_age_secs / 60,
                g.qa_red_pause_secs / 60,
                g.median_queue_wait_secs / 60,
                g.queue_wait_pause_secs / 60
            ));
        }
        None => lines.push("Guards: no reading".into()),
    }
    if experiment.recent_decisions.is_empty() {
        lines.push("No decisions yet.".into());
    }
    for decision in &experiment.recent_decisions {
        let outcome = if decision.enrolled {
            format!("arm {}", decision.arm.as_deref().unwrap_or("?"))
        } else {
            format!(
                "not enrolled: {}",
                decision.reason.map_or("?", |reason| reason.as_str())
            )
        };
        lines.push(format!(
            "#{} {} · {} ago",
            decision.issue_number,
            outcome,
            age_label(&decision.assigned_at, now)
        ));
    }
    lines
}

fn minutes(secs: Option<i64>) -> String {
    secs.map_or_else(|| "-".to_owned(), |secs| format!("{}m", secs / 60))
}

fn ratio(value: Option<f64>, digits: usize) -> String {
    value.map_or_else(|| "-".to_owned(), |value| format!("{value:.digits$}"))
}

/// The rule verdict of one arm: the A/A envelope, or the A/B promote and
/// stop flags; empty for the control.
fn arm_flags(arm: &rsi_common::topology_experiment::ArmLedgerSummaryV1) -> String {
    if arm.role == ArmRoleV1::Control {
        return "control".into();
    }
    let n = arm
        .envelope
        .map_or_else(|| "below n=20".to_owned(), |e| format!("n={}", e.per_arm));
    let mut flags = Vec::new();
    match arm.inside_envelope {
        Some(true) => flags.push(format!("inside envelope {n}")),
        Some(false) => flags.push(format!("OUTSIDE envelope {n}")),
        None => {}
    }
    if arm.promote_rules_met == Some(true) {
        flags.push("promote rules met".into());
    }
    if arm.stop_rule_met == Some(true) {
        flags.push("STOP rule met".into());
    }
    if flags.is_empty() {
        flags.push(n);
    }
    flags.join(" · ")
}

/// The Ledger tab: the audits, one line per arm with its comparison to the
/// control and its rule flags, what is not evaluated, then one line per
/// enrolled execution.
#[must_use]
pub fn ledger_lines(ledger: &TopologyExperimentLedgerV1) -> Vec<String> {
    let audits = &ledger.audits;
    let mut lines = vec![format!(
        "{} · {} · {} · audits: replay {} · counts {} mismatches of {} records{}",
        ledger.name,
        ledger.kind.as_str(),
        ledger.state.as_str(),
        audits.replay_mismatches,
        audits.counts_mismatches,
        audits.records,
        if audits.replay_mismatches + audits.counts_mismatches == 0 {
            ""
        } else {
            " (the run does not count)"
        }
    )];
    lines.push(format!(
        "{:<14} {:>8} {:>8} {:>6} {:>6} {:>9} {:>5} {:>6} {:>6} {:>6}  rules",
        "arm", "settled", "geo $", "ratio", "clean", "P(>=c-10)", "runs", "node", "queue", "gate"
    ));
    for arm in &ledger.arms {
        lines.push(format!(
            "{:<14} {:>8} {:>8} {:>6} {:>6} {:>9} {:>5} {:>6} {:>6} {:>6}  {}",
            arm.arm,
            format!("{}/{}", arm.settled, arm.enrolled),
            ratio(arm.geo_mean_cost_usd, 2),
            ratio(arm.cost_ratio, 2),
            arm.clean_rate
                .map_or_else(|| "-".to_owned(), |rate| format!("{:.0}%", rate * 100.0)),
            ratio(arm.p_clean_noninferior, 2),
            ratio(arm.scoped_test_runs_per_execution, 1),
            minutes(arm.median_node_active_secs),
            minutes(arm.median_queue_wait_secs),
            minutes(arm.median_gate_wall_secs),
            arm_flags(arm),
        ));
    }
    if !ledger.unevaluated.is_empty() {
        lines.push(format!(
            "Not evaluated yet: {}",
            ledger.unevaluated.join(", ")
        ));
    }
    for row in &ledger.rows {
        let clean = match row.clean_landing {
            Some(true) => "clean",
            Some(false) => "not clean",
            None => "unsettled",
        };
        let mut line = format!(
            "#{} {} {} · node {} · queue {} · gate {} · ${} · questions {} · runs {} · entries {} · {}",
            row.issue_number,
            row.arm,
            row.status,
            minutes(Some(row.node_active_secs)),
            minutes(row.queue_wait_secs),
            minutes(row.gate_wall_secs),
            ratio(row.model_cost_usd, 2),
            row.on_call_questions,
            row.scoped_test_runs,
            row.gate_entries,
            clean
        );
        if !row.refusals.is_empty() {
            line.push_str(&format!(" · refused {}", row.refusals.join(",")));
        }
        lines.push(line);
    }
    lines
}

/// `5m`, `3h`, `2d`: the age of `then` at `now`.
#[must_use]
pub fn age_label(then: &str, now: DateTime<Utc>) -> String {
    let Ok(then) = DateTime::parse_from_rfc3339(then) else {
        return "?".into();
    };
    let secs = (now - then.with_timezone(&Utc)).num_seconds().max(0);
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// One line per variant: name, parent, state, patch summary, short digest,
/// proposer and age.
#[must_use]
pub fn row_text(variant: &TopologyVariantV1, now: DateTime<Utc>) -> String {
    let digest = variant
        .definition_digest
        .strip_prefix("sha256:")
        .unwrap_or(&variant.definition_digest);
    let proposer = variant.proposed_by_session_id.map_or_else(
        || "operator".to_owned(),
        |id| id.to_string()[..8].to_owned(),
    );
    let drift = if variant.parent_current {
        ""
    } else {
        " [parent drifted]"
    };
    format!(
        "{:<28}{} {:<26} {:<9} {} · {} · {} · {}{}",
        variant.name,
        drift,
        variant.parent_starter,
        variant.state.as_str(),
        variant.summary,
        &digest[..digest.len().min(16)],
        proposer,
        age_label(&variant.proposed_at, now),
        decider_label(variant)
    )
}

#[must_use]
pub fn decider_label(variant: &TopologyVariantV1) -> String {
    if variant.decided_at.is_none() {
        return String::new();
    }
    let decider = variant.decided_by_session_id.map_or_else(
        || "operator".to_owned(),
        |id| format!("manager {}", &id.to_string()[..8]),
    );
    format!(" · decided by {decider}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::topology_experiment::VariantPatchV1;
    use uuid::Uuid;

    pub(crate) fn variant(name: &str, state: VariantStateV1) -> TopologyVariantV1 {
        let patch = VariantPatchV1::Params {
            nodes: vec![rsi_common::topology_experiment::VariantNodeLaunchV1 {
                node: "implement".into(),
                provider: None,
                model: None,
                effort: Some("medium".into()),
            }],
        };
        TopologyVariantV1 {
            id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
            name: name.into(),
            definition_digest: format!("sha256:{}", "ab".repeat(32)),
            parent_starter: "issue-pipeline".into(),
            parent_digest: format!("sha256:{}", "cd".repeat(32)),
            parent_current: true,
            summary: patch.summary(),
            patch,
            state,
            proposed_by_session_id: Some(Uuid::new_v4()),
            proposed_at: Utc::now().to_rfc3339(),
            decided_at: None,
            decided_by_session_id: None,
            decision_note: None,
            topology_id: None,
            row_version: 1,
        }
    }

    #[test]
    fn rows_name_the_variant_its_patch_the_digest_prefix_and_the_age() {
        let mut row = variant("xp-medium", VariantStateV1::Proposed);
        let now = DateTime::UNIX_EPOCH;
        row.proposed_at = (now - chrono::Duration::seconds(17)).to_rfc3339();
        let text = row_text(&row, now);
        assert!(text.contains("xp-medium"), "{text}");
        assert!(text.contains("proposed"), "{text}");
        assert!(text.contains("params: implement effort=medium"), "{text}");
        assert!(text.contains("abababababababab"), "{text}");
        assert!(text.ends_with(" · 17s"), "{text}");
    }

    fn drifted_manager_approved() -> TopologyVariantV1 {
        let mut row = variant("xp-effort-medium", VariantStateV1::Approved);
        row.summary = "params: implement effort=medium".into();
        row.parent_current = false;
        row.proposed_at = "2026-12-01T00:00:00Z".into();
        row.decided_at = Some("2026-12-01T12:00:00Z".into());
        row.decided_by_session_id = Some(Uuid::from_u128(0x8630));
        row
    }

    #[test]
    fn the_drift_warning_stays_inside_the_default_146_column_body_8630() {
        let now = DateTime::parse_from_rfc3339("2026-12-02T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut row = drifted_manager_approved();
        let text = row_text(&row, now);
        let visible: String = text.chars().take(146).collect();
        assert!(visible.contains("[parent drifted]"), "{visible}");
        assert!(text.contains("decided by manager"), "{text}");
        row.name = "n".repeat(rsi_common::topology_experiment::VARIANT_NAME_MAX_BYTES);
        row.parent_starter = "p".repeat(40);
        let longest: String = row_text(&row, now).chars().take(146).collect();
        assert!(longest.contains("[parent drifted]"), "{longest}");
    }

    #[test]
    fn a_decided_row_names_the_deciding_manager_or_the_operator() {
        let manager = Uuid::from_u128(0x8630_0000_0000_0000_0000_0000_0000_0001);
        let mut decided = variant("xp-medium", VariantStateV1::Approved);
        decided.decided_at = Some(Utc::now().to_rfc3339());
        decided.decided_by_session_id = Some(manager);
        let text = row_text(&decided, Utc::now());
        assert!(
            text.contains(&format!("decided by manager {}", &manager.to_string()[..8])),
            "{text}"
        );
        decided.decided_by_session_id = None;
        let text = row_text(&decided, Utc::now());
        assert!(text.contains("decided by operator"), "{text}");
    }

    #[test]
    fn decisions_follow_the_transition_table_and_open_one_confirm() {
        let mut state = TopologyExperimentsState::default();
        state.install(vec![variant("xp-a", VariantStateV1::Proposed)]);
        state.begin(VariantDecisionV1::Revoke);
        assert!(state.confirm.is_none());
        assert_eq!(
            state.status.as_deref(),
            Some("A proposed variant cannot be revoked.")
        );
        state.begin(VariantDecisionV1::Approve);
        assert!(matches!(
            state.confirm.as_ref().map(|c| c.decision),
            Some(VariantDecisionV1::Approve)
        ));
    }

    #[test]
    fn install_keeps_the_selected_variant_and_clamps() {
        let keep = variant("xp-keep", VariantStateV1::Proposed);
        let mut state = TopologyExperimentsState::default();
        state.install(vec![
            variant("xp-gone", VariantStateV1::Proposed),
            keep.clone(),
        ]);
        state.selected = 1;
        state.install(vec![keep.clone()]);
        assert_eq!(state.selected, 0);
        assert_eq!(state.selected_variant().map(|v| v.id), Some(keep.id));
        state.install(Vec::new());
        assert!(state.selected_variant().is_none());
    }

    fn experiment(state: ExperimentStateV1) -> TopologyExperimentV1 {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "project_id": Uuid::from_u128(9), "name": "aa ordinary",
            "kind": "aa", "parent_starter": "issue-pipeline", "issue_class": "ordinary",
            "seed": "seed-7217-tui", "policy": "fixed",
            "arms": [
                {"arm": "control", "role": "control", "digest": "sha256:c", "weight_bp": 5000},
                {"arm": "twin", "role": "variant", "digest": "sha256:t", "weight_bp": 5000}
            ],
            "max_share_bp": 3000, "min_per_arm": 20, "max_per_arm": 20,
            "arm_state": {"control": {"status": "live"}, "twin": {"status": "paused", "reason": "variant_revoked"}},
            "state": state.as_str(), "config_digest": "sha256:x", "created_by_kind": "manager",
            "created_at": Utc::now().to_rfc3339(), "row_version": 2,
            "assigned": {"control": 3, "twin": 2},
            "recent_decisions": [{"execution_id": Uuid::new_v4(), "issue_number": 7300,
                "enrolled": false, "reason": "share_cap", "assigned_at": Utc::now().to_rfc3339()}]
        }))
        .unwrap()
    }

    #[test]
    fn experiment_controls_open_only_where_legal_and_rows_show_arms_and_decisions() {
        let mut state = TopologyExperimentsState::default();
        state.install_experiments(
            vec![experiment(ExperimentStateV1::Running)],
            vec![ProjectGuardsV1 {
                project_id: Uuid::from_u128(9),
                guards: rsi_common::topology_experiment::GuardReadingsV1::new(600, 5400),
            }],
        );
        state.begin_control(false);
        assert_eq!(
            state.control.as_ref().map(|c| c.action),
            Some(ExperimentControlActionV1::Pause)
        );
        state.control = None;
        state.experiments[0].state = ExperimentStateV1::Paused;
        state.begin_control(false);
        assert_eq!(
            state.control.as_ref().map(|c| c.action),
            Some(ExperimentControlActionV1::Resume)
        );
        state.control = None;
        state.experiments[0].state = ExperimentStateV1::Concluded;
        state.begin_control(true);
        assert!(state.control.is_none());
        assert_eq!(
            state.status.as_deref(),
            Some("A concluded experiment cannot be stopped.")
        );

        let row = experiment_row_text(&state.experiments[0]);
        assert!(row.contains("control 5000bp live n=3"), "{row}");
        assert!(row.contains("twin 5000bp paused n=2"), "{row}");
        let lines = experiment_detail_lines(&state.experiments[0], &state.guards, Utc::now());
        assert!(lines[0].contains("QA red 10m (pause at 360m)"), "{lines:?}");
        assert!(
            lines[0].contains("median queue wait 90m (pause above 180m)"),
            "{lines:?}"
        );
        assert!(
            lines[1].starts_with("#7300 not enrolled: share_cap"),
            "{lines:?}"
        );
        assert_eq!(ExperimentsTab::Variants.next(), ExperimentsTab::Experiments);
        assert_eq!(ExperimentsTab::Experiments.next(), ExperimentsTab::Ledger);
        assert_eq!(ExperimentsTab::Ledger.next(), ExperimentsTab::Variants);
    }

    /// A ledger as the daemon returns it: an A/A run inside its n=20
    /// envelope with one row per execution.
    fn ledger() -> TopologyExperimentLedgerV1 {
        let arm = |name: &str, role: &str, extra: serde_json::Value| {
            let mut value = serde_json::json!({
                "arm": name, "role": role, "enrolled": 20, "settled": 20, "cost_n": 20,
                "geo_mean_cost_usd": 1.8, "clean_landings": 12, "clean_rate": 0.6,
                "scoped_test_runs_per_execution": 1.5, "median_node_active_secs": 3000,
                "median_queue_wait_secs": 600, "median_gate_wall_secs": 1800
            });
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            value
        };
        serde_json::from_value(serde_json::json!({
            "experiment_id": Uuid::new_v4(), "name": "aa ordinary", "kind": "aa",
            "state": "running", "evaluated_at": Utc::now().to_rfc3339(),
            "arms": [
                arm("control", "control", serde_json::json!({})),
                arm("twin", "variant", serde_json::json!({"cost_ratio": 1.12,
                    "p_clean_noninferior": 0.81,
                    "envelope": {"per_arm": 20, "cost_ratio_low": 0.53, "cost_ratio_high": 1.95,
                                 "scoped_test_runs_delta": 0.75, "clean_points": 15},
                    "inside_envelope": true}))
            ],
            "audits": {"records": 41, "replay_mismatches": 0, "counts_mismatches": 0},
            "rows": [{"execution_id": Uuid::new_v4(), "issue_number": 7169, "arm": "twin",
                "role": "variant", "status": "succeeded", "settled": true,
                "assigned_at": Utc::now().to_rfc3339(), "node_active_secs": 3180,
                "build_wait_secs": 120, "on_call_wait_secs": 300, "on_call_questions": 2,
                "queue_wait_secs": 300, "gate_wall_secs": 1800, "gate_entries": 1,
                "published": true, "model_cost_usd": 1.114, "cost_source": "invocations",
                "scoped_test_runs": 3, "scoped_test_red_runs": 2, "scoped_test_secs": 1800,
                "refusals": ["gate_failed"], "repair_attempted": false, "review_route": false,
                "clean_landing": false}],
            "unevaluated": ["qa_red_attribution", "revert", "automatic_arm_pause"]
        }))
        .unwrap()
    }

    #[test]
    fn ledger_lines_show_audits_arms_rules_and_rows() {
        let lines = ledger_lines(&ledger());
        assert!(
            lines[0].contains("audits: replay 0 · counts 0 mismatches of 41 records"),
            "{lines:?}"
        );
        assert!(lines[1].starts_with("arm"), "{lines:?}");
        assert!(lines[2].starts_with("control"), "{lines:?}");
        assert!(lines[2].ends_with("control"), "{lines:?}");
        assert!(lines[3].contains("20/20"), "{lines:?}");
        assert!(lines[3].contains("1.12"), "{lines:?}");
        assert!(lines[3].contains("60%"), "{lines:?}");
        assert!(lines[3].contains("inside envelope n=20"), "{lines:?}");
        assert!(
            lines[4].starts_with("Not evaluated yet: qa_red_attribution"),
            "{lines:?}"
        );
        assert!(
            lines[5].starts_with("#7169 twin succeeded · node 53m · queue 5m · gate 30m · $1.11 · questions 2 · runs 3 · entries 1 · not clean · refused gate_failed"),
            "{lines:?}"
        );
    }
}
