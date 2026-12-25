//! Metadata for daemon string fields, shared by settings and their text editor.
//! App access, numeric editing and daemon writes remain in `rsi`.

/// One daemon string field the editor can write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonTextField {
    /// The `UpdateDaemonConfig` field name.
    pub field: &'static str,
    /// Overlay title and the subject of the save notice.
    pub title: &'static str,
    /// The editor's label line, before the "empty = default" part.
    pub prompt: &'static str,
    /// The key-hint prefix, e.g. "type a path".
    pub typing_hint: &'static str,
    /// What the page (and the editor) shows for an empty value.
    pub default_label: &'static str,
    /// The page's one-line action description.
    pub row_action: &'static str,
}

/// The daemon field of the build-volume directory.
pub const BUILD_VOLUME_DIR_FIELD: &str = "build_volume_dir";

/// The daemon field of the SearXNG base URL (#2315).
pub const SEARXNG_URL_FIELD: &str = "harness_searxng_url";

/// The daemon field of the Harness skills switch per profile family (#7511).
pub const HARNESS_SKILLS_FAMILIES_FIELD: &str = rsi_common::harness_skills::FIELD;

/// The daemon field of the Harness reset compaction mode per model family (#7487).
pub const HARNESS_COMPACTION_RESET_FIELD: &str = rsi_common::harness_compaction_reset::FIELD;

/// #7515: the daemon field of the Harness `recall` tool switch per model family.
pub const HARNESS_RECALL_FAMILIES_FIELD: &str = rsi_common::harness_recall::FIELD;

/// The daemon field of the operator provider launch overrides (hub #2765).
pub const PROVIDER_LAUNCH_OVERRIDES_FIELD: &str = rsi_common::provider_launch_overrides::FIELD;

/// The daemon field of the worker filesystem fence extra paths (hub #6613).
pub const WORKER_ISOLATION_PATHS_FIELD: &str = rsi_common::worker_fs_isolation::EXTRA_PATHS_FIELD;

/// The daemon field of the Claude subagent model (#2763).
pub const CLAUDE_SUBAGENT_MODEL_FIELD: &str = "claude_subagent_model";

/// The daemon field of the Codex subagent model (#2763).
pub const CODEX_SUBAGENT_MODEL_FIELD: &str = "codex_subagent_model";

/// The daemon field of the Claude `--fallback-model` chain (#2762).
pub const CLAUDE_FALLBACK_MODELS_FIELD: &str = "claude_fallback_models";

// #7218: the duplicate-at-filing decision policy.
pub const DUPLICATE_DECISION_FIELD: &str = rsi_common::decision::DUPLICATE_ISSUE_FIELD;

/// The daemon field of the Bedrock AWS region (#978; `:aws-setup` writes it too).
pub const BEDROCK_REGION_FIELD: &str = rsi_common::provider_profile::BEDROCK_REGION_FIELD;

/// The daemon field of the benchmark docker host allowlist (#3176).
pub const BENCH_DOCKER_HOSTS_FIELD: &str = rsi_common::exec_target::BENCH_DOCKER_HOSTS_FIELD;

/// The daemon field of the benchmark laptop's ssh host (#3181).
pub const BENCH_LAPTOP_HOST_FIELD: &str = rsi_common::bench_settings::BENCH_LAPTOP_HOST_FIELD;

/// The daemon field of the Claude `--max-budget-usd` cap (#2762).
pub const CLAUDE_MAX_BUDGET_USD_FIELD: &str = "claude_max_budget_usd";

// #8872: the daemon field of the subscription session cost bound.
pub const SUBSCRIPTION_COST_BOUND_USD_FIELD: &str = "subscription_session_cost_bound_usd";

/// The daemon field of the OpenRouter spend ceiling (#3154).
pub const OPENROUTER_SPEND_CAP_USD_FIELD: &str = "openrouter_spend_cap_usd";

/// The fields edited as free text. Others (the `*_base_url` fields) can adopt
/// the editor by adding an entry here.
pub const DAEMON_TEXT_FIELDS: &[DaemonTextField] = &[
    DaemonTextField {
        field: BUILD_VOLUME_DIR_FIELD,
        title: "Build-volume directory",
        prompt: "Absolute mounted build-volume directory",
        typing_hint: "type a path",
        default_label: "default (unset)",
        row_action: "edit the build-volume directory",
    },
    DaemonTextField {
        field: SEARXNG_URL_FIELD,
        title: "Harness SearXNG URL",
        prompt: "Base URL of the SearXNG instance, e.g. http://127.0.0.1:8888",
        typing_hint: "type a URL",
        default_label: "default (unset)",
        row_action: "edit the SearXNG URL",
    },
    DaemonTextField {
        field: HARNESS_SKILLS_FAMILIES_FIELD,
        title: "Harness skills families",
        prompt: "all, or model families, e.g. anthropic,open_ai",
        typing_hint: "type family names",
        default_label: "default (off)",
        row_action: "edit the skills families",
    },
    DaemonTextField {
        field: HARNESS_COMPACTION_RESET_FIELD,
        title: "Harness context reset",
        prompt: "all:20%, or family:LIMIT/THRESHOLD tokens, e.g. deep_seek:48k/36k",
        typing_hint: "type family budgets",
        default_label: "default (off)",
        row_action: "edit the context reset budgets",
    },
    DaemonTextField {
        field: HARNESS_RECALL_FAMILIES_FIELD,
        title: "Harness recall families",
        prompt: "all, or model families, e.g. deep_seek,z_ai",
        typing_hint: "type family names",
        default_label: "default (off)",
        row_action: "edit the recall families",
    },
    DaemonTextField {
        field: PROVIDER_LAUNCH_OVERRIDES_FIELD,
        title: "Provider launch overrides",
        prompt: "JSON, e.g. {\"codex\":[\"model_reasoning_summary=concise\"]}",
        typing_hint: "type JSON",
        default_label: "default (none)",
        row_action: "edit the provider launch overrides",
    },
    DaemonTextField {
        field: WORKER_ISOLATION_PATHS_FIELD,
        title: "Worker isolation extra paths",
        prompt: "JSON, e.g. [{\"path\":\"/opt/tool\",\"access\":\"ro\"}]",
        typing_hint: "type JSON",
        default_label: "default (none)",
        row_action: "edit the worker isolation extra paths",
    },
    DaemonTextField {
        field: CLAUDE_SUBAGENT_MODEL_FIELD,
        title: "Claude subagent model",
        prompt: "Model for Claude subagents, e.g. haiku or a full model id",
        typing_hint: "type a model",
        default_label: "default (subagents inherit the parent's model)",
        row_action: "edit the Claude subagent model",
    },
    DaemonTextField {
        field: CODEX_SUBAGENT_MODEL_FIELD,
        title: "Codex subagent model",
        prompt: "Model for Codex subagents, e.g. a Codex model slug",
        typing_hint: "type a model",
        default_label: "default (Codex's own default)",
        row_action: "edit the Codex subagent model",
    },
    DaemonTextField {
        field: CLAUDE_FALLBACK_MODELS_FIELD,
        title: "Claude fallback models",
        prompt: "Models to try in order when the primary is overloaded or unavailable, comma-separated, at most three",
        typing_hint: "type model names",
        default_label: "default (no fallback)",
        row_action: "edit the fallback models",
    },
    DaemonTextField {
        field: BEDROCK_REGION_FIELD,
        title: "Bedrock region",
        prompt: "AWS region for Bedrock calls, e.g. us-east-1",
        typing_hint: "type a region",
        default_label: "default (AWS_REGION or aws configure)",
        row_action: "edit the Bedrock region",
    },
    DaemonTextField {
        field: DUPLICATE_DECISION_FIELD,
        title: "Duplicate-at-filing decision",
        prompt: "off|shadow|act model=<id> endpoint=<loopback or OpenRouter Decisions URL> [act=0.95] [related=0.6] [topology=on]",
        typing_hint: "type mode and model",
        default_label: "default (off)",
        row_action: "edit the filing decision",
    },
    DaemonTextField {
        field: BENCH_DOCKER_HOSTS_FIELD,
        title: "Benchmark docker hosts",
        prompt: "Docker hosts a benchmark container may run on, comma-separated, e.g. ssh://arch-laptop",
        typing_hint: "type docker hosts",
        default_label: "default (none: every container target refused)",
        row_action: "edit the benchmark docker hosts",
    },
    DaemonTextField {
        field: BENCH_LAPTOP_HOST_FIELD,
        title: "Benchmark laptop host",
        prompt: "The ssh host that runs Harbor for a benchmark job, e.g. arch-laptop or user@arch-laptop",
        typing_hint: "type the ssh host",
        default_label: "default (arch-laptop)",
        row_action: "edit the benchmark laptop host",
    },
    DaemonTextField {
        field: CLAUDE_MAX_BUDGET_USD_FIELD,
        title: "Claude spend cap",
        prompt: "USD at which a new Claude session stops, e.g. 5 or 2.50",
        typing_hint: "type a USD amount",
        default_label: "default (0 = built-in $50)",
        row_action: "edit the spend cap",
    },
    DaemonTextField {
        field: SUBSCRIPTION_COST_BOUND_USD_FIELD,
        title: "Subscription cost bound",
        prompt: "API list-price USD at which one subscription session run stops, e.g. 300",
        typing_hint: "type a USD amount",
        default_label: "default (0 = built-in $200)",
        row_action: "edit the cost bound",
    },
    DaemonTextField {
        field: OPENROUTER_SPEND_CAP_USD_FIELD,
        title: "OpenRouter spend ceiling",
        prompt: "USD above the account usage at this moment at which OpenRouter-billed work stops, e.g. 100 (0 turns it off)",
        typing_hint: "type a USD amount",
        default_label: "default (0, off)",
        row_action: "arm the OpenRouter spend ceiling",
    },
];

/// The text-edit spec of a daemon field, `None` for any other field.
#[must_use]
pub fn daemon_text_field(field: &str) -> Option<&'static DaemonTextField> {
    DAEMON_TEXT_FIELDS.iter().find(|spec| spec.field == field)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_keeps_field_order_and_complete_editor_copy() {
        let fields: Vec<_> = DAEMON_TEXT_FIELDS.iter().map(|spec| spec.field).collect();
        assert_eq!(
            fields,
            [
                "build_volume_dir",
                "harness_searxng_url",
                "harness_skills_families",
                "harness_compaction_reset",
                "harness_recall_families",
                "provider_launch_overrides",
                "worker_fs_isolation_extra_paths",
                "claude_subagent_model",
                "codex_subagent_model",
                "claude_fallback_models",
                "bedrock_region",
                "decision_duplicate_issue",
                "bench.docker_hosts",
                "bench.laptop_host",
                "claude_max_budget_usd",
                "subscription_session_cost_bound_usd",
                "openrouter_spend_cap_usd",
            ]
        );
        for spec in DAEMON_TEXT_FIELDS {
            for copy in [
                spec.title,
                spec.prompt,
                spec.typing_hint,
                spec.default_label,
                spec.row_action,
            ] {
                assert!(
                    !copy.trim().is_empty(),
                    "{} needs complete editor copy",
                    spec.field
                );
            }
            assert_eq!(
                fields.iter().filter(|field| **field == spec.field).count(),
                1
            );
        }
    }

    #[test]
    fn lookup_returns_the_catalog_entry_for_each_exact_field() {
        for spec in DAEMON_TEXT_FIELDS {
            // The catalog is a const slice: separate uses may be promoted to
            // separate allocations, so its contract is the complete value.
            assert_eq!(daemon_text_field(spec.field), Some(spec));
            assert_eq!(daemon_text_field(&spec.field.to_uppercase()), None);
            assert_eq!(daemon_text_field(&format!("{} ", spec.field)), None);
        }
        for field in ["", "unknown_setting", "cloud_spend_stop_line_usd"] {
            assert_eq!(daemon_text_field(field), None);
        }
    }
}
