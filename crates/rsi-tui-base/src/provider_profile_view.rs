//! The TUI's view of the operator provider profile (Issue #1407).
//!
//! The daemon enforces `provider_profile` on every launch; the TUI only
//! filters its pickers so an `aws_only` operator is offered Claude on Bedrock
//! Claude models and nothing else. The value is mirrored from the daemon
//! config (`App::apply_authoritative_daemon_config` and the settings-row
//! toggle) into a thread-local, because the picker helpers
//! (`models_for_provider`, `ModelDropdownState`) take no `App`. The TUI event
//! loop is single-threaded (`tokio::main(flavor = "current_thread")`), and a
//! thread-local keeps parallel unit tests from seeing each other's profile.
//!
//! The thread-local lives here, below `App` (#4228); `rsi::provider_profile_view`
//! re-exports it and adds `sync_from_features`, which reads the settings rows.

use std::cell::{Cell, RefCell};

use rsi_common::provider_profile::ProviderProfile;
use rsi_common::types::SessionProvider;

thread_local! {
    static PROFILE: Cell<ProviderProfile> = const { Cell::new(ProviderProfile::All) };
    /// The providers the daemon's health answer says it can run, once it has
    /// answered; `None` before the first answer.
    static DAEMON_CAN_RUN: RefCell<Option<Vec<SessionProvider>>> = const { RefCell::new(None) };
}

/// The profile the pickers filter by.
#[must_use]
pub fn current() -> ProviderProfile {
    PROFILE.with(Cell::get)
}

/// Replace the mirrored profile; returns whether it changed.
pub fn set(profile: ProviderProfile) -> bool {
    PROFILE.with(|cell| cell.replace(profile) != profile)
}

/// Replace the providers the daemon says it can run (from its health answer:
/// the provider flags). `None` forgets the answer. Returns whether it changed.
pub fn set_daemon_providers(providers: Option<Vec<SessionProvider>>) -> bool {
    DAEMON_CAN_RUN.with(|cell| cell.replace(providers.clone()) != providers)
}

/// Whether the daemon's health answer says it can run `provider`. Before the
/// first answer nothing is known and nothing is filtered: no launch can be
/// sent before that answer either (the launch needs the daemon connected).
#[must_use]
pub fn daemon_can_run(provider: SessionProvider) -> bool {
    DAEMON_CAN_RUN.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_none_or(|providers| providers.contains(&provider))
    })
}

/// Whether the pickers offer `provider`: the current profile allows it and,
/// once the daemon has answered, the daemon says it can run it.
#[must_use]
pub fn provider_offered(provider: SessionProvider) -> bool {
    rsi_common::provider_profile::provider_offered(current(), provider) && daemon_can_run(provider)
}

/// Whether the pickers offer `model` on `provider` under the current profile.
#[must_use]
pub fn model_offered(provider: SessionProvider, model: &str) -> bool {
    rsi_common::provider_profile::picker_allows(current(), provider, model)
}

/// Whether user-defined (custom/local) providers are offered.
#[must_use]
pub fn custom_providers_offered() -> bool {
    current() == ProviderProfile::All
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_reports_a_change_and_aws_only_hides_other_providers() {
        set(ProviderProfile::All);
        assert!(custom_providers_offered());
        assert!(provider_offered(SessionProvider::Codex));
        assert!(set(ProviderProfile::AwsOnly));
        assert!(!set(ProviderProfile::AwsOnly), "same profile is no change");
        assert_eq!(current(), ProviderProfile::AwsOnly);
        assert!(provider_offered(SessionProvider::Claude));
        assert!(!provider_offered(SessionProvider::Codex));
        assert!(!custom_providers_offered());
        assert!(model_offered(
            SessionProvider::Claude,
            "us.anthropic.claude-opus-5-5-v1:0"
        ));
        set(ProviderProfile::All);
    }

    #[test]
    fn the_daemons_answer_decides_which_providers_are_offered() {
        set(ProviderProfile::All);
        set_daemon_providers(None);
        assert!(provider_offered(SessionProvider::Harness), "no answer yet");
        assert!(set_daemon_providers(Some(vec![SessionProvider::Claude])));
        assert!(!set_daemon_providers(Some(vec![SessionProvider::Claude])));
        assert!(provider_offered(SessionProvider::Claude));
        for other in [
            SessionProvider::Codex,
            SessionProvider::Pioneer,
            SessionProvider::OpenRouter,
            SessionProvider::Bedrock,
            SessionProvider::Local,
            SessionProvider::Antigravity,
            SessionProvider::CodexAppServer,
            SessionProvider::Harness,
        ] {
            assert!(!provider_offered(other), "{other:?} is not offered");
        }
        assert_eq!(
            crate::model_catalog::offered_providers(),
            vec![SessionProvider::Claude]
        );
        set_daemon_providers(None);
    }
}
