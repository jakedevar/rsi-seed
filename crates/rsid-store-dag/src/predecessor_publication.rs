//! #8741: the branch a `continued_from` predecessor published, found for a successor. Reads the daemon's recorded publications; no schema of its own.

use crate::Store;
use crate::error::Result;
use chrono::{SecondsFormat, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

const LINEAGE_HOPS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredecessorPublication {
    pub session_id: Uuid,
    pub custody_id: Uuid,
    pub branch: String,
    pub tip: String,
}

#[rsid_store_ext::store_ext(PredecessorPublicationStore)]
impl Store {
    /// #8741: the nearest `continued_from` ancestor of `caller` with a confirmed publish of this repository, the custody whose branch it pushed and that branch's newest recorded tip.
    pub fn predecessor_published_branch(
        &self,
        caller: Uuid,
        canonical_repo_dir: &str,
    ) -> Result<Option<PredecessorPublication>> {
        let mut current = caller;
        for _ in 0..LINEAGE_HOPS {
            let parent: Option<String> = self
                .conn
                .query_row(
                    "SELECT continued_from FROM sessions WHERE id=?1",
                    [current.to_string()],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let Some(parent) = parent.and_then(|id| Uuid::parse_str(&id).ok()) else {
                return Ok(None);
            };
            let published = self
                .conn
                .query_row(
                    "SELECT r.custody_id, r.sandbox_branch,
                        (SELECT n.commit_id FROM sandbox_published_tips n
                         WHERE n.custody_id=r.custody_id ORDER BY n.sequence DESC LIMIT 1)
                     FROM sandbox_published_tips t
                     JOIN sandbox_custody_roots r ON r.custody_id=t.custody_id
                     WHERE t.owner_session_id=?1 AND r.canonical_repo_dir=?2
                     ORDER BY t.recorded_at DESC, t.sequence DESC LIMIT 1",
                    params![parent.to_string(), canonical_repo_dir],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((custody_id, branch, tip)) = published
                && let Ok(custody_id) = Uuid::parse_str(&custody_id)
            {
                return Ok(Some(PredecessorPublication {
                    session_id: parent,
                    custody_id,
                    branch,
                    tip,
                }));
            }
            current = parent;
        }
        Ok(None)
    }

    /// #8741: `owner`'s confirmed push of `commit` over `expected_tip` to the branch of `custody_id`; recorded only while `expected_tip` is still that custody's newest tip.
    pub fn record_predecessor_branch_tip(
        &self,
        custody_id: Uuid,
        owner: Uuid,
        expected_tip: &str,
        commit: &str,
        source_commit: &str,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO sandbox_published_tips
                (custody_id,sequence,owner_session_id,commit_id,source_commit,recorded_at)
             SELECT r.custody_id, COALESCE((SELECT MAX(t.sequence) FROM sandbox_published_tips t
                    WHERE t.custody_id=r.custody_id),0)+1, ?2,?4,?5,?6
             FROM sandbox_custody_roots r
             WHERE r.custody_id=?1
               AND (SELECT n.commit_id FROM sandbox_published_tips n
                    WHERE n.custody_id=r.custody_id ORDER BY n.sequence DESC LIMIT 1)=?3",
            params![
                custody_id.to_string(),
                owner.to_string(),
                expected_tip,
                commit,
                source_commit,
                Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
            ],
        )? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::{SandboxCleanupState, SandboxKind, SessionStatus};
    use rsid_store::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
    use rsid_store::test_support::test_session;

    const REPO: &str = "/tmp/predecessor-publication-repo";

    fn insert_worker(store: &mut Store, continued_from: Option<Uuid>, repo: &str) -> (Uuid, Uuid) {
        let id = Uuid::new_v4();
        let custody_id = Uuid::new_v4();
        let mut session = test_session(id, repo.into());
        session.status = SessionStatus::Running;
        session.continued_from = continued_from;
        let root = std::path::PathBuf::from(format!("/tmp/{id}"));
        session.sandbox_kind = Some(SandboxKind::GitWorktree);
        session.sandbox_root = Some(root.clone());
        session.sandbox_branch = Some(format!("acme/{id}"));
        session.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
        store
            .insert_session_with_custody(
                &session,
                SessionCustodyBinding::New(NewCustodyRoot {
                    custody_id,
                    canonical_repo_dir: repo.to_string(),
                    sandbox_root: root.to_string_lossy().to_string(),
                    sandbox_branch: format!("acme/{id}"),
                    repository_identity: format!("/tmp/git-common-{id}"),
                    source_commit: "a".repeat(40),
                    cause: CustodyCause::FreshLaunch,
                }),
            )
            .unwrap();
        (id, custody_id)
    }

    fn publish(store: &Store, custody: Uuid, owner: Uuid, tip: char) -> String {
        let tip = tip.to_string().repeat(40);
        assert!(
            store
                .record_published_source_tip(custody, owner, &tip, &"a".repeat(40))
                .unwrap()
        );
        tip
    }

    #[test]
    fn a_successor_finds_the_branch_and_newest_tip_its_predecessor_published_8741() {
        let mut store = Store::open_in_memory().unwrap();
        let (first, first_custody) = insert_worker(&mut store, None, REPO);
        publish(&store, first_custody, first, 'b');
        let newest = publish(&store, first_custody, first, 'c');
        let (second, _) = insert_worker(&mut store, Some(first), REPO);

        let found = store
            .predecessor_published_branch(second, REPO)
            .unwrap()
            .expect("the predecessor published");

        assert_eq!(found.session_id, first);
        assert_eq!(found.custody_id, first_custody);
        assert_eq!(found.branch, format!("acme/{first}"));
        assert_eq!(found.tip, newest);
    }

    #[test]
    fn the_nearest_published_ancestor_wins_across_an_unpublished_hop_8741() {
        let mut store = Store::open_in_memory().unwrap();
        let (root, root_custody) = insert_worker(&mut store, None, REPO);
        publish(&store, root_custody, root, 'b');
        let (middle, _) = insert_worker(&mut store, Some(root), REPO);
        let (leaf, _) = insert_worker(&mut store, Some(middle), REPO);

        let found = store.predecessor_published_branch(leaf, REPO).unwrap();

        assert_eq!(found.map(|found| found.session_id), Some(root));
    }

    #[test]
    fn no_publication_is_found_without_a_predecessor_or_for_another_repository_8741() {
        let mut store = Store::open_in_memory().unwrap();
        let (first, first_custody) = insert_worker(&mut store, None, REPO);
        publish(&store, first_custody, first, 'b');
        let (successor, _) = insert_worker(&mut store, Some(first), REPO);
        let (lone, lone_custody) = insert_worker(&mut store, None, REPO);
        publish(&store, lone_custody, lone, 'd');

        assert!(
            store
                .predecessor_published_branch(lone, REPO)
                .unwrap()
                .is_none(),
            "a session's own publication is not a predecessor's"
        );
        assert!(
            store
                .predecessor_published_branch(successor, "/tmp/some-other-repo")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_successor_push_recorded_on_the_predecessor_custody_carries_the_next_hop_8741() {
        let mut store = Store::open_in_memory().unwrap();
        let (first, first_custody) = insert_worker(&mut store, None, REPO);
        let first_tip = publish(&store, first_custody, first, 'b');
        let (second, _) = insert_worker(&mut store, Some(first), REPO);
        let second_tip = "c".repeat(40);
        assert!(
            store
                .record_predecessor_branch_tip(
                    first_custody,
                    second,
                    &first_tip,
                    &second_tip,
                    &"a".repeat(40)
                )
                .unwrap()
        );
        let (third, _) = insert_worker(&mut store, Some(second), REPO);

        let found = store
            .predecessor_published_branch(third, REPO)
            .unwrap()
            .expect("the second hop published");

        assert_eq!(
            (found.session_id, found.custody_id),
            (second, first_custody)
        );
        assert_eq!(found.branch, format!("acme/{first}"));
        assert_eq!(found.tip, second_tip);
        assert!(
            store
                .session_published_source_tip(second, &second_tip)
                .unwrap()
        );
    }

    #[test]
    fn a_successor_push_over_a_stale_tip_is_not_recorded_8741() {
        let mut store = Store::open_in_memory().unwrap();
        let (first, first_custody) = insert_worker(&mut store, None, REPO);
        publish(&store, first_custody, first, 'b');
        let newest = publish(&store, first_custody, first, 'c');
        let (second, _) = insert_worker(&mut store, Some(first), REPO);

        let recorded = store
            .record_predecessor_branch_tip(
                first_custody,
                second,
                &"b".repeat(40),
                &"d".repeat(40),
                &"a".repeat(40),
            )
            .unwrap();

        assert!(!recorded);
        let found = store
            .predecessor_published_branch(second, REPO)
            .unwrap()
            .expect("the predecessor published");
        assert_eq!(found.tip, newest);
    }
}
