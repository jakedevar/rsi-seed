//! Model/effort picker state (#4228 slice 4). `rsi::overlay::model_switch`
//! re-exports it, builds it from the `App`'s model catalog
//! (`ModelSwitchStateFromApp::new`) and keeps the daemon calls and keys.

use rsi_common::rpc::SessionModelSwitchOptions;
use uuid::Uuid;

/// State of the open model/effort picker.
#[derive(Debug)]
pub struct ModelSwitchState {
    pub session_id: Uuid,
    /// Daemon-reported current tuple, fence, context note and allowlist.
    pub options: SessionModelSwitchOptions,
    /// `(model id, label)` rows the operator may pick, allowlist applied.
    pub models: Vec<(String, String)>,
    pub model_index: usize,
    /// Effort choices for the highlighted model; `None` is the model default.
    pub efforts: Vec<Option<String>>,
    pub effort_index: usize,
}

impl ModelSwitchState {
    /// Build the picker for `options` from the provider's selectable `models`
    /// and `efforts_for` a model, seeding the highlight from the session's
    /// current model and effort. `None` when the provider offers no model the
    /// operator may switch to.
    pub fn from_choices(
        options: SessionModelSwitchOptions,
        mut models: Vec<(String, String)>,
        efforts_for: impl Fn(&str) -> Vec<Option<String>>,
    ) -> Option<Self> {
        let provider = options.provider;
        if let Some(current) = options.model.as_deref()
            && !models.iter().any(|(id, _)| id == current)
        {
            models.insert(0, (current.to_string(), current.to_string()));
        }
        models.retain(|(id, _)| {
            rsi_common::launch_allowlist::launch_model_allowed(
                &options.model_allowlist,
                Some(provider),
                Some(id),
            )
        });
        if models.is_empty() {
            return None;
        }
        // #6584: current models first, the rest (still selectable) after.
        let flags = rsi_common::model_generation::deprecated_model_flags(
            &models.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
        );
        let (mut ordered, superseded): (Vec<_>, Vec<_>) = models
            .into_iter()
            .zip(flags)
            .partition(|(_, deprecated)| !*deprecated);
        ordered.extend(superseded);
        let models: Vec<(String, String)> = ordered.into_iter().map(|(model, _)| model).collect();
        let model_index = options
            .model
            .as_deref()
            .and_then(|current| models.iter().position(|(id, _)| id == current))
            .unwrap_or(0);
        let efforts = efforts_for(&models[model_index].0);
        let effort_index = options
            .effort
            .as_deref()
            .and_then(|current| {
                efforts
                    .iter()
                    .position(|choice| choice.as_deref() == Some(current))
            })
            .unwrap_or(0);
        Some(Self {
            session_id: options.session_id,
            options,
            models,
            model_index,
            efforts,
            effort_index,
        })
    }

    /// Index of the first model in the "Deprecated Models" group (#6584), or
    /// `None` when every model is current. `models` is ordered current-first
    /// by `from_choices`, so everything from here on is deprecated.
    pub fn deprecated_from(&self) -> Option<usize> {
        let ids: Vec<&str> = self.models.iter().map(|(id, _)| id.as_str()).collect();
        rsi_common::model_generation::deprecated_model_flags(&ids)
            .iter()
            .position(|deprecated| *deprecated)
    }

    /// The `(model, effort)` the operator has highlighted.
    pub fn chosen(&self) -> (&str, Option<&str>) {
        (
            self.models[self.model_index].0.as_str(),
            self.efforts
                .get(self.effort_index)
                .and_then(|choice| choice.as_deref()),
        )
    }

    /// Whether the highlighted tuple is what the session already runs.
    pub fn is_current(&self) -> bool {
        let (model, effort) = self.chosen();
        self.options.model.as_deref() == Some(model) && self.options.effort.as_deref() == effort
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::SessionProvider;

    #[test]
    fn from_choices_seeds_the_current_model_and_refuses_an_empty_list() {
        let options: SessionModelSwitchOptions = serde_json::from_value(serde_json::json!({
            "session_id": Uuid::nil(),
            "provider": SessionProvider::Claude,
            "model": "opus-test",
            "effort": null,
            "switchable": true,
            "keeps_context": true,
            "context_note": "",
        }))
        .unwrap_or_else(|error| panic!("fixture options: {error}"));
        let state = ModelSwitchState::from_choices(options.clone(), Vec::new(), |_| vec![None])
            .expect("the current model is offered");
        assert_eq!(state.chosen(), ("opus-test", None));
        assert!(state.is_current());
    }

    #[test]
    fn from_choices_lists_current_models_before_deprecated_ones() {
        let options: SessionModelSwitchOptions = serde_json::from_value(serde_json::json!({
            "session_id": Uuid::nil(),
            "provider": SessionProvider::Claude,
            "model": "claude-opus-4-5",
            "effort": null,
            "switchable": true,
            "keeps_context": true,
            "context_note": "",
        }))
        .unwrap_or_else(|error| panic!("fixture options: {error}"));
        let models = ["claude-opus-4-5", "claude-opus-5-5", "claude-sonnet-5"]
            .map(|id| (id.to_string(), id.to_string()))
            .to_vec();
        let state = ModelSwitchState::from_choices(options, models, |_| vec![None])
            .expect("models offered");
        let ids: Vec<&str> = state.models.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            ["claude-opus-5-5", "claude-sonnet-5", "claude-opus-4-5"]
        );
        assert_eq!(state.deprecated_from(), Some(2));
        // The session's own (deprecated) model is still the highlighted one.
        assert_eq!(state.chosen(), ("claude-opus-4-5", None));
    }
}
