//! Role-scoped control catalog (#7508) and its hot set (#7523): which native
//! control tools a Harness session advertises to its model, and which wait
//! behind `tool_search`.
//!
//! The daemon reads the caller's advertised verbs from the same authority
//! projection that fills `AgentGetAuthorityCatalog`; this module turns them into
//! a plan over native tool names:
//!
//! - **advertised**: the hot set, the control tools most calls use, of those the
//!   roles permit;
//! - **deferred**: the other control tools the roles permit, found by search;
//! - **scoped out**: control tools no role of the caller names. They are also
//!   searchable, so a verb the daemon accepts but the projection does not
//!   advertise is never out of reach.
//!
//! The plan never grants or refuses a call: every hidden tool stays registered
//! and callable, the daemon still checks every call, and a search hit or an
//! accepted call reveals the tool (`tool_reveal`). Each launch (one per turn)
//! reads the projection again, so a role change costs one prompt-cache miss.

use rsi_common::agent_control_schema::{
    AgentControlDescriptorV1, AgentControlVerbV1, agent_control_catalog_v1,
};
use std::collections::{BTreeSet, HashSet};

/// The search "server" of a deferred control tool the caller's roles permit.
pub const CONTROL_SERVER: &str = "rsi-control";
/// The search "server" of a control tool no role of the caller names: the
/// daemon will most likely refuse it, but it decides.
pub const CONTROL_OTHER_ROLES_SERVER: &str = "rsi-control-other-roles";

/// Control tools every session keeps loaded when its roles permit them: the
/// catalog (the preamble's first call), the four tools behind 80% of control
/// calls (read and update an Issue, read a job, create an Issue; #7493) and the
/// finishing tools (submit the scoped test, wake on it, publish the branch; the
/// handoff is `update_issue`). `submit_job` and `schedule_wake` advertise an
/// abridged definition (#7518, `compact_controls`), which is what keeps them hot.
pub const HOT_CONTROL_TOOLS: &[&str] = &[
    "rsi_control_authority_catalog",
    "rsi_control_get_issue",
    "rsi_control_update_issue",
    "rsi_control_get_job",
    "rsi_control_create_issue",
    "rsi_control_submit_job",
    "schedule_wake",
    "rsi_control_publish_source",
];

/// The manager tools a seat calls on most wakes; kept loaded only when the
/// caller's roles permit them, so a worker never sees them.
pub const MANAGER_HOT_CONTROL_TOOLS: &[&str] = &[
    "rsi_control_manager_inbox",
    "rsi_control_manager_control",
    "rsi_control_manager_update",
    "rsi_control_enqueue_landing_source",
    "rsi_control_list_issues",
];

/// The control-tool plan of one launch. The default hides nothing, which is the
/// unscoped behaviour (a launch whose projection could not be read).
#[derive(Debug, Default)]
pub struct ControlToolScope {
    scoped_out: HashSet<&'static str>,
    deferred: HashSet<&'static str>,
}

fn native_name(descriptor: &AgentControlDescriptorV1) -> Option<&'static str> {
    descriptor.native_tool.map(|tool| tool.name())
}

fn hot(name: &str) -> bool {
    HOT_CONTROL_TOOLS.contains(&name) || MANAGER_HOT_CONTROL_TOOLS.contains(&name)
}

impl ControlToolScope {
    /// Hide every catalogued native control tool whose verb is not in
    /// `advertised` (#7508). A tool name an advertised verb also names stays,
    /// and a tool the catalog does not name (file, shell, the program guard) is
    /// never hidden.
    #[must_use]
    pub fn from_advertised(advertised: &[AgentControlVerbV1]) -> Self {
        let catalog = agent_control_catalog_v1();
        let kept: HashSet<&str> = catalog
            .iter()
            .filter(|descriptor| advertised.contains(&descriptor.verb))
            .filter_map(native_name)
            .collect();
        let scoped_out = catalog
            .iter()
            .filter_map(native_name)
            .filter(|name| !kept.contains(name))
            .collect();
        Self {
            scoped_out,
            deferred: HashSet::new(),
        }
    }

    /// [`Self::from_advertised`], then defer every permitted control tool
    /// outside the hot set behind search (#7523).
    #[must_use]
    pub fn with_hot_set(advertised: &[AgentControlVerbV1]) -> Self {
        let mut scope = Self::from_advertised(advertised);
        scope.deferred = agent_control_catalog_v1()
            .iter()
            .filter_map(native_name)
            .filter(|name| !scope.scoped_out.contains(name) && !hot(name))
            .collect();
        scope
    }

    /// Whether `name` is left out of the advertised tool list before any reveal.
    #[must_use]
    pub fn is_hidden(&self, name: &str) -> bool {
        self.scoped_out.contains(name) || self.deferred.contains(name)
    }

    /// Whether `name` is a catalogued native control tool, the only tools a
    /// role can scope out (#7529).
    #[must_use]
    pub fn is_scopable(name: &str) -> bool {
        agent_control_catalog_v1()
            .iter()
            .filter_map(native_name)
            .any(|tool| tool == name)
    }

    /// Whether no role of the caller names `name`.
    #[must_use]
    pub fn is_scoped_out(&self, name: &str) -> bool {
        self.scoped_out.contains(name)
    }

    /// Every hidden tool, in name order.
    #[must_use]
    pub fn hidden(&self) -> Vec<&'static str> {
        let names: BTreeSet<&'static str> = self
            .scoped_out
            .iter()
            .chain(self.deferred.iter())
            .copied()
            .collect();
        names.into_iter().collect()
    }

    /// The search entries `(server_id, name, description)` of the hidden tools
    /// `describe` knows (the registered ones), in name order: permitted tools
    /// under [`CONTROL_SERVER`], scoped-out ones under
    /// [`CONTROL_OTHER_ROLES_SERVER`].
    #[must_use]
    pub fn search_entries(
        &self,
        describe: impl Fn(&str) -> Option<String>,
    ) -> Vec<(String, String, String)> {
        self.hidden()
            .into_iter()
            .filter_map(|name| {
                let server = if self.is_scoped_out(name) {
                    CONTROL_OTHER_ROLES_SERVER
                } else {
                    CONTROL_SERVER
                };
                Some((server.to_string(), name.to_string(), describe(name)?))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AgentControlVerbV1 as Verb;

    #[test]
    fn the_default_scope_hides_nothing() {
        let scope = ControlToolScope::default();
        assert!(!scope.is_hidden("rsi_control_manager_inbox"));
        assert!(scope.hidden().is_empty());
    }

    #[test]
    fn only_tools_of_verbs_outside_the_advertised_set_are_hidden() {
        let scope = ControlToolScope::from_advertised(&[
            Verb::GetAuthorityCatalog,
            Verb::SubmitJob,
            Verb::UpdateIssue,
        ]);
        for kept in [
            "rsi_control_authority_catalog",
            "rsi_control_submit_job",
            "rsi_control_update_issue",
            // Not a catalogued control tool, so never scoped out.
            "rsi_control_program_guard",
            "shell",
        ] {
            assert!(!scope.is_hidden(kept), "{kept}");
        }
        for hidden in [
            "rsi_control_manager_inbox",
            "rsi_control_spawn",
            "rsi_control_topology_execute",
        ] {
            assert!(scope.is_hidden(hidden), "{hidden}");
        }
    }

    /// #7523: the hot set stays advertised, a permitted tool outside it is
    /// deferred, and a manager tool is hot only for a role that permits it.
    #[test]
    fn the_hot_set_stays_and_the_rest_is_deferred_7523() {
        let worker = ControlToolScope::with_hot_set(&[
            Verb::GetAuthorityCatalog,
            Verb::GetIssue,
            Verb::UpdateIssue,
            Verb::GetJob,
            Verb::CreateIssue,
            Verb::SubmitJob,
            Verb::ScheduleWake,
            Verb::PublishSource,
            Verb::ListJobs,
            Verb::QueryFailureSignatures,
        ]);
        let advertised: Vec<&str> = agent_control_catalog_v1()
            .iter()
            .filter_map(native_name)
            .filter(|name| !worker.is_hidden(name))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut expected = HOT_CONTROL_TOOLS.to_vec();
        expected.sort_unstable();
        assert_eq!(advertised, expected);
        assert!(worker.is_hidden("rsi_control_list_jobs"));
        assert!(!worker.is_scoped_out("rsi_control_list_jobs"));
        assert!(worker.is_scoped_out("rsi_control_manager_inbox"));

        let manager = ControlToolScope::with_hot_set(&[Verb::ManagerInbox, Verb::ManagerSend]);
        assert!(!manager.is_hidden("rsi_control_manager_inbox"));
        assert!(manager.is_hidden("rsi_control_manager_send"));
        assert!(!manager.is_scoped_out("rsi_control_manager_send"));
    }

    /// #7523: every hidden tool is searchable, under a server that says whether
    /// the caller's roles name it; an unregistered tool is skipped.
    #[test]
    fn search_entries_cover_every_registered_hidden_tool_7523() {
        let scope = ControlToolScope::with_hot_set(&[Verb::GetAuthorityCatalog, Verb::ListJobs]);
        let entries = scope.search_entries(|name| {
            (name != "rsi_control_spawn").then(|| format!("{name} does a thing"))
        });
        let names: Vec<&str> = entries.iter().map(|entry| entry.1.as_str()).collect();
        assert_eq!(names.len(), scope.hidden().len() - 1);
        let server = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.1 == name)
                .map(|entry| entry.0.clone())
        };
        assert_eq!(
            server("rsi_control_list_jobs").as_deref(),
            Some(CONTROL_SERVER)
        );
        assert_eq!(
            server("rsi_control_manager_inbox").as_deref(),
            Some(CONTROL_OTHER_ROLES_SERVER)
        );
        assert_eq!(server("rsi_control_spawn"), None);
    }
}
