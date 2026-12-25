//! Shared symbol and color vocabulary for the session browser.
//!
//! The symbols, role codes and text helpers live in `rsi-tui-base` (#4228) and
//! are re-exported here; this module adds the theme colors that go with them.

use ratatui::style::Color;
use rsi_common::types::SessionProvider;
pub use rsi_tui_base::ui::glyphs::*;

use super::theme;

pub(crate) mod legend;

/// Height glyphs for a one-cell effort gauge, lowest to highest.
const EFFORT_LEVELS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// Glyph and color for one inspector signal chip.
#[must_use]
pub fn signal_glyph(signal: crate::types::InspectorSignal) -> (&'static str, Color) {
    use crate::types::InspectorSignal;
    match signal {
        InspectorSignal::NeedsInput => (NEEDS_YOU, theme::status_waiting()),
        InspectorSignal::Failed => (FAILED, theme::status_failed()),
        InspectorSignal::Stalled => (STALLED, theme::status_stalled()),
        InspectorSignal::Unread => (UNREAD, theme::accent()),
        InspectorSignal::Pinned => (PIN, theme::pin()),
        InspectorSignal::RotationDisabled => (ROTATION_OFF, theme::subtext0()),
        InspectorSignal::PendingArchive => (ARCHIVING, theme::subtext0()),
        InspectorSignal::EpicLead => (LEAD, theme::mauve()),
    }
}

#[must_use]
pub fn provider_color(provider: SessionProvider) -> Color {
    match provider {
        SessionProvider::Claude => theme::peach(),
        SessionProvider::Codex => theme::green(),
        SessionProvider::CodexAppServer => theme::teal(),
        SessionProvider::Pioneer => theme::lavender(),
        SessionProvider::OpenRouter => theme::sapphire(),
        SessionProvider::Bedrock => theme::peach(),
        SessionProvider::Local => theme::yellow(),
        SessionProvider::Antigravity => theme::sky(),
        SessionProvider::Harness => theme::mauve(),
        _ => theme::subtext0(),
    }
}

/// Cross-provider effort words, lowest to highest, used when a model's own
/// ladder is unknown. `max` (Claude) and `ultra` (Codex) are both the top.
const FALLBACK_EFFORT_SCALE: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

fn fallback_effort_position(effort: &str) -> Option<(usize, usize)> {
    let effort = if effort == "ultra" { "max" } else { effort };
    FALLBACK_EFFORT_SCALE
        .iter()
        .position(|candidate| *candidate == effort)
        .map(|index| (index + 1, FALLBACK_EFFORT_SCALE.len()))
}

/// One-cell effort gauge scaled to the model's own effort ladder, or to the
/// cross-provider effort scale when the model's ladder is unknown.
///
/// Returns `None` when no effort is recorded — a default is never invented.
/// An effort word neither scale knows renders as a dim `?`; the inspector
/// still shows the raw value.
#[must_use]
pub fn effort_glyph(effort: Option<&str>, model: Option<&str>) -> Option<(&'static str, Color)> {
    let effort = effort?;
    let ladder = model.and_then(|model| {
        rsi_common::model_utils::known_codex_effort_ladder(model).or_else(|| {
            rsi_common::model_utils::parse_model_version(model)
                .map(|_| rsi_common::model_utils::effort_ladder(model))
        })
    });
    let position = ladder
        .and_then(|ladder| {
            ladder
                .iter()
                .position(|candidate| *candidate == effort)
                .map(|index| (index + 1, ladder.len()))
        })
        .or_else(|| fallback_effort_position(effort));
    let Some((filled, total)) = position else {
        return Some(("?", theme::dim_metadata()));
    };
    let steps = EFFORT_LEVELS.len();
    let level = (filled * steps).div_ceil(total).clamp(1, steps);
    Some((EFFORT_LEVELS[level - 1], theme::yellow()))
}

/// Role color by family: lead, plan, build, debug, check, other.
#[must_use]
pub fn role_color(role: &str) -> Color {
    match known_role(role).map_or(RoleFamily::Other, |(_, family)| family) {
        RoleFamily::Lead => theme::mauve(),
        RoleFamily::Plan => theme::blue(),
        RoleFamily::Build => theme::teal(),
        RoleFamily::Debug => theme::peach(),
        RoleFamily::Check => theme::yellow(),
        RoleFamily::Other => theme::overlay1(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn every_vocabulary_glyph_is_one_cell_wide() {
        let providers = [
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::CodexAppServer,
            SessionProvider::Pioneer,
            SessionProvider::OpenRouter,
            SessionProvider::Local,
            SessionProvider::Antigravity,
            SessionProvider::Harness,
        ];
        let mut glyphs = vec![
            NEEDS_YOU,
            UNREAD,
            STALLED,
            PIN,
            ROTATION,
            CONTEXT_UNKNOWN,
            CONTEXT,
            TURNS,
            EFFORT,
            WORK_TIME,
            UPDATED,
            WORKING_DIR,
            SANDBOX,
            BRANCH,
            QUOTE_RAIL,
            QUEUE,
            NEXT,
            MANAGERS,
            BELOW,
            FAILED,
            DONE,
            ROTATION_OFF,
            ARCHIVING,
            LEAD,
            ARTIFACT,
            HANDOFF,
            FOLLOW_UP,
            REQUIRED,
            PREVIOUS,
            DESCENDANTS,
        ];
        glyphs.extend(providers.into_iter().map(provider_glyph));
        glyphs.extend(EFFORT_LEVELS);
        for glyph in glyphs {
            assert_eq!(glyph.width(), 1, "{glyph:?} must occupy one cell");
        }
    }

    #[test]
    fn provider_glyphs_are_distinct_per_provider() {
        let providers = [
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::CodexAppServer,
            SessionProvider::Pioneer,
            SessionProvider::OpenRouter,
            SessionProvider::Local,
            SessionProvider::Antigravity,
            SessionProvider::Harness,
        ];
        let glyphs = providers
            .into_iter()
            .map(provider_glyph)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(glyphs.len(), providers.len());
    }

    #[test]
    fn list_model_label_is_a_verbatim_suffix_that_keeps_the_version() {
        for (canonical, label) in [
            ("claude-opus-5-5", "opus-5-5"),
            ("claude-fable-5-1", "fable-5-1"),
            ("gpt-6-luna", "6-luna"),
            ("gpt-5.6-sol", "5.6-sol"),
            ("deepseek/deepseek-v4.1-terminus", "deepseek-v4.1-terminus"),
            ("z-ai/glm-5.3-flash", "glm-5.3-flash"),
            ("openai/gpt-5", "5"),
            ("o3", "o3"),
            ("claude-", "claude-"),
        ] {
            assert_eq!(list_model_label(canonical), label, "{canonical}");
            assert!(canonical.ends_with(label), "{canonical} keeps a suffix");
        }
    }

    #[test]
    fn effort_glyph_scales_to_the_ladder_and_never_invents_a_default() {
        let ladder = rsi_common::model_utils::effort_ladder("claude-opus-5-5");
        let top = ladder.last().copied().expect("opus has an effort ladder");
        assert_eq!(
            effort_glyph(Some(top), Some("claude-opus-5-5")).unwrap().0,
            "█"
        );
        let bottom = ladder.first().copied().unwrap();
        let low = effort_glyph(Some(bottom), Some("claude-opus-5-5"))
            .unwrap()
            .0;
        assert_ne!(low, "█", "lowest effort renders shorter than the top");
        assert_eq!(effort_glyph(None, Some("claude-opus-5-5")), None);
        assert_eq!(
            effort_glyph(Some("future"), Some("gpt-6-astra")).unwrap().0,
            "?"
        );
        // A model without a known ladder still grades standard effort words.
        let unknown_high = effort_glyph(Some("high"), Some("vendor/unknown-model"))
            .unwrap()
            .0;
        let unknown_low = effort_glyph(Some("low"), Some("vendor/unknown-model"))
            .unwrap()
            .0;
        assert_ne!(unknown_high, "?");
        assert!(
            EFFORT_LEVELS
                .iter()
                .position(|level| *level == unknown_high)
                > EFFORT_LEVELS.iter().position(|level| *level == unknown_low),
            "high renders taller than low"
        );
        assert_eq!(effort_glyph(Some("max"), None).unwrap().0, "█");
    }

    #[test]
    fn role_codes_disambiguate_colliding_initials() {
        let codes = ["Reviewer", "Refactorer", "Researcher"]
            .map(role_code)
            .into_iter()
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(codes.len(), 3);
        assert_eq!(role_code("Manager"), "Mg");
        assert_eq!(role_code("Agent"), "Ag");
    }

    #[test]
    fn known_role_codes_are_unique() {
        let codes = KNOWN_ROLES
            .iter()
            .map(|(_, code, _)| *code)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(codes.len(), KNOWN_ROLES.len());
    }

    #[test]
    fn sandbox_and_branch_collapse_only_when_they_share_the_session_uuid() {
        let uuid = "c3ddb5b9-653b-4c17-8cdf-e00ede098be2";
        assert_eq!(
            shared_sandbox_identifier(
                &format!("/home/u/.rsi/sandboxes/{uuid}"),
                &format!("rsi/{uuid}")
            ),
            Some(uuid)
        );
        assert_eq!(
            shared_sandbox_identifier(&format!("/home/u/.rsi/sandboxes/{uuid}"), "feature/x"),
            None
        );
    }

    #[test]
    fn a_project_prefixed_sandbox_branch_collapses_to_the_shared_identifier_8807() {
        let uuid = "c3ddb5b9-653b-4c17-8cdf-e00ede098be2";
        let root = format!("/home/u/.rsi/sandboxes/{uuid}");
        for branch in [format!("acme/{uuid}"), format!("acme/bot/{uuid}")] {
            assert_eq!(shared_sandbox_identifier(&root, &branch), Some(uuid));
        }
        for branch in [format!("main/{uuid}"), format!("a/b/c/d/{uuid}")] {
            assert_eq!(shared_sandbox_identifier(&root, &branch), None);
        }
    }

    #[test]
    fn percent_gauge_fills_proportionally() {
        assert_eq!(percent_gauge(42.0, 10), "▮▮▮▮▯▯▯▯▯▯");
        assert_eq!(percent_gauge(100.0, 4), "▮▮▮▮");
        assert_eq!(percent_gauge(0.0, 4), "▯▯▯▯");
    }
}
