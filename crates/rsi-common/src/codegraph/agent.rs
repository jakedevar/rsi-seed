//! Read-only CLI graph replies. Unavailability is distinct from an empty query.
use super::{
    CodegraphIndexPhaseV1, CodegraphReadResultV1, CodegraphSnapshotSummaryV1,
    CodegraphSourceStateV1, CodegraphStatusV1,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodegraphAgentAvailabilityV1 {
    Available,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodegraphAgentUnavailableV1 {
    ServiceUnavailable,
    NoProjectCheckout,
    NoRegisteredPrimaryGraph,
    NoReadySnapshot,
    IndexingDisabled,
    IndexUnreadable,
    Busy,
    ReadFailed,
    ReadTimedOut,
    OutputLimit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodegraphAgentReplyV1 {
    pub availability: CodegraphAgentAvailabilityV1,
    pub reason: Option<CodegraphAgentUnavailableV1>,
    pub source: String,
    /// The commit recorded when the answering snapshot was published (#5905):
    /// exact for `source_state` `commit`, the base for `dirty`, else unknown.
    pub source_commit: String,
    pub source_state: CodegraphSourceStateV1,
    /// The caller's checkout HEAD now, never the snapshot's commit.
    pub caller_head: Option<String>,
    /// Commits the caller's HEAD has that the snapshot lacks, and the reverse;
    /// `None` when either commit is unknown.
    pub commits_behind_caller: Option<u64>,
    pub commits_ahead_of_caller: Option<u64>,
    pub generation: Option<i64>,
    pub snapshot_digest: Option<String>,
    /// Last successful index observation, unknown if publication raced the read.
    pub indexed_at: Option<String>,
    pub index_state: Option<CodegraphIndexPhaseV1>,
    pub indexing_enabled: Option<bool>,
    pub warning: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<CodegraphStatusV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<CodegraphReadResultV1>,
}

pub const NATIVE_MAX_OUTPUT_BYTES: usize = 48 * 1024;
pub const NATIVE_MAX_OUTPUT_TOKENS: usize = 8_000;
const AGENT_FRAMING_BYTES: usize = 2_048;
pub const AGENT_GRAPH_WARNING: &str = "This is the project graph (origin/rolling when the project has it), not your branch. It describes source_commit (see source_state) and may be behind your code: commits_behind_caller counts your commits it lacks. Verify leads in source. Rust, Cargo and Markdown only; unresolved dispatch and no dependents never prove independence.";

impl CodegraphAgentReplyV1 {
    pub fn unavailable(reason: CodegraphAgentUnavailableV1) -> Self {
        Self {
            availability: CodegraphAgentAvailabilityV1::Unavailable,
            reason: Some(reason),
            source: "project_graph".into(),
            source_commit: "unknown".into(),
            source_state: CodegraphSourceStateV1::LegacyUnknown,
            caller_head: None,
            commits_behind_caller: None,
            commits_ahead_of_caller: None,
            generation: None,
            snapshot_digest: None,
            indexed_at: None,
            index_state: None,
            indexing_enabled: None,
            warning: AGENT_GRAPH_WARNING.into(),
            status: None,
            result: None,
        }
    }

    pub fn from_status(status: &CodegraphStatusV1, head: Option<String>, enabled: bool) -> Self {
        let mut reply = Self::unavailable(if enabled {
            CodegraphAgentUnavailableV1::NoReadySnapshot
        } else {
            CodegraphAgentUnavailableV1::IndexingDisabled
        });
        if let Some(snapshot) = &status.ready {
            reply.availability = CodegraphAgentAvailabilityV1::Available;
            reply.reason = None;
            reply.generation = Some(snapshot.generation);
            reply.snapshot_digest = Some(snapshot.snapshot_digest.clone());
            reply.set_snapshot_source(snapshot);
        }
        reply.caller_head = head;
        reply.indexed_at = status.last_success_at.clone();
        reply.index_state = Some(status.phase);
        reply.indexing_enabled = Some(enabled);
        reply
    }

    /// The query's pinned snapshot owns the answering identity. A publication
    /// between status and query means the observed index time is unknown.
    pub fn set_result(&mut self, result: CodegraphReadResultV1) {
        let snapshot = &result.meta.snapshot;
        if self.generation != Some(snapshot.generation)
            || self.snapshot_digest.as_ref() != Some(&snapshot.snapshot_digest)
        {
            self.indexed_at = None;
        }
        self.generation = Some(snapshot.generation);
        self.snapshot_digest = Some(snapshot.snapshot_digest.clone());
        let snapshot = snapshot.clone();
        self.set_snapshot_source(&snapshot);
        self.result = Some(result);
    }

    /// Provenance always follows the answering snapshot; a distance measured
    /// for another commit is dropped.
    fn set_snapshot_source(&mut self, snapshot: &CodegraphSnapshotSummaryV1) {
        let commit = snapshot.source_commit.clone();
        if commit.as_deref() != Some(self.source_commit.as_str()) {
            self.set_distance(None);
        }
        self.source_state = snapshot.source_state;
        self.source_commit = commit.unwrap_or_else(|| "unknown".into());
    }

    /// The snapshot commit and caller HEAD a distance is measured between.
    pub fn distance_inputs(&self) -> Option<(&str, &str)> {
        let known = matches!(
            self.source_state,
            CodegraphSourceStateV1::Commit | CodegraphSourceStateV1::Dirty
        ) && self.source_commit != "unknown";
        known
            .then_some(self.source_commit.as_str())
            .zip(self.caller_head.as_deref())
    }

    /// `(behind, ahead)` of the caller's HEAD, or unknown.
    pub fn set_distance(&mut self, distance: Option<(u64, u64)>) {
        self.commits_behind_caller = distance.map(|(behind, _)| behind);
        self.commits_ahead_of_caller = distance.map(|(_, ahead)| ahead);
    }

    pub fn set_status(&mut self, mut status: CodegraphStatusV1) {
        status.last_error = status
            .last_error
            .map(|_| "Indexing failed; inspect daemon logs".into());
        self.status = Some(status);
    }

    pub fn into_bounded_value(self) -> serde_json::Result<serde_json::Value> {
        let value = serde_json::to_value(self)?;
        if value.to_string().len() > NATIVE_MAX_OUTPUT_BYTES.min(NATIVE_MAX_OUTPUT_TOKENS) {
            serde_json::to_value(Self::unavailable(CodegraphAgentUnavailableV1::OutputLimit))
        } else {
            Ok(value)
        }
    }
}

impl super::CodegraphNativeReadV1 {
    /// Reserve framing inside the existing conservative native byte/token cap.
    pub fn reserve_agent_framing(&mut self) {
        self.limits.max_output_bytes = self
            .limits
            .max_output_bytes
            .min(NATIVE_MAX_OUTPUT_BYTES - AGENT_FRAMING_BYTES);
        self.limits.max_output_tokens = self
            .limits
            .max_output_tokens
            .min(NATIVE_MAX_OUTPUT_TOKENS - AGENT_FRAMING_BYTES);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_and_oversized_replies_preserve_typed_output_budget() {
        let reply =
            CodegraphAgentReplyV1::unavailable(CodegraphAgentUnavailableV1::NoReadySnapshot);
        let value = reply.into_bounded_value().unwrap();
        let typed: CodegraphAgentReplyV1 = serde_json::from_value(value).unwrap();
        assert_eq!(
            typed.availability,
            CodegraphAgentAvailabilityV1::Unavailable
        );
        assert_eq!(
            typed.reason,
            Some(CodegraphAgentUnavailableV1::NoReadySnapshot)
        );
        assert_eq!(typed.source_commit, "unknown");
        assert_eq!(typed.source_state, CodegraphSourceStateV1::LegacyUnknown);
        assert_eq!(typed.distance_inputs(), None);
        let mut oversized = typed;
        oversized.warning = "x".repeat(NATIVE_MAX_OUTPUT_BYTES + 1);
        let value = oversized.into_bounded_value().unwrap();
        assert_eq!(value["reason"], "output_limit");
        assert!(value.to_string().len() <= NATIVE_MAX_OUTPUT_TOKENS);
    }

    /// #5905: commit fields describe the answering snapshot, never a HEAD.
    #[test]
    fn provenance_follows_the_answering_snapshot_and_drops_a_stale_distance() {
        let snapshot = |commit: &str| CodegraphSnapshotSummaryV1 {
            project_id: uuid::Uuid::nil(),
            repository_id: uuid::Uuid::nil(),
            workspace_id: uuid::Uuid::nil(),
            generation: 1,
            snapshot_digest: String::new(),
            graph_digest: String::new(),
            source_state: CodegraphSourceStateV1::Commit,
            source_commit: Some(commit.to_owned()),
        };
        let (first, head, second) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let mut reply =
            CodegraphAgentReplyV1::unavailable(CodegraphAgentUnavailableV1::NoReadySnapshot);
        reply.caller_head = Some(head.clone());
        reply.set_snapshot_source(&snapshot(&first));
        assert_eq!(reply.source_state, CodegraphSourceStateV1::Commit);
        assert_eq!(
            reply.distance_inputs(),
            Some((first.as_str(), head.as_str()))
        );
        reply.set_distance(Some((3, 0)));
        reply.set_snapshot_source(&snapshot(&first));
        assert_eq!(reply.commits_behind_caller, Some(3));
        reply.set_snapshot_source(&snapshot(&second));
        assert_eq!(reply.source_commit, second);
        assert_eq!(reply.commits_behind_caller, None);
        assert_eq!(reply.commits_ahead_of_caller, None);
    }
}

/// A compact typed unavailable response for adapters without a ready graph.
pub fn unavailable_agent_graph(reason: CodegraphAgentUnavailableV1) -> serde_json::Value {
    CodegraphAgentReplyV1::unavailable(reason)
        .into_bounded_value()
        .expect("Codegraph unavailable reply serializes")
}
