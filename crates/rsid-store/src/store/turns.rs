//! Turn-boundary persistence: resume summaries, durable continue/answer keys, and atomic `T`.
use super::pending_questions::{clear_pending_question_in_tx, is_unanswerable_question_error};
use super::{Store, row_mappers::str_to_session_status};
use chrono::{SecondsFormat, Utc};
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{ConversationEvent, EventType, Role, SessionStatus};
use rsid_core::error::{DaemonError as E, Result};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate, params,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub const ANSWER_MAIL_HOLD: &str = "answer_hold";

pub fn continue_setting_key(sid: Uuid, key: &str) -> String {
    format!("seed_continue_key:{sid}:{key}")
}
pub fn answer_setting_key(sid: Uuid, publication_id: Uuid) -> String {
    format!("seed_answer_key:{sid}:answer:{publication_id}")
}
fn refused(code: &'static str, detail: &str) -> E {
    E::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({"code": code, "detail": detail}),
    }
}
pub fn parse_durable_continue_key(raw: &str, fp: &str) -> Result<Option<Uuid>> {
    let corrupt = |d| refused("continue_key_corrupt", d);
    let dup = "continue_idempotency_key_conflict";
    let v: Value = serde_json::from_str(raw).map_err(|_| corrupt("json"))?;
    let s = |k| v.get(k).and_then(Value::as_str);
    let f = s("fingerprint").filter(|x| !x.is_empty());
    let id = s("invocation_id").and_then(|x| x.parse::<Uuid>().ok());
    match (s("state"), f, id) {
        (Some("released"), _, _) => Ok(None),
        (Some("accepted"), Some(f), Some(id)) if !id.is_nil() && f == fp => Ok(Some(id)),
        (Some("accepted"), Some(_), Some(id)) if !id.is_nil() => Err(refused(dup, "reused")),
        _ => Err(corrupt("invalid continue key")),
    }
}
fn check_setting_key_on(c: &Connection, sk: &str, fp: &str) -> Result<Option<Uuid>> {
    let q = "SELECT value FROM daemon_settings WHERE key=?1";
    let raw: Option<String> = c.query_row(q, [sk], |r| r.get(0)).optional()?;
    raw.map_or(Ok(None), |v| parse_durable_continue_key(&v, fp))
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionResumeSummary(pub i32, pub bool, pub i32);
pub struct AnswerTarget {
    pub publication_id: Uuid,
    pub expected_target: Value,
}
pub struct ContinueAttempt {
    pub ids: (Uuid, Uuid, Option<Uuid>),
    pub expected: (Option<String>, Option<String>),
    pub target: (Option<String>, Option<String>),
    pub query: String,
    pub key: Option<(String, String)>,
    pub message_id: Option<Uuid>,
    pub answer: Option<AnswerTarget>,
}
pub enum ContinueCommit {
    Committed(Result<i32>),
    Replayed(Uuid),
    RolledBack(E),
    Ambiguous(E),
}
fn setting_key_for(r: &ContinueAttempt) -> Option<(String, &str)> {
    let sid = r.ids.0;
    match (&r.answer, r.message_id, &r.key) {
        (Some(a), _, Some((_, fp))) => Some((answer_setting_key(sid, a.publication_id), fp)),
        (None, None, Some((k, fp))) => Some((continue_setting_key(sid, k), fp)),
        _ => None,
    }
}
type SRow = (String, Option<String>, Option<String>, Option<String>);
type TxOut = Result<std::result::Result<i32, Uuid>>;
fn run_attempt_tx(tx: &Transaction<'_>, r: &ContinueAttempt) -> TxOut {
    use SessionStatus::*;
    let (session_id, inv_id, prior_inv) = r.ids;
    if let Some((sk, fp)) = setting_key_for(r)
        && let Some(orig) = check_setting_key_on(tx, &sk, fp)?
    {
        return Ok(Err(orig));
    }
    let (sid, inv) = (session_id.to_string(), inv_id.to_string());
    let q = "SELECT status, model_invocation_id, model, effort FROM sessions WHERE id=?1";
    let map = |x: &rusqlite::Row| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?));
    let row: Option<SRow> = tx.query_row(q, [&sid], map).optional()?;
    let (st, prior, model, effort) = row.ok_or(E::SessionNotFound(session_id))?;
    match (r.answer.is_some(), str_to_session_status(&st)?) {
        (true, WaitingApproval) | (false, Completed | Interrupted | Failed) => {}
        (_, Archived) => return Err(E::ContinuationTargetArchived(session_id)),
        (true, Deleted) => return Err(refused("session_is_deleted", "Deleted")),
        (true, Completed | Interrupted | Failed) => {
            return Err(refused("question_not_published", &st));
        }
        (_, s) => return Err(refused("session_turn_active", &format!("{s:?}"))),
    }
    let cur = prior.as_deref().map(Uuid::parse_str).transpose();
    let cur = cur.map_err(|e| E::Store(e.to_string()))?;
    let oq = "SELECT EXISTS(SELECT 1 FROM model_invocations WHERE session_id=?1 AND status IN ('running','cancellation_requested') AND id!=?2)";
    if cur != prior_inv || tx.query_row(oq, params![&sid, &inv], |x| x.get::<_, bool>(0))? {
        return Err(refused("session_turn_active", "session binding changed"));
    }
    if (model, effort) != r.expected {
        return Err(E::Store("session choice changed".into()));
    }
    if let Some(ans) = &r.answer {
        let actual = match Store::pending_question_target_on(tx, session_id) {
            Ok(Some(t)) => t,
            Ok(None) => return Err(refused("question_not_published", "no published question")),
            Err(ref e) if is_unanswerable_question_error(e) => {
                return Err(refused("question_not_published", &e.to_string()));
            }
            Err(e) => return Err(e),
        };
        if actual != ans.expected_target {
            return Err(refused("question_publication_stale", "target changed"));
        }
    }
    let now = Utc::now();
    let nano = now.to_rfc3339_opts(SecondsFormat::Nanos, true);
    let pause_key = format!("manager_operator_pause:{sid}");
    if r.message_id.is_some()
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_settings WHERE key=?1 AND value<>'false')",
            [&pause_key],
            |x| x.get::<_, bool>(0),
        )?
    {
        return Err(refused("operator_paused", "session is paused"));
    }
    let upd = "UPDATE sessions SET status='Starting', model_invocation_id=?1, model=?2, effort=?3, stop_reason=NULL, terminal_reason=NULL, pending_question_json=NULL, updated_at=?4 WHERE id=?5";
    tx.execute(upd, params![&inv, &r.target.0, &r.target.1, &nano, &sid])?;
    clear_pending_question_in_tx(tx, session_id, &nano)?;
    super::error_disposition::clear_error_disposition_archived_on(tx, session_id)?;
    if r.answer.is_some() {
        let h = "INSERT INTO daemon_settings(key,value,updated_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value=CASE WHEN value='false' THEN ?2 ELSE value END, updated_at=excluded.updated_at";
        tx.execute(h, params![&pause_key, ANSWER_MAIL_HOLD, &nano])?;
    } else if r.message_id.is_none() {
        let p = "UPDATE daemon_settings SET value='false',updated_at=?2 WHERE key=?1 AND value!='false'";
        tx.execute(p, params![&pause_key, &nano])?;
    }
    let sq = "SELECT COALESCE(MAX(sequence),0)+1 FROM conversation_events WHERE session_id=?1";
    let sequence: i32 = tx.query_row(sq, [&sid], |x| x.get(0))?;
    let mut ev = ConversationEvent {
        id: 0,
        session_id,
        sequence,
        event_type: EventType::Message,
        role: Some(Role::User),
        content: r.query.clone(),
        tool_name: None,
        tool_input: None,
        created_at: now,
        offload_id: None,
        tool_use_id: None,
        metadata: None,
    };
    if let Some(mid) = r.message_id {
        let (content, meta) =
            super::operator_messages::mark_effect_possible_in_tx(tx, session_id, mid, now)?;
        (ev.content, ev.metadata) = (content, Some(Box::new(meta)));
    }
    Store::insert_event_in_transaction(tx, &ev, None)?;
    if let Some((sk, fp)) = setting_key_for(r) {
        let enc = json!({"state":"accepted","fingerprint":fp,"invocation_id":inv}).to_string();
        let kq = "INSERT INTO daemon_settings(key,value,updated_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at";
        tx.execute(kq, params![sk, enc, now.to_rfc3339()])?;
    }
    Ok(Ok(sequence))
}
impl Store {
    fn autocommit(&self) -> Result<()> {
        if !self.conn.is_autocommit() {
            return Err(E::Store("writer transaction still active".into()));
        }
        Ok(())
    }
    pub fn session_resume_summary(&self, sid: Uuid) -> Result<SessionResumeSummary> {
        let q = "SELECT COALESCE((SELECT MAX(sequence) FROM conversation_events WHERE session_id=?1),0)+1, EXISTS(SELECT 1 FROM conversation_events WHERE session_id=?1 AND LOWER(event_type) IN ('message','tooluse')), (SELECT COALESCE(MAX(turn_number),0) FROM turn_metrics WHERE session_id=?1)";
        let map = |x: &rusqlite::Row| Ok(SessionResumeSummary(x.get(0)?, x.get(1)?, x.get(2)?));
        Ok(self.conn.query_row(q, [sid.to_string()], map)?)
    }
    pub fn check_durable_continue_key(&self, sid: Uuid, k: &str, fp: &str) -> Result<Option<Uuid>> {
        self.autocommit()?;
        check_setting_key_on(&self.conn, &continue_setting_key(sid, k), fp)
    }
    pub fn check_durable_answer_key(&self, sid: Uuid, pid: Uuid, fp: &str) -> Result<Option<Uuid>> {
        self.autocommit()?;
        check_setting_key_on(&self.conn, &answer_setting_key(sid, pid), fp)
    }
    pub fn probe_continue_attempt_committed(&self, r: &ContinueAttempt) -> Result<bool> {
        self.autocommit()?;
        let (s, i) = (r.ids.0, r.ids.1);
        let inv = self.session_model_invocation_id(s)? == Some(i);
        let mq = "SELECT EXISTS(SELECT 1 FROM operator_messages WHERE id=?1 AND session_id=?2 AND state='effect_possible')";
        Ok(match (setting_key_for(r), r.message_id) {
            (_, Some(id)) => {
                inv && self
                    .conn
                    .query_row(mq, [id.to_string(), s.to_string()], |x| x.get(0))?
            }
            (Some((sk, f)), None) => inv || check_setting_key_on(&self.conn, &sk, f)? == Some(i),
            (None, None) => inv,
        })
    }
    pub fn settle_session_turn(
        &mut self,
        sid: Uuid,
        st: SessionStatus,
        msg: Option<(Uuid, bool)>,
        clear_hold: bool,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, Immediate)?;
        let (nano, wait) = (
            Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            st == SessionStatus::WaitingApproval,
        );
        if wait && Self::pending_question_target_on(&tx, sid)?.is_none() {
            return Err(E::InvalidParam("question_not_published".into()));
        }
        self.update_session_status(sid, st)?;
        if !wait {
            clear_pending_question_in_tx(&tx, sid, &nano)?;
        }
        if let Some((id, ok)) = msg {
            let sql = if ok {
                "UPDATE operator_messages SET state='delivered',updated_at=?1,delivered_at=?1 WHERE id=?2 AND state='effect_possible'"
            } else {
                "UPDATE operator_messages SET state='uncertain',updated_at=?1 WHERE id=?2 AND state IN ('dispatching','effect_possible')"
            };
            if tx.execute(sql, params![&nano, id.to_string()])? != 1 {
                return Err(E::InvalidParam("operator message un-settleable".into()));
            }
        }
        if clear_hold {
            let q =
                "UPDATE daemon_settings SET value='false',updated_at=?2 WHERE key=?1 AND value=?3";
            let k = format!("manager_operator_pause:{sid}");
            tx.execute(q, params![&k, &nano, ANSWER_MAIL_HOLD])?;
        }
        Ok(tx.commit()?)
    }
    pub fn commit_continue_attempt(&mut self, r: &ContinueAttempt) -> ContinueCommit {
        use ContinueCommit::*;
        let amb: E = {
            let Ok(tx) = Transaction::new_unchecked(&self.conn, Immediate) else {
                return RolledBack(E::Store("begin immediate failed".into()));
            };
            match run_attempt_tx(&tx, r) {
                Ok(Ok(s)) => match tx.commit() {
                    Ok(()) => return Committed(Ok(s)),
                    Err(e) => e.into(),
                },
                Ok(Err(o)) => return Replayed(o),
                Err(e) if tx.rollback().is_ok() => return RolledBack(e),
                Err(e) => e,
            }
        };
        if !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
            if !self.conn.is_autocommit()
                && let Some(p) = self.database_path().map(std::path::PathBuf::from)
                && let Ok(mut fresh) = Self::open_existing_recovery(&p, true)
                && fresh.conn.is_autocommit()
                && self.update_hooks.attach(&mut fresh.conn).is_ok()
            {
                self.conn = fresh.conn;
            }
        }
        match self.probe_continue_attempt_committed(r) {
            Ok(true) => Committed(Err(amb)),
            Ok(false) => RolledBack(amb),
            Err(pe) => Ambiguous(E::Store(format!("{amb}; probe: {pe}"))),
        }
    }
}
#[cfg(test)]
#[path = "turns_tests.rs"]
mod tests;
