//! #7706: a gate whose diff lies wholly in a non-runtime tree runs its static guards only.

pub const NON_RUNTIME_TREES: &[&str] = &["thoughts/"];

pub const LINE_PREFIX: &str = "docs_fast_path";

pub const RUNTIME_INPUTS_TABLE: &str = "tools/test-runtime-inputs.json";

pub fn in_non_runtime_tree(path: &str) -> bool {
    NON_RUNTIME_TREES
        .iter()
        .any(|tree| path.strip_prefix(tree).is_some_and(|rest| !rest.is_empty()))
}

pub fn only_non_runtime_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    let mut any = false;
    for path in paths {
        if !in_non_runtime_tree(path) {
            return false;
        }
        any = true;
    }
    any
}

pub fn runtime_input_covers(input: &str, path: &str) -> bool {
    input == "*"
        || input == path
        || input.ends_with('/') && path.starts_with(input)
        || input == "@fixtures" && path.split('/').any(|p| matches!(p, "fixture" | "fixtures"))
}

pub fn declared_runtime_inputs<'a>(
    table: Option<&str>,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>, String> {
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    let parsed: serde_json::Value =
        serde_json::from_str(table).map_err(|error| format!("{RUNTIME_INPUTS_TABLE}: {error}"))?;
    let readers = parsed
        .get("readers")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("{RUNTIME_INPUTS_TABLE}: no readers object"))?;
    let mut inputs = Vec::new();
    for declared in readers.values() {
        let declared = declared
            .as_array()
            .ok_or_else(|| format!("{RUNTIME_INPUTS_TABLE}: a reader's inputs are not a list"))?;
        for input in declared {
            let input = input
                .as_str()
                .ok_or_else(|| format!("{RUNTIME_INPUTS_TABLE}: an input is not a string"))?;
            if input != "*" {
                inputs.push(input);
            }
        }
    }
    Ok(paths
        .into_iter()
        .filter(|path| inputs.iter().any(|input| runtime_input_covers(input, path)))
        .map(str::to_owned)
        .collect())
}

pub const DOCS_TURN_ARG: &str = "--docs-turn";

pub const DOCS_TURN_LINE_PREFIX: &str = "docs_turn";

pub const DOCS_TURN_INVALIDATED: &str = "docs_turn=invalidated";

pub fn docs_turn_eligible(changed: &[String], table: Option<&str>) -> bool {
    only_non_runtime_paths(changed.iter().map(String::as_str))
        && declared_runtime_inputs(table, changed.iter().map(String::as_str))
            .is_ok_and(|declared| declared.is_empty())
}

pub const DOCS_TURN_PASSED_ARG: &str = "--docs-turn-passed";

pub const CANARY_REGISTRY_ENV: &str = "SEED_ROLLING_CANARY_DIR";

pub fn touches_non_runtime_tree<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    paths.into_iter().any(|path| {
        let top = path.split('/').next().unwrap_or(path);
        !top.is_ascii()
            || NON_RUNTIME_TREES
                .iter()
                .any(|tree| top.eq_ignore_ascii_case(tree.trim_end_matches('/')))
    })
}

pub fn canary_registry_root(configured: Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    configured
        .map(std::path::PathBuf::from)
        .or_else(|| Some(crate::identity::home().join("cache/rolling-canary-v1")))
}

pub fn canary_write_pending(root: &std::path::Path) -> bool {
    let entries = match std::fs::read_dir(root.join("pending")) {
        Ok(entries) => entries,
        Err(error) => return error.kind() != std::io::ErrorKind::NotFound,
    };
    entries.into_iter().any(|entry| {
        entry.map_or(true, |entry| {
            entry
                .file_name()
                .to_str()
                .is_none_or(|name| name.ends_with(".json"))
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateShape {
    pub non_runtime_diff: bool,
    pub declared_inputs: usize,
    pub test_filters: usize,
    pub claim_filters: usize,
    pub affected_crates: usize,
    pub provisional: bool,
}

impl GateShape {
    pub fn static_only(&self) -> bool {
        self.non_runtime_diff
            && self.declared_inputs == 0
            && self.test_filters == 0
            && self.claim_filters == 0
            && self.affected_crates == 0
            && !self.provisional
    }

    pub fn line(&self) -> Option<String> {
        self.static_only().then(|| {
            format!(
                "{LINE_PREFIX}=static_only trees={} escape_set=skipped",
                NON_RUNTIME_TREES.join(",")
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(paths: &[&str], test_filters: usize) -> GateShape {
        GateShape {
            non_runtime_diff: only_non_runtime_paths(paths.iter().copied()),
            declared_inputs: 0,
            test_filters,
            claim_filters: 0,
            affected_crates: 0,
            provisional: false,
        }
    }

    #[test]
    fn a_thoughts_only_diff_that_no_reader_names_gates_static_only_7706() {
        let gate = shape(
            &[
                "thoughts/shared/research/7706-fixture/plan.md",
                "thoughts/shared/plans/x.md",
            ],
            0,
        );
        assert!(gate.static_only());
        assert_eq!(
            gate.line().as_deref(),
            Some("docs_fast_path=static_only trees=thoughts/ escape_set=skipped")
        );
    }

    #[test]
    fn a_thoughts_path_a_reader_names_keeps_the_reader_test_7706() {
        let gate = shape(&["thoughts/shared/reference/fixture-input.md"], 1);
        assert!(!gate.static_only());
        assert_eq!(gate.line(), None);
    }

    #[test]
    fn any_path_outside_a_non_runtime_tree_keeps_the_full_gate_7706() {
        for paths in [
            &["docs/reference/2026-09-03-codex-context-capability-acceptance.md"][..],
            &["thoughts/a.md", "docs/keybindings.md"][..],
            &["thoughts/a.md", "crates/rsi/src/lib.rs"][..],
            &["thoughtsx/a.md"][..],
            &["thoughts/"][..],
            &[][..],
        ] {
            assert!(!shape(paths, 0).static_only(), "{paths:?}");
        }
    }

    #[test]
    fn claims_crates_and_provisional_migrations_keep_the_full_gate_7706() {
        let base = shape(&["thoughts/a.md"], 0);
        for gate in [
            GateShape {
                claim_filters: 1,
                ..base
            },
            GateShape {
                affected_crates: 1,
                ..base
            },
            GateShape {
                provisional: true,
                ..base
            },
        ] {
            assert!(!gate.static_only(), "{gate:?}");
        }
    }

    const TABLE: &str = r#"{"version": 1, "readers": {
        "crates/a/src/validator.rs": ["thoughts/shared/reference/fixture-input.md"],
        "crates/a/tests/corpus.rs": ["thoughts/shared/research/"],
        "crates/a/src/opaque.rs": ["*"]
    }}"#;

    #[test]
    fn a_declared_thoughts_input_keeps_the_full_gate_and_an_undeclared_note_does_not_7706() {
        let input = "thoughts/shared/reference/fixture-input.md";
        let declared = declared_runtime_inputs(Some(TABLE), [input]).unwrap();
        assert_eq!(declared, [input]);
        let gate = GateShape {
            declared_inputs: declared.len(),
            ..shape(&[input], 0)
        };
        assert!(!gate.static_only(), "{gate:?}");
        let note = "thoughts/shared/notes/2026-11-24-landing.md";
        assert_eq!(
            declared_runtime_inputs(Some(TABLE), [note]).unwrap(),
            Vec::<String>::new()
        );
        assert!(shape(&[note], 0).static_only());
    }

    #[test]
    fn any_path_under_an_enumerated_corpus_directory_keeps_the_full_gate_7727() {
        for path in [
            "thoughts/shared/research/x.json",
            "thoughts/shared/research/x.md",
            "thoughts/shared/research/fixture-7706.json/README.md",
            "thoughts/shared/research/deep/x.json",
        ] {
            assert_eq!(
                declared_runtime_inputs(Some(TABLE), [path]).unwrap(),
                [path],
                "{path}"
            );
        }
        for path in [
            "thoughts/shared/researchx/x.json",
            "thoughts/shared/plans/x.md",
        ] {
            assert!(
                declared_runtime_inputs(Some(TABLE), [path])
                    .unwrap()
                    .is_empty(),
                "{path}"
            );
        }
        assert!(!runtime_input_covers(
            "thoughts/shared/research/*.json",
            "thoughts/shared/research/x.json"
        ));
    }

    #[test]
    fn an_unreadable_table_is_an_error_and_an_absent_one_declares_nothing_7706() {
        assert!(declared_runtime_inputs(Some("{"), ["thoughts/a.md"]).is_err());
        assert!(
            declared_runtime_inputs(Some(r#"{"readers": {"a.rs": "x"}}"#), ["thoughts/a.md"])
                .is_err()
        );
        assert_eq!(
            declared_runtime_inputs(None, ["thoughts/a.md"]).unwrap(),
            Vec::<String>::new()
        );
    }

    fn owned(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    #[test]
    fn a_docs_turn_takes_only_unread_notes_and_never_a_reader_input_or_code_7942() {
        assert!(docs_turn_eligible(
            &owned(&["thoughts/shared/notes/owner-map.md"]),
            Some(TABLE)
        ));
        for paths in [
            &["thoughts/shared/reference/fixture-input.md"][..],
            &["thoughts/shared/research/x.md"][..],
            &["thoughts/a.md", "crates/example/src/flag.rs"][..],
            &[][..],
        ] {
            assert!(!docs_turn_eligible(&owned(paths), Some(TABLE)), "{paths:?}");
        }
        assert!(!docs_turn_eligible(&owned(&["thoughts/a.md"]), Some("{")));
    }

    #[test]
    fn any_path_in_or_at_a_non_runtime_tree_touches_it_whatever_its_case_7942() {
        for paths in [
            &["crates/a/src/lib.rs", "thoughts/old/b.md"][..],
            &["thoughts"][..],
            &["Thoughts/Team/a.md"][..],
            &["THOUGHTS"][..],
            &["caf\u{e9}/x.md"][..],
        ] {
            assert!(touches_non_runtime_tree(paths.iter().copied()), "{paths:?}");
        }
        for paths in [
            &["crates/a/src/lib.rs", "docs/thoughts/a.md"][..],
            &["thoughtsx/a.md", "thought/a.md"][..],
            &[][..],
        ] {
            assert!(
                !touches_non_runtime_tree(paths.iter().copied()),
                "{paths:?}"
            );
        }
    }

    #[test]
    fn a_queued_or_unreadable_canary_is_a_pending_rolling_write_7942() {
        let root = tempfile::tempdir().unwrap();
        assert!(!canary_write_pending(root.path()));
        let pending = root.path().join("pending");
        std::fs::create_dir_all(&pending).unwrap();
        assert!(!canary_write_pending(root.path()));
        std::fs::write(pending.join("notes.txt"), "x").unwrap();
        assert!(!canary_write_pending(root.path()));
        std::fs::write(pending.join(format!("{}.json", "a".repeat(40))), "{}").unwrap();
        assert!(canary_write_pending(root.path()));
        let file_root = root.path().join("not-a-dir");
        std::fs::write(&file_root, "x").unwrap();
        assert!(canary_write_pending(&file_root));
        assert_eq!(
            canary_registry_root(Some("/custom/canary".into())),
            Some(std::path::PathBuf::from("/custom/canary"))
        );
    }
}
