//! `settings` tests that need `rsi` (the daemon text editor and the settings
//! keys); the module and its other tests live in `rsi_tui_base::settings`
//! (#4228 slice 4).

use super::*;

/// #2763: the four subagent-governance controls are operator-editable
/// from Settings > Provider Isolation: the models as free-text rows (the
/// daemon text editor), the caps as numeric choices starting at 0 = unset.
#[test]
fn daemon_feature_defaults_have_the_subagent_governance_entries() {
    let entries = DaemonFeatureEntry::defaults();
    for field in ["claude_subagent_model", "codex_subagent_model"] {
        let entry = entries
            .iter()
            .find(|e| e.field == field)
            .unwrap_or_else(|| panic!("{field} entry must be present in defaults"));
        assert!(
            matches!(&entry.value, DaemonFeatureValue::Display(text) if text.is_empty()),
            "{field}: {:?}",
            entry.value
        );
        assert!(
            crate::overlay::daemon_text_field(field).is_some(),
            "{field} opens the text editor"
        );
    }
    for field in [
        "claude_max_concurrent_subagents",
        "codex_max_concurrent_subagents",
    ] {
        let entry = entries
            .iter()
            .find(|e| e.field == field)
            .unwrap_or_else(|| panic!("{field} entry must be present in defaults"));
        match &entry.value {
            DaemonFeatureValue::Cycle { options, current } => {
                assert_eq!(options[0], "0");
                assert_eq!(*current, 0);
            }
            other => panic!("expected Cycle, got {other:?}"),
        }
    }
    // The daemon's reported values land on the rows.
    let mut entries = entries;
    DaemonFeatureEntry::update_from_json(
        &mut entries,
        &serde_json::json!({
            "claude_subagent_model": "haiku",
            "claude_max_concurrent_subagents": 5,
        }),
    );
    let model = entries
        .iter()
        .find(|e| e.field == "claude_subagent_model")
        .unwrap();
    assert!(
        matches!(&model.value, DaemonFeatureValue::Display(text) if text == "haiku"),
        "{:?}",
        model.value
    );
    let cap = entries
        .iter()
        .find(|e| e.field == "claude_max_concurrent_subagents")
        .unwrap();
    match &cap.value {
        DaemonFeatureValue::Cycle { options, current } => assert_eq!(options[*current], "5"),
        other => panic!("expected Cycle, got {other:?}"),
    }
}

#[test]
fn daemon_feature_defaults_has_codex_sandbox_entry() {
    let entries = DaemonFeatureEntry::defaults();
    // Item-count contract with settings_keys.rs::item_count (#1013): the
    // count is derived from the keyed registry, so adding a setting never
    // edits a literal here.
    let registry_backed: std::collections::BTreeSet<&str> = crate::settings_registry::SETTINGS
        .iter()
        .filter_map(|spec| crate::settings_keys::daemon_feature_field_for(spec.id))
        .collect();
    let unbacked: Vec<&str> = entries
        .iter()
        .map(|entry| entry.field.as_str())
        .filter(|field| !registry_backed.contains(field))
        .collect();
    // Defaults with no registry row of their own (named, not counted).
    assert_eq!(unbacked, vec!["stall_classifier_model"]);
    assert_eq!(entries.len(), registry_backed.len() + unbacked.len());
    let codex = entries
        .iter()
        .find(|e| e.field == "codex_sandbox_mode")
        .expect("codex_sandbox_mode entry must be present in defaults");
    match &codex.value {
        DaemonFeatureValue::Cycle { options, current } => {
            assert_eq!(
                options.as_slice(),
                &[
                    "read-only".to_string(),
                    "workspace-write".to_string(),
                    "danger-full-access".to_string(),
                ]
            );
            // Seed default: danger-full-access (index 2).
            assert_eq!(*current, 2);
        }
        other => panic!("expected Cycle, got {:?}", other),
    }
}
