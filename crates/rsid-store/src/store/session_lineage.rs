//! Nearest-ancestor reads over the `continued_from` chain (#6418).
//!
//! A session's launch bindings (Harness tool policy, exec target, completion
//! gates) are written once at a fresh launch; a continued or rotated session
//! resolves each one from the nearest session of its chain that carries it. A
//! valid chain has no length limit: a manager seat rotates as often as it
//! needs to. A 64-hop wall here once made the hub PM's 63rd rotation child
//! unlaunchable and stranded the seat. Only a cycle, which a valid chain
//! never contains, is refused, so a launch still fails closed instead of
//! looping.

use super::Store;
use crate::error::{DaemonError, Result};
use rusqlite::OptionalExtension;
use std::collections::HashSet;
use uuid::Uuid;

// One hop each: the session's `continued_from` and its own binding (NULL when
// it carries none). A binding row needs its session row (foreign key).
const TOOL_POLICY_HOP: &str = "SELECT s.continued_from, b.policy_json FROM sessions s \
     LEFT JOIN session_tool_policies b ON b.session_id=s.id WHERE s.id=?1";
const EXEC_TARGET_HOP: &str = "SELECT s.continued_from, b.target_json FROM sessions s \
     LEFT JOIN session_exec_targets b ON b.session_id=s.id WHERE s.id=?1";
const COMPLETION_GATES_HOP: &str = "SELECT s.continued_from, b.gates_json FROM sessions s \
     LEFT JOIN session_completion_gates b ON b.session_id=s.id WHERE s.id=?1";

/// The launch binding a lineage walk resolves.
#[derive(Clone, Copy, Debug)]
pub(super) enum LineageBinding {
    ToolPolicy,
    ExecTarget,
    CompletionGates,
}

impl LineageBinding {
    const fn label(self) -> &'static str {
        match self {
            Self::ToolPolicy => "session tool policy",
            Self::ExecTarget => "session exec target",
            Self::CompletionGates => "session completion gates",
        }
    }
}

impl Store {
    /// The stored JSON of `binding` for `session_id`, else for its nearest
    /// `continued_from` ancestor that has one; `None` when no session of the
    /// chain does (or the chain reaches a missing or unparseable link). A
    /// chain that revisits a session is an error, never a silent `None`.
    pub(super) fn nearest_lineage_binding(
        &self,
        session_id: Uuid,
        binding: LineageBinding,
    ) -> Result<Option<String>> {
        let mut statement = match binding {
            LineageBinding::ToolPolicy => self.conn.prepare_cached(TOOL_POLICY_HOP)?,
            LineageBinding::ExecTarget => self.conn.prepare_cached(EXEC_TARGET_HOP)?,
            LineageBinding::CompletionGates => self.conn.prepare_cached(COMPLETION_GATES_HOP)?,
        };
        let mut visited = HashSet::new();
        let mut current = session_id;
        loop {
            if !visited.insert(current) {
                return Err(DaemonError::Store(format!(
                    "{} lineage contains a continued_from cycle at {current}",
                    binding.label()
                )));
            }
            let Some((parent, json)) = statement
                .query_row([current.to_string()], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                })
                .optional()?
            else {
                return Ok(None);
            };
            if json.is_some() {
                return Ok(json);
            }
            match parent.and_then(|text| Uuid::parse_str(&text).ok()) {
                Some(next) => current = next,
                None => return Ok(None),
            }
        }
    }

    /// `session` and its `continued_from` ancestors, nearest first (#6451).
    /// See [`continued_from_chain_on`].
    ///
    /// # Errors
    /// Fails on `SQLite` errors and on a chain that revisits a session.
    pub fn continued_from_chain(&self, session: Uuid) -> Result<Vec<Uuid>> {
        continued_from_chain_on(&self.conn, session)
    }

    /// Whether `descendant` is `ancestor` or reaches it through
    /// `continued_from` parents, with no hop bound (#6514).
    ///
    /// # Errors
    /// Fails on `SQLite` errors and on a chain that revisits a session before
    /// it reaches `ancestor`.
    pub fn continued_from_reaches(&self, descendant: Uuid, ancestor: Uuid) -> Result<bool> {
        Ok(walk_continued_from_on(&self.conn, descendant, |id| {
            Ok((id == ancestor).then_some(()))
        })?
        .is_some())
    }
}

/// One `continued_from` hop: the parent `session` names, `None` when the row
/// is missing, carries no parent or names an unparseable one.
const CONTINUED_FROM_HOP: &str = "SELECT continued_from FROM sessions WHERE id=?1";

/// The refusal for a `continued_from` chain that revisits `at`. A valid chain
/// never loops, so this is corrupt data: callers surface it, never stop on it
/// silently (#6451).
pub(crate) fn continued_from_cycle(at: Uuid) -> DaemonError {
    DaemonError::Store(format!(
        "continued_from_cycle: the rotation lineage revisits {at}"
    ))
}

/// Visit `start`, then each `continued_from` ancestor nearest first, until
/// `visit` returns `Some` (returned) or the chain ends (`None`). A valid
/// chain has no length limit: a manager seat rotates as often as it needs to,
/// and a fixed hop bound here would strand its long lineage (#6418, #6451).
/// An ancestor id is visited even when its own row is missing; the walk ends
/// after it. A chain that revisits a session is [`continued_from_cycle`].
///
/// # Errors
/// Fails on `SQLite` errors, a cycle, or an error `visit` returns.
pub(crate) fn walk_continued_from_on<T>(
    conn: &rusqlite::Connection,
    start: Uuid,
    mut visit: impl FnMut(Uuid) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let mut statement = conn.prepare_cached(CONTINUED_FROM_HOP)?;
    let mut visited = HashSet::new();
    let mut current = start;
    loop {
        if !visited.insert(current) {
            return Err(continued_from_cycle(current));
        }
        if let Some(found) = visit(current)? {
            return Ok(Some(found));
        }
        let parent = statement
            .query_row([current.to_string()], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .flatten()
            .and_then(|text| Uuid::parse_str(&text).ok());
        match parent {
            Some(next) => current = next,
            None => return Ok(None),
        }
    }
}

/// `session` and every `continued_from` ancestor, nearest first, with no
/// length limit; a cycle is [`continued_from_cycle`].
///
/// # Errors
/// Fails on `SQLite` errors and on a cycle.
pub(crate) fn continued_from_chain_on(
    conn: &rusqlite::Connection,
    session: Uuid,
) -> Result<Vec<Uuid>> {
    let mut chain = Vec::new();
    walk_continued_from_on::<()>(conn, session, |id| {
        chain.push(id);
        Ok(None)
    })?;
    Ok(chain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rsi_common::completion_gates::{CompletionGate, CompletionGates};
    use rsi_common::exec_target::{ContainerExecTarget, DEFAULT_PER_CALL_CEILING_SECS, ExecTarget};
    use rsi_common::harness_tool_policy::{HarnessToolPolicy, WebAccessMode};

    fn policy(mode: WebAccessMode) -> HarnessToolPolicy {
        HarnessToolPolicy {
            web_access: Some(mode),
            denied_tools: vec!["shell".into()],
            ..HarnessToolPolicy::default()
        }
    }

    fn container(name: &str) -> ExecTarget {
        ExecTarget::Container(ContainerExecTarget {
            docker_host: "ssh://arch-laptop".into(),
            container: name.into(),
            workdir: "/app".into(),
            user: None,
            compose_project: "tb2-trial".into(),
            pinned_digests: vec![format!("sha256:{}", "a".repeat(64))],
            per_call_ceiling_secs: DEFAULT_PER_CALL_CEILING_SECS,
        })
    }

    fn gates(name: &str) -> CompletionGates {
        CompletionGates {
            gates: vec![CompletionGate {
                name: name.into(),
                command: "true".into(),
                timeout_secs: 1,
                max_output_bytes: 1024,
            }],
            max_attempts: 1,
        }
    }

    fn seed_session(store: &Store, continued_from: Option<Uuid>) -> Uuid {
        let id = Uuid::new_v4();
        let mut session =
            crate::test_support::test_session(id, std::path::PathBuf::from("/tmp/lineage"));
        session.continued_from = continued_from;
        store.insert_session(&session).unwrap();
        id
    }

    /// `length` sessions, each continued from the one before; returns them root first.
    fn seed_chain(store: &Store, length: usize) -> Vec<Uuid> {
        let mut chain: Vec<Uuid> = Vec::with_capacity(length);
        for _ in 0..length {
            let id = seed_session(store, chain.last().copied());
            chain.push(id);
        }
        chain
    }

    fn bind_all(store: &Store, id: Uuid, name: &str, mode: WebAccessMode) {
        let now = Utc::now();
        assert!(
            store
                .insert_session_tool_policy(id, &policy(mode), now)
                .unwrap()
        );
        assert!(
            store
                .insert_session_exec_target(id, &container(name), now)
                .unwrap()
        );
        assert!(
            store
                .insert_session_completion_gates(id, &gates(name), now)
                .unwrap()
        );
    }

    fn assert_resolves(store: &Store, id: Uuid, name: &str, mode: WebAccessMode) {
        assert_eq!(
            store.resolve_session_tool_policy(id).unwrap(),
            Some(policy(mode))
        );
        assert_eq!(
            store.resolve_session_exec_target(id).unwrap(),
            Some(container(name))
        );
        assert_eq!(
            store.resolve_session_completion_gates(id).unwrap(),
            Some(gates(name))
        );
    }

    /// #6418 acceptance 1: a 600-session rotation lineage (the hub PM was
    /// stranded at 63) resolves all three bindings exactly as a short one
    /// does: the root's at every depth, a nearer session's below it, and none
    /// for an unbound chain.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_long_rotation_lineage_resolves_every_binding_like_a_short_one() {
        let store = Store::open_in_memory().unwrap();
        let chain = seed_chain(&store, 600);
        bind_all(&store, chain[0], "root", WebAccessMode::HostedOnly);
        for depth in [0, 1, 63, 64, 65, 500, 599] {
            assert_resolves(&store, chain[depth], "root", WebAccessMode::HostedOnly);
        }
        bind_all(&store, chain[300], "nearer", WebAccessMode::Disabled);
        assert_resolves(&store, chain[299], "root", WebAccessMode::HostedOnly);
        for depth in [300, 301, 599] {
            assert_resolves(&store, chain[depth], "nearer", WebAccessMode::Disabled);
        }
        let unbound = seed_chain(&store, 600);
        let tip = unbound[599];
        assert_eq!(store.resolve_session_tool_policy(tip).unwrap(), None);
        assert_eq!(store.resolve_session_exec_target(tip).unwrap(), None);
        assert_eq!(store.resolve_session_completion_gates(tip).unwrap(), None);
    }

    /// The only refusal left: a corrupt chain that loops fails closed, naming
    /// the binding, instead of spinning or reading as unbound.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_continued_from_cycle_fails_closed_instead_of_looping() {
        let store = Store::open_in_memory().unwrap();
        let chain = seed_chain(&store, 3);
        store
            .conn
            .execute(
                "UPDATE sessions SET continued_from=?1 WHERE id=?2",
                [chain[2].to_string(), chain[0].to_string()],
            )
            .unwrap();
        let policy = store.resolve_session_tool_policy(chain[1]).unwrap_err();
        assert!(
            policy
                .to_string()
                .contains("session tool policy lineage contains a continued_from cycle"),
            "{policy}"
        );
        let target = store.resolve_session_exec_target(chain[2]).unwrap_err();
        assert!(
            target.to_string().contains("session exec target lineage"),
            "{target}"
        );
        let gates = store
            .resolve_session_completion_gates(chain[0])
            .unwrap_err();
        assert!(
            gates
                .to_string()
                .contains("session completion gates lineage"),
            "{gates}"
        );
        // A binding inside the loop is still found before the loop closes.
        bind_all(&store, chain[1], "inside", WebAccessMode::Enabled);
        assert_resolves(&store, chain[0], "inside", WebAccessMode::Enabled);
    }

    /// #6451: the shared walk returns a 600-session lineage whole, nearest
    /// first, and refuses a cycle by name instead of looping or truncating.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_continued_from_chain_has_no_hop_bound_and_refuses_a_cycle_6451() {
        let store = Store::open_in_memory().unwrap();
        let chain = seed_chain(&store, 600);
        let walked = store.continued_from_chain(chain[599]).unwrap();
        let expected: Vec<Uuid> = chain.iter().rev().copied().collect();
        assert_eq!(walked, expected);
        store
            .conn
            .execute(
                "UPDATE sessions SET continued_from=?1 WHERE id=?2",
                [chain[599].to_string(), chain[0].to_string()],
            )
            .unwrap();
        let error = store.continued_from_chain(chain[300]).unwrap_err();
        assert!(
            error.to_string().contains("continued_from_cycle"),
            "{error}"
        );
    }

    /// #6514: `continued_from_reaches` relates a session to an ancestor 300
    /// hops up, and a cycle that never reaches the ancestor is an error.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn continued_from_reaches_a_distant_ancestor_and_refuses_a_cycle_6514() {
        let store = Store::open_in_memory().unwrap();
        let chain = seed_chain(&store, 301);
        assert!(store.continued_from_reaches(chain[300], chain[0]).unwrap());
        assert!(
            store
                .continued_from_reaches(chain[300], chain[300])
                .unwrap()
        );
        let stranger = seed_session(&store, None);
        assert!(!store.continued_from_reaches(chain[300], stranger).unwrap());
        store
            .conn
            .execute(
                "UPDATE sessions SET continued_from=?1 WHERE id=?2",
                [chain[300].to_string(), chain[0].to_string()],
            )
            .unwrap();
        let error = store
            .continued_from_reaches(chain[300], stranger)
            .unwrap_err();
        assert!(
            error.to_string().contains("continued_from_cycle"),
            "{error}"
        );
    }
}
