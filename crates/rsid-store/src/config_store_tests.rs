//! The runtime `config` tests that open a `Store` (#7189): `config` moved to
//! `rsid-config` below the store, so the tests that persist a setting through
//! `store::daemon_settings` and read it back after a restart stay here. The rest
//! of `config`'s tests live with it in `rsid-config`.

use crate::config::*;
use rsi_common::bedrock_model::BedrockEngine;
use rsi_common::types::SessionProvider;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn context_rotation_defaults_on_and_preserves_saved_false_after_restart() {
    use crate::store::Store;
    use crate::store::daemon_settings::{
        apply_persisted_runtime_config, persist_runtime_config_field,
    };

    let field = "context_rotation_enabled";
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("seed.db");
    let store = Store::open(&path).unwrap();
    let mut boot = Config::default();
    boot.context_rotation_enabled = true;
    let runtime = RuntimeConfig::from_config(&boot);
    apply_persisted_runtime_config(&store, &runtime).unwrap();
    assert_eq!(store.get_daemon_setting(field).unwrap(), None);
    assert_eq!(runtime.to_json()[field], true);

    runtime
        .update_field(field, &serde_json::json!(false))
        .unwrap();
    persist_runtime_config_field(&store, &runtime, field).unwrap();
    drop(store);

    let reopened = Store::open(&path).unwrap();
    let restarted = RuntimeConfig::from_config(&boot);
    apply_persisted_runtime_config(&reopened, &restarted).unwrap();
    boot.apply_runtime_config_snapshot(&restarted);
    assert_eq!(restarted.to_json()[field], false);
    assert!(!boot.context_rotation_enabled);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn retired_recursive_dag_settings_do_not_disrupt_startup_replay() {
    let store = crate::store::Store::open_in_memory().unwrap();
    let retired = [
        "recursive_dag_recovery_controls_enabled",
        "recursive_dag_scheduler_controls_enabled",
        "recursive_dag_cancellation_controls_enabled",
        "recursive_dag_live_scheduler_control_enabled",
        "recursive_dag_run_lease_ttl_ms",
        "recursive_dag_max_concurrent_graphs",
        "gv_render_recursive_origin",
        "gv_info_dashboard",
    ];
    for key in retired {
        store.set_daemon_setting(key, "true").unwrap();
    }
    store
        .set_daemon_setting("structured_handoff_default", "true")
        .unwrap();

    let runtime = RuntimeConfig::from_config(&Config::default());
    let applied =
        crate::store::daemon_settings::apply_persisted_runtime_config(&store, &runtime).unwrap();

    assert_eq!(applied, 1);
    assert!(runtime.structured_handoff_default_enabled());
    for key in retired {
        assert_eq!(
            store.get_daemon_setting(key).unwrap().as_deref(),
            Some("true")
        );
        assert_eq!(
            runtime.update_field(key, &serde_json::json!(true)),
            Ok(false)
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn source_settlement_settings_default_on_and_share_a_persisted_disk_threshold() {
    let store = crate::store::Store::open_in_memory().unwrap();
    let config = RuntimeConfig::from_config(&Config::default());
    assert_eq!(
        config.to_json()["source_worktree_auto_settlement_enabled"],
        true
    );
    assert_eq!(config.to_json()["disk_pressure_min_free_gb"], 100);
    for (field, value) in [
        (
            "source_worktree_auto_settlement_enabled",
            serde_json::json!(false),
        ),
        ("disk_pressure_min_free_gb", serde_json::json!(20)),
    ] {
        config.update_field(field, &value).unwrap();
        crate::store::daemon_settings::persist_runtime_config_field(&store, &config, field)
            .unwrap();
    }
    for value in [
        serde_json::json!(0),
        serde_json::json!(4097),
        serde_json::json!(-1),
        serde_json::json!(2.5),
        serde_json::json!("20"),
    ] {
        assert!(
            config
                .update_field("disk_pressure_min_free_gb", &value)
                .is_err()
        );
    }
    assert!(
        config
            .update_field(
                "source_worktree_auto_settlement_enabled",
                &serde_json::json!("off")
            )
            .is_err()
    );
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    assert_eq!(
        restarted.to_json()["source_worktree_auto_settlement_enabled"],
        false
    );
    assert_eq!(restarted.to_json()["disk_pressure_min_free_gb"], 20);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn cache_reclaim_watermark_defaults_to_110_and_round_trips_live_and_restart() {
    let store = crate::store::Store::open_in_memory().unwrap();
    let config = RuntimeConfig::from_config(&Config::default());
    let field = "cache_reclaim_min_free_gib";
    assert_eq!(config.to_json()[field], 110);
    for value in [0, 117, 4096] {
        config
            .update_field(field, &serde_json::json!(value))
            .unwrap();
        crate::store::daemon_settings::persist_runtime_config_field(&store, &config, field)
            .unwrap();
        assert_eq!(
            config.cache_reclaim_min_free_gib.load(Ordering::Relaxed),
            value
        );
        let restarted = RuntimeConfig::from_config(&Config::default());
        crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
        assert_eq!(restarted.to_json()[field], value);
    }
    for value in [
        serde_json::json!(4097),
        serde_json::json!(-1),
        serde_json::json!(1.5),
        serde_json::json!("110"),
    ] {
        assert!(config.update_field(field, &value).is_err());
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn governor_settings_default_to_cargo_slot_and_validate() {
    let config = RuntimeConfig::from_config(&Config::default());
    assert_eq!(
        config.governor_policy(),
        crate::store_support::config_types::GovernorPolicy::default()
    );
    for (field, good, bad) in [
        ("governor_build_slots", 6, 0),
        ("governor_lander_slots", 3, 17),
        ("governor_check_slots", 3, 0),
        ("governor_max_load", 48, 5000),
        ("governor_min_free_disk_gb", 50, 9000),
        ("root_min_free_gb", 75, 9000),
        ("governor_min_avail_mem_gb", 24, 9000),
        ("governor_max_workers_slice_gb", 36, 0),
    ] {
        assert!(PERSISTED_RUNTIME_CONFIG_FIELDS.contains(&field), "{field}");
        assert!(config.update_field(field, &serde_json::json!(good)).is_ok());
        assert_eq!(
            config.persisted_field_value(field),
            Some(serde_json::json!(good))
        );
        assert!(config.update_field(field, &serde_json::json!(bad)).is_err());
        assert_eq!(
            config.to_json()[field],
            good,
            "{field} keeps accepted value"
        );
    }
    assert_eq!(config.governor_policy().build_slots, 6);
    // The macOS job capacity gate reads the live values (#2951); a
    // rejected write leaves the published value as it was.
    let gate = crate::store_support::config_types::GovernorPolicy::live_job_gate();
    assert_eq!((gate.build_slots, gate.min_avail_mem_gb), (6, 24));
    assert_eq!(gate.min_free_disk_gb, 50);
    assert_eq!(gate.root_min_free_gb, 75);
    assert!(
        config
            .update_field("governor_min_free_disk_gb", &serde_json::json!(0))
            .is_ok()
    );
    assert_eq!(
        crate::store_support::config_types::GovernorPolicy::live_job_gate().min_free_disk_gb,
        0
    );
    assert!(
        config
            .update_field("governor_build_slots", &serde_json::json!(0))
            .is_err()
    );
    assert_eq!(
        crate::store_support::config_types::GovernorPolicy::live_job_gate().build_slots,
        6
    );
    crate::store_support::config_types::GovernorPolicy::platform_default().publish_live_job_gate();
}

/// #2384 (S5): the cold-archive settings default on / 14 days / default dir,
/// validate on write, persist, and survive a restart; an operator's opt-out
/// persists as `false` and survives it too.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn cold_archive_settings_default_on_validate_persist_and_publish() {
    for field in [
        "cold_archive_enabled",
        "cold_archive_after_days",
        "cold_archive_dir",
    ] {
        assert!(PERSISTED_RUNTIME_CONFIG_FIELDS.contains(&field), "{field}");
        assert!(is_persisted_runtime_config_field(field), "{field}");
    }
    let config = RuntimeConfig::from_config(&Config::default());
    let json = config.to_json();
    assert_eq!(
        json["cold_archive_enabled"], true,
        "S5: the archive ships on"
    );
    assert_eq!(json["cold_archive_after_days"], 14);
    assert_eq!(json["cold_archive_dir"], "");

    for bad in [
        serde_json::json!(2),
        serde_json::json!(3651),
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(14.5),
        serde_json::json!("14"),
        serde_json::json!(null),
    ] {
        assert!(
            config
                .update_field("cold_archive_after_days", &bad)
                .is_err(),
            "{bad}"
        );
    }
    assert_eq!(
        config.cold_archive_after_days.load(Ordering::Relaxed),
        14,
        "a rejected value keeps the accepted one"
    );
    for good in [3, 14, 30, 3650] {
        config
            .update_field("cold_archive_after_days", &serde_json::json!(good))
            .unwrap();
        assert_eq!(
            config.persisted_field_value("cold_archive_after_days"),
            Some(serde_json::json!(good))
        );
    }
    for bad in [serde_json::json!("true"), serde_json::json!(1)] {
        assert!(
            config.update_field("cold_archive_enabled", &bad).is_err(),
            "{bad}"
        );
    }
    let sandbox_path = rsi_common::identity::data_dir()
        .join("sandboxes")
        .join("abc")
        .join("archive");
    for bad in [
        serde_json::json!("archive"),
        serde_json::json!("./archive"),
        serde_json::json!("/var/lib/rsi/.git/archive"),
        serde_json::json!("/var/lib/rsi\narchive"),
        // `..` and `.` are another spelling of a path (#2435).
        serde_json::json!("/var/lib/rsi/../archive"),
        serde_json::json!("/var/lib/rsi/./archive"),
        serde_json::json!(sandbox_path.display().to_string()),
        serde_json::json!(7),
    ] {
        assert!(
            config.update_field("cold_archive_dir", &bad).is_err(),
            "{bad}"
        );
    }

    let store = crate::store::Store::open_in_memory().unwrap();
    for (field, value) in [
        ("cold_archive_enabled", serde_json::json!(false)),
        ("cold_archive_after_days", serde_json::json!(30)),
        (
            "cold_archive_dir",
            serde_json::json!("/var/lib/rsi-archive"),
        ),
    ] {
        config.update_field(field, &value).unwrap();
        crate::store::daemon_settings::persist_runtime_config_field(&store, &config, field)
            .unwrap();
    }
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    assert_eq!(
        restarted.to_json()["cold_archive_enabled"],
        false,
        "an operator's opt-out survives a restart"
    );
    assert_eq!(restarted.to_json()["cold_archive_after_days"], 30);
    assert_eq!(
        restarted.to_json()["cold_archive_dir"],
        "/var/lib/rsi-archive"
    );

    config
        .update_field("cold_archive_dir", &serde_json::Value::Null)
        .unwrap();
    assert_eq!(config.to_json()["cold_archive_dir"], "");
}

/// #2384 (S5): the actual default path. A store that never saw the switch (no
/// persisted row, as on a hub that never touched the setting) runs the archive;
/// other persisted settings do not change that; an explicit choice, off or on,
/// is what a restart then reads.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_store_with_no_cold_archive_setting_row_archives_and_an_explicit_choice_wins() {
    assert!(crate::store::cold_archive::COLD_ARCHIVE_ENABLED_DEFAULT);
    let store = crate::store::Store::open_in_memory().unwrap();

    let fresh = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &fresh).unwrap();
    assert!(
        fresh.cold_archive_enabled.load(Ordering::Relaxed),
        "no persisted row: the shipped default"
    );
    assert_eq!(fresh.to_json()["cold_archive_enabled"], true);

    // Another cold-archive setting is persisted; the switch still has no row.
    let config = RuntimeConfig::from_config(&Config::default());
    config
        .update_field("cold_archive_after_days", &serde_json::json!(20))
        .unwrap();
    crate::store::daemon_settings::persist_runtime_config_field(
        &store,
        &config,
        "cold_archive_after_days",
    )
    .unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    assert_eq!(restarted.to_json()["cold_archive_after_days"], 20);
    assert_eq!(restarted.to_json()["cold_archive_enabled"], true);

    // An explicit choice is what the next start reads, in either direction.
    for choice in [false, true] {
        config
            .update_field("cold_archive_enabled", &serde_json::json!(choice))
            .unwrap();
        crate::store::daemon_settings::persist_runtime_config_field(
            &store,
            &config,
            "cold_archive_enabled",
        )
        .unwrap();
        let next = RuntimeConfig::from_config(&Config::default());
        crate::store::daemon_settings::apply_persisted_runtime_config(&store, &next).unwrap();
        assert_eq!(next.to_json()["cold_archive_enabled"], choice, "{choice}");
    }
}

/// #2763: the four subagent-governance settings default to "unset",
/// persist, round-trip every accepted value and reject the rest while
/// keeping the accepted one.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn subagent_governance_defaults_persists_and_validates() {
    use crate::store_support::provider_settings::SubagentCaps;
    for field in [
        "claude_subagent_model",
        "claude_max_concurrent_subagents",
        "codex_subagent_model",
        "codex_max_concurrent_subagents",
    ] {
        assert!(PERSISTED_RUNTIME_CONFIG_FIELDS.contains(&field), "{field}");
    }
    let config = RuntimeConfig::from_config(&Config::default());
    let json = config.to_json();
    assert_eq!(json["claude_subagent_model"], "");
    assert_eq!(json["claude_max_concurrent_subagents"], 0);
    assert_eq!(json["codex_subagent_model"], "");
    assert_eq!(json["codex_max_concurrent_subagents"], 0);
    assert!(config.claude_subagent_caps().is_default());
    assert!(config.codex_subagent_caps().is_default());

    for (model_field, cap_field) in [
        ("claude_subagent_model", "claude_max_concurrent_subagents"),
        ("codex_subagent_model", "codex_max_concurrent_subagents"),
    ] {
        for good in [
            "haiku",
            "sonnet[1m]",
            "claude-haiku-4-5",
            "us.anthropic.m:0",
            "  gpt-5.1-mini  ",
            "",
        ] {
            assert!(
                config
                    .update_field(model_field, &serde_json::json!(good))
                    .is_ok(),
                "{model_field} {good:?}"
            );
            assert_eq!(
                config.persisted_field_value(model_field),
                Some(serde_json::json!(good.trim()))
            );
        }
        config
            .update_field(model_field, &serde_json::json!("haiku"))
            .unwrap();
        for bad in [
            serde_json::json!("two words"),
            serde_json::json!("a\"b"),
            serde_json::json!("a\\b"),
            serde_json::json!("a=b"),
            serde_json::json!("line\nbreak"),
            serde_json::json!("x".repeat(129)),
            serde_json::json!(7),
            serde_json::json!(true),
            serde_json::Value::Null,
        ] {
            assert!(
                config.update_field(model_field, &bad).is_err(),
                "{model_field} {bad}"
            );
        }
        assert_eq!(
            config.persisted_field_value(model_field),
            Some(serde_json::json!("haiku")),
            "a rejected value keeps the accepted one"
        );

        for good in [0, 1, 4, 100] {
            assert!(
                config
                    .update_field(cap_field, &serde_json::json!(good))
                    .is_ok(),
                "{cap_field} {good}"
            );
            assert_eq!(
                config.persisted_field_value(cap_field),
                Some(serde_json::json!(good))
            );
        }
        for bad in [
            serde_json::json!(101),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("4"),
            serde_json::json!(true),
            serde_json::Value::Null,
        ] {
            assert!(
                config.update_field(cap_field, &bad).is_err(),
                "{cap_field} {bad}"
            );
        }
        assert_eq!(
            config.persisted_field_value(cap_field),
            Some(serde_json::json!(100)),
            "a rejected value keeps the accepted one"
        );
    }
    assert_eq!(
        config.claude_subagent_caps(),
        SubagentCaps {
            model: Some("haiku".to_string()),
            max_concurrent: Some(100),
        }
    );
    assert_eq!(
        config.claude_subagent_caps().describe(),
        "subagent model haiku, at most 100 concurrent"
    );
    // Each provider reads its own pair.
    config
        .update_field("claude_max_concurrent_subagents", &serde_json::json!(0))
        .unwrap();
    config
        .update_field("claude_subagent_model", &serde_json::json!(""))
        .unwrap();
    assert!(config.claude_subagent_caps().is_default());
    assert!(!config.codex_subagent_caps().is_default());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn worker_target_budget_defaults_validates_persists_and_publishes_live() {
    use rsid_core::worker_target_budget as budget;
    let field = "worker_target_max_gib";
    let store = crate::store::Store::open_in_memory().unwrap();
    let config = RuntimeConfig::from_config(&Config::default());
    assert!(PERSISTED_RUNTIME_CONFIG_FIELDS.contains(&field));
    assert_eq!(config.to_json()[field], 40);
    for value in [0, 10, 500, 40] {
        config
            .update_field(field, &serde_json::json!(value))
            .unwrap();
        assert_eq!(
            budget::current_bytes(),
            (value > 0).then_some(value * 1_073_741_824)
        );
        crate::store::daemon_settings::persist_runtime_config_field(&store, &config, field)
            .unwrap();
        let restarted = RuntimeConfig::from_config(&Config::default());
        crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
        assert_eq!(restarted.to_json()[field], value);
    }
    for value in [
        serde_json::json!(9),
        serde_json::json!(501),
        serde_json::json!(-1),
        serde_json::json!(40.5),
        serde_json::json!("40"),
    ] {
        assert!(config.update_field(field, &value).is_err());
    }
    assert_eq!(config.to_json()[field], 40);
    assert_eq!(budget::current_bytes(), Some(40 * 1_073_741_824));
}

/// #3154: the OpenRouter spend ceiling defaults to off with an 80% warn
/// line, validates the cap and the percent, and the armed cap with its
/// baseline and arming time survives a restart; turning the cap off
/// forgets the baseline.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn openrouter_spend_cap_validates_and_survives_a_restart() {
    for field in [
        "openrouter_spend_cap_usd",
        "openrouter_spend_warn_pct",
        "openrouter_spend_baseline_usd",
        "openrouter_spend_armed_at",
    ] {
        assert!(PERSISTED_RUNTIME_CONFIG_FIELDS.contains(&field), "{field}");
    }
    let config = RuntimeConfig::from_config(&Config::default());
    let off = config.openrouter_spend_config();
    assert_eq!((off.cap_usd, off.warn_pct), (0.0, 80));
    assert!(off.baseline.is_none());
    assert_eq!(config.to_json()["openrouter_spend_cap_usd"], 0);
    assert_eq!(config.to_json()["openrouter_spend_warn_pct"], 80);

    for bad in [
        serde_json::json!(-1),
        serde_json::json!(1_000_000),
        serde_json::json!("NaN"),
        serde_json::json!("lots"),
        serde_json::json!(true),
    ] {
        assert!(
            config
                .update_field("openrouter_spend_cap_usd", &bad)
                .is_err(),
            "{bad}"
        );
    }
    for bad in [
        serde_json::json!(0),
        serde_json::json!(101),
        serde_json::json!(79.5),
        serde_json::json!("most"),
    ] {
        assert!(
            config
                .update_field("openrouter_spend_warn_pct", &bad)
                .is_err(),
            "{bad}"
        );
    }
    config
        .update_field("openrouter_spend_warn_pct", &serde_json::json!("90%"))
        .unwrap();
    assert_eq!(config.openrouter_spend_config().warn_pct, 90);

    // Arm: the operator RPC records the fresh probe as the baseline.
    let armed_at = chrono::Utc::now();
    config.arm_openrouter_spend_cap(100.0, 514.968, armed_at);
    let store = crate::store::Store::open_in_memory().unwrap();
    for field in [
        "openrouter_spend_baseline_usd",
        "openrouter_spend_armed_at",
        "openrouter_spend_cap_usd",
        "openrouter_spend_warn_pct",
    ] {
        crate::store::daemon_settings::persist_runtime_config_field(&store, &config, field)
            .unwrap();
    }
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    let back = restarted.openrouter_spend_config();
    assert_eq!(back.cap_usd, 100.0);
    assert_eq!(back.warn_pct, 90);
    let (baseline, at) = back.baseline.expect("the baseline survives a restart");
    assert!((baseline - 514.968).abs() < 1e-9);
    assert_eq!(at, armed_at, "the arming time survives to the nanosecond");

    // Off forgets the baseline, so the next arming re-baselines.
    restarted
        .update_field("openrouter_spend_cap_usd", &serde_json::json!(0))
        .unwrap();
    let disarmed = restarted.openrouter_spend_config();
    assert_eq!(disarmed.cap_usd, 0.0);
    assert!(disarmed.baseline.is_none());
    assert_eq!(restarted.to_json()["openrouter_spend_baseline_usd"], 0.0);
    assert_eq!(restarted.to_json()["openrouter_spend_armed_at"], "");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn completed_transcript_cache_cap_accepts_zero_and_survives_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("seed.db");
    let store = crate::store::Store::open(&path).unwrap();
    let runtime = RuntimeConfig::from_config(&Config::default());
    let field = "completed_transcript_cache_max_bytes";
    assert_eq!(
        runtime.to_json()[field],
        COMPLETED_TRANSCRIPT_CACHE_MAX_BYTES_DEFAULT
    );
    assert!(runtime.update_field(field, &serde_json::json!(-1)).is_err());
    assert!(runtime.update_field(field, &serde_json::json!(0)).unwrap());
    crate::store::daemon_settings::persist_runtime_config_field(&store, &runtime, field).unwrap();
    drop(store);
    let reopened = crate::store::Store::open(&path).unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&reopened, &restarted).unwrap();
    assert_eq!(restarted.to_json()[field], 0);
}

/// Issue #692: the launch-model allowlist defaults to empty (unrestricted),
/// validates on write, appears in `GetDaemonConfig`, and survives a daemon
/// restart through the durable `daemon_settings` row.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn launch_model_allowlist_validates_round_trips_and_survives_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("seed.db");
    let store = crate::store::Store::open(&path).unwrap();
    let runtime = RuntimeConfig::from_config(&Config::default());
    let field = "launch_model_allowlist";
    assert_eq!(runtime.to_json()[field], serde_json::json!([]));

    for bad in [
        serde_json::json!(7),
        serde_json::json!([1]),
        serde_json::json!([""]),
        serde_json::json!({"model": "x"}),
    ] {
        runtime
            .update_field(field, &bad)
            .expect_err("a malformed allowlist must be refused");
        assert!(runtime.launch_model_allowlist.read().is_empty());
    }

    assert!(
        runtime
            .update_field(field, &serde_json::json!("gpt-6-sol, z-ai/glm-5.3-flashx"))
            .unwrap()
    );
    assert_eq!(
        runtime.to_json()[field],
        serde_json::json!(["gpt-6-sol", "z-ai/glm-5.3-flashx"])
    );
    crate::store::daemon_settings::persist_runtime_config_field(&store, &runtime, field).unwrap();
    drop(store);

    let reopened = crate::store::Store::open(&path).unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&reopened, &restarted).unwrap();
    assert_eq!(
        restarted.to_json()[field],
        serde_json::json!(["gpt-6-sol", "z-ai/glm-5.3-flashx"])
    );

    assert!(
        runtime
            .update_field(field, &serde_json::Value::Null)
            .unwrap()
    );
    assert_eq!(runtime.to_json()[field], serde_json::json!([]));
}

/// Issue #1407: `provider_profile` and `bedrock_region` validate on write,
/// round-trip through `GetDaemonConfig` and survive a restart; the profile
/// drives `launch_model_refusal` and the region drives Bedrock region
/// resolution ahead of the environment.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn provider_profile_and_bedrock_region_validate_round_trip_and_survive_restart() {
    use rsi_common::provider_profile::{AWS_ONLY_DEFAULT_MODEL, PROVIDER_PROFILE_REFUSED};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("seed.db");
    let store = crate::store::Store::open(&path).unwrap();
    let runtime = RuntimeConfig::from_config(&Config::default());
    assert_eq!(runtime.to_json()["provider_profile"], "all");
    assert_eq!(runtime.to_json()["bedrock_region"], "");
    assert_eq!(
        runtime.launch_model_refusal(SessionProvider::Codex, Some("gpt-6-sol")),
        None,
        "`all` admits every provider"
    );
    for bad in [serde_json::json!("aws"), serde_json::json!(1)] {
        runtime
            .update_field("provider_profile", &bad)
            .expect_err("a malformed profile is refused");
    }
    for bad in [serde_json::json!("US East"), serde_json::json!(true)] {
        runtime
            .update_field("bedrock_region", &bad)
            .expect_err("a malformed region is refused");
    }
    runtime
        .update_field("provider_profile", &serde_json::json!("aws_only"))
        .unwrap();
    runtime
        .update_field("bedrock_region", &serde_json::json!("eu-central-1"))
        .unwrap();
    let refusal = runtime
        .launch_model_refusal(SessionProvider::Codex, Some("gpt-6-sol"))
        .expect("aws_only refuses Codex");
    assert!(refusal.starts_with(PROVIDER_PROFILE_REFUSED), "{refusal}");
    assert_eq!(
        runtime.launch_model_refusal(SessionProvider::Claude, Some(AWS_ONLY_DEFAULT_MODEL)),
        None
    );
    let vault = crate::vault::VaultHandleBuilder::new(Arc::clone(&runtime.vault_settings))
        .env(|_| None)
        .open()
        .unwrap();
    assert_eq!(
        crate::bedrock::region_from(&vault).as_deref(),
        Ok("eu-central-1")
    );
    for field in ["provider_profile", "bedrock_region"] {
        crate::store::daemon_settings::persist_runtime_config_field(&store, &runtime, field)
            .unwrap();
    }
    drop(store);

    let reopened = crate::store::Store::open(&path).unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&reopened, &restarted).unwrap();
    assert_eq!(restarted.to_json()["provider_profile"], "aws_only");
    assert_eq!(restarted.to_json()["bedrock_region"], "eu-central-1");
    restarted
        .update_field("bedrock_region", &serde_json::Value::Null)
        .unwrap();
    assert_eq!(restarted.vault_settings.bedrock_region(), None);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn codegraph_indexing_persists_through_daemon_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("seed.db");
    let store = crate::store::Store::open(&path).unwrap();
    let runtime = RuntimeConfig::from_config(&Config::default());
    runtime
        .update_field("codegraph_indexing_enabled", &serde_json::json!(true))
        .unwrap();
    assert!(
        crate::store::daemon_settings::persist_runtime_config_field(
            &store,
            &runtime,
            "codegraph_indexing_enabled",
        )
        .unwrap()
    );
    assert_eq!(
        store
            .get_daemon_setting("codegraph_indexing_enabled")
            .unwrap()
            .as_deref(),
        Some("true")
    );
    drop(store);

    let reopened = crate::store::Store::open(&path).unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    let shared = Arc::clone(&restarted.codegraph_indexing_enabled);
    assert_eq!(restarted.to_json()["codegraph_indexing_enabled"], false);
    crate::store::daemon_settings::apply_persisted_runtime_config(&reopened, &restarted).unwrap();
    assert_eq!(restarted.to_json()["codegraph_indexing_enabled"], true);
    assert!(shared.load(Ordering::Relaxed));

    restarted
        .update_field("codegraph_indexing_enabled", &serde_json::json!(false))
        .unwrap();
    assert!(!shared.load(Ordering::Relaxed));
    crate::store::daemon_settings::persist_runtime_config_field(
        &reopened,
        &restarted,
        "codegraph_indexing_enabled",
    )
    .unwrap();
    drop(reopened);

    let reopened = crate::store::Store::open(&path).unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&reopened, &restarted).unwrap();
    assert_eq!(restarted.to_json()["codegraph_indexing_enabled"], false);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn openrouter_route_settings_survive_daemon_restart() {
    let directory = tempfile::tempdir().unwrap();
    let store =
        crate::store::Store::open_test_fixture(&directory.path().join("settings.db")).unwrap();
    let active = RuntimeConfig::from_config(&Config::default());
    for (field, value) in [
        ("api_route.openrouter", serde_json::json!("harness")),
        (
            "api_route.openrouter.qwen/qwen3-coder-next",
            serde_json::json!("codex_cli"),
        ),
        ("api_route.fallback", serde_json::json!(false)),
    ] {
        active.update_field(field, &value).unwrap();
        crate::store::daemon_settings::persist_runtime_config_field(&store, &active, field)
            .unwrap();
    }
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    assert_eq!(
        restarted
            .openrouter_route_resolution("z-ai/glm-5.3-flashx")
            .0,
        OpenRouterRoute::Harness
    );
    assert_eq!(
        restarted
            .openrouter_route_resolution("qwen/qwen3-coder-next")
            .0,
        OpenRouterRoute::CodexCli
    );
    assert!(!restarted.bedrock_fallback_enabled());
}

/// #3141 (e): both per-provider keys, and the legacy alias, persist across a
/// restart; an old persisted legacy `true` leaves OpenRouter fallback off.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn per_provider_route_fallback_keys_survive_daemon_restart() {
    let directory = tempfile::tempdir().unwrap();
    let store =
        crate::store::Store::open_test_fixture(&directory.path().join("settings.db")).unwrap();
    for field in [
        "api_route.fallback",
        "api_route.fallback.openrouter",
        "api_route.fallback.bedrock",
    ] {
        assert!(is_persisted_runtime_config_field(field), "{field}");
    }
    let active = RuntimeConfig::from_config(&Config::default());
    for (field, value) in [
        ("api_route.fallback.openrouter", serde_json::json!(true)),
        ("api_route.fallback.bedrock", serde_json::json!(false)),
    ] {
        active.update_field(field, &value).unwrap();
        crate::store::daemon_settings::persist_runtime_config_field(&store, &active, field)
            .unwrap();
    }
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    assert!(restarted.openrouter_fallback_enabled());
    assert!(!restarted.bedrock_fallback_enabled());

    // A legacy write after the new keys wins for Bedrock only, and survives.
    active
        .update_field("api_route.fallback", &serde_json::json!(true))
        .unwrap();
    crate::store::daemon_settings::persist_runtime_config_field(
        &store,
        &active,
        "api_route.fallback",
    )
    .unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    assert!(restarted.bedrock_fallback_enabled());
    assert!(restarted.openrouter_fallback_enabled());

    // A database that only ever had the old key: `true` never reaches OpenRouter.
    let legacy_dir = tempfile::tempdir().unwrap();
    let legacy =
        crate::store::Store::open_test_fixture(&legacy_dir.path().join("legacy.db")).unwrap();
    legacy
        .set_daemon_setting("api_route.fallback", "true")
        .unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&legacy, &restarted).unwrap();
    assert!(restarted.bedrock_fallback_enabled());
    assert!(!restarted.openrouter_fallback_enabled());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
#[allow(clippy::unwrap_used)]
fn bedrock_route_settings_round_trip_and_survive_daemon_restart() {
    let directory = tempfile::tempdir().unwrap();
    let store =
        crate::store::Store::open_test_fixture(&directory.path().join("settings.db")).unwrap();
    let active = RuntimeConfig::from_config(&Config::default());
    assert_eq!(
        active.bedrock_route_for("global.openai.gpt-5.6-sol"),
        OpenRouterRoute::CodexCli
    );
    for (field, value) in [
        ("api_route.bedrock", serde_json::json!("harness")),
        (
            "api_route.bedrock.global.openai.gpt-5.6-sol",
            serde_json::json!("codex_cli"),
        ),
    ] {
        active.update_field(field, &value).unwrap();
        crate::store::daemon_settings::persist_runtime_config_field(&store, &active, field)
            .unwrap();
    }
    assert_eq!(active.to_json()["api_route.bedrock"], "harness");
    assert_eq!(
        active.to_json()["api_route.bedrock.global.openai.gpt-5.6-sol"],
        "codex_cli"
    );
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    assert_eq!(
        restarted.bedrock_route_for("other-model"),
        OpenRouterRoute::Harness
    );
    assert_eq!(
        restarted.bedrock_route_for("bedrock/global.openai.gpt-5.6-sol"),
        OpenRouterRoute::CodexCli
    );
    assert!(
        restarted
            .update_field("api_route.bedrock", &serde_json::json!("invalid"))
            .is_err()
    );
    restarted
        .update_field(
            "api_route.bedrock.global.openai.gpt-5.6-sol",
            &serde_json::Value::Null,
        )
        .unwrap();
    assert_eq!(
        restarted.bedrock_route_for("global.openai.gpt-5.6-sol"),
        OpenRouterRoute::Harness
    );
}

/// #4909: the per-family engines persist, combine with the global route
/// (Bedrock Claude in Claude Code while Bedrock GPT runs in the Harness)
/// and refuse an engine the family cannot run.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
#[allow(clippy::unwrap_used)]
fn bedrock_family_engines_round_trip_and_refuse_wrong_family() {
    const CLAUDE: &str = "us.anthropic.claude-opus-5-5-v1:0";
    const GPT: &str = "global.openai.gpt-5.6-sol";
    let directory = tempfile::tempdir().unwrap();
    let store =
        crate::store::Store::open_test_fixture(&directory.path().join("settings.db")).unwrap();
    let active = RuntimeConfig::from_config(&Config::default());
    assert_eq!(active.to_json()["api_route.bedrock_claude"], "inherit");
    assert_eq!(active.bedrock_engine_for(CLAUDE), BedrockEngine::ClaudeCode);
    assert_eq!(active.bedrock_engine_for(GPT), BedrockEngine::Codex);
    for (field, value) in [
        ("api_route.bedrock", serde_json::json!("harness")),
        ("api_route.bedrock_claude", serde_json::json!("claude_code")),
    ] {
        active.update_field(field, &value).unwrap();
        crate::store::daemon_settings::persist_runtime_config_field(&store, &active, field)
            .unwrap();
    }
    let restarted = RuntimeConfig::from_config(&Config::default());
    crate::store::daemon_settings::apply_persisted_runtime_config(&store, &restarted).unwrap();
    assert_eq!(
        restarted.to_json()["api_route.bedrock_claude"],
        "claude_code"
    );
    assert_eq!(restarted.to_json()["api_route.bedrock_gpt"], "inherit");
    assert_eq!(
        restarted.bedrock_engine_for(CLAUDE),
        BedrockEngine::ClaudeCode
    );
    assert_eq!(restarted.bedrock_engine_for(GPT), BedrockEngine::Harness);
    // The launch rewrite records Claude Code for the Claude model and keeps
    // the GPT model on Bedrock, whose spawn arm takes the Harness route.
    assert_eq!(
        crate::bedrock::resolve_launch_provider(
            SessionProvider::Bedrock,
            Some(CLAUDE),
            restarted.bedrock_route_for(CLAUDE),
        ),
        SessionProvider::Claude
    );
    assert_eq!(restarted.bedrock_route_for(GPT), OpenRouterRoute::Harness);

    for (field, value) in [
        ("api_route.bedrock_claude", "codex"),
        ("api_route.bedrock_gpt", "claude_code"),
        ("api_route.bedrock", "claude_code"),
        ("api_route.bedrock.global.openai.gpt-5.6-sol", "claude_code"),
        (
            "api_route.bedrock.us.anthropic.claude-opus-5-5-v1:0",
            "codex",
        ),
    ] {
        let error = restarted
            .update_field(field, &serde_json::json!(value))
            .unwrap_err();
        assert!(
            error.starts_with(rsi_common::bedrock_model::BEDROCK_ENGINE_MISMATCH_CODE),
            "{field}: {error}"
        );
    }
    // A refused write changes nothing; `inherit` clears the family engine.
    assert_eq!(
        restarted.bedrock_engine_for(CLAUDE),
        BedrockEngine::ClaudeCode
    );
    restarted
        .update_field("api_route.bedrock_claude", &serde_json::json!("inherit"))
        .unwrap();
    assert_eq!(restarted.bedrock_engine_for(CLAUDE), BedrockEngine::Harness);
    // An explicit per-model engine beats the family and global layers.
    restarted
        .update_field(
            "api_route.bedrock.global.openai.gpt-5.6-sol",
            &serde_json::json!("codex"),
        )
        .unwrap();
    assert_eq!(restarted.bedrock_engine_for(GPT), BedrockEngine::Codex);
    assert_eq!(
        restarted.to_json()["api_route.bedrock.global.openai.gpt-5.6-sol"],
        "codex"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn local_helpers_default_off_and_preserve_explicit_models_on_restart() {
    use crate::store::Store;
    use crate::store::daemon_settings::apply_persisted_runtime_config;
    use rsid_core::helper_off::{Helper, is_helper_off};
    let store = Store::open_in_memory().unwrap();
    let keys = [
        ("title_model_local", Some(Helper::Title)),
        ("memory_model_local", None),
        ("prompt_compile_model_local", Some(Helper::PromptCompile)),
    ];
    let fresh = RuntimeConfig::from_config(&Config::default());
    for (key, _) in keys {
        assert_eq!(fresh.to_json()[key], "off", "{key}");
        store.set_daemon_setting(key, "gemma4:e4b").unwrap();
    }
    let restarted = RuntimeConfig::from_config(&Config::default());
    apply_persisted_runtime_config(&store, &restarted).unwrap();
    for (key, helper) in keys {
        assert_eq!(restarted.to_json()[key], "gemma4:e4b", "{key}");
        if let Some(helper) = helper {
            assert!(!is_helper_off(helper), "{key} mirror follows the model");
        }
        assert_eq!(
            store.get_daemon_setting(key).unwrap().as_deref(),
            Some("gemma4:e4b")
        );
        store.set_daemon_setting(key, "").unwrap();
    }
    let no_model = RuntimeConfig::from_config(&Config::default());
    apply_persisted_runtime_config(&store, &no_model).unwrap();
    for (key, helper) in keys {
        assert_eq!(no_model.to_json()[key], "off", "{key}");
        if let Some(helper) = helper {
            rsid_core::helper_off::publish(helper, true);
        }
    }
    assert_eq!(fresh.to_json()["memory_model_fallback"], "off");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn persisted_vault_settings_survive_daemon_restart() {
    use crate::store::Store;
    use crate::store::daemon_settings::{
        apply_persisted_runtime_config, persist_runtime_config_field,
    };
    use rsi_common::provider_credentials::{
        SETTING_VAULT_CHECK_TTL_SECS, SETTING_VAULT_ENV_COMPAT,
    };
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("seed.db");
    let store = Store::open(&db).unwrap();
    let runtime = RuntimeConfig::from_config(&Config::default());
    runtime
        .update_field(SETTING_VAULT_ENV_COMPAT, &serde_json::json!(false))
        .unwrap();
    runtime
        .update_field(SETTING_VAULT_CHECK_TTL_SECS, &serde_json::json!(900))
        .unwrap();
    for field in [SETTING_VAULT_ENV_COMPAT, SETTING_VAULT_CHECK_TTL_SECS] {
        persist_runtime_config_field(&store, &runtime, field).unwrap();
    }
    drop(store);
    let reopened = Store::open(&db).unwrap();
    let restarted = RuntimeConfig::from_config(&Config::default());
    apply_persisted_runtime_config(&reopened, &restarted).unwrap();
    assert!(!restarted.vault_settings.env_compat());
    assert_eq!(restarted.vault_settings.check_ttl_secs(), 900);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_setting_and_its_provenance_commit_together_or_not_at_all_8670() {
    use crate::store::Store;
    use crate::store::daemon_settings::persist_runtime_config_field_with_provenance;
    use rsi_common::manager_daemon_settings::{SettingActorV1, SettingProvenanceV1};

    let field = "structured_handoff_default";
    let stamp = |actor| SettingProvenanceV1 {
        actor,
        session_id: None,
        operation_id: None,
        at: "2026-12-12T00:00:00.000000000Z".into(),
    };
    let store = Store::open_in_memory().unwrap();
    let runtime = RuntimeConfig::from_config(&Config::default());
    runtime
        .update_field(field, &serde_json::json!(true))
        .unwrap();
    let manager = stamp(SettingActorV1::Manager);
    persist_runtime_config_field_with_provenance(&store, &runtime, field, Some(&manager)).unwrap();
    assert_eq!(
        store.get_daemon_setting(field).unwrap().as_deref(),
        Some("true")
    );
    assert_eq!(
        store.setting_provenance().unwrap().get(field),
        Some(&manager)
    );

    store
        .conn
        .execute_batch(
            "CREATE TRIGGER reject_provenance_8670 BEFORE INSERT ON daemon_settings
                 WHEN NEW.key LIKE 'setting_provenance:%'
                 BEGIN SELECT RAISE(ABORT, 'injected provenance failure'); END;",
        )
        .unwrap();
    runtime
        .update_field(field, &serde_json::json!(false))
        .unwrap();
    let operator = stamp(SettingActorV1::Operator);
    persist_runtime_config_field_with_provenance(&store, &runtime, field, Some(&operator))
        .unwrap_err();
    assert_eq!(
        store.get_daemon_setting(field).unwrap().as_deref(),
        Some("true"),
        "the setting rolled back with the failed provenance write"
    );
    assert_eq!(
        store.setting_provenance().unwrap().get(field),
        Some(&manager)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_batch_stamps_only_named_keys_and_its_rollback_restores_every_prior_stamp_8670() {
    use crate::store::Store;
    use crate::store::daemon_settings::{
        PreviousStamps, persist_runtime_config_batch_stamped, restore_runtime_config_batch,
        sandbox_build_cache_batch_rows,
    };
    use rsi_common::manager_daemon_settings::SettingProvenanceV1;

    const HIGH: &str = "sandbox_build_cache_reclaim_high_watermark_pct";
    const LOW: &str = "sandbox_build_cache_reclaim_low_watermark_pct";
    let store = Store::open_in_memory().unwrap();
    let mut config = rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig {
        enabled: true,
        ttl_secs: 86_400,
        interval_secs: 3_600,
        high_watermark_pct: 90,
        low_watermark_pct: 70,
        max_candidates: 10,
    };
    let before_rows = sandbox_build_cache_batch_rows(&[HIGH, LOW], &config);
    let seeded = SettingProvenanceV1::manager_session(uuid::Uuid::new_v4());
    let mut previous = PreviousStamps::new();
    persist_runtime_config_batch_stamped(
        &store,
        &before_rows,
        Some((&seeded, &[LOW][..])),
        &mut previous,
    )
    .unwrap();
    assert_eq!(previous.get(LOW), Some(&None), "LOW had no stamp before");
    assert_eq!(store.setting_provenance().unwrap().get(LOW), Some(&seeded));
    assert_eq!(
        store.setting_provenance().unwrap().get(HIGH),
        None,
        "HIGH was written for the pair invariant but never named"
    );

    config.high_watermark_pct = 95;
    let rows = sandbox_build_cache_batch_rows(&[HIGH], &config);
    let operator = SettingProvenanceV1::operator();
    persist_runtime_config_batch_stamped(
        &store,
        &rows,
        Some((&operator, &[HIGH][..])),
        &mut previous,
    )
    .unwrap();
    let stamps = store.setting_provenance().unwrap();
    assert_eq!(stamps.get(HIGH), Some(&operator));
    assert_eq!(
        stamps.get(LOW),
        Some(&seeded),
        "the unchanged counterpart keeps its stamp"
    );

    restore_runtime_config_batch(&store, &before_rows, &previous).unwrap();
    let stamps = store.setting_provenance().unwrap();
    assert_eq!(
        stamps.get(HIGH),
        None,
        "a key with no earlier stamp has none after the rollback"
    );
    assert_eq!(stamps.get(LOW), Some(&seeded));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_failed_provenance_read_refuses_the_batch_instead_of_losing_the_rollback_stamps_8670() {
    use crate::store::Store;
    use crate::store::daemon_settings::{PreviousStamps, persist_runtime_config_batch_stamped};
    use rsi_common::manager_daemon_settings::SettingProvenanceV1;

    let field = "host_load_admission_threshold";
    let store = Store::open_in_memory().unwrap();
    store
        .conn
        .execute_batch("DROP TABLE daemon_settings")
        .unwrap();
    let stamp = SettingProvenanceV1::operator();
    let rows = vec![(field.to_string(), serde_json::json!(8))];
    let mut previous = PreviousStamps::new();
    persist_runtime_config_batch_stamped(
        &store,
        &rows,
        Some((&stamp, &[field][..])),
        &mut previous,
    )
    .unwrap_err();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn upgrading_a_database_with_no_fence_row_stores_off_and_stays_off_9084() {
    use crate::store::Store;
    use crate::store::daemon_settings::apply_persisted_runtime_config;
    use rsi_common::worker_fs_isolation::{FIELD, WorkerFsIsolationMode};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("seed.db");
    drop(Store::open_test_schema_at(&path, 228).unwrap());

    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.get_daemon_setting(FIELD).unwrap().as_deref(),
        Some("off")
    );
    let runtime = RuntimeConfig::from_config(&Config::default());
    apply_persisted_runtime_config(&store, &runtime).unwrap();
    assert_eq!(runtime.worker_fs_isolation(), WorkerFsIsolationMode::Off);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn upgrading_leaves_a_stored_fence_mode_unchanged_9084() {
    use crate::store::Store;
    use crate::store::daemon_settings::apply_persisted_runtime_config;
    use rsi_common::worker_fs_isolation::{FIELD, WorkerFsIsolationMode};

    for stored in [
        WorkerFsIsolationMode::Off,
        WorkerFsIsolationMode::Probe,
        WorkerFsIsolationMode::Enforce,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("seed.db");
        let before = Store::open_test_schema_at(&path, 228).unwrap();
        before.set_daemon_setting(FIELD, stored.as_str()).unwrap();
        drop(before);

        let store = Store::open(&path).unwrap();
        let runtime = RuntimeConfig::from_config(&Config::default());
        apply_persisted_runtime_config(&store, &runtime).unwrap();
        assert_eq!(
            store.get_daemon_setting(FIELD).unwrap().as_deref(),
            Some(stored.as_str())
        );
        assert_eq!(runtime.worker_fs_isolation(), stored);
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_new_database_gets_no_fence_row_from_its_migrations_9084() {
    use crate::store::Store;
    use rsi_common::worker_fs_isolation::FIELD;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("seed.db")).unwrap();
    assert_eq!(store.get_daemon_setting(FIELD).unwrap(), None);
}
