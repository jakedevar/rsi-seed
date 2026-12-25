//! #8753: a session named by hand: a to-do text token or the `:goto` prefix lookup.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::agent_id_ref::{IdRef, classify_id_ref};

pub const SESSION_REFS_MAX: usize = 32;

const UUID_HYPHENS: [usize; 4] = [8, 13, 18, 23];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveSessionIdPrefixRequestV1 {
    pub id_prefix: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveSessionIdPrefixResultV1 {
    pub session_ids: Vec<Uuid>,
    #[serde(default)]
    pub truncated: bool,
}

#[must_use]
pub fn session_refs_in(text: &str) -> Vec<IdRef> {
    let in_word = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    let mut refs = Vec::new();
    let mut before = None;
    let mut rest = text;
    while let Some(start) = rest.find(in_word) {
        if start > 0 {
            before = rest[..start].chars().next_back();
        }
        let word_end = rest[start..]
            .find(|c| !in_word(c))
            .map_or(rest.len(), |len| start + len);
        let word = rest[start..word_end].trim_matches('-');
        let in_path = before == Some('/');
        before = rest[start..word_end].chars().next_back();
        rest = &rest[word_end..];
        if in_path || !hyphens_fit_a_uuid(word) {
            continue;
        }
        let found = classify_id_ref(word);
        if matches!(found, IdRef::Full(_) | IdRef::Prefix(_)) && !refs.contains(&found) {
            refs.push(found);
            if refs.len() == SESSION_REFS_MAX {
                break;
            }
        }
    }
    refs
}

fn hyphens_fit_a_uuid(word: &str) -> bool {
    !word.contains('-')
        || word
            .bytes()
            .enumerate()
            .all(|(at, byte)| (byte == b'-') == UUID_HYPHENS.contains(&at))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "32acf9de-1111-4222-8333-444455556666";

    fn prefix(hex: &str) -> IdRef {
        IdRef::Prefix(hex.to_string())
    }

    fn full() -> IdRef {
        IdRef::Full(Uuid::parse_str(FULL).unwrap())
    }

    #[test]
    fn full_ids_and_prefixes_are_read_out_of_prose() {
        assert_eq!(
            session_refs_in(&format!("select the session with this id: {FULL}.")),
            vec![full()]
        );
        assert_eq!(
            session_refs_in("session:32ACF9DE and (5197deb6-95ee), then `ab8e2a64`"),
            vec![
                prefix("32acf9de"),
                prefix("5197deb695ee"),
                prefix("ab8e2a64")
            ]
        );
        assert_eq!(
            session_refs_in("32acf9de, again 32acf9de"),
            vec![prefix("32acf9de")]
        );
    }

    #[test]
    fn dates_short_words_and_paths_are_not_names() {
        for text in [
            "on 2026-12-23 at 05:40",
            "seed/32acf9de-1111-4222-8333-444455556666",
            "cd /home/u/.rsi/sandboxes/32acf9de-1111-4222-8333-444455556666",
            "job_32acf9de and 32acf9de_log",
            "deadbee is seven, facade is a word",
            "commit d1062f01e6d1062f01e6d1062f01e6d1062f01e6",
        ] {
            assert_eq!(session_refs_in(text), Vec::new(), "{text}");
        }
    }
}
