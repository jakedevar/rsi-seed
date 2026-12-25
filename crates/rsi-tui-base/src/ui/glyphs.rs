//! Shared symbol and color vocabulary for the session browser.
//!
//! One vocabulary spans the navigator list, the selected-session inspector and
//! the live-activity pane. Meanings belong to their field: a shape can recur in
//! another column, so the help legend names each location explicitly.
//!
//! Rules of thumb:
//! - closed sets of states (lifecycle, attention, provider) are symbols;
//! - the open-ended set of agent roles is a two-letter colored code, because
//!   single letters collide (`Reviewer` / `Refactorer` / `Researcher`);
//! - compaction never destroys identity: a shortened list value is always a
//!   verbatim suffix of the canonical value, which the inspector shows in full.
//!
//! Prefer single-cell, text-presentation codepoints: terminals disagree on
//! emoji widths. The legend preserves existing marks and documents composite
//! gauges without changing their presentation.
//!
//! The theme colors that go with these symbols (`provider_color`,
//! `role_color`, `signal_glyph`, `effort_glyph`) stay in `rsi::ui::glyphs`,
//! which re-exports this module (#4228).

use rsi_common::types::{SessionProvider, SessionStatus};

// ---------------------------------------------------------------------------
// Attention and flags
// ---------------------------------------------------------------------------

/// Needs the operator: pending question, approval, or failure.
pub const NEEDS_YOU: &str = "!";
/// Unread output since the operator last looked.
pub const UNREAD: &str = "•";
/// No recent output; the session may be stalled.
pub const STALLED: &str = "⧗";
/// Pinned session.
pub const PIN: &str = "◆";
/// Context rotation depth marker (matches the existing title suffix).
pub const ROTATION: &str = "↻";
/// Context size is unknown for this session.
pub const CONTEXT_UNKNOWN: &str = "◌";

// ---------------------------------------------------------------------------
// Column and field markers
// ---------------------------------------------------------------------------

pub const CONTEXT: &str = "◔";
pub const TURNS: &str = "⇄";
pub const EFFORT: &str = "▮";
pub const COST: &str = "$";
pub const WORK_TIME: &str = "◷";
pub const CREATED: &str = "+";
pub const UPDATED: &str = "Δ";
pub const SESSION_ID: &str = "#";
pub const WORKING_DIR: &str = "⌂";
pub const SANDBOX: &str = "⊡";
pub const BRANCH: &str = "⎇";
pub const LOCATION: &str = "›";
pub const QUOTE_RAIL: &str = "▎";
pub const QUEUE: &str = "⚑";
pub const CHANGES: &str = "Δ";
pub const NEXT: &str = "→";
pub const MANAGERS: &str = "★";
pub const BELOW: &str = "↓";
pub const FAILED: &str = "×";
pub const DONE: &str = "✓";
pub const ROTATION_OFF: &str = "⊘";
pub const ARCHIVING: &str = "▽";
pub const LEAD: &str = "◈";
pub const ARTIFACT: &str = "▤";
pub const HANDOFF: &str = "⇥";
pub const FOLLOW_UP: &str = "⚑";
pub const REQUIRED: &str = "?";
pub const PREVIOUS: &str = "↳";
pub const DESCENDANTS: &str = "Σ";

// ---------------------------------------------------------------------------
// Session kinds
// ---------------------------------------------------------------------------

/// Group container in the session list.
pub const GROUP_CONTAINER: &str = "▣";
/// Epic container in the session list.
pub const EPIC_CONTAINER: &str = "▲";
/// Container with starting or running leaf descendants, in the status column.
pub const CONTAINER_RUNNING: &str = "◉";
/// Operator soft pause, when an interrupted session is shown in the navigator.
pub const SOFT_PAUSE: &str = "⏸";

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// Lowercase lifecycle word used beside the lifecycle glyph in headers.
#[must_use]
pub const fn status_word(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Starting => "starting",
        SessionStatus::Running => "running",
        SessionStatus::WaitingApproval => "waiting",
        SessionStatus::Completed => "done",
        SessionStatus::Failed => "failed",
        SessionStatus::Interrupted => "stopped",
        SessionStatus::Archived => "archived",
        SessionStatus::Deleted => "deleted",
        _ => "inactive",
    }
}

// ---------------------------------------------------------------------------
// Provider and model
// ---------------------------------------------------------------------------

/// One-cell provider mark. The provider name moves into the glyph so the
/// model column can drop the vendor namespace without losing the vendor.
#[must_use]
pub const fn provider_glyph(provider: SessionProvider) -> &'static str {
    match provider {
        SessionProvider::Claude => "✻",
        SessionProvider::Codex => "◎",
        SessionProvider::CodexAppServer => "◉",
        SessionProvider::Pioneer => "◇",
        SessionProvider::OpenRouter => "⋈",
        SessionProvider::Bedrock => "☁",
        SessionProvider::Local => "⌂",
        SessionProvider::Antigravity => "△",
        SessionProvider::Harness => "⌘",
        _ => "?",
    }
}

/// Compact list label for a canonical model ID.
///
/// The result is always a verbatim suffix of `model`: only the vendor
/// namespace (`org/`) and the vendor family prefix (`claude-`, `gpt-`) are
/// dropped, because the provider glyph already carries the vendor. Version
/// segments are never rewritten, so a family shorthand can never stand in for
/// the actual model version. The inspector keeps the complete canonical ID.
#[must_use]
pub fn list_model_label(model: &str) -> &str {
    let tail = model.rsplit('/').next().unwrap_or(model);
    for prefix in ["claude-", "gpt-"] {
        if let Some(rest) = tail.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return rest;
        }
    }
    tail
}

// ---------------------------------------------------------------------------
// Roles
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleFamily {
    Lead,
    Plan,
    Build,
    Debug,
    Check,
    Other,
}

pub const KNOWN_ROLES: &[(&str, &str, RoleFamily)] = &[
    ("Manager", "Mg", RoleFamily::Lead),
    ("Orchestrator", "Or", RoleFamily::Lead),
    ("Demiurge", "Dm", RoleFamily::Lead),
    ("Coordinator", "Co", RoleFamily::Lead),
    ("Lead", "Ld", RoleFamily::Lead),
    ("Planner", "Pl", RoleFamily::Plan),
    ("Researcher", "Rs", RoleFamily::Plan),
    ("Investigator", "Iv", RoleFamily::Plan),
    ("Architect", "Ar", RoleFamily::Plan),
    ("Analyst", "An", RoleFamily::Plan),
    ("Designer", "Ds", RoleFamily::Plan),
    ("Implementer", "Im", RoleFamily::Build),
    ("Refactorer", "Rf", RoleFamily::Build),
    ("Builder", "Bd", RoleFamily::Build),
    ("Engineer", "En", RoleFamily::Build),
    ("Developer", "Dv", RoleFamily::Build),
    ("Fixer", "Fx", RoleFamily::Build),
    ("Writer", "Wr", RoleFamily::Build),
    ("Debugger", "Db", RoleFamily::Debug),
    ("Reviewer", "Rv", RoleFamily::Check),
    ("Verifier", "Vf", RoleFamily::Check),
    ("Tester", "Ts", RoleFamily::Check),
    ("Validator", "Vl", RoleFamily::Check),
    ("Auditor", "Au", RoleFamily::Check),
];

/// Whether `role` is one of the fixed, mnemonic-coded roles.
#[must_use]
pub fn is_known_role(role: &str) -> bool {
    known_role(role).is_some()
}

pub fn known_role(role: &str) -> Option<(&'static str, RoleFamily)> {
    KNOWN_ROLES
        .iter()
        .find(|(name, ..)| name.eq_ignore_ascii_case(role))
        .map(|(_, code, family)| (*code, *family))
}

/// Two-letter role code: a fixed mnemonic for known roles, otherwise the
/// role word's first two letters (`Agent` → `Ag`).
#[must_use]
pub fn role_code(role: &str) -> String {
    if let Some((code, _)) = known_role(role) {
        return code.to_string();
    }
    let mut chars = role.chars();
    let first = chars.next().map(|ch| ch.to_ascii_uppercase());
    let second = chars.next().map(|ch| ch.to_ascii_lowercase());
    first.into_iter().chain(second).collect()
}

// ---------------------------------------------------------------------------
// Gauges and path compaction
// ---------------------------------------------------------------------------

/// Ten-cell `▮▯` gauge for a 0–100 percentage. Both glyphs share a baseline.
#[must_use]
pub fn percent_gauge(percent: f64, cells: u8) -> String {
    let filled = ((percent.clamp(0.0, 100.0) / 100.0) * f64::from(cells)).round();
    // `filled` is clamped to `0..=cells`, so the narrowing cast is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let filled = (filled as u8).min(cells);
    format!(
        "{}{}",
        "▮".repeat(usize::from(filled)),
        "▯".repeat(usize::from(cells - filled))
    )
}

/// Replace a leading home directory with `~`.
#[must_use]
pub fn home_relative(path: &str) -> String {
    let Some(home) = rsi_common::identity::env_var_os("HOME") else {
        return path.to_string();
    };
    let home = home.to_string_lossy();
    if home.is_empty() || home == "/" {
        return path.to_string();
    }
    match path.strip_prefix(home.as_ref()) {
        Some("") => "~".to_string(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

#[must_use]
pub fn shared_sandbox_identifier<'a>(root: &'a str, branch: &str) -> Option<&'a str> {
    let leaf = root.trim_end_matches('/').rsplit('/').next()?;
    rsi_common::branch_prefix::sandbox_branch_prefix(branch, leaf).map(|_| leaf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_roles_keep_their_mnemonic_and_others_take_two_letters() {
        assert!(is_known_role("reviewer"));
        assert_eq!(role_code("Reviewer"), "Rv");
        assert_eq!(known_role("manager"), Some(("Mg", RoleFamily::Lead)));
        assert!(!is_known_role("Agent"));
        assert_eq!(role_code("agent"), "Ag");
    }

    #[test]
    fn percent_gauge_fills_proportionally_and_clamps() {
        assert_eq!(percent_gauge(50.0, 4), "▮▮▯▯");
        assert_eq!(percent_gauge(250.0, 3), "▮▮▮");
        assert_eq!(percent_gauge(-5.0, 2), "▯▯");
    }
}
