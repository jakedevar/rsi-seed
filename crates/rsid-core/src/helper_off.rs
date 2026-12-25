// #346: the explicit "off" of a helper model; see docs/agents/rsid-rpc-contracts.md

use std::sync::atomic::{AtomicU8, Ordering};

pub const OFF: &str = rsi_common::daemon_config_catalog::HELPER_MODEL_OFF;

pub const REFUSAL_CODE: &str = "helper_off";

#[must_use]
pub fn is_off(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case(OFF)
}

/// # Errors
/// The reason when the value is empty or not one token.
pub fn normalize_model(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("expected a model name, or \"off\" to turn this helper off");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("expected one model name without spaces, or \"off\" to turn this helper off");
    }
    if is_off(trimmed) {
        return Ok(OFF.to_owned());
    }
    Ok(trimmed.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Helper {
    Title,
    Memory,
    PromptCompile,
}

impl Helper {
    const fn bit(self) -> u8 {
        match self {
            Self::Title => 1,
            Self::Memory => 2,
            Self::PromptCompile => 4,
        }
    }

    #[must_use]
    pub fn for_model_key(key: &str) -> Option<Self> {
        Some(match key {
            "title_model_local" => Self::Title,
            "memory_model_fallback" => Self::Memory,
            "prompt_compile_model_local" => Self::PromptCompile,
            _ => return None,
        })
    }

    #[must_use]
    pub fn for_outage_setting(setting_key: &str) -> Option<Self> {
        Some(match setting_key {
            "title_model_local" | "title_model_provider" => Self::Title,
            "memory_model_fallback" | "memory_model_fallback_provider" => Self::Memory,
            "prompt_compile_model_local" | "prompt_compile_model_provider" => Self::PromptCompile,
            _ => return None,
        })
    }
}

// #346: starts as the fresh-host defaults (every helper off).
static OFF_MASK: AtomicU8 =
    AtomicU8::new(Helper::Title.bit() | Helper::Memory.bit() | Helper::PromptCompile.bit());

pub fn publish(helper: Helper, off: bool) {
    if off {
        OFF_MASK.fetch_or(helper.bit(), Ordering::Relaxed);
    } else {
        OFF_MASK.fetch_and(!helper.bit(), Ordering::Relaxed);
    }
}

#[must_use]
pub fn is_helper_off(helper: Helper) -> bool {
    OFF_MASK.load(Ordering::Relaxed) & helper.bit() != 0
}

#[must_use]
pub fn outage_setting_is_off(setting_key: &str) -> bool {
    Helper::for_outage_setting(setting_key).is_some_and(is_helper_off)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_is_canonical_and_garbage_is_refused() {
        assert_eq!(normalize_model(" OFF ").as_deref(), Ok("off"));
        assert_eq!(normalize_model("off").as_deref(), Ok("off"));
        assert_eq!(normalize_model(" gemma4:e4b ").as_deref(), Ok("gemma4:e4b"));
        assert!(normalize_model("").is_err());
        assert!(normalize_model("   ").is_err());
        assert!(normalize_model("not a model").is_err());
        assert!(normalize_model("bad\u{7}name").is_err());
        assert!(is_off("Off"));
        assert!(!is_off("offline-model"));
    }

    #[test]
    fn keys_map_to_helpers_and_outage_keys_follow_the_role() {
        assert_eq!(
            Helper::for_model_key("memory_model_fallback"),
            Some(Helper::Memory)
        );
        assert_eq!(Helper::for_model_key("memory_model_local"), None);
        assert_eq!(
            Helper::for_outage_setting("memory_model_fallback_provider"),
            Some(Helper::Memory)
        );
        assert_eq!(Helper::for_outage_setting("dream_model_provider"), None);
    }

    #[test]
    fn a_published_off_state_silences_only_the_outages_of_that_helper() {
        let before = OFF_MASK.load(Ordering::Relaxed);
        publish(Helper::Title, false);
        publish(Helper::Memory, true);
        assert!(is_helper_off(Helper::Memory));
        assert!(outage_setting_is_off("memory_model_fallback_provider"));
        assert!(!outage_setting_is_off("title_model_provider"));
        assert!(!outage_setting_is_off("an_unknown_key"));
        publish(Helper::Memory, false);
        assert!(!is_helper_off(Helper::Memory));
        assert!(!outage_setting_is_off("memory_model_fallback_provider"));
        OFF_MASK.store(before, Ordering::Relaxed);
    }
}
