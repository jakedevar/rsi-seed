//! #4452 S2: the durable gate kind of a queue entry and the Cargo package
//! selection a generic Cargo source is recorded with.
//!
//! A generic Cargo source (a Cargo project that ships no RSI tool, such as an
//! external fork) is never gated by the RSI lander. The queue records it with
//! `gate: generic_cargo` and the package selection the deploy-installed
//! `seed-repo-guard cargo-derive` printed for `integration tip...source`. The
//! selection is evidence (display, enqueue-time refusal, the zero-package
//! check), not the gate's input: the generic lander gate selects again from the
//! tip it fetches. Package names are never stored as RSI test filters, so no
//! reader can hand one to the RSI lander as a `--test-filter`.

use serde::{Deserialize, Serialize};

use super::{QueueFiltersState, RollingQueueEntryV1};

/// #4452 S2: a refusal of `AgentEnqueueLandingSource` (and the operator
/// `EnqueueRollingQueueSource`) for a generic Cargo source named with explicit
/// `test_filters`, `fixes_tests` or `fixes_issue`, or with `derive_filters:
/// false`. Such a source is gated on the package selection the queue derives
/// itself; RSI test filters and fix claims mean nothing to it. No entry is
/// recorded: enqueue it again with `derive_filters: true` and nothing else.
pub const QUEUE_GENERIC_CARGO_FILTERS_UNSUPPORTED: &str = "queue_generic_cargo_filters_unsupported";

/// Most package names one recorded selection may carry.
pub const CARGO_SELECTION_MAX_PACKAGES: usize = 4096;
/// Longest recorded package name, in bytes.
pub const CARGO_SELECTION_MAX_PACKAGE_BYTES: usize = 256;
/// Most workspace-wide paths a recorded selection keeps as its reason (the
/// first ones the guard named; the decision is `all_members`).
pub const CARGO_SELECTION_MAX_GLOBAL_PATHS: usize = 64;
/// Longest recorded workspace-wide path, in bytes.
pub const CARGO_SELECTION_MAX_PATH_BYTES: usize = 4096;
/// Package names the bounded agent list shows per entry.
pub const CARGO_SELECTION_LIST_PACKAGES: usize = 16;

/// #4452 S2: which gate publishes an entry. Strings match the SQLite CHECK of
/// `rolling_queue_entries.gate` exactly; a row written before the column
/// existed reads as `rsi`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollingQueueGate {
    /// The RSI repository's own gate: shards, the released-migration pin and
    /// the RSI test filters.
    #[default]
    Rsi,
    /// The deploy-installed `seed-repo-guard cargo-scoped-test`, for a Cargo
    /// project without the RSI tool.
    GenericCargo,
}

impl RollingQueueGate {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rsi => "rsi",
            Self::GenericCargo => "generic_cargo",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "rsi" => Some(Self::Rsi),
            "generic_cargo" => Some(Self::GenericCargo),
            _ => None,
        }
    }

    /// For `skip_serializing_if`: the bounded agent list names only a
    /// non-default gate.
    #[must_use]
    pub const fn is_rsi(&self) -> bool {
        matches!(self, Self::Rsi)
    }
}

/// #4452 S2: the Cargo package selection the installed guard derived for a
/// generic Cargo source, bound to the exact commits it compared and to the
/// guard binary that answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CargoPackageSelectionV1 {
    /// Full commit id of the integration tip the selection diffed from.
    pub base: String,
    /// Full commit id of the source; equal to the entry's `source_commit`.
    pub head: String,
    /// The selected workspace members (direct owners plus their path
    /// dependents, or every member when `all_members`). May be empty: a diff
    /// that touches only non-build files selects nothing.
    pub packages: Vec<String>,
    /// A workspace-wide Cargo input changed (root manifest, lockfile,
    /// toolchain, `.cargo/`, or an unowned build input), so every member is
    /// selected.
    pub all_members: bool,
    /// Why `all_members`: the first workspace-wide paths the guard named
    /// (at most [`CARGO_SELECTION_MAX_GLOBAL_PATHS`]). Empty otherwise.
    #[serde(default)]
    pub global_paths: Vec<String>,
    /// Lowercase hex SHA-256 of the installed guard binary that derived it.
    pub tool_sha256: String,
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl CargoPackageSelectionV1 {
    /// The shape every recorded selection has.
    ///
    /// # Errors
    /// A short reason naming the first field out of shape.
    pub fn validate(&self) -> Result<(), String> {
        if !is_lower_hex(&self.base, 40) {
            return Err("cargo selection base is not a full lowercase commit id".into());
        }
        if !is_lower_hex(&self.head, 40) {
            return Err("cargo selection head is not a full lowercase commit id".into());
        }
        if !is_lower_hex(&self.tool_sha256, 64) {
            return Err("cargo selection tool_sha256 is not a lowercase SHA-256".into());
        }
        if self.packages.len() > CARGO_SELECTION_MAX_PACKAGES {
            return Err(format!(
                "cargo selection names {} packages, over the {CARGO_SELECTION_MAX_PACKAGES} limit",
                self.packages.len()
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for package in &self.packages {
            if package.is_empty()
                || package.len() > CARGO_SELECTION_MAX_PACKAGE_BYTES
                || package.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err("cargo selection holds a package name out of shape".into());
            }
            if !seen.insert(package.as_str()) {
                return Err(format!("cargo selection names package {package} twice"));
            }
        }
        if !self.all_members && !self.global_paths.is_empty() {
            return Err("cargo selection names workspace-wide paths without all_members".into());
        }
        if self.global_paths.len() > CARGO_SELECTION_MAX_GLOBAL_PATHS {
            return Err(format!(
                "cargo selection keeps {} workspace-wide paths, over the {CARGO_SELECTION_MAX_GLOBAL_PATHS} limit",
                self.global_paths.len()
            ));
        }
        if self.global_paths.iter().any(|path| {
            path.is_empty()
                || path.len() > CARGO_SELECTION_MAX_PATH_BYTES
                || path.chars().any(char::is_control)
        }) {
            return Err("cargo selection holds a workspace-wide path out of shape".into());
        }
        Ok(())
    }
}

/// #4452 S2: the recorded selection as the bounded agent list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CargoSelectionSummaryV1 {
    pub package_count: u32,
    /// The first [`CARGO_SELECTION_LIST_PACKAGES`] selected packages.
    pub packages: Vec<String>,
    pub all_members: bool,
}

impl CargoSelectionSummaryV1 {
    #[must_use]
    pub fn of(selection: &CargoPackageSelectionV1) -> Self {
        Self {
            package_count: u32::try_from(selection.packages.len()).unwrap_or(u32::MAX),
            packages: selection
                .packages
                .iter()
                .take(CARGO_SELECTION_LIST_PACKAGES)
                .cloned()
                .collect(),
            all_members: selection.all_members,
        }
    }
}

impl RollingQueueEntryV1 {
    /// #4452 S2: the cross-column rule of the gate, which SQLite cannot check
    /// on rows that predate the columns. The store applies it to every entry
    /// it writes, in the writing transaction.
    ///
    /// - `rsi`: no Cargo selection.
    /// - `generic_cargo`: no test filters (caller, derived) and no fix claims,
    ///   and either still deriving with no selection or settled with a valid
    ///   selection whose `head` is the entry's source.
    ///
    /// # Errors
    /// A short reason naming the breach.
    pub fn gate_invariant(&self) -> Result<(), String> {
        match self.gate {
            RollingQueueGate::Rsi => {
                if self.cargo_selection.is_some() {
                    return Err("an rsi entry carries no Cargo package selection".into());
                }
                Ok(())
            }
            RollingQueueGate::GenericCargo => {
                if self.carries_rsi_filters() {
                    return Err(
                        "a generic_cargo entry carries no test filters or fix claims".into(),
                    );
                }
                match (self.filters_state, &self.cargo_selection) {
                    (Some(QueueFiltersState::Deriving), None) => Ok(()),
                    (None, Some(selection)) => {
                        selection.validate()?;
                        if selection.head != self.source_commit {
                            return Err(
                                "the Cargo selection head is not the entry's source commit".into(),
                            );
                        }
                        Ok(())
                    }
                    _ => Err(
                        "a generic_cargo entry is either deriving without a selection or recorded with one"
                            .into(),
                    ),
                }
            }
        }
    }

    /// Test filters (caller, derived) or fix claims: what a `generic_cargo`
    /// entry never carries.
    fn carries_rsi_filters(&self) -> bool {
        !self.test_filters.is_empty()
            || !self.derived_test_filters.is_empty()
            || !self.fixes_tests.is_empty()
    }

    /// #4452 S2: [`Self::gate_invariant`] as the store refuses a breach of it:
    /// a generic entry with RSI filters or fix claims is refused
    /// [`QUEUE_GENERIC_CARGO_FILTERS_UNSUPPORTED`], any other breach
    /// `queue_invalid_request`. No entry is recorded either way.
    ///
    /// # Errors
    /// The refusal code, then the breach.
    pub fn gate_refusal(&self) -> Result<(), String> {
        self.gate_invariant().map_err(|breach| {
            if self.gate == RollingQueueGate::GenericCargo && self.carries_rsi_filters() {
                format!(
                    "{QUEUE_GENERIC_CARGO_FILTERS_UNSUPPORTED}: {breach}; a generic Cargo source is gated on the package selection the queue derives, so enqueue it with derive_filters:true and no test_filters, fixes_tests or fixes_issue; no entry was recorded"
                )
            } else {
                format!("{}: {breach}", super::QUEUE_INVALID_REQUEST)
            }
        })
    }

    /// #4452 S2: the recorded selection as the bounded agent list shows it.
    #[must_use]
    pub fn cargo_selection_summary(&self) -> Option<CargoSelectionSummaryV1> {
        self.cargo_selection
            .as_ref()
            .map(CargoSelectionSummaryV1::of)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{RollingQueueBinding, RollingQueueEntryState};
    use super::*;

    fn selection() -> CargoPackageSelectionV1 {
        CargoPackageSelectionV1 {
            base: "a".repeat(40),
            head: "b".repeat(40),
            packages: vec!["core".into(), "cli".into()],
            all_members: false,
            global_paths: Vec::new(),
            tool_sha256: "c".repeat(64),
        }
    }

    fn entry(gate: RollingQueueGate) -> RollingQueueEntryV1 {
        RollingQueueEntryV1 {
            issue: None,
            claim: None,
            id: uuid::Uuid::from_u128(1),
            sequence: 1,
            source_commit: "b".repeat(40),
            source_session_id: uuid::Uuid::from_u128(2),
            owner_epic_id: None,
            binding: RollingQueueBinding::Unbound,
            work_key: None,
            migration_version: None,
            hot_files: Vec::new(),
            test_filters: Vec::new(),
            derived_test_filters: Vec::new(),
            filter_derivation_requested: false,
            fixes_tests: Vec::new(),
            filters_state: None,
            provisional_proof: None,
            expedite_reason: None,
            unverified_reason: None,
            new_failures_judged: false,
            attested_by: None,
            gate,
            cargo_selection: None,
            state: RollingQueueEntryState::Queued,
            outcome: None,
            enqueued_at: "2026-10-27T00:00:00.000000000Z".into(),
            finished_at: None,
        }
    }

    #[test]
    fn gate_strings_match_the_schema_and_default_to_rsi() {
        for gate in [RollingQueueGate::Rsi, RollingQueueGate::GenericCargo] {
            assert_eq!(RollingQueueGate::parse(gate.as_str()), Some(gate));
            assert_eq!(
                serde_json::to_value(gate).unwrap(),
                serde_json::json!(gate.as_str())
            );
        }
        assert_eq!(RollingQueueGate::parse("cargo"), None);
        assert_eq!(RollingQueueGate::default(), RollingQueueGate::Rsi);
    }

    #[test]
    fn an_entry_written_before_the_gate_existed_reads_as_rsi() {
        let mut value = serde_json::to_value(entry(RollingQueueGate::Rsi)).unwrap();
        assert_eq!(value["gate"], "rsi");
        let object = value.as_object_mut().unwrap();
        object.remove("gate");
        object.remove("cargo_selection");
        let read: RollingQueueEntryV1 = serde_json::from_value(value).unwrap();
        assert_eq!(read.gate, RollingQueueGate::Rsi);
        assert_eq!(read.cargo_selection, None);
        assert_eq!(read, entry(RollingQueueGate::Rsi));
    }

    #[test]
    fn a_selection_is_validated_field_by_field() {
        assert_eq!(selection().validate(), Ok(()));
        let empty = CargoPackageSelectionV1 {
            packages: Vec::new(),
            ..selection()
        };
        assert_eq!(
            empty.validate(),
            Ok(()),
            "an empty selection is a selection"
        );
        let cases: Vec<(&str, CargoPackageSelectionV1)> = vec![
            (
                "base",
                CargoPackageSelectionV1 {
                    base: "A".repeat(40),
                    ..selection()
                },
            ),
            (
                "head",
                CargoPackageSelectionV1 {
                    head: "b".repeat(39),
                    ..selection()
                },
            ),
            (
                "tool_sha256",
                CargoPackageSelectionV1 {
                    tool_sha256: "c".repeat(40),
                    ..selection()
                },
            ),
            (
                "package name",
                CargoPackageSelectionV1 {
                    packages: vec![String::new()],
                    ..selection()
                },
            ),
            (
                "package name",
                CargoPackageSelectionV1 {
                    packages: vec!["a b".into()],
                    ..selection()
                },
            ),
            (
                "twice",
                CargoPackageSelectionV1 {
                    packages: vec!["a".into(), "a".into()],
                    ..selection()
                },
            ),
            (
                "without all_members",
                CargoPackageSelectionV1 {
                    global_paths: vec!["Cargo.lock".into()],
                    ..selection()
                },
            ),
            (
                "path",
                CargoPackageSelectionV1 {
                    all_members: true,
                    global_paths: vec!["a\nb".into()],
                    ..selection()
                },
            ),
            (
                "limit",
                CargoPackageSelectionV1 {
                    all_members: true,
                    global_paths: (0..=CARGO_SELECTION_MAX_GLOBAL_PATHS)
                        .map(|n| format!("p{n}"))
                        .collect(),
                    ..selection()
                },
            ),
        ];
        for (needle, case) in cases {
            let error = case.validate().unwrap_err();
            assert!(error.contains(needle), "{needle}: {error}");
        }
    }

    #[test]
    fn the_gate_invariant_holds_each_combination() {
        assert_eq!(entry(RollingQueueGate::Rsi).gate_invariant(), Ok(()));
        let mut rsi = entry(RollingQueueGate::Rsi);
        rsi.cargo_selection = Some(selection());
        assert!(rsi.gate_invariant().unwrap_err().contains("rsi entry"));

        let mut deriving = entry(RollingQueueGate::GenericCargo);
        deriving.filters_state = Some(QueueFiltersState::Deriving);
        assert_eq!(deriving.gate_invariant(), Ok(()));
        let mut recorded = entry(RollingQueueGate::GenericCargo);
        recorded.cargo_selection = Some(selection());
        assert_eq!(recorded.gate_invariant(), Ok(()));

        let mut neither = entry(RollingQueueGate::GenericCargo);
        assert!(
            neither
                .gate_invariant()
                .unwrap_err()
                .contains("either deriving")
        );
        neither.filters_state = Some(QueueFiltersState::Deriving);
        neither.cargo_selection = Some(selection());
        assert!(
            neither
                .gate_invariant()
                .unwrap_err()
                .contains("either deriving")
        );
        let mut selects = entry(RollingQueueGate::GenericCargo);
        selects.filters_state = Some(QueueFiltersState::LanderSelects);
        assert!(selects.gate_invariant().is_err());

        let mut filtered = recorded.clone();
        filtered.test_filters = vec!["rsid=rolling_queue".into()];
        assert!(
            filtered
                .gate_invariant()
                .unwrap_err()
                .contains("test filters")
        );
        let mut derived = recorded.clone();
        derived.derived_test_filters = vec!["rsid=rolling_queue".into()];
        assert!(
            derived
                .gate_invariant()
                .unwrap_err()
                .contains("test filters")
        );
        let mut claims = recorded.clone();
        claims.fixes_tests = vec!["a::b".into()];
        assert!(claims.gate_invariant().unwrap_err().contains("fix claims"));

        let mut other_head = recorded.clone();
        other_head.source_commit = "d".repeat(40);
        assert!(other_head.gate_invariant().unwrap_err().contains("head"));
        let mut malformed = recorded;
        malformed.cargo_selection = Some(CargoPackageSelectionV1 {
            tool_sha256: String::new(),
            ..selection()
        });
        assert!(
            malformed
                .gate_invariant()
                .unwrap_err()
                .contains("tool_sha256")
        );
    }

    /// The store refuses a breach with a code: filters or fix claims on a
    /// generic entry are `queue_generic_cargo_filters_unsupported`, every
    /// other breach `queue_invalid_request`; the list shows the selection.
    #[test]
    fn the_gate_refusal_names_its_code_and_the_list_its_selection() {
        let mut recorded = entry(RollingQueueGate::GenericCargo);
        recorded.cargo_selection = Some(selection());
        assert_eq!(recorded.gate_refusal(), Ok(()));
        assert_eq!(
            recorded.cargo_selection_summary(),
            Some(CargoSelectionSummaryV1::of(&selection()))
        );
        let mut claims = recorded.clone();
        claims.fixes_tests = vec!["a::b".into()];
        let refusal = claims.gate_refusal().unwrap_err();
        assert!(
            refusal.starts_with(QUEUE_GENERIC_CARGO_FILTERS_UNSUPPORTED)
                && refusal.contains("fix claims"),
            "{refusal}"
        );
        let mut other_head = recorded;
        other_head.source_commit = "d".repeat(40);
        let refusal = other_head.gate_refusal().unwrap_err();
        assert!(
            refusal.starts_with(super::super::QUEUE_INVALID_REQUEST) && refusal.contains("head"),
            "{refusal}"
        );
        let mut rsi = entry(RollingQueueGate::Rsi);
        assert_eq!(rsi.cargo_selection_summary(), None);
        rsi.cargo_selection = Some(selection());
        assert!(
            rsi.gate_refusal()
                .unwrap_err()
                .starts_with(super::super::QUEUE_INVALID_REQUEST)
        );
    }

    #[test]
    fn the_status_line_names_a_generic_entry_and_keeps_rsi_lines() {
        let short = "b".repeat(9);
        assert_eq!(
            entry(RollingQueueGate::Rsi).status_line(),
            format!("queue #1 {short}: queued")
        );
        let mut deriving = entry(RollingQueueGate::GenericCargo);
        deriving.filters_state = Some(QueueFiltersState::Deriving);
        assert_eq!(
            deriving.status_line(),
            format!("queue #1 {short} [generic_cargo: deriving]: queued")
        );
        let mut recorded = entry(RollingQueueGate::GenericCargo);
        recorded.cargo_selection = Some(CargoPackageSelectionV1 {
            all_members: true,
            global_paths: vec!["Cargo.lock".into()],
            ..selection()
        });
        assert_eq!(
            recorded.status_line(),
            format!("queue #1 {short} [generic_cargo: 2 package(s), all members]: queued")
        );
    }

    #[test]
    fn the_list_summary_is_bounded() {
        let wide = CargoPackageSelectionV1 {
            packages: (0..40).map(|n| format!("p{n:02}")).collect(),
            all_members: true,
            global_paths: vec!["Cargo.lock".into()],
            ..selection()
        };
        let summary = CargoSelectionSummaryV1::of(&wide);
        assert_eq!(summary.package_count, 40);
        assert_eq!(summary.packages.len(), CARGO_SELECTION_LIST_PACKAGES);
        assert_eq!(summary.packages[0], "p00");
        assert!(summary.all_members);
    }
}
