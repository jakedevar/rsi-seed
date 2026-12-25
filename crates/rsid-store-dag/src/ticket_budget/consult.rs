use super::*;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rsi_common::types::ConsultResult;
use rsid_store::model_control::InvocationCompletion;
use rsid_store::store::StoreCompletionOutcome;
use rusqlite::{Transaction, TransactionBehavior};

pub struct ConsultReservation<'a> {
    pub caller: Uuid,
    pub incarnation: Uuid,
    pub sponsor: Uuid,
    pub rate_key: String,
    pub project: Uuid,
    pub note_issue: Uuid,
    pub inputs: &'a [Uuid],
    pub key: &'a str,
    pub request_hash: &'a [u8],
    pub context_hash: &'a [u8],
    pub head: &'a str,
    pub diff_base: Option<&'a str>,
    pub model: &'a str,
    pub bound: u64,
}

pub enum ConsultAdmission {
    New(Uuid),
    Replay(Uuid),
}

fn stamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub fn recover_startup(store: &Store, now: DateTime<Utc>) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    expire_in(store, &tx, now, Some(store.daemon_boot_id()))?;
    tx.commit()?;
    Ok(())
}

pub fn expire(store: &Store, now: DateTime<Utc>) -> Result<()> {
    if !store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM consult_requests WHERE state IN ('reserved','sending') AND expires_at<=?1)",
        [stamp(now)], |r| r.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    expire_in(store, &tx, now, None)?;
    tx.commit()?;
    Ok(())
}

fn expire_in(
    store: &Store,
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
    boot: Option<Uuid>,
) -> Result<()> {
    let rows = {
        let mut update = tx.prepare(
            "UPDATE consult_requests SET state=CASE state WHEN 'reserved' THEN 'unspent' ELSE 'unknown' END
             WHERE state IN ('reserved','sending') AND (expires_at<=?1 OR boot<>?2)
             RETURNING id,state,boot",
        )?;
        update
            .query_map(params![stamp(now), boot.map(|id| id.to_string())], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, state, row_boot) in rows {
        let id = id.parse().map_err(|_| denied("consult_invalid_identity"))?;
        // #9244: an old-boot sending row is local recovery, not provider evidence.
        let recovered = state == "unknown" && boot.is_some_and(|boot| row_boot != boot.to_string());
        let reason = if recovered {
            store.complete_model_invocation_in_tx(
                tx,
                id,
                &InvocationCompletion {
                    error_class: Some("consult_recovery_unknown".into()),
                    ..Default::default()
                },
                None,
            )?;
            "consult_recovery_unknown"
        } else if state == "unknown" {
            store.complete_model_invocation_in_tx(
                tx,
                id,
                &InvocationCompletion {
                    error_class: Some("consult_transport_unknown".into()),
                    ..Default::default()
                },
                None,
            )?;
            "consult_transport_unknown"
        } else {
            "consult_reservation_expired"
        };
        record_settlement(store, tx, id, now, Some(reason))?;
    }
    Ok(())
}

fn record_settlement(
    store: &Store,
    tx: &Transaction<'_>,
    id: Uuid,
    now: DateTime<Utc>,
    refusal: Option<&str>,
) -> Result<bool> {
    let row: Option<(String, String, String, String)> = tx
        .query_row(
            "SELECT r.caller,r.project,r.note_issue,d.inputs_json
         FROM consult_requests r JOIN consult_deliveries d ON d.consult=r.id
         WHERE r.id=?1 AND d.settled_at IS NULL AND d.inputs_json IS NOT NULL",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((caller, project, issue, inputs)) = row else {
        return Ok(false);
    };
    let parse = |raw: String| raw.parse().map_err(|_| denied("consult_invalid_identity"));
    let (caller, project, issue) = (parse(caller)?, parse(project)?, parse(issue)?);
    let visible = store.consult_delivery_scope(
        tx,
        caller,
        project,
        issue,
        &serde_json::from_str::<Vec<Uuid>>(&inputs)?,
    )?;
    tx.execute(
        "UPDATE consult_deliveries SET settled_at=?2,note_visible=?3,refusal=?4 WHERE consult=?1",
        params![id.to_string(), stamp(now), visible, refusal],
    )?;
    if visible {
        Store::arm_consult_wake(tx, id, caller, project, now)?;
    }
    Ok(visible)
}

pub fn replay(
    store: &Store,
    caller: Uuid,
    key: &str,
    hash: &[u8],
) -> Result<Option<ConsultResult>> {
    let found: Option<(String, Vec<u8>)> = store
        .conn
        .query_row(
            "SELECT id,request_hash FROM consult_requests WHERE caller=?1 AND request_key=?2",
            params![caller.to_string(), key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    found
        .map(|(id, stored)| {
            if stored != hash {
                return Err(denied("consult_idempotency_conflict"));
            }
            let id = id.parse().map_err(|_| denied("consult_invalid_identity"))?;
            Store::consult_result_in(&store.conn, id)
        })
        .transpose()
}

fn budgets(store: &Store, caller: Uuid, note: Uuid) -> Result<Vec<TicketBudget>> {
    let selected = store
        .issue_ticket_budget(note)?
        .ok_or_else(|| denied("consult_finite_ticket_required"))?;
    let mut all = store.session_ticket_budgets(caller, None)?;
    if !all.contains(&selected) {
        if all.iter().any(|b| b.issue_id == selected.issue_id) {
            return Err(denied(POLICY_CONFLICT));
        }
        all.push(selected);
    }
    Ok(all)
}

fn check_headroom(store: &Store, budget: &TicketBudget, bound: u64) -> Result<()> {
    let members = serde_json::to_string(&store.ticket_budget_members(budget)?)?;
    let pending: bool = store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM model_invocations WHERE session_id IN (SELECT value FROM json_each(?1))
         AND admission_status='admitted' AND status IN ('running','cancellation_requested'))", [members], |r| r.get(0))?;
    let spend = store.ticket_spend(budget)?;
    if pending || spend.unknown != 0 {
        return Err(denied(COST_UNKNOWN));
    }
    let used = (spend.known_usd * 1_000_000.0).ceil();
    if used >= u64::MAX as f64
        || (used as u64)
            .checked_add(bound)
            .is_none_or(|v| v > budget.limit_micro_usd)
    {
        return Err(denied(rsi_common::ticket_budget::EXHAUSTED));
    }
    Ok(())
}

pub fn reserve(
    store: &Store,
    tx: Transaction<'_>,
    r: &ConsultReservation<'_>,
    now: DateTime<Utc>,
) -> Result<ConsultAdmission> {
    expire_in(store, &tx, now, None)?;
    if let Some(result) = replay(store, r.caller, r.key, r.request_hash)? {
        tx.commit()?;
        return Ok(ConsultAdmission::Replay(result.consult_id));
    }
    let limited: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM consult_requests WHERE (rate_key=?1 OR caller=?3) AND
         (state IN ('reserved','sending') OR created_at>?2))",
        params![
            r.rate_key,
            stamp(now - Duration::minutes(1)),
            r.caller.to_string()
        ],
        |row| row.get(0),
    )?;
    if limited {
        return Err(denied("consult_rate_limited"));
    }
    let tickets = budgets(store, r.caller, r.note_issue)?;
    let id = Uuid::new_v4();
    for ticket in &tickets {
        check_headroom(store, ticket, r.bound)?;
    }
    tx.execute("INSERT INTO consult_requests(id,caller,incarnation,sponsor,rate_key,project,note_issue,request_key,request_hash,context_hash,head,diff_base,model,boot,reserved_micro,created_at,expires_at,state)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,'reserved')",
        params![id.to_string(),r.caller.to_string(),r.incarnation.to_string(),r.sponsor.to_string(),r.rate_key,
        r.project.to_string(),r.note_issue.to_string(),r.key,r.request_hash,r.context_hash,r.head,r.diff_base,
        r.model,store.daemon_boot_id().to_string(),r.bound,stamp(now),stamp(now+Duration::minutes(2))])?;
    tx.execute(
        "INSERT INTO consult_deliveries(consult,inputs_json) VALUES(?1,?2)",
        params![id.to_string(), serde_json::to_string(r.inputs)?],
    )?;
    for ticket in tickets {
        tx.execute(
            "INSERT INTO consult_tickets(ticket,consult) VALUES(?1,?2)",
            params![ticket.issue_id.to_string(), id.to_string()],
        )?;
    }
    tx.commit()?;
    Ok(ConsultAdmission::New(id))
}

pub fn claim(store: &Store, id: Uuid, caller: Uuid, note: Uuid, now: DateTime<Utc>) -> Result<()> {
    let tickets = budgets(store, caller, note)?;
    let count: usize = store.conn.query_row(
        "SELECT count(*) FROM consult_tickets WHERE consult=?1",
        [id.to_string()],
        |r| r.get(0),
    )?;
    if count != tickets.len() {
        return Err(denied("consult_ticket_changed"));
    }
    for ticket in tickets {
        let present: bool = store.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM consult_tickets WHERE ticket=?1 AND consult=?2)",
            params![ticket.issue_id.to_string(), id.to_string()],
            |r| r.get(0),
        )?;
        if !present {
            return Err(denied("consult_ticket_changed"));
        }
        check_headroom(store, &ticket, 0)?;
    }
    let changed = store.conn.execute("UPDATE consult_requests SET state='sending'
        WHERE id=?1 AND boot=?2 AND expires_at>?3 AND caller=?4 AND note_issue=?5 AND state='reserved'
        AND EXISTS(SELECT 1 FROM model_invocations WHERE id=?1 AND purpose='agent.consult' AND provider='Harness' AND backend='anthropic'
        AND model=consult_requests.model AND project_id=consult_requests.project AND admission_status='admitted' AND status='running')",
        params![id.to_string(),store.daemon_boot_id().to_string(),stamp(now),caller.to_string(),note.to_string()])?;
    if changed != 1 {
        return Err(denied("consult_claim_unavailable"));
    }
    Ok(())
}

pub fn finish(
    store: &Store,
    id: Uuid,
    answer: Option<&str>,
    cost: Option<u64>,
    completion: &InvocationCompletion,
    now: DateTime<Utc>,
) -> Result<bool> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let state = match (cost, answer) {
        (None, _) => "unknown",
        (Some(_), None) => "failed",
        (Some(_), Some(_)) => "completed",
    };
    let changed = tx.execute(
        "UPDATE consult_requests SET state=?2,cost_micro=?3,answer=?4
        WHERE id=?1 AND boot=?5 AND (state='sending' OR (state='unknown' AND ?3 IS NOT NULL))",
        params![
            id.to_string(),
            state,
            cost,
            answer,
            store.daemon_boot_id().to_string()
        ],
    )?;
    let armed = if changed == 1 {
        let outcome = if cost.is_some() {
            store.reconcile_consult_invocation_in_tx(&tx, id, completion)?
        } else {
            store.complete_model_invocation_in_tx(&tx, id, completion, None)?
        };
        if !matches!(outcome, StoreCompletionOutcome::Transitioned { .. }) {
            return Err(denied("consult_invocation_unavailable"));
        }
        let refusal = match state {
            "unknown" => Some("consult_transport_unknown"),
            "failed" => Some("consult_answer_unavailable"),
            _ => None,
        };
        let armed = record_settlement(store, &tx, id, now, refusal)?;
        if cost.is_some() {
            tx.execute(
                "UPDATE consult_deliveries SET reconciled_at=?2,refusal=?3
                 WHERE consult=?1 AND refusal='consult_transport_unknown'",
                params![id.to_string(), stamp(now), refusal],
            )?;
        }
        armed
    } else {
        false
    };
    tx.commit()?;
    Ok(armed)
}

pub fn release(store: &Store, id: Uuid, now: DateTime<Utc>) -> Result<bool> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE consult_requests SET state='unspent' WHERE id=?1 AND state='reserved'",
        [id.to_string()],
    )?;
    let armed = changed == 1 && record_settlement(store, &tx, id, now, Some("consult_unsent"))?;
    tx.commit()?;
    Ok(armed)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedConsultBilling {
    pub invocation_id: Uuid,
    pub evidence_id: Uuid,
    pub cost_micro_usd: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

pub fn reconcile_billing(
    store: &Store,
    evidence: &VerifiedConsultBilling,
    now: DateTime<Utc>,
) -> Result<ConsultResult> {
    let id = evidence.invocation_id;
    let facts = (
        evidence.cost_micro_usd,
        evidence.input_tokens,
        evidence.output_tokens,
    );
    // #8829: judged after the settled comparison, so a contradiction reads as a conflict.
    let well_formed = !evidence.evidence_id.is_nil()
        && [Some(facts.0), facts.1, facts.2]
            .into_iter()
            .flatten()
            .all(|value| i64::try_from(value).is_ok());
    let evidence_id = evidence.evidence_id.to_string();
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM consult_deliveries WHERE billing_evidence=?1 AND consult<>?2)",
        params![evidence_id, id.to_string()],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(denied("consult_billing_evidence_reused"));
    }
    type Ledger = (
        String,
        Option<u64>,
        Option<String>,
        Option<u64>,
        Option<u64>,
    );
    let prior: Option<Ledger> = tx.query_row(
        "SELECT r.state,r.cost_micro,d.billing_evidence,m.input_tokens,m.output_tokens
         FROM consult_requests r JOIN model_invocations m ON m.id=r.id
         LEFT JOIN consult_deliveries d ON d.consult=r.id
         WHERE r.id=?1 AND m.purpose='agent.consult' AND m.provider='Harness' AND m.backend='anthropic'
             AND m.admission_status='admitted' AND m.model=r.model AND m.project_id=r.project
             AND m.session_id IS NULL AND m.request_fingerprint=lower(hex(r.context_hash))",
        [id.to_string()], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
    ).optional()?;
    match prior {
        Some((_, Some(cost), bound, input, output)) => {
            if (cost, input, output) != facts
                || bound.as_ref().is_some_and(|bound| *bound != evidence_id)
            {
                return Err(denied("consult_billing_conflict"));
            }
            if bound.is_none() {
                if !well_formed {
                    return Err(denied("consult_billing_unavailable"));
                }
                bind_billing_evidence(&tx, id, &evidence_id, now)?;
            }
        }
        Some((state, None, None, ..)) if state == "unknown" && well_formed => {
            let completion = InvocationCompletion {
                input_tokens: evidence.input_tokens,
                output_tokens: evidence.output_tokens,
                estimated_cost_usd: Some(evidence.cost_micro_usd as f64 / 1_000_000.0),
                confidence: Some(rsi_common::model_control::ModelUsageConfidence::Measured),
                ..Default::default()
            };
            let outcome = store.reconcile_consult_invocation_in_tx(&tx, id, &completion)?;
            if !matches!(outcome, StoreCompletionOutcome::Transitioned { .. }) {
                return Err(denied("consult_billing_unavailable"));
            }
            tx.execute(
                "UPDATE consult_requests SET cost_micro=?2,state=CASE WHEN answer IS NULL THEN 'failed' ELSE 'completed' END WHERE id=?1",
                params![id.to_string(),evidence.cost_micro_usd],
            )?;
            bind_billing_evidence(&tx, id, &evidence_id, now)?;
            tx.execute(
                "UPDATE consult_deliveries SET refusal=CASE WHEN
                   (SELECT answer FROM consult_requests WHERE id=?1) IS NULL THEN 'consult_answer_unavailable' END
                 WHERE consult=?1",
                [id.to_string()],
            )?;
        }
        _ => return Err(denied("consult_billing_unavailable")),
    }
    let result = Store::consult_result_in(&tx, id)?;
    tx.commit()?;
    Ok(result)
}

fn bind_billing_evidence(
    tx: &Transaction<'_>,
    id: Uuid,
    evidence_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO consult_deliveries(consult,billing_evidence,reconciled_at)
         VALUES(?1,?2,?3) ON CONFLICT(consult) DO UPDATE SET billing_evidence=excluded.billing_evidence,
         reconciled_at=COALESCE(reconciled_at,excluded.reconciled_at)",
        params![id.to_string(), evidence_id, stamp(now)],
    )?;
    Ok(())
}

pub fn ordinary_admission(store: &Store, session: Uuid) -> Result<()> {
    if !store.conn.query_row("SELECT EXISTS(SELECT 1 FROM consult_requests WHERE state IN ('reserved','sending','unknown') LIMIT 1)",[],|r| r.get::<_,bool>(0))? { return Ok(()); }
    expire(store, Utc::now())?;
    for ticket in store.session_ticket_budgets(session, None)? {
        if store.conn.query_row("SELECT EXISTS(SELECT 1 FROM consult_tickets t JOIN consult_requests r ON r.id=t.consult
            WHERE t.ticket=?1 AND r.state IN ('reserved','sending','unknown'))",[ticket.issue_id.to_string()],|r| r.get::<_,bool>(0))? {
            return Err(denied(COST_UNKNOWN));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_releases_only_provably_unsent_reservations_and_retains_claim_identity() {
        let store = Store::open_in_memory().unwrap();
        let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
        let caller = Uuid::new_v4();
        let mut rows = Vec::new();
        for (state, outcome) in [
            ("reserved", "unspent"),
            ("sending", "unknown"),
            ("completed", "completed"),
        ] {
            let id = Uuid::new_v4();
            store.conn.execute("INSERT INTO consult_requests(id,caller,incarnation,sponsor,rate_key,project,note_issue,
                request_key,request_hash,context_hash,head,model,boot,reserved_micro,created_at,expires_at,state)
                VALUES(?1,?2,?2,?2,?2,?2,?2,?3,x'01',x'02','head','model',?4,100,?5,?6,?3)",
                params![id.to_string(),caller.to_string(),state,store.daemon_boot_id().to_string(),stamp(now),stamp(now+Duration::minutes(2))]).unwrap();
            rows.push((id, state, outcome));
        }
        store.set_daemon_boot_id(Uuid::new_v4()).unwrap();
        for _ in 0..2 {
            recover_startup(&store, now).unwrap();
        }
        for (id, key, outcome) in rows {
            assert_eq!(
                replay(&store, caller, key, &[1])
                    .unwrap()
                    .unwrap()
                    .consult_id,
                id
            );
            let state: String = store
                .conn
                .query_row(
                    "SELECT state FROM consult_requests WHERE id=?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(state, outcome);
        }
    }

    #[test]
    fn recovered_old_boot_sends_leave_provider_admission_available_9244() {
        let store = Store::open_in_memory().unwrap();
        let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
        let caller = Uuid::new_v4();
        let session = Uuid::new_v4();
        let old_boot = store.daemon_boot_id();
        let mut recovered = Vec::new();
        for index in 0..3 {
            let id = Uuid::new_v4();
            recovered.push(id);
            store
                .conn
                .execute(
                    "INSERT INTO model_invocations(id,purpose,invocation_kind,foreground,paid_risk,
                        admission_status,status,trigger_source,session_id,provider,model,created_at)
                     VALUES(?1,'agent.consult','direct_text','foreground','paid_capable',
                        'admitted','running','consult_recovery_test',?2,'Harness','test-model',?3)",
                    params![id.to_string(), session.to_string(), stamp(now)],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO consult_requests(id,caller,incarnation,sponsor,rate_key,project,note_issue,
                        request_key,request_hash,context_hash,head,model,boot,reserved_micro,created_at,expires_at,state)
                     VALUES(?1,?2,?2,?2,?2,?2,?2,?3,x'01',x'02','head','model',?4,100,?5,?6,'sending')",
                    params![
                        id.to_string(),
                        caller.to_string(),
                        format!("recovered-{index}"),
                        old_boot.to_string(),
                        stamp(now),
                        stamp(now + Duration::minutes(2))
                    ],
                )
                .unwrap();
        }
        store.set_daemon_boot_id(Uuid::new_v4()).unwrap();

        recover_startup(&store, now).unwrap();

        for id in &recovered {
            let state: String = store
                .conn
                .query_row(
                    "SELECT state FROM consult_requests WHERE id=?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                state, "unknown",
                "a recovered send keeps its billing state unknown"
            );
            let class: Option<String> = store
                .conn
                .query_row(
                    "SELECT error_class FROM model_invocations WHERE id=?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                class.as_deref(),
                Some("consult_recovery_unknown"),
                "restart recovery is daemon-local, not provider evidence"
            );
        }
        assert!(
            !store.model_circuit_refuses_launch("Harness").unwrap(),
            "three restart-recovered sends must not open the Harness circuit"
        );
        assert!(
            store
                .list_model_circuits()
                .unwrap()
                .iter()
                .all(|circuit| circuit.state == "closed"),
            "provider admission stays available after a consult recovery"
        );
    }
}
