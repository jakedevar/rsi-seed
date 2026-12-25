//! Issue #599 S1: the session whose live custody backs a DB-native review.
//!
//! The recorded work author stays the review's identity (reservation keys,
//! self-review refusal). Only the custody holder may differ: when the author
//! was rotated away, its sandbox is owned by a rotation tip. That tip is
//! resolved from durable custody rows, never from titles or agent input.
use super::{HarnessManagerConfigV1, OptionalExtension, Result, Store, Uuid, params, refused};
use rsi_common::types::{Session, SessionStatus};
use std::path::Path;

/// Repository authority retained after executable sandbox custody is purged.
/// This permits an exact-source review fork, never execution in the old root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReclaimedReviewSource {
    pub custody_id: Uuid,
    pub generation: u64,
    pub repository: std::path::PathBuf,
    pub repository_identity: String,
    pub base_commit: String,
    pub reclaimed_root: String,
}

impl ReclaimedReviewSource {
    pub fn verify(&self, commit: &str) -> Result<()> {
        crate::sandbox::git_worktree::review_repository_source_holds_bounded(
            &self.repository,
            &self.repository_identity,
            &self.base_commit,
            commit,
        )
        .map_err(|error| {
            crate::error::DaemonError::InvalidParam(format!(
                "manager_review_reclaimed_source_unavailable: sandbox {}: {error}",
                self.reclaimed_root
            ))
        })
    }
}

fn unavailable() -> crate::error::DaemonError {
    refused("manager_review_source_unavailable")
}

impl Store {
    /// Resolve only a daemon-recorded purged root, with its executable paths
    /// atomically cleared. Missing or quarantined live custody never falls back.
    pub fn manager_review_reclaimed_source(
        &self,
        author: &Session,
    ) -> Result<Option<ReclaimedReviewSource>> {
        let row: Option<(String, i64, String, String, String, String)> = self.conn.query_row(
            "SELECT r.custody_id,r.generation,r.canonical_repo_dir,r.repository_identity,r.source_commit,r.sandbox_root
               FROM sessions s JOIN sandbox_custody_roots r ON r.custody_id=s.sandbox_custody_id
              WHERE s.id=?1 AND s.sandbox_kind='GitWorktree'
                AND s.sandbox_cleanup_state='Purged' AND s.sandbox_root IS NULL AND s.sandbox_branch IS NULL
                AND r.state='purged' AND r.owner_session_id IS NULL
                AND r.validation_state='verified' AND r.validated_generation=r.generation
                AND r.reserved_effects=0 AND r.active_effects=0",
            [author.id.to_string()],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
        ).optional()?;
        let Some((id, generation, repository, identity, base, root)) = row else {
            return Ok(None);
        };
        if Path::new(&repository) != author.working_dir {
            return Err(refused("manager_v2_custody_repository_changed"));
        }
        Ok(Some(ReclaimedReviewSource {
            custody_id: Uuid::parse_str(&id).map_err(|_| unavailable())?,
            generation: u64::try_from(generation).map_err(|_| unavailable())?,
            repository: repository.into(),
            repository_identity: identity,
            base_commit: base,
            reclaimed_root: root,
        }))
    }

    /// Return `author` when it still holds its own live custody (or never had
    /// sandbox custody, preserving today's observation path). Otherwise
    /// return the author for a durably purged root (repository-only review),
    /// or the single live rotation tip that owns the author's custody
    /// root at the same sandbox root, proven by an unbroken chain of
    /// `transferred` custody events from the author, inside the same Epic.
    /// Anything else is `manager_review_source_unavailable`.
    pub fn manager_review_source_holder(
        &self,
        config: &HarnessManagerConfigV1,
        author: &Session,
    ) -> Result<Session> {
        if self.manager_review_reclaimed_source(author)?.is_some() {
            return Ok(author.clone());
        }
        let custody_id: Option<String> = self
            .conn
            .query_row(
                "SELECT sandbox_custody_id FROM sessions WHERE id=?1",
                [author.id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let author_live = !matches!(
            author.status,
            SessionStatus::Archived | SessionStatus::Deleted
        );
        if author_live && (custody_id.is_none() || self.live_custody_for_session(author.id).is_ok())
        {
            return Ok(author.clone());
        }
        let custody_id = custody_id.ok_or_else(unavailable)?;
        let mut claimants = self.conn.prepare(
            "SELECT id FROM sessions
              WHERE sandbox_custody_id=?1 AND id<>?2
                AND status NOT IN ('Archived','Deleted')
              ORDER BY id LIMIT 2",
        )?;
        let claimants: Vec<String> = claimants
            .query_map(params![custody_id, author.id.to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        // Exactly one live claimant. Two unarchived sessions sharing one
        // sandbox is ambiguous custody, never a choice for the daemon to make.
        let [tip] = claimants.as_slice() else {
            return Err(unavailable());
        };
        let tip = Uuid::parse_str(tip).map_err(|_| unavailable())?;
        let tip = self.get_session(tip)?.ok_or_else(unavailable)?;
        if !rsi_common::is_leaf_kind(tip.session_kind)
            || tip.project_id != author.project_id
            || author.sandbox_root.is_none()
            || tip.sandbox_root != author.sandbox_root
            // #1493: the author may sit under any Epic of the manager scope;
            // the tip must stay under that same Epic.
            || self.manager_v2_descendant_epic(config, tip.id)?
                != self.manager_v2_descendant_epic(config, author.id)?
        {
            return Err(unavailable());
        }
        let custody = self
            .live_custody_for_session(tip.id)
            .map_err(|_| unavailable())?;
        if custody.custody_id.to_string() != custody_id
            || author.sandbox_root.as_deref() != Some(Path::new(&custody.sandbox_root))
        {
            return Err(unavailable());
        }
        if custody_transfers_reach(&self.conn, &custody_id, author.id, tip.id)? {
            Ok(tip)
        } else {
            Err(unavailable())
        }
    }
}

/// The transfers of one custody, newest first: one indexed read per walk.
/// `idx_sandbox_custody_events_order` (custody_id, sequence) serves both the
/// filter and the order, so no sort step runs.
const CUSTODY_TRANSFERS_SQL: &str = "SELECT from_owner_session_id, to_owner_session_id
       FROM sandbox_custody_events
      WHERE custody_id=?1 AND event_kind='transferred'
      ORDER BY sequence DESC";

/// Whether `tip` is reached from `author` by following, from each owner, its
/// newest `transferred` event of `custody_id`.
///
/// #6451: the chain has no hop bound. A seat or worker that rotated more than
/// 64 times keeps one custody root, and a 64-hop bound here made review of
/// its early work unavailable. A broken chain and a revisit (custody moves
/// forward, so a revisit is corrupt data) are both `false`, which the caller
/// refuses `manager_review_source_unavailable`.
///
/// #6520: the chain is read once, newest first, into an owner -> next map (the
/// first row seen per owner is its newest transfer), then walked in memory.
/// One per-hop `ORDER BY` query was O(n^2) under the Store lock because only
/// (custody_id, sequence) is indexed.
fn custody_transfers_reach(
    conn: &rusqlite::Connection,
    custody_id: &str,
    author: Uuid,
    tip: Uuid,
) -> Result<bool> {
    let mut statement = conn.prepare_cached(CUSTODY_TRANSFERS_SQL)?;
    let mut newest: std::collections::HashMap<String, Option<Uuid>> =
        std::collections::HashMap::new();
    let mut rows = statement.query(params![custody_id])?;
    while let Some(row) = rows.next()? {
        let Some(from) = row.get::<_, Option<String>>(0)? else {
            continue;
        };
        let to = row
            .get::<_, Option<String>>(1)?
            .and_then(|id| Uuid::parse_str(&id).ok());
        newest.entry(from).or_insert(to);
    }
    let mut current = author;
    let mut visited = std::collections::HashSet::from([current]);
    loop {
        let Some(Some(next)) = newest.get(&current.to_string()).copied() else {
            return Ok(false);
        };
        if next == tip {
            return Ok(true);
        }
        if !visited.insert(next) {
            return Ok(false);
        }
        current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #6451: a 70-transfer custody chain (past the former 64-hop bound)
    /// reaches its tip; a break and a corrupt revisit do not.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_70_transfer_custody_chain_reaches_its_tip_6451() {
        let store = Store::open_in_memory().unwrap();
        let stamp = "2026-11-08T00:00:00.000000000Z";
        let owners: Vec<Uuid> = (0..71)
            .map(|_| {
                let session = crate::test_support::test_session(
                    Uuid::new_v4(),
                    std::path::PathBuf::from("/var/empty/rsi-6451"),
                );
                store.insert_session(&session).unwrap();
                session.id
            })
            .collect();
        let custody = Uuid::new_v4().to_string();
        store
            .conn
            .execute(
                "INSERT INTO sandbox_custody_roots
                 (custody_id,canonical_repo_dir,sandbox_root,sandbox_branch,repository_identity,
                  source_commit,state,owner_session_id,generation,event_sequence,validation_state,
                  validated_generation,validated_at,created_at,updated_at)
                 VALUES(?1,'/workspace/r','/workspace/r/.sandbox','rsi/r','/workspace/r',?2,'live',
                        ?3,71,71,'verified',71,?4,?4,?4)",
                params![custody, "a".repeat(40), owners[70].to_string(), stamp],
            )
            .unwrap();
        let event = |sequence: i64, from: Option<Uuid>, to: Uuid| {
            let kind = if from.is_some() {
                "transferred"
            } else {
                "allocated"
            };
            let cause = if from.is_some() {
                "rotation"
            } else {
                "fresh_launch"
            };
            store
                .conn
                .execute(
                    "INSERT INTO sandbox_custody_events
                     (event_id,custody_id,sequence,event_kind,cause,from_generation,to_generation,
                      from_owner_session_id,to_owner_session_id,next_state,occurred_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'live',?10)",
                    params![
                        Uuid::new_v4().to_string(),
                        custody,
                        sequence,
                        kind,
                        cause,
                        from.map(|_| sequence - 1),
                        sequence,
                        from.map(|id| id.to_string()),
                        to.to_string(),
                        stamp
                    ],
                )
                .unwrap();
        };
        event(1, None, owners[0]);
        for hop in 1..71 {
            event(
                i64::try_from(hop + 1).unwrap(),
                Some(owners[hop - 1]),
                owners[hop],
            );
        }
        assert!(custody_transfers_reach(&store.conn, &custody, owners[0], owners[70]).unwrap());
        assert!(
            !custody_transfers_reach(&store.conn, &custody, owners[0], Uuid::new_v4()).unwrap()
        );

        // Corrupt data: the tip's newest transfer leads back into the chain.
        event(72, Some(owners[70]), owners[3]);
        assert!(
            !custody_transfers_reach(&store.conn, &custody, owners[0], Uuid::new_v4()).unwrap()
        );

        // The newest transfer of an owner wins: owner 0 hands off again, so the
        // old chain to owner 70 is no longer followed from it (#6520).
        let diverted = crate::test_support::test_session(
            Uuid::new_v4(),
            std::path::PathBuf::from("/var/empty/rsi-6520"),
        );
        store.insert_session(&diverted).unwrap();
        event(73, Some(owners[0]), diverted.id);
        assert!(custody_transfers_reach(&store.conn, &custody, owners[0], diverted.id).unwrap());
        assert!(!custody_transfers_reach(&store.conn, &custody, owners[0], owners[70]).unwrap());
    }

    /// #6520: the walk reads the custody's transfers in one query that the
    /// (custody_id, sequence) index serves in order, with no sort step.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_custody_transfer_read_is_one_ordered_index_scan_6520() {
        let store = Store::open_in_memory().unwrap();
        let mut statement = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {CUSTODY_TRANSFERS_SQL}"))
            .unwrap();
        let lines: Vec<String> = statement
            .query_map(params![Uuid::nil().to_string()], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let joined = lines.join("\n");
        assert!(
            joined.contains("USING INDEX idx_sandbox_custody_events_order")
                && joined.contains("custody_id=?"),
            "must seek by custody:\n{joined}"
        );
        assert!(!joined.contains("TEMP B-TREE"), "no sort step:\n{joined}");
    }
}
