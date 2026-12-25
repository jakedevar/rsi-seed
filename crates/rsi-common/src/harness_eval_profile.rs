//! #7525: the evaluation profile a worktree declares for the Harness sessions that run in it.
//!
//! An experiment arm of the worktree task set (`eval/harness-tasks/`, #7506) is a tool-surface
//! setting for one session, never a daemon-wide one: flipping the global
//! `mcp.deferred_tool_threshold` per arm would change every live Harness session and forbid
//! concurrent trials. The trial worktree carries the arm instead, in
//! [`EVAL_PROFILE_PATH`], and the Harness reads it at each launch of a session working there.
//! Each sandbox is its own worktree, so the setting is per session; a session without the file
//! keeps the daemon setting. The file can do only four things: pick the MCP deferral threshold
//! for that session, pick its compaction mode (summary or reset, #7543), name the Harness
//! profile the session runs under (hub #5962: a defined `family:revision`, which grants no
//! tool, route or spend), and attach the task set's built-in fixture MCP server (the `rsi-eval`
//! installed beside the daemon, fixed arguments, no credential). It names no command, so a
//! worktree cannot make the daemon start anything else.
//! #7515: a fifth, the `recall` key, offers the session `recall` over what a reset drops.
//! #7531: it can also pin the instruction-file mode and the skills list, and a launch records both.
//! #7514: and it can withhold `code_search`, the off arm of that tool's live trial.

use crate::bench_profile::BenchProfileChoice;
use crate::compaction_policy::ResetCompaction;
use crate::harness_tool_policy::{FilePathScope, HarnessToolPolicy};
use crate::mcp::McpServerDefinition;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Where the profile lives, relative to the session's working directory.
pub const EVAL_PROFILE_PATH: &str = ".rsi-eval/harness.json";
/// The only format this daemon reads.
pub const EVAL_PROFILE_FORMAT_VERSION: u32 = 1;
/// A larger file is refused unread.
pub const EVAL_PROFILE_MAX_BYTES: u64 = 4096;
/// The highest threshold, the same bound as the daemon setting.
pub const EVAL_PROFILE_MAX_THRESHOLD: u32 = 256;
/// Server id of the attached fixture; its tools are exposed as `mcp__harness-tasks__<tool>`.
pub const EVAL_FIXTURE_SERVER_ID: &str = "harness-tasks";
/// Arguments of the fixture: `rsi-eval harness-tasks mcp-fixture`.
pub const EVAL_FIXTURE_ARGS: [&str; 2] = ["harness-tasks", "mcp-fixture"];
pub const EVAL_ARMS_SUBTYPE: &str = "harness_eval_arms";
pub const CODE_SEARCH_TOOL: &str = "code_search";
/// Format: `[harness] eval arms: {"instruction_files":"root","skills":false,"skills_listed":false}`
pub const EVAL_ARMS_ROW_PREFIX: &str = "[harness] eval arms: ";

/// Which instruction files a session loads: the experiment arm of #7512.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionMode {
    /// No instruction file.
    None,
    /// The launch chain only.
    Root,
    /// The launch chain, and nested files on first touch.
    Nested,
}

impl InstructionMode {
    /// The production mode for a session's file-path scope: a session in a task container
    /// (`TaskEnvironment`, the bench) has no repository to read, every other session loads
    /// both the chain and nested files.
    #[must_use]
    pub fn for_scope(scope: FilePathScope) -> Self {
        match scope {
            FilePathScope::WorkingDir => Self::Nested,
            FilePathScope::TaskEnvironment => Self::None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Root => "root",
            Self::Nested => "nested",
        }
    }
}

// #7531: stored in a System row's text, the only part of a system event the monitor persists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchArms {
    pub instruction_files: InstructionMode,
    pub skills: bool,
    pub skills_listed: bool,
}

impl LaunchArms {
    #[must_use]
    pub fn row_content(&self) -> String {
        format!("{EVAL_ARMS_ROW_PREFIX}{}", json!(self))
    }

    #[must_use]
    pub fn from_row_content(content: &str) -> Option<Self> {
        serde_json::from_str(content.strip_prefix(EVAL_ARMS_ROW_PREFIX)?).ok()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessEvalProfile {
    pub format_version: u32,
    /// Replaces the daemon's `mcp.deferred_tool_threshold` for this session only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_deferred_tool_threshold: Option<u32>,
    /// Attach the task set's fixture MCP server to this session only.
    #[serde(default)]
    pub mcp_fixture: bool,
    /// #7543: the reset compaction mode (#7487) at this many conversation tokens, for this
    /// session only. A loaded profile decides the mode: absent is today's summary mode, whatever
    /// the operator's `harness_compaction_reset` names for the family, so an experiment arm
    /// is never changed by a daemon setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_reset_threshold_tokens: Option<u64>,
    /// The reset's limit; absent is the paper's 4:3 limit of the threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_reset_limit_tokens: Option<u64>,
    /// #7515: a loaded profile decides `recall` over the family switch; it needs the reset mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recall: bool,
    /// #7959: offer `recall` once a compaction archived a span, with no reset mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recall_after_compaction: bool,
    /// Hub #5962: the Harness profile this session runs under, in place of the one its model
    /// resolves to, so an experiment arm can measure a revision production does not select.
    /// The daemon applies it only when its build defines the revision (and, for a family
    /// profile, the endpoint is not a custom one); otherwise the session keeps its resolved
    /// profile and the launch reports `harness_eval_profile_invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_profile: Option<BenchProfileChoice>,
    /// #7960: the `evict` arm; a loaded profile decides, absent is off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub evict: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tool_bridge: bool,
    // #7531: pins the #7512 instruction-file arm; absent keeps the session's own for its scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_files: Option<InstructionMode>,
    // #7531: pins the committed skills list on or off; absent keeps the operator's family switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<bool>,
    // #7514: `false` withholds `code_search` from this session; the profile never grants it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_search: Option<bool>,
}

impl HarnessEvalProfile {
    /// # Errors
    /// A stable reason when the profile is outside what this daemon reads.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.format_version != EVAL_PROFILE_FORMAT_VERSION {
            return Err("unsupported_format_version");
        }
        if self
            .mcp_deferred_tool_threshold
            .is_some_and(|n| n > EVAL_PROFILE_MAX_THRESHOLD)
        {
            return Err("threshold_out_of_range");
        }
        if self.compaction_reset_threshold_tokens.is_none()
            && self.compaction_reset_limit_tokens.is_some()
        {
            return Err("reset_limit_without_threshold");
        }
        if self
            .compaction_reset()
            .is_some_and(|reset| reset.validate().is_err())
        {
            return Err("reset_out_of_range");
        }
        if self.recall && self.compaction_reset_threshold_tokens.is_none() {
            return Err("recall_without_reset");
        }
        if self.harness_profile.as_ref().is_some_and(|choice| {
            choice.revision == 0
                || !crate::harness_skills::FAMILIES.contains(&choice.family.as_str())
        }) {
            return Err("harness_profile_invalid");
        }
        Ok(())
    }

    /// This session's reset compaction, or `None` for summary mode.
    #[must_use]
    pub fn compaction_reset(&self) -> Option<ResetCompaction> {
        let threshold = self.compaction_reset_threshold_tokens?;
        let mut reset = ResetCompaction::at(threshold);
        if let Some(limit) = self.compaction_reset_limit_tokens {
            reset.limit_tokens = limit;
        }
        Some(reset)
    }

    /// The deferral threshold of this session: the profile's, else the daemon's.
    #[must_use]
    pub fn deferred_threshold(&self, daemon: usize) -> usize {
        self.mcp_deferred_tool_threshold
            .map_or(daemon, |n| usize::try_from(n).unwrap_or(daemon))
    }
}

/// What a working directory declares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EvalProfileLoad {
    /// No profile: the session keeps the daemon settings.
    #[default]
    Absent,
    Loaded(HarnessEvalProfile),
    /// A profile that cannot be used (the reason is stable); the session keeps the daemon
    /// settings and the launch reports it.
    Invalid(&'static str),
}

impl EvalProfileLoad {
    #[must_use]
    pub fn profile(&self) -> Option<&HarnessEvalProfile> {
        match self {
            Self::Loaded(profile) => Some(profile),
            _ => None,
        }
    }

    /// The deferral threshold of a session with this load result.
    #[must_use]
    pub fn deferred_threshold(&self, daemon: usize) -> usize {
        self.profile()
            .map_or(daemon, |profile| profile.deferred_threshold(daemon))
    }

    /// #7543: the reset compaction of a session with this load result. A loaded profile
    /// decides (its absent threshold is summary mode); otherwise `daemon`, the operator's
    /// per-family setting.
    #[must_use]
    pub fn compaction_reset(&self, daemon: Option<ResetCompaction>) -> Option<ResetCompaction> {
        match self.profile() {
            Some(profile) => profile.compaction_reset(),
            None => daemon,
        }
    }

    /// #7515: a loaded profile decides; otherwise `daemon`, the operator's per-family switch.
    #[must_use]
    pub fn recall(&self, daemon: bool) -> bool {
        self.profile().map_or(daemon, |profile| profile.recall)
    }

    #[must_use]
    pub fn evict(&self) -> bool {
        self.profile().is_some_and(|profile| profile.evict)
    }

    #[must_use]
    pub fn recall_after_compaction(&self) -> bool {
        self.profile()
            .is_some_and(|profile| profile.recall_after_compaction)
    }

    #[must_use]
    pub fn instruction_files(&self, scope: FilePathScope) -> InstructionMode {
        (self.profile().and_then(|profile| profile.instruction_files))
            .unwrap_or_else(|| InstructionMode::for_scope(scope))
    }

    #[must_use]
    pub fn skills(&self, daemon: bool) -> bool {
        (self.profile().and_then(|profile| profile.skills)).unwrap_or(daemon)
    }

    // #7514: the off arm only adds a denial, so no profile can widen the session's policy.
    pub fn narrow_tool_policy(&self, policy: &mut HarnessToolPolicy) {
        let withheld = self.profile().and_then(|profile| profile.code_search) == Some(false);
        if withheld
            && !policy
                .denied_tools
                .iter()
                .any(|name| name == CODE_SEARCH_TOOL)
        {
            policy.denied_tools.push(CODE_SEARCH_TOOL.to_string());
        }
    }

    /// What a session launch does with this load result: the system events it reports, in
    /// order, and the fixture server it attaches. `runner` locates the installed `rsi-eval` and
    /// is called only when the profile asks for the fixture; a runner that cannot be found
    /// reports the fixture server unavailable and attaches nothing. No profile: nothing at all.
    #[must_use]
    pub fn launch_plan(
        &self,
        working_dir: &Path,
        runner: impl FnOnce() -> Result<PathBuf, String>,
    ) -> (Vec<LaunchEvent>, Option<McpServerDefinition>) {
        let profile = match self {
            Self::Absent => return (Vec::new(), None),
            Self::Invalid(reason) => {
                let event = ("harness_eval_profile_invalid", json!({"reason": reason}));
                return (vec![event], None);
            }
            Self::Loaded(profile) => profile,
        };
        let mut data = json!({
                "mcp_deferred_tool_threshold": profile.mcp_deferred_tool_threshold,
                "mcp_fixture": profile.mcp_fixture,
                "compaction_reset": profile.compaction_reset().map(|reset| json!({
                    "threshold_tokens": reset.threshold_tokens,
                    "limit_tokens": reset.limit_tokens,
                })),
        });
        if profile.recall {
            data["recall"] = json!(true);
        }
        if profile.evict {
            data["evict"] = json!(true);
        }
        if profile.tool_bridge {
            data["tool_bridge"] = json!(true);
        }
        if profile.recall_after_compaction {
            data["recall_after_compaction"] = json!(true);
        }
        if let Some(choice) = &profile.harness_profile {
            data["harness_profile"] = json!(choice.to_string());
        }
        if let Some(code_search) = profile.code_search {
            data["code_search"] = json!(code_search);
        }
        let mut events = vec![("harness_eval_profile", data)];
        if !profile.mcp_fixture {
            return (events, None);
        }
        match runner() {
            Ok(runner) => (events, Some(fixture_server(&runner, working_dir))),
            Err(_) => {
                let data = json!({"server_id": EVAL_FIXTURE_SERVER_ID});
                events.push(("mcp_server_unavailable", data));
                (events, None)
            }
        }
    }
}

/// A system event a launch reports: its subtype and data.
pub type LaunchEvent = (&'static str, serde_json::Value);

/// The fixture server: `runner` (the installed `rsi-eval`) with fixed arguments and no
/// credential, run in the session's `working_dir`.
#[must_use]
pub fn fixture_server(runner: &Path, working_dir: &Path) -> McpServerDefinition {
    McpServerDefinition {
        id: EVAL_FIXTURE_SERVER_ID.to_string(),
        command: runner.display().to_string(),
        args: EVAL_FIXTURE_ARGS.iter().map(|a| (*a).to_string()).collect(),
        secret_env_names: Vec::new(),
        working_dir: Some(working_dir.display().to_string()),
        enabled: true,
        ..Default::default()
    }
}

/// Read the profile of `working_dir`. A symlink, a non-file, an oversized file or a file that
/// does not parse or validate is [`EvalProfileLoad::Invalid`], never followed or half-applied.
#[must_use]
pub fn load(working_dir: &Path) -> EvalProfileLoad {
    let path = working_dir.join(EVAL_PROFILE_PATH);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return EvalProfileLoad::Absent;
        }
        Err(_) => return EvalProfileLoad::Invalid("unreadable"),
    };
    if !meta.file_type().is_file() {
        return EvalProfileLoad::Invalid("not_a_regular_file");
    }
    if meta.len() > EVAL_PROFILE_MAX_BYTES {
        return EvalProfileLoad::Invalid("too_large");
    }
    let mut text = String::new();
    // #7535: the open refuses a symlink swapped in after the check above.
    let read = crate::asset_fs::open_regular_file_nofollow(&path).and_then(|file| {
        file.take(EVAL_PROFILE_MAX_BYTES + 1)
            .read_to_string(&mut text)
    });
    if read.is_err() || text.len() as u64 > EVAL_PROFILE_MAX_BYTES {
        return EvalProfileLoad::Invalid("unreadable");
    }
    let Ok(profile) = serde_json::from_str::<HarnessEvalProfile>(&text) else {
        return EvalProfileLoad::Invalid("malformed");
    };
    match profile.validate() {
        Ok(()) => EvalProfileLoad::Loaded(profile),
        Err(reason) => EvalProfileLoad::Invalid(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, text: &str) {
        let path = dir.join(EVAL_PROFILE_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn two_worktrees_give_two_thresholds_at_once_and_no_file_keeps_the_daemon_setting() {
        let direct = tempfile::tempdir().unwrap();
        let plain = tempfile::tempdir().unwrap();
        write(
            direct.path(),
            r#"{"format_version":1,"mcp_deferred_tool_threshold":64,"mcp_fixture":true}"#,
        );
        let direct_load = load(direct.path());
        let plain_load = load(plain.path());
        assert_eq!(plain_load, EvalProfileLoad::Absent);
        assert_eq!(direct_load.deferred_threshold(32), 64);
        assert_eq!(plain_load.deferred_threshold(32), 32);
        assert!(direct_load.profile().unwrap().mcp_fixture);
        // A profile without a threshold keeps the daemon's.
        write(plain.path(), r#"{"format_version":1,"mcp_fixture":true}"#);
        assert_eq!(load(plain.path()).deferred_threshold(17), 17);
    }

    #[test]
    fn only_a_profile_that_says_false_withholds_code_search_7514() {
        let dir = tempfile::tempdir().unwrap();
        let denied = |text: &str| {
            write(dir.path(), text);
            let mut policy = HarnessToolPolicy {
                denied_tools: vec!["shell".to_string()],
                ..HarnessToolPolicy::default()
            };
            let load = load(dir.path());
            load.narrow_tool_policy(&mut policy);
            load.narrow_tool_policy(&mut policy);
            policy.denied_tools
        };
        assert_eq!(
            denied(r#"{"format_version":1,"code_search":false}"#),
            ["shell", CODE_SEARCH_TOOL]
        );
        assert_eq!(
            denied(r#"{"format_version":1,"code_search":true}"#),
            ["shell"]
        );
        assert_eq!(denied(r#"{"format_version":1}"#), ["shell"]);
    }

    #[test]
    fn unusable_profiles_are_invalid_with_a_stable_reason() {
        let dir = tempfile::tempdir().unwrap();
        for (text, reason) in [
            (r#"{"format_version":2}"#, "unsupported_format_version"),
            (
                r#"{"format_version":1,"mcp_deferred_tool_threshold":257}"#,
                "threshold_out_of_range",
            ),
            (r#"{"format_version":1,"command":"/bin/sh"}"#, "malformed"),
            ("not json", "malformed"),
        ] {
            write(dir.path(), text);
            assert_eq!(load(dir.path()), EvalProfileLoad::Invalid(reason), "{text}");
        }
        write(dir.path(), &" ".repeat(5000));
        assert_eq!(load(dir.path()), EvalProfileLoad::Invalid("too_large"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_profile_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.json");
        std::fs::write(&target, r#"{"format_version":1,"mcp_fixture":true}"#).unwrap();
        std::fs::create_dir_all(dir.path().join(".rsi-eval")).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(EVAL_PROFILE_PATH)).unwrap();
        assert_eq!(
            load(dir.path()),
            EvalProfileLoad::Invalid("not_a_regular_file")
        );
    }

    fn loaded(threshold: Option<u32>, mcp_fixture: bool) -> EvalProfileLoad {
        EvalProfileLoad::Loaded(HarnessEvalProfile {
            format_version: 1,
            mcp_deferred_tool_threshold: threshold,
            mcp_fixture,
            ..HarnessEvalProfile::default()
        })
    }

    fn subtypes(events: &[LaunchEvent]) -> Vec<&'static str> {
        events.iter().map(|(subtype, _)| *subtype).collect()
    }

    #[test]
    fn the_launch_plan_reports_the_profile_and_attaches_only_the_fixture_it_asks_for() {
        let worktree = Path::new("/w/trial");
        let unused = || -> Result<PathBuf, String> { panic!("the runner is not looked up") };
        let (events, fixture) = EvalProfileLoad::Absent.launch_plan(worktree, unused);
        assert!(events.is_empty() && fixture.is_none());
        let (events, fixture) = EvalProfileLoad::Invalid("malformed").launch_plan(worktree, unused);
        assert_eq!(subtypes(&events), ["harness_eval_profile_invalid"]);
        assert_eq!(events[0].1, json!({"reason": "malformed"}));
        assert!(fixture.is_none());
        let (events, fixture) = loaded(Some(64), false).launch_plan(worktree, unused);
        assert_eq!(subtypes(&events), ["harness_eval_profile"]);
        assert_eq!(
            events[0].1,
            json!({"mcp_deferred_tool_threshold": 64, "mcp_fixture": false, "compaction_reset": null})
        );
        assert!(fixture.is_none());

        let (events, fixture) =
            loaded(None, true).launch_plan(worktree, || Ok(PathBuf::from("/i/rsi-eval")));
        assert_eq!(subtypes(&events), ["harness_eval_profile"]);
        assert_eq!(
            fixture.expect("the fixture is attached"),
            McpServerDefinition {
                id: "harness-tasks".to_string(),
                command: "/i/rsi-eval".to_string(),
                args: vec!["harness-tasks".to_string(), "mcp-fixture".to_string()],
                secret_env_names: Vec::new(),
                working_dir: Some("/w/trial".to_string()),
                enabled: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_missing_runner_reports_the_fixture_unavailable_and_attaches_nothing() {
        let (events, fixture) = loaded(Some(64), true)
            .launch_plan(Path::new("/w"), || Err("not installed".to_string()));
        assert_eq!(
            subtypes(&events),
            ["harness_eval_profile", "mcp_server_unavailable"]
        );
        assert_eq!(events[1].1, json!({"server_id": "harness-tasks"}));
        assert!(fixture.is_none());
    }

    #[test]
    fn a_profile_picks_the_reset_mode_and_holds_summary_mode_against_the_daemon_7543() {
        let operator = Some(ResetCompaction::at(48_000));
        let dir = tempfile::tempdir().unwrap();
        // The paper's 4:3 limit when only the threshold is named.
        write(
            dir.path(),
            r#"{"format_version":1,"mcp_fixture":true,"compaction_reset_threshold_tokens":24000}"#,
        );
        let reset = load(dir.path()).compaction_reset(operator.clone()).unwrap();
        assert_eq!(
            (reset.threshold_tokens, reset.limit_tokens),
            (24_000, 32_000)
        );
        // An explicit limit is kept.
        write(
            dir.path(),
            r#"{"format_version":1,"compaction_reset_threshold_tokens":24000,"compaction_reset_limit_tokens":30000}"#,
        );
        let load_30 = load(dir.path());
        let reset = load_30.compaction_reset(None).unwrap();
        assert_eq!(
            (reset.threshold_tokens, reset.limit_tokens),
            (24_000, 30_000)
        );
        let (events, _) = load_30.launch_plan(dir.path(), || Err(String::new()));
        assert_eq!(
            events[0].1["compaction_reset"],
            json!({"threshold_tokens": 24_000, "limit_tokens": 30_000})
        );
        // A loaded profile without a threshold is summary mode, whatever the operator set; no
        // profile keeps the operator's setting.
        write(dir.path(), r#"{"format_version":1,"mcp_fixture":true}"#);
        assert_eq!(load(dir.path()).compaction_reset(operator.clone()), None);
        assert_eq!(
            EvalProfileLoad::Absent.compaction_reset(operator.clone()),
            operator
        );
        // Out of range or a limit alone is refused with a stable reason.
        for (text, reason) in [
            (
                r#"{"format_version":1,"compaction_reset_threshold_tokens":4000}"#,
                "reset_out_of_range",
            ),
            (
                r#"{"format_version":1,"compaction_reset_threshold_tokens":24000,"compaction_reset_limit_tokens":25000}"#,
                "reset_out_of_range",
            ),
            (
                r#"{"format_version":1,"compaction_reset_limit_tokens":32000}"#,
                "reset_limit_without_threshold",
            ),
        ] {
            write(dir.path(), text);
            assert_eq!(load(dir.path()), EvalProfileLoad::Invalid(reason), "{text}");
        }
    }

    #[test]
    fn only_a_loaded_profile_turns_eviction_on_and_the_launch_reports_it_7960() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!EvalProfileLoad::Absent.evict());
        write(dir.path(), r#"{"format_version":1}"#);
        assert!(!load(dir.path()).evict());
        write(dir.path(), r#"{"format_version":1,"evict":true}"#);
        let loaded = load(dir.path());
        assert!(loaded.evict());
        let (events, _) = loaded.launch_plan(dir.path(), || Err(String::new()));
        assert_eq!(events[0].1["evict"], json!(true));
        let policy =
            crate::compaction_policy::CompactionPolicy::default().with_evict(loaded.evict());
        assert_eq!(
            policy.evict,
            Some(crate::compaction_policy::EvictToolResults::default())
        );
        assert!(
            crate::compaction_policy::CompactionPolicy::default()
                .evict
                .is_none()
        );
    }

    #[test]
    fn a_profile_decides_recall_for_its_session_and_needs_the_reset_mode_7515() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            r#"{"format_version":1,"compaction_reset_threshold_tokens":24000,"recall":true}"#,
        );
        let with_recall = load(dir.path());
        assert!(with_recall.recall(false));
        let (events, _) = with_recall.launch_plan(dir.path(), || Err(String::new()));
        assert_eq!(events[0].1["recall"], json!(true));
        write(
            dir.path(),
            r#"{"format_version":1,"compaction_reset_threshold_tokens":24000}"#,
        );
        let reset_alone = load(dir.path());
        assert!(!reset_alone.recall(true));
        let text = serde_json::to_string(reset_alone.profile().unwrap()).unwrap();
        assert!(!text.contains("recall"), "{text}");
        assert!(EvalProfileLoad::Absent.recall(true));
        assert!(!EvalProfileLoad::Absent.recall(false));
        assert!(EvalProfileLoad::Invalid("malformed").recall(true));
        write(dir.path(), r#"{"format_version":1,"recall":true}"#);
        assert_eq!(
            load(dir.path()),
            EvalProfileLoad::Invalid("recall_without_reset")
        );
    }

    #[test]
    fn a_profile_offers_recall_after_a_compaction_in_summary_mode_7959() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            r#"{"format_version":1,"recall_after_compaction":true}"#,
        );
        let on = load(dir.path());
        assert!(on.recall_after_compaction());
        assert!(!on.recall(false));
        assert_eq!(on.compaction_reset(None), None);
        let (events, _) = on.launch_plan(dir.path(), || Err(String::new()));
        assert_eq!(events[0].1["recall_after_compaction"], json!(true));
        write(dir.path(), r#"{"format_version":1}"#);
        let off = load(dir.path());
        assert!(!off.recall_after_compaction());
        let text = serde_json::to_string(off.profile().unwrap()).unwrap();
        assert!(!text.contains("recall"), "{text}");
        assert!(!EvalProfileLoad::Absent.recall_after_compaction());
        assert!(!EvalProfileLoad::Invalid("malformed").recall_after_compaction());
    }

    #[test]
    fn a_profile_pins_the_instruction_mode_and_skills_else_the_session_keeps_its_own_7531() {
        let dir = tempfile::tempdir().unwrap();
        for (name, mode) in [
            ("none", InstructionMode::None),
            ("root", InstructionMode::Root),
            ("nested", InstructionMode::Nested),
        ] {
            for skills in [false, true] {
                write(
                    dir.path(),
                    &format!(
                        r#"{{"format_version":1,"instruction_files":"{name}","skills":{skills}}}"#
                    ),
                );
                let pinned = load(dir.path());
                for scope in [FilePathScope::WorkingDir, FilePathScope::TaskEnvironment] {
                    assert_eq!(pinned.instruction_files(scope), mode);
                }
                assert_eq!(pinned.skills(!skills), skills);
                assert_eq!(mode.as_str(), name);
            }
        }
        write(dir.path(), r#"{"format_version":1}"#);
        for unpinned in [
            load(dir.path()),
            EvalProfileLoad::Absent,
            EvalProfileLoad::Invalid("malformed"),
        ] {
            assert_eq!(
                unpinned.instruction_files(FilePathScope::WorkingDir),
                InstructionMode::Nested
            );
            assert_eq!(
                unpinned.instruction_files(FilePathScope::TaskEnvironment),
                InstructionMode::None
            );
            assert!(unpinned.skills(true) && !unpinned.skills(false));
        }
        write(
            dir.path(),
            r#"{"format_version":1,"instruction_files":"all"}"#,
        );
        assert_eq!(load(dir.path()), EvalProfileLoad::Invalid("malformed"));
    }

    #[test]
    fn the_arms_row_reads_back_what_it_recorded_7531() {
        let arms = LaunchArms {
            instruction_files: InstructionMode::Root,
            skills: false,
            skills_listed: false,
        };
        let content = arms.row_content();
        assert!(content.starts_with(EVAL_ARMS_ROW_PREFIX), "{content}");
        assert_eq!(LaunchArms::from_row_content(&content), Some(arms));
        assert_eq!(
            LaunchArms::from_row_content("[harness] project instructions"),
            None
        );
    }
}

/// Mac #1385 (hub #5962): the Harness profile an experiment arm names.
#[cfg(test)]
mod harness_profile_tests {
    use super::*;
    use crate::bench_profile::BenchProfileChoice;

    fn write(dir: &Path, text: &str) {
        let path = dir.join(EVAL_PROFILE_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn naming(family: &str, revision: u32) -> HarnessEvalProfile {
        HarnessEvalProfile {
            format_version: 1,
            mcp_fixture: true,
            harness_profile: Some(BenchProfileChoice {
                family: family.into(),
                revision,
            }),
            ..HarnessEvalProfile::default()
        }
    }

    #[test]
    fn a_profile_file_names_a_harness_profile_and_an_old_file_is_byte_identical() {
        // A file written before the field existed reads and writes back unchanged.
        let old = r#"{"format_version":1,"mcp_deferred_tool_threshold":64,"mcp_fixture":true}"#;
        let parsed: HarnessEvalProfile = serde_json::from_str(old).unwrap();
        assert_eq!(parsed.harness_profile, None);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), old);

        let named = naming("base", 2);
        let text = serde_json::to_string(&named).unwrap();
        assert_eq!(
            text,
            r#"{"format_version":1,"mcp_fixture":true,"harness_profile":{"family":"base","revision":2}}"#
        );
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &text);
        assert_eq!(load(dir.path()), EvalProfileLoad::Loaded(named));
    }

    #[test]
    fn an_unknown_family_or_revision_zero_is_refused_and_an_unknown_key_still_is() {
        let dir = tempfile::tempdir().unwrap();
        for (text, reason) in [
            (
                r#"{"format_version":1,"harness_profile":{"family":"mystery","revision":1}}"#,
                "harness_profile_invalid",
            ),
            (
                r#"{"format_version":1,"harness_profile":{"family":"OpenAi","revision":1}}"#,
                "harness_profile_invalid",
            ),
            (
                r#"{"format_version":1,"harness_profile":{"family":"base","revision":0}}"#,
                "harness_profile_invalid",
            ),
            (
                r#"{"format_version":1,"harness_profile":{"family":"base","revision":2,"model":"x"}}"#,
                "malformed",
            ),
            (
                r#"{"format_version":1,"harness_profile":"base:2"}"#,
                "malformed",
            ),
            (r#"{"format_version":1,"harness_profiles":[]}"#, "malformed"),
        ] {
            write(dir.path(), text);
            assert_eq!(load(dir.path()), EvalProfileLoad::Invalid(reason), "{text}");
        }
        // Every family the Harness defines is accepted; whether this build defines the
        // revision is the daemon's check at launch.
        for family in crate::harness_skills::FAMILIES {
            assert_eq!(naming(family, 9).validate(), Ok(()), "{family}");
        }
    }

    #[test]
    fn the_launch_event_names_the_profile_only_when_the_file_does() {
        let unused = || -> Result<PathBuf, String> { Err("not installed".into()) };
        let mut named = naming("base", 2);
        named.mcp_fixture = false;
        let (events, _) =
            EvalProfileLoad::Loaded(named.clone()).launch_plan(Path::new("/w"), unused);
        assert_eq!(events[0].0, "harness_eval_profile");
        assert_eq!(
            events[0].1,
            json!({
                "mcp_deferred_tool_threshold": null,
                "mcp_fixture": false,
                "compaction_reset": null,
                "harness_profile": "base:2",
            })
        );
        // Without the field the event is what it was before the field existed.
        named.harness_profile = None;
        let (events, _) = EvalProfileLoad::Loaded(named).launch_plan(Path::new("/w"), unused);
        assert_eq!(
            events[0].1,
            json!({"mcp_deferred_tool_threshold": null, "mcp_fixture": false, "compaction_reset": null})
        );
    }
}
