//! The daemon-internal session launch request (#1021 P4, #4257).

use std::path::PathBuf;

use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose};
use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;

/// Configuration for launching a Claude session.
/// This is daemon-internal and has more fields than LaunchSessionParams.
#[derive(Debug, Clone)]
pub struct LaunchConfig {
    pub query: String,
    pub title: Option<String>,
    /// Durable operator-facing role metadata. Distinct from SessionKind and
    /// the `$CLAUDE_AGENT_ROLE` Git-hook policy environment variable.
    pub agent_role: Option<String>,
    /// Stored lineage ordinal reserved by the owning Epic.
    pub epic_spawn_ordinal: Option<u32>,
    pub working_dir: Option<PathBuf>,
    pub provider: Option<rsi_common::types::SessionProvider>,
    pub model: Option<String>,
    /// Raw context-window configuration for this provider incarnation.
    ///
    /// For Codex this is emitted as `model_context_window` and preserved
    /// separately from the provider's effective runtime denominator.
    pub configured_context_window: Option<u64>,
    pub max_turns: Option<u32>,
    pub system_prompt: Option<String>,
    pub resume_session_id: Option<String>,
    pub session_kind: Option<rsi_common::types::SessionKind>,
    /// Explicit project assignment from TUI. Fallback when path-based resolution
    /// finds no matching project.
    pub project_id: Option<uuid::Uuid>,
    /// Injected by SessionManager before launch — enables the session environment.
    pub rsi_session_id: Option<uuid::Uuid>,
    pub rsi_socket: Option<PathBuf>,
    /// Per-session authority token (P0 attribution gate). Minted by
    /// `SessionManager::launch_session` alongside `rsi_session_id`/
    /// `rsi_socket`; stamped into the provider env (`SEED_SESSION_TOKEN`) for
    /// Claude + agy today. Never persisted into `Session` — only the
    /// redacting in-memory registry in `SessionManager` and the
    /// spawned process's environment carry it.
    pub rsi_session_token: Option<rsi_common::rpc::AgentTransportBearer>,
    /// Parent session ID for context rotation chains.
    pub continued_from: Option<uuid::Uuid>,
    /// Override base URL for OpenAI-compatible providers (from custom provider config).
    pub openai_base_url: Option<String>,
    /// Override API key for OpenAI-compatible providers (from custom provider config).
    pub openai_api_key: Option<String>,
    /// #7544: the saved custom provider's endpoint opted out of Anthropic `defer_loading`.
    pub disable_deferred_tool_loading: bool,
    /// Pre-seeded conversation history for OpenAI-compatible provider resume/continue.
    /// When set, the agentic loop starts with these messages instead of a fresh conversation.
    pub conversation_history: Option<Vec<serde_json::Value>>,
    /// Workflow this session belongs to (research → plan → implement pipeline).
    /// Propagated from LaunchSessionParams or inherited from parent session.
    pub workflow_id: Option<uuid::Uuid>,
    /// Per-session topology override at spawn time. When `Some`, the spawned
    /// session row carries `workflow_id_override = Some(_)` (supersedes the
    /// Epic-derived topology resolved by `effective_topology_with_override`).
    /// `None` (default) means the session inherits its Epic ancestor's
    /// topology via the derive-on-read walk in `hierarchy_ops::effective_topology`.
    pub workflow_id_override: Option<uuid::Uuid>,
    /// Optional group to assign this session to.
    /// Maximum retry attempts on transient failure. Default 0 (no retry).
    pub max_retries: Option<u8>,
    /// Optional group assignment for organizing related sessions.
    pub group_id: Option<uuid::Uuid>,
    /// Optional hierarchical parent (Group/Epic container) for the new session.
    /// Independent of `continued_from`; validated by the RPC layer before
    /// `launch_session` is called.
    pub parent_id: Option<uuid::Uuid>,
    /// Effort level for Claude sessions ("low", "medium", "high", "max").
    pub effort: Option<String>,
    /// Issue tracker identifier (e.g., "ENG-42") for issue-driven sessions.
    pub issue_identifier: Option<String>,
    /// Issue tracker URL for the source issue.
    pub issue_url: Option<String>,
    /// Format: Issue ID as supplied by the originating tracker.
    pub issue_tracker_id: Option<String>,
    /// Scheduled job that spawned this session (for traceability).
    pub scheduled_job_id: Option<uuid::Uuid>,
    /// Explicit control-plane purpose for this launch. Callers must choose
    /// one; there is no implicit interactive fallback.
    pub model_invocation_purpose: ModelInvocationPurpose,
    /// Optional owner metadata beyond the standard session/workflow/job
    /// fields derived from the launch config itself.
    pub model_invocation_owner: Option<InvocationOwner>,
    /// Optional durable dedup key for orchestration launches. When absent, the
    /// launch path falls back to the per-session key.
    pub model_invocation_dedup_key: Option<String>,
    /// Optional caller-supplied fingerprint for stable replay-safe admission.
    pub model_invocation_request_fingerprint: Option<String>,
    /// #794: operator-set completion gates, persisted at fresh launch and
    /// resolved through `continued_from` on continue/rotation.
    pub completion_gates: Option<rsi_common::completion_gates::CompletionGates>,
    /// Keep a cross-provider child with no explicit model on the target
    /// provider's native default instead of applying a project model selected
    /// for a different provider. All ordinary launches retain project defaults.
    pub skip_project_model_default: bool,
    /// Operator-set (`LaunchSessionParams.tool_policy`) or inherited (spawned
    /// child) Harness tool policy. Persisted per session at launch; continues
    /// and rotations resolve it from the store, never from this field.
    pub tool_policy: Option<rsi_common::harness_tool_policy::HarnessToolPolicy>,
    /// Per-launch sandbox request. `None` = canonical working_dir (zero
    /// change vs. pre-sandbox behavior). Consumed by `launch_session`
    /// before provider spawn; ignored by providers themselves.
    pub sandbox: Option<rsi_common::types::SandboxSpec>,
    /// Session-scoped cargo build scratch directory (issue #25). Populated by
    /// `launch_session`/`continue_session` to `<sandbox_root>/target` when the
    /// session runs in a sandbox; stamped into the provider subprocess env as
    /// `CARGO_TARGET_DIR` so worker `cargo` invocations inherit a disk-backed,
    /// sandbox-lifetime scratch dir instead of improvising one on the `/tmp`
    /// tmpfs. `None` = do not stamp (non-sandboxed sessions keep the user's
    /// own cargo config, e.g. the shared target cache).
    pub cargo_target_dir: Option<PathBuf>,
    /// Descriptor-derived execution scratch. This is populated only after an
    /// authenticated sandbox custody context read; public launch parameters
    /// cannot select either path.
    pub execution_scratch: Option<SandboxExecutionScratch>,
    /// Eval-session marker (RSI-006). `false` (default) = production session.
    /// `true` = excluded from production analytics. Set by the RPC layer from
    /// `LaunchSessionParams.is_eval`.
    pub is_eval: bool,
    /// Bypass ContextPipeline assembly when true (RSI-006). When `true`, the
    /// daemon does NOT prepend the kind-specific preamble or run
    /// `ContextPipeline::assemble`; the caller's `system_prompt` is used
    /// verbatim. Required for ±5% reproducibility on eval replays.
    pub skip_context_pipeline: bool,
    /// Declared capability class for routing enforcement (RSI-010).
    /// Stamped onto `Session.capability_class` at launch. Resolved from the
    /// leading `/<command>` in `query` via the `CommandRegistry`, or passed
    /// explicitly by an RPC caller. `None` = free-text launch (no comparison
    /// performed by the validator).
    pub capability_class: Option<rsi_common::types::CapabilityClass>,
    /// Multi-tag set for this session. Validated and normalized by the RPC
    /// handler before LaunchConfig construction. Spawn coordinator inherits
    /// from emitter via `tags_for()`. Persisted via `update_session_tags`
    /// after `launch_session` returns.
    pub tags: Vec<String>,
    /// Topology node id to bind this session to. `None` = unbound (manual
    /// spawn or pre-topology session). Set by SpawnCoordinator binding block
    /// (Phase 7). RPC-direct launches always default to `None`.
    pub topology_node_id: Option<String>,
    /// Topology iteration for this `(epic_id, topology_node_id)` binding.
    /// Default 0 = unbound or first iteration. Hard-capped at
    /// `MAX_ITERATIONS = 32` at spawn time.
    pub topology_iteration: u32,
    /// #2759: this launch is the turn the daemon opened to obtain a node's
    /// handoff, so the harness validates the handoff's shape (Claude
    /// `--json-schema`; Codex `--output-schema` + `-o`). Set at the provider
    /// spawn chokepoint from `crate::structured_handoff`, never by a caller;
    /// `false` leaves every argv exactly as it was.
    pub structured_handoff: bool,
    /// #3176: where a Harness session's `shell`, `exec_command` and
    /// `write_stdin` run. `Host` (the default) is the daemon host. A container
    /// target is set only by daemon code (never by `LaunchSessionParams` or an
    /// agent verb), validated against the operator's `bench.docker_hosts`, the
    /// container's compose labels and a pinned image digest before binding and
    /// before every launch, continuation and rotation, and stored durably per
    /// session (`session_exec_targets`). A container-bound session never falls
    /// back to the host.
    pub exec_target: rsi_common::exec_target::ExecTarget,
    /// #3177: the bench launch profile. Set only by daemon code (never by
    /// `LaunchSessionParams` or an agent verb). It selects the bench base prompt
    /// in place of the worktree base, forces the bench tool allowlist, and
    /// requires the Harness route (a launch that cannot prove it is refused
    /// `bench_route_required:<reason>` before any process starts). A session
    /// bound to a container exec target is always a bench session, so a
    /// continuation or rotation of one keeps the profile (see
    /// [`LaunchConfig::bench`]).
    pub bench_profile: Option<rsi_common::bench_profile::BenchLaunchProfile>,
    /// #3177: per-launch loop knobs. Each `Some` overrides the daemon-global
    /// setting (iteration cap, compaction budget, context rotation) for this
    /// session only; no global setting changes. Default: no override.
    pub loop_knobs: rsi_common::bench_profile::LoopKnobs,
    /// Allow legacy harness preambles (`load_generic` / `session_start_preamble`); `seedd` sets `false`.
    pub inject_harness_preamble: bool,
    // #9635: Enable Seed S1 agent MCP wiring (`seed-agent` with `--seed`, no `rsi_hook_ask` or mail hook).
    pub seed_agent_tools: bool,
    // #9764: Per-launch typed prompt and tool-list profile (`default` or `lean`).
    pub session_profile: rsi_common::session_profile::SessionProfileId,
}

impl LaunchConfig {
    /// #9512: a fresh launch request for `query` with every other field at
    /// its neutral value: no provider, model, session identity or sandbox, the
    /// fresh-launch purpose and the host exec target. Callers set what they
    /// need with struct update syntax.
    #[must_use]
    pub fn for_query(query: impl Into<String>) -> Self {
        Self {
            completion_gates: None,
            query: query.into(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            working_dir: None,
            provider: None,
            model: None,
            configured_context_window: None,
            max_turns: None,
            system_prompt: None,
            resume_session_id: None,
            session_kind: None,
            project_id: None,
            rsi_session_id: None,
            rsi_socket: None,
            rsi_session_token: None,
            continued_from: None,
            openai_base_url: None,
            openai_api_key: None,
            disable_deferred_tool_loading: false,
            conversation_history: None,
            workflow_id: None,
            workflow_id_override: None,
            max_retries: None,
            group_id: None,
            parent_id: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            scheduled_job_id: None,
            model_invocation_owner: None,
            model_invocation_dedup_key: None,
            model_invocation_request_fingerprint: None,
            skip_project_model_default: false,
            tool_policy: None,
            model_invocation_purpose: ModelInvocationPurpose::SessionLaunchFresh,
            sandbox: None,
            cargo_target_dir: None,
            execution_scratch: None,
            is_eval: false,
            skip_context_pipeline: false,
            capability_class: None,
            tags: vec![],
            topology_node_id: None,
            topology_iteration: 0,
            structured_handoff: false,
            exec_target: rsi_common::exec_target::ExecTarget::Host,
            bench_profile: None,
            loop_knobs: rsi_common::bench_profile::LoopKnobs::default(),
            inject_harness_preamble: true,
            seed_agent_tools: false,
            session_profile: rsi_common::session_profile::SessionProfileId::Default,
        }
    }

    /// The bench profile this launch runs under: the explicit one, or the
    /// default for a session bound to a container exec target (a container
    /// target is built by daemon code only, and always means a benchmark task).
    #[must_use]
    pub fn bench(&self) -> Option<rsi_common::bench_profile::BenchLaunchProfile> {
        self.bench_profile
            .clone()
            .or_else(|| self.exec_target.is_container().then(Default::default))
    }
}

impl rsid_store::vault::LaunchCredentialInputs for LaunchConfig {
    fn provider(&self) -> Option<rsi_common::types::SessionProvider> {
        self.provider
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn has_openai_base_url(&self) -> bool {
        self.openai_base_url.is_some()
    }

    fn openai_api_key(&self) -> Option<&str> {
        self.openai_api_key.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsid_store::vault::LaunchCredentialInputs;

    fn launch_config() -> LaunchConfig {
        LaunchConfig {
            completion_gates: None,
            query: "hello".into(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            working_dir: None,
            provider: None,
            model: None,
            configured_context_window: None,
            max_turns: None,
            system_prompt: None,
            resume_session_id: None,
            session_kind: None,
            project_id: None,
            rsi_session_id: None,
            rsi_socket: None,
            rsi_session_token: None,
            continued_from: None,
            openai_base_url: None,
            openai_api_key: None,
            disable_deferred_tool_loading: false,
            conversation_history: None,
            workflow_id: None,
            workflow_id_override: None,
            max_retries: None,
            group_id: None,
            parent_id: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            scheduled_job_id: None,
            model_invocation_owner: None,
            model_invocation_dedup_key: None,
            model_invocation_request_fingerprint: None,
            skip_project_model_default: false,
            tool_policy: None,
            model_invocation_purpose:
                rsi_common::model_control::ModelInvocationPurpose::SessionLaunchFresh,
            sandbox: None,
            cargo_target_dir: None,
            execution_scratch: None,
            is_eval: false,
            skip_context_pipeline: false,
            capability_class: None,
            tags: Vec::new(),
            topology_node_id: None,
            topology_iteration: 0,
            structured_handoff: false,
            exec_target: rsi_common::exec_target::ExecTarget::Host,
            bench_profile: None,
            loop_knobs: rsi_common::bench_profile::LoopKnobs::default(),
            inject_harness_preamble: true,
            seed_agent_tools: false,
            session_profile: rsi_common::session_profile::SessionProfileId::Default,
        }
    }

    #[test]
    fn the_deferred_tool_loading_opt_out_is_a_launch_field_that_credential_inputs_ignore_7544() {
        let mut config = launch_config();
        assert!(!config.disable_deferred_tool_loading);
        assert!(config.bench().is_none());
        assert!(!config.has_openai_base_url());

        config.disable_deferred_tool_loading = true;
        config.openai_base_url = Some("https://proxy.example/v1/messages".into());
        let cloned = config.clone();
        assert!(cloned.disable_deferred_tool_loading);
        assert!(cloned.has_openai_base_url());
        assert_eq!(cloned.openai_api_key(), None);
    }
}
