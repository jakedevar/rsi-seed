//! #7487: the operator switch of the `reset` compaction mode per Harness model
//! family.
//!
//! `harness_compaction_reset` names the families whose Harness sessions compact
//! by reset (a structured handoff recap at a small absolute conversation budget,
//! then system prompt + instructions + recap), each with its budget: a
//! comma-separated list of `family:THRESHOLD` or `family:LIMIT/THRESHOLD`
//! entries, numbers in tokens with an optional `k` (thousands), e.g.
//! `deep_seek:48k/36k,anthropic:24k`. `all:...` sets every family; a named
//! family's entry wins over it. A threshold alone takes the paper's 4:3 limit.
//! Empty (the default) keeps the summary mode everywhere. Read when a Harness
//! session launches; a bench run's own `[compaction]` overlay wins. Operator
//! only: `GetDaemonConfig` / `UpdateDaemonConfig` and the TUI settings page,
//! never an agent verb.
//! #8122: `family:T%` or `family:L%/T%` sizes the budget as a percent of the session's window.

use crate::compaction_policy::{
    RESET_RECAP_RESERVE_MIN, RESET_THRESHOLD_MAX, RESET_THRESHOLD_MIN, ResetCompaction,
    default_reset_limit,
};
use crate::harness_skills::FAMILIES;

const MILLI_PERCENT_WHOLE: u64 = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Budget {
    Tokens(ResetCompaction),
    Percent {
        limit_milli_percent: Option<u64>,
        threshold_milli_percent: u64,
    },
}

impl Budget {
    fn normalized(&self) -> String {
        match self {
            Self::Tokens(reset) => format!("{}/{}", reset.limit_tokens, reset.threshold_tokens),
            Self::Percent {
                limit_milli_percent: None,
                threshold_milli_percent,
            } => percent_text(*threshold_milli_percent),
            Self::Percent {
                limit_milli_percent: Some(limit),
                threshold_milli_percent,
            } => format!(
                "{}/{}",
                percent_text(*limit),
                percent_text(*threshold_milli_percent)
            ),
        }
    }

    fn resolve(&self, window_tokens: u64) -> ResetCompaction {
        match self {
            Self::Tokens(reset) => reset.clone(),
            Self::Percent {
                limit_milli_percent,
                threshold_milli_percent,
            } => {
                let threshold_tokens = share_of(window_tokens, *threshold_milli_percent)
                    .clamp(RESET_THRESHOLD_MIN, RESET_THRESHOLD_MAX);
                let limit_tokens = limit_milli_percent
                    .map_or(default_reset_limit(threshold_tokens), |limit| {
                        share_of(window_tokens, limit)
                    })
                    .max(threshold_tokens.saturating_add(RESET_RECAP_RESERVE_MIN));
                ResetCompaction {
                    threshold_tokens,
                    limit_tokens,
                    recap_instruction: None,
                }
            }
        }
    }
}

fn share_of(window_tokens: u64, milli_percent: u64) -> u64 {
    let share =
        u128::from(window_tokens) * u128::from(milli_percent) / u128::from(MILLI_PERCENT_WHOLE);
    u64::try_from(share).unwrap_or(u64::MAX)
}

fn percent_text(milli_percent: u64) -> String {
    let whole = milli_percent / 1_000;
    let fraction = milli_percent % 1_000;
    if fraction == 0 {
        return format!("{whole}%");
    }
    let digits = format!("{fraction:03}");
    format!("{whole}.{}%", digits.trim_end_matches('0'))
}

fn milli_percent(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let invalid = || format!("`{text}` is not a percent (e.g. 20% or 3.6%)");
    let number = text.strip_suffix('%').ok_or_else(invalid)?;
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let digits_only = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if whole.is_empty() || !digits_only(whole) || !digits_only(fraction) || fraction.len() > 3 {
        return Err(invalid());
    }
    if number.contains('.') && fraction.is_empty() {
        return Err(invalid());
    }
    let whole = whole.parse::<u64>().map_err(|_| invalid())?;
    let fraction = format!("{fraction:0<3}")
        .parse::<u64>()
        .map_err(|_| invalid())?;
    whole
        .checked_mul(1_000)
        .and_then(|value| value.checked_add(fraction))
        .ok_or_else(invalid)
}

fn percent_budget(budget: &str) -> Result<Budget, String> {
    let (limit, threshold) = match budget.split_once('/') {
        Some((limit, threshold)) => (Some(milli_percent(limit)?), milli_percent(threshold)?),
        None => (None, milli_percent(budget)?),
    };
    if threshold == 0 || threshold >= MILLI_PERCENT_WHOLE {
        return Err(format!(
            "threshold {} must be above 0% and below 100%",
            percent_text(threshold)
        ));
    }
    if let Some(limit) = limit
        && (limit <= threshold || limit > MILLI_PERCENT_WHOLE)
    {
        return Err(format!(
            "limit {} must be above threshold {} and at most 100%",
            percent_text(limit),
            percent_text(threshold)
        ));
    }
    Ok(Budget::Percent {
        limit_milli_percent: limit,
        threshold_milli_percent: threshold,
    })
}

/// The daemon config field.
pub const FIELD: &str = "harness_compaction_reset";

/// The entry name that applies to every family.
pub const ALL: &str = "all";

// #7966: at 36k of conversation a research brief reset after one large page or a few searches.
pub const RESEARCH_THRESHOLD_FLOOR: u64 = 96_000;

// #7966: a role naming research is raised to the floor, or a quarter of a smaller window, never lowered.
#[must_use]
pub fn for_brief(
    reset: ResetCompaction,
    agent_role: Option<&str>,
    window_tokens: u64,
) -> ResetCompaction {
    let research = agent_role.is_some_and(|role| role.to_ascii_lowercase().contains("research"));
    let floor = RESEARCH_THRESHOLD_FLOOR.min(window_tokens / 4);
    if !research || reset.threshold_tokens >= floor {
        return reset;
    }
    ResetCompaction {
        threshold_tokens: floor,
        limit_tokens: reset.limit_tokens.max(default_reset_limit(floor)),
        ..reset
    }
}

/// Normalize the operator's text: entries trimmed and lowercased, `all` first,
/// then families in [`FAMILIES`] order, each as `family:LIMIT/THRESHOLD` in
/// whole tokens; a blank value is `""` (off).
///
/// # Errors
/// An unknown family, a repeated family, a malformed number or a budget the
/// reset mode refuses (threshold range, limit too close).
pub fn normalize(raw: &str) -> Result<String, String> {
    Ok(parse(raw)?
        .iter()
        .map(|(family, budget)| format!("{family}:{}", budget.normalized()))
        .collect::<Vec<_>>()
        .join(","))
}

/// The reset budget the (normalized) setting gives `family`, a [`FAMILIES`]
/// name: its own entry, else the `all` entry. An unreadable value is off.
// #8122: a percent entry resolves against `window_tokens`, clamped so the result always validates.
#[must_use]
pub fn for_family(setting: &str, family: &str, window_tokens: u64) -> Option<ResetCompaction> {
    let entries = parse(setting).ok()?;
    let pick = |name: &str| {
        entries
            .iter()
            .find(|(entry, _)| *entry == name)
            .map(|(_, budget)| budget.resolve(window_tokens))
    };
    pick(family).or_else(|| pick(ALL))
}

fn parse(raw: &str) -> Result<Vec<(&'static str, Budget)>, String> {
    let mut entries: Vec<(&'static str, Budget)> = Vec::new();
    for entry in raw
        .split([',', ' ', '\t', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        let entry = entry.to_ascii_lowercase();
        let (name, budget) = entry
            .split_once(':')
            .ok_or_else(|| format!("`{entry}` needs a budget, e.g. `{entry}:48k/36k`"))?;
        let family = std::iter::once(ALL)
            .chain(FAMILIES)
            .find(|family| *family == name.trim())
            .ok_or_else(|| {
                format!(
                    "unknown model family `{}`; expected `all` or one of {}",
                    name.trim(),
                    FAMILIES.join(", ")
                )
            })?;
        if entries.iter().any(|(seen, _)| *seen == family) {
            return Err(format!("`{family}` is listed twice"));
        }
        let percent_parts = budget.split('/').filter(|part| part.contains('%')).count();
        if percent_parts > 0 && percent_parts != budget.split('/').count() {
            return Err(format!(
                "`{family}`: use tokens or percents for both limit and threshold, not a mix"
            ));
        }
        if percent_parts > 0 {
            let budget = percent_budget(budget).map_err(|error| format!("`{family}`: {error}"))?;
            entries.push((family, budget));
            continue;
        }
        let reset = match budget.split_once('/') {
            Some((limit, threshold)) => {
                let threshold_tokens = tokens(threshold)?;
                ResetCompaction {
                    threshold_tokens,
                    limit_tokens: tokens(limit)?,
                    recap_instruction: None,
                }
            }
            None => {
                let threshold_tokens = tokens(budget)?;
                ResetCompaction {
                    threshold_tokens,
                    limit_tokens: default_reset_limit(threshold_tokens),
                    recap_instruction: None,
                }
            }
        };
        reset
            .validate()
            .map_err(|error| format!("`{family}`: {}", error.reason))?;
        entries.push((family, Budget::Tokens(reset)));
    }
    entries.sort_by_key(|(family, _)| {
        std::iter::once(ALL)
            .chain(FAMILIES)
            .position(|name| name == *family)
    });
    Ok(entries)
}

/// `36000`, `36k` or `36K` as tokens.
fn tokens(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let (digits, scale) = match text.strip_suffix('k') {
        Some(digits) => (digits, 1_000),
        None => (text, 1),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(scale))
        .ok_or_else(|| format!("`{text}` is not a token count (e.g. 36000 or 36k)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_orders_expands_and_refuses_bad_entries() {
        assert_eq!(normalize("").unwrap(), "");
        assert_eq!(normalize("  ").unwrap(), "");
        assert_eq!(
            normalize("Anthropic:24K, all:48k/36k").unwrap(),
            "all:48000/36000,anthropic:32000/24000"
        );
        assert_eq!(
            normalize("deep_seek:40000/30000").unwrap(),
            "deep_seek:40000/30000"
        );
        // A normalized value normalizes to itself.
        let value = normalize("google:16k/12k,all:32k").unwrap();
        assert_eq!(normalize(&value).unwrap(), value);
        for bad in [
            "openai:24k",
            "anthropic",
            "anthropic:24k,anthropic:32k",
            "anthropic:2.4k",
            "anthropic:7k",
            // LIMIT/THRESHOLD: a swapped pair leaves the limit below the threshold.
            "anthropic:24k/32k",
            "anthropic:26k/24k",
        ] {
            assert!(normalize(bad).is_err(), "{bad}");
        }
        assert!(normalize("openai:24k").unwrap_err().contains("open_ai"));
    }

    #[test]
    fn a_research_brief_gets_a_larger_reset_threshold_7966() {
        let operator = ResetCompaction::at(36_000);
        let research = for_brief(operator.clone(), Some("Researcher"), 1_000_000);
        assert_eq!(
            (research.threshold_tokens, research.limit_tokens),
            (96_000, 128_000)
        );
        assert_eq!(research.validate(), Ok(()));
        let small = for_brief(operator.clone(), Some("research"), 200_000);
        assert_eq!(small.threshold_tokens, 50_000);
        for (role, window) in [
            (None, 1_000_000),
            (Some("implementer"), 1_000_000),
            (Some("research"), 128_000),
        ] {
            assert_eq!(
                for_brief(operator.clone(), role, window),
                operator,
                "{role:?}"
            );
        }
        let larger = ResetCompaction::at(200_000);
        assert_eq!(
            for_brief(larger.clone(), Some("research"), 1_000_000),
            larger
        );
    }

    #[test]
    fn a_family_entry_wins_over_all_and_unlisted_families_are_off() {
        let setting = "all:48k/36k,anthropic:32k/24k";
        assert_eq!(
            for_family(setting, "anthropic", 1_000_000).map(|r| r.threshold_tokens),
            Some(24_000)
        );
        assert_eq!(
            for_family(setting, "deep_seek", 1_000_000)
                .map(|r| (r.limit_tokens, r.threshold_tokens)),
            Some((48_000, 36_000))
        );
        assert_eq!(for_family("anthropic:24k", "open_ai", 1_000_000), None);
        assert_eq!(for_family("", "anthropic", 1_000_000), None);
        assert_eq!(for_family("bogus", "anthropic", 1_000_000), None);
    }

    #[test]
    fn percent_entries_normalize_round_trip_and_refuse_bad_ones_8122() {
        assert_eq!(
            normalize("Anthropic:24%/18%, all:20%").unwrap(),
            "all:20%,anthropic:24%/18%"
        );
        assert_eq!(normalize("all:3.60%").unwrap(), "all:3.6%");
        assert_eq!(normalize("all:4.8%/3.125%").unwrap(), "all:4.8%/3.125%");
        let value = normalize("deep_seek:48k/36k,all:20%,google:30%/20.5%").unwrap();
        assert_eq!(value, "all:20%,deep_seek:48000/36000,google:30%/20.5%");
        assert_eq!(normalize(&value).unwrap(), value);
        for bad in [
            "all:0%",
            "all:100%",
            "all:120%",
            "all:20%/20%",
            "all:18%/24%",
            "all:101%/20%",
            "all:30k/20%",
            "all:30%/20k",
            "all:2.0001%",
            "all:.5%",
            "all:5.%",
            "all:-5%",
            "all:%",
            "all:5%%",
        ] {
            assert!(normalize(bad).is_err(), "{bad}");
        }
        assert!(normalize("all:30k/20%").unwrap_err().contains("mix"));
    }

    #[test]
    fn percent_entries_resolve_against_the_window_8122() {
        let reset = for_family("all:20%", "anthropic", 1_000_000).unwrap();
        assert_eq!(
            (reset.threshold_tokens, reset.limit_tokens),
            (200_000, default_reset_limit(200_000))
        );
        let reset = for_family("all:20%", "open_ai", 272_000).unwrap();
        assert_eq!(reset.threshold_tokens, 54_400);
        assert_eq!(reset.validate(), Ok(()));
        let reset = for_family("all:24%/18%", "anthropic", 200_000).unwrap();
        assert_eq!(
            (reset.limit_tokens, reset.threshold_tokens),
            (48_000, 36_000)
        );
        let reset = for_family("all:3.6%", "anthropic", 1_000_000).unwrap();
        assert_eq!(reset.threshold_tokens, 36_000);
        for (setting, window) in [
            ("all:20%", 10_000),
            ("all:20.5%/20%", 10_000),
            ("all:1%", 0),
            ("all:100%/99%", 4_000_000),
        ] {
            let reset = for_family(setting, "anthropic", window).unwrap();
            assert_eq!(reset.validate(), Ok(()), "{setting} at {window}");
        }
        let tiny = for_family("all:20.5%/20%", "anthropic", 10_000).unwrap();
        assert_eq!(
            (tiny.threshold_tokens, tiny.limit_tokens),
            (
                RESET_THRESHOLD_MIN,
                RESET_THRESHOLD_MIN + RESET_RECAP_RESERVE_MIN
            )
        );
        let huge = for_family("all:99%", "anthropic", 4_000_000).unwrap();
        assert_eq!(huge.threshold_tokens, RESET_THRESHOLD_MAX);
        assert_eq!(
            for_family("all:20%,anthropic:32k/24k", "anthropic", 1_000_000)
                .map(|r| r.threshold_tokens),
            Some(24_000)
        );
    }
}
