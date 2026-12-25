//! #6552: the Settings ▸ Model Roles rows, mapped in one place.
//!
//! Every row opens the same model picker (`widget::model_dropdown`, the one
//! the new-session modal and `Ctrl-M` use: Tab / Shift-Tab switch provider,
//! custom OpenAI-compatible providers included). What differs per row is only
//! where its pick is read from and written to; this module is that mapping,
//! so the picker, the row renderer and the discovery refreshes agree on it.

use crate::app::App;
use crate::settings::DaemonFeatureEntry;
use crate::settings_registry::SettingId;
use rsi_common::types::SessionProvider;

/// One Model Roles row, in the registry's row order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelRole {
    Default,
    Title,
    PromptCompiler,
    Memory,
    Dream,
    StallClassifier,
    SessionSummary,
}

impl ModelRole {
    /// The rows in display order; `settings_registry` lists the same order.
    pub(crate) const ALL: [Self; 7] = [
        Self::Default,
        Self::Title,
        Self::PromptCompiler,
        Self::Memory,
        Self::Dream,
        Self::StallClassifier,
        Self::SessionSummary,
    ];

    pub(crate) fn from_row(idx: usize) -> Option<Self> {
        Self::ALL.get(idx).copied()
    }

    /// The row's label, from the settings registry.
    pub(crate) fn label(self) -> &'static str {
        crate::settings_registry::SETTINGS
            .iter()
            .find(|spec| spec.id == self.setting_id())
            .map_or("Model", |spec| spec.label)
    }

    pub(crate) fn setting_id(self) -> SettingId {
        match self {
            Self::Default => SettingId::DefaultModel,
            Self::Title => SettingId::TitleModel,
            Self::PromptCompiler => SettingId::PromptCompilerModel,
            Self::Memory => SettingId::MemoryModel,
            Self::Dream => SettingId::DreamModel,
            Self::StallClassifier => SettingId::ClassifierModel,
            Self::SessionSummary => SettingId::SessionSummaryModel,
        }
    }
}

/// #7242: the daemon's warning for `role` while its primary pick is denied by
/// admission policy (only the roles with a daemon-side fallback report one).
pub(crate) fn role_warning(app: &App, role: ModelRole) -> Option<&str> {
    let key = match role {
        ModelRole::Title => "title",
        ModelRole::SessionSummary => "session_summary",
        _ => return None,
    };
    app.model_role_warnings.get(key).map(String::as_str)
}

/// A role's current pick, as the picker and the row show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RolePick {
    pub provider: SessionProvider,
    pub custom_provider_index: Option<usize>,
    pub model: String,
    /// The Session summarizer has no pick of its own and follows Memory.
    pub follows_memory: bool,
}

/// The position of a stored custom provider id in the provider list.
pub(crate) fn custom_provider_index(app: &App, id: Option<uuid::Uuid>) -> Option<usize> {
    id.and_then(|id| {
        app.settings
            .custom_providers
            .iter()
            .position(|entry| entry.id == id)
    })
}

/// The current pick of `role`.
pub(crate) fn role_pick(app: &App, role: ModelRole) -> RolePick {
    let settings = &app.settings;
    let pick = |provider, custom_id, model: &str| RolePick {
        provider,
        custom_provider_index: custom_provider_index(app, custom_id),
        model: model.to_string(),
        follows_memory: false,
    };
    match role {
        ModelRole::Default => RolePick {
            provider: app.selected_provider,
            custom_provider_index: app.custom_provider_index,
            model: app
                .selected_model
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            follows_memory: false,
        },
        ModelRole::Title => pick(
            settings.title_model_provider,
            settings.title_model_custom_provider_id,
            &settings.title_model_local,
        ),
        ModelRole::PromptCompiler => pick(
            settings.prompt_processor.provider,
            settings.prompt_processor.custom_provider_id,
            &settings.prompt_processor.model,
        ),
        ModelRole::Memory => pick(
            settings.memory_model_fallback_provider,
            settings.memory_model_fallback_custom_provider_id,
            &settings.memory_model_fallback,
        ),
        ModelRole::Dream => pick(
            settings.dream_model_provider,
            settings.dream_model_custom_provider_id,
            &settings.dream_model,
        ),
        // #6557: the pick runs on its provider like every other role; a Local
        // pick keeps the classifier's own endpoint. The model is daemon-owned.
        ModelRole::StallClassifier => pick(
            settings.stall_classifier_model_provider,
            settings.stall_classifier_model_custom_provider_id,
            DaemonFeatureEntry::display_value(&app.daemon_features, "stall_classifier_model")
                .unwrap_or("?"),
        ),
        ModelRole::SessionSummary if settings.session_summary_model.trim().is_empty() => RolePick {
            follows_memory: true,
            ..role_pick(app, ModelRole::Memory)
        },
        ModelRole::SessionSummary => pick(
            settings.session_summary_model_provider,
            settings.session_summary_model_custom_provider_id,
            &settings.session_summary_model,
        ),
    }
}

/// The unset marker's row text (#6598).
pub(crate) const UNSET_ROW_TEXT: &str = rsi_common::model_role_defaults::ROLE_UNSET_LABEL;

/// The `(model key, provider key)` daemon-config pairs of the roles whose
/// fresh-install default the daemon resolves (#6598).
const DEFAULTED_ROLE_KEYS: [(&str, &str); 3] = [
    ("title_model_local", "title_model_provider"),
    (
        "prompt_compile_model_local",
        "prompt_compile_model_provider",
    ),
    ("memory_model_fallback", "memory_model_fallback_provider"),
];

fn defaulted_role_model<'a>(
    settings: &'a mut crate::settings::UserSettings,
    model_key: &str,
) -> Option<(&'a mut String, &'a mut SessionProvider)> {
    match model_key {
        "title_model_local" => Some((
            &mut settings.title_model_local,
            &mut settings.title_model_provider,
        )),
        "prompt_compile_model_local" => Some((
            &mut settings.prompt_processor.model,
            &mut settings.prompt_processor.provider,
        )),
        "memory_model_fallback" => Some((
            &mut settings.memory_model_fallback,
            &mut settings.memory_model_fallback_provider,
        )),
        _ => None,
    }
}

/// Whether `key` is the model or provider key of a role the TUI holds no saved
/// pick for (empty model). The connect-time push skips such keys so the
/// daemon's resolved default is not overwritten (#6598).
pub(crate) fn unset_role_sync_key(settings: &crate::settings::UserSettings, key: &str) -> bool {
    DEFAULTED_ROLE_KEYS
        .iter()
        .filter(|(model_key, provider_key)| key == *model_key || key == *provider_key)
        .any(|(model_key, _)| {
            let model = match *model_key {
                "title_model_local" => &settings.title_model_local,
                "prompt_compile_model_local" => &settings.prompt_processor.model,
                _ => &settings.memory_model_fallback,
            };
            rsi_common::model_role_defaults::role_model_is_unset(model)
        })
}

/// #6598: adopt the daemon's resolved fresh-install default for every role the
/// TUI holds no saved pick for. A role with a saved pick is never changed, and a
/// daemon role that is itself unset stays unset. Returns whether any role
/// changed.
pub(crate) fn adopt_daemon_role_defaults(
    settings: &mut crate::settings::UserSettings,
    json: &serde_json::Value,
) -> bool {
    let mut changed = false;
    for (model_key, provider_key) in DEFAULTED_ROLE_KEYS {
        let Some((model, provider)) = defaulted_role_model(settings, model_key) else {
            continue;
        };
        if !rsi_common::model_role_defaults::role_model_is_unset(model) {
            continue;
        }
        let daemon_model = json
            .get(model_key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !rsi_common::model_role_defaults::role_model_is_unset(value));
        let daemon_provider = json
            .get(provider_key)
            .and_then(|value| serde_json::from_value::<SessionProvider>(value.clone()).ok());
        if let (Some(daemon_model), Some(daemon_provider)) = (daemon_model, daemon_provider) {
            *model = daemon_model.to_string();
            *provider = daemon_provider;
            changed = true;
        }
    }
    changed
}

/// The model the row's picker marks as current, by row index.
pub(crate) fn current_model(app: &App, idx: usize) -> Option<String> {
    ModelRole::from_row(idx).map(|role| role_pick(app, role).model)
}

/// Store a Session summarizer pick. Picking exactly the Memory role's
/// provider and model makes the summarizer follow Memory again (empty model).
pub(crate) fn set_session_summary_pick(
    app: &mut App,
    provider: SessionProvider,
    custom_provider_index: Option<usize>,
    model: String,
) {
    let custom_id = custom_provider_index
        .and_then(|idx| app.settings.custom_providers.get(idx).map(|entry| entry.id));
    let memory = role_pick(app, ModelRole::Memory);
    let same_as_memory = memory.provider == provider
        && memory.custom_provider_index == custom_provider_index
        && memory.model == model;
    let settings = &mut app.settings;
    if same_as_memory {
        settings.session_summary_model = String::new();
        settings.session_summary_model_provider = SessionProvider::Local;
        settings.session_summary_model_custom_provider_id = None;
    } else {
        settings.session_summary_model = model;
        settings.session_summary_model_provider = provider;
        settings.session_summary_model_custom_provider_id = custom_id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_registry::SETTINGS;
    use crate::settings_registry::SettingsSection;

    /// The row mapping is the registry's Model Roles order, row for row.
    #[test]
    fn model_roles_follow_the_registry_row_order() {
        let registry: Vec<SettingId> = SETTINGS
            .iter()
            .filter(|spec| spec.section == SettingsSection::ModelRoles)
            .map(|spec| spec.id)
            .collect();
        let roles: Vec<SettingId> = ModelRole::ALL.iter().map(|r| r.setting_id()).collect();
        assert_eq!(roles, registry);
        for (idx, role) in ModelRole::ALL.iter().enumerate() {
            assert_eq!(ModelRole::from_row(idx), Some(*role));
        }
    }

    /// #6552 upgrade mapping: a state file written before the summarizer role
    /// keeps every role's stored pick (a Local Title model stays Local/Ollama
    /// with that model), and the new summarizer row follows the Memory pick.
    #[test]
    fn legacy_state_file_keeps_every_role_pick() {
        let legacy = serde_json::json!({
            "title_model_local": "qwen3:8b",
            "title_model_provider": "Local",
            "memory_model_local": "gemma4:e4b",
            "memory_model_fallback": "sonnet",
            "memory_model_fallback_provider": "Claude",
            "dream_model": "claude-sonnet-5",
            "dream_model_provider": "Claude",
        });
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings = serde_json::from_value(legacy).expect("legacy settings parse");
        let title = role_pick(&app, ModelRole::Title);
        assert_eq!(
            (title.provider, title.model.as_str()),
            (SessionProvider::Local, "qwen3:8b")
        );
        let memory = role_pick(&app, ModelRole::Memory);
        assert_eq!(
            (memory.provider, memory.model.as_str()),
            (SessionProvider::Claude, "sonnet")
        );
        let summary = role_pick(&app, ModelRole::SessionSummary);
        assert!(summary.follows_memory);
        assert_eq!(
            (summary.provider, summary.model.as_str()),
            (SessionProvider::Claude, "sonnet")
        );
        assert_eq!(app.settings.memory_model_local, "gemma4:e4b");
    }

    /// The Session summarizer shows the Memory pick until it has its own, and
    /// picking the Memory pick again returns it to following Memory.
    #[test]
    fn session_summarizer_follows_memory_until_picked() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings.memory_model_fallback_provider = SessionProvider::Claude;
        app.settings.memory_model_fallback = "sonnet".to_string();
        let summary = role_pick(&app, ModelRole::SessionSummary);
        assert!(summary.follows_memory);
        assert_eq!(
            (summary.provider, summary.model.as_str()),
            (SessionProvider::Claude, "sonnet")
        );

        set_session_summary_pick(&mut app, SessionProvider::Codex, None, "gpt-6-luna".into());
        let summary = role_pick(&app, ModelRole::SessionSummary);
        assert!(!summary.follows_memory);
        assert_eq!(
            (summary.provider, summary.model.as_str()),
            (SessionProvider::Codex, "gpt-6-luna")
        );

        set_session_summary_pick(&mut app, SessionProvider::Claude, None, "sonnet".into());
        assert_eq!(app.settings.session_summary_model, "");
        assert!(role_pick(&app, ModelRole::SessionSummary).follows_memory);
    }
    /// #6557: the Stall classifier row shows the provider and model it runs,
    /// like every other role; Local (the default) is its own endpoint.
    #[test]
    fn stall_classifier_row_shows_its_provider_pick() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.daemon_features = crate::settings::DaemonFeatureEntry::defaults();
        for entry in app.daemon_features.iter_mut() {
            if entry.field == "stall_classifier_model" {
                entry.value =
                    crate::settings::DaemonFeatureValue::Display("qwen2.5:7b".to_string());
            }
        }
        let pick = role_pick(&app, ModelRole::StallClassifier);
        assert_eq!(
            (pick.provider, pick.model.as_str()),
            (SessionProvider::Local, "qwen2.5:7b")
        );

        app.settings.stall_classifier_model_provider = SessionProvider::Claude;
        let pick = role_pick(&app, ModelRole::StallClassifier);
        assert_eq!(
            (
                pick.provider,
                pick.model.as_str(),
                pick.custom_provider_index
            ),
            (SessionProvider::Claude, "qwen2.5:7b", None)
        );
    }

    fn daemon_roles_json(model: &str, provider: &str) -> serde_json::Value {
        serde_json::json!({
            "title_model_local": model,
            "title_model_provider": provider,
            "prompt_compile_model_local": model,
            "prompt_compile_model_provider": provider,
            "memory_model_fallback": model,
            "memory_model_fallback_provider": provider,
        })
    }

    /// #6598: a fresh state file (no saved pick) holds every helper role unset,
    /// and the daemon's resolved default (Claude haiku) is adopted.
    #[test]
    fn a_role_with_no_saved_pick_adopts_the_daemon_default() {
        let mut settings: crate::settings::UserSettings =
            serde_json::from_value(serde_json::json!({})).expect("empty state parses");
        for role_model in [
            &settings.title_model_local,
            &settings.prompt_processor.model,
            &settings.memory_model_fallback,
        ] {
            assert!(rsi_common::model_role_defaults::role_model_is_unset(
                role_model
            ));
        }
        assert!(adopt_daemon_role_defaults(
            &mut settings,
            &daemon_roles_json("haiku", "Claude")
        ));
        assert_eq!(
            (
                settings.title_model_local.as_str(),
                settings.title_model_provider
            ),
            ("haiku", SessionProvider::Claude)
        );
        assert_eq!(
            (
                settings.prompt_processor.model.as_str(),
                settings.prompt_processor.provider
            ),
            ("haiku", SessionProvider::Claude)
        );
        assert_eq!(
            (
                settings.memory_model_fallback.as_str(),
                settings.memory_model_fallback_provider
            ),
            ("haiku", SessionProvider::Claude)
        );
    }

    /// #6598: a saved pick is never changed by the daemon's default, and an
    /// unset daemon role leaves the TUI role unset.
    #[test]
    fn a_saved_pick_is_untouched_and_an_unset_daemon_role_stays_unset() {
        let mut settings: crate::settings::UserSettings =
            serde_json::from_value(serde_json::json!({
                "title_model_local": "qwen3:8b",
                "title_model_provider": "Local",
            }))
            .expect("state parses");
        assert!(adopt_daemon_role_defaults(
            &mut settings,
            &daemon_roles_json("haiku", "Claude")
        ));
        assert_eq!(
            (
                settings.title_model_local.as_str(),
                settings.title_model_provider
            ),
            ("qwen3:8b", SessionProvider::Local)
        );
        assert_eq!(settings.memory_model_fallback, "haiku");

        let mut fresh: crate::settings::UserSettings =
            serde_json::from_value(serde_json::json!({})).expect("empty state parses");
        assert!(!adopt_daemon_role_defaults(
            &mut fresh,
            &daemon_roles_json("", "Local")
        ));
        assert!(rsi_common::model_role_defaults::role_model_is_unset(
            &fresh.title_model_local
        ));
    }

    /// #6598: the connect-time push skips a role with no saved pick, so the
    /// daemon's resolved default is not overwritten by an empty model.
    #[test]
    fn the_connect_push_skips_unset_roles_and_keeps_saved_ones() {
        let settings: crate::settings::UserSettings = serde_json::from_value(serde_json::json!({
            "title_model_local": "qwen3:8b",
        }))
        .expect("state parses");
        assert!(!unset_role_sync_key(&settings, "title_model_local"));
        assert!(!unset_role_sync_key(&settings, "title_model_provider"));
        assert!(unset_role_sync_key(&settings, "memory_model_fallback"));
        assert!(unset_role_sync_key(
            &settings,
            "memory_model_fallback_provider"
        ));
        assert!(unset_role_sync_key(&settings, "prompt_compile_model_local"));
        assert!(!unset_role_sync_key(&settings, "dream_model"));
    }
}
