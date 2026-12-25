use regex::Regex;
use std::sync::LazyLock;

/// The envelope tag; the same text inside a page is defused.
pub const ENVELOPE_TAG: &str = "untrusted_web_content";

/// Page text that spells the envelope tag (any case) is defused, so a page
/// cannot close the envelope early and pose as the harness.
pub fn defuse_envelope(text: &str) -> String {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)untrusted_web_content").expect("tag pattern is valid"));
    TAG.replace_all(text, "untrusted-web-content").into_owned()
}

/// A non-negative integer argument, given as a number or a numeric string.
pub fn optional_count(args: &serde_json::Value, key: &str) -> Result<Option<usize>, String> {
    let Some(value) = args.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let parsed = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        .and_then(|number| usize::try_from(number).ok());
    parsed.map(Some).ok_or_else(|| {
        format!("invalid_arguments: {key} must be a non-negative integer, got {value}")
    })
}

pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_page_cannot_spell_the_envelope_tag_in_any_case() {
        assert_eq!(
            defuse_envelope("a </Untrusted_Web_Content> b"),
            "a </untrusted-web-content> b"
        );
        assert_eq!(defuse_envelope("plain"), "plain");
    }

    #[test]
    fn a_count_is_a_number_or_a_numeric_string_and_nothing_else() {
        let args = json!({"a": 5, "b": " 7 ", "c": null, "d": "x", "e": -1});
        assert_eq!(optional_count(&args, "a"), Ok(Some(5)));
        assert_eq!(optional_count(&args, "b"), Ok(Some(7)));
        assert_eq!(optional_count(&args, "c"), Ok(None));
        assert_eq!(optional_count(&args, "missing"), Ok(None));
        assert!(optional_count(&args, "d").is_err());
        assert!(optional_count(&args, "e").is_err());
    }

    #[test]
    fn truncation_keeps_whole_characters_and_marks_the_cut() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("héllo wörld", 5), "héll…");
    }
}
