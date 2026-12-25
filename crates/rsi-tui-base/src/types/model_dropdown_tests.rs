//! `ModelDropdownState` grouping (#6584): current models first, then the
//! deprecated ones; nothing hidden, the selection kept by model id.

use super::*;
use rsi_common::types::SessionProvider;

fn models(ids: &[&str]) -> Vec<(String, String)> {
    ids.iter()
        .map(|id| ((*id).to_string(), (*id).to_string()))
        .collect()
}

#[test]
fn a_family_with_three_generations_lists_only_the_newest_in_the_current_group() {
    let state = ModelDropdownState::new(
        SessionProvider::Claude,
        models(&["claude-opus-4-5", "claude-opus-5-5", "claude-opus-4-8"]),
        None,
    );
    assert_eq!(state.grouped_indices(), (vec![1], vec![0, 2]));
    assert_eq!(state.filtered_indices(), vec![1, 0, 2]);
    assert_eq!(state.deprecated_flags(), vec![true, false, true]);
}

#[test]
fn the_group_split_follows_the_filter_and_keeps_the_saved_model_selected() {
    let mut state = ModelDropdownState::new(
        SessionProvider::Claude,
        models(&[
            "claude-opus-4-5",
            "claude-opus-5-5",
            "claude-sonnet-5",
            "claude-sonnet-4-5",
        ]),
        Some("claude-opus-4-5"),
    );
    // The configured model is deprecated and is still the highlighted one.
    assert_eq!(state.models[state.selected_index].0, "claude-opus-4-5");
    state.filter_query = "opus".into();
    assert_eq!(state.grouped_indices(), (vec![1], vec![0]));
    state.reconcile_filter_selection();
    assert_eq!(state.selected_index, 0, "a visible deprecated model stays");
    // A discovery refresh keeps the selection by id even when it reorders.
    state.replace_models(models(&["claude-opus-5-5", "claude-opus-4-5"]));
    assert_eq!(state.models[state.selected_index].0, "claude-opus-4-5");
}

#[test]
fn unplaceable_models_and_a_custom_providers_entry_are_current() {
    let state = ModelDropdownState::new(
        SessionProvider::Claude,
        models(&["opus", "gpt-oss-120b-medium"]),
        None,
    );
    assert_eq!(state.grouped_indices(), (vec![0, 1], vec![]));
    let mut custom = ModelDropdownState::new(
        SessionProvider::Local,
        models(&["my-model-2", "my-model-3"]),
        None,
    );
    custom.custom_provider_index = Some(0);
    assert_eq!(custom.deprecated_flags(), vec![false, false]);
}
