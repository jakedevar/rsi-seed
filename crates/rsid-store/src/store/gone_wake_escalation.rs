//! Durable escalation for a terminal result wake whose target is gone (#2451).
//!
//! A wake armed for a producer's result (an agent job settling, a merge-queue
//! entry settling, any other `Resume` wake) targets one session. When that
//! session no longer exists at fire time the scheduler used to log the
//! refusal, broadcast a bus message and retire the one-shot, so the outcome
//! reached no one. [`Store::escalate_gone_wake_target`] gives the outcome a
//! durable owner without resuming the deleted session or widening authority:
//!
//! 1. the project's current manager seat (the project is derived from the
//!    producer row, the wake row or the gone target's remaining row) receives
//!    one ordinary `Resume` wake whose id is derived from the original wake id,
//!    so a scheduler restart or a repeated fire inserts nothing twice;
//! 2. with no resolvable manager, one operator-scope to-do keyed by the wake
//!    id retains the same facts for the operator.
//! A generated escalation that also fails delivery goes directly to an
//! operator notice; it never generates another wake, with one exception
//! (#6580): when its target is a retired manager seat, the logical manager
//! node's CURRENT seat owns it, so it is re-homed there as one ordinary
//! `Resume` wake (deterministic per original wake and seat) instead of an
//! operator to-do that only the operator could clear (#1747). The notice references
//! the full payload row, which retention preserves until the notice closes.
//!
//! The escalation names the wake id, the original target, the producer
//! job/entry id and the refusal.

use chrono::{DateTime, Utc};
use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, SessionStatus, WakeMode};
use rusqlite::OptionalExtension;
use uuid::Uuid;

use super::Store;
use super::scheduled_jobs::{get_scheduled_job_conn, insert_scheduled_job_conn};
use crate::error::Result;

/// Name prefix (`<prefix><original wake>:<seat>`) of a wake that re-homes an undelivered escalation (#6580).
const REHOMED_PREFIX: &str = "gone-wake-rehomed:";
const ESCALATION_NAMESPACE: Uuid = Uuid::from_u128(0x2451_9a3c_6d1e_5f07_8b42_c0de_7a15_e5ca);
/// Priority of the operator to-do (urgent: a terminal outcome has no reader).
const TODO_PRIORITY: u8 = 2;

/// Which durable owner received the escalation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoneWakeEscalation {
    /// The project's current manager seat holds the escalation wake.
    Manager {
        project_id: Uuid,
        seat: Uuid,
        escalation_wake_id: Uuid,
        /// `false`: the escalation already existed (replay).
        created: bool,
    },
    /// No manager resolved; the operator to-do list holds the notice.
    OperatorTodo {
        todo_id: Uuid,
        project_id: Option<Uuid>,
        created: bool,
    },
    /// A generated escalation failed delivery to a retired manager seat; the
    /// manager node's current seat now holds it (#6580). No operator to-do.
    Rehomed {
        original_wake_id: Uuid,
        seat: Uuid,
        rehomed_wake_id: Uuid,
        /// `false`: the re-homed wake already existed (replay).
        created: bool,
    },
    /// A generated escalation failed delivery. Its operator notice is the
    /// terminal owner; it must never generate another manager wake (#4098).
    EscalationUndelivered {
        original_wake_id: Uuid,
        todo_id: Uuid,
        created: bool,
    },
}

/// The deterministic id of the escalation wake for `original_wake_id`.
pub fn gone_wake_escalation_id(original_wake_id: Uuid) -> Uuid {
    Uuid::new_v5(&ESCALATION_NAMESPACE, original_wake_id.as_bytes())
}

/// The deterministic id of the wake re-homing the undelivered escalation of
/// `original_wake_id` to `seat` (#6580): a repeat for the same original wake
/// and seat collapses into one row.
fn rehomed_wake_id(original_wake_id: Uuid, seat: Uuid) -> Uuid {
    let mut key = original_wake_id.as_bytes().to_vec();
    key.extend_from_slice(seat.as_bytes());
    Uuid::new_v5(&ESCALATION_NAMESPACE, &key)
}

/// The original wake id when `job` is a daemon-generated escalation or
/// re-homed escalation wake. The name and the deterministic id must agree, so
/// a user-named wake can never pose as one.
pub fn generated_gone_wake_original(job: &ScheduledJob) -> Option<Uuid> {
    if let Some(original) = job
        .name
        .strip_prefix("gone-wake-escalation:")
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| gone_wake_escalation_id(*id) == job.id)
    {
        return Some(original);
    }
    // The seat is in the name, not read from `wake_session_id`: a seat rotation
    // may retarget a pending wake to the successor without changing its id.
    let (original, seat) = job.name.strip_prefix(REHOMED_PREFIX)?.split_once(':')?;
    let (original, seat) = (Uuid::parse_str(original).ok()?, Uuid::parse_str(seat).ok()?);
    (rehomed_wake_id(original, seat) == job.id).then_some(original)
}

/// What the store knows about the producer of a wake.
#[derive(Default)]
struct Producer {
    /// `agent job <id> ...` or `merge-queue entry <id> ...`.
    description: Option<String>,
    project_id: Option<Uuid>,
    /// The session the producer recorded as owner or source.
    origin_session_id: Option<Uuid>,
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... [truncated]", &text[..end])
}

fn parse_opt_uuid(text: Option<String>) -> Option<Uuid> {
    text.and_then(|text| Uuid::parse_str(&text).ok())
}

impl Store {
    fn gone_wake_producer(&self, wake_id: Uuid) -> Result<Producer> {
        let wake = wake_id.to_string();
        let job: Option<(String, String, Option<String>, String, String, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT id, owner_session_id, project_id, kind, state, exit_code \
                 FROM agent_jobs WHERE wake_job_id=?1",
                [&wake],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, owner, project, kind, state, exit_code)) = job {
            return Ok(Producer {
                description: Some(format!(
                    "agent job {id} (kind {kind}, state {state}, exit_code {})",
                    exit_code.map_or_else(|| "none".to_string(), |code| code.to_string())
                )),
                project_id: parse_opt_uuid(project),
                origin_session_id: Uuid::parse_str(&owner).ok(),
            });
        }
        let entry: Option<(String, Option<String>, String, String)> = self
            .conn
            .query_row(
                "SELECT id, project_id, source_session_id, state \
                 FROM rolling_queue_entries WHERE wake_job_id=?1",
                [&wake],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((id, project, source, state)) = entry {
            return Ok(Producer {
                description: Some(format!("merge-queue entry {id} (state {state})")),
                project_id: parse_opt_uuid(project),
                origin_session_id: Uuid::parse_str(&source).ok(),
            });
        }
        Ok(Producer::default())
    }

    /// The current manager seat of the first of `projects` that has one.
    /// A seat counts only while its session row still exists and is not
    /// deleted; the escalation resumes that seat, never the gone target.
    fn current_manager_seat(&self, projects: &[Uuid]) -> Result<Option<(Uuid, Uuid)>> {
        for project in projects {
            let Some(config) = self.get_harness_manager_notice_config(*project)? else {
                continue;
            };
            let Some(seat) = config.current_session_id else {
                continue;
            };
            if self
                .get_session(seat)?
                .is_some_and(|session| session.status != SessionStatus::Deleted)
            {
                return Ok(Some((*project, seat)));
            }
        }
        Ok(None)
    }

    /// Give a wake whose target is gone one durable escalation. Idempotent per
    /// original wake id: a repeated fire or a scheduler restart before the
    /// one-shot is settled inserts nothing a second time.
    ///
    /// Never resumes `job.wake_session_id` and never grants authority: the
    /// escalation is an ordinary `Resume` wake to the project's current
    /// manager seat, or an operator-scope to-do.
    ///
    /// # Errors
    /// A persistence error, or `operator_todo_limit` when there is no manager
    /// and the operator list is full (also applies to a failed escalation).
    pub fn escalate_gone_wake_target(
        &self,
        job: &ScheduledJob,
        refusal: &str,
        now: DateTime<Utc>,
    ) -> Result<GoneWakeEscalation> {
        self.escalate_wake(job, refusal, now, true)
    }

    /// #2477: give a result wake whose delivery kept being refused (the retry
    /// budget ran out while its target still exists) the same durable owner as
    /// a gone target, so settling the one-shot never loses the outcome.
    ///
    /// # Errors
    /// As [`Self::escalate_gone_wake_target`].
    pub fn escalate_undelivered_wake(
        &self,
        job: &ScheduledJob,
        refusal: &str,
        now: DateTime<Utc>,
    ) -> Result<GoneWakeEscalation> {
        self.escalate_wake(job, refusal, now, false)
    }

    fn escalate_wake(
        &self,
        job: &ScheduledJob,
        refusal: &str,
        now: DateTime<Utc>,
        target_gone: bool,
    ) -> Result<GoneWakeEscalation> {
        // The name and deterministic id mark generated wakes, including rows
        // written before this guard existed. Share the guard with custody and
        // exhausted-delivery recovery, not only SessionNotFound.
        if let Some(original_wake_id) = generated_gone_wake_original(job) {
            // Settlement can crash after writing the notice. A later refusal
            // may differ; the first durable outcome still owns this wake.
            let existing: Option<String> = self
                .conn
                .query_row(
                    "SELECT id FROM operator_todos WHERE scope='operator' AND todo_key=?1",
                    [format!("gone-wake:{}", job.id)],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = existing {
                let todo_id = Uuid::parse_str(&id).map_err(|error| {
                    crate::error::DaemonError::Store(format!("invalid escalation todo id: {error}"))
                })?;
                return Ok(GoneWakeEscalation::EscalationUndelivered {
                    original_wake_id,
                    todo_id,
                    created: false,
                });
            }
            if let Some(rehomed) =
                self.rehome_undelivered_escalation(job, original_wake_id, refusal, now)?
            {
                return Ok(rehomed);
            }
            let facts = format!(
                "wake_escalation_undelivered: escalation wake {} for original wake \
                 {original_wake_id} failed delivery to {:?}: {refusal}. \
                 No further manager wake will be generated",
                job.id, job.wake_session_id,
            );
            return self.gone_wake_operator_todo(
                job,
                &facts,
                job.project_id,
                Some(original_wake_id),
            );
        }
        let target = job.wake_session_id;
        let producer = self.gone_wake_producer(job.id)?;
        let mut projects: Vec<Uuid> = Vec::new();
        let mut note = |project: Option<Uuid>| {
            if let Some(project) = project
                && !projects.contains(&project)
            {
                projects.push(project);
            }
        };
        note(producer.project_id);
        note(job.project_id);
        for session in [target, producer.origin_session_id].into_iter().flatten() {
            note(self.get_session(session)?.and_then(|row| row.project_id));
        }
        let why = if target_gone {
            "is gone"
        } else {
            "could not accept delivery; recovery details follow"
        };
        let facts = format!(
            "wake {} ({}) could not be delivered: original target {} {why} ({refusal}); \
             producer {}",
            job.id,
            job.name,
            target.map_or_else(|| "none".to_string(), |id| id.to_string()),
            producer
                .description
                .as_deref()
                .unwrap_or("not recorded for this wake"),
        );
        let seat = self.current_manager_seat(&projects)?;
        let Some((project_id, seat)) = seat else {
            return self.gone_wake_operator_todo(job, &facts, projects.first().copied(), None);
        };
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let escalation = {
            let escalation_wake_id = gone_wake_escalation_id(job.id);
            let created = get_scheduled_job_conn(&tx, &escalation_wake_id)?.is_none();
            if created {
                insert_scheduled_job_conn(
                    &tx,
                    &ScheduledJob {
                        id: escalation_wake_id,
                        name: format!("gone-wake-escalation:{}", job.id),
                        message: format!(
                            "[wake-escalation] {facts}. The original target is not resumed; \
                             you are the project's current manager. Original message:\n{}",
                            job.message
                        ),
                        schedule: ScheduleSpec {
                            recurrence: Recurrence::Once,
                            anchor: now,
                        },
                        last_fired_at: None,
                        next_fire_at: now,
                        enabled: true,
                        working_dir: None,
                        provider: None,
                        model: None,
                        project_id: None,
                        created_at: now,
                        updated_at: now,
                        wake_mode: WakeMode::Resume,
                        wake_session_id: Some(seat),
                    },
                )?;
            }
            GoneWakeEscalation::Manager {
                project_id,
                seat,
                escalation_wake_id,
                created,
            }
        };
        tx.commit()?;
        Ok(escalation)
    }

    /// Whether `session` is a manager seat of its project: the current seat
    /// or a rotation predecessor of it (#6580). A wake to it belongs to the
    /// node's current holder, never to the operator.
    pub fn is_manager_seat_or_predecessor(&self, session: Uuid) -> Result<bool> {
        let Some(project) = self
            .get_session(session)?
            .and_then(|session| session.project_id)
        else {
            return Ok(false);
        };
        if self
            .get_harness_manager_notice_config(project)?
            .is_some_and(|config| config.current_session_id == Some(session))
        {
            return Ok(true);
        }
        Ok(self.project_manager_seat_now(session)?.is_some())
    }

    /// #6580: an escalation wake whose target is a retired manager seat is
    /// handed to the manager node's current seat as one ordinary `Resume`
    /// wake; `None` when the target has no distinct live current seat (the
    /// operator to-do then keeps the facts).
    fn rehome_undelivered_escalation(
        &self,
        job: &ScheduledJob,
        original_wake_id: Uuid,
        refusal: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<GoneWakeEscalation>> {
        let Some(target) = job.wake_session_id else {
            return Ok(None);
        };
        let Some(seat) = self.project_manager_seat_now(target)? else {
            return Ok(None);
        };
        if seat == target
            || !self
                .get_session(seat)?
                .is_some_and(|session| session.status != SessionStatus::Deleted)
        {
            return Ok(None);
        }
        let rehomed_wake_id = rehomed_wake_id(original_wake_id, seat);
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let created = get_scheduled_job_conn(&tx, &rehomed_wake_id)?.is_none();
        if created {
            insert_scheduled_job_conn(
                &tx,
                &ScheduledJob {
                    id: rehomed_wake_id,
                    name: format!("{REHOMED_PREFIX}{original_wake_id}:{seat}"),
                    message: clip(
                        &format!(
                            "[wake-escalation-rehomed] escalation wake {} for original wake \
                             {original_wake_id} could not be delivered to {target}, a manager \
                             seat that has since rotated ({refusal}). You are that manager \
                             node's current seat: inspect the preserved head it names, then \
                             relaunch or dismiss. Nothing here needs the operator. \
                             Escalation message:\n{}",
                            job.id, job.message
                        ),
                        8000,
                    ),
                    schedule: ScheduleSpec {
                        recurrence: Recurrence::Once,
                        anchor: now,
                    },
                    last_fired_at: None,
                    next_fire_at: now,
                    enabled: true,
                    working_dir: None,
                    provider: None,
                    model: None,
                    project_id: None,
                    created_at: now,
                    updated_at: now,
                    wake_mode: WakeMode::Resume,
                    wake_session_id: Some(seat),
                },
            )?;
        }
        tx.commit()?;
        Ok(Some(GoneWakeEscalation::Rehomed {
            original_wake_id,
            seat,
            rehomed_wake_id,
            created,
        }))
    }

    /// One terminal operator-scope notice, keyed by the retained payload row.
    fn gone_wake_operator_todo(
        &self,
        job: &ScheduledJob,
        facts: &str,
        project: Option<Uuid>,
        original_wake_id: Option<Uuid>,
    ) -> Result<GoneWakeEscalation> {
        let write = self.operator_todo_system_notice(
            &format!("gone-wake:{}", job.id),
            project,
            &if original_wake_id.is_some() {
                format!("Undelivered escalation wake {}", job.id)
            } else {
                format!("Undelivered result wake {} (target gone)", job.id)
            },
            &clip(
                &format!(
                    "Full payload retained in scheduled_jobs.message for wake {}. \
                     {facts}. Inspect the retained outcome and close this item with evidence.",
                    job.id
                ),
                2000,
            ),
            TODO_PRIORITY,
        )?;
        Ok(if let Some(original_wake_id) = original_wake_id {
            GoneWakeEscalation::EscalationUndelivered {
                original_wake_id,
                todo_id: write.todo.id,
                created: write.created,
            }
        } else {
            GoneWakeEscalation::OperatorTodo {
                todo_id: write.todo.id,
                project_id: write.todo.project_id,
                created: write.created,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::agent_jobs::NewAgentJob;
    use crate::store::manager_coordinator::tests::fixture;
    use rsi_common::agent_jobs::{
        AgentJobResultV1, BuildCommand, BuildJobParams, JobParams, JobState, JobWake,
    };
    use rsi_common::harness_manager::HarnessManagerConfigV1;
    use rsi_common::rolling_queue::{
        RollingQueueBinding, RollingQueueEntryState, RollingQueueOutcome,
    };
    use rsi_common::types::{Session, SessionStatus};

    use crate::store::rolling_queue::NewQueueEntry;

    fn store() -> Store {
        Store::open_in_memory().expect("in-memory store")
    }

    fn escalations(store: &Store) -> Vec<ScheduledJob> {
        store
            .list_scheduled_jobs()
            .unwrap()
            .into_iter()
            .filter(|job| job.name.starts_with("gone-wake-escalation:"))
            .collect()
    }

    /// Settle a failed build job owned by `owner` with a wake; returns the
    /// job id and the owner's wake row.
    fn failed_job_wake(store: &Store, owner: Uuid, project: Option<Uuid>) -> (Uuid, ScheduledJob) {
        let id = Uuid::new_v4();
        let new = NewAgentJob {
            id,
            owner_session_id: owner,
            project_id: project,
            name: Some("check".into()),
            params: JobParams::Build(BuildJobParams {
                release_members: Vec::new(),
                command: BuildCommand::Check,
                package: None,
                workspace: true,
                all_targets: false,
                release: false,
                no_default_features: false,
                features: Vec::new(),
                shards: Vec::new(),
                bins: Vec::new(),
                cpu_quota_percent: None,
                sha: None,
            }),
            cwd: "/tmp/sandbox".into(),
            unit_name: format!("seed-job-{id}"),
            log_path: format!("/tmp/jobs/{id}.log"),
            status_path: format!("/tmp/jobs/{id}.status"),
            idempotency_key: None,
            wake: JobWake::Owner,
        };
        store.insert_agent_job(&new, Utc::now()).unwrap();
        let result = AgentJobResultV1 {
            exit_code: Some(101),
            ..AgentJobResultV1::default()
        };
        let wake = store
            .settle_agent_job(id, JobState::Failed, &result, true, Utc::now())
            .unwrap()
            .expect("a failed job with wake writes its owner wake");
        (id, store.get_scheduled_job(&wake).unwrap().unwrap())
    }

    fn refused_landing_wake(store: &Store, source: Uuid, project: Uuid) -> (Uuid, ScheduledJob) {
        let (entry, _) = store
            .enqueue_rolling_queue_source(
                &NewQueueEntry {
                    project_id: Some(project),
                    repo_path: "/tmp/repo".into(),
                    source_commit: "a".repeat(40),
                    source_session_id: source,
                    owner_epic_id: None,
                    binding: RollingQueueBinding::Unbound,
                    work_key: None,
                    migration_version: None,
                    hot_files: Vec::new(),
                    test_filters: Vec::new(),
                    fixes_tests: Vec::new(),
                    idempotency_key: "gone-target".into(),
                },
                Utc::now(),
            )
            .unwrap();
        store
            .claim_next_rolling_queue_entry(Utc::now())
            .unwrap()
            .unwrap();
        store
            .settle_rolling_queue_entry(
                entry.id,
                RollingQueueEntryState::Refused,
                &RollingQueueOutcome {
                    refusal: Some("gate_failed".into()),
                    ..RollingQueueOutcome::default()
                },
                Utc::now(),
            )
            .unwrap()
            .unwrap();
        let wake = store
            .list_scheduled_jobs()
            .unwrap()
            .into_iter()
            .find(|job| job.name.starts_with("merge-queue-"))
            .expect("the refusal writes a wake");
        (entry.id, wake)
    }

    fn assert_escalated_to(
        store: &Store,
        seat: Uuid,
        wake: &ScheduledJob,
        target: Uuid,
        producer: Uuid,
    ) {
        let all = escalations(store);
        assert_eq!(all.len(), 1, "exactly one durable escalation");
        let escalation = &all[0];
        assert_eq!(escalation.wake_session_id, Some(seat));
        assert_ne!(escalation.wake_session_id, Some(target));
        assert!(escalation.enabled, "the escalation is armed for the seat");
        for fact in [
            wake.id.to_string(),
            target.to_string(),
            producer.to_string(),
            "Session not found".to_string(),
        ] {
            assert!(
                escalation.message.contains(&fact),
                "escalation names {fact}: {}",
                escalation.message
            );
        }
        assert!(
            escalation.message.contains(&wake.message),
            "the original outcome rides along"
        );
    }

    fn refusal(target: Uuid) -> String {
        crate::error::DaemonError::SessionNotFound(target).to_string()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn failed_job_wake_for_a_deleted_owner_escalates_once_to_the_current_manager() {
        let store = store();
        let (config, lead) = fixture(&store, Default::default());
        let seat = config.current_session_id.unwrap();
        let mut owner: Session = lead.clone();
        owner.id = Uuid::new_v4();
        store.insert_session(&owner).unwrap();
        let (job_id, wake) = failed_job_wake(&store, owner.id, Some(config.project_id));
        store.purge_session(owner.id).unwrap();
        assert!(store.get_session(owner.id).unwrap().is_none());

        let text = refusal(owner.id);
        let first = store
            .escalate_gone_wake_target(&wake, &text, Utc::now())
            .unwrap();
        assert!(matches!(
            first,
            GoneWakeEscalation::Manager { seat: s, created: true, .. } if s == seat
        ));
        // Repeated fire and scheduler restart: the same original row again.
        for _ in 0..2 {
            let again = store
                .escalate_gone_wake_target(&wake, &text, Utc::now())
                .unwrap();
            assert!(matches!(
                again,
                GoneWakeEscalation::Manager { created: false, .. }
            ));
        }
        assert_escalated_to(&store, seat, &wake, owner.id, job_id);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn refused_landing_wake_for_a_removed_source_escalates_once_to_the_current_manager() {
        let store = store();
        let (config, lead) = fixture(&store, Default::default());
        let seat = config.current_session_id.unwrap();
        let mut source: Session = lead.clone();
        source.id = Uuid::new_v4();
        store.insert_session(&source).unwrap();
        let (entry_id, wake) = refused_landing_wake(&store, source.id, config.project_id);
        assert_eq!(wake.wake_session_id, Some(source.id));
        store.purge_session(source.id).unwrap();

        let text = refusal(source.id);
        for _ in 0..3 {
            store
                .escalate_gone_wake_target(&wake, &text, Utc::now())
                .unwrap();
        }
        assert_escalated_to(&store, seat, &wake, source.id, entry_id);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn ordinary_gone_target_wake_resolves_the_project_from_the_wake_row() {
        let store = store();
        let (config, _) = fixture(&store, Default::default());
        let seat = config.current_session_id.unwrap();
        let target = Uuid::new_v4();
        let wake = ScheduledJob {
            id: Uuid::new_v4(),
            name: "plain-wake".into(),
            message: "check the deploy".into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: Utc::now(),
            },
            last_fired_at: None,
            next_fire_at: Utc::now(),
            enabled: true,
            working_dir: None,
            provider: None,
            model: None,
            project_id: Some(config.project_id),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(target),
        };
        store.insert_scheduled_job(&wake).unwrap();
        let text = refusal(target);
        store
            .escalate_gone_wake_target(&wake, &text, Utc::now())
            .unwrap();
        store
            .escalate_gone_wake_target(&wake, &text, Utc::now())
            .unwrap();
        let all = escalations(&store);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].wake_session_id, Some(seat));
        assert!(all[0].message.contains(&wake.id.to_string()));
        assert!(all[0].message.contains(&target.to_string()));
        assert!(all[0].message.contains("check the deploy"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn no_resolvable_manager_retains_one_operator_todo() {
        let store = store();
        let target = Uuid::new_v4();
        let (job_id, wake) = failed_job_wake(&store, target, None);
        let text = refusal(target);
        let first = store
            .escalate_gone_wake_target(&wake, &text, Utc::now())
            .unwrap();
        let GoneWakeEscalation::OperatorTodo {
            todo_id,
            created: true,
            ..
        } = first
        else {
            panic!("no manager resolves, so the operator list holds the notice: {first:?}");
        };
        let again = store
            .escalate_gone_wake_target(&wake, &text, Utc::now())
            .unwrap();
        assert!(matches!(
            again,
            GoneWakeEscalation::OperatorTodo { created: false, todo_id: id, .. } if id == todo_id
        ));
        assert!(escalations(&store).is_empty(), "no seat wake is invented");
        let todo = store.operator_todo_by_id(todo_id).unwrap().unwrap();
        for fact in [wake.id.to_string(), target.to_string(), job_id.to_string()] {
            assert!(todo.how.contains(&fact), "todo names {fact}: {}", todo.how);
        }
        assert!(todo.how.contains("Session not found"));
        assert_eq!(store.operator_todo_list(None).unwrap().open.len(), 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_deleted_manager_seat_falls_back_to_the_operator_todo() {
        let store = store();
        let (config, _) = fixture(&store, Default::default());
        let seat = config.current_session_id.unwrap();
        let target = Uuid::new_v4();
        let (_, wake) = failed_job_wake(&store, target, Some(config.project_id));
        store
            .update_session_status(seat, SessionStatus::Deleted)
            .unwrap();
        let outcome = store
            .escalate_gone_wake_target(&wake, &refusal(target), Utc::now())
            .unwrap();
        assert!(matches!(
            outcome,
            GoneWakeEscalation::OperatorTodo { project_id: Some(p), .. } if p == config.project_id
        ));
        assert!(escalations(&store).is_empty());
    }

    /// The generated escalation wake for `original`, armed for `seat`.
    fn escalation_wake_for(original: Uuid, seat: Uuid, project: Uuid) -> ScheduledJob {
        let now = Utc::now();
        ScheduledJob {
            id: gone_wake_escalation_id(original),
            name: format!("gone-wake-escalation:{original}"),
            message: format!("[wake-escalation] original {original}; preserved head 55a428849b"),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: now,
            },
            last_fired_at: None,
            next_fire_at: now,
            enabled: true,
            working_dir: None,
            provider: None,
            model: None,
            project_id: Some(project),
            created_at: now,
            updated_at: now,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(seat),
        }
    }

    /// Rotate the appointment's seat: `config`'s current seat is archived and
    /// a published successor becomes the current seat. Returns the successor.
    fn rotate_manager_seat(store: &Store, config: &HarnessManagerConfigV1) -> Uuid {
        let predecessor_id = config.current_session_id.unwrap();
        let successor = Uuid::new_v4();
        let predecessor = store.get_session(predecessor_id).unwrap().unwrap();
        store
            .update_session_status(predecessor_id, SessionStatus::Archived)
            .unwrap();
        let mut next = predecessor;
        next.id = successor;
        next.continued_from = Some(predecessor_id);
        next.rotation_depth += 1;
        next.status = SessionStatus::Running;
        store.insert_session(&next).unwrap();
        assert!(
            store
                .record_harness_manager_rotation(predecessor_id, successor)
                .unwrap()
        );
        successor
    }

    /// #6580: an undelivered escalation addressed to a retired PM seat goes to
    /// the node's current seat, never to an operator-scope to-do.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_escalation_for_a_retired_pm_seat_goes_to_the_successor_seat_6580() {
        let store = store();
        let (config, _) = fixture(&store, Default::default());
        let retired = config.current_session_id.unwrap();
        let successor = rotate_manager_seat(&store, &config);
        assert!(store.is_manager_seat_or_predecessor(retired).unwrap());
        let original = Uuid::new_v4();
        let escalation = escalation_wake_for(original, retired, config.project_id);
        store.insert_scheduled_job(&escalation).unwrap();

        let outcome = store
            .escalate_undelivered_wake(
                &escalation,
                "wake_recoverable: sandbox_custody:ownership_missing",
                Utc::now(),
            )
            .unwrap();

        let GoneWakeEscalation::Rehomed {
            seat,
            rehomed_wake_id,
            created: true,
            ..
        } = outcome
        else {
            panic!("a retired seat's escalation is re-homed: {outcome:?}");
        };
        assert_eq!(seat, successor);
        let wake = store.get_scheduled_job(&rehomed_wake_id).unwrap().unwrap();
        assert_eq!(wake.wake_session_id, Some(successor));
        assert_eq!(wake.wake_mode, WakeMode::Resume);
        assert!(wake.enabled);
        assert!(wake.message.contains(&escalation.id.to_string()));
        assert!(wake.message.contains(&original.to_string()));
        assert!(wake.message.contains("55a428849b"));
        assert_eq!(generated_gone_wake_original(&wake), Some(original));
        assert_eq!(store.operator_todo_list(None).unwrap().open.len(), 0);
    }

    /// #6580: a replay, a scheduler restart or a second fire for the same
    /// original wake and seat yields one item.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn repeats_for_one_original_wake_collapse_into_one_rehomed_wake_6580() {
        let store = store();
        let (config, _) = fixture(&store, Default::default());
        let retired = config.current_session_id.unwrap();
        let successor = rotate_manager_seat(&store, &config);
        let original = Uuid::new_v4();
        let escalation = escalation_wake_for(original, retired, config.project_id);
        let mut created = Vec::new();
        for _ in 0..3 {
            let outcome = store
                .escalate_undelivered_wake(&escalation, "ownership_missing", Utc::now())
                .unwrap();
            let GoneWakeEscalation::Rehomed {
                created: fresh,
                seat,
                ..
            } = outcome
            else {
                panic!("re-homed: {outcome:?}");
            };
            assert_eq!(seat, successor);
            created.push(fresh);
        }
        assert_eq!(created, [true, false, false]);
        let rehomed: Vec<_> = store
            .list_scheduled_jobs()
            .unwrap()
            .into_iter()
            .filter(|job| {
                job.name
                    .starts_with(&format!("{REHOMED_PREFIX}{original}:"))
            })
            .collect();
        assert_eq!(rehomed.len(), 1);
        assert_eq!(rehomed[0].wake_session_id, Some(successor));
        assert_eq!(store.operator_todo_list(None).unwrap().open.len(), 0);
    }

    /// #6580: a re-homed wake that itself fails delivery to a seat that has
    /// since rotated again moves to the newest seat; one that fails at the
    /// current seat keeps the terminal operator notice (nothing else can own it).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_rehomed_wake_follows_a_further_rotation_then_ends_at_the_operator_notice_6580() {
        let store = store();
        let (config, _) = fixture(&store, Default::default());
        let first = config.current_session_id.unwrap();
        let second = rotate_manager_seat(&store, &config);
        let original = Uuid::new_v4();
        let escalation = escalation_wake_for(original, first, config.project_id);
        let GoneWakeEscalation::Rehomed {
            rehomed_wake_id: second_wake_id,
            ..
        } = store
            .escalate_undelivered_wake(&escalation, "ownership_missing", Utc::now())
            .unwrap()
        else {
            panic!("re-homed to the second seat");
        };
        let mut second_config = config.clone();
        second_config.current_session_id = Some(second);
        let third = rotate_manager_seat(&store, &second_config);
        let mut rehomed = store.get_scheduled_job(&second_wake_id).unwrap().unwrap();
        // Delivery failed at the seat it was homed to, whatever a rotation did
        // to the stored target meanwhile.
        rehomed.wake_session_id = Some(second);
        let outcome = store
            .escalate_undelivered_wake(&rehomed, "ownership_missing", Utc::now())
            .unwrap();
        assert!(
            matches!(
                outcome,
                GoneWakeEscalation::Rehomed { seat, created: true, .. } if seat == third
            ),
            "{outcome:?}"
        );
        // At the current seat nothing is left to re-home to.
        let last = store
            .get_scheduled_job(&rehomed_wake_id(original, third))
            .unwrap()
            .unwrap();
        let end = store
            .escalate_undelivered_wake(&last, "ownership_missing", Utc::now())
            .unwrap();
        assert!(matches!(
            end,
            GoneWakeEscalation::EscalationUndelivered { created: true, .. }
        ));
        assert_eq!(store.operator_todo_list(None).unwrap().open.len(), 1);
    }

    /// #6580: only manager seats are re-homed; a worker target keeps today's
    /// operator notice.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_escalation_for_a_non_manager_target_keeps_the_operator_notice_6580() {
        let store = store();
        let (config, lead) = fixture(&store, Default::default());
        let mut worker: Session = lead.clone();
        worker.id = Uuid::new_v4();
        store.insert_session(&worker).unwrap();
        assert!(!store.is_manager_seat_or_predecessor(worker.id).unwrap());
        let escalation = escalation_wake_for(Uuid::new_v4(), worker.id, config.project_id);
        let outcome = store
            .escalate_undelivered_wake(&escalation, "ownership_missing", Utc::now())
            .unwrap();
        assert!(matches!(
            outcome,
            GoneWakeEscalation::EscalationUndelivered { created: true, .. }
        ));
        assert_eq!(store.operator_todo_list(None).unwrap().open.len(), 1);
    }
}
