//! Which models of a picker list are "current" and which are "deprecated"
//! (#6584).
//!
//! Every model picker (the new-session modal, Settings ▸ Model Roles, ...)
//! shows the current models first and every other available model under a
//! "Deprecated Models" group. Nothing is removed and every model stays
//! selectable; the group only orders and labels the list.
//!
//! # The rule
//!
//! Decided from the ids in the list, never from hardcoded model names. The
//! catalogs carry no release dates and the model-control registry marks
//! call-sites, not models, so the ordering the ids themselves carry is the
//! data: the generation (version) number.
//!
//! 1. An id splits into a *family* and a *generation*. The family is the
//!    letters-only words before the first version number (`claude-opus` in
//!    `claude-opus-4-5`, `gpt` in `gpt-6-sol`, `openai/gpt` in
//!    `openai/gpt-5.2`, `qwen` in `qwen3.6:35b-a3b`); the generation is the
//!    run of version numbers that follows (`4.5`, `6`, `3.6`). A trailing
//!    date stamp (`-20251001`), a context tag (`[1m]`), an Ollama size tag
//!    (`:35b-a3b`) and words after the version (`-sol`, `-high`) are not part
//!    of the generation.
//! 2. Within one list (one provider) the *current* generation of a family is
//!    its highest generation; every model of that family at that generation
//!    is current (so `gemini-4-neon-low`, `-medium` and `-high` all are).
//!    Older generations of the family are deprecated.
//! 3. A model the rule cannot place (no version number: `opus`, `sonnet`,
//!    `gpt-oss-120b-medium`, a custom provider's own name) is current. The
//!    rule never hides a model it does not understand.
//!
//! A family is the words *before* the version, so a family is a brand plus a
//! tier only where the vendor writes the tier first (`claude-opus-4-5`).
//! Where the tier follows the number (`gemini-3-pro`) the family is the whole
//! brand: a tier that trails the brand's newest generation lands in the
//! Deprecated group, still selectable.
//!
//! Lists are per provider: a picker passes one provider's models, so
//! "per provider and family" falls out of calling this once per list.

use std::collections::HashMap;

/// A model id's family and generation (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelGeneration {
    /// Lowercase letters-only words before the first version number, joined
    /// with `-` (a routed vendor path such as `openai/` is kept).
    pub family: String,
    /// The version numbers in order of significance (`4-5` is `[4, 5]`).
    pub version: Vec<u64>,
}

impl ModelGeneration {
    /// Version order: missing trailing parts count as zero (`5` equals `5.0`
    /// and is older than `5.5`).
    fn cmp_version(&self, other: &Self) -> std::cmp::Ordering {
        let len = self.version.len().max(other.version.len());
        (0..len)
            .map(|i| {
                let a = self.version.get(i).copied().unwrap_or(0);
                let b = other.version.get(i).copied().unwrap_or(0);
                a.cmp(&b)
            })
            .find(|ordering| ordering.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal)
    }
}

/// A date stamp (`20251001`) is a release date, not a version number.
const DATE_STAMP_DIGITS: usize = 6;

/// Splits an id into its family and generation, or `None` when it carries no
/// version number (the rule cannot place it).
#[must_use]
pub fn parse_model_generation(model_id: &str) -> Option<ModelGeneration> {
    let lower = model_id.to_lowercase();
    // `[1m]` context tags and `:35b-a3b` / `:free` / `:0` tags are variants.
    let head = lower.split(['[', ':']).next().unwrap_or("");
    let tokens = tokenize(head);
    let mut family: Vec<String> = Vec::new();
    let mut version: Vec<u64> = Vec::new();
    for token in &tokens {
        if is_version_token(token) {
            // A date stamp neither extends nor ends the version run.
            if !(token.chars().all(|c| c.is_ascii_digit()) && token.len() >= DATE_STAMP_DIGITS) {
                version.extend(token.split('.').filter_map(|part| part.parse::<u64>().ok()));
            }
            continue;
        }
        if !version.is_empty() {
            // A word after the version ends the run: `-sol`, `-high`, `-v1`.
            break;
        }
        family.push(token.clone());
    }
    if version.is_empty() {
        return None;
    }
    Some(ModelGeneration {
        family: family.join("-"),
        version,
    })
}

/// Words of an id: split on separators (`.` only when it is not a decimal
/// point), and `gemma4` / `qwen3.6` into `gemma` + `4` / `3.6`. A token such
/// as `e4b`, `35b` or `4o` stays whole: it is a size or a variant, not a
/// version.
fn tokenize(head: &str) -> Vec<String> {
    let chars: Vec<char> = head.chars().collect();
    let mut raw: Vec<String> = Vec::new();
    let mut current = String::new();
    for (i, c) in chars.iter().enumerate() {
        let decimal_point = *c == '.'
            && i > 0
            && chars[i - 1].is_ascii_digit()
            && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        if c.is_alphanumeric() || decimal_point {
            current.push(*c);
        } else if *c == '/' {
            // Keep the routed vendor in the family: `openai/gpt`.
            if !current.is_empty() {
                raw.push(std::mem::take(&mut current));
            }
            raw.push("/".to_string());
        } else if !current.is_empty() {
            raw.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        raw.push(current);
    }
    raw.into_iter()
        .filter(|token| token != "/")
        .flat_map(split_letters_then_version)
        .collect()
}

/// `gemma4` → `gemma`, `4`; `qwen3.6` → `qwen`, `3.6`; anything else whole.
fn split_letters_then_version(token: String) -> Vec<String> {
    let letters = token.chars().take_while(|c| c.is_alphabetic()).count();
    let rest = &token[token
        .char_indices()
        .nth(letters)
        .map_or(token.len(), |(index, _)| index)..];
    if letters > 0 && is_version_token(rest) {
        vec![
            token[..token.len() - rest.len()].to_string(),
            rest.to_string(),
        ]
    } else {
        vec![token]
    }
}

/// Digits with optional single decimal points (`4`, `5.5`, `20251001`).
fn is_version_token(token: &str) -> bool {
    !token.is_empty()
        && token.chars().next().is_some_and(|c| c.is_ascii_digit())
        && token.chars().all(|c| c.is_ascii_digit() || c == '.')
        && !token.ends_with('.')
}

/// For each id (one provider's list, in order): `true` when it is deprecated,
/// `false` when it is current (including every id the rule cannot place).
#[must_use]
pub fn deprecated_model_flags<S: AsRef<str>>(model_ids: &[S]) -> Vec<bool> {
    let parsed: Vec<Option<ModelGeneration>> = model_ids
        .iter()
        .map(|id| parse_model_generation(id.as_ref()))
        .collect();
    let mut newest: HashMap<&str, &ModelGeneration> = HashMap::new();
    for generation in parsed.iter().flatten() {
        newest
            .entry(generation.family.as_str())
            .and_modify(|best| {
                if generation.cmp_version(best).is_gt() {
                    *best = generation;
                }
            })
            .or_insert(generation);
    }
    parsed
        .iter()
        .map(|generation| {
            generation.as_ref().is_some_and(|generation| {
                newest
                    .get(generation.family.as_str())
                    .is_some_and(|best| generation.cmp_version(best).is_lt())
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(ids: &[&str]) -> Vec<bool> {
        deprecated_model_flags(ids)
    }

    #[test]
    fn a_family_with_three_generations_keeps_only_the_newest_current() {
        // Order in the list does not matter: the newest is found by version.
        let ids = ["claude-opus-4-5", "claude-opus-5-5", "claude-opus-4-8"];
        assert_eq!(flags(&ids), vec![true, false, true]);
    }

    #[test]
    fn families_are_independent_and_dated_ids_parse() {
        let ids = [
            "claude-fable-5-1",
            "claude-opus-5-5",
            "claude-opus-4-8",
            "claude-sonnet-5",
            "claude-haiku-4-5-20251001",
        ];
        assert_eq!(flags(&ids), vec![false, false, true, false, false]);
    }

    #[test]
    fn a_decimal_generation_beats_an_older_integer_one() {
        let ids = ["gpt-6-sol", "gpt-6-luna", "gpt-5.5", "gpt-5.2"];
        assert_eq!(flags(&ids), vec![false, false, true, true]);
        let ids = [
            "gemini-3.8-flash-low",
            "gemini-4-neon-high",
            "gemini-4-argon-low",
        ];
        assert_eq!(flags(&ids), vec![true, false, false]);
    }

    #[test]
    fn ollama_tags_and_routed_vendors_do_not_split_a_family() {
        let ids = ["qwen3.6:35b-a3b", "qwen3.6:27b", "gemma4:12b", "gemma4:e4b"];
        assert_eq!(flags(&ids), vec![false; 4]);
        let ids = [
            "openai/gpt-5.2",
            "openai/gpt-5.5:free",
            "anthropic/claude-opus-4-5",
        ];
        assert_eq!(flags(&ids), vec![true, false, false]);
    }

    #[test]
    fn a_model_the_rule_cannot_place_stays_current() {
        let ids = [
            "opus",
            "sonnet",
            "gpt-oss-120b-medium",
            "my-local-model",
            "claude-sonnet-5",
        ];
        assert_eq!(flags(&ids), vec![false; 5]);
        assert!(parse_model_generation("gpt-oss-120b-medium").is_none());
        assert_eq!(deprecated_model_flags::<&str>(&[]), Vec::<bool>::new());
    }

    #[test]
    fn a_context_tag_is_not_part_of_the_generation() {
        let parsed = parse_model_generation("claude-sonnet-5-5[1m]").unwrap();
        assert_eq!(parsed.family, "claude-sonnet");
        assert_eq!(parsed.version, vec![5, 5]);
        assert_eq!(
            flags(&["claude-sonnet-5", "claude-sonnet-5-5[1m]"]),
            vec![true, false]
        );
    }
}
