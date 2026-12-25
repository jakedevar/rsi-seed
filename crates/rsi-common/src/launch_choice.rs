//! Pure provider effort vocabulary and executable manager-launch validation.
use crate::types::SessionProvider;

pub fn codex_reasoning_effort(effort: Option<&str>) -> Option<&'static str> {
    match effort {
        Some("low") => Some("low"),
        Some("medium") => Some("medium"),
        Some("high") => Some("high"),
        Some("xhigh") => Some("xhigh"),
        Some("max") => Some("max"),
        Some("ultra") => Some("ultra"),
        _ => None,
    }
}

/// Map an effort string onto the value the Claude CLI accepts, or `None` when
/// the CLI would reject it.
///
/// The accepted set is `low`, `medium`, `high`, `xhigh`, `max` (observed from
/// `claude --help`, CLI 2.1.259). Deliberately exact-match: the CLI is
/// case-sensitive, so a near-miss is a miss.
pub fn claude_effort_level(effort: Option<&str>) -> Option<&'static str> {
    match effort {
        Some("low") => Some("low"),
        Some("medium") => Some("medium"),
        Some("high") => Some("high"),
        Some("xhigh") => Some("xhigh"),
        Some("max") => Some("max"),
        _ => None,
    }
}

/// #289: whether `effort` is valid for a Claude model, the same way a launch
/// judges it (#2768, `rsid::claude::validated_claude_effort`): a known live
/// `ladder` is the whole truth (`ultracode` only when listed, a level it omits
/// refused); an unknown one falls back to the compiled [`claude_effort_level`].
pub fn claude_effort_valid(effort: &str, ladder: Option<&[String]>) -> bool {
    let Some(ladder) = ladder else {
        return claude_effort_level(Some(effort)).is_some();
    };
    ladder.iter().any(|level| level == effort)
}

/// Whether `model` is an Anthropic adaptive-thinking model (moved down from
/// `session::harness::providers::anthropic`, #1021 S3a).
pub fn uses_adaptive_thinking(model: &str) -> bool {
    // Bedrock IDs (`us.anthropic.claude-opus-5-5-v1:0`) name the same models.
    let model = crate::bedrock_model::anthropic_model_name(model).unwrap_or(model);
    // Entries are matched as prefixes, so `claude-fable-5` covers the
    // offered `claude-fable-5-1` and any later Fable 5.x alongside the
    // retired bare id — both reject `temperature`/`budget_tokens`.
    [
        "claude-fable-5",
        "claude-opus-5",
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-sonnet-5",
        // #7282: Haiku 5.5 refuses `budget_tokens` with a 400 and takes
        // adaptive thinking with `output_config.effort`.
        "claude-haiku-5",
    ]
    .iter()
    .any(|prefix| {
        model == *prefix
            || model
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.starts_with('-'))
    })
}

/// Validate an executable manager tuple, using the daemon's live Claude ladder.
pub fn validate_root_choice_with(
    choice: &crate::harness_manager_v2::ManagerLaunchChoiceV2,
    claude_ladder: impl Fn(&str) -> Option<Vec<String>>,
) -> Result<(), &'static str> {
    choice.validate()?;
    if choice.model.chars().any(char::is_whitespace) || choice.model.starts_with('-') {
        return Err("manager_succession_launch_invalid");
    }
    if let Some(effort) = choice.effort.as_deref() {
        let valid = match choice.provider {
            SessionProvider::Codex
            | SessionProvider::CodexAppServer
            | SessionProvider::Pioneer
            | SessionProvider::OpenRouter
            | SessionProvider::Bedrock => {
                codex_reasoning_effort(Some(effort)).is_some()
                    && crate::model_utils::known_codex_effort_ladder(&choice.model)
                        .is_none_or(|ladder| ladder.contains(&effort))
            }
            SessionProvider::Claude => {
                claude_effort_valid(effort, claude_ladder(&choice.model).as_deref())
            }
            // Antigravity passes `--effort=` and takes these three (#4509: the
            // effort RSI pins for it under a ceiling is one of them).
            // #8816: an effort-suffixed id is run at its suffix, so only the suffix is a valid choice.
            SessionProvider::Antigravity => {
                match crate::model_utils::antigravity_model_effort(&choice.model) {
                    Some(suffix) => effort == suffix,
                    None => matches!(effort, "low" | "medium" | "high"),
                }
            }
            // Local does not send LaunchConfig.effort to its backend. Refuse
            // an explicit value instead of recording a silently ignored choice.
            SessionProvider::Local => false,
            SessionProvider::Harness => {
                // The Anthropic adapter preserves adaptive effort, or maps the
                // three legacy levels to distinct thinking budgets. #4556: any
                // other route takes exactly the levels its resolved wire
                // carries (the installed route source); a route that sends no
                // effort refuses a named one rather than record a silently
                // ignored choice, and a coarsened level is not claimed.
                let model = crate::bedrock_model::anthropic_model_name(&choice.model)
                    .unwrap_or(&choice.model);
                if model.starts_with("claude-") {
                    if uses_adaptive_thinking(model) {
                        claude_effort_level(Some(effort)).is_some()
                    } else {
                        matches!(effort, "low" | "medium" | "high")
                    }
                } else {
                    crate::model_control::harness_route_effort_levels(model).contains(&effort)
                }
            }
        };
        if !valid {
            return Err("manager_succession_launch_invalid");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness_manager_v2::ManagerLaunchChoiceV2;

    /// A route source that carries `low|medium|high` for one test-only model
    /// and none for every other (the process-wide source installs once, so no
    /// other test's model changes meaning).
    fn route_levels(model: &str) -> &'static [&'static str] {
        if model == "route-4556-model" {
            &["low", "medium", "high"]
        } else {
            &[]
        }
    }

    /// #8816: the suffix of an Antigravity id is its effort, judged and recorded by ceilings.
    #[test]
    fn an_effort_suffixed_antigravity_id_is_judged_and_recorded_at_its_suffix_8816() {
        let choice = |model: &str, effort: Option<&str>| ManagerLaunchChoiceV2 {
            provider: SessionProvider::Antigravity,
            model: model.into(),
            effort: effort.map(str::to_string),
        };
        let valid = |model: &str, effort: &str| {
            validate_root_choice_with(&choice(model, Some(effort)), |_| None).is_ok()
        };
        assert!(valid("gemini-4-neon-xhigh", "xhigh"));
        assert!(!valid("gemini-4-neon-xhigh", "high"));
        assert!(!valid("gemini-4-neon-low", "high"));
        assert!(valid("gemini-4-neon", "high"));
        assert!(!valid("gemini-4-neon", "xhigh"));

        let xhigh = choice("gemini-4-neon-xhigh", None);
        let under_high = xhigh.pinned_under(Some("high"));
        assert_eq!(under_high.effort, None);
        assert!(!xhigh.model_only().admits(&under_high, Some("high")));
        let under_max = xhigh.pinned_under(Some("max"));
        assert_eq!(under_max.effort.as_deref(), Some("xhigh"));
        assert!(xhigh.model_only().admits(&under_max, Some("max")));
        assert!(
            !xhigh
                .model_only()
                .admits(&choice("gemini-4-neon-xhigh", Some("high")), Some("max"))
        );

        let low = choice("gemini-4-neon-low", None);
        let pinned = low.pinned_under(Some("medium"));
        assert_eq!(pinned.effort.as_deref(), Some("low"));
        assert!(low.model_only().admits(&pinned, Some("medium")));
    }

    /// #4556: a non-Claude Harness manager tuple names exactly the efforts its
    /// route's wire carries, and the pin and the ceiling check agree: the
    /// effort a route carries is pinned and admitted under a ceiling, a level
    /// the route would coarsen or drop is refused, and a route that sends no
    /// effort refuses a named one.
    #[test]
    fn a_non_claude_harness_tuple_names_only_the_effort_its_route_carries_4556() {
        crate::model_control::install_harness_route_effort_source(route_levels);
        let choice = |model: &str, effort: Option<&str>| ManagerLaunchChoiceV2 {
            provider: SessionProvider::Harness,
            model: model.into(),
            effort: effort.map(str::to_string),
        };
        let valid = |model: &str, effort: &str| {
            validate_root_choice_with(&choice(model, Some(effort)), |_| None).is_ok()
        };
        assert!(valid("route-4556-model", "medium"));
        assert!(!valid("route-4556-model", "xhigh"));
        assert!(!valid("route-4556-model", "ultra"));
        // A route that sends no effort refuses a named one.
        assert!(!valid("no-effort-route-4556", "low"));
        assert!(validate_root_choice_with(&choice("no-effort-route-4556", None), |_| None).is_ok());
        // The pin and the ceiling agree on the carried route.
        let launch = choice("route-4556-model", None);
        let pinned = launch.pinned_under(Some("max"));
        assert_eq!(pinned.effort.as_deref(), Some("high"));
        assert!(launch.model_only().admits(&pinned, Some("max")));
        let low = launch.pinned_under(Some("low"));
        assert_eq!(low.effort.as_deref(), Some("low"));
        assert!(
            !launch
                .model_only()
                .admits(&choice("route-4556-model", Some("xhigh")), Some("max"))
        );
        // The route that sends no effort stays unpinnable under a ceiling.
        let none = choice("no-effort-route-4556", None);
        assert_eq!(none.pinned_under(Some("max")), none);
        assert!(!none.model_only().admits(&none, Some("max")));
    }
}
