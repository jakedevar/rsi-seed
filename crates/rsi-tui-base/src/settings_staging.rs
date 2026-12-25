//! Pure value and stepping model for staged Settings edits.
//!
//! Numeric choices clamp, enum choices wrap, and switches distinguish activation
//! from explicit on/off steps. Live settings adapters remain in `rsi`.

use crate::types::{CardField, NavigatorOptionalColumn};

/// What a key does to the selected row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Enter / Space: the row's forward meaning (flip a switch, next choice).
    Activate,
    /// `+`: switch on / next choice.
    Next,
    /// `-`: switch off / previous choice.
    Previous,
}

/// What stepping does at the first and last option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepEdge {
    /// Stay at the end: numeric ranges.
    Clamp,
    /// Continue at the other end: enum choices.
    Wrap,
}

/// Move `index` one place through `len` options. An index outside the options
/// (an unknown value) enters at the first option going forward and the last
/// one going back.
#[must_use]
pub fn step_index(index: usize, len: usize, forward: bool, edge: StepEdge) -> usize {
    if len == 0 {
        return 0;
    }
    if index >= len {
        return if forward { 0 } else { len - 1 };
    }
    match (forward, edge) {
        (true, StepEdge::Wrap) => (index + 1) % len,
        (true, StepEdge::Clamp) => (index + 1).min(len - 1),
        (false, StepEdge::Wrap) => (index + len - 1) % len,
        (false, StepEdge::Clamp) => index.saturating_sub(1),
    }
}

/// The edge behavior of a Cycle row's options: numeric option lists (a leading
/// "Default" is allowed) clamp, everything else wraps.
#[must_use]
pub fn edge_for_options(options: &[String]) -> StepEdge {
    let mut numeric = 0usize;
    for option in options {
        if option == "Default" {
            continue;
        }
        if option.parse::<f64>().is_err() {
            return StepEdge::Wrap;
        }
        numeric += 1;
    }
    if numeric > 0 {
        StepEdge::Clamp
    } else {
        StepEdge::Wrap
    }
}

/// A staged value: a switch position or an option index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedValue {
    Bool(bool),
    Choice(usize),
}

/// A row's value with the shape it steps through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowValue {
    Bool(bool),
    Choice {
        index: usize,
        len: usize,
        edge: StepEdge,
    },
}

impl RowValue {
    #[must_use]
    pub const fn staged(self) -> StagedValue {
        match self {
            Self::Bool(value) => StagedValue::Bool(value),
            Self::Choice { index, .. } => StagedValue::Choice(index),
        }
    }

    /// This row shape holding `staged` (a mismatched kind keeps the row as is).
    #[must_use]
    pub const fn with_staged(self, staged: StagedValue) -> Self {
        match (self, staged) {
            (Self::Bool(_), StagedValue::Bool(value)) => Self::Bool(value),
            (Self::Choice { len, edge, .. }, StagedValue::Choice(index)) => {
                Self::Choice { index, len, edge }
            }
            (value, _) => value,
        }
    }

    /// The one stepping function. A switch flips on Activate, turns on with
    /// Next and off with Previous. A choice moves one option, clamping or
    /// wrapping by its edge.
    #[must_use]
    pub fn stepped(self, step: Step) -> Self {
        match self {
            Self::Bool(value) => Self::Bool(match step {
                Step::Activate => !value,
                Step::Next => true,
                Step::Previous => false,
            }),
            Self::Choice { index, len, edge } => Self::Choice {
                index: step_index(index, len, step != Step::Previous, edge),
                len,
                edge,
            },
        }
    }

    /// True when `step` cannot move a clamped choice any further.
    #[must_use]
    pub fn is_clamped_at(self, step: Step) -> bool {
        matches!(
            self,
            Self::Choice {
                edge: StepEdge::Clamp,
                ..
            }
        ) && self.stepped(step) == self
    }
}

/// A local TUI preference row that stages like a daemon row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalPref {
    TextAreaBackfill,
    FormulationAnim,
    FormulationSpeed,
    ActivityIndicator,
    DetailAlignment,
    SubmitOnEnter,
    AutoOpenQuestion,
    PromptCompiler,
    ShowSystemEvents,
    ShowThinkingEvents,
    HideToolResults,
    NavigatorPreset,
    NavigatorColumn(NavigatorOptionalColumn),
    CardField(CardField),
}

impl LocalPref {
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::TextAreaBackfill => "Text area background".to_string(),
            Self::FormulationAnim => "Formulation animation".to_string(),
            Self::FormulationSpeed => "Formulation speed".to_string(),
            Self::ActivityIndicator => "Activity indicator".to_string(),
            Self::DetailAlignment => "Detail column".to_string(),
            Self::SubmitOnEnter => "Submit on Enter".to_string(),
            Self::AutoOpenQuestion => "Auto-open question panel".to_string(),
            Self::PromptCompiler => "Prompt compiler".to_string(),
            Self::ShowSystemEvents => "Show system events".to_string(),
            Self::ShowThinkingEvents => "Show thinking events".to_string(),
            Self::HideToolResults => "Hide tool results".to_string(),
            Self::NavigatorPreset => "Navigator preset".to_string(),
            Self::NavigatorColumn(column) => column.label().to_string(),
            Self::CardField(field) => field.label().to_string(),
        }
    }
}

/// Every staged edit of the Settings panel. Lives in `SettingsState`, so
/// leaving the panel drops it.
#[derive(Debug, Clone, Default)]
pub struct PendingSettings {
    daemon: Vec<(String, StagedValue)>,
    local: Vec<(LocalPref, StagedValue)>,
}

impl PendingSettings {
    pub fn clear(&mut self) {
        self.daemon.clear();
        self.local.clear();
    }

    /// True when nothing is staged (it may still hold values that equal the
    /// live ones; the application adapter counts only real differences).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.daemon.is_empty() && self.local.is_empty()
    }

    #[must_use]
    pub fn daemon_staged(&self, field: &str) -> Option<StagedValue> {
        self.daemon
            .iter()
            .find(|(staged_field, _)| staged_field == field)
            .map(|(_, value)| *value)
    }

    #[must_use]
    pub fn local_staged(&self, pref: LocalPref) -> Option<StagedValue> {
        self.local
            .iter()
            .find(|(staged, _)| *staged == pref)
            .map(|(_, value)| *value)
    }

    /// Stage `value` for a daemon row whose live value is `live`; a value equal
    /// to the live one unstages the row.
    pub fn stage_daemon(&mut self, field: &str, live: StagedValue, value: StagedValue) {
        self.daemon
            .retain(|(staged_field, _)| staged_field != field);
        if value != live {
            self.daemon.push((field.to_string(), value));
        }
    }

    /// Staged local edits in apply order: the navigator preset first, since it
    /// resets the column overrides the other edits build on.
    pub fn ordered_local(&self) -> Vec<(LocalPref, StagedValue)> {
        let mut ordered = self.local.clone();
        ordered.sort_by_key(|(pref, _)| usize::from(*pref != LocalPref::NavigatorPreset));
        ordered
    }

    /// Forget one daemon row once the daemon accepted it.
    pub fn settle_daemon(&mut self, field: &str) {
        self.daemon
            .retain(|(staged_field, _)| staged_field != field);
    }
    /// Store a local edit relative to a caller-provided live baseline. Choosing
    /// a preset drops staged column overrides before recording the preset.
    pub fn stage_local_value(&mut self, pref: LocalPref, live: StagedValue, value: StagedValue) {
        if pref == LocalPref::NavigatorPreset {
            self.local
                .retain(|(staged, _)| !matches!(staged, LocalPref::NavigatorColumn(_)));
        }
        self.local.retain(|(staged, _)| *staged != pref);
        if value != live {
            self.local.push((pref, value));
        }
    }

    /// Read staged daemon values without exposing mutable storage.
    #[must_use]
    pub fn daemon_edits(&self) -> &[(String, StagedValue)] {
        &self.daemon
    }

    /// Read staged local values without exposing mutable storage.
    #[must_use]
    pub fn local_edits(&self) -> &[(LocalPref, StagedValue)] {
        &self.local
    }

    /// Retain rows selected by the live-value adapter after a refresh.
    pub fn retain_daemon_staged(&mut self, mut keep: impl FnMut(&str, StagedValue) -> bool) {
        self.daemon.retain(|(field, value)| keep(field, *value));
    }

    /// Forget local edits after the application has collected its changes.
    pub fn clear_local(&mut self) {
        self.local.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_replaces_unstages_and_settles_individual_daemon_rows() {
        let mut pending = PendingSettings::default();
        let live = StagedValue::Choice(0);
        pending.stage_daemon("mode", live, StagedValue::Choice(1));
        pending.stage_daemon("mode", live, StagedValue::Choice(2));
        pending.stage_daemon("retry", live, StagedValue::Choice(1));
        assert_eq!(pending.daemon_edits().len(), 2);
        assert_eq!(pending.daemon_staged("mode"), Some(StagedValue::Choice(2)));
        let mut cloned = pending.clone();
        cloned.stage_daemon("mode", live, live);
        assert_eq!(cloned.daemon_staged("mode"), None);
        assert_eq!(pending.daemon_staged("mode"), Some(StagedValue::Choice(2)));
        pending.settle_daemon("mode");
        assert_eq!(
            pending.daemon_edits(),
            &[("retry".into(), StagedValue::Choice(1))]
        );
        cloned.retain_daemon_staged(|field, value| field == "mode" && value != live);
        assert!(cloned.is_empty());
        pending.clear();
        assert!(pending.is_empty());
    }

    #[test]
    fn preset_storage_drops_columns_and_orders_new_overrides_after_preset() {
        let mut pending = PendingSettings::default();
        let off = StagedValue::Bool(false);
        let on = StagedValue::Bool(true);
        let column = LocalPref::NavigatorColumn(NavigatorOptionalColumn::Cost);
        pending.stage_local_value(column, off, on);
        pending.stage_local_value(LocalPref::SubmitOnEnter, off, on);
        pending.stage_local_value(
            LocalPref::NavigatorPreset,
            StagedValue::Choice(0),
            StagedValue::Choice(1),
        );
        assert_eq!(pending.local_staged(column), None);
        pending.stage_local_value(column, off, on);
        assert_eq!(
            pending.ordered_local(),
            [
                (LocalPref::NavigatorPreset, StagedValue::Choice(1)),
                (LocalPref::SubmitOnEnter, on),
                (column, on),
            ]
        );
        pending.stage_local_value(LocalPref::SubmitOnEnter, off, off);
        assert_eq!(pending.local_staged(LocalPref::SubmitOnEnter), None);
        // Reselecting the live preset still drops advanced column edits.
        pending.stage_local_value(
            LocalPref::NavigatorPreset,
            StagedValue::Choice(0),
            StagedValue::Choice(0),
        );
        assert!(pending.local_edits().is_empty());
        pending.stage_local_value(column, off, on);
        pending.stage_daemon("mode", off, on);
        pending.clear_local();
        assert_eq!(pending.daemon_staged("mode"), Some(on));
        assert!(pending.local_edits().is_empty());
    }

    #[test]
    fn choice_edges_clamp_numeric_rows_and_wrap_enum_rows() {
        for edge in [StepEdge::Clamp, StepEdge::Wrap] {
            let first = RowValue::Choice {
                index: 0,
                len: 3,
                edge,
            };
            let last = first.with_staged(StagedValue::Choice(2));
            let (back, forward) = match edge {
                StepEdge::Clamp => (first, last),
                StepEdge::Wrap => (last, first),
            };
            assert_eq!(first.stepped(Step::Previous), back);
            for step in [Step::Activate, Step::Next] {
                assert_eq!(last.stepped(step), forward);
                assert_eq!(last.is_clamped_at(step), edge == StepEdge::Clamp);
                assert!(!first.is_clamped_at(step));
            }
            assert_eq!(first.is_clamped_at(Step::Previous), edge == StepEdge::Clamp);
            assert!(!last.is_clamped_at(Step::Previous));
        }
    }

    #[test]
    fn empty_and_unknown_choices_enter_the_matching_end_for_both_edges() {
        for edge in [StepEdge::Clamp, StepEdge::Wrap] {
            for index in [0, 3, usize::MAX] {
                assert_eq!(step_index(index, 0, true, edge), 0);
                assert_eq!(step_index(index, 0, false, edge), 0);
            }
            for index in [3, usize::MAX] {
                let row = RowValue::Choice {
                    index,
                    len: 3,
                    edge,
                };
                assert_eq!(row.stepped(Step::Previous).staged(), StagedValue::Choice(2));
                for step in [Step::Activate, Step::Next] {
                    assert_eq!(row.stepped(step).staged(), StagedValue::Choice(0));
                    assert!(!row.is_clamped_at(step));
                }
                assert!(!row.is_clamped_at(Step::Previous));
            }
            let empty = RowValue::Choice {
                index: 0,
                len: 0,
                edge,
            };
            let single = RowValue::Choice {
                index: 0,
                len: 1,
                edge,
            };
            for row in [empty, single] {
                for step in [Step::Activate, Step::Next, Step::Previous] {
                    assert_eq!(row.stepped(step), row);
                    assert_eq!(row.is_clamped_at(step), edge == StepEdge::Clamp);
                }
            }
        }
    }

    #[test]
    fn numeric_option_shapes_keep_their_existing_classification() {
        for (options, expected) in [
            (vec![], StepEdge::Wrap),
            (vec!["Default"], StepEdge::Wrap),
            (vec!["Default", "Default"], StepEdge::Wrap),
            (vec!["1", "Default", "-2.5", "1e3"], StepEdge::Clamp),
            (vec!["NaN", "inf", "-inf"], StepEdge::Clamp),
            (vec!["default", "1"], StepEdge::Wrap),
            (vec!["Default", ""], StepEdge::Wrap),
            (vec!["1", " 2"], StepEdge::Wrap),
            (vec!["normal", "pause-background"], StepEdge::Wrap),
        ] {
            let strings: Vec<_> = options.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(edge_for_options(&strings), expected, "{options:?}");
        }
    }

    #[test]
    fn staged_kind_mismatches_preserve_the_row_and_clamped_reporting() {
        for row in [
            RowValue::Bool(false),
            RowValue::Bool(true),
            RowValue::Choice {
                index: 0,
                len: 3,
                edge: StepEdge::Clamp,
            },
            RowValue::Choice {
                index: 2,
                len: 3,
                edge: StepEdge::Clamp,
            },
            RowValue::Choice {
                index: 0,
                len: 3,
                edge: StepEdge::Wrap,
            },
        ] {
            let mismatch = match row {
                RowValue::Bool(_) => StagedValue::Choice(usize::MAX),
                RowValue::Choice { .. } => StagedValue::Bool(true),
            };
            let viewed = row.with_staged(mismatch);
            assert_eq!(viewed, row);
            assert_eq!(row.with_staged(row.staged()), row);
            for step in [Step::Activate, Step::Next, Step::Previous] {
                assert_eq!(viewed.is_clamped_at(step), row.is_clamped_at(step));
            }
        }
    }

    #[test]
    fn a_default_sentinel_does_not_make_a_numeric_row_wrap() {
        let mut options = vec!["Default".to_string()];
        options.extend((1..=99).map(|pct| pct.to_string()));
        assert_eq!(edge_for_options(&options), StepEdge::Clamp);
        let value = RowValue::Choice {
            index: 0,
            len: options.len(),
            edge: edge_for_options(&options),
        };
        assert_eq!(value.stepped(Step::Previous), value);
    }

    #[test]
    fn switches_flip_on_activate_and_set_on_next_off_previous() {
        let off = RowValue::Bool(false);
        let on = RowValue::Bool(true);
        assert_eq!(off.stepped(Step::Activate), on);
        assert_eq!(on.stepped(Step::Activate), off);
        assert_eq!(off.stepped(Step::Next), on);
        assert_eq!(on.stepped(Step::Next), on);
        assert_eq!(on.stepped(Step::Previous), off);
        assert_eq!(off.stepped(Step::Previous), off);
    }

    #[test]
    fn step_index_enters_an_unknown_value_at_the_matching_end() {
        assert_eq!(step_index(9, 3, true, StepEdge::Clamp), 0);
        assert_eq!(step_index(9, 3, false, StepEdge::Wrap), 2);
        assert_eq!(step_index(0, 0, true, StepEdge::Wrap), 0);
    }
}
