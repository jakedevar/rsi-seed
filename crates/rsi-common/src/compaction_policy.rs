//! #3199 (program #3135, milestone M6): the Harness compaction policy.
//!
//! The constants that shape Tier 1 compaction (#3166, #3167) as one per-launch
//! value: when it fires (a share of the model window, a message count), how much
//! history it keeps verbatim and how the summary is asked for. The default is the
//! behaviour compaction had before the policy existed, byte for byte, so a launch
//! that sets nothing is unchanged. A bench run overlay (`[compaction]`,
//! `bench_overlay`) sets it per launch; nothing here writes a daemon setting.

use serde::{Deserialize, Serialize};

/// Messages in the history at which Tier 1 compaction fires regardless of tokens.
/// It sits below the 200-message `hard_trim` cap so the summarizing path runs
/// first (#1058, #3167).
pub const DEFAULT_MESSAGE_TRIGGER: usize = 180;
/// Conversation messages kept verbatim after the summary.
pub const DEFAULT_KEEP_RECENT: usize = 20;
/// Share of the model's window, in percent, at which Tier 1 compaction fires.
pub const DEFAULT_WINDOW_PERCENT: u32 = 75;

/// `message_trigger` range.
pub const MESSAGE_TRIGGER_MIN: usize = 40;
pub const MESSAGE_TRIGGER_MAX: usize = 1000;
/// `keep_recent` range. It must stay below the effective `message_trigger`.
pub const KEEP_RECENT_MIN: usize = 4;
pub const KEEP_RECENT_MAX: usize = 100;
/// `window_percent` range.
pub const WINDOW_PERCENT_MIN: u32 = 25;
pub const WINDOW_PERCENT_MAX: u32 = 95;
/// `summary_tokens` range (the output budget of the summary call).
pub const SUMMARY_TOKENS_MIN: u32 = 500;
pub const SUMMARY_TOKENS_MAX: u32 = 16_000;
/// Longest custom summary instruction, in bytes.
pub const SUMMARY_INSTRUCTION_MAX_BYTES: usize = 4096;
/// The summary length written into a custom instruction in place of this token.
pub const SUMMARY_INSTRUCTION_MAX_TOKENS_PLACEHOLDER: &str = "{max_tokens}";

/// #7487: `reset` threshold range, in conversation tokens (the fixed front of
/// system prompt and tool list is not counted).
pub const RESET_THRESHOLD_MIN: u64 = 8_000;
pub const RESET_THRESHOLD_MAX: u64 = 1_000_000;
/// Fewest tokens `limit_tokens` must leave above `threshold_tokens`: room for
/// the step that crossed the threshold and the recap the model writes.
pub const RESET_RECAP_RESERVE_MIN: u64 = 4_000;
/// The recap's output budget when `summary_tokens` is unset (never above the
/// reserve `limit_tokens - threshold_tokens`).
pub const RESET_RECAP_TOKENS_DEFAULT: u32 = 4_000;

/// #7487: the `reset` compaction mode after arXiv 2611.05306 (EoCC). When the
/// conversation reaches `threshold_tokens`, the model writes a structured
/// handoff recap inside the live conversation (same tools, tool calls refused)
/// and the history restarts as system prompt, the task and instructions
/// verbatim, and the recap. Opt-in: a policy without it compacts as before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetCompaction {
    /// Conversation tokens at which the recap step runs.
    pub threshold_tokens: u64,
    /// The budget the threshold reserves room under: the recap's output never
    /// exceeds `limit_tokens - threshold_tokens`.
    pub limit_tokens: u64,
    /// Replaces the built-in recap instruction; `{max_tokens}` names the recap
    /// length. `None` keeps the built-in one.
    pub recap_instruction: Option<String>,
}

impl ResetCompaction {
    /// A reset at `threshold_tokens` with the paper's 4:3 limit.
    #[must_use]
    pub fn at(threshold_tokens: u64) -> Self {
        Self {
            threshold_tokens,
            limit_tokens: default_reset_limit(threshold_tokens),
            recap_instruction: None,
        }
    }

    /// The recap's output budget: `summary_tokens` or
    /// [`RESET_RECAP_TOKENS_DEFAULT`], never above the reserve.
    #[must_use]
    pub fn recap_tokens(&self, summary_tokens: Option<u32>) -> u32 {
        let reserve = self.limit_tokens.saturating_sub(self.threshold_tokens);
        let wanted = summary_tokens.unwrap_or(RESET_RECAP_TOKENS_DEFAULT);
        u32::try_from(reserve.min(u64::from(wanted))).unwrap_or(wanted)
    }

    /// Threshold in range and `limit_tokens` at least the reserve above it.
    ///
    /// # Errors
    /// The first field outside its range.
    pub fn validate(&self) -> Result<(), CompactionPolicyError> {
        let error =
            |field: &'static str, reason: String| Err(CompactionPolicyError { field, reason });
        if !(RESET_THRESHOLD_MIN..=RESET_THRESHOLD_MAX).contains(&self.threshold_tokens) {
            return error(
                "reset_threshold_tokens",
                format!(
                    "{} is outside {RESET_THRESHOLD_MIN}..={RESET_THRESHOLD_MAX}",
                    self.threshold_tokens
                ),
            );
        }
        if self.limit_tokens
            < self
                .threshold_tokens
                .saturating_add(RESET_RECAP_RESERVE_MIN)
        {
            return error(
                "reset_limit_tokens",
                format!(
                    "{} must be at least threshold {} + {RESET_RECAP_RESERVE_MIN}",
                    self.limit_tokens, self.threshold_tokens
                ),
            );
        }
        if let Some(text) = &self.recap_instruction
            && (text.trim().is_empty() || text.len() > SUMMARY_INSTRUCTION_MAX_BYTES)
        {
            return error(
                "reset_recap_instruction",
                format!("must be 1..={SUMMARY_INSTRUCTION_MAX_BYTES} bytes and not blank"),
            );
        }
        Ok(())
    }
}

/// The paper's limit for a threshold: four thirds of it (48K/36K, 32K/24K),
/// at least the minimum reserve above it.
#[must_use]
pub fn default_reset_limit(threshold_tokens: u64) -> u64 {
    threshold_tokens
        .saturating_add(threshold_tokens / 3)
        .max(threshold_tokens.saturating_add(RESET_RECAP_RESERVE_MIN))
}

/// #7960: share of the Tier 1 trigger, in percent, at which an eviction pass fires.
pub const EVICT_TRIGGER_PERCENT: u64 = 60;
/// #7960: share of the Tier 1 trigger an eviction pass clears down to.
pub const EVICT_FLOOR_PERCENT: u64 = 35;
/// #7960: tool results kept verbatim, newest first.
pub const EVICT_KEEP_RECENT_RESULTS: usize = 6;
/// #7960: a result shorter than this many characters is never evicted.
pub const EVICT_MIN_RESULT_CHARS: usize = 1_200;
/// #7960: a pass that would clear fewer tokens than this changes nothing.
pub const EVICT_MIN_CLEAR_TOKENS: u64 = 2_000;

/// #7960: the opt-in `evict` pass that stubs the oldest large tool results ahead of Tier 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvictToolResults {
    pub keep_recent_results: usize,
    pub min_result_chars: usize,
    pub min_clear_tokens: u64,
}

impl Default for EvictToolResults {
    fn default() -> Self {
        Self {
            keep_recent_results: EVICT_KEEP_RECENT_RESULTS,
            min_result_chars: EVICT_MIN_RESULT_CHARS,
            min_clear_tokens: EVICT_MIN_CLEAR_TOKENS,
        }
    }
}

/// A rejected field and why. `field` is the policy field name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionPolicyError {
    pub field: &'static str,
    pub reason: String,
}

impl std::fmt::Display for CompactionPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "compaction.{}: {}", self.field, self.reason)
    }
}

impl std::error::Error for CompactionPolicyError {}

/// What one Harness loop compacts with. `Default` is today's behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionPolicy {
    /// History length (system prompt included) that triggers compaction.
    pub message_trigger: usize,
    /// Conversation messages kept verbatim after the summary.
    pub keep_recent: usize,
    /// Percent of the model window at which compaction fires.
    pub window_percent: u32,
    /// Output budget of the summary call; `None` derives it from the threshold.
    pub summary_tokens: Option<u32>,
    /// Replaces the built-in summary instruction; `None` keeps it.
    pub summary_instruction: Option<String>,
    /// #7487: the opt-in `reset` mode; `None` (the default) is summary mode.
    /// Tier 1 stays the backstop and the fallback of a failed recap.
    pub reset: Option<ResetCompaction>,
    /// #7960: the opt-in eviction pass ahead of Tier 1; `None` (the default) keeps every result.
    pub evict: Option<EvictToolResults>,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            message_trigger: DEFAULT_MESSAGE_TRIGGER,
            keep_recent: DEFAULT_KEEP_RECENT,
            window_percent: DEFAULT_WINDOW_PERCENT,
            summary_tokens: None,
            summary_instruction: None,
            reset: None,
            evict: None,
        }
    }
}

impl CompactionPolicy {
    #[must_use]
    pub fn with_evict(mut self, evict: bool) -> Self {
        self.evict = evict.then(EvictToolResults::default);
        self
    }

    /// This policy with `reset` when it has none of its own (#7487): a run
    /// overlay's reset wins over the operator's per-family one.
    #[must_use]
    pub fn with_default_reset(mut self, reset: Option<ResetCompaction>) -> Self {
        if self.reset.is_none() {
            self.reset = reset;
        }
        self
    }

    /// Live-context size at which Tier 1 compaction fires: `window_percent` of the
    /// model's window, or the absolute budget when that is lower.
    #[must_use]
    pub fn threshold_tokens(&self, token_limit: u64, budget_tokens: Option<u64>) -> u64 {
        let window = (token_limit as f32 * (self.window_percent as f32 / 100.0)) as u64;
        budget_tokens.map_or(window, |budget| window.min(budget))
    }

    /// Every field in its range and `keep_recent` below `message_trigger`.
    ///
    /// # Errors
    /// The first field outside its range.
    pub fn validate(&self) -> Result<(), CompactionPolicyError> {
        let range = |field: &'static str, ok: bool, detail: String| {
            if ok {
                Ok(())
            } else {
                Err(CompactionPolicyError {
                    field,
                    reason: detail,
                })
            }
        };
        range(
            "message_trigger",
            (MESSAGE_TRIGGER_MIN..=MESSAGE_TRIGGER_MAX).contains(&self.message_trigger),
            format!(
                "{} is outside {MESSAGE_TRIGGER_MIN}..={MESSAGE_TRIGGER_MAX}",
                self.message_trigger
            ),
        )?;
        range(
            "keep_recent",
            (KEEP_RECENT_MIN..=KEEP_RECENT_MAX).contains(&self.keep_recent),
            format!(
                "{} is outside {KEEP_RECENT_MIN}..={KEEP_RECENT_MAX}",
                self.keep_recent
            ),
        )?;
        range(
            "keep_recent",
            self.keep_recent < self.message_trigger,
            format!(
                "{} must be below message_trigger {}",
                self.keep_recent, self.message_trigger
            ),
        )?;
        range(
            "window_percent",
            (WINDOW_PERCENT_MIN..=WINDOW_PERCENT_MAX).contains(&self.window_percent),
            format!(
                "{} is outside {WINDOW_PERCENT_MIN}..={WINDOW_PERCENT_MAX}",
                self.window_percent
            ),
        )?;
        if let Some(tokens) = self.summary_tokens {
            range(
                "summary_tokens",
                (SUMMARY_TOKENS_MIN..=SUMMARY_TOKENS_MAX).contains(&tokens),
                format!("{tokens} is outside {SUMMARY_TOKENS_MIN}..={SUMMARY_TOKENS_MAX}"),
            )?;
        }
        if let Some(text) = &self.summary_instruction {
            range(
                "summary_instruction",
                !text.trim().is_empty() && text.len() <= SUMMARY_INSTRUCTION_MAX_BYTES,
                format!("must be 1..={SUMMARY_INSTRUCTION_MAX_BYTES} bytes and not blank"),
            )?;
        }
        if let Some(reset) = &self.reset {
            reset.validate()?;
        }
        Ok(())
    }
}

/// The fields a bench overlay sets; every field optional, an unset one keeps the
/// default. Validated values only (the overlay resolves them).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionOverlay {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_trigger: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_recent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_instruction: Option<String>,
    /// #7487: setting it switches the run to the `reset` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_threshold_tokens: Option<u64>,
    /// Defaults to [`default_reset_limit`] of the threshold; only with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_limit_tokens: Option<u64>,
    /// Replaces the built-in recap instruction; only with the threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_recap_instruction: Option<String>,
}

impl CompactionOverlay {
    /// A reset field set without `reset_threshold_tokens` (#7487), by name.
    #[must_use]
    pub fn orphan_reset_field(&self) -> Option<&'static str> {
        if self.reset_threshold_tokens.is_some() {
            None
        } else if self.reset_limit_tokens.is_some() {
            Some("reset_limit_tokens")
        } else if self.reset_recap_instruction.is_some() {
            Some("reset_recap_instruction")
        } else {
            None
        }
    }

    /// Whether the overlay sets nothing, so it is no difference from no overlay.
    #[must_use]
    pub fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    /// The default policy with this overlay's values on top.
    #[must_use]
    pub fn policy(&self) -> CompactionPolicy {
        let default = CompactionPolicy::default();
        CompactionPolicy {
            message_trigger: self.message_trigger.unwrap_or(default.message_trigger),
            keep_recent: self.keep_recent.unwrap_or(default.keep_recent),
            window_percent: self.window_percent.unwrap_or(default.window_percent),
            summary_tokens: self.summary_tokens.or(default.summary_tokens),
            summary_instruction: self
                .summary_instruction
                .clone()
                .or(default.summary_instruction),
            reset: self
                .reset_threshold_tokens
                .map(|threshold_tokens| ResetCompaction {
                    threshold_tokens,
                    limit_tokens: self
                        .reset_limit_tokens
                        .unwrap_or_else(|| default_reset_limit(threshold_tokens)),
                    recap_instruction: self.reset_recap_instruction.clone(),
                }),
            evict: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_policy_is_valid_and_keeps_the_pre_policy_values() {
        let policy = CompactionPolicy::default();
        assert_eq!(policy.validate(), Ok(()));
        assert_eq!(policy.message_trigger, 180);
        assert_eq!(policy.keep_recent, 20);
        assert_eq!(policy.window_percent, 75);
        assert_eq!(policy.summary_tokens, None);
        assert_eq!(policy.summary_instruction, None);
        // 75% of the window, or the budget when lower: the pre-policy rule.
        assert_eq!(policy.threshold_tokens(200_000, None), 150_000);
        assert_eq!(policy.threshold_tokens(200_000, Some(96_000)), 96_000);
        assert_eq!(policy.threshold_tokens(200_000, Some(400_000)), 150_000);
    }

    #[test]
    fn an_unset_overlay_is_the_default_policy() {
        let overlay = CompactionOverlay::default();
        assert!(overlay.is_unset());
        assert_eq!(overlay.policy(), CompactionPolicy::default());
    }

    #[test]
    fn a_set_overlay_layers_on_the_default() {
        let overlay = CompactionOverlay {
            keep_recent: Some(8),
            window_percent: Some(50),
            summary_instruction: Some("Be brief.".into()),
            ..CompactionOverlay::default()
        };
        assert!(!overlay.is_unset());
        let policy = overlay.policy();
        assert_eq!(policy.keep_recent, 8);
        assert_eq!(policy.window_percent, 50);
        assert_eq!(policy.message_trigger, DEFAULT_MESSAGE_TRIGGER);
        assert_eq!(policy.summary_instruction.as_deref(), Some("Be brief."));
        assert_eq!(policy.threshold_tokens(200_000, None), 100_000);
    }

    #[test]
    fn out_of_range_fields_are_named() {
        let bad = |edit: &dyn Fn(&mut CompactionPolicy)| {
            let mut policy = CompactionPolicy::default();
            edit(&mut policy);
            policy.validate().expect_err("refused").field
        };
        assert_eq!(bad(&|p| p.message_trigger = 39), "message_trigger");
        assert_eq!(bad(&|p| p.message_trigger = 1001), "message_trigger");
        assert_eq!(bad(&|p| p.keep_recent = 3), "keep_recent");
        assert_eq!(bad(&|p| p.keep_recent = 101), "keep_recent");
        assert_eq!(bad(&|p| p.window_percent = 24), "window_percent");
        assert_eq!(bad(&|p| p.window_percent = 96), "window_percent");
        assert_eq!(bad(&|p| p.summary_tokens = Some(499)), "summary_tokens");
        assert_eq!(bad(&|p| p.summary_tokens = Some(16_001)), "summary_tokens");
        assert_eq!(
            bad(&|p| p.summary_instruction = Some("  ".into())),
            "summary_instruction"
        );
        assert_eq!(
            bad(&|p| p.summary_instruction = Some("x".repeat(4097))),
            "summary_instruction"
        );
        // keep_recent must leave something to summarize.
        assert_eq!(
            bad(&|p| {
                p.message_trigger = 40;
                p.keep_recent = 40;
            }),
            "keep_recent"
        );
    }

    /// #7487: the reset mode is off by default, takes the paper's 4:3 limit
    /// when only the threshold is set, and validates its fields.
    #[test]
    fn the_reset_mode_is_opt_in_and_validated() {
        assert_eq!(CompactionPolicy::default().reset, None);
        assert_eq!(CompactionOverlay::default().policy().reset, None);
        let overlay = CompactionOverlay {
            reset_threshold_tokens: Some(24_000),
            ..CompactionOverlay::default()
        };
        let policy = overlay.policy();
        assert_eq!(
            policy.reset,
            Some(ResetCompaction {
                threshold_tokens: 24_000,
                limit_tokens: 32_000,
                recap_instruction: None,
            })
        );
        assert_eq!(policy.validate(), Ok(()));
        assert_eq!(ResetCompaction::at(36_000).limit_tokens, 48_000);
        // The minimum reserve wins over a third of a small threshold.
        assert_eq!(ResetCompaction::at(9_000).limit_tokens, 13_000);
        // The recap budget never exceeds the reserve.
        assert_eq!(ResetCompaction::at(12_000).recap_tokens(None), 4_000);
        assert_eq!(
            ResetCompaction::at(36_000).recap_tokens(Some(16_000)),
            12_000
        );

        let bad = |reset: ResetCompaction| {
            CompactionPolicy {
                reset: Some(reset),
                ..CompactionPolicy::default()
            }
            .validate()
            .unwrap_err()
            .field
        };
        assert_eq!(bad(ResetCompaction::at(7_999)), "reset_threshold_tokens");
        assert_eq!(
            bad(ResetCompaction {
                limit_tokens: 27_999,
                ..ResetCompaction::at(24_000)
            }),
            "reset_limit_tokens"
        );
        assert_eq!(
            bad(ResetCompaction {
                recap_instruction: Some(" ".into()),
                ..ResetCompaction::at(24_000)
            }),
            "reset_recap_instruction"
        );
        assert_eq!(
            CompactionOverlay {
                reset_limit_tokens: Some(40_000),
                ..CompactionOverlay::default()
            }
            .orphan_reset_field(),
            Some("reset_limit_tokens")
        );
        // A run overlay's reset wins over the operator's.
        let operator = Some(ResetCompaction::at(36_000));
        assert_eq!(
            policy.clone().with_default_reset(operator.clone()).reset,
            policy.reset
        );
        assert_eq!(
            CompactionPolicy::default()
                .with_default_reset(operator.clone())
                .reset,
            operator
        );
    }
}
