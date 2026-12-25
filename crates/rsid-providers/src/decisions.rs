use crate::bus::EventBus;
use crate::config::RuntimeConfig;
use crate::error::DaemonError;
use crate::harness_api::decisions::{CALL_TIMEOUT, DecisionsClient};
use crate::openrouter_spend::{SpendEnforcer, SpendGuardedControl};
use crate::store::Store;
use async_trait::async_trait;
use rsi_common::decision::{
    DUPLICATE_ISSUE_KIND as KIND, DecisionAttach, DecisionBand, DecisionEndpoint, DecisionMode,
    DecisionUsage, DecisionsRequest, DecisionsResponse, DuplicateAnswer, DuplicatePolicy,
    DuplicateState, ENDPOINT_UNSET, ListSeal, REDACTION_UNAVAILABLE, decision_redactions,
    in_holdout, put_first_related, rank_candidates, seal_holds,
};
use rsi_common::decision_report::{
    DecisionAction, DecisionAnswerWrite, DecisionCandidate, DecisionRecord,
    DecisionReplayRequestV1, DecisionReportResultV1, DecisionReportV1, NewDecision,
    REPLAY_DEFAULT_ROWS, REPLAY_MAX_ROWS, compare_remap,
};
use rsi_common::decision_step::{DecisionStepAnswer, DecisionStepCall, SendFence};
use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose};
use rsi_common::rpc::AgentCreateIssueResult;
use rsid_ops::decision_reads::{gate, logged};
use rsid_store::model_control::call_control::{
    ModelCallControl, ModelCallKind, ModelCallSettlementWorker, ModelCallUsage,
    StoreBackedModelCallControl,
};
use rsid_store::model_control::registry::RuntimeExecutionRoute;
use rsid_store::model_control::{
    AdmissionDecision, ModelAdmissionRequest, admit_invocation, explicit_expected_usage,
};
use rsid_store_dag::prelude::DecisionLogStore;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Instant;
use uuid::Uuid;

const ANSWER_TOKEN_BOUND: u64 = 256;
pub const POLICY_CHANGED: &str = "policy_changed";

// #8226: only an open gate mints this, and transport consumes it, so the last check precedes the send.
#[must_use]
pub struct SendToken(());

// #8249: one check decides, and the token is minted as it resolves.
#[derive(Clone)]
pub struct SendGate {
    check: Arc<dyn Fn() -> futures::future::BoxFuture<'static, bool> + Send + Sync>,
}

impl SendGate {
    pub fn new<A, Fut>(check: A) -> Self
    where
        A: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = bool> + Send + 'static,
    {
        Self {
            check: Arc::new(move || Box::pin(check())),
        }
    }

    pub fn current(current: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self::new(move || std::future::ready(current()))
    }

    pub async fn open(&self) -> Option<SendToken> {
        (self.check)().await.then_some(SendToken(()))
    }
}

impl std::fmt::Debug for SendGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SendGate")
    }
}

#[derive(Debug, Clone)]
pub struct DecisionCall {
    pub project_id: Uuid,
    pub call_key: String,
    pub endpoint: DecisionEndpoint,
    pub request: DecisionsRequest,
    pub gate: SendGate,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionReply {
    pub response: Result<DecisionsResponse, &'static str>,
    pub latency_ms: i64,
}

#[async_trait]
pub trait DecisionAsker: Send + Sync {
    async fn ask(&self, call: DecisionCall) -> DecisionReply;
}

pub struct AdmittedDecisionAsker {
    pub store: Arc<rsid_core::store_lock::Mutex<Store>>,
    pub event_bus: Arc<EventBus>,
    pub config: Arc<RuntimeConfig>,
    // #7218: a held handle would stall the settlement worker's shutdown, so one is taken per call.
    pub settlements: Weak<ModelCallSettlementWorker>,
}

#[async_trait]
impl DecisionAsker for AdmittedDecisionAsker {
    async fn ask(&self, call: DecisionCall) -> DecisionReply {
        let started = Instant::now();
        let response = self.send(call).await;
        DecisionReply {
            response,
            latency_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        }
    }
}

impl AdmittedDecisionAsker {
    async fn send(&self, call: DecisionCall) -> Result<DecisionsResponse, &'static str> {
        let revision = self.config.duplicate_decision_revision();
        let hosted = call.endpoint == DecisionEndpoint::OpenRouter;
        if call.endpoint == DecisionEndpoint::Unset {
            return Err(ENDPOINT_UNSET);
        }
        if call.gate.open().await.is_none() {
            return Err(POLICY_CHANGED);
        }
        if hosted && crate::offline::is_offline() {
            return Err("offline");
        }
        let client = DecisionsClient::for_endpoint(&call.endpoint).map_err(|_| "client")?;
        let settlements = self
            .settlements
            .upgrade()
            .and_then(|worker| worker.handle().ok())
            .ok_or("shutting_down")?;
        let body = serde_json::to_vec(&call.request).map_err(|_| "client")?;
        let fingerprint = hex::encode(Sha256::digest(&body));
        let purpose = ModelInvocationPurpose::DecisionQuestion;
        let provider = if hosted { "OpenRouter" } else { "Local" };
        let model = call.request.model.clone();
        let owner = InvocationOwner {
            project_id: Some(call.project_id),
            ..Default::default()
        };
        let mut expected =
            explicit_expected_usage(purpose, Some(provider), None, Some(model.as_str()));
        expected.input_tokens = u64::try_from(body.len() / 3).unwrap_or(u64::MAX);
        expected.output_tokens = ANSWER_TOKEN_BOUND;
        expected.cache_creation_tokens = 0;
        expected.cache_read_tokens = 0;
        expected.reasoning_tokens = 0;
        expected.wall_time_ms = u64::try_from(CALL_TIMEOUT.as_millis()).unwrap_or(u64::MAX);
        let admission = ModelAdmissionRequest {
            explicit_endpoint: !hosted,
            purpose,
            provider: Some(provider.into()),
            model: Some(model.clone()),
            backend: Some("decisions".into()),
            effort: None,
            trigger: "decision".into(),
            owner: owner.clone(),
            dedup_key: Some(format!("{}:{}", purpose.as_str(), call.call_key)),
            request_fingerprint: Some(fingerprint.clone()),
            parent_invocation_id: None,
            retry_of_invocation_id: None,
            expected_usage: Some(expected),
            baseline_input_tokens: 0,
            baseline_output_tokens: 0,
            baseline_cache_creation_tokens: 0,
            baseline_cache_read_tokens: 0,
            baseline_reasoning_tokens: 0,
            baseline_embedding_input_count: 0,
            baseline_wall_time_ms: 0,
        };
        let permit = match admit_invocation(&self.store, admission, &self.event_bus).await {
            Ok(AdmissionDecision::Admitted(permit)) => permit,
            Ok(AdmissionDecision::Duplicate { .. }) => return Err("duplicate_call"),
            Err(error) => {
                tracing::warn!(%error, "decision call refused at admission");
                return Err("admission_refused");
            }
        };
        let mut control: Arc<dyn ModelCallControl> = Arc::new(StoreBackedModelCallControl::new(
            Arc::clone(&self.store),
            Arc::clone(&self.event_bus),
            settlements,
            owner,
            provider,
            Some(model),
            "decisions",
            None,
            "decision",
            permit,
            purpose,
            None,
            RuntimeExecutionRoute::DecisionsHttp,
        ));
        if hosted {
            control = Arc::new(SpendGuardedControl::new(
                control,
                SpendEnforcer::production(Arc::clone(&self.config), Arc::clone(&self.store)),
            ));
        }
        let admitted = control
            .admit(ModelCallKind::Primary, &call.call_key, &fingerprint, None)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "decision call refused before the send");
                if error.to_string().contains("openrouter_spend_cap") {
                    "spend_cap"
                } else {
                    "admission_refused"
                }
            })?;
        let (settlement, execution) = admitted.into_parts();
        // #8264: the request and credential are ready before the last check; only the dispatch follows it.
        let staged = (body, client.credential.current());
        let answered = match call.gate.open().await {
            Some(token) => {
                client
                    .decide(staged, execution, token, (&self.config, revision))
                    .await
            }
            None => Err(POLICY_CHANGED),
        };
        let stale = self.config.duplicate_decision_revision() != revision;
        let settled = match &answered {
            Ok(response) => {
                let usage = response.usage;
                control
                    .complete(
                        settlement,
                        ModelCallUsage {
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            estimated_cost_usd: if hosted { usage.cost } else { Some(0.0) },
                            ..ModelCallUsage::default()
                        },
                    )
                    .await
            }
            Err(code) => control.fail(settlement, code).await,
        };
        if let Err(error) = settled {
            tracing::error!(%error, "decision call usage not settled");
        }
        if stale && answered.is_ok() {
            Err(POLICY_CHANGED)
        } else {
            answered
        }
    }
}

pub struct Verdict {
    pub answer: Result<DuplicateAnswer, &'static str>,
    pub latency_ms: i64,
    pub usage: DecisionUsage,
}

pub async fn ask(
    asker: &dyn DecisionAsker,
    state: &DuplicateState,
    endpoint: &DecisionEndpoint,
    model: &str,
    remap: bool,
    (project_id, call_key): (Uuid, String),
    gate: SendGate,
) -> Verdict {
    let question = state.question(model, remap);
    let reply = asker
        .ask(DecisionCall {
            project_id,
            call_key,
            endpoint: endpoint.clone(),
            request: question.request.clone(),
            gate,
        })
        .await;
    Verdict {
        usage: reply
            .response
            .as_ref()
            .map(|response| response.usage)
            .unwrap_or_default(),
        answer: reply
            .response
            .and_then(|response| question.answer(&response)),
        latency_ms: reply.latency_ms,
    }
}

/// # Errors
/// The failure code the topology step records; every one of them takes the step's fallback edge.
pub async fn decide_step(
    asker: &dyn DecisionAsker,
    config: &Arc<RuntimeConfig>,
    call: DecisionStepCall,
    operator_list: &Path,
    wanted: SendFence,
) -> Result<DecisionStepAnswer, &'static str> {
    let (policy, revision) = config.duplicate_decision_snapshot();
    let model = policy
        .model
        .filter(|_| policy.topology)
        .ok_or("decision_disabled")?;
    let project_id = call.project_id.ok_or("no_project")?;
    let endpoint = policy.endpoint;
    if endpoint == DecisionEndpoint::Unset {
        return Err(ENDPOINT_UNSET);
    }
    let (redactions, seal) = decision_redactions(&endpoint, operator_list);
    let seal = seal.ok_or(REDACTION_UNAVAILABLE)?;
    let question = call.wire(&model, &redactions);
    let (live, sealed, list) = (
        Arc::clone(config),
        endpoint.clone(),
        operator_list.to_path_buf(),
    );
    let gate = SendGate::new(move || {
        let (wanted, live) = (wanted(), Arc::clone(&live));
        let (seal, sealed, list) = (seal.clone(), sealed.clone(), list.clone());
        async move {
            wanted.await
                && seal_holds(&seal, &sealed, &list)
                && live.duplicate_decision_revision() == revision
        }
    });
    let reply = asker
        .ask(DecisionCall {
            project_id,
            call_key: call.call_key,
            endpoint,
            request: question.request.clone(),
            gate,
        })
        .await;
    if config.duplicate_decision_revision() != revision {
        return Err(POLICY_CHANGED);
    }
    reply
        .response
        .and_then(|response| question.answer(&response))
}

/// # Errors
/// The request is out of range, the log cannot be read, or the send gate refuses.
pub async fn replay(
    shared: &rsid_core::store_lock::Mutex<Store>,
    asker: &dyn DecisionAsker,
    config: &Arc<RuntimeConfig>,
    request: &DecisionReplayRequestV1,
    operator_list: &Path,
) -> crate::error::Result<DecisionReportResultV1> {
    let refuse = |code: &str| DaemonError::InvalidParam(code.to_string());
    let (policy, revision) = config.duplicate_decision_snapshot();
    let model = request
        .model
        .clone()
        .or_else(|| policy.model.clone())
        .ok_or_else(|| refuse("decision_replay_needs_model"))?;
    let endpoint = match &request.endpoint {
        Some(url) => DecisionEndpoint::parse(url).map_err(DaemonError::InvalidParam)?,
        None => policy.endpoint.clone(),
    };
    if endpoint == DecisionEndpoint::Unset {
        return Err(refuse(ENDPOINT_UNSET));
    }
    let limit = request.limit.unwrap_or(REPLAY_DEFAULT_ROWS);
    if !(1..=REPLAY_MAX_ROWS).contains(&limit) {
        return Err(refuse("decision_replay_limit_out_of_range"));
    }
    let store = shared.lock().await;
    let rows = logged(&store, request.since, request.until, limit, true)?;
    let gate = gate(&store, &policy)?;
    drop(store);
    let (redactions, seal) = decision_redactions(&endpoint, operator_list);
    let Some(seal) = seal else {
        return Err(refuse("decision_replay_redaction_unavailable"));
    };
    let run = Uuid::new_v4();
    let (mut original, mut remapped) = (Vec::new(), Vec::new());
    for row in rows {
        let Some(state) = row.state.filter(|state| !state.candidates.is_empty()) else {
            continue;
        };
        let state = state.redacted_again(&redactions);
        for remap in [false, true] {
            if remap && !request.remap {
                continue;
            }
            let key = format!("replay:{run}:{}:{remap}", row.record.id);
            let call = (row.project_id, key);
            let (seal, endpoint_now, list) =
                (seal.clone(), endpoint.clone(), operator_list.to_path_buf());
            let live = Arc::clone(config);
            let send = SendGate::current(move || {
                seal_holds(&seal, &endpoint_now, &list)
                    && live.duplicate_decision_revision() == revision
            });
            let mut verdict = ask(asker, &state, &endpoint, &model, remap, call, send).await;
            if config.duplicate_decision_revision() != revision {
                verdict.answer = Err(POLICY_CHANGED);
            }
            // #7218: a gate refusal repeats for every row, so the run stops and says so.
            if let Err(
                code @ (POLICY_CHANGED | "offline" | "spend_cap" | "admission_refused"
                | "shutting_down"),
            ) = verdict.answer
            {
                return Err(refuse(&format!("decision_replay_refused: {code}")));
            }
            let replayed = DecisionRecord {
                model: Some(model.clone()),
                endpoint: Some(endpoint.url().to_string()),
                failure: verdict.answer.as_ref().err().map(|c| (*c).to_string()),
                answer: verdict.answer.ok(),
                ..row.record.clone()
            };
            [&mut original, &mut remapped][usize::from(remap)].push(replayed);
        }
    }
    let comparison = request
        .remap
        .then(|| compare_remap(&original, &remapped, request.split_at));
    Ok(DecisionReportResultV1::new(
        DecisionReportV1::build("replay", &original, request.split_at),
        comparison,
        gate,
    ))
}

pub type SharedStore = Arc<rsid_core::store_lock::Mutex<Store>>;
pub type AskFirst = (Box<Planned>, Arc<dyn DecisionAsker>);
pub type LivePolicy = Arc<dyn Fn() -> DuplicatePolicy + Send + Sync>;
pub type FilingAuthority = Arc<dyn Fn(&Store) -> bool + Send + Sync>;

#[derive(Clone, Copy)]
pub struct Filing<'a> {
    pub shared: &'a SharedStore,
    pub authority: &'a FilingAuthority,
    pub caller: Uuid,
    pub key: &'a str,
    pub issue_id: Uuid,
    pub project_id: Uuid,
    pub title: &'a str,
    pub body: &'a str,
    pub labels: &'a [String],
    pub distinct_from: &'a [u32],
    pub reader: bool,
    pub live: &'a LivePolicy,
    pub operator_list: &'a Path,
}

#[derive(Clone)]
pub struct Planned {
    project_id: Uuid,
    issue_id: Uuid,
    caller: Uuid,
    policy: DuplicatePolicy,
    live: LivePolicy,
    authority: FilingAuthority,
    shared: SharedStore,
    state: DuplicateState,
    candidates: Vec<DecisionCandidate>,
    holdout: bool,
    seal: Option<ListSeal>,
    operator_list: PathBuf,
    blocking: bool,
}

pub struct Answered {
    planned: Box<Planned>,
    verdict: Verdict,
}

pub enum Turn {
    Ask(Box<Planned>),
    Write(Pending),
}

#[derive(Default)]
pub struct Pending {
    planned: Option<Box<Planned>>,
    verdict: Option<Verdict>,
    pub attach: Option<DecisionAttach>,
    advise: bool,
}

// #7218: a decision is advice; every failure here files the report as usual.
pub fn before_write(
    store: &Store,
    can_ask: bool,
    filing: Filing<'_>,
    answered: Option<Answered>,
) -> Turn {
    // #8016: a caller that cannot read the project's Issues gets no decision over their text.
    if !filing.reader {
        return Turn::Write(Pending::default());
    }
    let policy = (filing.live)();
    if let Some(Answered {
        mut planned,
        mut verdict,
    }) = answered
    {
        // #8214: an answer obtained for another route, project or candidate set is dropped, advice included.
        if planned.project_id != filing.project_id || !planned.authorized(store) {
            return Turn::Write(Pending::default());
        }
        let first = planned.policy.route_holds(&policy, true);
        let admitted = first && gate(store, &policy).is_ok_and(|gate| gate.is_ok());
        // #8264: the live setting, read after every Store query, is the one admission and banding used.
        let current = first && (filing.live)() == policy;
        if current {
            planned.policy = policy.clone();
        } else if verdict.answer.is_ok() {
            verdict.answer = Err(POLICY_CHANGED);
        }
        let attach = verdict.answer.as_ref().ok().and_then(|answer| {
            let number = answer.choice?;
            let acts = admitted && current && planned.policy.band(answer) == DecisionBand::Attach;
            acts.then_some(DecisionAttach {
                number,
                applied: false,
            })
        });
        return Turn::Write(Pending {
            planned: Some(planned),
            verdict: Some(verdict),
            attach,
            advise: admitted && current,
        });
    }
    match plan(store, &policy, can_ask, filing) {
        Ok(Some(planned)) if planned.blocking => Turn::Ask(planned),
        Ok(planned) => Turn::Write(Pending {
            planned,
            ..Pending::default()
        }),
        Err(error) => {
            tracing::warn!(%error, "duplicate decision not planned; filing as usual");
            Turn::Write(Pending::default())
        }
    }
}

fn plan(
    store: &Store,
    policy: &DuplicatePolicy,
    can_ask: bool,
    filing: Filing<'_>,
) -> crate::error::Result<Option<Box<Planned>>> {
    if store.agent_issue_filing_recorded(filing.caller, filing.issue_id, filing.key)? {
        return Ok(None);
    }
    let mut open = Vec::new();
    let listed = store.decision_candidates(filing.project_id)?;
    let ids: Vec<Uuid> = listed.iter().map(|candidate| candidate.id).collect();
    // #8213: only an Issue the filer may get by hand is ranked, read or sent.
    let readable = store.agent_reads_issues(filing.caller, filing.project_id, &ids)?;
    for candidate in listed {
        let distinct = filing
            .distinct_from
            .iter()
            .any(|number| i64::from(*number) == candidate.number);
        if candidate.id != filing.issue_id && !distinct && readable.contains(&candidate.id) {
            let (number, title) = (candidate.number, candidate.title.clone());
            open.push((candidate, number, title));
        }
    }
    let candidates = rank_candidates(filing.title, open);
    let texts = candidates
        .iter()
        .map(|candidate| {
            Ok((
                candidate.number,
                candidate.title.clone(),
                store
                    .get_issue(candidate.id)?
                    .map(|issue| issue.body)
                    .unwrap_or_default(),
            ))
        })
        .collect::<crate::error::Result<Vec<_>>>()?;
    let (redactions, seal) = decision_redactions(&policy.endpoint, filing.operator_list);
    let state = DuplicateState::build(
        filing.title,
        filing.body,
        filing.labels,
        &texts,
        &redactions,
    );
    let holdout = policy.mode == DecisionMode::Act && in_holdout(&filing.issue_id.to_string());
    let blocking = can_ask
        && seal.is_some()
        && !holdout
        && !candidates.is_empty()
        && policy.mode == DecisionMode::Act
        && gate(store, policy)?.is_ok();
    Ok(Some(Box::new(Planned {
        project_id: filing.project_id,
        issue_id: filing.issue_id,
        caller: filing.caller,
        policy: policy.clone(),
        live: Arc::clone(filing.live),
        authority: Arc::clone(filing.authority),
        shared: Arc::clone(filing.shared),
        state,
        candidates,
        holdout,
        seal,
        operator_list: filing.operator_list.to_path_buf(),
        blocking,
    })))
}

impl Planned {
    pub async fn answered(self: Box<Self>, asker: &dyn DecisionAsker) -> Answered {
        let verdict = self.ask(asker, true).await;
        Answered {
            planned: self,
            verdict,
        }
    }

    // #8214: the filer still holds its route, its filing authority and a full read of every candidate sent.
    fn authorized(&self, store: &Store) -> bool {
        #[cfg(any(test, feature = "test-seam"))]
        pause_at(&self.operator_list, "authority");
        let sent: Vec<Uuid> = self
            .candidates
            .iter()
            .map(|candidate| candidate.id)
            .collect();
        (self.authority)(store)
            && store
                .agent_reads_issues(self.caller, self.project_id, &sent)
                .is_ok_and(|readable| sent.iter().all(|id| readable.contains(id)))
    }

    fn list_holds(&self) -> bool {
        #[cfg(any(test, feature = "test-seam"))]
        pause_at(&self.operator_list, "list");
        self.seal
            .as_ref()
            .is_some_and(|seal| seal_holds(seal, &self.policy.endpoint, &self.operator_list))
    }

    fn send_gate(self: &Arc<Self>, acting: bool) -> SendGate {
        let planned = Arc::clone(self);
        SendGate::new(move || {
            let planned = Arc::clone(&planned);
            async move {
                if !planned.list_holds() {
                    return false;
                }
                let store = planned.shared.lock().await;
                // #8264: one guard: list recheck (#8226), authority (#8249), then the live route last.
                planned.list_holds()
                    && planned.authorized(&store)
                    && planned.policy.route_holds(&(planned.live)(), acting)
            }
        })
    }

    async fn ask(&self, asker: &dyn DecisionAsker, acting: bool) -> Verdict {
        let model = self.policy.model.clone().unwrap_or_default();
        let gate = Arc::new(self.clone()).send_gate(acting);
        ask(
            asker,
            &self.state,
            &self.policy.endpoint,
            &model,
            false,
            (self.project_id, self.issue_id.to_string()),
            gate,
        )
        .await
    }
}

fn record_answer(store: &Store, row: Uuid, policy: &DuplicatePolicy, verdict: &Verdict) {
    let answer = verdict.answer.as_ref().map_err(|code| *code);
    let written = store.record_decision_answer(
        row,
        &DecisionAnswerWrite {
            model: policy.model.as_deref().unwrap_or_default(),
            endpoint: policy.endpoint.url(),
            answer,
            band: answer.ok().map(|answer| policy.band(answer)),
            latency_ms: Some(verdict.latency_ms),
            input_tokens: verdict
                .usage
                .input_tokens
                .and_then(|tokens| i64::try_from(tokens).ok()),
            cost_usd: verdict.usage.cost,
        },
    );
    if let Err(error) = written {
        tracing::warn!(%error, "duplicate decision answer not recorded");
    }
}

impl Pending {
    pub fn after_write(
        self,
        store: &Store,
        asker: Option<&Arc<dyn DecisionAsker>>,
        disclose: bool,
        result: &mut AgentCreateIssueResult,
    ) {
        let Some(planned) = self.planned else {
            return;
        };
        let action = if self.attach.is_some_and(|attach| attach.applied) {
            DecisionAction::ModelAttached
        } else if result.evidence_added_to.is_some() {
            DecisionAction::EvidenceAdded
        } else if result.recorded_in_overflow.is_some() {
            DecisionAction::Overflow
        } else if result.deduplicated {
            DecisionAction::TitleDeduplicated
        } else {
            DecisionAction::Filed
        };
        let row = store.record_decision(&NewDecision {
            kind: KIND,
            project_id: planned.project_id,
            subject_key: &planned.issue_id.to_string(),
            state: &planned.state,
            mode: planned.policy.mode,
            holdout: planned.holdout,
            action,
            action_issue_id: result.issue.id,
        });
        let row = match row {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "duplicate decision not logged");
                return;
            }
        };
        if let Some(verdict) = self.verdict {
            record_answer(store, row, &planned.policy, &verdict);
            if disclose && self.advise && action == DecisionAction::Filed {
                advise(store, &planned, &verdict, result);
            }
            return;
        }
        let asker = match asker {
            Some(asker)
                if planned.policy.mode != DecisionMode::Off && !planned.candidates.is_empty() =>
            {
                Arc::clone(asker)
            }
            _ => return,
        };
        if planned.seal.is_none() {
            let code = if planned.policy.endpoint == DecisionEndpoint::Unset {
                ENDPOINT_UNSET
            } else {
                REDACTION_UNAVAILABLE
            };
            let verdict = Verdict {
                answer: Err(code),
                latency_ms: 0,
                usage: DecisionUsage::default(),
            };
            record_answer(store, row, &planned.policy, &verdict);
            return;
        }
        tokio::spawn(async move {
            let mut verdict = planned.ask(asker.as_ref(), false).await;
            let store = planned.shared.lock().await;
            let stale = !planned.authorized(&store)
                || !planned.policy.route_holds(&(planned.live)(), false);
            if verdict.answer.is_ok() && stale {
                verdict.answer = Err(POLICY_CHANGED);
            }
            record_answer(&store, row, &planned.policy, &verdict);
        });
    }
}

fn advise(
    store: &Store,
    planned: &Planned,
    verdict: &Verdict,
    result: &mut AgentCreateIssueResult,
) {
    let Ok(answer) = verdict.answer.as_ref() else {
        return;
    };
    if planned.policy.band(answer) == DecisionBand::File {
        return;
    }
    let Some(chosen) = planned
        .candidates
        .iter()
        .find(|candidate| Some(candidate.number) == answer.choice)
    else {
        return;
    };
    let Ok(Some(issue)) = store.get_issue(chosen.id) else {
        return;
    };
    put_first_related(&mut result.possibly_related, issue, &result.issue);
}

#[cfg(any(test, feature = "test-seam"))]
pub type Probe = (
    PathBuf,
    &'static str,
    Arc<tokio::sync::Notify>,
    std::sync::mpsc::Receiver<()>,
);

#[cfg(any(test, feature = "test-seam"))]
pub static PROBES: std::sync::Mutex<Vec<Probe>> = std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "test-seam"))]
fn pause_at(path: &Path, at: &str) {
    let mut probes = PROBES.lock().unwrap();
    if let Some(index) = probes.iter().position(|p| p.0 == path && p.1 == at) {
        let (.., entered, release) = probes.swap_remove(index);
        drop(probes);
        entered.notify_one();
        let _ = release.recv();
    }
}

#[cfg(test)]
#[path = "decisions_tests.rs"]
mod tests;
