//! Review contributor provenance from daemon rows. This module never inspects Git.

use super::*;
use rsi_common::review_model_family::{joined_ids, require_model_independence};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_CONTRIBUTORS: usize = 256;
const MAX_SPAWN_DEPTH: usize = 8;

/// #984: a spawned descendant with its custody fork commit and sandbox branch.
pub(crate) type ReviewCandidate = (Uuid, Option<String>, Option<String>);

#[derive(Clone, Debug, Default)]
pub(super) struct ContributorSet {
    pub sessions: BTreeSet<Uuid>,
    pub families: BTreeSet<String>,
    lineage_families: BTreeSet<String>,
    /// #984: which sessions barred each family, for the refusal detail.
    pub barring: BTreeMap<String, BTreeSet<Uuid>>,
    /// #6284: the model identity of every contributor (`unknown` when a
    /// session's model cannot be named), for the `independence: model` rule.
    pub models: BTreeMap<String, BTreeSet<Uuid>>,
}

fn note_identity(set: &mut ContributorSet, id: Uuid, launch: ReviewLaunchIdentity, lineage: bool) {
    let family = launch.family.name().to_owned();
    let families = match lineage {
        true => &mut set.lineage_families,
        false => &mut set.families,
    };
    families.insert(family.clone());
    set.barring.entry(family).or_default().insert(id);
    let model = launch.model.unwrap_or_else(|| "unknown".to_owned());
    set.models.entry(model).or_default().insert(id);
}

fn unbounded() -> crate::error::DaemonError {
    refused("manager_review_contributors_unbounded")
}

impl Store {
    /// Add the recorded custody cohort of one session. A shared custody root
    /// is deliberately conservative: all its members could have touched the
    /// sealed bytes, even if an old rotation edge is no longer readable.
    ///
    /// #6451: a cohort has no size limit. A rotating seat keeps one custody
    /// root across every rotation, so a 64-member wall here refused review of
    /// any work its long lineage authored. The read is one indexed query.
    pub fn review_lineage(&self, id: Uuid) -> Result<BTreeSet<Uuid>> {
        let custody: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT sandbox_custody_id FROM sessions WHERE id=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(custody) = custody else {
            return Err(unbounded());
        };
        let Some(custody) = custody else {
            return Ok(BTreeSet::from([id]));
        };
        let mut statement = self
            .conn
            .prepare_cached("SELECT id FROM sessions WHERE sandbox_custody_id=?1")?;
        let rows = statement
            .query_map([custody], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let members = rows
            .into_iter()
            .map(|value| Uuid::parse_str(&value).map_err(|_| unbounded()))
            .collect::<Result<BTreeSet<_>>>()?;
        if !members.contains(&id) {
            return Err(unbounded());
        }
        Ok(members)
    }

    /// #984: contributors are the sessions that authored the reviewed range.
    /// A session recorded as a reviewer on any assignment in this project never
    /// contributes, and `unrelated` names descendants the daemon proved at
    /// request time to be path-disjoint from the sealed range. Spawn rows have
    /// no cross-table order witness, so every recorded spawn edge is walked.
    ///
    /// `exempt` is the previous round's reviewer session of a delta review:
    /// that one session contributes nothing (its own family may be reused by a
    /// finding-focused re-review). Any other session of the same family, such
    /// as a fix author, still bars it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn review_contributors(
        &self,
        project: Uuid,
        author: Uuid,
        remote: Option<&IssueReviewRemoteAuthorV1>,
        unrelated: &BTreeSet<Uuid>,
        stored_ids: &[Uuid],
        stored_families: &[String],
        exempt: Option<Uuid>,
    ) -> Result<ContributorSet> {
        let mut set = ContributorSet::default();
        let lineage = match remote {
            // #9268: a remote author has no local lineage; its attested identity bars the reviewer instead.
            Some(remote) => {
                let identity = ReviewLaunchIdentity::of(remote.provider, Some(&remote.model));
                note_identity(&mut set, author, identity, true);
                BTreeSet::new()
            }
            None => self.review_lineage(author)?,
        };
        for member in lineage.iter().filter(|member| Some(**member) != exempt) {
            self.note_contributor(&mut set, *member, true)?;
        }
        let mut queue = VecDeque::new();
        for member in &lineage {
            queue.push_back((*member, 0));
        }

        // #6451: the budget counts sessions outside the author's own custody
        // cohort. That cohort is one seat however often it rotated, and it
        // always contributes in full.
        let mut visited: BTreeSet<Uuid> = BTreeSet::new();
        let mut visited_outside = 0_usize;
        let mut contributors_outside = 0_usize;
        while let Some((id, depth)) = queue.pop_front() {
            if !visited.insert(id) {
                continue;
            }
            if !lineage.contains(&id) {
                visited_outside += 1;
                if visited_outside > MAX_CONTRIBUTORS {
                    return Err(unbounded());
                }
            }
            // #984: a reviewer never contributes. A proven-unrelated descendant
            // contributes nothing either. Both are still traversed so their own
            // children are judged individually. The author lineage always counts.
            let barred = Some(id) == exempt
                || (!lineage.contains(&id)
                    && (unrelated.contains(&id) || self.is_project_reviewer(project, id)?));
            if !barred {
                if set.sessions.insert(id) && !lineage.contains(&id) {
                    contributors_outside += 1;
                    if contributors_outside > MAX_CONTRIBUTORS {
                        return Err(unbounded());
                    }
                }
                self.note_contributor(&mut set, id, false)?;
            }
            let children = self.spawned_children(id)?;
            if depth == MAX_SPAWN_DEPTH && !children.is_empty() {
                return Err(unbounded());
            }
            for child in children {
                for member in self.review_lineage(child)? {
                    queue.push_back((member, depth + 1));
                }
            }
        }
        for id in stored_ids.iter().filter(|id| Some(**id) != exempt) {
            if set.sessions.insert(*id) && !lineage.contains(id) {
                contributors_outside += 1;
                if contributors_outside > MAX_CONTRIBUTORS {
                    return Err(unbounded());
                }
            }
            self.note_contributor(&mut set, *id, false)?;
        }
        let named = |family: &String| ReviewModelFamily::NAMED.contains(&family.as_str());
        if !stored_families.iter().all(|f| f == "unknown" || named(f)) {
            return Err(unbounded());
        }
        for family in stored_families {
            set.barring.entry(family.clone()).or_default();
        }
        set.families.extend(stored_families.iter().cloned());
        if set.families.contains("unknown") || set.lineage_families.contains("unknown") {
            return Err(refused("manager_review_family_conflict"));
        }
        Ok(set)
    }

    /// Record contributor `id`'s family (an author `lineage` member's apart)
    /// and (#6284) model identity, `unknown` when it cannot be named.
    fn note_contributor(&self, set: &mut ContributorSet, id: Uuid, lineage: bool) -> Result<()> {
        let launch = self.recorded_reviewer(id).map_err(|_| unbounded())?;
        note_identity(set, id, launch, lineage);
        Ok(())
    }

    /// #984: the spawned descendants of the author's lineage, each with the
    /// custody fork commit and branch a caller can diff to prove its own
    /// changes are path-disjoint from the reviewed range. The author lineage
    /// is never a candidate.
    pub fn review_contributor_candidates(
        &self,
        _project: Uuid,
        _epic: Uuid,
        author: Uuid,
    ) -> Result<Vec<ReviewCandidate>> {
        let lineage = self.review_lineage(author)?;
        let mut queue = VecDeque::new();
        for member in &lineage {
            for child in self.spawned_children(*member)? {
                for member in self.review_lineage(child)? {
                    queue.push_back((member, 1));
                }
            }
        }
        let mut visited: BTreeSet<Uuid> = BTreeSet::new();
        let mut candidates = Vec::new();
        while let Some((id, depth)) = queue.pop_front() {
            if !visited.insert(id) {
                continue;
            }
            if visited.len() > MAX_CONTRIBUTORS {
                return Err(unbounded());
            }
            if !lineage.contains(&id) {
                let custody: Option<(Option<String>, Option<String>)> = self
                    .conn
                    .query_row(
                        "SELECT r.source_commit,r.sandbox_branch FROM sessions s
                           LEFT JOIN sandbox_custody_roots r
                             ON r.custody_id=s.sandbox_custody_id
                          WHERE s.id=?1",
                        [id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let (fork, branch) = custody.unwrap_or((None, None));
                candidates.push((id, fork, branch));
            }
            let children = self.spawned_children(id)?;
            if depth == MAX_SPAWN_DEPTH && !children.is_empty() {
                return Err(unbounded());
            }
            for child in children {
                for member in self.review_lineage(child)? {
                    queue.push_back((member, depth + 1));
                }
            }
        }
        Ok(candidates)
    }

    /// #984: a session recorded as the reviewer of any review in this project
    /// never contributes, whatever became of that assignment.
    fn is_project_reviewer(&self, project: Uuid, id: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_assignments
              WHERE project_id=?1 AND reviewer_session_id=?2)",
            params![project.to_string(), id.to_string()],
            |row| row.get::<_, bool>(0),
        )?)
    }

    /// Bounded spawn edges from one owner; more than the contributor budget is
    /// not traversable, so it refuses rather than silently truncating.
    /// #8732: a failed spawn whose child session was never created is skipped.
    // #8804: a purged session keeps its projection row, so it is not "never created".
    // #9072: pre-admission failed spawns never ran a model or held custody, so skip them too.
    fn spawned_children(&self, id: Uuid) -> Result<Vec<Uuid>> {
        let mut spawn = self.conn.prepare(
            "SELECT child_session_id FROM agent_spawn_requests WHERE owner_session_id=?1 AND NOT (state='failed' AND (
                (NOT EXISTS (SELECT 1 FROM sessions WHERE id=child_session_id) AND NOT EXISTS (SELECT 1 FROM session_execution_projections WHERE session_id=child_session_id))
                OR (launched_at IS NULL AND EXISTS (SELECT 1 FROM sessions s WHERE s.id=child_session_id AND s.stop_reason LIKE 'spawn_failed:%' AND s.model_invocation_id IS NULL AND s.sandbox_custody_id IS NULL AND s.sandbox_root IS NULL)
                    AND NOT EXISTS (SELECT 1 FROM model_invocations WHERE session_id=child_session_id) AND NOT EXISTS (SELECT 1 FROM sandbox_custody_roots WHERE owner_session_id=child_session_id)
                    ))) LIMIT ?2",
        )?;
        let rows = spawn
            .query_map(
                params![id.to_string(), (MAX_CONTRIBUTORS + 1) as i64],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.len() > MAX_CONTRIBUTORS {
            return Err(unbounded());
        }
        rows.into_iter()
            .map(|value| Uuid::parse_str(&value).map_err(|_| unbounded()))
            .collect()
    }

    pub(super) fn review_contributors_for_assignment(
        &self,
        assignment: &ReviewAssignment,
        exempt: Option<Uuid>,
    ) -> Result<ContributorSet> {
        let mut root = assignment.clone();
        let mut stored_ids = root.request.contributor_session_ids.clone();
        let mut stored_families = root.request.contributor_families.clone();
        let mut stored_unrelated: BTreeSet<Uuid> =
            root.request.unrelated_session_ids.iter().copied().collect();
        for _ in 0..=MAX_INFRA_RELAUNCHES {
            let Some(id) = root.request.infra_retry_of else {
                break;
            };
            let prior = self
                .manager_review_assignment(id)
                .map_err(|_| unbounded())?;
            if prior.project_id != root.project_id
                || prior.epic_id != root.epic_id
                || prior.work_key != root.work_key
                || prior.spec_revision != root.spec_revision
                || prior.author_session_id != root.author_session_id
                || prior.source_sha != root.source_sha
                || prior.assignment_id == root.assignment_id
            {
                return Err(unbounded());
            }
            let before: i64 = self
                .conn
                .query_row(
                    "SELECT rowid FROM manager_review_assignments WHERE assignment_id=?1",
                    [prior.assignment_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(unbounded)?;
            let after: i64 = self
                .conn
                .query_row(
                    "SELECT rowid FROM manager_review_assignments WHERE assignment_id=?1",
                    [root.assignment_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(unbounded)?;
            if before >= after {
                return Err(unbounded());
            }
            stored_ids.extend(prior.request.contributor_session_ids.iter().copied());
            stored_families.extend(prior.request.contributor_families.iter().cloned());
            stored_unrelated.extend(prior.request.unrelated_session_ids.iter().copied());
            root = prior;
        }
        if root.request.infra_retry_of.is_some() {
            return Err(unbounded());
        }
        let root_remote = assignment.request.remote_author.clone();
        self.review_contributors(
            assignment.project_id,
            assignment.author_session_id,
            root_remote.as_ref(),
            &stored_unrelated,
            &stored_ids,
            &stored_families,
            exempt,
        )
    }

    pub(super) fn admissible_review_contributors_for_assignment(
        &self,
        assignment: &ReviewAssignment,
    ) -> Result<ContributorSet> {
        let mut exempt = None;
        if assignment.request.delta_of.is_some() {
            let config = self
                .get_harness_manager(assignment.project_id)?
                .ok_or_else(unbounded)?;
            let (_, work) = self.manager_v2_work(&config, &assignment.work_key)?;
            exempt = self.review_delta_reviewer(
                assignment.project_id,
                &work,
                &assignment.source_sha,
                assignment.request.delta_of,
                &assignment.request.finding_keys,
            )?;
        }
        self.review_contributors_for_assignment(assignment, exempt)
    }

    /// A decision is usable only when its current version was written by the
    /// manager lineage. A lead's identically named decision is ignored.
    pub(super) fn review_family_override(
        &self,
        config: &HarnessManagerConfigV1,
        work_key: &str,
        revision: i64,
        requested: Option<&str>,
    ) -> Result<Option<String>> {
        let mut best: Option<(i64, String)> = None;
        for family in ReviewModelFamily::NAMED {
            let key = format!("review-family-override:{revision}:{family}");
            if requested.is_some_and(|value| value != key) {
                continue;
            }
            let row: Option<(i64, String, Option<String>, i64)> = self
                .conn
                .query_row(
                    "SELECT r.row_version,r.payload_json,e.actor_session_id,e.sequence
                 FROM harness_manager_v2_records r
                 JOIN harness_manager_v2_events e ON e.project_id=r.project_id
                   AND e.manager_session_id=r.manager_session_id AND e.scope_version=r.scope_version
                   AND e.kind=r.kind AND e.record_key=r.record_key AND e.row_version=r.row_version
                 WHERE r.project_id=?1 AND r.manager_session_id=?2 AND r.scope_version=?3
                   AND r.kind='decision' AND r.record_key=?4 AND r.archived=0
                 ORDER BY e.sequence DESC LIMIT 1",
                    params![
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version,
                        key
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((_, payload, Some(actor), sequence)) = row else {
                continue;
            };
            let decision: super::super::manager_ledger::DecisionRecord =
                serde_json::from_str(&payload)?;
            if decision.work_key.as_deref() != Some(work_key) {
                continue;
            }
            let Ok(actor) = Uuid::parse_str(&actor) else {
                continue;
            };
            if self.manager_lineage_tip(actor).ok() != config.current_session_id {
                continue;
            }
            if best.as_ref().is_none_or(|(old, _)| sequence > *old) {
                best = Some((sequence, key));
            }
        }
        Ok(best.map(|(_, key)| key))
    }

    pub(super) fn require_review_contributor_family(
        &self,
        project: Uuid,
        work_key: &str,
        revision: i64,
        set: &ContributorSet,
        override_key: Option<&str>,
        reviewer: ReviewModelFamily,
    ) -> Result<()> {
        if reviewer == ReviewModelFamily::Unknown {
            return Err(refused("manager_review_reviewer_family_unknown"));
        }
        let config = self.get_harness_manager(project)?.ok_or_else(unbounded)?;
        let verified = override_key
            .map(|key| self.review_family_override(&config, work_key, revision, Some(key)))
            .transpose()?
            .flatten();
        let override_family = verified.as_deref().and_then(|key| key.rsplit(':').next());
        let mut barred = set.families.clone();
        if let Some(family) = override_family {
            barred.remove(family);
        }
        barred.extend(set.lineage_families.iter().cloned());
        let policy = self
            .get_harness_manager_policy(project)?
            .ok_or_else(unbounded)?;
        if !policy.policy.allowed_launches.is_empty()
            && policy.policy.allowed_launches.iter().all(|choice| {
                let family = review_model_family(choice.provider, Some(&choice.model));
                family == ReviewModelFamily::Unknown || barred.contains(family.name())
            })
        {
            let detail = set
                .barring
                .iter()
                .map(|(family, ids)| format!("{family}:{}", joined_ids(Some(ids))))
                .collect::<Vec<_>>()
                .join(";");
            return Err(refused(&format!(
                "manager_review_family_exhausted: barred={detail}"
            )));
        }
        if barred.contains(reviewer.name()) {
            let family = reviewer.name();
            let detail = joined_ids(set.barring.get(family));
            return Err(refused(&format!(
                "manager_review_family_conflict: family={family} barred_by={detail}"
            )));
        }
        Ok(())
    }

    /// #6284: the reviewer independence rule of one review, as its topology
    /// definition declares it. `vendor_family` (the default, and every manager
    /// review) is [`Self::require_review_contributor_family`]; `model`, which
    /// a topology admits only on a shipped starter or an owner opt-in
    /// (`agent::check_definition`, #6226), is `require_model_independence`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn require_review_contributor_independence(
        &self,
        project: Uuid,
        work_key: &str,
        revision: i64,
        set: &ContributorSet,
        override_key: Option<&str>,
        independence: ReviewIndependence,
        reviewer: &ReviewLaunchIdentity,
    ) -> Result<()> {
        if !independence.is_vendor_family() {
            return require_model_independence(&set.models, reviewer).map_err(|e| refused(&e));
        }
        let family = reviewer.family;
        self.require_review_contributor_family(
            project,
            work_key,
            revision,
            set,
            override_key,
            family,
        )
    }

    /// A reviewer against an assignment's contributors, under the rule the
    /// assignment recorded (an infra relaunch keeps it).
    pub(super) fn require_assignment_independence(
        &self,
        assignment: &ReviewAssignment,
        set: &ContributorSet,
        reviewer: &ReviewLaunchIdentity,
    ) -> Result<()> {
        self.require_review_contributor_independence(
            assignment.project_id,
            &assignment.work_key,
            assignment.spec_revision,
            set,
            assignment.request.family_override_key.as_deref(),
            assignment.request.independence,
            reviewer,
        )
    }

    pub(super) fn review_receipt_contributor_gate(
        &self,
        assignment: &ReviewAssignment,
        caller: Uuid,
    ) -> Result<()> {
        let set = self.admissible_review_contributors_for_assignment(assignment)?;
        let reviewer = self.recorded_reviewer(caller).map_err(|_| unbounded())?;
        self.require_assignment_independence(assignment, &set, &reviewer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_session;
    use rsi_common::types::{Project, SessionProvider};
    use std::path::PathBuf;

    struct Fixture {
        store: Store,
        project: Uuid,
        manager: Uuid,
        epic: Uuid,
        author: Uuid,
    }

    fn fixture() -> Fixture {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        store
            .insert_project(&Project {
                id: project,
                name: "Contributors".into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .unwrap();
        let mut manager = test_session(
            Uuid::new_v4(),
            PathBuf::from("/var/tmp/review-contributors"),
        );
        manager.project_id = Some(project);
        manager.model = Some("gpt-6-sol".into());
        store.insert_session(&manager).unwrap();
        let mut group = manager.clone();
        group.id = Uuid::new_v4();
        group.session_kind = SessionKind::Group;
        store.insert_session(&group).unwrap();
        let mut epic = manager.clone();
        epic.id = Uuid::new_v4();
        epic.session_kind = SessionKind::Epic;
        epic.parent_id = Some(group.id);
        store.insert_session(&epic).unwrap();
        let mut author = manager.clone();
        author.id = Uuid::new_v4();
        author.session_kind = SessionKind::Feature;
        author.parent_id = Some(epic.id);
        store.insert_session(&author).unwrap();
        store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    group_ids: vec![],
                    project_id: project,
                    session_id: manager.id,
                    epic_ids: Some(vec![epic.id]),
                    expected_row_version: 0,
                },
            )
            .unwrap();
        store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: project,
                expected_scope_version: 1,
                expected_policy_version: 0,
                idempotency_key: "contributors-policy".into(),
                policy: ManagerPolicyV2 {
                    allowed_launches: vec![],
                    ..Default::default()
                },
            })
            .unwrap();
        Fixture {
            store,
            project,
            manager: manager.id,
            epic: epic.id,
            author: author.id,
        }
    }

    fn session(f: &Fixture, model: &str) -> Uuid {
        let mut value = f.store.get_session(f.author).unwrap().unwrap();
        value.id = Uuid::new_v4();
        value.model = Some(model.into());
        value.continued_from = None;
        f.store.insert_session(&value).unwrap();
        value.id
    }

    fn spawn(f: &Fixture, owner: Uuid, child: Uuid, stamp: &str) {
        let id = Uuid::new_v4();
        let digest = fingerprint(&json!({"spawn":id})).unwrap();
        let ordinal: i64 = f
            .store
            .conn
            .query_row(
                "SELECT count(*)+1 FROM agent_spawn_requests WHERE epic_id=?1",
                [f.epic.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        f.store.conn.execute(
            "INSERT INTO agent_spawn_requests(spawn_request_id,owner_session_id,idempotency_digest,
             request_fingerprint,request_json,child_session_id,epic_id,kind,state,reserved_at,updated_at,epic_spawn_ordinal)
             VALUES(?1,?2,?3,?3,'{}',?4,?5,'Research','reserved',?6,?6,?7)",
            params![id.to_string(), owner.to_string(), digest, child.to_string(), f.epic.to_string(), stamp, ordinal],
        ).unwrap();
    }

    fn assignment(f: &Fixture, reviewer: Option<Uuid>, legacy: bool, created: &str) -> Uuid {
        assignment_with_stored(f, reviewer, legacy, created, &[])
    }

    fn assignment_with_stored(
        f: &Fixture,
        reviewer: Option<Uuid>,
        legacy: bool,
        created: &str,
        stored: &[Uuid],
    ) -> Uuid {
        let launch = ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: "claude-sonnet-5".into(),
            effort: None,
        };
        assignment_with_launch(f, reviewer, legacy, created, stored, launch)
    }

    fn assignment_with_launch(
        f: &Fixture,
        reviewer: Option<Uuid>,
        legacy: bool,
        created: &str,
        stored: &[Uuid],
        launch: ManagerLaunchChoiceV2,
    ) -> Uuid {
        assignment_with_rule(
            f,
            reviewer,
            legacy,
            created,
            stored,
            launch,
            ReviewIndependence::VendorFamily,
        )
    }

    /// `assignment_with_launch` recording a review `independence` rule (#6284).
    fn assignment_with_rule(
        f: &Fixture,
        reviewer: Option<Uuid>,
        legacy: bool,
        created: &str,
        stored: &[Uuid],
        launch: ManagerLaunchChoiceV2,
        independence: ReviewIndependence,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let ordinal: i64 = f
            .store
            .conn
            .query_row(
                "SELECT count(*)+1 FROM manager_review_assignments WHERE work_key='work'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let request = ReviewAllocationRequest {
            requester_session_id: f.manager,
            fence: ManagerFenceV2 {
                scope_version: 1,
                policy_version: 1,
            },
            query: "review".into(),
            launch,
            infra_retry_of: None,
            contributor_session_ids: stored.to_vec(),
            contributor_families: stored
                .iter()
                .map(|id| {
                    f.store
                        .recorded_reviewer(*id)
                        .unwrap()
                        .family
                        .name()
                        .to_string()
                })
                .collect(),
            unrelated_session_ids: Vec::new(),
            family_override_key: None,
            delta_of: None,
            finding_keys: vec![],
            topology_attempt_id: None,
            model_substitution: None,
            independence,
            issue_review: None,
            closing_round: false,
            remote_author: None,
            scope_base: None,
        };
        let mut value = serde_json::to_value(request).unwrap();
        if legacy {
            value
                .as_object_mut()
                .unwrap()
                .remove("contributor_session_ids");
            value
                .as_object_mut()
                .unwrap()
                .remove("contributor_families");
        }
        let state = if reviewer.is_some() {
            "failed"
        } else {
            "reserved"
        };
        f.store
            .conn
            .execute(
                "INSERT INTO manager_review_assignments(assignment_id,project_id,epic_id,
             manager_session_id,scope_version,work_key,spec_revision,author_session_id,
             source_sha,reviewer_session_id,state,row_version,request_json,request_fingerprint,
             failure_code,created_at,updated_at,terminal_at)
             VALUES(?1,?2,?3,?4,1,'work',1,?5,?6,?7,?8,1,?9,?10,?11,?12,?12,?13)",
                params![
                    id.to_string(),
                    f.project.to_string(),
                    f.epic.to_string(),
                    f.manager.to_string(),
                    f.author.to_string(),
                    format!("{ordinal:040x}"),
                    reviewer.map(|id| id.to_string()),
                    state,
                    value.to_string(),
                    fingerprint(&value).unwrap(),
                    reviewer.map(|_| "failed"),
                    created,
                    reviewer.map(|_| created)
                ],
            )
            .unwrap();
        id
    }

    fn prelaunch_assignment(
        f: &Fixture,
        reviewer: Uuid,
        assignment_state: &str,
        action_state: &str,
        receipt_state: Option<&str>,
    ) -> (Uuid, Uuid) {
        let id = assignment(f, None, false, "2000-01-01T00:00:00.000000000Z");
        let action = Uuid::new_v4();
        let outcome = json!({"operation_id":action,"target_session_id":reviewer,
            "state":receipt_state,"outcome":"manager_v2_lifecycle_unconfirmed"});
        let payload = json!({"request":{"operation":{"action":"create_session"}}});
        f.store
            .conn
            .execute(
                "INSERT INTO harness_manager_v2_operations(id,project_id,manager_session_id,
             scope_version,policy_version,idempotency_key,fingerprint,kind,payload_json,state,
             target_session_id,outcome_json,not_before,created_at,updated_at)
             VALUES(?1,?2,?3,1,1,?1,'test','lifecycle_action',?4,?5,?6,?7,
                    '2001-01-01T00:00:00.000000000Z',
                    '2001-01-01T00:00:00.000000000Z',
                    '2001-01-01T00:00:00.000000000Z')",
                params![
                    action.to_string(),
                    f.project.to_string(),
                    f.manager.to_string(),
                    payload.to_string(),
                    action_state,
                    reviewer.to_string(),
                    outcome.to_string()
                ],
            )
            .unwrap();
        f.store.conn.execute(
            "INSERT INTO harness_manager_v2_records(project_id,manager_session_id,scope_version,
             kind,record_key,row_version,payload_json,created_at,updated_at)
             VALUES(?1,?2,1,'lifecycle_context',?3,1,?4,?5,?5)",
            params![f.project.to_string(), f.manager.to_string(), action.to_string(),
                payload.to_string(), now()],
        ).unwrap();
        f.store
            .conn
            .execute(
                "UPDATE manager_review_assignments SET state='allocating',reviewer_session_id=?2,
                    action_operation_id=?3,row_version=row_version+1,
                    updated_at='2001-01-01T00:00:00.000000000Z'
              WHERE assignment_id=?1",
                params![id.to_string(), reviewer.to_string(), action.to_string()],
            )
            .unwrap();
        f.store
            .conn
            .execute(
                "UPDATE manager_review_assignments SET state=?2,
                    failure_code=CASE WHEN ?2='failed' THEN 'manager_v2_lifecycle_unconfirmed' END,
                    row_version=row_version+1,
                    updated_at='2002-01-01T00:00:00.000000000Z',
                    terminal_at='2002-01-01T00:00:00.000000000Z'
              WHERE assignment_id=?1",
                params![id.to_string(), assignment_state],
            )
            .unwrap();
        (id, action)
    }

    fn contributors(f: &Fixture) -> ContributorSet {
        f.store
            .review_contributors(f.project, f.author, None, &BTreeSet::new(), &[], &[], None)
            .unwrap()
    }

    fn check(f: &Fixture, set: &ContributorSet, family: ReviewModelFamily) -> Result<()> {
        f.store
            .require_review_contributor_family(f.project, "work", 1, set, None, family)
    }

    fn override_decision(f: &Fixture, actor: Uuid, family: &str) -> String {
        let key = format!("review-family-override:1:{family}");
        let payload = json!({"key":key,"epic_id":f.epic,"question":"Override family",
            "request_id":null,"work_key":"work","target_digest":"test",
            "target_row_version":null,"request_row_version":null,"status":"pending",
            "answer":null,"delivery":null});
        let stamp = now();
        f.store.conn.execute(
            "INSERT INTO harness_manager_v2_records(project_id,manager_session_id,scope_version,
             kind,record_key,epic_id,row_version,payload_json,created_at,updated_at)
             VALUES(?1,?2,1,'decision',?3,?4,1,?5,?6,?6)",
            params![f.project.to_string(), f.manager.to_string(), key,
                f.epic.to_string(), payload.to_string(), stamp],
        ).unwrap();
        f.store
            .conn
            .execute(
                "INSERT INTO harness_manager_v2_events(project_id,manager_session_id,scope_version,
             actor_session_id,kind,record_key,row_version,payload_json,created_at)
             VALUES(?1,?2,1,?3,'decision',?4,1,?5,?6)",
                params![
                    f.project.to_string(),
                    f.manager.to_string(),
                    actor.to_string(),
                    key,
                    payload.to_string(),
                    stamp
                ],
            )
            .unwrap();
        key
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn copied_then_cleared_child_file_keeps_the_child_family() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, &now());
        let set = contributors(&f);
        assert!(set.sessions.contains(&child));
        assert!(
            check(&f, &set, ReviewModelFamily::Anthropic)
                .unwrap_err()
                .to_string()
                .contains("family_conflict")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn review_candidates_are_the_spawned_descendants_outside_the_author_lineage() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        let grandchild = session(&f, "gpt-6-sol");
        spawn(&f, f.author, child, &now());
        spawn(&f, child, grandchild, &now());
        let ids: BTreeSet<Uuid> = f
            .store
            .review_contributor_candidates(f.project, f.epic, f.author)
            .unwrap()
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert_eq!(ids, BTreeSet::from([child, grandchild]));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_proven_unrelated_child_does_not_bar_its_family() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, &now());
        let unrelated = BTreeSet::from([child]);
        let set = f
            .store
            .review_contributors(f.project, f.author, None, &unrelated, &[], &[], None)
            .unwrap();
        assert!(!set.sessions.contains(&child));
        assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_ok());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_grandchild_under_an_unlisted_unrelated_child_still_bars() {
        let f = fixture();
        let child = session(&f, "z-ai/glm-5.3-flashx");
        spawn(&f, f.author, child, &now());
        let grandchild = session(&f, "claude-sonnet-5");
        spawn(&f, child, grandchild, &now());
        let unrelated = BTreeSet::from([child]);
        let set = f
            .store
            .review_contributors(f.project, f.author, None, &unrelated, &[], &[], None)
            .unwrap();
        assert!(!set.sessions.contains(&child));
        assert!(set.sessions.contains(&grandchild));
        assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_err());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn the_author_lineage_bars_even_when_listed_as_unrelated() {
        let f = fixture();
        let unrelated = BTreeSet::from([f.author]);
        let set = f
            .store
            .review_contributors(f.project, f.author, None, &unrelated, &[], &[], None)
            .unwrap();
        assert!(set.sessions.contains(&f.author));
        assert!(check(&f, &set, ReviewModelFamily::OpenAI).is_err());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_halted_orphan_reviewer_does_not_bar_its_family() {
        let f = fixture();
        let reviewer = session(&f, "claude-sonnet-5");
        assignment(&f, Some(reviewer), false, &now());
        let set = contributors(&f);
        assert!(!set.sessions.contains(&reviewer));
        assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_ok());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn the_family_conflict_refusal_names_the_barring_session() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, &now());
        let set = contributors(&f);
        let message = check(&f, &set, ReviewModelFamily::Anthropic)
            .unwrap_err()
            .to_string();
        assert!(message.contains("family=anthropic"));
        assert!(message.contains("barred_by="));
        assert!(message.contains(&child.to_string()));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_prior_reviewer_family_is_admissible_after_the_verdict() {
        // #984: independence means "did not author this source", not "no
        // session of that family ever reviewed anything in the Epic".
        let f = fixture();
        let reviewer = session(&f, "claude-sonnet-5");
        assignment(&f, Some(reviewer), true, &now());
        let set = contributors(&f);
        assert!(!set.sessions.contains(&reviewer));
        assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_ok());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn terminal_prelaunch_review_reservations_do_not_block_a_later_family() {
        for (assignment_state, action_state) in [("failed", "blocked"), ("cancelled", "revoked")] {
            let f = fixture();
            let missing = Uuid::new_v4();
            let (prior, _) = prelaunch_assignment(
                &f,
                missing,
                assignment_state,
                action_state,
                Some(action_state),
            );
            let set = contributors(&f);
            assert_eq!(set.sessions, BTreeSet::from([f.author]));
            assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_ok());
            assert!(check(&f, &set, ReviewModelFamily::OpenAI).is_err());
            assert_eq!(
                f.store
                    .manager_review_assignment(prior)
                    .unwrap()
                    .reviewer_session_id,
                Some(missing)
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_missing_reviewer_is_ignored_by_contributor_traversal() {
        for (action_state, receipt_state) in [
            ("running", Some("running")),
            ("failed", Some("failed")),
            ("uncertain", Some("uncertain")),
            ("blocked", None),
        ] {
            let f = fixture();
            let missing = Uuid::new_v4();
            prelaunch_assignment(&f, missing, "failed", action_state, receipt_state);
            let set = contributors(&f);
            assert_eq!(set.sessions, BTreeSet::from([f.author]));
            assert!(!set.sessions.contains(&missing));
        }
        let f = fixture();
        let missing = Uuid::new_v4();
        assignment(&f, Some(missing), false, &now());
        let set = contributors(&f);
        assert_eq!(set.sessions, BTreeSet::from([f.author]));
        assert!(!set.sessions.contains(&missing));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn an_effect_witness_on_a_prelaunch_review_does_not_bar_its_family() {
        let f = fixture();
        let missing = Uuid::new_v4();
        let (_, action) = prelaunch_assignment(&f, missing, "failed", "blocked", Some("blocked"));
        f.store.conn.execute(
            "INSERT INTO harness_manager_v2_records(project_id,manager_session_id,scope_version,
             kind,record_key,row_version,payload_json,created_at,updated_at)
             VALUES(?1,?2,1,'lifecycle_execution',?3,1,'{\"effect_started\":true}',?4,?4)",
            params![f.project.to_string(), f.manager.to_string(), action.to_string(), now()],
        ).unwrap();
        let set = contributors(&f);
        assert_eq!(set.sessions, BTreeSet::from([f.author]));
        assert!(!set.sessions.contains(&missing));
    }

    /// #3640: a review whose allocation launch ended in the catch-all reads back
    /// `Unsettled` with the launch's original error text (the action receipt's
    /// `outcome_detail`), not a bare class.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_failed_review_launch_reads_back_with_its_original_error_text() {
        let f = fixture();
        let missing = Uuid::new_v4();
        let (id, action) = prelaunch_assignment(&f, missing, "failed", "blocked", Some("blocked"));
        assert_eq!(
            f.store.topology_review_outcome(id).unwrap(),
            TopologyReviewOutcome::Unsettled("manager_v2_lifecycle_unconfirmed".into()),
            "no detail recorded: the bare class"
        );
        f.store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations
                    SET outcome_json=json_set(outcome_json,'$.outcome_detail',?2) WHERE id=?1",
                params![action.to_string(), "provider refused the launch"],
            )
            .unwrap();
        assert_eq!(
            f.store.topology_review_outcome(id).unwrap(),
            TopologyReviewOutcome::Unsettled(
                "manager_v2_lifecycle_unconfirmed: provider refused the launch".into()
            )
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_persisted_terminal_reviewer_does_not_keep_its_family() {
        let f = fixture();
        let reviewer = session(&f, "claude-sonnet-5");
        prelaunch_assignment(&f, reviewer, "failed", "blocked", Some("blocked"));
        let set = contributors(&f);
        assert!(!set.sessions.contains(&reviewer));
        assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_ok());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn reviewers_are_excluded_regardless_of_assignment_rowid_order() {
        let f = fixture();
        let prior = session(&f, "claude-sonnet-5");
        let later = session(&f, "z-ai/glm-5.3-flashx");
        let prior_id = assignment(&f, Some(prior), true, "2099-01-01T00:00:00.000000000Z");
        let root_id = assignment(&f, None, true, "2000-01-01T00:00:00.000000000Z");
        let later_id = assignment(&f, Some(later), true, "1900-01-01T00:00:00.000000000Z");
        let rowid = |id: Uuid| -> i64 {
            f.store
                .conn
                .query_row(
                    "SELECT rowid FROM manager_review_assignments WHERE assignment_id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(rowid(prior_id) < rowid(root_id));
        assert!(rowid(root_id) < rowid(later_id));

        let root = f.store.manager_review_assignment(root_id).unwrap();
        let set = f
            .store
            .review_contributors_for_assignment(&root, None)
            .unwrap();
        assert!(!set.sessions.contains(&prior));
        assert!(!set.sessions.contains(&later));
        assert_eq!(set.sessions, BTreeSet::from([f.author]));
        assert!(check(&f, &set, ReviewModelFamily::ZAi).is_ok());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn merge_squash_cherry_pick_and_rebase_merge_all_keep_the_spawned_family() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, &now());
        for _history_shape in ["merge", "squash", "cherry-pick", "rebase-merge"] {
            assert!(check(&f, &contributors(&f), ReviewModelFamily::Anthropic).is_err());
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn exhausted_allowed_launches_refuse_family_exhausted_and_empty_allowed_launches_is_unrestricted()
     {
        let f = fixture();
        let set = contributors(&f);
        assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_ok());
        let policy = f
            .store
            .get_harness_manager_policy(f.project)
            .unwrap()
            .unwrap();
        let mut next = policy.policy;
        next.allowed_launches = vec![ManagerLaunchChoiceV2 {
            provider: SessionProvider::Codex,
            model: "gpt-6-sol".into(),
            effort: None,
        }];
        f.store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: f.project,
                expected_scope_version: 1,
                expected_policy_version: 1,
                idempotency_key: "finite".into(),
                policy: next,
            })
            .unwrap();
        assert!(
            check(&f, &set, ReviewModelFamily::Anthropic)
                .unwrap_err()
                .to_string()
                .contains("family_exhausted")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn contributor_closure_over_bounds_refuses_unbounded() {
        let f = fixture();
        for _ in 0..=MAX_CONTRIBUTORS {
            let child = session(&f, "claude-sonnet-5");
            spawn(&f, f.author, child, &now());
        }
        assert!(
            f.store
                .review_contributors(f.project, f.author, None, &BTreeSet::new(), &[], &[], None)
                .unwrap_err()
                .to_string()
                .contains("contributors_unbounded")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn receipt_rechecks_the_reviewer_against_stored_contributors() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        let root = assignment_with_stored(&f, None, false, &now(), &[child]);
        let assignment = f.store.manager_review_assignment(root).unwrap();
        assert!(
            f.store
                .review_receipt_contributor_gate(&assignment, child)
                .unwrap_err()
                .to_string()
                .contains("family_conflict")
        );
    }

    /// #6284: a receipt is re-checked under the rule the assignment recorded.
    /// Under `independence: model` an Opus reviewer of a Sonnet author is
    /// admitted; the author's own model (a dated alias too) is still barred,
    /// and the default rule still bars the whole vendor family.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn receipt_gate_honours_the_recorded_model_independence_6284() {
        let f = fixture();
        f.store
            .conn
            .execute(
                "UPDATE sessions SET model='claude-sonnet-5-5' WHERE id=?1",
                [f.author.to_string()],
            )
            .unwrap();
        let opus = session(&f, "claude-opus-5-5");
        let sonnet = session(&f, "claude-sonnet-5-5-20261001");
        let launch = ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: "claude-opus-5-5".into(),
            effort: None,
        };
        let id = assignment_with_launch(&f, None, false, &now(), &[], launch.clone());
        let vendor = f.store.manager_review_assignment(id).unwrap();
        let refusal = f
            .store
            .review_receipt_contributor_gate(&vendor, opus)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("manager_review_family_conflict: family=anthropic"),
            "{refusal}"
        );
        let id = assignment_with_rule(
            &f,
            None,
            false,
            &now(),
            &[],
            launch,
            ReviewIndependence::Model,
        );
        let model = f.store.manager_review_assignment(id).unwrap();
        assert_eq!(model.request.independence, ReviewIndependence::Model);
        f.store
            .review_receipt_contributor_gate(&model, opus)
            .unwrap();
        let refusal = f
            .store
            .review_receipt_contributor_gate(&model, sonnet)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("manager_review_model_conflict: model=claude-sonnet-5-5"),
            "{refusal}"
        );
        assert!(refusal.contains(&f.author.to_string()), "{refusal}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn unknown_reviewer_family_has_distinct_refusal_from_author_family() {
        let f = fixture();
        let set = contributors(&f);
        assert!(matches!(
            check(&f, &set, ReviewModelFamily::Unknown),
            Err(crate::error::DaemonError::InvalidParam(code))
                if code == "manager_review_reviewer_family_unknown"
        ));
        assert!(matches!(
            check(&f, &set, ReviewModelFamily::OpenAI),
            Err(crate::error::DaemonError::InvalidParam(code))
                if code.starts_with("manager_review_family_conflict")
        ));
        assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_ok());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn manager_override_admits_a_family_for_one_revision_but_never_the_lineage_family_and_lead_key_is_ignored()
     {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, &now());
        let set = contributors(&f);
        let lead = session(&f, "gpt-6-luna");
        let lead_key = override_decision(&f, lead, "anthropic");
        assert!(
            f.store
                .review_family_override(
                    &f.store.get_harness_manager(f.project).unwrap().unwrap(),
                    "work",
                    1,
                    Some(&lead_key)
                )
                .unwrap()
                .is_none()
        );
        assert!(
            f.store
                .require_review_contributor_family(
                    f.project,
                    "work",
                    1,
                    &set,
                    Some(&lead_key),
                    ReviewModelFamily::Anthropic
                )
                .is_err()
        );
        f.store.conn.execute(
            "UPDATE harness_manager_v2_records SET row_version=2 WHERE project_id=?1 AND record_key=?2",
            params![f.project.to_string(), lead_key],
        ).unwrap();
        f.store
            .conn
            .execute(
                "INSERT INTO harness_manager_v2_events(project_id,manager_session_id,scope_version,
             actor_session_id,kind,record_key,row_version,payload_json,created_at)
             VALUES(?1,?2,1,?3,'decision',?4,2,'{}',?5)",
                params![
                    f.project.to_string(),
                    f.manager.to_string(),
                    f.manager.to_string(),
                    lead_key,
                    now()
                ],
            )
            .unwrap();
        assert!(
            f.store
                .require_review_contributor_family(
                    f.project,
                    "work",
                    1,
                    &set,
                    Some(&lead_key),
                    ReviewModelFamily::Anthropic
                )
                .is_ok()
        );
        let lineage_key = override_decision(&f, f.manager, "openai");
        assert!(
            f.store
                .require_review_contributor_family(
                    f.project,
                    "work",
                    1,
                    &set,
                    Some(&lineage_key),
                    ReviewModelFamily::OpenAI
                )
                .is_err()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn finite_allowed_list_applies_the_override_before_exhaustion() {
        let f = fixture();
        f.store
            .conn
            .execute(
                "UPDATE sessions SET model='claude-sonnet-5' WHERE id=?1",
                [f.author.to_string()],
            )
            .unwrap();
        let openai = session(&f, "gpt-6-sol");
        let zai = session(&f, "z-ai/glm-5.3-flashx");
        spawn(&f, f.author, openai, &now());
        spawn(&f, f.author, zai, &now());
        let set = contributors(&f);
        let policy = f
            .store
            .get_harness_manager_policy(f.project)
            .unwrap()
            .unwrap();
        let mut next = policy.policy;
        next.allowed_launches = ["gpt-6-sol", "z-ai/glm-5.3-flashx"]
            .into_iter()
            .map(|model| ManagerLaunchChoiceV2 {
                provider: SessionProvider::OpenRouter,
                model: model.into(),
                effort: None,
            })
            .collect();
        f.store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: f.project,
                expected_scope_version: 1,
                expected_policy_version: 1,
                idempotency_key: "two-families".into(),
                policy: next,
            })
            .unwrap();
        assert!(
            check(&f, &set, ReviewModelFamily::OpenAI)
                .unwrap_err()
                .to_string()
                .contains("family_exhausted")
        );
        let key = override_decision(&f, f.manager, "openai");
        assert!(
            f.store
                .require_review_contributor_family(
                    f.project,
                    "work",
                    1,
                    &set,
                    Some(&key),
                    ReviewModelFamily::OpenAI
                )
                .is_ok()
        );
        assert!(
            f.store
                .require_review_contributor_family(
                    f.project,
                    "work",
                    1,
                    &set,
                    Some(&key),
                    ReviewModelFamily::ZAi
                )
                .unwrap_err()
                .to_string()
                .contains("family_conflict")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn in_flight_legacy_assignment_receipt_recomputes_contributors_across_rollout_with_reversed_timestamps()
     {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, "2099-01-01T00:00:00.000000000Z");
        let root = assignment(&f, None, true, "2000-01-01T00:00:00.000000000Z");
        let assignment = f.store.manager_review_assignment(root).unwrap();
        assert!(
            f.store
                .review_receipt_contributor_gate(&assignment, child)
                .unwrap_err()
                .to_string()
                .contains("family_conflict")
        );
        let missing = Uuid::new_v4();
        spawn(&f, f.author, missing, "2099-01-02T00:00:00.000000000Z");
        assert!(
            f.store
                .review_receipt_contributor_gate(&assignment, child)
                .unwrap_err()
                .to_string()
                .contains("contributors_unbounded")
        );
    }

    fn mark_spawn_failed(f: &Fixture, child: Uuid) {
        f.store
            .conn
            .execute(
                "UPDATE agent_spawn_requests
                 SET state='failed', safe_error_class='launch_failed', failed_at=updated_at
                 WHERE child_session_id=?1",
                [child.to_string()],
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_failed_spawn_without_a_session_does_not_block_contributors() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, &now());
        let missing = Uuid::new_v4();
        spawn(&f, f.author, missing, &now());
        mark_spawn_failed(&f, missing);
        let set = contributors(&f);
        assert_eq!(set.sessions, BTreeSet::from([f.author, child]));
    }

    // #9072: pre-admission failed spawns settled via settle_failed_agent_spawn do not contribute, while post-bind failures still bar their family.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn pre_admission_settled_failed_spawn_is_skipped_and_post_bind_still_contributes_9072() {
        use crate::store::agent_coordination::ReserveAgentSpawnOutcome;
        use crate::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
        use rsi_common::agent_coordination::AgentSpawnChildRequestV1;
        use rsi_common::types::{SandboxCleanupState, SandboxKind};

        let mut f = fixture();
        f.store
            .conn
            .execute(
                "UPDATE sessions SET lead_session_id=?1 WHERE id=?2",
                params![f.author.to_string(), f.epic.to_string()],
            )
            .unwrap();
        let reserve_req =
            |store: &Store, key: &str, provider: Option<SessionProvider>, model: Option<&str>| {
                let req = AgentSpawnChildRequestV1 {
                    required_mcp_connectors: None,
                    kind: SessionKind::Task,
                    provider,
                    model: model.map(str::to_owned),
                    effort: None,
                    query: "work".into(),
                    agent_role: None,
                    topology_node: None,
                    iteration: None,
                    tags: None,
                    idempotency_key: key.into(),
                };
                match store
                    .reserve_agent_spawn_request(
                        f.author,
                        &crate::model_control::hash_request_fingerprint(&[key, "d"]),
                        &crate::model_control::hash_request_fingerprint(&[key, "f"]),
                        &req,
                        f.epic,
                        Uuid::new_v4(),
                        Uuid::new_v4(),
                    )
                    .unwrap()
                {
                    ReserveAgentSpawnOutcome::Reserved(r) => r,
                    other => panic!("unexpected reserve outcome: {other:?}"),
                }
            };

        let unknown_rec = reserve_req(
            &f.store,
            "pre-unknown-9072",
            Some(SessionProvider::Harness),
            None,
        );
        let mut unknown_child = test_session(unknown_rec.child_session_id, PathBuf::from("/tmp"));
        unknown_child.provider = SessionProvider::Harness;
        unknown_child.model = None;
        unknown_child.session_kind = SessionKind::Task;
        unknown_child.parent_id = Some(f.epic);
        unknown_child.epic_spawn_ordinal = Some(unknown_rec.epic_spawn_ordinal);
        unknown_child.status = SessionStatus::Failed;
        unknown_child.stop_reason = Some("spawn_failed:harness_no_backend".into());
        assert!(
            f.store
                .settle_failed_agent_spawn(
                    unknown_rec.spawn_request_id,
                    &unknown_child,
                    "harness_no_backend",
                )
                .unwrap()
        );

        let claude_rec = reserve_req(
            &f.store,
            "pre-claude-9072",
            Some(SessionProvider::Claude),
            Some("claude-sonnet-5"),
        );
        let mut claude_child = test_session(claude_rec.child_session_id, PathBuf::from("/tmp"));
        claude_child.provider = SessionProvider::Claude;
        claude_child.model = Some("claude-sonnet-5".into());
        claude_child.session_kind = SessionKind::Task;
        claude_child.parent_id = Some(f.epic);
        claude_child.epic_spawn_ordinal = Some(claude_rec.epic_spawn_ordinal);
        claude_child.status = SessionStatus::Failed;
        claude_child.stop_reason = Some("spawn_failed:launch_failed".into());
        assert!(
            f.store
                .settle_failed_agent_spawn(
                    claude_rec.spawn_request_id,
                    &claude_child,
                    "launch_failed",
                )
                .unwrap()
        );

        assert!(
            f.store
                .get_session(unknown_rec.child_session_id)
                .unwrap()
                .is_some()
        );
        assert!(
            f.store
                .get_session(claude_rec.child_session_id)
                .unwrap()
                .is_some()
        );

        let set = contributors(&f);
        assert_eq!(set.sessions, BTreeSet::from([f.author]));
        assert!(check(&f, &set, ReviewModelFamily::Anthropic).is_ok());
        let candidates = f
            .store
            .review_contributor_candidates(f.project, f.epic, f.author)
            .unwrap();
        assert!(candidates.is_empty());

        let sandbox_base = tempfile::tempdir().unwrap();
        crate::sandbox::custody::CustodyService::reconcile_startup(
            &mut f.store,
            sandbox_base.path(),
        )
        .unwrap();
        let restored_state: String = f
            .store
            .conn
            .query_row(
                "SELECT execution_state FROM session_execution_projections WHERE session_id=?1",
                [unknown_rec.child_session_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(restored_state, "ordinary_unsandboxed");
        for child in [unknown_rec.child_session_id, claude_rec.child_session_id] {
            f.store
                .conn
                .execute(
                    "UPDATE sessions SET status='Archived' WHERE id=?1",
                    [child.to_string()],
                )
                .unwrap();
        }
        let after_restart = contributors(&f);
        assert_eq!(after_restart.sessions, BTreeSet::from([f.author]));
        assert!(check(&f, &after_restart, ReviewModelFamily::Anthropic).is_ok());
        assert!(
            f.store
                .review_contributor_candidates(f.project, f.epic, f.author)
                .unwrap()
                .is_empty()
        );

        let post_rec = reserve_req(
            &f.store,
            "post-bind-9072",
            Some(SessionProvider::Claude),
            Some("claude-sonnet-5"),
        );
        f.store
            .mark_agent_spawn_launching(post_rec.spawn_request_id)
            .unwrap();
        let invocation_id = Uuid::new_v4();
        let custody_id = Uuid::new_v4();
        let stamp = now();
        f.store
            .conn
            .execute(
                "INSERT INTO model_invocations
                 (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,provider,model,backend,model_tier,effort,trigger_source,session_id,created_at)
                 VALUES (?1,'agent.spawn_child','orchestration','foreground','paid_capable','admitted','running','Claude','claude-sonnet-5','Claude','premium','high','test',?2,?3)",
                params![invocation_id.to_string(), f.author.to_string(), stamp],
            )
            .unwrap();
        let sandbox_root =
            PathBuf::from(format!("/var/tmp/post-bind-{}", post_rec.child_session_id));
        let mut post_child = test_session(
            post_rec.child_session_id,
            PathBuf::from("/var/tmp/review-contributors"),
        );
        post_child.provider = SessionProvider::Claude;
        post_child.model = Some("claude-sonnet-5".into());
        post_child.session_kind = SessionKind::Task;
        post_child.parent_id = Some(f.epic);
        post_child.status = SessionStatus::Starting;
        post_child.epic_spawn_ordinal = Some(post_rec.epic_spawn_ordinal);
        post_child.sandbox_kind = Some(SandboxKind::GitWorktree);
        post_child.sandbox_root = Some(sandbox_root.clone());
        post_child.sandbox_branch = Some(format!("seed/{}", post_rec.child_session_id));
        post_child.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
        f.store
            .admit_agent_child_session(
                &post_child,
                invocation_id,
                post_rec.spawn_request_id,
                f.author,
                SessionCustodyBinding::New(NewCustodyRoot {
                    custody_id,
                    canonical_repo_dir: "/var/tmp/review-contributors".into(),
                    sandbox_root: sandbox_root.display().to_string(),
                    sandbox_branch: post_child.sandbox_branch.clone().unwrap(),
                    repository_identity: "contributors-post-bind-9072".into(),
                    source_commit: "a".repeat(40),
                    cause: CustodyCause::AgentSpawnChild,
                }),
            )
            .unwrap();
        f.store
            .conn
            .execute(
                "UPDATE model_invocations SET session_id=?1 WHERE id=?2",
                params![
                    post_rec.child_session_id.to_string(),
                    invocation_id.to_string()
                ],
            )
            .unwrap();
        f.store
            .settle_post_bind_agent_child_failure(
                post_rec.spawn_request_id,
                post_rec.child_session_id,
                invocation_id,
                "execution_scratch_unavailable",
            )
            .unwrap();

        let after_post = contributors(&f);
        assert_eq!(
            after_post.sessions,
            BTreeSet::from([f.author, post_rec.child_session_id])
        );
        assert!(
            check(&f, &after_post, ReviewModelFamily::Anthropic)
                .unwrap_err()
                .to_string()
                .contains("family_conflict")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_failed_spawn_with_a_session_still_contributes_and_bars_its_family() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, &now());
        mark_spawn_failed(&f, child);
        let set = contributors(&f);
        assert_eq!(set.sessions, BTreeSet::from([f.author, child]));
        assert_eq!(
            set.barring.get(ReviewModelFamily::Anthropic.name()),
            Some(&BTreeSet::from([child]))
        );
        assert!(
            check(&f, &set, ReviewModelFamily::Anthropic)
                .unwrap_err()
                .to_string()
                .contains("family_conflict")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_failed_spawn_whose_session_was_purged_still_refuses_contributors() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, &now());
        mark_spawn_failed(&f, child);
        f.store.purge_session(child).unwrap();
        assert!(f.store.get_session(child).unwrap().is_none());
        let err = f
            .store
            .review_contributors(f.project, f.author, None, &BTreeSet::new(), &[], &[], None)
            .unwrap_err();
        assert!(err.to_string().contains("contributors_unbounded"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_missing_session_for_a_non_failed_spawn_still_refuses_contributors() {
        for state in ["reserved", "queued", "launching", "launched"] {
            let f = fixture();
            let missing = Uuid::new_v4();
            spawn(&f, f.author, missing, &now());
            f.store
                .conn
                .execute(
                    "UPDATE agent_spawn_requests
                     SET state=?1, queued_at=updated_at, launch_started_at=updated_at,
                         launched_at=updated_at
                     WHERE child_session_id=?2",
                    params![state, missing.to_string()],
                )
                .unwrap();
            let err = f
                .store
                .review_contributors(f.project, f.author, None, &BTreeSet::new(), &[], &[], None)
                .unwrap_err();
            assert!(
                err.to_string().contains("contributors_unbounded"),
                "{state}: {err}"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn legacy_infra_retry_recomputes_contributors_and_fails_closed_with_reversed_timestamps() {
        let f = fixture();
        let child = session(&f, "claude-sonnet-5");
        spawn(&f, f.author, child, "2099-01-01T00:00:00.000000000Z");
        let root = assignment(&f, None, true, "2000-01-01T00:00:00.000000000Z");
        let current = f.store.manager_review_assignment(root).unwrap();
        assert!(f.store.retry_manager_review_after_infra(&current).unwrap());
        let code: String = f
            .store
            .conn
            .query_row(
                "SELECT failure_code FROM manager_review_assignments WHERE assignment_id=?1",
                [root.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(code.contains("manager_review_family_conflict"));
        assert_eq!(
            f.store
                .conn
                .query_row("SELECT count(*) FROM manager_review_assignments", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        let unbounded = fixture();
        let missing = Uuid::new_v4();
        spawn(
            &unbounded,
            unbounded.author,
            missing,
            "2099-01-02T00:00:00.000000000Z",
        );
        let root = assignment(&unbounded, None, true, "2000-01-01T00:00:00.000000000Z");
        let current = unbounded.store.manager_review_assignment(root).unwrap();
        assert!(
            unbounded
                .store
                .retry_manager_review_after_infra(&current)
                .unwrap()
        );
        let code: String = unbounded
            .store
            .conn
            .query_row(
                "SELECT failure_code FROM manager_review_assignments WHERE assignment_id=?1",
                [root.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(code, "manager_review_contributors_unbounded");
        let admitted = fixture();
        let prior = session(&admitted, "z-ai/glm-5.3-flashx");
        spawn(&admitted, admitted.author, prior, &now());
        let root = assignment(&admitted, None, true, &now());
        let next = admitted
            .store
            .manager_review_infra_retry_for_test(root)
            .unwrap();
        let request = &admitted
            .store
            .manager_review_assignment(next)
            .unwrap()
            .request;
        assert!(request.contributor_session_ids.contains(&prior));
        assert!(request.contributor_families.contains(&"zai".to_string()));
    }

    fn launch(provider: SessionProvider, model: &str, effort: &str) -> ManagerLaunchChoiceV2 {
        ManagerLaunchChoiceV2 {
            provider,
            model: model.into(),
            effort: Some(effort.into()),
        }
    }

    fn grant(f: &Fixture, allowed_launches: Vec<ManagerLaunchChoiceV2>) {
        grant_with_floor(f, allowed_launches, ModelTier::Standard);
    }

    fn grant_with_floor(
        f: &Fixture,
        allowed_launches: Vec<ManagerLaunchChoiceV2>,
        minimum_tier2_reviewer_tier: ModelTier,
    ) {
        let version: i64 = f
            .store
            .get_harness_manager_policy(f.project)
            .unwrap()
            .unwrap()
            .row_version;
        f.store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: f.project,
                expected_scope_version: 1,
                expected_policy_version: version,
                idempotency_key: format!("grant-{version}"),
                policy: ManagerPolicyV2 {
                    allowed_launches,
                    minimum_tier2_reviewer_tier,
                    ..Default::default()
                },
            })
            .unwrap();
    }

    fn refuse_model(f: &Fixture, model: &str) {
        refuse_model_on(f, "Codex", model);
    }

    fn refuse_model_on(f: &Fixture, provider: &str, model: &str) {
        f.store
            .conn
            .execute(
                "INSERT INTO sessions (id, provider, model, query, working_dir, status,
                                       created_at, updated_at, stop_reason, session_kind,
                                       duration_ms)
                 VALUES (?1,?5,?2,'q','/tmp','Failed',?3,?3,?4,'Task',2000)",
                params![
                    Uuid::new_v4().to_string(),
                    model,
                    (Utc::now() - chrono::Duration::minutes(3)).to_rfc3339(),
                    format!("provider_error:model_unavailable:{model}"),
                    provider,
                ],
            )
            .unwrap();
    }

    /// #2735: a reviewer model the provider refused is replaced by an allowed
    /// alternative of the same family first, then the next allowed family; the
    /// effort follows the grant, and an available reviewer is left alone.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn unavailable_reviewer_falls_back_to_an_allowed_alternative() {
        let f = fixture();
        let codex = SessionProvider::Codex;
        let sol = launch(codex, "gpt-6.1-sol", "high");
        grant(
            &f,
            vec![
                launch(SessionProvider::Claude, "claude-opus-5-5", "high"),
                sol.clone(),
                launch(codex, "gpt-6-astra", "high"),
                launch(codex, "gpt-6-luna", "high"),
            ],
        );
        // Nothing is refused yet: no substitution.
        assert!(
            f.store
                .review_launch_substitute(f.project, &sol)
                .unwrap()
                .is_none()
        );

        refuse_model(&f, "gpt-6.1-sol");
        refuse_model(&f, "gpt-6-astra");
        let (choice, substitution) = f
            .store
            .review_launch_substitute(f.project, &sol)
            .unwrap()
            .expect("sol is refused");
        assert_eq!(
            (
                choice.provider,
                choice.model.as_str(),
                choice.effort.as_deref()
            ),
            (codex, "gpt-6-luna", Some("high")),
            "the same family wins over the Claude grant listed first, and skips the refused astra"
        );
        assert_eq!(substitution.from, sol);
        assert_eq!(substitution.reason, "model_unavailable");
        // A reviewer that still works is untouched.
        let luna = launch(codex, "gpt-6-luna", "high");
        assert!(
            f.store
                .review_launch_substitute(f.project, &luna)
                .unwrap()
                .is_none()
        );

        // The effort the grant does not admit becomes the grant's own.
        let xhigh = launch(codex, "gpt-6.1-sol", "xhigh");
        let (choice, _) = f
            .store
            .review_launch_substitute(f.project, &xhigh)
            .unwrap()
            .expect("sol is refused at any effort");
        assert_eq!(choice.effort.as_deref(), Some("high"));

        // With no usable same-family grant the next allowed family is chosen.
        refuse_model(&f, "gpt-6-luna");
        let (choice, _) = f
            .store
            .review_launch_substitute(f.project, &sol)
            .unwrap()
            .expect("another family is allowed");
        assert_eq!(choice.model, "claude-opus-5-5");

        // Nothing else is allowed: the original stays (and the launch is then
        // refused up front with the typed code).
        grant(&f, vec![sol.clone()]);
        assert!(
            f.store
                .review_launch_substitute(f.project, &sol)
                .unwrap()
                .is_none()
        );
    }

    /// #2735: the infra-retry successor of a review whose reviewer model has
    /// since been refused is reserved on the fallback and records why.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn infra_retry_records_the_reviewer_substitution() {
        let f = fixture();
        // The fixture's author is OpenAI, so the reviewer family is Anthropic.
        let claude = SessionProvider::Claude;
        grant(
            &f,
            vec![
                launch(claude, "claude-opus-5-5", "high"),
                launch(claude, "claude-sonnet-5-5", "high"),
            ],
        );
        let root = assignment_with_launch(
            &f,
            None,
            true,
            &now(),
            &[],
            launch(claude, "claude-opus-5-5", "high"),
        );
        refuse_model_on(&f, "Claude", "claude-opus-5-5");
        let next = f.store.manager_review_infra_retry_for_test(root).unwrap();
        let request = f.store.manager_review_assignment(next).unwrap().request;
        assert_eq!(request.launch.model, "claude-sonnet-5-5");
        let substitution = request
            .model_substitution
            .expect("the substitution is recorded");
        assert_eq!(substitution.from.model, "claude-opus-5-5");
        assert_eq!(substitution.reason, "model_unavailable");
    }

    fn provider_failed_reviewer(f: &Fixture, provider: SessionProvider, model: &str) -> Uuid {
        failed_reviewer(f, provider, model, "provider_error:unclassified")
    }

    fn failed_reviewer(f: &Fixture, provider: SessionProvider, model: &str, reason: &str) -> Uuid {
        let mut session = test_session(Uuid::new_v4(), PathBuf::from("/var/tmp/outage-reviewer"));
        session.project_id = Some(f.project);
        session.parent_id = Some(f.epic);
        session.session_kind = SessionKind::Task;
        session.provider = provider;
        session.model = Some(model.into());
        session.status = SessionStatus::Failed;
        session.stop_reason = Some(reason.into());
        f.store.insert_session(&session).unwrap();
        session.id
    }

    fn outage_grant(f: &Fixture) {
        grant(
            f,
            vec![
                launch(
                    SessionProvider::OpenRouter,
                    "google/gemini-4-carbon",
                    "high",
                ),
                launch(SessionProvider::Codex, "gpt-6.1-sol", "high"),
                launch(SessionProvider::Claude, "claude-opus-5-5", "high"),
            ],
        );
    }

    // #9119: a provider-error death moves the retry to an independent reviewer of another provider.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn provider_outage_retry_moves_to_an_independent_reviewer_on_another_provider_9119() {
        let f = fixture();
        outage_grant(&f);
        let gemini = launch(
            SessionProvider::OpenRouter,
            "google/gemini-4-carbon",
            "high",
        );
        let reviewer =
            provider_failed_reviewer(&f, SessionProvider::OpenRouter, "google/gemini-4-carbon");
        let root = assignment_with_launch(&f, Some(reviewer), true, &now(), &[], gemini);
        let next = f.store.manager_review_infra_retry_for_test(root).unwrap();
        let request = f.store.manager_review_assignment(next).unwrap().request;
        assert_eq!(request.launch.provider, SessionProvider::Claude);
        assert_eq!(request.launch.model, "claude-opus-5-5");
        let substitution = request
            .model_substitution
            .expect("the substitution is recorded");
        assert_eq!(substitution.from.model, "google/gemini-4-carbon");
        assert_eq!(substitution.reason, "provider_outage");
    }

    fn put_work(f: &Fixture, risk_tier: ManagerWorkRiskTierV2) {
        let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
        let work = WorkRecord {
            key: "work".into(),
            epic_id: f.epic,
            title: "Work".into(),
            kind: ManagerWorkKindV2::Program,
            priority: 1,
            weight: 1,
            required_gates: vec![],
            risk_tier,
            spec_revision: 1,
            source_session_id: Some(f.author),
            source_commit: None,
            stages: vec![],
            acceptance: None,
            integration: None,
            pending_acceptance: None,
        };
        let value = serde_json::to_value(&work).unwrap();
        f.store
            .manager_v2_put_record(&config, "work", "work", Some(f.epic), 0, &value)
            .unwrap();
    }

    // #9119: a Tier-2 outage replacement keeps the operator's reviewer tier floor; other work does not.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn provider_outage_replacement_keeps_the_tier2_floor_9119() {
        let gemini = launch(
            SessionProvider::OpenRouter,
            "google/gemini-4-carbon",
            "high",
        );
        let haiku = launch(SessionProvider::Claude, "claude-haiku-4-5", "high");
        for (risk, expected) in [
            (ManagerWorkRiskTierV2::Tier2, SessionProvider::OpenRouter),
            (ManagerWorkRiskTierV2::Tier1, SessionProvider::Claude),
        ] {
            let f = fixture();
            put_work(&f, risk);
            grant_with_floor(&f, vec![gemini.clone(), haiku.clone()], ModelTier::Premium);
            let reviewer =
                provider_failed_reviewer(&f, SessionProvider::OpenRouter, "google/gemini-4-carbon");
            let root =
                assignment_with_launch(&f, Some(reviewer), true, &now(), &[], gemini.clone());
            let next = f.store.manager_review_infra_retry_for_test(root).unwrap();
            let request = f.store.manager_review_assignment(next).unwrap().request;
            assert_eq!(request.launch.provider, expected, "{risk:?}");
        }
    }

    // #9119: the round-closure bar of the initial reservation holds for an outage replacement of an ordinary third round.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn provider_outage_replacement_never_repeats_a_model_of_the_closing_round_9119() {
        let f = fixture();
        let claude = SessionProvider::Claude;
        grant(
            &f,
            vec![
                launch(
                    SessionProvider::OpenRouter,
                    "google/gemini-4-carbon",
                    "high",
                ),
                launch(claude, "claude-opus-5-5", "high"),
                launch(claude, "claude-sonnet-5-5", "high"),
            ],
        );
        for _ in 0..2 {
            assignment_with_launch(
                &f,
                None,
                true,
                &now(),
                &[],
                launch(claude, "claude-opus-5-5", "high"),
            );
        }
        let reviewer =
            provider_failed_reviewer(&f, SessionProvider::OpenRouter, "google/gemini-4-carbon");
        let gemini = launch(
            SessionProvider::OpenRouter,
            "google/gemini-4-carbon",
            "high",
        );
        let root = assignment_with_launch(&f, Some(reviewer), true, &now(), &[], gemini);
        let next = f.store.manager_review_infra_retry_for_test(root).unwrap();
        let request = f.store.manager_review_assignment(next).unwrap().request;
        assert_eq!(request.launch.model, "claude-sonnet-5-5");
    }

    /// #9119: a reviewer that submitted a verdict is never replaced by the provider route.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn provider_outage_never_replaces_a_reviewer_that_gave_a_verdict_9119() {
        let f = fixture();
        outage_grant(&f);
        let gemini = launch(
            SessionProvider::OpenRouter,
            "google/gemini-4-carbon",
            "high",
        );
        let reviewer =
            provider_failed_reviewer(&f, SessionProvider::OpenRouter, "google/gemini-4-carbon");
        let root = assignment_with_launch(&f, None, true, &now(), &[], gemini);
        f.store
            .conn
            .execute_batch("PRAGMA foreign_keys=OFF")
            .unwrap();
        let launch_id = Uuid::new_v4().to_string();
        f.store
            .conn
            .execute(
                "UPDATE manager_review_assignments
                    SET state='allocating',row_version=2,
                        updated_at='2100-01-01T00:00:00.000000000Z',
                        reviewer_session_id=?3,action_operation_id=?2
                  WHERE assignment_id=?1",
                params![
                    root.to_string(),
                    Uuid::new_v4().to_string(),
                    reviewer.to_string()
                ],
            )
            .unwrap();
        f.store
            .conn
            .execute(
                "UPDATE manager_review_assignments
                    SET state='active',row_version=3,
                        updated_at='2100-01-02T00:00:00.000000000Z',
                        reviewer_invocation_id=?2,reviewer_custody_id=?2,
                        reviewer_custody_generation=1
                  WHERE assignment_id=?1",
                params![root.to_string(), launch_id],
            )
            .unwrap();
        f.store
            .conn
            .execute(
                "INSERT INTO manager_review_receipts(
                    receipt_id,assignment_id,source_sha,reviewer_session_id,
                    reviewer_invocation_id,reviewer_custody_id,reviewer_custody_generation,
                    verdict,idempotency_key,request_fingerprint,created_at)
                 SELECT ?1,assignment_id,source_sha,?2,?3,?3,1,'accepted','verdict',?4,?5
                   FROM manager_review_assignments WHERE assignment_id=?6",
                params![
                    Uuid::new_v4().to_string(),
                    reviewer.to_string(),
                    launch_id,
                    format!("sha256:{}", "0".repeat(64)),
                    now(),
                    root.to_string()
                ],
            )
            .unwrap();
        let assignment = f.store.manager_review_assignment(root).unwrap();
        assert!(
            f.store
                .review_provider_outage(&assignment)
                .unwrap()
                .is_empty()
        );
    }

    // #9119: a model the provider refused keeps the model-unavailable fallback inside its own provider.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn model_unavailable_death_is_not_a_provider_outage_9119() {
        let f = fixture();
        let claude = SessionProvider::Claude;
        grant(
            &f,
            vec![
                launch(claude, "claude-opus-5-5", "high"),
                launch(claude, "claude-sonnet-5-5", "high"),
            ],
        );
        let opus = launch(claude, "claude-opus-5-5", "high");
        let reviewer = failed_reviewer(
            &f,
            claude,
            "claude-opus-5-5",
            "provider_error:model_unavailable:claude-opus-5-5",
        );
        let root = assignment_with_launch(&f, Some(reviewer), true, &now(), &[], opus);
        refuse_model_on(&f, "Claude", "claude-opus-5-5");
        let assignment = f.store.manager_review_assignment(root).unwrap();
        assert!(
            f.store
                .review_provider_outage(&assignment)
                .unwrap()
                .is_empty()
        );
        let next = f.store.manager_review_infra_retry_for_test(root).unwrap();
        let request = f.store.manager_review_assignment(next).unwrap().request;
        assert_eq!(request.launch.model, "claude-sonnet-5-5");
        assert_eq!(
            request.model_substitution.unwrap().reason,
            "model_unavailable"
        );
    }

    // #9119: the substitute carries an effort the grant admits, not the failed launch's.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn provider_outage_substitute_carries_an_admitted_effort_9119() {
        let f = fixture();
        grant(
            &f,
            vec![
                launch(
                    SessionProvider::OpenRouter,
                    "google/gemini-4-carbon",
                    "high",
                ),
                ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Claude,
                    model: "claude-opus-5-5".into(),
                    effort: None,
                },
            ],
        );
        let failed = launch(
            SessionProvider::OpenRouter,
            "google/gemini-4-carbon",
            "ultra",
        );
        let reviewer =
            provider_failed_reviewer(&f, SessionProvider::OpenRouter, "google/gemini-4-carbon");
        let root = assignment_with_launch(&f, Some(reviewer), true, &now(), &[], failed);
        let next = f.store.manager_review_infra_retry_for_test(root).unwrap();
        let chosen = f
            .store
            .manager_review_assignment(next)
            .unwrap()
            .request
            .launch;
        assert_eq!(chosen.provider, SessionProvider::Claude);
        let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
        let policy = f
            .store
            .get_harness_manager_policy(f.project)
            .unwrap()
            .unwrap()
            .policy;
        f.store
            .manager_launch_policy_gate(
                &config,
                &policy.allowed_launches,
                policy.max_effort.as_deref(),
                &chosen,
            )
            .unwrap();
        assert_ne!(chosen.effort.as_deref(), Some("ultra"));
    }

    // #9119: with no other provider granted, a first provider death still spends the infra retry.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn provider_outage_without_an_alternative_keeps_the_infra_retry_9119() {
        let f = fixture();
        grant(
            &f,
            vec![launch(
                SessionProvider::OpenRouter,
                "google/gemini-4-carbon",
                "high",
            )],
        );
        let gemini = launch(
            SessionProvider::OpenRouter,
            "google/gemini-4-carbon",
            "high",
        );
        let reviewer =
            provider_failed_reviewer(&f, SessionProvider::OpenRouter, "google/gemini-4-carbon");
        let root = assignment_with_launch(&f, Some(reviewer), true, &now(), &[], gemini);
        let next = f.store.manager_review_infra_retry_for_test(root).unwrap();
        let request = f.store.manager_review_assignment(next).unwrap().request;
        assert_eq!(request.launch.provider, SessionProvider::OpenRouter);
        assert_eq!(request.infra_retry_of, Some(root));
    }

    // #9119: a reviewer that died for a non-provider reason never activates the outage route.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn non_provider_infra_death_is_not_an_outage_9119() {
        let f = fixture();
        outage_grant(&f);
        let gemini = launch(
            SessionProvider::OpenRouter,
            "google/gemini-4-carbon",
            "high",
        );
        let reviewer = failed_reviewer(
            &f,
            SessionProvider::OpenRouter,
            "google/gemini-4-carbon",
            "interrupted",
        );
        let root = assignment_with_launch(&f, Some(reviewer), true, &now(), &[], gemini);
        let assignment = f.store.manager_review_assignment(root).unwrap();
        assert!(
            f.store
                .review_provider_outage(&assignment)
                .unwrap()
                .is_empty()
        );
    }

    /// #6451: an author whose custody cohort holds 300 sessions (a seat or
    /// worker that rotated past the former 64-member wall, and past the
    /// 256-session budget) still yields its whole lineage as contributors, on
    /// the first round and on a round that re-reads the stored ids.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_300_session_custody_cohort_contributes_whole_6451() {
        let f = fixture();
        let custody = Uuid::new_v4();
        let stamp = "2026-11-08T00:00:00.000000000Z";
        f.store
            .conn
            .execute(
                "INSERT INTO sandbox_custody_roots
                 (custody_id,canonical_repo_dir,sandbox_root,sandbox_branch,repository_identity,
                  source_commit,state,owner_session_id,generation,event_sequence,validation_state,
                  validated_generation,validated_at,created_at,updated_at)
                 VALUES(?1,'/workspace/r','/workspace/r/.sandbox','rsi/r','/workspace/r',?2,'live',
                        ?3,1,1,'verified',1,?4,?4,?4)",
                params![
                    custody.to_string(),
                    "a".repeat(40),
                    f.author.to_string(),
                    stamp
                ],
            )
            .unwrap();
        let mut cohort = vec![f.author];
        let mut row = f.store.get_session(f.author).unwrap().unwrap();
        for _ in 1..300 {
            row.continued_from = Some(row.id);
            row.id = Uuid::new_v4();
            f.store.insert_session(&row).unwrap();
            cohort.push(row.id);
        }
        for id in &cohort {
            f.store
                .conn
                .execute(
                    "UPDATE sessions SET sandbox_custody_id=?2 WHERE id=?1",
                    params![id.to_string(), custody.to_string()],
                )
                .unwrap();
        }
        let set = contributors(&f);
        assert_eq!(
            set.sessions,
            cohort.iter().copied().collect::<BTreeSet<_>>()
        );
        let stored: Vec<Uuid> = set.sessions.iter().copied().collect();
        let again = f
            .store
            .review_contributors(
                f.project,
                f.author,
                None,
                &BTreeSet::new(),
                &stored,
                &[],
                None,
            )
            .unwrap();
        assert_eq!(again.sessions, set.sessions);
    }
}
// #984: reviewers never contribute, so a reviewer row whose session is
// missing (or whose launch was merely blocked) no longer fails traversal.
