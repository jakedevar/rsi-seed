//! #7515: the operator switch of the `recall` tool in Harness sessions.
//! #7515: the text of `harness_skills_families`, in effect only with `harness_compaction_reset`.

pub use crate::harness_skills::{ALL, FAMILIES, enabled_for, normalize};

pub const FIELD: &str = "harness_recall_families";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_reads_the_family_names_of_the_skills_switch() {
        assert_eq!(
            normalize(" Deep_Seek, anthropic ").unwrap(),
            "anthropic,deep_seek"
        );
        assert!(normalize("recall").is_err());
        assert!(enabled_for("anthropic,deep_seek", "deep_seek"));
        assert!(enabled_for(ALL, FAMILIES[0]));
        assert!(!enabled_for("", "deep_seek"));
    }
}
