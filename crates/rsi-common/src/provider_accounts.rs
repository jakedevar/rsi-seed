use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const METHOD_LIST: &str = "ListProviderAccounts";
pub const METHOD_ADD: &str = "AddProviderAccount";
pub const METHOD_UPDATE: &str = "UpdateProviderAccount";
pub const METHOD_REMOVE: &str = "RemoveProviderAccount";
pub const OPERATOR_METHODS: [&str; 4] = [METHOD_LIST, METHOD_ADD, METHOD_UPDATE, METHOD_REMOVE];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    LoggedIn,
    LoggedOut,
    Revoked,
    Mismatch,
    Unknown,
}

impl From<crate::provider_login::ProviderLoginState> for AccountState {
    fn from(state: crate::provider_login::ProviderLoginState) -> Self {
        use crate::provider_login::ProviderLoginState;
        match state {
            ProviderLoginState::LoggedIn => Self::LoggedIn,
            ProviderLoginState::LoggedOut => Self::LoggedOut,
            ProviderLoginState::Unknown => Self::Unknown,
        }
    }
}

impl AccountState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LoggedIn => "logged_in",
            Self::LoggedOut => "logged_out",
            Self::Revoked => "revoked",
            Self::Mismatch => "mismatch",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ProviderAccount {
    pub id: Uuid,
    pub provider: String,
    pub label: String,
    pub ordinal: i32,
    pub enabled: bool,
    pub is_default: bool,
    pub state: AccountState,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ListProviderAccountsResult {
    pub accounts: Vec<ProviderAccount>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AddProviderAccountParams {
    pub provider: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateProviderAccountParams {
    pub account: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveProviderAccountParams {
    pub account: Uuid,
}

pub const MAX_LABEL_LEN: usize = 40;
pub const LABEL_HINT: &str =
    "Use a short alias of 1–40 ASCII letters, digits, hyphens or underscores.";

pub fn valid_label(label: &str) -> bool {
    (1..=MAX_LABEL_LEN).contains(&label.len())
        && label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::valid_label;

    #[test]
    fn label_accepts_short_aliases() {
        assert!(valid_label("work-2"));
        assert!(valid_label("Team_A"));
        assert!(!valid_label("contact@example.test"));
        assert!(!valid_label("../work"));
        assert!(!valid_label("work\nteam"));
        assert!(!valid_label(&"a".repeat(41)));
    }
}
