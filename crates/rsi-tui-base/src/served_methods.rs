//! #1380: what a daemon says it serves.
//!
//! The `GetDaemonCapabilities` answer may carry `served_methods`, the RPC
//! method names the daemon answers. The wire type in `rsi-common` has no such
//! field, so the terminal reads it from the raw answer
//! ([`parse_served_methods`]) and keeps it per socket, next to the refusals the
//! client remembers.
//!
//! The rule: a row, key, command or overlay of the terminal's later features
//! ([`DaemonFeature`]) is offered only when every method it needs is listed.
//! With the field absent nothing is known and the terminal behaves as it did
//! before the field existed: the feature is offered and an unserved method
//! shows the daemon's one line. When the field is present it wins over the
//! refusals the client remembered.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;

type ServedMethods = BTreeMap<PathBuf, BTreeSet<String>>;

// Per socket, the methods the last capabilities answer listed. A socket whose
// answer had no list has no entry.
static SERVED_METHODS: Mutex<ServedMethods> = Mutex::new(BTreeMap::new());

fn served_lock() -> std::sync::MutexGuard<'static, ServedMethods> {
    SERVED_METHODS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `served_methods` list of a raw `GetDaemonCapabilities` answer; `None`
/// when the answer has no such array.
#[must_use]
pub fn parse_served_methods(capabilities: &Value) -> Option<BTreeSet<String>> {
    let list = capabilities.get("served_methods")?.as_array()?;
    Some(
        list.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
    )
}

/// Keep what the last capabilities answer for `socket_path` said. `None` (no
/// list) forgets an earlier list: a replaced daemon is learned afresh.
pub fn record_served_methods(socket_path: &Path, served: Option<BTreeSet<String>>) {
    let mut map = served_lock();
    let Some(served) = served else {
        map.remove(socket_path);
        return;
    };
    map.insert(socket_path.to_path_buf(), served);
}

/// Forget the list kept for `socket_path`.
pub fn forget_served_methods(socket_path: &Path) {
    served_lock().remove(socket_path);
}

/// Whether the daemon at `socket_path` listed `method`; `None` when it sent no
/// list.
#[must_use]
pub fn method_listed(socket_path: &Path, method: &str) -> Option<bool> {
    served_lock()
        .get(socket_path)
        .map(|served| served.contains(method))
}

/// Whether the daemon at `socket_path` sent a `served_methods` list at all.
#[must_use]
pub fn lists_served_methods(socket_path: &Path) -> bool {
    served_lock().contains_key(socket_path)
}

/// True when every method of `methods` may be offered: the list names all of
/// them, or there is no list.
#[must_use]
pub fn methods_offered(socket_path: &Path, methods: &[&str]) -> bool {
    let map = served_lock();
    let Some(served) = map.get(socket_path) else {
        return true;
    };
    methods.iter().all(|method| served.contains(*method))
}

/// A part of the terminal that the daemon's first working slice does not
/// serve yet, each with the methods it needs (TERMINAL-LANE.md, "STEP 7 part
/// 2c").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonFeature {
    CustomProvidersRead,
    CustomProvidersPut,
    CustomProvidersDelete,
    CustomProviderRoute,
    PromptFiles,
    AiText,
    ClaudeHooksRead,
    ClaudeHooksWrite,
    ClaudeSkillsRead,
    ClaudeSkillEnable,
    ClaudeSkillDelete,
    McpServersRead,
    McpServersWrite,
    ProviderKeysRead,
    ProviderKeySet,
    ProviderKeyRotate,
    ProviderKeyCheck,
    ProviderKeyClear,
    ProviderKeyImport,
    OperatorPause,
    UsageHold,
    RotateSession,
    AbandonRotation,
    ToggleRotation,
    ExternalReports,
    Intake,
    SessionRating,
    CreateContainer,
    ScheduleBrowse,
    ScheduleCreate,
    ScheduleUpdate,
    ScheduleToggle,
    ScheduleTrigger,
    ScheduleDelete,
    /// The seed's memory as the operator reads, corrects and deletes it
    /// (`seed memory`, `:memory`).
    SeedMemory,
}

impl DaemonFeature {
    pub const ALL: &'static [Self] = &[
        Self::CustomProvidersRead,
        Self::CustomProvidersPut,
        Self::CustomProvidersDelete,
        Self::CustomProviderRoute,
        Self::PromptFiles,
        Self::AiText,
        Self::ClaudeHooksRead,
        Self::ClaudeHooksWrite,
        Self::ClaudeSkillsRead,
        Self::ClaudeSkillEnable,
        Self::ClaudeSkillDelete,
        Self::McpServersRead,
        Self::McpServersWrite,
        Self::ProviderKeysRead,
        Self::ProviderKeySet,
        Self::ProviderKeyRotate,
        Self::ProviderKeyCheck,
        Self::ProviderKeyClear,
        Self::ProviderKeyImport,
        Self::OperatorPause,
        Self::UsageHold,
        Self::RotateSession,
        Self::AbandonRotation,
        Self::ToggleRotation,
        Self::ExternalReports,
        Self::Intake,
        Self::SessionRating,
        Self::CreateContainer,
        Self::ScheduleBrowse,
        Self::ScheduleCreate,
        Self::ScheduleUpdate,
        Self::ScheduleToggle,
        Self::ScheduleTrigger,
        Self::ScheduleDelete,
        Self::SeedMemory,
    ];

    /// Every method the feature needs: it is offered only when all are listed.
    #[must_use]
    pub const fn methods(self) -> &'static [&'static str] {
        match self {
            Self::CustomProvidersRead => &["ListCustomProviders"],
            Self::CustomProvidersPut => &["PutCustomProvider"],
            Self::CustomProvidersDelete => &["DeleteCustomProvider"],
            Self::CustomProviderRoute => &["SetCustomProviderRoute"],
            Self::PromptFiles => &["ListPromptFiles", "GetPromptFile", "PutPromptFile"],
            Self::AiText => &["GenerateText"],
            Self::ClaudeHooksRead => &["ListClaudeHooks"],
            Self::ClaudeHooksWrite => &["PutClaudeHooks"],
            Self::ClaudeSkillsRead => &["ListSkills"],
            Self::ClaudeSkillEnable => &["SetSkillEnabled"],
            Self::ClaudeSkillDelete => &["DeleteSkill"],
            Self::McpServersRead => &["ListMcpServers", "ListProjectMcpServers"],
            Self::McpServersWrite => &["UpsertMcpServer", "SetMcpServerEnabled"],
            Self::ProviderKeysRead => &[
                "ListProviderCredentials",
                "GetProviderLoginState",
                "GetProviderContractState",
                "ListProviderAccounts",
            ],
            Self::ProviderKeySet => &["SetProviderCredential"],
            Self::ProviderKeyRotate => &["RotateProviderCredential"],
            Self::ProviderKeyCheck => &["CheckProviderCredential"],
            Self::ProviderKeyClear => &["ClearProviderCredential"],
            Self::ProviderKeyImport => &["ImportProviderCredentialsFromEnv"],
            Self::OperatorPause => &["SetOperatorPause"],
            Self::UsageHold => &["ClearProviderUsageHold"],
            Self::RotateSession => &["RotateSession"],
            Self::AbandonRotation => &["AbandonBlockedRotation"],
            Self::ToggleRotation => &["ToggleRotationDisabled"],
            Self::ExternalReports => &["GetExternalReportSyncStatus", "SyncExternalReportsNow"],
            Self::Intake => &["LaunchIntakeSession"],
            Self::SessionRating => &["UpdateSessionRating"],
            Self::CreateContainer => &["CreateContainer"],
            Self::ScheduleBrowse => &["ListScheduledJobs"],
            Self::ScheduleCreate => &["CreateScheduledJob"],
            Self::ScheduleUpdate => &["UpdateScheduledJob"],
            Self::ScheduleToggle => &["ToggleScheduledJob"],
            Self::ScheduleTrigger => &["TriggerScheduledJob"],
            Self::ScheduleDelete => &["DeleteScheduledJob"],
            Self::SeedMemory => &[
                "SeedMemoryList",
                "SeedMemoryShow",
                "SeedMemoryCorrect",
                "SeedMemoryDelete",
            ],
        }
    }

    const fn bit(self) -> u64 {
        1 << (self as u32)
    }

    /// Whether the daemon at `socket_path` lets this feature be offered.
    #[must_use]
    pub fn offered(self, socket_path: &Path) -> bool {
        methods_offered(socket_path, self.methods())
    }
}

/// The features a daemon's list takes away, captured for one frame so the
/// action registry's context stays `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HiddenFeatures(u64);

impl HiddenFeatures {
    /// The features the daemon at `socket_path` does not serve; empty when it
    /// sent no list.
    #[must_use]
    pub fn for_socket(socket_path: &Path) -> Self {
        let mut hidden = Self::default();
        for feature in DaemonFeature::ALL {
            if !feature.offered(socket_path) {
                hidden.0 |= feature.bit();
            }
        }
        hidden
    }

    /// A set hiding exactly `features`.
    #[must_use]
    pub fn of(features: &[DaemonFeature]) -> Self {
        Self(
            features
                .iter()
                .fold(0, |bits, feature| bits | feature.bit()),
        )
    }

    #[must_use]
    pub fn hides(self, feature: DaemonFeature) -> bool {
        self.0 & feature.bit() != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn socket(name: &str) -> PathBuf {
        PathBuf::from(format!("/nonexistent/served-methods-tests/{name}.sock"))
    }

    #[test]
    fn the_list_is_read_from_the_raw_answer() {
        let answer = json!({"batch_fetch": true, "served_methods": ["GetSession", "ListSessions"]});
        let served = parse_served_methods(&answer).expect("a list");
        assert!(served.contains("GetSession") && served.contains("ListSessions"));
        assert_eq!(served.len(), 2);
    }

    #[test]
    fn an_answer_without_a_list_is_unknown() {
        assert_eq!(parse_served_methods(&json!({"batch_fetch": true})), None);
        assert_eq!(parse_served_methods(&json!({"served_methods": null})), None);
        assert_eq!(parse_served_methods(&json!({"served_methods": "x"})), None);
    }

    #[test]
    fn without_a_list_every_feature_is_offered() {
        let socket = socket("absent");
        forget_served_methods(&socket);
        assert_eq!(
            HiddenFeatures::for_socket(&socket),
            HiddenFeatures::default()
        );
        for feature in DaemonFeature::ALL {
            assert!(feature.offered(&socket), "{feature:?}");
        }
    }

    #[test]
    fn a_feature_is_hidden_unless_every_method_it_needs_is_listed() {
        let socket = socket("partial");
        record_served_methods(
            &socket,
            Some(["ListMcpServers".to_string()].into_iter().collect()),
        );
        assert!(!DaemonFeature::McpServersRead.offered(&socket));
        assert!(HiddenFeatures::for_socket(&socket).hides(DaemonFeature::McpServersRead));

        record_served_methods(
            &socket,
            Some(
                ["ListMcpServers", "ListProjectMcpServers"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            ),
        );
        assert!(DaemonFeature::McpServersRead.offered(&socket));
        assert!(!HiddenFeatures::for_socket(&socket).hides(DaemonFeature::McpServersRead));
        assert!(HiddenFeatures::for_socket(&socket).hides(DaemonFeature::McpServersWrite));
        forget_served_methods(&socket);
    }

    #[test]
    fn a_later_answer_without_a_list_forgets_the_earlier_list() {
        let socket = socket("replaced");
        record_served_methods(&socket, Some(BTreeSet::new()));
        assert!(!DaemonFeature::Intake.offered(&socket));
        record_served_methods(&socket, None);
        assert!(DaemonFeature::Intake.offered(&socket));
        assert_eq!(method_listed(&socket, "LaunchIntakeSession"), None);
    }

    #[test]
    fn every_feature_names_at_least_one_method_and_has_its_own_bit() {
        let mut seen = 0u64;
        for feature in DaemonFeature::ALL {
            assert!(!feature.methods().is_empty(), "{feature:?}");
            assert_eq!(seen & feature.bit(), 0, "{feature:?} shares a bit");
            seen |= feature.bit();
        }
        assert!(DaemonFeature::ALL.len() <= 64);
    }
}
