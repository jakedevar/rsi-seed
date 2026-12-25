//! App-integrated settings registry tests and the compatible public registry path.
//! The reusable implementation and its types have a single owner in `rsi-tui-base`.

pub use rsi_tui_base::settings_registry::{
    SETTINGS, SettingApply, SettingId, SettingKind, SettingOwner, SettingSpec, SettingsGroup,
    SettingsSection,
};

#[cfg(test)]
#[allow(clippy::expect_used)] // Test fixtures fail loudly on a broken invariant.
mod tests {
    use super::*;
    use rsi_common::daemon_config_catalog::{
        DAEMON_CONFIG_FIELDS, OperatorSurface, daemon_field_spec,
    };
    use std::collections::BTreeMap;

    #[test]
    fn reexports_share_registry_types_and_static_data() {
        use rsi_tui_base::settings_registry as base;

        let group: SettingsGroup = base::SettingsGroup::SafetyAndSpend;
        let section: SettingsSection = base::SettingsSection::ThemeColors;
        let spec: &SettingSpec = &base::SETTINGS[0];
        let id: SettingId = spec.id;
        let kind: SettingKind = spec.kind;
        let owner: SettingOwner = spec.owner;
        let apply: SettingApply = spec.apply;
        assert!(std::ptr::eq(SETTINGS, base::SETTINGS));
        assert_eq!(id, SettingId::BuiltInTheme);
        assert_eq!(kind, SettingKind::Cycle);
        assert_eq!(owner, SettingOwner::Tui);
        assert_eq!(apply, SettingApply::Immediate);
        assert_eq!(
            serde_json::to_string(&group).unwrap(),
            "\"safety_and_spend\""
        );
        assert_eq!(serde_json::to_string(&section).unwrap(), "\"theme_colors\"");
        assert_eq!(
            serde_json::from_str::<base::SettingsGroup>("\"safety_and_spend\"").unwrap(),
            group
        );
        assert_eq!(
            serde_json::from_str::<base::SettingsSection>("\"theme_colors\"").unwrap(),
            section
        );
    }

    /// Sources of TUI files that may be named as an `Elsewhere` writer.
    const WRITER_SOURCES: &[(&str, &str)] = &[
        (
            "action_handler/daemon_config.rs",
            include_str!("action_handler/daemon_config.rs"),
        ),
        (
            "action_handler/aws_setup.rs",
            include_str!("action_handler/aws_setup.rs"),
        ),
    ];

    /// Whether `source` contains a daemon-config write call whose arguments
    /// name `field` (the write starts within the call's first 300 bytes).
    fn writes_field(source: &str, field: &str) -> bool {
        let quoted = format!("\"{field}\"");
        ["update_daemon_config(", "sync_config_field("]
            .iter()
            .flat_map(|call| source.match_indices(call))
            .any(|(offset, _)| {
                let end = (offset + 300).min(source.len());
                source
                    .get(offset..end)
                    .is_some_and(|window| window.contains(&quoted))
            })
    }

    /// #2236: a daemon-owned row with no cached page entry would be skipped
    /// by the page without a trace. Every such row has its entry.
    #[test]
    fn every_daemon_owned_row_has_a_page_entry() {
        let entries = crate::settings::DaemonFeatureEntry::defaults();
        for spec in SETTINGS {
            if let Some(field) = crate::settings_keys::daemon_feature_field_for(spec.id) {
                assert!(
                    entries.iter().any(|entry| entry.field == field),
                    "{:?} ({field}) has a page entry",
                    spec.id
                );
            }
        }
    }

    /// The write proof recognises real TUI writers.
    #[test]
    fn writer_proof_recognises_real_daemon_config_writes() {
        let (_, source) = WRITER_SOURCES[0];
        assert!(writes_field(source, "system_prompt_preset"));
        assert!(writes_field(source, "title_model_local"));
    }

    /// T10 (rsi side): every catalogued `SettingsPage` daemon field is written
    /// by exactly one settings row; every `Elsewhere` field names a pinned TUI
    /// file proven to write it; every field without a TUI editor is listed in
    /// the manual's gap table with how it is set today; and each daemon row's
    /// apply class is the catalog's class.
    #[test]
    fn every_daemon_catalog_field_has_one_surface() {
        let mut claims: BTreeMap<&str, Vec<SettingId>> = BTreeMap::new();
        for spec in SETTINGS {
            for field in spec.owner.daemon_fields() {
                claims.entry(field).or_default().push(spec.id);
                let catalog = daemon_field_spec(field)
                    .unwrap_or_else(|| panic!("{:?} writes uncatalogued field {field}", spec.id));
                assert_eq!(
                    spec.apply,
                    SettingApply::Daemon(catalog.apply),
                    "{:?} apply class matches the catalog for {field}",
                    spec.id
                );
            }
        }
        let gap_rows: Vec<Vec<String>> = crate::manual::model::build_manual()
            .daemon_field_gap_rows()
            .to_vec();
        // Fields whose settings rows left with a cut subsystem (#1380 step 7:
        // cold storage and the remote gateway's media retention). The core's
        // catalog still lists them as a settings page; this terminal has no
        // row for them.
        const CUT_SURFACES: &[&str] = &[
            "cold_archive_enabled",
            "cold_archive_after_days",
            "cold_archive_dir",
            "remote_media_retention_referenced_days",
        ];
        for catalog in DAEMON_CONFIG_FIELDS {
            if CUT_SURFACES.contains(&catalog.field) {
                assert!(
                    !claims.contains_key(catalog.field),
                    "{} left with its subsystem and has no settings row",
                    catalog.field
                );
                continue;
            }
            match catalog.operator_surface {
                OperatorSurface::SettingsPage => assert_eq!(
                    claims.get(catalog.field).map(Vec::len),
                    Some(1),
                    "{} has exactly one settings row",
                    catalog.field
                ),
                OperatorSurface::Elsewhere { surface, writer } => {
                    let source = WRITER_SOURCES
                        .iter()
                        .find(|(path, _)| *path == writer)
                        .map_or_else(
                            || panic!("{} writer {writer} is pinned", catalog.field),
                            |(_, source)| *source,
                        );
                    assert!(
                        writes_field(source, catalog.field),
                        "{} is written by {surface} ({writer})",
                        catalog.field
                    );
                }
                OperatorSurface::NoTuiEditor { set_via, tracking } => {
                    assert!(
                        gap_rows.contains(&vec![
                            crate::manual::model::code(catalog.field),
                            set_via.to_string(),
                            tracking.to_string(),
                        ]),
                        "{} is listed in the manual's no-editor table",
                        catalog.field
                    );
                }
            }
        }
    }
}
