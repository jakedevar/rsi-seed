//! Standing-directive overlay state (#4228 slice 4): scopes, rows, the edit form
//! and expiry parsing. `rsi::overlay::standing_directives` re-exports it and
//! keeps the daemon calls and key handlers.
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use ratatui_textarea::TextArea;
use rsi_common::manager_tier_routing::ManagerNodeRefV1;
use rsi_common::standing_directives::*;
use uuid::Uuid;

use crate::types::OverlayState;

pub const LIST_HINTS: &str = "j/k move · Enter read · a add · e edit · x expire · c clear · i audit · R refresh · n notify seat · Esc back";
pub const FORM_HINTS: &str =
    "Tab/Shift-Tab field · arrows edit/choose scope · Enter newline · Ctrl-S save · Esc cancel";
pub const DELIVERY: &str = "Local daemon only. Delivered on next catalog read and successor launch; no automatic push. n queues a seat notice.";

#[derive(Clone)]
pub struct Scope {
    pub node: ManagerNodeRefV1,
    pub label: String,
}

pub struct Form {
    pub revision: Option<Uuid>,
    pub scope: usize,
    pub field: usize,
    pub text: TextArea<'static>,
    pub provenance: TextArea<'static>,
    pub expiry: TextArea<'static>,
    pub key: String,
}

impl Form {
    fn new(scope: usize, directive: Option<&StandingDirectiveV1>) -> Self {
        Self {
            revision: directive.map(|d| d.id),
            scope,
            field: 1,
            text: TextArea::from(
                directive
                    .map_or("", |d| d.text.as_str())
                    .lines()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            ),
            // Operator edits are new operator-authored revisions. Keep the
            // original manager's reserved provenance in its old audit row.
            provenance: TextArea::from(vec![
                directive
                    .and_then(|d| d.provenance.as_deref())
                    .filter(|note| parse_manager_provenance(note).is_none())
                    .unwrap_or("")
                    .to_string(),
            ]),
            expiry: TextArea::from(vec![
                directive
                    .and_then(|d| d.expires_at)
                    .map_or(String::new(), |t| t.to_rfc3339()),
            ]),
            key: Uuid::new_v4().to_string(),
        }
    }

    pub fn input(&mut self) -> Option<&mut TextArea<'static>> {
        match self.field {
            1 => Some(&mut self.text),
            2 => Some(&mut self.provenance),
            3 => Some(&mut self.expiry),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct StandingDirectivesState {
    pub scopes: Vec<Scope>,
    pub directives: Vec<StandingDirectiveV1>,
    pub superseded_by: BTreeMap<Uuid, Uuid>,
    pub selected: usize,
    pub audit: bool,
    pub detail: bool,
    pub confirming: bool,
    pub scroll: u16,
    pub form: Option<Form>,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub last_changed_scope: Option<ManagerNodeRefV1>,
    pub return_to: Option<Box<OverlayState>>,
}

impl StandingDirectivesState {
    pub fn scope_name(&self, scope: &str) -> String {
        self.scopes
            .iter()
            .find(|s| s.node.as_ref_text() == scope)
            .map_or_else(
                || format!("Unavailable scope ({scope})"),
                |s| s.label.clone(),
            )
    }
    pub fn used(&self, scope: &str, now: DateTime<Utc>) -> usize {
        self.directives
            .iter()
            .filter(|d| d.scope == scope && d.is_active_at(now))
            .count()
    }
    pub fn rows(&self, now: DateTime<Utc>) -> Vec<&StandingDirectiveV1> {
        let mut rows: Vec<_> = self
            .directives
            .iter()
            .filter(|d| self.audit || d.is_active_at(now))
            .collect();
        rows.sort_by(|a, b| {
            self.scope_name(&a.scope)
                .cmp(&self.scope_name(&b.scope))
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| b.id.cmp(&a.id))
        });
        rows
    }
    pub fn selected(&self) -> Option<&StandingDirectiveV1> {
        self.rows(Utc::now()).get(self.selected).copied()
    }
    pub fn begin_form(&mut self, edit: bool) {
        let directive = if edit { self.selected().cloned() } else { None };
        if edit
            && !directive
                .as_ref()
                .is_some_and(|d| d.is_active_at(Utc::now()))
        {
            self.error = Some(
                "Only active revisions can be edited; select an active row or add a new directive."
                    .into(),
            );
            return;
        }
        let scope = directive
            .as_ref()
            .and_then(|d| {
                self.scopes
                    .iter()
                    .position(|s| s.node.as_ref_text() == d.scope)
            })
            .unwrap_or(0);
        if self.scopes.is_empty() {
            self.error = Some("No local scopes available. R refresh.".into());
            return;
        }
        self.form = Some(Form::new(scope, directive.as_ref()));
        self.error = None;
    }
}

pub fn state_label(d: &StandingDirectiveV1, now: DateTime<Utc>) -> &'static str {
    if d.cleared_at.is_some() {
        "cleared"
    } else if d.is_active_at(now) {
        "active"
    } else {
        "expired"
    }
}

/// Blank removes an expiry; durations and absolute times share daemon TTL bounds.
pub fn expiry_seconds(text: &str, now: DateTime<Utc>) -> Result<Option<u64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let seconds = if let Ok(at) = DateTime::parse_from_rfc3339(text) {
        u64::try_from((at.with_timezone(&Utc) - now).num_seconds()).ok()
    } else {
        let (number, multiplier) = match text.chars().last() {
            Some('s') => (&text[..text.len() - 1], 1),
            Some('m') => (&text[..text.len() - 1], 60),
            Some('h') => (&text[..text.len() - 1], 3600),
            Some('d') => (&text[..text.len() - 1], 86400),
            _ => (text, 1),
        };
        number
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(multiplier))
    };
    seconds.filter(|s| (1..=STANDING_DIRECTIVE_MAX_TTL_SECS).contains(s)).map(Some)
        .ok_or_else(|| "standing_directive_invalid_request: use 8h, 30m, or a future RFC3339 time within 90 days; blank removes expiry. Use x to expire now.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_name_names_an_unknown_scope_and_an_empty_state_has_no_rows() {
        let state = StandingDirectivesState::default();
        assert_eq!(
            state.scope_name("project:none"),
            "Unavailable scope (project:none)"
        );
        assert!(state.rows(Utc::now()).is_empty());
        assert!(state.selected().is_none());
    }
}
