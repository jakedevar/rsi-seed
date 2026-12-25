//! #7515: the typed plan ledger `update_plan` keeps and a context reset carries word for word.

use rsi_common::types::{ConversationEvent, EventType};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Mutex;
use uuid::Uuid;

pub const MAX_ITEMS: usize = 32;
pub const MAX_ITEM_CHARS: usize = 600;
pub const MAX_OBJECTIVE_CHARS: usize = 1200;
pub const MAX_LEDGER_BYTES: usize = 12 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub step: String,
    pub status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanLedger {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub objective: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plan: Vec<PlanStep>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dead_ends: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next_steps: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pointers: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerUpdate {
    #[serde(default)]
    pub plan: Option<Vec<PlanStep>>,
    #[serde(default)]
    pub explanation: String,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub facts: Option<Vec<String>>,
    #[serde(default)]
    pub changes: Option<Vec<String>>,
    #[serde(default)]
    pub checks: Option<Vec<String>>,
    #[serde(default)]
    pub dead_ends: Option<Vec<String>>,
    #[serde(default)]
    pub next_steps: Option<Vec<String>>,
    #[serde(default)]
    pub rules: Option<Vec<String>>,
    #[serde(default)]
    pub pointers: Option<Vec<String>>,
}

pub const SECTION_FIELDS: [&str; 7] = [
    "facts",
    "changes",
    "checks",
    "dead_ends",
    "next_steps",
    "rules",
    "pointers",
];

const SECTION_TITLES: [&str; 7] = [
    "Facts",
    "Changes",
    "Checks",
    "Dead ends",
    "Next steps",
    "Rules",
    "Pointers",
];

fn bounded(field: &str, text: &str, max_chars: usize) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("update_plan `{field}` entries must be nonempty"));
    }
    let chars = text.chars().count();
    if chars > max_chars {
        return Err(format!(
            "update_plan `{field}` entry is {chars} characters, over {max_chars}; shorten it or \
             write a pointer to where the detail is"
        ));
    }
    Ok(text.to_string())
}

impl LedgerUpdate {
    /// # Errors
    /// The reason the arguments cannot be used, as the tool reports it.
    pub fn parse(args: Value) -> Result<Self, String> {
        let update: Self = serde_json::from_value(args)
            .map_err(|error| format!("invalid update_plan arguments: {error}"))?;
        if update.plan.is_none()
            && update.objective.is_none()
            && update.sections().iter().all(|section| section.is_none())
        {
            return Err(format!(
                "update_plan needs `plan`, `objective` or a ledger list ({})",
                SECTION_FIELDS.join(", ")
            ));
        }
        if let Some(plan) = &update.plan
            && (plan.is_empty()
                || plan
                    .iter()
                    .any(|step| step.step.trim().is_empty() || step.status.trim().is_empty()))
        {
            return Err("update_plan steps and statuses must be nonempty".to_string());
        }
        Ok(update)
    }

    fn sections(&self) -> [&Option<Vec<String>>; 7] {
        [
            &self.facts,
            &self.changes,
            &self.checks,
            &self.dead_ends,
            &self.next_steps,
            &self.rules,
            &self.pointers,
        ]
    }
}

impl PlanLedger {
    fn sections(&self) -> [&Vec<String>; 7] {
        [
            &self.facts,
            &self.changes,
            &self.checks,
            &self.dead_ends,
            &self.next_steps,
            &self.rules,
            &self.pointers,
        ]
    }

    fn sections_mut(&mut self) -> [&mut Vec<String>; 7] {
        [
            &mut self.facts,
            &mut self.changes,
            &mut self.checks,
            &mut self.dead_ends,
            &mut self.next_steps,
            &mut self.rules,
            &mut self.pointers,
        ]
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// # Errors
    /// An entry or the whole ledger over its bound; the ledger is then unchanged.
    pub fn apply(&mut self, update: &LedgerUpdate) -> Result<(), String> {
        let mut next = self.clone();
        if let Some(plan) = &update.plan {
            next.plan = plan
                .iter()
                .map(|step| {
                    Ok(PlanStep {
                        step: bounded("plan", &step.step, MAX_ITEM_CHARS)?,
                        status: bounded("plan", &step.status, MAX_ITEM_CHARS)?,
                    })
                })
                .collect::<Result<_, String>>()?;
        }
        if let Some(objective) = &update.objective {
            next.objective = match objective.trim() {
                "" => String::new(),
                text => bounded("objective", text, MAX_OBJECTIVE_CHARS)?,
            };
        }
        for ((field, given), section) in SECTION_FIELDS
            .iter()
            .zip(update.sections())
            .zip(next.sections_mut())
        {
            let Some(items) = given else { continue };
            if items.len() > MAX_ITEMS {
                return Err(format!(
                    "update_plan `{field}` has {} entries, over {MAX_ITEMS}; merge or drop some",
                    items.len()
                ));
            }
            *section = items
                .iter()
                .map(|item| bounded(field, item, MAX_ITEM_CHARS))
                .collect::<Result<_, String>>()?;
        }
        let bytes = next.render().len();
        if bytes > MAX_LEDGER_BYTES {
            return Err(format!(
                "update_plan: the ledger would be {bytes} bytes, over {MAX_LEDGER_BYTES}; shorten \
                 entries or replace detail with pointers"
            ));
        }
        *self = next;
        Ok(())
    }

    /// Example: `Objective: ...`, then `Plan:` and each titled list as `- ` lines.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        if !self.objective.is_empty() {
            out.push_str(&format!("Objective: {}\n", self.objective));
        }
        if !self.plan.is_empty() {
            out.push_str("Plan:\n");
            for step in &self.plan {
                out.push_str(&format!("- [{}] {}\n", step.status, step.step));
            }
        }
        out.push_str(&self.render_lists());
        out.trim_end().to_string()
    }

    #[must_use]
    pub fn render_lists(&self) -> String {
        let mut out = String::new();
        for (title, items) in SECTION_TITLES.iter().zip(self.sections()) {
            if items.is_empty() {
                continue;
            }
            out.push_str(&format!("{title}:\n"));
            for item in items {
                out.push_str(&format!("- {item}\n"));
            }
        }
        out
    }

    #[must_use]
    pub fn from_events(session_id: Option<Uuid>, events: &[ConversationEvent]) -> Self {
        let Some(metadata) = events
            .iter()
            .rev()
            .filter(|event| Some(event.session_id) == session_id)
            .find(|event| event.event_type == EventType::Plan)
            .and_then(|event| event.metadata.as_deref())
        else {
            return Self::default();
        };
        if let Some(ledger) = metadata.get("ledger") {
            return serde_json::from_value(ledger.clone()).unwrap_or_default();
        }
        let plan = metadata
            .get("plan")
            .and_then(|plan| serde_json::from_value(plan.clone()).ok())
            .unwrap_or_default();
        Self {
            plan,
            ..Self::default()
        }
    }
}

#[derive(Debug, Default)]
pub struct LedgerState {
    ledger: Mutex<PlanLedger>,
}

impl LedgerState {
    fn lock(&self) -> std::sync::MutexGuard<'_, PlanLedger> {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn restore(&self, session_id: Option<Uuid>, events: &[ConversationEvent]) {
        *self.lock() = PlanLedger::from_events(session_id, events);
    }

    #[must_use]
    pub fn snapshot(&self) -> PlanLedger {
        self.lock().clone()
    }

    /// # Errors
    /// See [`PlanLedger::apply`].
    pub fn update(&self, update: &LedgerUpdate) -> Result<PlanLedger, String> {
        let mut ledger = self.lock();
        ledger.apply(update)?;
        Ok(ledger.clone())
    }
}

#[must_use]
pub fn recap_prompt_note(ledger: &PlanLedger) -> String {
    format!(
        "\n\nYour plan ledger (`update_plan`), below, is carried into the reset history word for \
         word. Do not copy it into the recap: write what it lacks. After the reset, correct it \
         with `update_plan` where it is out of date.\n\n{}",
        ledger.render()
    )
}

#[must_use]
pub fn summary_note(ledger: &PlanLedger) -> String {
    format!(
        "[harness] Plan ledger (`update_plan`) as of this reset:\n{}",
        ledger.render()
    )
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;
