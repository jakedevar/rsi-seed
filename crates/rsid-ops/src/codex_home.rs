//! Where Codex keeps its state: the one `CODEX_HOME` resolution every caller
//! shares (#687). Moved below `codex` (#4200) because `provider_login` and
//! `skill_delivery` in this crate resolve it too; `rsid::codex` re-exports
//! `codex_home_dir` at its old path.

use std::{ffi::OsString, path::PathBuf};

/// The Codex home directory: a non-empty `CODEX_HOME` (an empty value is unset),
/// else `~/.codex`. The one resolution every caller shares.
pub fn codex_home_dir() -> Option<PathBuf> {
    codex_home_dir_with_env(rsi_common::identity::env_var_os("CODEX_HOME"))
}

pub fn codex_home_dir_with_env(env: Option<OsString>) -> Option<PathBuf> {
    resolve_codex_home(env, dirs::home_dir())
}

pub fn resolve_codex_home(env: Option<OsString>, user_home: Option<PathBuf>) -> Option<PathBuf> {
    env.filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| user_home.map(|home| home.join(".codex")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provided_environment_uses_the_same_default_as_an_unset_home() {
        assert_eq!(
            codex_home_dir_with_env(Some("custom-home".into())),
            Some(PathBuf::from("custom-home"))
        );
        let default_home = dirs::home_dir().map(|home| home.join(".codex"));
        assert_eq!(codex_home_dir_with_env(None), default_home);
        assert_eq!(codex_home_dir_with_env(Some(OsString::new())), default_home);
    }
}
