//! #9544 Part 13: Claude `AskUserQuestion` publication and `AnswerQuestion` RPC.
use crate::daemon::Daemon;
use crate::launch::{ContinueInput, lock, refusal};
use rsi_common::ask_user_question_notice::UNDELIVERABLE_CODE;
use rsi_common::event_provenance::{
    ConversationEventProducerKindV1 as PK, ConversationEventProvenanceV1 as Prov,
};
use rsi_common::rpc::AnswerQuestionParams;
use rsi_common::types::{
    ConversationEvent, EventType, PendingQuestion, Role, Session, SessionProvider, SessionStatus,
};
use rsid_core::error::{DaemonError as E, Result};
use rsid_store::model_control::hash_request_fingerprint;
use rsid_store::store::{pending_questions::is_unanswerable_question_error, turns::AnswerTarget};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct TurnQuestions {
    pub ask_ids: HashSet<String>,
    pub pending: Option<PendingQuestion>,
}
fn err(code: &'static str, detail: impl Into<String>) -> Result<Value> {
    Err(refusal(code, detail))
}
fn detect(provider: SessionProvider, ev: &ConversationEvent) -> Option<PendingQuestion> {
    let ok = provider == SessionProvider::Claude
        && ev.event_type == EventType::ToolUse
        && ev.tool_name.as_deref() == Some("AskUserQuestion");
    let id = ok.then(|| ev.tool_use_id.as_deref()).flatten()?;
    if id.trim().is_empty() || id.contains('\0') {
        return None;
    }
    let q: PendingQuestion = serde_json::from_value((**ev.tool_input.as_ref()?).clone()).ok()?;
    (!q.questions.is_empty()).then_some(q)
}
pub(crate) async fn persist_turn_event(
    d: &Daemon,
    s: &mut Session,
    inv: (Uuid, &str),
    mut ev: ConversationEvent,
    tq: &mut TurnQuestions,
) -> Result<()> {
    // #9635: Sanitize live session bearers from `tool_input` before extracting or persisting a
    // #9635: pending question so `sessions.pending_question_json` and `pending_question_publications`
    // #9635: never persist a raw bearer.
    if let Some(input) = ev.tool_input.as_mut()
        && let Some(redacted) =
            rsi_common::session_token_redaction::redact_session_tokens_in_json(input)
    {
        **input = redacted;
    }
    if let Some(q) = detect(s.provider, &ev) {
        tq.ask_ids.extend(ev.tool_use_id.clone());
        let p = Prov {
            producer_kind: PK::ProviderOther,
            model_invocation_id: inv.0,
            provider_event_type: inv.1.into(),
        };
        d.persistence
            .publish_question_event(ev, Some(p), q.clone())
            .await?;
        (tq.pending, s.pending_question) = (Some(q.clone()), Some(q));
        return Ok(());
    }
    if ev.role == Some(Role::User) {
        (tq.pending, s.pending_question) = (None, None);
    }
    let is_err = ev.metadata.as_deref().and_then(|m| m["is_error"].as_bool()) == Some(true);
    let ask_id = ev.tool_use_id.as_deref();
    if tq.pending.is_some()
        && ev.event_type == EventType::ToolResult
        && is_err
        && ask_id.is_some_and(|id| tq.ask_ids.contains(id))
    {
        let mut m = ev
            .metadata
            .as_ref()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        m.insert("rsi_code".into(), UNDELIVERABLE_CODE.into());
        m.insert("question_pending".into(), true.into());
        ev.metadata = Some(Box::new(Value::Object(m)));
    }
    d.persistence.insert_event(ev).await.map(drop)
}
pub(crate) async fn check_answer_key(
    d: &Arc<Daemon>,
    s: Uuid,
    p: Uuid,
    fp: &str,
) -> Result<Option<Uuid>> {
    if let Some((ex, orig)) = lock(&d.turns.answer_keys).get(&(s, p)).cloned() {
        return if ex == fp {
            Ok(Some(orig))
        } else {
            Err(refusal("continue_idempotency_key_conflict", "reused"))
        };
    }
    let f = fp.to_string();
    let hit = d
        .read(move |db| db.check_durable_answer_key(s, p, &f))
        .await?;
    if let Some(orig) = hit {
        lock(&d.turns.answer_keys).insert((s, p), (fp.into(), orig));
    }
    Ok(hit)
}
pub async fn answer_question(d: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let p: AnswerQuestionParams = serde_json::from_value(params.clone())
        .map_err(|e| E::InvalidParam(format!("Invalid params: {e}")))?;
    let Some(pid) = p.publication_id.filter(|id| !id.is_nil()) else {
        return err("question_publication_required", "publication_id required");
    };
    if p.response_text.trim().is_empty() || p.response_text.contains('\0') {
        return Err(E::InvalidParam("invalid response_text".into()));
    }
    let encoded = format!("My answer to your question: {}", p.response_text);
    if encoded.len() > 96 * 1024 {
        return err("answer_too_large", format!("{} > 96 KiB", encoded.len()));
    }
    let (sid, s_id, p_id) = (p.session_id, p.session_id.to_string(), pid.to_string());
    let fp = hash_request_fingerprint(&["answer_question", &s_id, &p_id, &p.response_text]);
    let reply = |i, r| Ok(json!({"invocation_id": i, "delivery": "uncertain", "replayed": r}));
    if let Some(orig) = check_answer_key(d, sid, pid, &fp).await? {
        return reply(orig, true);
    }
    let spawns = d.sandboxes.hold_spawns().await;
    if let Some(orig) = check_answer_key(d, sid, pid, &fp).await? {
        return reply(orig, true);
    }
    let resume = crate::launch::reserve_resume(d, sid).await?;
    if let Some(p) = lock(&d.startup_preserved).get(&sid) {
        return err("startup_recovery_preserved", p.reason.clone());
    }
    use SessionStatus::*;
    match resume.session.status {
        WaitingApproval => {}
        Starting | Running => return err("session_turn_active", "active"),
        Archived => return Err(E::ContinuationTargetArchived(sid)),
        Deleted => return err("session_is_deleted", "Deleted"),
        s => return err("question_not_published", format!("session is {s:?}")),
    }
    let target = match d.read(move |s| s.pending_question_target(sid)).await {
        Ok(Some(t)) => t,
        Ok(None) => return err("question_not_published", "no published question"),
        Err(ref e) if is_unanswerable_question_error(e) => {
            let msg = e.to_string();
            d.write(move |s| s.clear_stale_pending_question_if_unanswerable(sid))
                .await?;
            return err("question_not_published", msg);
        }
        Err(e) => return Err(e),
    };
    let cur = target["publication_id"]
        .as_str()
        .and_then(|x| x.parse().ok());
    if cur != Some(pid) {
        let msg = format!("expected {cur:?}, got {pid}");
        return err("question_publication_stale", msg);
    }
    if resume.session.provider != SessionProvider::Claude {
        return err("question_not_published", "provider has no questions");
    }
    let Some(native) = resume.session.claude_session_id.clone() else {
        return err("continue_without_provider_session", "no native session");
    };
    crate::launch::refuse_old_harness_directory(&resume.session.working_dir)?;
    resume.reservation.validated();
    drop(spawns);
    let target = AnswerTarget {
        publication_id: pid,
        expected_target: target,
    };
    let input = ContinueInput::Answer {
        target,
        encoded,
        fp,
    };
    let (inv, rep) = crate::launch::start_answer_turn(d, resume, native, input).await?;
    reply(inv, rep)
}
