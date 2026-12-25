use super::Store;
use crate::error::{DaemonError, Result};
use crate::satellite_report_intake::SatelliteReportIntakeStore;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rsi_common::agent_deploy::DeployState;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::satellite_dispatch::{
    SATELLITE_REPORT_MAX_PER_FETCH, SATELLITE_REPORT_NOT_AUTHORIZED,
    SATELLITE_REPORT_REASON_SATELLITE_RESTARTED, SATELLITE_REPORT_RETAINED_MAX_PER_PEER,
    SatelliteFetchReportsReplyV1, SatelliteReportKindV1, SatelliteReportOutcomeV1,
    SatelliteReportStatusV1, SatelliteReportVerdictV1,
};
use rsid_store::store::harness_manager_v2::{now, refused};
use rsid_store::store::parse_timestamp;
use rsid_store::store::satellite_report_outbox::{ReportFailure, ReportFailureState};
use rsid_store::store::satellite_reports::{
    SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT, SATELLITE_REPORT_NOTICE_SUBJECT,
};
use rsid_store::store::satellite_scope::InboundScope;
use rusqlite::{Transaction, TransactionBehavior, params};
use serde_json::json;
use uuid::Uuid;

/// What a failure notice tells its reader. It carries an id and a typed
/// reason, never the report text, and grants no authority.
pub(crate) const SATELLITE_REPORT_FAILURE_LABEL: &str = "SATELLITE REPORT NOT RECORDED BY THE HUB: informational only. It names a report id and a typed reason, carries no authority and is not an operator instruction. Check the hub before you re-send; a report already recorded there must not be sent twice.";
/// Failure notices recorded per round, so one round stays bounded.
const FAILURE_PAGE: usize = 16;
/// Obligations looked at per pass (more than the outbox can hold open, so live
/// deliveries never crowd out the owed ones).
const OWED_SCAN_MAX: i64 = 128;
/// How far back a retired, never-retrieved report is still re-homed.
const ADOPT_MAX_AGE_DAYS: i64 = 14;
/// Reports re-homed per pull round and peer.
const ADOPT_PAGE: usize = 16;

/// Local diagnostics of the satellite's inbound hub link. The installation
/// ids come from operator pairing, never from a report payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubReportLinkStatus {
    pub hub_installations: Vec<Uuid>,
    pub reports: SatelliteReportStatusV1,
}

const KEEP_HELD_SQL: &str = "UPDATE satellite_report_obligations SET held_reason=?2
     WHERE report_id=?1 AND held_reason IS NULL
       AND NOT EXISTS (SELECT 1 FROM harness_manager_notices
                       WHERE kind='ledger_change' AND subject_id=?4 AND subject_version=?3)";
const KEEP_REFUSED_SQL: &str = "UPDATE satellite_report_obligations SET refusal_reason=?2
     WHERE report_id=?1 AND refusal_reason IS NULL
       AND NOT EXISTS (SELECT 1 FROM harness_manager_notices
                       WHERE kind='ledger_change' AND subject_id=?4 AND subject_version=?3)";
const KEEP_UNDELIVERED_SQL: &str = "UPDATE satellite_report_obligations SET undelivered_reason=?2
     WHERE report_id=?1 AND undelivered_reason IS NULL
       AND NOT EXISTS (SELECT 1 FROM harness_manager_notices
                       WHERE kind='ledger_change' AND subject_id=?4 AND subject_version=?3)";
const CLEAR_HELD_SQL: &str =
    "UPDATE satellite_report_obligations SET held_reason=NULL WHERE report_id=?1";
const CLEAR_REFUSED_SQL: &str =
    "UPDATE satellite_report_obligations SET refusal_reason=NULL WHERE report_id=?1";
const CLEAR_UNDELIVERED_SQL: &str =
    "UPDATE satellite_report_obligations SET undelivered_reason=NULL WHERE report_id=?1";

/// One durable obligation row: the delivery state plus the typed failures
/// still owed to a seat.
pub(crate) struct OwedObligation {
    report_id: Uuid,
    project: Option<Uuid>,
    kind: SatelliteReportKindV1,
    queued_at: DateTime<Utc>,
    held: Option<String>,
    refused: Option<String>,
    undelivered: Option<String>,
    /// Not acknowledged (and not reported lost) yet.
    open: bool,
}

impl OwedObligation {
    fn failure(&self, state: ReportFailureState, reason: &str) -> ReportFailure {
        ReportFailure {
            report_id: self.report_id,
            kind: self.kind,
            state,
            reason: reason.to_string(),
            queued_at: self.queued_at,
            project: self.project,
        }
    }

    fn owed_failures(&self) -> Vec<ReportFailure> {
        [
            (ReportFailureState::Held, &self.held),
            (ReportFailureState::Refused, &self.refused),
            (ReportFailureState::Undelivered, &self.undelivered),
        ]
        .into_iter()
        .filter_map(|(state, reason)| Some(self.failure(state, reason.as_deref()?)))
        .collect()
    }
}

// #1549: the deploy stages from std::fs::canonicalize of the hub's path, so compare that form on both sides.
fn canonical_binaries_dir(dir: &str) -> std::borrow::Cow<'_, str> {
    std::fs::canonicalize(dir)
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .map_or(std::borrow::Cow::Borrowed(dir), std::borrow::Cow::Owned)
}

fn not_authorized() -> DaemonError {
    DaemonError::PolicyDenied(SATELLITE_REPORT_NOT_AUTHORIZED.into())
}

#[rsid_store_ext::store_ext(SatelliteReportDeliveryStore)]
impl Store {
    /// Satellite side. Settles what the hub acknowledged (with the hub's
    /// verdicts for held and refused reports), then hands over the oldest
    /// un-acknowledged reports. Only an allowlisted hub installation.
    ///
    /// # Errors
    /// `satellite_report_not_authorized` for any other hub installation.
    pub fn take_hub_reports(
        &self,
        hub_installation_id: Uuid,
        acked: &[Uuid],
        outcomes: &[SatelliteReportOutcomeV1],
    ) -> Result<SatelliteFetchReportsReplyV1> {
        self.take_hub_reports_at(hub_installation_id, acked, outcomes, Utc::now())
    }

    pub(crate) fn take_hub_reports_at(
        &self,
        hub_installation_id: Uuid,
        acked: &[Uuid],
        outcomes: &[SatelliteReportOutcomeV1],
        now: DateTime<Utc>,
    ) -> Result<SatelliteFetchReportsReplyV1> {
        let policy = self.satellite_inbound_policy()?;
        if !policy
            .allowed_hub_installations
            .iter()
            .any(|id| id.0 == hub_installation_id)
        {
            return Err(not_authorized());
        }
        // #2453: the hub's held and refused verdicts become durable owed
        // failures BEFORE anything settles, for every report id on the wire
        // (a replayed acknowledgement, a restart before the verdict arrived).
        // A delivery acknowledgement only closes the delivery; an owed failure
        // is cleared solely by its recorded notice. A store error fails the
        // pull, so the hub (which keeps its acknowledgements until a pull
        // succeeds) sends the same verdicts again.
        self.keep_hub_verdicts(outcomes)?;
        // A trusted success acknowledgement settles delivery BEFORE restart loss
        // is derived, so a report the hub just recorded is never reported lost.
        // This closes only the delivery: owed failures stay until noticed.
        self.settle_report_obligations(acked, now)?;
        self.emit_owed_failures(false)?;
        let reports = self.hub_reports.borrow_mut().pull(
            now,
            acked,
            outcomes,
            SATELLITE_REPORT_MAX_PER_FETCH,
        );
        Ok(SatelliteFetchReportsReplyV1 { reports })
    }

    /// Satellite side, run on the daemon tick: keep the reports this process
    /// sees past the no-pull deadline as owed failures, then record every owed
    /// failure that has an authorized seat (a held or refused verdict that met
    /// no seat, a report lost to a restart). Returns how many were recorded.
    ///
    /// # Errors
    /// A persistence error; the failures stay owed and the next tick retries.
    pub fn sweep_hub_report_failures(&self) -> Result<usize> {
        self.sweep_hub_report_failures_at(Utc::now())
    }

    pub(crate) fn sweep_hub_report_failures_at(&self, now: DateTime<Utc>) -> Result<usize> {
        let observed = self.hub_reports.borrow().undelivered_observations(now);
        if !observed.is_empty() {
            let local = self.satellite_installation_id()?;
            for (report_id, reason) in &observed {
                self.keep_report_failure(
                    local,
                    *report_id,
                    ReportFailureState::Undelivered,
                    reason,
                )?;
            }
        }
        let awaiting_first_pull = self.hub_reports.borrow_mut().awaiting_first_pull(now);
        self.emit_owed_failures(awaiting_first_pull)
    }

    // #1542: the hub's own live deploy of the reported SHA and directory settles that DEPLOY-READY before its restart.
    /// # Errors
    /// A persistence error.
    pub fn settle_deploy_ready_for_hub_deploy(
        &self,
        state: DeployState,
        sha: &str,
        binaries_dir: &str,
        now: DateTime<Utc>,
    ) -> Result<usize> {
        if matches!(state, DeployState::Failed | DeployState::TimedOut) {
            return Ok(0);
        }
        let requested = canonical_binaries_dir(binaries_dir);
        let report_ids = self
            .hub_reports
            .borrow()
            .pending_deploy_ready_for(sha, |dir| canonical_binaries_dir(dir) == requested);
        if report_ids.is_empty() {
            return Ok(0);
        }
        self.settle_report_obligations(&report_ids, now)?;
        self.hub_reports
            .borrow_mut()
            .settle_delivered(&report_ids, now);
        Ok(report_ids.len())
    }

    /// Keep each wire verdict on its report's open obligation.
    fn keep_hub_verdicts(&self, outcomes: &[SatelliteReportOutcomeV1]) -> Result<()> {
        if outcomes.is_empty() {
            return Ok(());
        }
        let local = self.satellite_installation_id()?;
        for outcome in outcomes {
            let state = match outcome.verdict {
                SatelliteReportVerdictV1::Held => ReportFailureState::Held,
                SatelliteReportVerdictV1::Refused => ReportFailureState::Refused,
            };
            self.keep_report_failure(local, outcome.report_id, state, &outcome.reason)?;
        }
        Ok(())
    }

    /// Keep one typed failure as owed unless its notice already exists (a
    /// repeated hold or a replayed verdict is not owed twice). A report id this
    /// satellite never queued matches no row and changes nothing.
    fn keep_report_failure(
        &self,
        local: Uuid,
        report_id: Uuid,
        state: ReportFailureState,
        reason: &str,
    ) -> Result<()> {
        let sql = match state {
            ReportFailureState::Held => KEEP_HELD_SQL,
            ReportFailureState::Refused => KEEP_REFUSED_SQL,
            ReportFailureState::Undelivered => KEEP_UNDELIVERED_SQL,
        };
        self.conn.execute(
            sql,
            params![
                report_id.to_string(),
                reason,
                format!("{local}:{report_id}:{}", state.label()),
                SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT,
            ],
        )?;
        Ok(())
    }

    /// The failure's notice is durable: it is no longer owed.
    fn clear_owed_failure(&self, report_id: Uuid, state: ReportFailureState) -> Result<()> {
        let sql = match state {
            ReportFailureState::Held => CLEAR_HELD_SQL,
            ReportFailureState::Refused => CLEAR_REFUSED_SQL,
            ReportFailureState::Undelivered => CLEAR_UNDELIVERED_SQL,
        };
        self.conn.execute(sql, params![report_id.to_string()])?;
        Ok(())
    }

    /// Close the durable delivery obligations of reports the hub acknowledged
    /// or whose loss was reported. This never clears an owed failure.
    fn settle_report_obligations(&self, report_ids: &[Uuid], now: DateTime<Utc>) -> Result<()> {
        let settled_at = now.to_rfc3339_opts(SecondsFormat::Nanos, true);
        for id in report_ids {
            self.conn.execute(
                "UPDATE satellite_report_obligations SET settled_at=?2
                 WHERE report_id=?1 AND settled_at IS NULL",
                params![id.to_string(), settled_at],
            )?;
        }
        Ok(())
    }

    /// The obligations to look at, owed failures and open deliveries, least
    /// recently attempted first so a prefix that cannot be routed cannot starve
    /// the rest.
    fn owed_obligations(&self) -> Result<Vec<OwedObligation>> {
        let mut statement = self.conn.prepare(
            "SELECT report_id,project_id,kind,queued_at,held_reason,refusal_reason,
                    undelivered_reason,settled_at IS NULL
             FROM satellite_report_obligations
             WHERE held_reason IS NOT NULL OR refusal_reason IS NOT NULL
                OR undelivered_reason IS NOT NULL OR settled_at IS NULL
             ORDER BY attempted_at IS NOT NULL, attempted_at, queued_at LIMIT ?1",
        )?;
        let rows = statement
            .query_map([OWED_SCAN_MAX], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, bool>(7)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        let mut owed = Vec::with_capacity(rows.len());
        for (report, project, kind, queued_at, held, refusal, undelivered, open) in rows {
            owed.push(OwedObligation {
                report_id: Uuid::parse_str(&report)
                    .map_err(|_| refused("manager_invalid_stored_identity"))?,
                project: project
                    .map(|value| Uuid::parse_str(&value))
                    .transpose()
                    .map_err(|_| refused("manager_invalid_stored_identity"))?,
                kind: serde_json::from_value(serde_json::Value::String(kind))?,
                queued_at: parse_timestamp(&queued_at).map_err(DaemonError::Store)?,
                held,
                refused: refusal,
                undelivered,
                open,
            });
        }
        Ok(owed)
    }

    /// Record the owed failures as notices for the current authorized seat of
    /// each report's project and clear what is recorded. A failure with no
    /// authorized seat stays owed; when the scan is full its row moves to the
    /// back so the next pass reaches the rest. A report this process no longer
    /// holds and that nothing acknowledged was queued before a restart: it may
    /// or may not be at the hub, so it is an `undelivered` failure with the
    /// typed restart reason (its text is gone and is never replayed).
    fn emit_owed_failures(&self, awaiting_first_pull: bool) -> Result<usize> {
        let owed = self.owed_obligations()?;
        if owed.is_empty() {
            return Ok(0);
        }
        let scope = self.inbound_scope()?;
        if scope.policy.allowed_hub_installations.is_empty() {
            return Ok(0);
        }
        let local = self.satellite_installation_id()?;
        let full = i64::try_from(owed.len()).unwrap_or(i64::MAX) >= OWED_SCAN_MAX;
        let mut recorded = 0;
        for obligation in owed {
            if recorded >= FAILURE_PAGE {
                break;
            }
            let tracked = self.hub_reports.borrow().tracks(obligation.report_id);
            let mut failures = obligation.owed_failures();
            let lost = failures.is_empty() && obligation.open && !tracked;
            // #1549: any kind's ack can follow the restart on the hub's next pull, so hold every restart loss for it.
            if lost && awaiting_first_pull {
                continue;
            }
            if lost {
                failures.push(obligation.failure(
                    ReportFailureState::Undelivered,
                    SATELLITE_REPORT_REASON_SATELLITE_RESTARTED,
                ));
            }
            if failures.is_empty() {
                continue;
            }
            let Some(config) = self.report_failure_target(&scope, obligation.project)? else {
                if full {
                    self.conn.execute(
                        "UPDATE satellite_report_obligations SET attempted_at=?2
                         WHERE report_id=?1",
                        params![obligation.report_id.to_string(), now()],
                    )?;
                }
                continue;
            };
            for failure in &failures {
                if recorded >= FAILURE_PAGE {
                    break;
                }
                if !self.record_report_failure(&config, local, failure)? {
                    continue;
                }
                recorded += 1;
                if !lost {
                    self.clear_owed_failure(failure.report_id, failure.state)?;
                }
                // An undelivered notice for a report this process no longer
                // holds ends its delivery obligation: nothing will be sent.
                if failure.state == ReportFailureState::Undelivered && obligation.open && !tracked {
                    self.settle_report_obligations(&[failure.report_id], Utc::now())?;
                }
            }
        }
        Ok(recorded)
    }

    /// Is `config`'s current manager a live, authorized reporting seat of this
    /// satellite's scope? The one rule for recording a failure and re-homing one.
    fn report_seat_authorized(
        &self,
        scope: &InboundScope,
        config: &HarnessManagerConfigV1,
    ) -> Result<bool> {
        Ok(!scope.policy.allowed_hub_installations.is_empty()
            && self.report_manager_config_is_live(config)?
            && config
                .current_session_id
                .is_some_and(|seat| scope.is_seat(seat)))
    }

    /// The live, authorized manager that owns a failure. A report queued from a
    /// known `project` is owned only by that project's current manager while it
    /// is a seat of this satellite's scope: no other declared project inherits
    /// it, and it stays owed while the owner is unavailable. Only a report with
    /// no recorded project (queued by a session outside any project) goes to a
    /// declared scope project's authorized manager, the one remaining owner.
    fn report_failure_target(
        &self,
        scope: &InboundScope,
        project: Option<Uuid>,
    ) -> Result<Option<HarnessManagerConfigV1>> {
        let candidates: Vec<Uuid> = match project {
            Some(known) => vec![known],
            None => scope.policy.scope_projects.iter().map(|id| id.0).collect(),
        };
        for candidate in candidates {
            let Some(config) = self.get_harness_manager_notice_config(candidate)? else {
                continue;
            };
            if self.report_seat_authorized(scope, &config)? {
                return Ok(Some(config));
            }
        }
        Ok(None)
    }

    /// `true` when the failure is a durable notice (new or already there).
    fn record_report_failure(
        &self,
        config: &HarnessManagerConfigV1,
        local: Uuid,
        failure: &ReportFailure,
    ) -> Result<bool> {
        let version = format!("{local}:{}:{}", failure.report_id, failure.state.label());
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let seen: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE kind='ledger_change' AND subject_id=?1 AND subject_version=?2)",
            params![SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT, version],
            |row| row.get(0),
        )?;
        if seen {
            return Ok(true);
        }
        let retained: i64 = self.conn.query_row(
            "SELECT count(*) FROM harness_manager_notices
             WHERE kind='ledger_change' AND subject_id=?1 AND substr(subject_version,1,36)=?2",
            params![SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT, local.to_string()],
            |row| row.get(0),
        )?;
        if retained >= SATELLITE_REPORT_RETAINED_MAX_PER_PEER {
            return Ok(false);
        }
        let (job_id, _, _) = self.manager_action_watch_identity(config);
        self.ensure_manager_action_watch(config, &version)?;
        let recorded_at = now();
        self.conn.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,
              state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',NULL,?4,'ledger_change',?6,?7,?8,?9,?9)",
            params![
                Uuid::new_v4().to_string(),
                job_id.to_string(),
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT,
                version,
                serde_json::to_string(&json!({
                    "record_kind": SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT,
                    "informational_only": true,
                    "label": SATELLITE_REPORT_FAILURE_LABEL,
                    "report_id": failure.report_id,
                    "report_kind": failure.kind.label(),
                    "failure": failure.state.label(),
                    "reason": failure.reason,
                    "queued_at": failure.queued_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
                }))?,
                recorded_at,
            ],
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(true)
    }

    /// Hub side: put the retired, never-retrieved reports of `peer_id` in
    /// front of the current manager of the project each was recorded for
    /// (never the peer's current route, #2330).
    ///
    /// A report is acknowledged to the satellite once recorded, but its notice
    /// is bound to the manager seat and scope version it was recorded for.
    /// When the operator or the portfolio manager re-appoints the project's
    /// manager, the old scope's notices are retired unretrieved (#1310) and
    /// the satellite will never resend them: without this a land request
    /// recorded for the old seat dies with it (#2242: 61 of 131 reports in
    /// two weeks). Each orphan becomes a fresh notice for the current seat
    /// (same report id, original timestamp, `carried_over` provenance), which
    /// arms the manager's wake like any new report. A report is re-homed only
    /// while it has no live notice, so this is idempotent and a report is
    /// never shown twice.
    ///
    /// # Errors
    /// A persistence error.
    pub fn adopt_orphaned_satellite_reports_for_peer(&self, peer_id: Uuid) -> Result<usize> {
        if self.report_peer(peer_id)?.is_none() {
            return Ok(0);
        }
        let projects = self.orphaned_report_projects(SATELLITE_REPORT_NOTICE_SUBJECT, peer_id)?;
        let mut adopted = 0;
        for project in projects {
            adopted += self.adopt_orphaned_notices_for_project(
                SATELLITE_REPORT_NOTICE_SUBJECT,
                peer_id,
                project,
            )?;
        }
        Ok(adopted)
    }

    /// The projects holding retired, never-retrieved notices of `subject`
    /// whose version starts with `prefix` (a peer on the hub, this satellite's
    /// installation for failures) and that have no live copy. Each orphan
    /// follows the project recorded on its own notice, never a current route
    /// (#2330).
    pub fn orphaned_report_projects(&self, subject: &str, prefix: Uuid) -> Result<Vec<Uuid>> {
        let cutoff = (Utc::now() - Duration::days(ADOPT_MAX_AGE_DAYS))
            .to_rfc3339_opts(SecondsFormat::Nanos, true);
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT n.project_id FROM harness_manager_notices n
             WHERE n.kind='ledger_change' AND n.subject_id=?1
               AND substr(n.subject_version,1,36)=?2
               AND n.retired_at IS NOT NULL AND n.retrieved_at IS NULL AND n.recorded_at>?3
               AND NOT EXISTS (SELECT 1 FROM harness_manager_notices live
                               WHERE live.kind='ledger_change' AND live.subject_id=?1
                                 AND live.subject_version=n.subject_version
                                 AND live.retired_at IS NULL)
             ORDER BY n.project_id",
        )?;
        let projects = statement
            .query_map(params![subject, prefix.to_string(), cutoff], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        projects
            .iter()
            .map(|project| {
                Uuid::parse_str(project).map_err(|_| refused("manager_invalid_stored_identity"))
            })
            .collect()
    }

    /// Re-home the orphaned `subject` notices (versions starting with
    /// `prefix`) recorded for `project_id` to that project's current live
    /// manager; nothing moves while it has none.
    pub fn adopt_orphaned_notices_for_project(
        &self,
        subject: &str,
        prefix: Uuid,
        project_id: Uuid,
    ) -> Result<usize> {
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(0);
        };
        if !self.report_manager_config_is_live(&config)? {
            return Ok(0);
        }
        let cutoff = (Utc::now() - Duration::days(ADOPT_MAX_AGE_DAYS))
            .to_rfc3339_opts(SecondsFormat::Nanos, true);
        let mut statement = self.conn.prepare(
            "SELECT n.subject_version,n.state_json,n.recorded_at,n.manager_session_id
             FROM harness_manager_notices n
             WHERE n.kind='ledger_change' AND n.subject_id=?1 AND n.project_id=?2
               AND substr(n.subject_version,1,36)=?3
               AND n.retired_at IS NOT NULL AND n.retrieved_at IS NULL AND n.recorded_at>?4
               AND NOT EXISTS (SELECT 1 FROM harness_manager_notices live
                               WHERE live.kind='ledger_change' AND live.subject_id=?1
                                 AND live.subject_version=n.subject_version
                                 AND live.retired_at IS NULL)
             ORDER BY n.sequence LIMIT ?5",
        )?;
        let mut orphans: Vec<(String, String, String, String)> = Vec::new();
        for row in statement.query_map(
            params![
                subject,
                project_id.to_string(),
                prefix.to_string(),
                cutoff,
                // Retired rows of one report (re-homed and retired again) are
                // collapsed below, so read a little past the page.
                i64::try_from(ADOPT_PAGE * 4).unwrap_or(64),
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )? {
            let row = row?;
            if !orphans.iter().any(|seen| seen.0 == row.0) && orphans.len() < ADOPT_PAGE {
                orphans.push(row);
            }
        }
        drop(statement);
        if orphans.is_empty() {
            return Ok(0);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let mut adopted = 0;
        for (version, state_json, recorded_at, from_manager) in &orphans {
            let mut state: serde_json::Value = serde_json::from_str(state_json)?;
            if let Some(object) = state.as_object_mut() {
                object.insert(
                    "carried_over".into(),
                    json!({
                        "from_manager_session_id": from_manager,
                        "original_recorded_at": recorded_at,
                    }),
                );
            }
            self.ensure_manager_action_watch(&config, version)?;
            // OR IGNORE: this seat's transport already holds (and retired) a
            // notice for the report; leave it be rather than fail every round.
            adopted += self.conn.execute(
                "INSERT OR IGNORE INTO harness_manager_notices
                 (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                  source_session_id,recipient_session_id,kind,subject_id,subject_version,
                  state_json,recorded_at,queued_at)
                 VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',NULL,?4,'ledger_change',?6,?7,?8,?9,?10)",
                params![
                    Uuid::new_v4().to_string(),
                    job_id.to_string(),
                    project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    subject,
                    version,
                    serde_json::to_string(&state)?,
                    recorded_at,
                    now(),
                ],
            )?;
        }
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(adopted)
    }

    /// Satellite side: re-home the failure notices a re-appointment retired
    /// unretrieved onto each project's current manager (see
    /// [`Self::adopt_orphaned_satellite_reports_for_peer`]).
    ///
    /// # Errors
    /// A persistence error.
    pub fn adopt_orphaned_report_failures(&self) -> Result<usize> {
        // The same authorization as recording: a retired notice stays owed
        // (retired, unretrieved) while the satellite's scope or hub allowlist
        // leaves no authorized seat, and is re-homed when one returns.
        let scope = self.inbound_scope()?;
        if scope.policy.allowed_hub_installations.is_empty() {
            return Ok(0);
        }
        let local = self.satellite_installation_id()?;
        let mut adopted = 0;
        for project in
            self.orphaned_report_projects(SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT, local)?
        {
            let Some(config) = self.get_harness_manager_notice_config(project)? else {
                continue;
            };
            if !self.report_seat_authorized(&scope, &config)? {
                continue;
            }
            adopted += self.adopt_orphaned_notices_for_project(
                SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT,
                local,
                project,
            )?;
        }
        Ok(adopted)
    }

    /// Satellite side: what became of the reports the seat queued. Present
    /// only for a caller that may queue one (the live reporting seat of a
    /// satellite with an allowlisted hub); everyone else gets `None`.
    ///
    /// # Errors
    /// A persistence error.
    pub fn hub_report_status(&self, caller: Uuid) -> Result<Option<SatelliteReportStatusV1>> {
        self.hub_report_status_at(caller, Utc::now())
    }

    /// Daemon-side link diagnostics, including when no reporting seat is live.
    /// A hub or an unpaired satellite has no inbound hub link to monitor.
    ///
    /// # Errors
    /// A persistence error reading the operator's inbound policy.
    pub fn hub_report_link_status(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Option<HubReportLinkStatus>> {
        let policy = self.satellite_inbound_policy()?;
        if policy.allowed_hub_installations.is_empty() {
            return Ok(None);
        }
        Ok(Some(HubReportLinkStatus {
            hub_installations: policy
                .allowed_hub_installations
                .iter()
                .map(|id| id.0)
                .collect(),
            reports: self.hub_reports.borrow().status(now),
        }))
    }

    pub(crate) fn hub_report_status_at(
        &self,
        caller: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<SatelliteReportStatusV1>> {
        let scope = self.inbound_scope()?;
        if scope.policy.allowed_hub_installations.is_empty() || !scope.is_seat(caller) {
            return Ok(None);
        }
        Ok(Some(self.hub_reports.borrow().status(now)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::harness_manager::{
        AgentManagerInboxRequestV1, ConfigureHarnessManagerRequestV1, HarnessManagerNoticeV1,
    };
    use rsi_common::harness_manager_v2::{ConfigureHarnessManagerPolicyRequestV2, ManagerPolicyV2};
    use rsi_common::satellite::{
        SatellitePeerConfigV1, SatellitePutPeerRequestV1, SatelliteUuidV1,
    };
    use rsi_common::satellite_attestation::recorded_verdict;
    use rsi_common::satellite_dispatch::{
        AgentReportToHubRequestV1, SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE,
        SATELLITE_REPORT_BINARIES_DIR_NOT_ALLOWED,
        SATELLITE_REPORT_BINARIES_DIR_REQUIRED_ADD_TO_TEXT,
        SATELLITE_REPORT_BINARIES_DIR_UNRESOLVABLE, SATELLITE_REPORT_OUTBOX_MAX,
        SATELLITE_REPORT_QUEUE_FULL, SATELLITE_REPORT_REASON_HUB_NOT_ACKNOWLEDGING,
        SATELLITE_REPORT_REASON_HUB_NOT_PULLING, SATELLITE_REPORT_TEXT_MAX_BYTES,
        SATELLITE_REPORT_UNDELIVERED_AFTER_SECS, SatelliteInboundPolicyV1, SatelliteReportKindV1,
        SatelliteReportStateV1, SatelliteReportV1, SatelliteReportVerdictV1,
    };
    use rsi_common::satellite_intake::SATELLITE_ENQUEUE_ISSUE_AMBIGUOUS;
    use rsid_store::store::satellite_reports::{
        HUB_REPORT_PENDING_MAX_PER_PEER, LEGACY_BINARIES_DIR_NOTE, RETRY_AMBIGUOUS_MANAGER_PROJECT,
        RETRY_MANAGER_UNAVAILABLE, RETRY_NO_MANAGER_PROJECT, RETRY_RETENTION_CAP, ReportRecord,
        ReportRoute, resolve_report_binaries_dir,
    };

    fn request(text: &str) -> AgentReportToHubRequestV1 {
        AgentReportToHubRequestV1 {
            binaries_dir: None,
            kind: SatelliteReportKindV1::Result,
            text: text.into(),
        }
    }

    /// The satellite's staging root under `home`, as the daemon lays it out.
    fn staging_root(home: &std::path::Path) -> std::path::PathBuf {
        home.join(rsi_common::identity::HOME_DIR_NAME)
            .join("staging")
    }

    /// The `~/` spelling of a path below [`staging_root`].
    fn home_relative(below: &str) -> String {
        format!("~/{}/staging/{below}", rsi_common::identity::HOME_DIR_NAME)
    }

    /// A satellite store with an allowlisted hub and one declared seat root.
    fn rig(allow_hub: bool) -> (Store, Uuid, Uuid) {
        let store = Store::open_in_memory().expect("in-memory store");
        let root = rsid_store::test_support::make_test_session();
        store.insert_session(&root).unwrap();
        let hub = Uuid::new_v4();
        store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: if allow_hub {
                    vec![SatelliteUuidV1(hub)]
                } else {
                    Vec::new()
                },
                scope_roots: vec![SatelliteUuidV1(root.id)],
                ..Default::default()
            })
            .unwrap();
        (store, root.id, hub)
    }

    /// #1928: hub-side, a peer that declares only a project is a peer with a
    /// declared scope: its reports are accepted like those of a session scope.
    #[test]
    fn a_project_only_hub_scope_counts_as_a_declared_scope_for_reports() {
        let store = Store::open_in_memory().expect("in-memory store");
        let peer = Uuid::new_v4();
        store
            .put_satellite_peer(
                &SatellitePutPeerRequestV1 {
                    expected_registry_revision: 1,
                    peer: SatellitePeerConfigV1 {
                        peer_id: SatelliteUuidV1(peer),
                        label: "laptop".into(),
                        expected_installation_id: Some(SatelliteUuidV1(Uuid::new_v4())),
                        enabled: true,
                        read_enabled: true,
                        dispatch_enabled: true,
                    },
                    repair_quarantine: false,
                },
                std::path::Path::new("/tmp/satellites"),
            )
            .unwrap();
        assert!(store.report_peer(peer).unwrap().is_none());
        store
            .put_satellite_peer_scope_entries(2, peer, &[], &[SatelliteUuidV1(Uuid::new_v4())])
            .unwrap();
        assert_eq!(store.report_peer(peer).unwrap().unwrap().0, "laptop");
    }

    #[test]
    fn declared_seat_queues_and_the_allowlisted_hub_pulls_then_acks() {
        let (store, seat, hub) = rig(true);
        let receipt = store
            .queue_hub_report(seat, &request("RESULT abc"))
            .unwrap();
        assert_eq!(receipt.state, "queued");
        let first = store.take_hub_reports(hub, &[], &[]).unwrap();
        assert_eq!(first.reports.len(), 1);
        assert_eq!(first.reports[0].report_id, receipt.report_id);
        assert_eq!(first.reports[0].text, "RESULT abc");
        // Not acknowledged yet: a lost response means the next pull repeats it.
        assert_eq!(
            store.take_hub_reports(hub, &[], &[]).unwrap().reports.len(),
            1
        );
        let acked = store
            .take_hub_reports(hub, &[receipt.report_id], &[])
            .unwrap();
        assert!(acked.reports.is_empty());
    }

    /// #195: a report at the accepted bound reaches the hub manager whole,
    /// in the summary drain as well as the full read.
    #[test]
    fn a_report_at_the_accepted_bound_reaches_the_hub_manager_whole_195() {
        use rsi_common::harness_manager::AgentManagerInboxFieldsV1;
        let verdict = " scoped_test=green job=0f1e exit=0";
        let mut text = "RESULT 272943b68 issue=#190 r2 Conflict was only".to_owned();
        text.push_str(&"x".repeat(SATELLITE_REPORT_TEXT_MAX_BYTES - text.len() - verdict.len()));
        text.push_str(verdict);
        assert_eq!(text.len(), SATELLITE_REPORT_TEXT_MAX_BYTES);

        // Satellite: the seat queues it and the hub's pull carries it over the wire.
        let (satellite, seat, hub_installation) = rig(true);
        satellite
            .queue_hub_report(
                seat,
                &AgentReportToHubRequestV1 {
                    kind: SatelliteReportKindV1::Result,
                    ..request(&text)
                },
            )
            .unwrap();
        let wire = serde_json::to_value(
            satellite
                .take_hub_reports(hub_installation, &[], &[])
                .unwrap(),
        )
        .unwrap();
        let pulled: SatelliteFetchReportsReplyV1 = serde_json::from_value(wire).unwrap();
        assert_eq!(pulled.reports.len(), 1);
        assert_eq!(pulled.reports[0].text, text);

        // Hub: recorded as a notice the project manager drains in summary form.
        let hub = HubRig::new();
        assert_eq!(hub.record(&pulled.reports[0]), ReportRecord::Recorded);
        let manager = hub
            .store
            .get_harness_manager(hub.project)
            .unwrap()
            .unwrap()
            .manager_session_id;
        let drained = hub
            .store
            .manager_inbox(
                manager,
                &AgentManagerInboxRequestV1 {
                    fields: AgentManagerInboxFieldsV1::Summary,
                    ..Default::default()
                },
            )
            .unwrap();
        let notice = drained
            .notices
            .iter()
            .find(|notice| notice.subject_id == SATELLITE_REPORT_NOTICE_SUBJECT)
            .expect("the report notice");
        assert_eq!(
            notice.state_summary.as_deref(),
            Some(
                format!(
                    "report_kind=RESULT peer_label=laptop untrusted=true \
                     informational_only=false untrusted_text={text:?}"
                )
                .as_str()
            )
        );
        // Re-read by id in full: the stored payload is the same whole text.
        let full = hub
            .store
            .manager_inbox(
                manager,
                &AgentManagerInboxRequestV1 {
                    fields: AgentManagerInboxFieldsV1::Full,
                    read_notice_ids: vec![notice.notice_id],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(full.notices.len(), 1);
        assert_eq!(full.notices[0].state["untrusted_text"], text);
    }

    #[test]
    fn malformed_enqueue_is_refused_before_queueing() {
        let (store, seat, hub) = rig(true);
        let error = store
            .queue_hub_report(
                seat,
                &AgentReportToHubRequestV1 {
                    kind: SatelliteReportKindV1::Enqueue,
                    ..request("ENQUEUE bad branch=rsi/test")
                },
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("satellite_enqueue_invalid"), "{error}");
        assert!(error.contains("use ENQUEUE <40-hex> branch=<b>"), "{error}");
        assert!(
            store
                .take_hub_reports(hub, &[], &[])
                .unwrap()
                .reports
                .is_empty()
        );
    }

    #[test]
    fn only_the_declared_seat_or_its_current_tip_may_report_with_static_refusals() {
        let (store, seat, hub) = rig(true);
        let outsider = rsid_store::test_support::make_test_session();
        store.insert_session(&outsider).unwrap();
        let denied = store
            .queue_hub_report(outsider.id, &request("RESULT x"))
            .unwrap_err()
            .to_string();
        assert!(denied.contains(SATELLITE_REPORT_NOT_AUTHORIZED), "{denied}");
        assert!(!denied.contains(&outsider.id.to_string()));

        // The seat rotates: the old session is superseded, the tip reports.
        let mut tip = rsid_store::test_support::make_test_session();
        tip.continued_from = Some(seat);
        store.insert_session(&tip).unwrap();
        let old = store
            .queue_hub_report(seat, &request("RESULT old"))
            .unwrap_err()
            .to_string();
        assert!(old.contains(SATELLITE_REPORT_NOT_AUTHORIZED), "{old}");
        store
            .queue_hub_report(tip.id, &request("RESULT new"))
            .unwrap();
        assert_eq!(
            store.take_hub_reports(hub, &[], &[]).unwrap().reports.len(),
            1
        );
    }

    #[test]
    fn reports_queued_before_a_seat_rotation_still_drain_in_pages() {
        let (store, seat, hub) = rig(true);
        for index in 0..10 {
            store
                .queue_hub_report(seat, &request(&format!("RESULT old {index}")))
                .unwrap();
        }
        let mut tip = rsid_store::test_support::make_test_session();
        tip.continued_from = Some(seat);
        store.insert_session(&tip).unwrap();
        for index in 0..10 {
            store
                .queue_hub_report(tip.id, &request(&format!("RESULT new {index}")))
                .unwrap();
        }
        let mut acked = Vec::new();
        let mut seen = 0;
        for _ in 0..4 {
            let page = store.take_hub_reports(hub, &acked, &[]).unwrap().reports;
            seen += page.len();
            assert!(page.len() <= SATELLITE_REPORT_MAX_PER_FETCH);
            acked = page.iter().map(|report| report.report_id).collect();
        }
        assert_eq!(seen, 20);
        // The drained queue accepts new reports again.
        store.take_hub_reports(hub, &acked, &[]).unwrap();
        store
            .queue_hub_report(tip.id, &request("RESULT after drain"))
            .unwrap();
    }

    #[test]
    fn no_allowlisted_hub_refuses_both_directions() {
        let (store, seat, _) = rig(false);
        let denied = store
            .queue_hub_report(seat, &request("RESULT x"))
            .unwrap_err()
            .to_string();
        assert!(denied.contains(SATELLITE_REPORT_NOT_AUTHORIZED), "{denied}");
        let (allowed, seat, _) = rig(true);
        allowed
            .queue_hub_report(seat, &request("RESULT x"))
            .unwrap();
        let stranger = allowed
            .take_hub_reports(Uuid::new_v4(), &[], &[])
            .unwrap_err()
            .to_string();
        assert!(
            stranger.contains(SATELLITE_REPORT_NOT_AUTHORIZED),
            "{stranger}"
        );
    }

    #[test]
    fn oversize_control_and_overflow_reports_are_refused() {
        let (store, seat, hub) = rig(true);
        let big = "x".repeat(SATELLITE_REPORT_TEXT_MAX_BYTES + 1);
        for text in [big.as_str(), "  ", "bad\u{1b}[31mcolor"] {
            let error = store
                .queue_hub_report(seat, &request(text))
                .unwrap_err()
                .to_string();
            assert!(error.contains("satellite_report_invalid"), "{error}");
        }
        for index in 0..SATELLITE_REPORT_OUTBOX_MAX {
            store
                .queue_hub_report(seat, &request(&format!("RESULT {index}")))
                .unwrap();
        }
        let full = store
            .queue_hub_report(seat, &request("RESULT overflow"))
            .unwrap_err()
            .to_string();
        assert!(full.contains(SATELLITE_REPORT_QUEUE_FULL), "{full}");
        // One pull hands over a bounded page.
        assert_eq!(
            store.take_hub_reports(hub, &[], &[]).unwrap().reports.len(),
            SATELLITE_REPORT_MAX_PER_FETCH
        );
    }

    /// #135: the full-queue refusal says what is stuck and what to do next, and
    /// the same summary is readable in `hub_reports`.
    #[test]
    fn a_full_queue_refusal_names_depth_oldest_age_kinds_and_the_pull_state() {
        let (store, seat, hub) = rig(true);
        let start = start_1542();
        let home = tempfile::tempdir().unwrap();
        let staging = staging_root(home.path());
        std::fs::create_dir_all(&staging).unwrap();
        let mut kinds = vec![
            SatelliteReportKindV1::DeployReady,
            SatelliteReportKindV1::Enqueue,
        ];
        kinds.resize(SATELLITE_REPORT_OUTBOX_MAX, SatelliteReportKindV1::Result);
        for (index, kind) in kinds.into_iter().enumerate() {
            let at = start + Duration::seconds(i64::try_from(index).unwrap());
            let request = AgentReportToHubRequestV1 {
                binaries_dir: (kind == SatelliteReportKindV1::DeployReady)
                    .then(|| staging.to_str().unwrap().to_string()),
                kind,
                text: if kind == SatelliteReportKindV1::Enqueue {
                    "ENQUEUE 0123456789abcdef0123456789abcdef01234567 branch=rsi/test".into()
                } else {
                    format!("{} {index}", kind.label())
                },
            };
            store
                .queue_hub_report_at_with_paths(seat, &request, at, Some(home.path()), &staging)
                .unwrap();
        }
        // The hub pulls (acknowledging nothing), so it is reachable but slow.
        store.take_hub_reports_at(hub, &[], &[], start).unwrap();
        let now = start + Duration::seconds(100);
        let refused = store
            .queue_hub_report_at(seat, &request("RESULT overflow"), now)
            .unwrap_err()
            .to_string();
        assert!(refused.contains(SATELLITE_REPORT_QUEUE_FULL), "{refused}");
        let max = SATELLITE_REPORT_OUTBOX_MAX;
        let results = max - 2;
        assert!(refused.contains(&format!("depth={max}/{max}")), "{refused}");
        assert!(refused.contains("oldest_age_secs=100"), "{refused}");
        assert!(
            refused.contains(&format!(
                "oldest_queued_at={}",
                start.to_rfc3339_opts(SecondsFormat::Nanos, true)
            )),
            "{refused}"
        );
        assert!(
            refused.contains(&format!(
                "pending_by_kind=result:{results},enqueue:1,deploy_ready:1"
            )),
            "{refused}"
        );
        assert!(refused.contains("last_hub_pull_at="), "{refused}");
        assert!(refused.contains("hub_pulling=true"), "{refused}");
        assert!(refused.contains("next:"), "{refused}");
        // Nothing pending was dropped, and the same summary is in the status.
        let status = store.hub_report_status_at(seat, now).unwrap().unwrap();
        assert_eq!(status.backlog.depth, max);
        assert_eq!(status.backlog.max, max);
        assert_eq!(status.backlog.oldest_age_secs, Some(100));
        assert_eq!(status.backlog.by_kind.deploy_ready, 1);
        assert_eq!(status.backlog.by_kind.enqueue, 1);
        assert_eq!(status.backlog.by_kind.result, results);
        assert!(status.last_hub_pull_at.is_some());
    }

    /// #135: before any hub pull the refusal still reads, with the pull absent.
    #[test]
    fn a_full_queue_refusal_before_any_hub_pull_says_never_pulled() {
        let (store, seat, _hub) = rig(true);
        let start = Utc::now();
        // The queue fills within the deadline, so the full-queue check fires.
        for index in 0..SATELLITE_REPORT_OUTBOX_MAX {
            store
                .queue_hub_report_at(seat, &request(&format!("RESULT {index}")), start)
                .unwrap();
        }
        let refused = store
            .queue_hub_report_at(seat, &request("RESULT overflow"), start)
            .unwrap_err()
            .to_string();
        assert!(refused.contains(SATELLITE_REPORT_QUEUE_FULL), "{refused}");
        assert!(refused.contains("last_hub_pull_at=never"), "{refused}");
        assert!(refused.contains("oldest_age_secs=0"), "{refused}");
        assert!(refused.contains("hub_pulling=true"), "{refused}");
    }

    // ---- #2242: hub side -------------------------------------------------

    /// A hub store with one paired, scoped peer and one project whose manager
    /// is re-appointed by the tests.
    struct HubRig {
        store: Store,
        project: Uuid,
        peer: Uuid,
        pin: Uuid,
    }

    impl HubRig {
        fn new() -> Self {
            let rig = Self::without_manager(Store::open_in_memory().expect("in-memory store"));
            rig.appoint();
            rig
        }

        fn without_manager(store: Store) -> Self {
            let (peer, pin) = (Uuid::new_v4(), Uuid::new_v4());
            store
                .put_satellite_peer(
                    &SatellitePutPeerRequestV1 {
                        expected_registry_revision: 1,
                        peer: SatellitePeerConfigV1 {
                            peer_id: SatelliteUuidV1(peer),
                            label: "laptop".into(),
                            expected_installation_id: Some(SatelliteUuidV1(pin)),
                            enabled: true,
                            read_enabled: true,
                            dispatch_enabled: true,
                        },
                        repair_quarantine: false,
                    },
                    std::path::Path::new("/tmp/satellites"),
                )
                .unwrap();
            store
                .put_satellite_peer_scope_entries(2, peer, &[SatelliteUuidV1(Uuid::new_v4())], &[])
                .unwrap();
            Self {
                store,
                project: rsid_store::store::d04_test_project_id(),
                peer,
                pin,
            }
        }

        fn appoint(&self) -> Uuid {
            let mut session = rsid_store::test_support::make_test_session();
            session.status = rsi_common::types::SessionStatus::Completed;
            self.store.insert_session(&session).unwrap();
            let version = self
                .store
                .get_harness_manager(self.project)
                .unwrap()
                .map_or(0, |config| config.row_version);
            let config = self
                .store
                .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                    project_id: self.project,
                    session_id: session.id,
                    epic_ids: None,
                    group_ids: Vec::new(),
                    expected_row_version: version,
                })
                .unwrap();
            let policy_version = self
                .store
                .get_harness_manager_policy(self.project)
                .unwrap()
                .map_or(0, |policy| policy.row_version);
            self.store
                .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                    project_id: self.project,
                    expected_scope_version: config.row_version,
                    expected_policy_version: policy_version,
                    idempotency_key: format!("grant-{}", session.id),
                    policy: ManagerPolicyV2::default(),
                })
                .unwrap();
            session.id
        }

        /// A second project with its own live manager; returns (project, manager).
        fn add_project_with_manager(&self) -> (Uuid, Uuid) {
            let other = Uuid::new_v4();
            let at = Utc::now();
            self.store
                .insert_project(&rsi_common::types::Project {
                    id: other,
                    name: "Other".into(),
                    path: None,
                    description: None,
                    color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                    context_files: None,
                    created_at: at,
                    updated_at: at,
                })
                .unwrap();
            let mut other_manager = rsid_store::test_support::make_test_session();
            other_manager.project_id = Some(other);
            other_manager.status = rsi_common::types::SessionStatus::Completed;
            self.store.insert_session(&other_manager).unwrap();
            let config = self
                .store
                .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                    project_id: other,
                    session_id: other_manager.id,
                    epic_ids: None,
                    group_ids: Vec::new(),
                    expected_row_version: 0,
                })
                .unwrap();
            self.store
                .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                    project_id: other,
                    expected_scope_version: config.row_version,
                    expected_policy_version: 0,
                    idempotency_key: "grant-other".into(),
                    policy: ManagerPolicyV2::default(),
                })
                .unwrap();
            (other, other_manager.id)
        }

        /// `dispatcher` most recently sent a message to the peer, which makes
        /// its project the peer's report route among live managers.
        fn dispatch_from(&self, dispatcher: Uuid) {
            let stamp = now();
            self.store
                .conn
                .execute(
                    "INSERT INTO satellite_messages(id,owner_session_id,peer_id,remote_session_id,
                       idempotency_digest,request_fingerprint,payload,created_at,expires_at,updated_at)
                     VALUES(?1,?2,?3,?4,?5,?5,'x',?6,?6,?6)",
                    params![
                        Uuid::new_v4().to_string(),
                        dispatcher.to_string(),
                        self.peer.to_string(),
                        Uuid::new_v4().to_string(),
                        "0".repeat(64),
                        stamp,
                    ],
                )
                .unwrap();
        }

        fn record(&self, report: &SatelliteReportV1) -> ReportRecord {
            self.store
                .record_satellite_report(self.peer, self.pin, report, Utc::now())
                .unwrap()
        }

        fn inbox_reports(&self, manager: Uuid) -> Vec<HarnessManagerNoticeV1> {
            self.store
                .manager_inbox(
                    manager,
                    &AgentManagerInboxRequestV1 {
                        after_sequence: 0,
                        ..Default::default()
                    },
                )
                .unwrap()
                .notices
                .into_iter()
                .filter(|notice| notice.subject_id == SATELLITE_REPORT_NOTICE_SUBJECT)
                .collect()
        }

        fn live_notices(&self) -> i64 {
            self.store
                .conn
                .query_row(
                    "SELECT count(*) FROM harness_manager_notices
                     WHERE subject_id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                    [SATELLITE_REPORT_NOTICE_SUBJECT],
                    |row| row.get(0),
                )
                .unwrap()
        }

        fn retired_unretrieved(&self) -> i64 {
            self.store
                .conn
                .query_row(
                    "SELECT count(*) FROM harness_manager_notices
                     WHERE subject_id=?1 AND retired_at IS NOT NULL AND retrieved_at IS NULL",
                    [SATELLITE_REPORT_NOTICE_SUBJECT],
                    |row| row.get(0),
                )
                .unwrap()
        }
    }

    fn hub_report(text: &str) -> SatelliteReportV1 {
        SatelliteReportV1 {
            binaries_dir: None,
            report_id: Uuid::new_v4(),
            kind: if text.starts_with("ENQUEUE") {
                SatelliteReportKindV1::Enqueue
            } else {
                SatelliteReportKindV1::Result
            },
            text: text.into(),
            attestation: None,
        }
    }

    fn hub_result_report(text: &str) -> SatelliteReportV1 {
        SatelliteReportV1 {
            kind: SatelliteReportKindV1::Result,
            ..hub_report(text)
        }
    }

    #[test]
    fn settled_hub_report_history_preserves_dedup_and_allows_new_reports_8037() {
        let rig = HubRig::without_manager(Store::open_in_memory().unwrap());
        let manager = rig.appoint();
        let first = hub_result_report("RESULT historical");
        let after_rate_window = DateTime::parse_from_rfc3339("2099-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let record = |report: &SatelliteReportV1| {
            rig.store
                .record_satellite_report(rig.peer, rig.pin, report, after_rate_window)
                .unwrap()
        };
        assert_eq!(record(&first), ReportRecord::Recorded);
        for _ in 1..HUB_REPORT_PENDING_MAX_PER_PEER {
            assert_eq!(
                record(&hub_result_report("RESULT historical")),
                ReportRecord::Recorded
            );
        }
        assert_eq!(rig.live_notices(), HUB_REPORT_PENDING_MAX_PER_PEER);
        let fresh = hub_result_report("RESULT fresh");
        assert_eq!(record(&fresh), ReportRecord::Retry(RETRY_RETENTION_CAP));
        assert_eq!(record(&first), ReportRecord::Duplicate);
        let mut settled = 0;
        while settled < HUB_REPORT_PENDING_MAX_PER_PEER {
            let page = rig.inbox_reports(manager);
            assert!(!page.is_empty());
            settled += page.len() as i64;
        }
        assert_eq!(rig.live_notices(), 0);

        assert_eq!(record(&fresh), ReportRecord::Recorded);
        assert_eq!(record(&first), ReportRecord::Duplicate);
        assert_eq!(record(&fresh), ReportRecord::Duplicate);
        let (retained, settled): (i64, i64) = rig
            .store
            .conn
            .query_row(
                "SELECT count(*), count(settled_at) FROM harness_manager_notices
             WHERE kind='ledger_change' AND subject_id=?1",
                [SATELLITE_REPORT_NOTICE_SUBJECT],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(retained, HUB_REPORT_PENDING_MAX_PER_PEER + 1);
        assert_eq!(settled, HUB_REPORT_PENDING_MAX_PER_PEER);
    }

    /// #4184: prose with field words still parses and is taken in; a report
    /// the grammar rejects is recorded as a waking notice and the satellite is
    /// told a typed reason naming the token.
    #[test]
    fn a_malformed_enqueue_wakes_the_manager_and_names_the_token_4184() {
        let rig = HubRig::new();
        let wakes = || {
            let config = rig
                .store
                .get_harness_manager_notice_config(rig.project)
                .unwrap()
                .unwrap();
            let (job, _, _) = rig.store.manager_action_watch_identity(&config);
            rig.store
                .manager_notice_undelivered_wake_count(job)
                .unwrap()
        };
        let prose = hub_report(
            "ENQUEUE d4c4c69f2939dc4d69af37324e89c63c12d5d770 laptop #684 = hub #4156 \
             (same source also fixes hub 4157 and 4158): launches ... Branch rsi/x-...",
        );
        assert_eq!(rig.record(&prose), ReportRecord::Recorded);
        let row = rig
            .store
            .get_enqueue_intake(rig.peer, prose.report_id)
            .unwrap()
            .unwrap();
        // #1058: the parsed `hub #4156` is a claim the hub gate reads; no hub
        // Issue links it to this peer, so the row keeps no tag and records it.
        assert_eq!((row.issue, row.fixes_issue), (None, None));
        let drops = rsi_common::satellite_intake::IssueTagDropsV1::recorded(row.outcome.as_ref());
        assert_eq!(drops.issue.map(|claim| claim.claimed), Some(4156));
        assert_eq!(drops.fixes_issue, None);
        assert_eq!(wakes(), 0, "a taken-in claim stays routine");

        let bad = hub_report(&format!(
            "ENQUEUE {} branch=../x",
            "0123456789abcdef0123456789abcdef01234567"
        ));
        assert_eq!(
            rig.record(&bad),
            ReportRecord::RecordedMalformedEnqueue("satellite_enqueue_malformed_branch_x".into())
        );
        assert_eq!(
            rig.store
                .get_enqueue_intake(rig.peer, bad.report_id)
                .unwrap(),
            None
        );
        assert_eq!(wakes(), 1, "a malformed ENQUEUE wakes the manager");
    }

    #[test]
    fn enqueue_hub_issue_is_retained_and_conflicting_issues_are_refused_3984() {
        let rig = HubRig::new();
        const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
        let report = hub_report(&format!(
            "ENQUEUE {SHA} laptop #659 = hub #3931 fixes_issue 3953 fixes_tests=a::b Please expedite."
        ));
        assert_eq!(rig.record(&report), ReportRecord::Recorded);
        let row = rig
            .store
            .get_enqueue_intake(rig.peer, report.report_id)
            .unwrap()
            .unwrap();
        // #1058: both parsed hub numbers are claims; none is linked to this peer,
        // so the row keeps neither and records what was claimed.
        assert_eq!((row.issue, row.fixes_issue), (None, None));
        let drops = rsi_common::satellite_intake::IssueTagDropsV1::recorded(row.outcome.as_ref());
        assert_eq!(drops.issue.map(|claim| claim.claimed), Some(3931));
        assert_eq!(drops.fixes_issue.map(|claim| claim.claimed), Some(3953));
        assert_eq!(row.fixes_tests, ["a::b"]);
        assert_eq!(
            row.outcome.unwrap()["expedite"]["reason"],
            "satellite ENQUEUE requested expedite"
        );

        for claims in [
            "laptop #659 = hub #3931 mac #615 = hub #3932",
            "issue=#3931 hub #3932",
            "hub #3931 issue #3932",
        ] {
            let report = hub_report(&format!("ENQUEUE {SHA} {claims}"));
            assert_eq!(
                rig.record(&report),
                ReportRecord::Refused(SATELLITE_ENQUEUE_ISSUE_AMBIGUOUS),
                "{claims}"
            );
            assert_eq!(
                rig.store
                    .get_enqueue_intake(rig.peer, report.report_id)
                    .unwrap(),
                None,
                "refused reports create no intake"
            );
        }
    }

    /// Hub #3345: a parseable ENQUEUE is taken in by the daemon (one intake
    /// row) and its notice never wakes the seat; unparsed informational
    /// ENQUEUE reports are quiet too (#3976, #7215).
    #[test]
    fn a_parseable_enqueue_is_taken_in_by_the_daemon_and_stays_quiet_3345() {
        use rsi_common::satellite_intake::IntakeStateV1;
        const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
        let rig = HubRig::new();
        let wakes = || {
            let config = rig
                .store
                .get_harness_manager_notice_config(rig.project)
                .unwrap()
                .unwrap();
            let (job, _, _) = rig.store.manager_action_watch_identity(&config);
            rig.store
                .manager_notice_undelivered_wake_count(job)
                .unwrap()
        };
        let intakes = || rig.store.open_enqueue_intakes(32).unwrap();

        let branch = format!("{}/a", rsi_common::identity::BRANCH_PREFIX);
        let taken = hub_report(&format!("ENQUEUE {SHA} issue=#7 branch={branch}"));
        assert_eq!(rig.record(&taken), ReportRecord::Recorded);
        assert_eq!(rig.live_notices(), 1, "the report stays readable");
        assert_eq!(wakes(), 0, "an intake-owned report waits for the digest");
        let rows = intakes();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].report_id, taken.report_id);
        assert_eq!(rows[0].source_commit, SHA);
        // #1058: the hub has no Issue #7 linked to this peer, so the claimed tag
        // is dropped (recorded in the outcome), not kept as a hub number.
        assert_eq!(rows[0].issue, None);
        let drops =
            rsi_common::satellite_intake::IssueTagDropsV1::recorded(rows[0].outcome.as_ref());
        assert_eq!(drops.issue.map(|claim| claim.claimed), Some(7));
        assert_eq!(rows[0].branch.as_deref(), Some(branch.as_str()));
        assert_eq!(rows[0].project_id, rig.project);

        assert_eq!(rig.record(&taken), ReportRecord::Duplicate);
        assert_eq!(intakes().len(), 1, "a replay adds no second intake");

        // Not an ENQUEUE report: a plain notice.
        let mut by_hand = hub_report("ENQUEUE hub #1972 fb2efd1b branch=rsi/6dd2193b");
        by_hand.kind = SatelliteReportKindV1::Result;
        assert_eq!(rig.record(&by_hand), ReportRecord::Recorded);
        assert_eq!(wakes(), 1);
        let mut result = hub_report(&format!("ENQUEUE {SHA}"));
        result.kind = SatelliteReportKindV1::Result;
        assert_eq!(rig.record(&result), ReportRecord::Recorded);
        assert_eq!(wakes(), 2, "RESULT reports wake immediately (#6012)");
        assert_eq!(intakes().len(), 1);

        // The digest: routine unless the manager must act.
        let row = rig
            .store
            .get_enqueue_intake(rig.peer, taken.report_id)
            .unwrap()
            .unwrap();
        assert!(
            rig.store
                .record_enqueue_intake_notice(&row, false, "received")
                .unwrap()
        );
        assert_eq!(wakes(), 2, "a routine intake adds no wake-worthy notice");
        assert!(
            rig.store
                .transition_enqueue_intake(
                    &row,
                    IntakeStateV1::Received,
                    IntakeStateV1::NeedsReview,
                    None,
                    Some("pre_merge_review"),
                    None,
                )
                .unwrap()
        );
        let held = rig
            .store
            .get_enqueue_intake(rig.peer, taken.report_id)
            .unwrap()
            .unwrap();
        assert!(
            rig.store
                .record_enqueue_intake_notice(&held, true, "migration")
                .unwrap()
        );
        assert_eq!(wakes(), 3, "a held review adds a wake-worthy notice");
        assert!(
            !rig.store
                .record_enqueue_intake_notice(&held, true, "migration")
                .unwrap(),
            "one digest notice per intake state"
        );
    }

    const ATTEST_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const ATTEST_OTHER: &str = "fedcba9876543210fedcba9876543210fedcba98";

    /// What a satellite daemon attaches for a green rolling-tool run at
    /// `ATTEST_SHA` on the installation `installation`.
    fn attestation_for(
        installation: Uuid,
    ) -> rsi_common::satellite_attestation::SatelliteReceiptAttestationV1 {
        rsi_common::satellite_attestation::SatelliteReceiptAttestationV1::green_rolling(
            installation,
            Uuid::from_u128(0xfeed),
            ATTEST_SHA,
        )
    }

    /// Laptop #1051 (c), hub side: the verdict on a report's attestation is
    /// judged once, when the report is recorded, against the pin of the peer
    /// whose link delivered it; it is kept on that peer's intake row and
    /// survives the decision that replaces the received-state outcome.
    #[test]
    fn the_hub_judges_a_reports_attestation_once_against_the_peers_pin_and_keeps_it_1051() {
        use rsi_common::satellite_intake::IntakeStateV1;
        let rig = HubRig::new();
        let mut report = hub_report(&format!("ENQUEUE {ATTEST_SHA} branch=rsi/a"));
        report.attestation = Some(attestation_for(rig.pin));
        assert_eq!(rig.record(&report), ReportRecord::Recorded);
        let row = rig
            .store
            .get_enqueue_intake(rig.peer, report.report_id)
            .unwrap()
            .unwrap();
        let accepted = recorded_verdict(row.outcome.as_ref())
            .and_then(|verdict| verdict.accepted().cloned())
            .expect("a matching attestation is accepted");
        assert_eq!(accepted.installation_id, rig.pin);
        assert_eq!(accepted.job_id, Uuid::from_u128(0xfeed));

        // The decision replaces the received-state outcome and carries the verdict.
        assert!(
            rig.store
                .transition_enqueue_intake(
                    &row,
                    IntakeStateV1::Received,
                    IntakeStateV1::Enqueued,
                    None,
                    Some("enqueued"),
                    Some(&json!({"sequence": 3})),
                )
                .unwrap()
        );
        let decided = rig
            .store
            .get_enqueue_intake(rig.peer, report.report_id)
            .unwrap()
            .unwrap();
        assert_eq!(decided.outcome.as_ref().unwrap()["sequence"], 3);
        assert_eq!(
            recorded_verdict(decided.outcome.as_ref())
                .and_then(|verdict| verdict.accepted().cloned()),
            Some(accepted.clone())
        );
    }

    // #8712: a pulled RESULT report's attestation is judged once against the peer's pin and the RESULT's sha, and kept on its notice with the job id; a mismatched sha is kept as rejected and an unattested report keeps nothing.
    #[test]
    fn a_result_reports_attestation_is_judged_and_kept_on_its_notice_8712() {
        use rsi_common::satellite_attestation::{
            ATTESTATION_HEAD_MISMATCH, AttestationVerdictV1, RESULT_ATTESTATION_KEY,
            ResultAttestationRecordV1,
        };
        let rig = HubRig::new();
        let manager = rig
            .store
            .get_harness_manager_notice_config(rig.project)
            .unwrap()
            .unwrap()
            .manager_session_id;
        let job = Uuid::from_u128(0xfeed);
        let mut accepted =
            hub_result_report(&format!("RESULT {ATTEST_SHA} hub=#8712 status=green"));
        accepted.attestation = Some(attestation_for(rig.pin));
        let mut wrong_head =
            hub_result_report(&format!("RESULT {ATTEST_OTHER} hub=#8712 status=green"));
        wrong_head.attestation = Some(attestation_for(rig.pin));
        let plain = hub_result_report(&format!("RESULT {ATTEST_SHA} status=green"));
        for report in [&accepted, &wrong_head, &plain] {
            assert_eq!(rig.record(report), ReportRecord::Recorded);
        }
        let notices = rig.inbox_reports(manager);
        let kept = |report: &SatelliteReportV1| {
            let notice = notices
                .iter()
                .find(|notice| notice.state["report_id"] == report.report_id.to_string())
                .expect("recorded notice");
            serde_json::from_value::<Option<ResultAttestationRecordV1>>(
                notice.state[RESULT_ATTESTATION_KEY].clone(),
            )
            .unwrap()
        };
        let record = kept(&accepted).expect("a RESULT attestation is kept");
        assert_eq!(
            (record.source_commit.as_str(), record.job_id),
            (ATTEST_SHA, job)
        );
        assert_eq!(
            record.verdict.accepted().map(|a| a.installation_id),
            Some(rig.pin)
        );
        let record = kept(&wrong_head).expect("a rejected verdict is kept too");
        assert_eq!(record.source_commit, ATTEST_OTHER);
        assert_eq!(
            record.verdict,
            AttestationVerdictV1::Rejected {
                reason: ATTESTATION_HEAD_MISMATCH.into()
            }
        );
        assert_eq!(kept(&plain), None);
    }

    /// Laptop #1051 (c) and (d), hub side: an attestation that is not an exact
    /// match (another installation's, relayed over this link; another head; a
    /// red run; a candidate tool) is recorded as rejected with its reason and
    /// never as accepted; a report with no attestation records no verdict. The
    /// report itself is recorded in every case: skew is never a refusal.
    #[test]
    fn a_rejected_or_missing_attestation_never_counts_and_never_refuses_the_report_1051() {
        use rsi_common::satellite_attestation::{
            ATTESTATION_HEAD_MISMATCH, ATTESTATION_INSTALLATION_MISMATCH, AttestationVerdictV1,
            SatelliteReceiptAttestationV1,
        };
        let rig = HubRig::new();
        type Mutation = fn(&mut SatelliteReceiptAttestationV1);
        let cases: [(&str, Mutation, &str); 2] = [
            (
                "another peer's attestation relayed over this link",
                |a| a.installation_id = Uuid::new_v4(),
                ATTESTATION_INSTALLATION_MISMATCH,
            ),
            (
                "another head",
                |a| a.receipt_head = ATTEST_OTHER.into(),
                ATTESTATION_HEAD_MISMATCH,
            ),
        ];
        for (name, mutate, reason) in cases {
            let mut report = hub_report(&format!("ENQUEUE {ATTEST_SHA} branch=rsi/a"));
            let mut attestation = attestation_for(rig.pin);
            mutate(&mut attestation);
            report.attestation = Some(attestation);
            assert_eq!(rig.record(&report), ReportRecord::Recorded, "{name}");
            let row = rig
                .store
                .get_enqueue_intake(rig.peer, report.report_id)
                .unwrap()
                .unwrap();
            assert_eq!(
                recorded_verdict(row.outcome.as_ref()),
                Some(AttestationVerdictV1::Rejected {
                    reason: reason.to_owned()
                }),
                "{name}"
            );
        }
        // (d): a report with no attestation records no verdict at all.
        let bare = hub_report(&format!("ENQUEUE {ATTEST_SHA} branch=rsi/b"));
        assert_eq!(rig.record(&bare), ReportRecord::Recorded);
        let row = rig
            .store
            .get_enqueue_intake(rig.peer, bare.report_id)
            .unwrap()
            .unwrap();
        assert_eq!(recorded_verdict(row.outcome.as_ref()), None);
        assert_eq!(row.outcome, None);
    }

    /// Laptop #1051 (b), (d), satellite side: an attestation attached to a queued
    /// report stays in the outbox and every pull returns it, with nothing on a
    /// report that has none. What an older hub is served (the RPC handler applies
    /// it unless the fetch set `accept_attestation`) is the same reply
    /// `without_attestations`: no report then carries an `attestation` key on the
    /// wire, since an older hub's report type refuses unknown fields.
    #[test]
    fn an_attestation_stays_in_the_outbox_and_an_older_hub_is_served_none_1051() {
        let (store, seat, hub) = rig(true);
        let attestation = attestation_for(store.satellite_installation_id().unwrap());
        let attested = store
            .queue_hub_report(seat, &request("ENQUEUE queued"))
            .unwrap();
        let plain = store
            .queue_hub_report(seat, &request("RESULT no attestation"))
            .unwrap();
        assert!(store.attach_hub_report_attestation(attested.report_id, attestation.clone()));
        assert!(!store.attach_hub_report_attestation(Uuid::new_v4(), attestation.clone()));

        let pulled = store.take_hub_reports(hub, &[], &[]).unwrap();
        let by_id = |id: Uuid| {
            pulled
                .reports
                .iter()
                .find(|report| report.report_id == id)
                .map(|report| report.attestation.clone())
        };
        assert_eq!(by_id(attested.report_id), Some(Some(attestation)));
        assert_eq!(by_id(plain.report_id), Some(None));
        // The pull is not acknowledged: the next one still holds it.
        assert_eq!(store.take_hub_reports(hub, &[], &[]).unwrap(), pulled);

        let older = pulled.without_attestations();
        assert_eq!(older.reports.len(), 2);
        assert!(
            serde_json::to_value(&older).unwrap()["reports"]
                .as_array()
                .unwrap()
                .iter()
                .all(|report| report.get("attestation").is_none())
        );
    }

    /// #6012: RESULT may carry READY with a deadline. Arrival owes one wake,
    /// replays add none, and delivery coalesces until a new report arrives.
    #[test]
    fn satellite_result_ready_owes_one_immediate_wake_6012() {
        let rig = HubRig::new();
        let config = rig
            .store
            .get_harness_manager_notice_config(rig.project)
            .unwrap()
            .unwrap();
        let (job, _, _) = rig.store.manager_action_watch_identity(&config);
        let report = SatelliteReportV1 {
            kind: SatelliteReportKindV1::Result,
            ..hub_report("READY restart BEGIN within two minutes")
        };
        assert_eq!(rig.record(&report), ReportRecord::Recorded);
        assert_eq!(
            rig.store
                .manager_notice_undelivered_wake_count(job)
                .unwrap(),
            1
        );
        assert_eq!(
            rig.store.manager_notice_first_wake_pending(job).unwrap(),
            Some(1)
        );
        assert_eq!(
            rig.store.manager_watch_wake_deferrable(job).unwrap(),
            Some(false)
        );
        assert_eq!(rig.record(&report), ReportRecord::Duplicate);
        assert_eq!(rig.store.manager_notice_undelivered_count(job).unwrap(), 1);
        let (_, capture) = rig.store.capture_watch_fire(job).unwrap().unwrap();
        let delivered = Utc::now();
        assert!(
            rig.store
                .settle_watch_fire(&capture, job, Some(&delivered), Some(&delivered), true)
                .unwrap()
        );
        assert_eq!(
            rig.store.manager_notice_first_wake_pending(job).unwrap(),
            None
        );
        assert_eq!(rig.inbox_reports(config.manager_session_id).len(), 1);
    }

    /// #3976, #7215: an unparsed ENQUEUE is quiet, whatever its age, and arms
    /// no timer.
    #[test]
    fn an_informational_enqueue_arms_no_timer_and_never_wakes_3976() {
        let rig = HubRig::new();
        let config = rig
            .store
            .get_harness_manager_notice_config(rig.project)
            .unwrap()
            .unwrap();
        let (job, _, _) = rig.store.manager_action_watch_identity(&config);
        let enqueue = hub_report(&format!(
            "ENQUEUE {} issue=#7",
            "0123456789abcdef0123456789abcdef01234567"
        ));
        assert_eq!(rig.record(&enqueue), ReportRecord::Recorded);
        assert_eq!(
            rig.store
                .manager_notice_undelivered_wake_count(job)
                .unwrap(),
            0
        );
        // #7215: an informational report arms no timer.
        assert!(!rig.store.get_scheduled_job(&job).unwrap().unwrap().enabled);
        rig.store.refresh_manager_notice_job(job).unwrap();
        assert_eq!(
            rig.store
                .manager_notice_undelivered_wake_count(job)
                .unwrap(),
            0
        );
        assert_eq!(
            rig.store.manager_notice_first_wake_pending(job).unwrap(),
            None
        );
        assert_eq!(rig.inbox_reports(config.manager_session_id).len(), 1);
    }

    #[test]
    fn deploy_ready_resolves_the_satellite_home_and_exposes_the_absolute_path_on_the_hub() {
        let home = tempfile::tempdir().unwrap();
        let staging = staging_root(home.path());
        let binaries = staging.join("bin-test");
        std::fs::create_dir_all(&binaries).unwrap();
        let (satellite, seat, hub_id) = rig(true);
        let request = AgentReportToHubRequestV1 {
            kind: SatelliteReportKindV1::DeployReady,
            text: "DEPLOY READY staged".into(),
            binaries_dir: Some(home_relative("bin-test")),
        };
        satellite
            .queue_hub_report_at_with_paths(seat, &request, Utc::now(), Some(home.path()), &staging)
            .unwrap();
        let pulled = satellite.take_hub_reports(hub_id, &[], &[]).unwrap();
        let report: SatelliteReportV1 =
            serde_json::from_value(serde_json::to_value(&pulled.reports[0]).unwrap()).unwrap();
        let absolute = binaries
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(report.binaries_dir.as_deref(), Some(absolute.as_str()));
        let hub = HubRig::new();
        assert_eq!(hub.record(&report), ReportRecord::Recorded);
        let manager = hub
            .store
            .get_harness_manager_notice_config(hub.project)
            .unwrap()
            .unwrap()
            .manager_session_id;
        let notices = hub.inbox_reports(manager);
        assert_eq!(notices[0].state["binaries_dir"], absolute);
    }

    #[test]
    fn deploy_ready_path_refusals_are_typed_and_do_not_queue_a_report() {
        use rsi_common::satellite_dispatch::SATELLITE_REPORT_BINARIES_DIR_REQUIRED;
        let home = tempfile::tempdir().unwrap();
        let staging = staging_root(home.path());
        std::fs::create_dir_all(&staging).unwrap();
        let file = staging.join("file");
        std::fs::write(&file, b"binary").unwrap();
        let sibling = staging.with_file_name("staging-other");
        std::fs::create_dir_all(&sibling).unwrap();
        let (store, seat, hub) = rig(true);
        for (path, expected) in [
            (None, SATELLITE_REPORT_BINARIES_DIR_REQUIRED),
            (
                Some(String::new()),
                SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE,
            ),
            (
                Some("bin-test".into()),
                SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE,
            ),
            (
                Some("~someone/bin".into()),
                SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE,
            ),
            (
                Some("~//tmp".into()),
                SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE,
            ),
            (
                Some(home_relative("missing")),
                SATELLITE_REPORT_BINARIES_DIR_UNRESOLVABLE,
            ),
            (
                Some(file.to_str().unwrap().into()),
                SATELLITE_REPORT_BINARIES_DIR_UNRESOLVABLE,
            ),
            (
                Some(sibling.to_str().unwrap().into()),
                SATELLITE_REPORT_BINARIES_DIR_NOT_ALLOWED,
            ),
            (
                Some(home_relative("..")),
                SATELLITE_REPORT_BINARIES_DIR_NOT_ALLOWED,
            ),
        ] {
            let request = AgentReportToHubRequestV1 {
                kind: SatelliteReportKindV1::DeployReady,
                text: "DEPLOY READY".into(),
                binaries_dir: path,
            };
            let error = store
                .queue_hub_report_at_with_paths(
                    seat,
                    &request,
                    Utc::now(),
                    Some(home.path()),
                    &staging,
                )
                .unwrap_err();
            assert_eq!(error.to_string(), format!("Invalid parameter: {expected}"));
        }
        assert_eq!(
            resolve_report_binaries_dir(&home_relative("bin"), None, &staging),
            Err(SATELLITE_REPORT_BINARIES_DIR_UNRESOLVABLE)
        );
        assert_eq!(
            store.take_hub_reports(hub, &[], &[]).unwrap().reports.len(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn deploy_ready_refuses_a_symlink_outside_the_satellite_staging_root() {
        let home = tempfile::tempdir().unwrap();
        let staging = home.path().join("staging");
        let outside = home.path().join("outside");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, staging.join("link")).unwrap();
        assert_eq!(
            resolve_report_binaries_dir(
                staging.join("link").to_str().unwrap(),
                Some(home.path()),
                &staging,
            ),
            Err(SATELLITE_REPORT_BINARIES_DIR_NOT_ALLOWED)
        );
    }

    #[test]
    fn hub_refuses_a_deploy_ready_report_without_an_absolute_satellite_path() {
        let hub = HubRig::new();
        for (path, expected) in [
            (None, SATELLITE_REPORT_BINARIES_DIR_REQUIRED_ADD_TO_TEXT),
            (
                Some("bin-test".into()),
                SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE,
            ),
            (
                Some(home_relative("bin-test")),
                SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE,
            ),
        ] {
            let report = SatelliteReportV1 {
                report_id: Uuid::new_v4(),
                kind: SatelliteReportKindV1::DeployReady,
                text: "DEPLOY READY".into(),
                binaries_dir: path,
                attestation: None,
            };
            assert_eq!(hub.record(&report), ReportRecord::Refused(expected));
        }
    }

    /// #237: a satellite whose `AgentReportToHub` refuses the typed field
    /// sends DEPLOY-READY with `binaries_dir=<absolute path>` in its text. The
    /// hub records that path as if it were typed and marks the notice legacy;
    /// without one valid token it refuses with a class that names the
    /// fallback; a typed field always wins over the text.
    #[cfg(unix)]
    #[test]
    fn a_legacy_deploy_ready_uses_one_strict_text_token_and_the_typed_field_wins() {
        let hub = HubRig::new();
        let deploy_ready = |text: &str, binaries_dir: Option<&str>| SatelliteReportV1 {
            report_id: Uuid::new_v4(),
            kind: SatelliteReportKindV1::DeployReady,
            text: text.into(),
            binaries_dir: binaries_dir.map(str::to_owned),
            attestation: None,
        };
        for text in [
            "DEPLOY READY abc",
            "DEPLOY READY abc binaries_dir=.rsi/staging/bin-abc",
            "DEPLOY READY abc binaries_dir=~/.rsi-seed/staging/bin-abc",
            "DEPLOY READY abc binaries_dir=/home/u/.rsi/staging/../bin",
            "DEPLOY READY abc binaries_dir=/home/u/a binaries_dir=/home/u/b",
        ] {
            assert_eq!(
                hub.record(&deploy_ready(text, None)),
                ReportRecord::Refused(SATELLITE_REPORT_BINARIES_DIR_REQUIRED_ADD_TO_TEXT),
                "{text}"
            );
        }
        assert_eq!(hub.live_notices(), 0, "a refused report records nothing");

        let typed = deploy_ready(
            "DEPLOY READY abc binaries_dir=/home/u/.rsi/staging/bin-text",
            Some("/home/u/.rsi/staging/bin-typed"),
        );
        assert_eq!(hub.record(&typed), ReportRecord::Recorded);
        let legacy = deploy_ready(
            "DEPLOY READY abc binaries_dir=/home/u/.rsi/staging/bin-abc",
            None,
        );
        assert_eq!(hub.record(&legacy), ReportRecord::Recorded);

        let manager = hub
            .store
            .get_harness_manager_notice_config(hub.project)
            .unwrap()
            .unwrap()
            .manager_session_id;
        let notices = hub.inbox_reports(manager);
        let notice = |report: &SatelliteReportV1| {
            notices
                .iter()
                .find(|notice| notice.state["report_id"] == report.report_id.to_string())
                .expect("recorded notice")
                .state
                .clone()
        };
        let typed_state = notice(&typed);
        assert_eq!(
            typed_state["binaries_dir"],
            "/home/u/.rsi/staging/bin-typed"
        );
        assert_eq!(typed_state["binaries_dir_source"], "typed");
        assert_eq!(typed_state["legacy_note"], serde_json::Value::Null);
        let legacy_state = notice(&legacy);
        assert_eq!(legacy_state["binaries_dir"], "/home/u/.rsi/staging/bin-abc");
        assert_eq!(legacy_state["binaries_dir_source"], "legacy_text");
        assert_eq!(legacy_state["legacy_note"], LEGACY_BINARIES_DIR_NOTE);
        assert_eq!(legacy_state["report_kind"], "DEPLOY-READY");
    }

    /// #2242: the root cause. A report recorded for the manager seat that is
    /// then replaced was acknowledged to the satellite, but the re-appointment
    /// retired its notice unretrieved: the new manager never saw it (61 of 131
    /// reports in two weeks, including the #1972 land request).
    #[test]
    fn a_report_addressed_before_a_manager_change_reaches_the_new_manager() {
        let rig = HubRig::new();
        let first_seat = rig
            .store
            .get_harness_manager(rig.project)
            .unwrap()
            .unwrap()
            .manager_session_id;
        let report = hub_result_report("ENQUEUE hub #1972 fb2efd1b branch=rsi/6dd2193b");
        assert_eq!(rig.record(&report), ReportRecord::Recorded);
        assert_eq!(rig.live_notices(), 1);

        // The portfolio manager appoints the next project manager. The old
        // scope's notice is retired unretrieved; nothing reached the new seat.
        let second_seat = rig.appoint();
        assert_ne!(first_seat, second_seat);
        rig.store
            .reconcile_manager_notice_scope_retirements()
            .unwrap();
        assert_eq!(rig.live_notices(), 0);
        assert_eq!(rig.retired_unretrieved(), 1);

        // The next pull round re-homes it onto the current manager.
        assert_eq!(
            rig.store
                .adopt_orphaned_satellite_reports_for_peer(rig.peer)
                .unwrap(),
            1
        );
        assert_eq!(rig.live_notices(), 1);
        // The new seat retains the report.
        let (job, _, _) = rig.store.manager_action_watch_identity(
            &rig.store
                .get_harness_manager_notice_config(rig.project)
                .unwrap()
                .unwrap(),
        );
        // A RESULT report still owes its wake: its transport stays armed.
        assert!(rig.store.get_scheduled_job(&job).unwrap().unwrap().enabled);

        // Idempotent: nothing more to re-home, and the satellite's replay of
        // the same report is still a duplicate, never a second notice.
        assert_eq!(
            rig.store
                .adopt_orphaned_satellite_reports_for_peer(rig.peer)
                .unwrap(),
            0
        );
        assert_eq!(rig.record(&report), ReportRecord::Duplicate);

        // The new manager reads it, with the provenance of the move.
        let inbox = rig.inbox_reports(second_seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(
            inbox[0].subject_version,
            format!("{}:{}", rig.peer, report.report_id)
        );
        assert_eq!(inbox[0].recipient_session_id, second_seat);
        assert_eq!(inbox[0].state["untrusted_text"], report.text);
        assert_eq!(
            inbox[0].state["carried_over"]["from_manager_session_id"],
            first_seat.to_string()
        );
        // Retrieved once: a later round does not show it again.
        assert_eq!(
            rig.store
                .adopt_orphaned_satellite_reports_for_peer(rig.peer)
                .unwrap(),
            0
        );
        assert!(rig.inbox_reports(second_seat).is_empty());
    }

    /// A report the old manager already retrieved is settled history, not an
    /// orphan, and a re-home survives the next appointment too.
    #[test]
    fn only_unretrieved_reports_are_re_homed_and_a_second_change_re_homes_again() {
        let rig = HubRig::new();
        let first_seat = rig
            .store
            .get_harness_manager(rig.project)
            .unwrap()
            .unwrap()
            .manager_session_id;
        let read = hub_report("RESULT read by the first manager");
        let unread = hub_result_report("ENQUEUE never read");
        assert_eq!(rig.record(&read), ReportRecord::Recorded);
        assert_eq!(rig.inbox_reports(first_seat).len(), 1);
        assert_eq!(rig.record(&unread), ReportRecord::Recorded);

        let second_seat = rig.appoint();
        rig.store
            .reconcile_manager_notice_scope_retirements()
            .unwrap();
        assert_eq!(
            rig.store
                .adopt_orphaned_satellite_reports_for_peer(rig.peer)
                .unwrap(),
            1,
            "only the unread report moves"
        );

        // The second manager is replaced before it reads anything.
        let third_seat = rig.appoint();
        rig.store
            .reconcile_manager_notice_scope_retirements()
            .unwrap();
        assert_eq!(
            rig.store
                .adopt_orphaned_satellite_reports_for_peer(rig.peer)
                .unwrap(),
            1
        );
        // The report moved on with the seat: one live notice, for the third.
        assert_eq!(rig.live_notices(), 1);
        let _ = second_seat;
        let inbox = rig.inbox_reports(third_seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["untrusted_text"], unread.text);
    }

    /// With no live manager to receive it nothing is re-homed (the report
    /// stays retired until one is appointed), and it is never lost.
    #[test]
    fn re_homing_waits_for_a_live_manager() {
        let rig = HubRig::new();
        assert_eq!(
            rig.record(&hub_report("RESULT held for the next seat")),
            ReportRecord::Recorded
        );
        let second_seat = rig.appoint();
        rig.store
            .reconcile_manager_notice_scope_retirements()
            .unwrap();
        // The new appointment is revoked (explicit empty scope).
        let revoked = rig.store.get_harness_manager(rig.project).unwrap().unwrap();
        rig.store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: rig.project,
                session_id: second_seat,
                epic_ids: Some(Vec::new()),
                group_ids: Vec::new(),
                expected_row_version: revoked.row_version,
            })
            .unwrap();
        assert_eq!(
            rig.store
                .adopt_orphaned_satellite_reports_for_peer(rig.peer)
                .unwrap(),
            0
        );
        assert_eq!(rig.retired_unretrieved(), 1);
    }

    /// Several projects have a manager: the peer's dispatcher decides, but
    /// only among live managers, and nothing is guessed otherwise.
    #[test]
    fn the_route_is_the_dispatching_project_among_live_managers_and_never_a_guess() {
        let rig = HubRig::new();
        // A second project with its own live manager.
        let _ = rig.add_project_with_manager();

        // Two live managers and nobody has written to this peer: ambiguous,
        // reported with its own typed reason.
        assert_eq!(
            rig.record(&hub_report("RESULT who gets this")),
            ReportRecord::Retry(RETRY_AMBIGUOUS_MANAGER_PROJECT)
        );

        // The first project's manager dispatches to the peer: that is the route.
        let dispatcher = rig
            .store
            .get_harness_manager(rig.project)
            .unwrap()
            .unwrap()
            .manager_session_id;
        rig.dispatch_from(dispatcher);
        assert_eq!(
            rig.record(&hub_report("RESULT now routed")),
            ReportRecord::Recorded
        );
        assert_eq!(rig.live_notices(), 1);
        assert_eq!(rig.inbox_reports(dispatcher).len(), 1);
    }

    #[test]
    fn a_portfolio_seats_send_does_not_choose_the_report_route_8720() {
        let rig = HubRig::new();
        let (other, other_manager) = rig.add_project_with_manager();
        let dispatcher = rig
            .store
            .get_harness_manager(rig.project)
            .unwrap()
            .unwrap()
            .manager_session_id;
        let mut seat = rsid_store::test_support::make_test_session();
        seat.project_id = Some(other);
        seat.status = rsi_common::types::SessionStatus::Completed;
        rig.store.insert_session(&seat).unwrap();
        rig.store
            .configure_global_manager(
                &rsi_common::global_manager::ConfigureGlobalManagerRequestV1 {
                    session_id: seat.id,
                    project_ids: vec![rig.project],
                    allowed_launches: vec![rsi_common::harness_manager_v2::ManagerLaunchChoiceV2 {
                        provider: rsi_common::types::SessionProvider::Claude,
                        model: "claude-opus-5-5".into(),
                        effort: Some("high".into()),
                    }],
                    project_policy: ManagerPolicyV2::default(),
                    expected_grant_version: 0,
                    idempotency_key: "portfolio-route".into(),
                },
                "operator:test",
            )
            .unwrap();

        rig.dispatch_from(dispatcher);
        rig.dispatch_from(seat.id);
        assert_eq!(
            rig.record(&hub_report("RESULT stays with the dispatching manager")),
            ReportRecord::Recorded
        );
        assert_eq!(rig.inbox_reports(dispatcher).len(), 1);
        assert!(rig.inbox_reports(other_manager).is_empty());
    }

    /// #2330: an orphan follows the project recorded on its own notice. The
    /// peer's route moved to another project between recording and the
    /// manager change; the report still reaches the recording project's
    /// successor, and the other project's manager never sees it.
    #[test]
    fn a_re_homed_report_follows_its_recorded_project_not_the_current_route() {
        let rig = HubRig::new();
        // Project A is the only manager project: the report is recorded for A.
        let report = hub_result_report("ENQUEUE hub #2330 deadbeef branch=rsi/a");
        assert_eq!(rig.record(&report), ReportRecord::Recorded);

        // Project B gains a live manager and dispatches to the peer: B is now
        // the peer's current route.
        let (_, b_manager) = rig.add_project_with_manager();
        rig.dispatch_from(b_manager);
        assert!(matches!(
            rig.store.report_manager_route(rig.peer).unwrap(),
            ReportRoute::Project(project) if project != rig.project
        ));

        // A's manager rotates before reading the report.
        let a_successor = rig.appoint();
        rig.store
            .reconcile_manager_notice_scope_retirements()
            .unwrap();
        assert_eq!(rig.retired_unretrieved(), 1);

        assert_eq!(
            rig.store
                .adopt_orphaned_satellite_reports_for_peer(rig.peer)
                .unwrap(),
            1
        );
        assert!(rig.inbox_reports(b_manager).is_empty());
        let inbox = rig.inbox_reports(a_successor);
        assert_eq!(inbox.len(), 1);
        assert_eq!(
            inbox[0].subject_version,
            format!("{}:{}", rig.peer, report.report_id)
        );
        assert_eq!(inbox[0].recipient_session_id, a_successor);
    }

    // ---- #2242: satellite side -------------------------------------------

    /// #530: once the hub has not pulled for longer than a report may wait, a
    /// new report is still accepted into the durable backlog, in arrival
    /// order, and the receipt says why it is not yet fetched.
    #[test]
    fn a_report_is_accepted_queued_with_reason_hub_not_pulling_while_the_hub_is_not_pulling() {
        let (store, seat, _hub) = rig(true);
        let start = start_1542();
        let first = store
            .queue_hub_report_at(seat, &request("RESULT first"), start)
            .unwrap();
        assert_eq!(first.state, "queued");
        assert_eq!(first.reason, None, "the hub was not yet overdue");
        let soon = start + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS);
        let second = store
            .queue_hub_report_at(seat, &request("RESULT still fine"), soon)
            .unwrap();
        assert_eq!(second.reason, None, "the deadline itself is not a stall");
        let stuck = start + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS + 1);
        let held = store
            .queue_hub_report_at(seat, &request("RESULT too late"), stuck)
            .unwrap();
        assert_eq!(held.state, "queued");
        assert_eq!(held.reason.as_deref(), Some("hub_not_pulling"));
        // The seat reads the same truth: the hub is not pulling, the new report
        // is `queued` and the one that waited past the deadline is the typed
        // failure.
        let status = store.hub_report_status_at(seat, stuck).unwrap().unwrap();
        assert!(!status.hub_pulling);
        assert_eq!(status.backlog.depth, 3);
        let state_of = |id: Uuid| {
            status
                .reports
                .iter()
                .find(|entry| entry.report_id == id)
                .map(|entry| entry.state)
        };
        assert_eq!(
            state_of(held.report_id),
            Some(SatelliteReportStateV1::Queued)
        );
        assert_eq!(
            state_of(first.report_id),
            Some(SatelliteReportStateV1::Undelivered)
        );
    }

    /// #530: what was accepted while the hub was not pulling is handed over on
    /// the next pull, oldest first, and the pipe is live again afterwards.
    #[test]
    fn reports_accepted_while_the_hub_was_not_pulling_are_delivered_in_arrival_order() {
        let (store, seat, hub) = rig(true);
        let start = start_1542();
        let mut ids = vec![
            store
                .queue_hub_report_at(seat, &request("RESULT one"), start)
                .unwrap()
                .report_id,
        ];
        let stuck = start + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS + 1);
        for text in ["RESULT two", "RESULT three"] {
            let receipt = store
                .queue_hub_report_at(seat, &request(text), stuck)
                .unwrap();
            assert_eq!(receipt.reason.as_deref(), Some("hub_not_pulling"));
            ids.push(receipt.report_id);
        }
        let pulled = store.take_hub_reports_at(hub, &[], &[], stuck).unwrap();
        let delivered: Vec<Uuid> = pulled.reports.iter().map(|r| r.report_id).collect();
        assert_eq!(delivered, ids, "arrival order, nothing dropped");
        let texts: Vec<&str> = pulled.reports.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["RESULT one", "RESULT two", "RESULT three"]);
        // The hub pulled: the next report is an ordinary `queued` receipt.
        let after = store
            .queue_hub_report_at(seat, &request("RESULT after the hub is back"), stuck)
            .unwrap();
        assert_eq!(after.reason, None);
        assert!(
            store
                .hub_report_status_at(seat, stuck)
                .unwrap()
                .unwrap()
                .hub_pulling
        );
    }

    /// #530: accepting while the hub is not pulling stays bounded by the
    /// existing cap and its typed refusal.
    #[test]
    fn the_report_cap_still_refuses_while_the_hub_is_not_pulling() {
        let (store, seat, _hub) = rig(true);
        let start = start_1542();
        let stuck = start + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS + 1);
        store
            .queue_hub_report_at(seat, &request("RESULT oldest"), start)
            .unwrap();
        for index in 1..SATELLITE_REPORT_OUTBOX_MAX {
            let receipt = store
                .queue_hub_report_at(seat, &request(&format!("RESULT {index}")), stuck)
                .unwrap();
            assert_eq!(receipt.reason.as_deref(), Some("hub_not_pulling"));
        }
        let refused = store
            .queue_hub_report_at(seat, &request("RESULT overflow"), stuck)
            .unwrap_err()
            .to_string();
        assert!(refused.contains(SATELLITE_REPORT_QUEUE_FULL), "{refused}");
        let status = store.hub_report_status_at(seat, stuck).unwrap().unwrap();
        assert_eq!(status.backlog.depth, SATELLITE_REPORT_OUTBOX_MAX);
    }

    /// The seat reads each report's fate: delivered, held with the hub's
    /// reason, or refused for good.
    #[test]
    fn the_seat_reads_delivered_held_and_refused_with_the_hubs_reasons() {
        let (store, seat, hub) = rig(true);
        let at = Utc::now();
        let delivered = store
            .queue_hub_report_at(seat, &request("RESULT delivered"), at)
            .unwrap()
            .report_id;
        let held = store
            .queue_hub_report_at(seat, &request("ENQUEUE held"), at)
            .unwrap()
            .report_id;
        let refused = store
            .queue_hub_report_at(seat, &request("RESULT refused"), at)
            .unwrap()
            .report_id;
        assert_eq!(
            store
                .take_hub_reports_at(hub, &[], &[], at)
                .unwrap()
                .reports
                .len(),
            3
        );
        let outcomes = [
            SatelliteReportOutcomeV1 {
                report_id: held,
                verdict: SatelliteReportVerdictV1::Held,
                reason: RETRY_MANAGER_UNAVAILABLE.into(),
            },
            SatelliteReportOutcomeV1 {
                report_id: refused,
                verdict: SatelliteReportVerdictV1::Refused,
                reason: "report_invalid".into(),
            },
        ];
        let page = store
            .take_hub_reports_at(hub, &[delivered, refused], &outcomes, at)
            .unwrap();
        assert_eq!(
            page.reports.len(),
            1,
            "only the held report is offered again"
        );
        let status = store.hub_report_status_at(seat, at).unwrap().unwrap();
        let find = |id: Uuid| {
            status
                .reports
                .iter()
                .find(|entry| entry.report_id == id)
                .unwrap()
        };
        assert_eq!(find(delivered).state, SatelliteReportStateV1::Delivered);
        assert_eq!(find(held).state, SatelliteReportStateV1::Held);
        assert_eq!(
            find(held).reason.as_deref(),
            Some(RETRY_MANAGER_UNAVAILABLE)
        );
        assert_eq!(find(refused).state, SatelliteReportStateV1::Refused);
        assert_eq!(find(refused).reason.as_deref(), Some("report_invalid"));
    }

    /// Only the reporting seat reads the status; anyone else sees nothing.
    #[test]
    fn only_the_reporting_seat_reads_the_report_status() {
        let (store, seat, _) = rig(true);
        assert!(store.hub_report_status(seat).unwrap().is_some());
        let outsider = rsid_store::test_support::make_test_session();
        store.insert_session(&outsider).unwrap();
        assert!(store.hub_report_status(outsider.id).unwrap().is_none());
        let (no_hub, seat, _) = rig(false);
        assert!(no_hub.hub_report_status(seat).unwrap().is_none());
    }

    // ---- #2453: durable failure notices for the reporting seat -----------

    /// A satellite whose declared project scope is `rig`'s project, with one
    /// allowlisted hub. Returns the hub installation and the live seat.
    fn declare_satellite_scope(rig: &HubRig) -> (Uuid, Uuid) {
        let hub = Uuid::new_v4();
        rig.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: vec![SatelliteUuidV1(hub)],
                scope_projects: vec![SatelliteUuidV1(rig.project)],
                ..Default::default()
            })
            .unwrap();
        let seat = rig
            .store
            .get_harness_manager(rig.project)
            .unwrap()
            .and_then(|config| config.current_session_id)
            .expect("a live seat");
        (hub, seat)
    }

    fn queue_at(rig: &HubRig, seat: Uuid, text: &str, at: DateTime<Utc>) -> Uuid {
        rig.store
            .queue_hub_report_at(seat, &request(text), at)
            .unwrap()
            .report_id
    }

    /// What the hub's report round concludes about each pulled report, exactly
    /// as `satellite::reports::record_reports` maps a [`ReportRecord`].
    fn hub_verdicts(
        records: &[(Uuid, ReportRecord)],
    ) -> (Vec<Uuid>, Vec<SatelliteReportOutcomeV1>) {
        let (mut acks, mut outcomes) = (Vec::new(), Vec::new());
        for (id, record) in records {
            match record {
                ReportRecord::Recorded | ReportRecord::Duplicate => acks.push(*id),
                ReportRecord::Refused(class) => {
                    outcomes.push(SatelliteReportOutcomeV1 {
                        report_id: *id,
                        verdict: SatelliteReportVerdictV1::Refused,
                        reason: (*class).into(),
                    });
                    acks.push(*id);
                }
                ReportRecord::RecordedMalformedEnqueue(reason) => {
                    outcomes.push(SatelliteReportOutcomeV1 {
                        report_id: *id,
                        verdict: SatelliteReportVerdictV1::Refused,
                        reason: reason.clone(),
                    });
                    acks.push(*id);
                }
                ReportRecord::Retry(reason) => outcomes.push(SatelliteReportOutcomeV1 {
                    report_id: *id,
                    verdict: SatelliteReportVerdictV1::Held,
                    reason: (*reason).into(),
                }),
            }
        }
        (acks, outcomes)
    }

    fn failure_notice_rows(rig: &HubRig) -> i64 {
        rig.store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices WHERE subject_id=?1",
                [SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Every failure notice and obligation row, for assertion messages.
    fn failure_state_dump(rig: &HubRig) -> String {
        let mut out = String::new();
        let mut notices = rig
            .store
            .conn
            .prepare(
                "SELECT substr(subject_version,38),scope_version,substr(manager_session_id,1,8),
                        retired_at IS NOT NULL,retrieved_at IS NOT NULL,project_id
                 FROM harness_manager_notices WHERE subject_id=?1 ORDER BY sequence",
            )
            .unwrap();
        let rows = notices
            .query_map([SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT], |row| {
                Ok(format!(
                    "notice {} scope={} manager={} retired={} retrieved={} project={}\n",
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .unwrap();
        for row in rows {
            out.push_str(&row.unwrap());
        }
        let mut obligations = rig
            .store
            .conn
            .prepare(
                "SELECT substr(report_id,1,8),project_id,settled_at IS NOT NULL,refusal_reason
                 FROM satellite_report_obligations ORDER BY queued_at",
            )
            .unwrap();
        let rows = obligations
            .query_map([], |row| {
                Ok(format!(
                    "obligation {} project={:?} settled={} refusal={:?}\n",
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .unwrap();
        for row in rows {
            out.push_str(&row.unwrap());
        }
        let config = rig
            .store
            .get_harness_manager_notice_config(rig.project)
            .unwrap();
        let scope = rig.store.inbound_scope().unwrap();
        out.push_str(&format!(
            "config={:?} live={:?} seats={:?} scope_projects={}\n",
            config
                .as_ref()
                .map(|c| (c.manager_session_id, c.current_session_id, c.row_version)),
            config
                .as_ref()
                .map(|c| rig.store.report_manager_config_is_live(c).unwrap()),
            scope
                .entries
                .iter()
                .map(|entry| entry.resolution.seat())
                .collect::<Vec<_>>(),
            scope.policy.scope_projects.len(),
        ));
        out
    }

    fn failure_inbox(rig: &HubRig, manager: Uuid) -> Vec<HarnessManagerNoticeV1> {
        rig.store
            .manager_inbox(
                manager,
                &AgentManagerInboxRequestV1 {
                    after_sequence: 0,
                    ..Default::default()
                },
            )
            .unwrap()
            .notices
            .into_iter()
            .filter(|notice| notice.subject_id == SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT)
            .collect()
    }

    fn failure_of(notices: &[HarnessManagerNoticeV1], report: Uuid) -> &HarnessManagerNoticeV1 {
        notices
            .iter()
            .find(|notice| notice.state["report_id"] == report.to_string())
            .expect("a failure notice for the report")
    }

    /// The hub's reports as it would record them: one report is refused (a
    /// sender the hub does not know), one is held (the peer has no manager to
    /// tell yet) and one is never acknowledged. No status is ever read.
    #[test]
    fn refused_held_and_undelivered_reports_each_reach_the_seat_manager_once() {
        let hub = HubRig::without_manager(Store::open_in_memory().unwrap());
        let satellite = HubRig::new();
        let (hub_installation, seat) = declare_satellite_scope(&satellite);
        let start = start_1542();
        let refused = queue_at(&satellite, seat, "ENQUEUE refused", start);
        let held = queue_at(&satellite, seat, "RESULT held", start);
        let stuck = queue_at(&satellite, seat, "RESULT stuck", start);

        let pulled = satellite
            .store
            .take_hub_reports_at(hub_installation, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        assert_eq!(pulled.len(), 3);
        let records: Vec<(Uuid, ReportRecord)> = pulled
            .iter()
            .filter(|report| report.report_id != stuck)
            .map(|report| {
                let peer = if report.report_id == refused {
                    Uuid::new_v4()
                } else {
                    hub.peer
                };
                (
                    report.report_id,
                    hub.store
                        .record_satellite_report(peer, hub.pin, report, Utc::now())
                        .unwrap(),
                )
            })
            .collect();
        assert!(records.contains(&(refused, ReportRecord::Refused("peer_not_authorized"))));
        assert!(records.contains(&(held, ReportRecord::Retry(RETRY_NO_MANAGER_PROJECT))));
        let (acks, outcomes) = hub_verdicts(&records);

        // The hub repeats its hold on every pull for as long as it applies.
        for pull in 0..4 {
            satellite
                .store
                .take_hub_reports_at(
                    hub_installation,
                    &acks,
                    &outcomes,
                    start + Duration::seconds(30 + 15 * pull),
                )
                .unwrap();
        }
        assert_eq!(
            failure_notice_rows(&satellite),
            2,
            "one refused and one held notice, however often the hold is repeated"
        );

        // The third report is never acknowledged and the deadline passes.
        let late = start + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS + 10);
        assert_eq!(
            satellite.store.sweep_hub_report_failures_at(late).unwrap(),
            1
        );
        assert_eq!(
            satellite.store.sweep_hub_report_failures_at(late).unwrap(),
            0
        );
        assert_eq!(failure_notice_rows(&satellite), 3);

        let inbox = failure_inbox(&satellite, seat);
        assert_eq!(inbox.len(), 3);
        for (report, failure, reason) in [
            (refused, "refused", "peer_not_authorized"),
            (held, "held", RETRY_NO_MANAGER_PROJECT),
            (
                stuck,
                "undelivered",
                SATELLITE_REPORT_REASON_HUB_NOT_ACKNOWLEDGING,
            ),
        ] {
            let notice = failure_of(&inbox, report);
            assert_eq!(notice.kind, "ledger_change");
            assert_eq!(notice.recipient_session_id, seat);
            assert_eq!(notice.state["failure"], failure);
            assert_eq!(notice.state["reason"], reason);
            assert_eq!(notice.state["informational_only"], true);
            assert_eq!(notice.state["label"], SATELLITE_REPORT_FAILURE_LABEL);
            let mut keys: Vec<&str> = notice
                .state
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "failure",
                    "informational_only",
                    "label",
                    "queued_at",
                    "reason",
                    "record_kind",
                    "report_id",
                    "report_kind",
                ],
                "the notice carries ids and typed reasons, never the report text"
            );
        }
        // The seat's own status read agrees with the notices.
        let status = satellite
            .store
            .hub_report_status_at(seat, late)
            .unwrap()
            .unwrap();
        let state_of = |id: Uuid| {
            status
                .reports
                .iter()
                .find(|entry| entry.report_id == id)
                .map(|entry| entry.state)
        };
        assert_eq!(state_of(refused), Some(SatelliteReportStateV1::Refused));
        assert_eq!(state_of(held), Some(SatelliteReportStateV1::Held));
        assert_eq!(state_of(stuck), Some(SatelliteReportStateV1::Undelivered));
    }

    #[test]
    fn a_report_no_hub_pulls_becomes_a_hub_not_pulling_notice_after_the_deadline() {
        let satellite = HubRig::new();
        let (_, seat) = declare_satellite_scope(&satellite);
        let start = start_1542();
        let stuck = queue_at(&satellite, seat, "RESULT stuck", start);
        let edge = start + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS);
        assert_eq!(
            satellite.store.sweep_hub_report_failures_at(edge).unwrap(),
            0
        );
        let late = edge + Duration::seconds(1);
        assert_eq!(
            satellite.store.sweep_hub_report_failures_at(late).unwrap(),
            1
        );
        assert_eq!(
            satellite.store.sweep_hub_report_failures_at(late).unwrap(),
            0
        );
        let inbox = failure_inbox(&satellite, seat);
        let notice = failure_of(&inbox, stuck);
        assert_eq!(notice.state["failure"], "undelivered");
        assert_eq!(
            notice.state["reason"],
            SATELLITE_REPORT_REASON_HUB_NOT_PULLING
        );
    }

    /// The notice is the obligation: it survives a restart (the outbox does
    /// not), a repeated verdict for a report the restart forgot adds nothing,
    /// and a re-appointment carries it to the new manager.
    #[test]
    fn a_failure_notice_survives_a_restart_and_follows_a_re_appointment() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let refused = queue_at(&rig, seat, "ENQUEUE refused", start);
        let outcomes = [SatelliteReportOutcomeV1 {
            report_id: refused,
            verdict: SatelliteReportVerdictV1::Refused,
            reason: "peer_not_authorized".into(),
        }];
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        rig.store
            .take_hub_reports_at(hub, &[refused], &outcomes, start + Duration::seconds(30))
            .unwrap();
        assert_eq!(failure_notice_rows(&rig), 1);
        // Queued but never acknowledged when the process dies.
        let in_flight = queue_at(
            &rig,
            seat,
            "RESULT in flight",
            start + Duration::seconds(31),
        );

        // Restart: a fresh process, the same database, an empty outbox.
        let HubRig {
            store,
            project,
            peer,
            pin,
        } = rig;
        drop(store);
        let rig = HubRig {
            store: Store::open(&database).unwrap(),
            project,
            peer,
            pin,
        };
        assert_eq!(failure_notice_rows(&rig), 1);
        // The in-flight report is gone with the old outbox; its durable
        // obligation tells the seat once, with the typed restart reason, and
        // the refused report (settled by its acknowledgement) adds nothing.
        let after = start + Duration::seconds(60);
        assert_eq!(rig.store.sweep_hub_report_failures_at(after).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 1);
        // A replayed acknowledgement and verdict for the refused report adds nothing.
        rig.store
            .take_hub_reports_at(hub, &[refused], &outcomes, start + Duration::seconds(75))
            .unwrap();
        assert_eq!(
            failure_notice_rows(&rig),
            2,
            "a replayed verdict adds nothing; the lost report is noticed once"
        );

        // The manager is re-appointed before it read the notice.
        let successor = rig.appoint();
        rig.store
            .reconcile_manager_notice_scope_retirements()
            .unwrap();
        let dump = failure_state_dump(&rig);
        assert_eq!(
            rig.store.adopt_orphaned_report_failures().unwrap(),
            2,
            "{dump}"
        );
        assert_eq!(rig.store.adopt_orphaned_report_failures().unwrap(), 0);
        let inbox = failure_inbox(&rig, successor);
        assert_eq!(inbox.len(), 2);
        let refused_notice = failure_of(&inbox, refused);
        assert_eq!(refused_notice.state["failure"], "refused");
        assert!(refused_notice.state["carried_over"].is_object());
        let lost_notice = failure_of(&inbox, in_flight);
        assert_eq!(lost_notice.state["failure"], "undelivered");
        assert_eq!(
            lost_notice.state["reason"],
            SATELLITE_REPORT_REASON_SATELLITE_RESTARTED
        );
    }

    /// With no authorized seat the failure is not lost: the report is settled
    /// refused, the notice stays due and is recorded once a seat exists.
    #[test]
    fn a_refusal_with_no_authorized_seat_stays_due_until_one_exists() {
        let rig = HubRig::new();
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let refused = queue_at(&rig, seat, "ENQUEUE refused", start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        // The declared scope is withdrawn: nobody is an authorized seat now.
        rig.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: vec![SatelliteUuidV1(hub)],
                ..Default::default()
            })
            .unwrap();
        let outcomes = [SatelliteReportOutcomeV1 {
            report_id: refused,
            verdict: SatelliteReportVerdictV1::Refused,
            reason: "peer_not_authorized".into(),
        }];
        rig.store
            .take_hub_reports_at(hub, &[refused], &outcomes, start + Duration::seconds(30))
            .unwrap();
        let now = start + Duration::seconds(45);
        assert_eq!(failure_notice_rows(&rig), 0);
        assert_eq!(rig.store.sweep_hub_report_failures_at(now).unwrap(), 0);

        let (hub, seat) = declare_satellite_scope(&rig);
        assert_eq!(rig.store.sweep_hub_report_failures_at(now).unwrap(), 1);
        assert_eq!(rig.store.sweep_hub_report_failures_at(now).unwrap(), 0);
        let _ = hub;
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["failure"], "refused");
    }

    /// A rig on a file database built the way the other file fixtures are (the
    /// migration-built template), with an appointed manager. Foreign keys are
    /// enforced on a file database and only `open_in_memory` seeds the D04 test
    /// project, so the project is inserted first. A reopen with `Store::open` is
    /// the restart.
    fn file_rig(database: &std::path::Path) -> HubRig {
        let store = Store::open_test_fixture(database).unwrap();
        let stamp = Utc::now();
        store
            .insert_project(&rsi_common::types::Project {
                id: rsid_store::store::d04_test_project_id(),
                name: "Satellite".into(),
                path: None,
                description: None,
                color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: stamp,
                updated_at: stamp,
            })
            .unwrap();
        let rig = HubRig::without_manager(store);
        rig.appoint();
        rig
    }

    /// The hub refused the report while the satellite had no authorized seat
    /// and the satellite then restarted: the typed refusal is still owed, and
    /// the first authorized seat (a re-appointed manager) gets exactly one
    /// notice carrying the hub's reason, not a generic restart one.
    #[test]
    fn a_refusal_made_with_no_seat_is_owed_across_a_restart_to_the_next_seat() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let refused = queue_at(&rig, seat, "ENQUEUE refused", start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        // No declared scope: nobody is an authorized seat when it is refused.
        rig.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: vec![SatelliteUuidV1(hub)],
                ..Default::default()
            })
            .unwrap();
        let outcomes = [SatelliteReportOutcomeV1 {
            report_id: refused,
            verdict: SatelliteReportVerdictV1::Refused,
            reason: "peer_not_authorized".into(),
        }];
        rig.store
            .take_hub_reports_at(hub, &[refused], &outcomes, start + Duration::seconds(30))
            .unwrap();
        assert_eq!(failure_notice_rows(&rig), 0);
        let (project, peer, pin) = (rig.project, rig.peer, rig.pin);
        drop(rig);

        // Restart: an empty outbox. Still no seat, so nothing is lost or sent.
        let rig = HubRig {
            store: Store::open(&database).unwrap(),
            project,
            peer,
            pin,
        };
        let later = start + Duration::seconds(60);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);

        // A manager is appointed and the scope declared again.
        let successor = rig.appoint();
        let (_, seat) = declare_satellite_scope(&rig);
        assert_eq!(seat, successor);
        let dump = failure_state_dump(&rig);
        assert_eq!(
            rig.store.sweep_hub_report_failures_at(later).unwrap(),
            1,
            "{dump}"
        );
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 1);
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], refused.to_string());
        assert_eq!(inbox[0].state["failure"], "refused");
        assert_eq!(inbox[0].state["reason"], "peer_not_authorized");
        assert_eq!(inbox[0].state["report_kind"], "RESULT");
        assert_eq!(inbox[0].recipient_session_id, seat);
    }

    // ---- #2453 review R1-R4 -------------------------------------------------

    fn withdraw_satellite_scope(rig: &HubRig, hub: Uuid) {
        rig.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: vec![SatelliteUuidV1(hub)],
                ..Default::default()
            })
            .unwrap();
    }

    /// The hub store's real verdict for `report`: from a known peer it is held
    /// (the hub has no manager yet), from an unknown one it is refused.
    fn hub_record(hub: &HubRig, report: &SatelliteReportV1, known_peer: bool) -> ReportRecord {
        let peer = if known_peer { hub.peer } else { Uuid::new_v4() };
        hub.store
            .record_satellite_report(peer, hub.pin, report, Utc::now())
            .unwrap()
    }

    fn reopen(rig: HubRig, database: &std::path::Path) -> HubRig {
        let HubRig {
            store,
            project,
            peer,
            pin,
        } = rig;
        drop(store);
        HubRig {
            store: Store::open(database).unwrap(),
            project,
            peer,
            pin,
        }
    }

    /// R1: the hub's acknowledgement is replayed (a lost reply) while no seat
    /// is authorized, the satellite restarts, and a successor is authorized.
    #[test]
    fn a_replayed_refusal_in_a_seat_gap_survives_a_restart_and_reaches_the_next_seat() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let hub = HubRig::without_manager(Store::open_in_memory().unwrap());
        let rig = file_rig(&database);
        let (hub_installation, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let refused = queue_at(&rig, seat, "RESULT refused", start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub_installation, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        assert_eq!(pulled.len(), 1);
        let record = hub_record(&hub, &pulled[0], false);
        assert_eq!(record, ReportRecord::Refused("peer_not_authorized"));
        let (acks, outcomes) = hub_verdicts(&[(refused, record)]);
        withdraw_satellite_scope(&rig, hub_installation);
        // The first reply is lost, so the hub sends the same verdict again.
        for pull in 0..2 {
            rig.store
                .take_hub_reports_at(
                    hub_installation,
                    &acks,
                    &outcomes,
                    start + Duration::seconds(30 + 15 * pull),
                )
                .unwrap();
        }
        assert_eq!(failure_notice_rows(&rig), 0);

        let rig = reopen(rig, &database);
        let successor = rig.appoint();
        let (_, seat) = declare_satellite_scope(&rig);
        assert_eq!(seat, successor);
        let later = start + Duration::seconds(120);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 1);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 1);
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], refused.to_string());
        assert_eq!(inbox[0].state["report_kind"], "RESULT");
        assert_eq!(inbox[0].state["failure"], "refused");
        assert_eq!(inbox[0].state["reason"], "peer_not_authorized");
    }

    /// R1: the satellite restarts before the hub's first verdict reaches it.
    #[test]
    fn a_refusal_that_reaches_a_restarted_satellite_is_kept_and_noticed() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let hub = HubRig::without_manager(Store::open_in_memory().unwrap());
        let rig = file_rig(&database);
        let (hub_installation, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let refused = queue_at(&rig, seat, "RESULT refused", start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub_installation, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        let record = hub_record(&hub, &pulled[0], false);
        let (acks, outcomes) = hub_verdicts(&[(refused, record)]);

        // The verdict arrives at a new process whose outbox is empty.
        let rig = reopen(rig, &database);
        rig.store
            .take_hub_reports_at(
                hub_installation,
                &acks,
                &outcomes,
                start + Duration::seconds(45),
            )
            .unwrap();
        assert_eq!(failure_notice_rows(&rig), 1);
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], refused.to_string());
        assert_eq!(inbox[0].state["failure"], "refused");
        assert_eq!(inbox[0].state["reason"], "peer_not_authorized");
    }

    /// R2: a retired failure notice is re-homed only to a current authorized
    /// reporting seat; a withdrawn scope or an empty allowlist keeps it owed.
    #[test]
    fn re_homing_a_failure_waits_for_the_satellite_scope_and_allowlist() {
        let rig = HubRig::new();
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let refused = queue_at(&rig, seat, "RESULT refused", start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        let outcomes = [SatelliteReportOutcomeV1 {
            report_id: refused,
            verdict: SatelliteReportVerdictV1::Refused,
            reason: "peer_not_authorized".into(),
        }];
        rig.store
            .take_hub_reports_at(hub, &[refused], &outcomes, start + Duration::seconds(30))
            .unwrap();
        assert_eq!(failure_notice_rows(&rig), 1);

        // The reporting scope is withdrawn, then the manager is re-appointed.
        withdraw_satellite_scope(&rig, hub);
        let successor = rig.appoint();
        rig.store
            .reconcile_manager_notice_scope_retirements()
            .unwrap();
        assert_eq!(rig.store.adopt_orphaned_report_failures().unwrap(), 0);
        // A scope with no allowlisted hub authorizes nobody either.
        rig.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                scope_projects: vec![SatelliteUuidV1(rig.project)],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rig.store.adopt_orphaned_report_failures().unwrap(), 0);
        assert!(failure_inbox(&rig, successor).is_empty());

        let (_, seat) = declare_satellite_scope(&rig);
        assert_eq!(seat, successor);
        assert_eq!(rig.store.adopt_orphaned_report_failures().unwrap(), 1);
        assert_eq!(rig.store.adopt_orphaned_report_failures().unwrap(), 0);
        let inbox = failure_inbox(&rig, successor);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], refused.to_string());
        assert!(inbox[0].state["carried_over"].is_object());
    }

    /// R2: a fixed session root that does not resolve to the replacement
    /// manager keeps the retired failure owed; naming the new seat releases it.
    #[test]
    fn re_homing_a_failure_does_not_reach_a_manager_a_fixed_root_scope_excludes() {
        let rig = HubRig::new();
        let hub = Uuid::new_v4();
        let root = rig
            .store
            .get_harness_manager(rig.project)
            .unwrap()
            .and_then(|config| config.current_session_id)
            .expect("a live seat");
        let declare_root = |root: Uuid| {
            rig.store
                .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                    allowed_hub_installations: vec![SatelliteUuidV1(hub)],
                    scope_roots: vec![SatelliteUuidV1(root)],
                    ..Default::default()
                })
                .unwrap();
        };
        declare_root(root);
        let start = start_1542();
        let refused = queue_at(&rig, root, "RESULT refused", start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        let outcomes = [SatelliteReportOutcomeV1 {
            report_id: refused,
            verdict: SatelliteReportVerdictV1::Refused,
            reason: "peer_not_authorized".into(),
        }];
        rig.store
            .take_hub_reports_at(hub, &[refused], &outcomes, start + Duration::seconds(30))
            .unwrap();
        assert_eq!(failure_notice_rows(&rig), 1);

        let successor = rig.appoint();
        rig.store
            .reconcile_manager_notice_scope_retirements()
            .unwrap();
        assert_eq!(rig.store.adopt_orphaned_report_failures().unwrap(), 0);
        assert!(failure_inbox(&rig, successor).is_empty());
        declare_root(successor);
        assert_eq!(rig.store.adopt_orphaned_report_failures().unwrap(), 1);
        assert_eq!(failure_inbox(&rig, successor).len(), 1);
    }

    /// R3: a real hub hold met while no seat is authorized stays owed through
    /// a later acknowledgement and a restart, with the hub's original reason.
    #[test]
    fn a_held_verdict_in_a_seat_gap_stays_owed_through_an_acknowledgement_and_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let hub = HubRig::without_manager(Store::open_in_memory().unwrap());
        let rig = file_rig(&database);
        let (hub_installation, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let held = queue_at(&rig, seat, "RESULT held", start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub_installation, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        let record = hub_record(&hub, &pulled[0], true);
        assert_eq!(record, ReportRecord::Retry(RETRY_NO_MANAGER_PROJECT));
        let (acks, outcomes) = hub_verdicts(&[(held, record)]);
        assert!(acks.is_empty());

        withdraw_satellite_scope(&rig, hub_installation);
        rig.store
            .take_hub_reports_at(
                hub_installation,
                &[],
                &outcomes,
                start + Duration::seconds(30),
            )
            .unwrap();
        // The hub then records the report and acknowledges it, still in the gap.
        rig.store
            .take_hub_reports_at(
                hub_installation,
                &[held],
                &[],
                start + Duration::seconds(45),
            )
            .unwrap();
        assert_eq!(failure_notice_rows(&rig), 0);

        let rig = reopen(rig, &database);
        let successor = rig.appoint();
        let (_, seat) = declare_satellite_scope(&rig);
        assert_eq!(seat, successor);
        let later = start + Duration::seconds(120);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 1);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 1);
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], held.to_string());
        assert_eq!(inbox[0].state["report_kind"], "RESULT");
        assert_eq!(inbox[0].state["failure"], "held");
        assert_eq!(inbox[0].state["reason"], RETRY_NO_MANAGER_PROJECT);
    }

    /// R3: an undelivered report observed while no seat is authorized keeps its
    /// observed reason across a restart (not the generic restart reason).
    #[test]
    fn an_undelivered_report_seen_in_a_seat_gap_keeps_its_reason_across_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let stuck = queue_at(&rig, seat, "RESULT stuck", start);
        withdraw_satellite_scope(&rig, hub);
        let late = start + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS + 10);
        assert_eq!(rig.store.sweep_hub_report_failures_at(late).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);

        let rig = reopen(rig, &database);
        let successor = rig.appoint();
        let (_, seat) = declare_satellite_scope(&rig);
        assert_eq!(seat, successor);
        rig.store.sweep_hub_report_failures_at(late).unwrap();
        rig.store.sweep_hub_report_failures_at(late).unwrap();
        assert_eq!(failure_notice_rows(&rig), 1);
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], stuck.to_string());
        assert_eq!(inbox[0].state["failure"], "undelivered");
        assert_eq!(
            inbox[0].state["reason"],
            SATELLITE_REPORT_REASON_HUB_NOT_PULLING
        );
    }

    /// R4: more unrouteable owed failures than one pass looks at cannot starve a
    /// routable one, including across a restart between passes.
    #[test]
    fn unrouteable_owed_failures_do_not_starve_a_routable_one_across_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let hub = Uuid::new_v4();
        let seat = rig
            .store
            .get_harness_manager(rig.project)
            .unwrap()
            .and_then(|config| config.current_session_id)
            .expect("a live seat");
        // A fixed root only: no declared project can route a stranger's report.
        rig.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: vec![SatelliteUuidV1(hub)],
                scope_roots: vec![SatelliteUuidV1(seat)],
                ..Default::default()
            })
            .unwrap();
        let start = start_1542();
        for index in 0..(OWED_SCAN_MAX + 2) {
            let queued = start - Duration::seconds(1_000 - index);
            rig.store
                .conn
                .execute(
                    "INSERT INTO satellite_report_obligations
                     (report_id,project_id,kind,queued_at,undelivered_reason)
                     VALUES(?1,?2,'result',?3,'hub_not_pulling')",
                    params![
                        Uuid::new_v4().to_string(),
                        Uuid::new_v4().to_string(),
                        queued.to_rfc3339_opts(SecondsFormat::Nanos, true),
                    ],
                )
                .unwrap();
        }
        let routable = queue_at(&rig, seat, "RESULT routable", start);
        let late = start + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS + 10);
        // The first pass fills with the oldest blocked rows and notices nothing.
        assert_eq!(rig.store.sweep_hub_report_failures_at(late).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);

        let rig = reopen(rig, &database);
        // The next pass reaches the routable failure and keeps the blocked ones owed.
        assert_eq!(rig.store.sweep_hub_report_failures_at(late).unwrap(), 1);
        assert_eq!(rig.store.sweep_hub_report_failures_at(late).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 1);
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], routable.to_string());
        let owed: i64 = rig
            .store
            .conn
            .query_row(
                "SELECT count(*) FROM satellite_report_obligations
                 WHERE undelivered_reason IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owed, OWED_SCAN_MAX + 2);
    }

    // ---- #2453 delta review D1/D2 -------------------------------------------

    fn current_seat(rig: &HubRig, project: Uuid) -> Uuid {
        rig.store
            .get_harness_manager(project)
            .unwrap()
            .and_then(|config| config.current_session_id)
            .expect("a live seat")
    }

    fn declare_projects(rig: &HubRig, hub: Uuid, projects: &[Uuid]) {
        rig.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: vec![SatelliteUuidV1(hub)],
                scope_projects: projects.iter().map(|id| SatelliteUuidV1(*id)).collect(),
                ..Default::default()
            })
            .unwrap();
    }

    /// D1: project A's failure is owned by A's reporting seat alone. While A's
    /// scope is withdrawn another declared project B must not receive it, and
    /// A's returning seat (after a restart) gets exactly one notice.
    #[test]
    fn a_projects_failure_never_goes_to_another_declared_project() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let hub = HubRig::without_manager(Store::open_in_memory().unwrap());
        let rig = file_rig(&database);
        let (project_b, seat_b) = rig.add_project_with_manager();
        let project_a = rig.project;
        let hub_installation = Uuid::new_v4();
        declare_projects(&rig, hub_installation, &[project_a, project_b]);
        let seat_a = current_seat(&rig, project_a);
        let start = start_1542();
        let refused = queue_at(&rig, seat_a, "RESULT refused", start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub_installation, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        let record = hub_record(&hub, &pulled[0], false);
        assert_eq!(record, ReportRecord::Refused("peer_not_authorized"));
        let (acks, outcomes) = hub_verdicts(&[(refused, record)]);

        // Only A's reporting scope goes away; B stays healthy and authorized.
        declare_projects(&rig, hub_installation, &[project_b]);
        rig.store
            .take_hub_reports_at(
                hub_installation,
                &acks,
                &outcomes,
                start + Duration::seconds(30),
            )
            .unwrap();
        assert_eq!(rig.store.sweep_hub_report_failures_at(start).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);
        assert!(failure_inbox(&rig, seat_b).is_empty());
        let owed = |rig: &HubRig| -> (Option<String>, Option<String>) {
            rig.store
                .conn
                .query_row(
                    "SELECT refusal_reason,project_id FROM satellite_report_obligations
                     WHERE report_id=?1",
                    [refused.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
        };
        assert_eq!(
            owed(&rig),
            (
                Some("peer_not_authorized".to_string()),
                Some(project_a.to_string())
            )
        );

        // Restart, then A's reporting scope returns.
        let rig = reopen(rig, &database);
        assert_eq!(rig.store.sweep_hub_report_failures_at(start).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);
        declare_projects(&rig, hub_installation, &[project_a, project_b]);
        assert_eq!(rig.store.sweep_hub_report_failures_at(start).unwrap(), 1);
        assert_eq!(rig.store.sweep_hub_report_failures_at(start).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 1);
        let inbox = failure_inbox(&rig, seat_a);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], refused.to_string());
        assert_eq!(inbox[0].state["report_kind"], "RESULT");
        assert_eq!(inbox[0].state["failure"], "refused");
        assert_eq!(inbox[0].state["reason"], "peer_not_authorized");
        assert_eq!(inbox[0].recipient_session_id, seat_a);
        assert!(failure_inbox(&rig, seat_b).is_empty());
    }

    /// D2: a trusted success acknowledgement (the hub's real Recorded and
    /// Duplicate) that reaches a restarted satellite settles delivery and never
    /// manufactures an undelivered failure.
    #[test]
    fn a_success_acknowledgement_after_a_restart_is_not_reported_as_a_failure() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let hub = HubRig::new();
        let rig = file_rig(&database);
        let (hub_installation, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let report_id = queue_at(&rig, seat, "RESULT recorded", start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub_installation, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        let recorded = hub_record(&hub, &pulled[0], true);
        assert_eq!(recorded, ReportRecord::Recorded);
        let (acks, outcomes) = hub_verdicts(&[(report_id, recorded)]);
        assert_eq!(acks, [report_id]);
        assert!(outcomes.is_empty());

        // The satellite restarts before the success acknowledgement arrives.
        let rig = reopen(rig, &database);
        rig.store
            .take_hub_reports_at(
                hub_installation,
                &acks,
                &outcomes,
                start + Duration::seconds(45),
            )
            .unwrap();
        assert_eq!(failure_notice_rows(&rig), 0);
        let settled = |rig: &HubRig| -> bool {
            rig.store
                .conn
                .query_row(
                    "SELECT settled_at IS NOT NULL FROM satellite_report_obligations
                     WHERE report_id=?1",
                    [report_id.to_string()],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(settled(&rig));

        // The hub's idempotent replay (a Duplicate) changes nothing.
        let duplicate = hub_record(&hub, &pulled[0], true);
        assert_eq!(duplicate, ReportRecord::Duplicate);
        let (acks, outcomes) = hub_verdicts(&[(report_id, duplicate)]);
        rig.store
            .take_hub_reports_at(
                hub_installation,
                &acks,
                &outcomes,
                start + Duration::seconds(60),
            )
            .unwrap();
        let later = start + Duration::seconds(300);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);
        assert!(failure_inbox(&rig, seat).is_empty());
    }

    const DEPLOY_SHA_1542: &str = "733484529e733484529e733484529e733484529e";

    fn start_1542() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn queue_deploy_ready_at(
        rig: &HubRig,
        seat: Uuid,
        home: &std::path::Path,
        at: DateTime<Utc>,
    ) -> Uuid {
        let staging = staging_root(home);
        std::fs::create_dir_all(staging.join("bin-1542")).unwrap();
        let request = AgentReportToHubRequestV1 {
            kind: SatelliteReportKindV1::DeployReady,
            text: format!("DEPLOY-READY {DEPLOY_SHA_1542}"),
            binaries_dir: Some(home_relative("bin-1542")),
        };
        rig.store
            .queue_hub_report_at_with_paths(seat, &request, at, Some(home), &staging)
            .unwrap()
            .report_id
    }

    fn obligation_settled(rig: &HubRig, report_id: Uuid) -> bool {
        rig.store
            .conn
            .query_row(
                "SELECT settled_at IS NOT NULL FROM satellite_report_obligations
                 WHERE report_id=?1",
                [report_id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn staged_dir_1542(home: &std::path::Path) -> String {
        std::fs::create_dir_all(staging_root(home).join("bin-1542")).unwrap();
        resolve_report_binaries_dir(&home_relative("bin-1542"), Some(home), &staging_root(home))
            .unwrap()
    }

    fn hub_deploy_1542(
        rig: &HubRig,
        state: DeployState,
        sha: &str,
        binaries_dir: &str,
        at: DateTime<Utc>,
    ) -> usize {
        rig.store
            .settle_deploy_ready_for_hub_deploy(state, sha, binaries_dir, at)
            .unwrap()
    }

    fn succeeded_local_deploys_1542(rig: &HubRig, owner: Uuid, at: DateTime<Utc>) {
        use rsid_store::store::agent_deploys::{
            NewDeploy, NewOperatorDeploy, deploy_fingerprint_with,
        };
        let operator = rig
            .store
            .insert_operator_deploy(
                &NewOperatorDeploy {
                    id: Uuid::new_v4(),
                    sha: DEPLOY_SHA_1542,
                    manifest: &[],
                    max_wait_secs: 60,
                    forced: false,
                },
                at,
            )
            .unwrap();
        assert!(
            rig.store
                .mark_agent_deploy_restarting(operator.id, at)
                .unwrap()
        );
        rig.store
            .settle_agent_deploy(operator.id, DeployState::Succeeded, None, at)
            .unwrap();
        let agent = rig
            .store
            .insert_agent_deploy(
                &NewDeploy {
                    id: Uuid::new_v4(),
                    owner_session_id: owner,
                    idempotency_key: "local-deploy-1542",
                    sha: DEPLOY_SHA_1542,
                    fingerprint: deploy_fingerprint_with(DEPLOY_SHA_1542, "bin-1542", 60, false),
                    manifest: &[],
                    max_wait_secs: 60,
                    interrupt_workers: false,
                },
                at,
            )
            .unwrap();
        assert!(
            rig.store
                .mark_agent_deploy_restarting(agent.id, at)
                .unwrap()
        );
        rig.store
            .settle_agent_deploy(agent.id, DeployState::Succeeded, None, at)
            .unwrap();
    }

    fn assert_reported_lost_after_restart_1542(
        rig: HubRig,
        database: &std::path::Path,
        hub: Uuid,
        seat: Uuid,
        report_id: Uuid,
        start: DateTime<Utc>,
    ) {
        assert!(!obligation_settled(&rig, report_id));
        let rig = reopen(rig, database);
        assert_eq!(
            rig.store
                .sweep_hub_report_failures_at(start + Duration::seconds(40))
                .unwrap(),
            0
        );
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(55))
            .unwrap();
        assert!(obligation_settled(&rig, report_id));
        assert_eq!(failure_notice_rows(&rig), 1);
        let inbox = failure_inbox(&rig, seat);
        let lost = failure_of(&inbox, report_id);
        assert_eq!(lost.state["failure"], "undelivered");
        assert_eq!(
            lost.state["reason"],
            SATELLITE_REPORT_REASON_SATELLITE_RESTARTED
        );
    }

    #[test]
    fn a_deploy_ready_the_hub_pulled_settles_delivered_when_its_ack_follows_the_restart_1542() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let report_id = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        assert_eq!(pulled[0].report_id, report_id);

        let rig = reopen(rig, &database);
        let first_tick = start + Duration::seconds(20);
        assert_eq!(
            rig.store.sweep_hub_report_failures_at(first_tick).unwrap(),
            0
        );
        assert!(!obligation_settled(&rig, report_id));

        rig.store
            .take_hub_reports_at(hub, &[report_id], &[], start + Duration::seconds(35))
            .unwrap();
        assert!(obligation_settled(&rig, report_id));
        let later = start + Duration::seconds(600);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);
        assert!(failure_inbox(&rig, seat).is_empty());
    }

    #[test]
    fn the_hubs_deploy_of_the_reported_sha_settles_the_deploy_ready_before_the_restart_1542() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let report_id = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        let dir = staged_dir_1542(directory.path());
        assert_eq!(pulled[0].binaries_dir.as_deref(), Some(dir.as_str()));
        let requested = start + Duration::seconds(18);
        assert_eq!(
            hub_deploy_1542(&rig, DeployState::Staged, DEPLOY_SHA_1542, &dir, requested),
            1
        );
        let settled_at: String = rig
            .store
            .conn
            .query_row(
                "SELECT settled_at FROM satellite_report_obligations WHERE report_id=?1",
                [report_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            settled_at,
            requested.to_rfc3339_opts(SecondsFormat::Nanos, true)
        );

        let rig = reopen(rig, &database);
        assert_eq!(
            rig.store
                .sweep_hub_report_failures_at(start + Duration::seconds(40))
                .unwrap(),
            0
        );
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(55))
            .unwrap();
        let later = start + Duration::seconds(600);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);
        assert!(failure_inbox(&rig, seat).is_empty());
    }

    #[test]
    fn an_operator_or_local_deploy_of_the_reported_sha_does_not_settle_a_deploy_ready_1542() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let report_id = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        succeeded_local_deploys_1542(&rig, seat, start + Duration::seconds(18));
        assert_reported_lost_after_restart_1542(rig, &database, hub, seat, report_id, start);
    }

    #[test]
    fn a_hub_deploy_requested_before_the_deploy_ready_does_not_settle_it_1542() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let dir = staged_dir_1542(directory.path());
        assert_eq!(
            hub_deploy_1542(&rig, DeployState::Staged, DEPLOY_SHA_1542, &dir, start),
            0
        );
        let report_id = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        assert_reported_lost_after_restart_1542(rig, &database, hub, seat, report_id, start);
    }

    #[test]
    fn a_failed_or_timed_out_hub_deploy_does_not_settle_a_deploy_ready_1542() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let report_id = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        let dir = staged_dir_1542(directory.path());
        let requested = start + Duration::seconds(18);
        for state in [DeployState::Failed, DeployState::TimedOut] {
            assert_eq!(
                hub_deploy_1542(&rig, state, DEPLOY_SHA_1542, &dir, requested),
                0
            );
        }
        assert!(rig.store.hub_reports.borrow().tracks(report_id));
        assert_reported_lost_after_restart_1542(rig, &database, hub, seat, report_id, start);
    }

    #[test]
    fn a_hub_deploy_of_another_sha_or_directory_does_not_settle_a_deploy_ready_1542() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let report_id = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();
        let dir = staged_dir_1542(directory.path());
        let requested = start + Duration::seconds(18);
        let other_sha = "0123456789abcdef0123456789abcdef01234567";
        let other_dir = format!("{dir}-other");
        for (sha, binaries_dir) in [
            (other_sha, dir.as_str()),
            (&DEPLOY_SHA_1542[..12], dir.as_str()),
            (DEPLOY_SHA_1542, other_dir.as_str()),
        ] {
            assert_eq!(
                hub_deploy_1542(&rig, DeployState::Staged, sha, binaries_dir, requested),
                0
            );
        }
        assert_reported_lost_after_restart_1542(rig, &database, hub, seat, report_id, start);
    }

    #[test]
    fn an_unacknowledged_deploy_ready_with_no_deploy_is_still_reported_lost_1542() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let deploy_ready = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        let result = queue_at(&rig, seat, "RESULT in flight", start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        assert_eq!(pulled.len(), 2);

        let rig = reopen(rig, &database);
        let first_tick = start + Duration::seconds(20);
        assert_eq!(
            rig.store.sweep_hub_report_failures_at(first_tick).unwrap(),
            0
        );
        assert_eq!(failure_notice_rows(&rig), 0);

        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(35))
            .unwrap();
        assert!(obligation_settled(&rig, deploy_ready));
        assert!(obligation_settled(&rig, result));
        assert_eq!(failure_notice_rows(&rig), 2);
        let inbox = failure_inbox(&rig, seat);
        for (report, kind) in [(deploy_ready, "DEPLOY-READY"), (result, "RESULT")] {
            let lost = failure_of(&inbox, report);
            assert_eq!(lost.state["report_kind"], kind);
            assert_eq!(lost.state["failure"], "undelivered");
            assert_eq!(
                lost.state["reason"],
                SATELLITE_REPORT_REASON_SATELLITE_RESTARTED
            );
        }
    }

    #[test]
    fn a_deploy_ready_is_reported_lost_once_no_hub_pull_comes_within_the_deadline_1542() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let report_id = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();

        let rig = reopen(rig, &database);
        let first_tick = start + Duration::seconds(20);
        assert_eq!(
            rig.store.sweep_hub_report_failures_at(first_tick).unwrap(),
            0
        );
        let within = first_tick + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS);
        assert_eq!(rig.store.sweep_hub_report_failures_at(within).unwrap(), 0);
        let past = within + Duration::seconds(1);
        assert_eq!(rig.store.sweep_hub_report_failures_at(past).unwrap(), 1);
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].state["report_id"], report_id.to_string());
        assert_eq!(
            inbox[0].state["reason"],
            SATELLITE_REPORT_REASON_SATELLITE_RESTARTED
        );
    }

    fn queue_enqueue_and_result_1549(rig: &HubRig, seat: Uuid, at: DateTime<Utc>) -> [Uuid; 2] {
        let enqueue = AgentReportToHubRequestV1 {
            binaries_dir: None,
            kind: SatelliteReportKindV1::Enqueue,
            text: format!("ENQUEUE {DEPLOY_SHA_1542} branch=rsi/w-1549"),
        };
        [
            rig.store
                .queue_hub_report_at(seat, &enqueue, at)
                .unwrap()
                .report_id,
            queue_at(rig, seat, "RESULT 1549 done", at),
        ]
    }

    #[test]
    fn enqueue_and_result_the_hub_pulled_settle_delivered_when_their_ack_follows_the_restart_1549()
    {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let reports = queue_enqueue_and_result_1549(&rig, seat, start);
        let pulled = rig
            .store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        assert_eq!(
            pulled
                .iter()
                .map(|report| report.report_id)
                .collect::<Vec<_>>(),
            reports
        );

        let rig = reopen(rig, &database);
        let first_tick = start + Duration::seconds(20);
        assert_eq!(
            rig.store.sweep_hub_report_failures_at(first_tick).unwrap(),
            0
        );
        let within = first_tick + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS);
        assert_eq!(rig.store.sweep_hub_report_failures_at(within).unwrap(), 0);

        let replied = rig
            .store
            .take_hub_reports_at(hub, &reports, &[], within + Duration::seconds(1))
            .unwrap()
            .reports;
        assert!(replied.is_empty());
        for report in reports {
            assert!(obligation_settled(&rig, report));
        }
        let later = start + Duration::seconds(600);
        assert_eq!(rig.store.sweep_hub_report_failures_at(later).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 0);
        assert!(failure_inbox(&rig, seat).is_empty());
    }

    #[test]
    fn enqueue_and_result_are_reported_lost_once_no_hub_pull_comes_within_the_deadline_1549() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("satellite.sqlite");
        let rig = file_rig(&database);
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let reports = queue_enqueue_and_result_1549(&rig, seat, start);
        rig.store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap();

        let rig = reopen(rig, &database);
        let first_tick = start + Duration::seconds(20);
        assert_eq!(
            rig.store.sweep_hub_report_failures_at(first_tick).unwrap(),
            0
        );
        let within = first_tick + Duration::seconds(SATELLITE_REPORT_UNDELIVERED_AFTER_SECS);
        assert_eq!(rig.store.sweep_hub_report_failures_at(within).unwrap(), 0);
        let past = within + Duration::seconds(1);
        assert_eq!(rig.store.sweep_hub_report_failures_at(past).unwrap(), 2);
        assert_eq!(rig.store.sweep_hub_report_failures_at(past).unwrap(), 0);
        let inbox = failure_inbox(&rig, seat);
        assert_eq!(inbox.len(), 2);
        for (report, kind) in reports.into_iter().zip(["ENQUEUE", "RESULT"]) {
            let lost = failure_of(&inbox, report);
            assert_eq!(lost.state["report_kind"], kind);
            assert_eq!(lost.state["failure"], "undelivered");
            assert_eq!(
                lost.state["reason"],
                SATELLITE_REPORT_REASON_SATELLITE_RESTARTED
            );
        }

        let late_ack = past + Duration::seconds(15);
        let replied = rig
            .store
            .take_hub_reports_at(hub, &reports, &[], late_ack)
            .unwrap()
            .reports;
        assert!(replied.is_empty());
        assert_eq!(failure_notice_rows(&rig), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_hub_deploy_naming_a_non_canonical_path_settles_the_deploy_ready_1549() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let raw = staging_root(home).join("bin-1542");
        std::fs::create_dir_all(&raw).unwrap();
        let link = home.join("bin-link");
        std::os::unix::fs::symlink(&raw, &link).unwrap();
        let canonical = staged_dir_1542(home);
        let start = start_1542();
        for hub_path in [
            format!("{canonical}/"),
            format!("{canonical}/../bin-1542"),
            raw.to_str().unwrap().to_string(),
            link.to_str().unwrap().to_string(),
        ] {
            let rig = HubRig::new();
            let (hub, seat) = declare_satellite_scope(&rig);
            let report_id = queue_deploy_ready_at(&rig, seat, home, start);
            rig.store
                .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
                .unwrap();
            assert_eq!(
                hub_deploy_1542(
                    &rig,
                    DeployState::Staged,
                    DEPLOY_SHA_1542,
                    &hub_path,
                    start + Duration::seconds(18),
                ),
                1,
                "{hub_path}"
            );
            assert!(obligation_settled(&rig, report_id), "{hub_path}");
        }
    }

    #[test]
    fn a_hub_deploy_before_the_hub_pulled_the_deploy_ready_leaves_it_deliverable_1549() {
        let directory = tempfile::tempdir().unwrap();
        let rig = HubRig::new();
        let (hub, seat) = declare_satellite_scope(&rig);
        let start = start_1542();
        let report_id = queue_deploy_ready_at(&rig, seat, directory.path(), start);
        let dir = staged_dir_1542(directory.path());
        let requested = start + Duration::seconds(5);
        assert_eq!(
            hub_deploy_1542(&rig, DeployState::Staged, DEPLOY_SHA_1542, &dir, requested),
            0
        );
        assert!(!obligation_settled(&rig, report_id));

        let pulled = rig
            .store
            .take_hub_reports_at(hub, &[], &[], start + Duration::seconds(15))
            .unwrap()
            .reports;
        assert_eq!(pulled.len(), 1);
        assert_eq!(pulled[0].report_id, report_id);
        assert_eq!(pulled[0].text, format!("DEPLOY-READY {DEPLOY_SHA_1542}"));
        assert_eq!(
            hub_deploy_1542(
                &rig,
                DeployState::Staged,
                DEPLOY_SHA_1542,
                &dir,
                start + Duration::seconds(18),
            ),
            1
        );
        assert!(obligation_settled(&rig, report_id));
    }

    /// The per-pass notice bound is enforced inside a multi-failure obligation.
    #[test]
    fn one_pass_records_at_most_the_notice_page_even_for_multi_failure_reports() {
        let rig = HubRig::new();
        declare_satellite_scope(&rig);
        let start = start_1542();
        // 6 reports with three owed failures each = 18 owed notices.
        for index in 0..6 {
            rig.store
                .conn
                .execute(
                    "INSERT INTO satellite_report_obligations
                     (report_id,project_id,kind,queued_at,held_reason,refusal_reason,
                      undelivered_reason)
                     VALUES(?1,?2,'result',?3,'manager_unavailable','report_invalid',
                            'hub_not_pulling')",
                    params![
                        Uuid::new_v4().to_string(),
                        rig.project.to_string(),
                        (start - Duration::seconds(10 - index))
                            .to_rfc3339_opts(SecondsFormat::Nanos, true),
                    ],
                )
                .unwrap();
        }
        assert_eq!(
            rig.store.sweep_hub_report_failures_at(start).unwrap(),
            FAILURE_PAGE
        );
        assert_eq!(failure_notice_rows(&rig), 16);
        // The rest stay owed and the next passes finish them without a repeat.
        assert_eq!(rig.store.sweep_hub_report_failures_at(start).unwrap(), 2);
        assert_eq!(rig.store.sweep_hub_report_failures_at(start).unwrap(), 0);
        assert_eq!(failure_notice_rows(&rig), 18);
    }
}
