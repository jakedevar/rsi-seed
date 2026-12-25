//! Finite ticket budget enforcement (#5689). Only Harness has a controlled
//! boundary before every primary, retry and compaction call. Other boundaries
//! fail closed under a finite budget; unlimited work keeps its existing path.
use rsi_common::{
    bedrock_model::HarnessDispatch,
    model_control::ModelInvocationPurpose,
    ticket_budget::{BOUNDARY_UNSUPPORTED, COST_UNKNOWN, EXHAUSTED, TicketBudget},
};
use rsid_core::{
    error::{DaemonError, Result},
    store_lock::Mutex,
};
use rsid_store::{
    model_control::{
        ModelAdmissionRequest, ModelPrice,
        call_control::{
            AdmittedModelCall, ModelCallControl, ModelCallKind, ModelCallSettlement, ModelCallUsage,
        },
        price_for_model, pricing_identity,
    },
    store::Store,
    ticket_budget_ports::{self, TicketBudgetPorts},
};
use rsid_store_dag::ticket_budget::TicketBudgetStore;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex as StdMutex, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

fn deny(code: &str) -> DaemonError {
    DaemonError::PolicyDenied(code.into())
}

/// Install before restoring or launching sessions. These callbacks run inside
/// the store's existing launch/admission transactions, with no extra writer.
pub fn install() {
    ticket_budget_ports::install(TicketBudgetPorts {
        admit: |store, request, parent| admission(store, request, parent),
    });
}

fn check_budget(store: &Store, budget: &TicketBudget) -> Result<()> {
    let spend = store.ticket_spend(budget).map_err(|_| deny(COST_UNKNOWN))?;
    if spend.unknown != 0 {
        return Err(deny(COST_UNKNOWN));
    }
    if spend.known_usd >= budget.limit_usd() {
        return Err(deny(EXHAUSTED));
    }
    Ok(())
}

// #5689: a Bedrock Claude ID serves its Anthropic model, so that model's window bounds it too.
fn provider_context_maximum(model: &str) -> Option<u64> {
    rsi_common::claude_catalog::claude_catalog_context_window(pricing_identity(model).price_model)
}

fn check_route(harness: bool, explicit_endpoint: bool, model: Option<&str>) -> Result<()> {
    if !harness {
        return Err(deny(BOUNDARY_UNSUPPORTED));
    }
    // #8586: an explicit endpoint's price is unknown, whatever its model is called.
    if explicit_endpoint {
        return Err(deny(COST_UNKNOWN));
    }
    let price = model
        .and_then(price_for_model)
        .ok_or_else(|| deny(COST_UNKNOWN))?;
    // A price alone cannot bound a request. Use a catalogued provider maximum,
    // never the loop's approximate token estimator or an operator's override.
    model
        .and_then(provider_context_maximum)
        .ok_or_else(|| deny(COST_UNKNOWN))?;
    if price.cache_read_per_mtok.is_none() || price.cache_write_per_mtok.is_none() {
        return Err(deny(COST_UNKNOWN));
    }
    if ![
        price.input_per_mtok,
        price.output_per_mtok,
        price.cache_read_per_mtok.unwrap_or(0.0),
        price.cache_write_per_mtok.unwrap_or(0.0),
    ]
    .iter()
    .all(|p| p.is_finite() && *p >= 0.0)
    {
        return Err(deny(COST_UNKNOWN));
    }
    Ok(())
}

fn admission(store: &Store, request: &ModelAdmissionRequest, parent: Option<Uuid>) -> Result<()> {
    if matches!(
        request.purpose,
        ModelInvocationPurpose::SessionHarnessTurn
            | ModelInvocationPurpose::SessionHarnessCompaction
            | ModelInvocationPurpose::SessionCodexAppServerTurn
            | ModelInvocationPurpose::SessionOpenAiCompatibleTurn
    ) {
        if let Some(session) = request.owner.session_id {
            rsid_store_dag::ticket_budget::consult::ordinary_admission(store, session)?;
        }
        return Ok(());
    }
    let Some(session) = request.owner.session_id.or(parent) else {
        return Ok(());
    };
    let budgets = store.session_ticket_budgets(session, parent)?;
    if !budgets.is_empty() {
        rsid_store_dag::ticket_budget::consult::ordinary_admission(store, session)?;
    }
    for budget in &budgets {
        let verdict = check_budget(store, budget).and_then(|()| {
            let lifecycle = matches!(
                request.purpose,
                ModelInvocationPurpose::SessionLaunchFresh
                    | ModelInvocationPurpose::SessionContinueResume
                    | ModelInvocationPurpose::SessionRotateChild
                    | ModelInvocationPurpose::SessionRetryAuto
                    | ModelInvocationPurpose::AgentSpawnChild
                    | ModelInvocationPurpose::AgentReserveSuccessor
            );
            check_route(
                lifecycle
                    && request
                        .provider
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case("Harness")),
                request.explicit_endpoint,
                request.model.as_deref(),
            )
        });
        if let Err(error) = verdict {
            if let DaemonError::PolicyDenied(code) = &error {
                store.record_ticket_budget_stop(session, code)?;
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Conservative token-only bound, shared with the existing bench cap.
#[must_use]
pub fn call_upper_bound_usd(price: ModelPrice, prompt_tokens: u64, max_output_tokens: u64) -> f64 {
    let prompt_rate = price
        .input_per_mtok
        .max(price.cache_write_per_mtok.unwrap_or(price.input_per_mtok));
    (prompt_tokens as f64 * prompt_rate + max_output_tokens as f64 * price.output_per_mtok)
        / 1_000_000.0
}

struct SessionSlot {
    busy: AtomicBool,
    stopped: StdMutex<Option<&'static str>>,
}

fn session_slot(session: Uuid) -> Arc<SessionSlot> {
    static SLOTS: OnceLock<StdMutex<HashMap<Uuid, Weak<SessionSlot>>>> = OnceLock::new();
    let mut slots = SLOTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    slots.retain(|_, slot| slot.strong_count() > 0);
    if let Some(slot) = slots.get(&session).and_then(Weak::upgrade) {
        return slot;
    }
    let slot = Arc::new(SessionSlot {
        busy: AtomicBool::new(false),
        stopped: StdMutex::new(None),
    });
    slots.insert(session, Arc::downgrade(&slot));
    slot
}

/// Select once at launch. An unbudgeted session receives its original control,
/// so it has no budget branch, lock, ledger read or extra wrapper on each call.
pub fn guard_control(
    inner: Arc<dyn ModelCallControl>,
    store: Arc<Mutex<Store>>,
    session: Option<Uuid>,
    pending: Uuid,
    limits: (
        &str,
        u64,
        Option<u32>,
        Option<u32>,
        &rsi_common::harness_tool_policy::HarnessToolPolicy,
        Option<&str>,
    ),
) -> Result<Arc<dyn ModelCallControl>> {
    let Some(session) = session else {
        return Ok(inner);
    };
    let budgets = launch_budgets(&store, session)?;
    if budgets.is_empty() {
        return Ok(inner);
    }
    let (model, _prompt, output, recovery, policy, base_url) = limits;
    let call_bound = CallBound {
        model: model.to_string(),
        output: rsid_harness::agent_loop::max_call_output_tokens(output, recovery),
        web_disabled: policy.web_mode() == rsi_common::harness_tool_policy::WebAccessMode::Disabled,
        explicit_endpoint: HarnessDispatch::explicit_endpoint(base_url).is_some(),
    };
    Ok(Arc::new(TicketBudgetControl {
        inner,
        store,
        session,
        budgets,
        call_bound,
        pending,
        slot: session_slot(session),
    }))
}

/// Harness launch is synchronous. Read under its existing store mutex without
/// blocking a Tokio worker on contention. The current-thread case cannot wait
/// for a task on that same thread to release the lock, so it fails closed.
fn launch_budgets(store: &Mutex<Store>, session: Uuid) -> Result<Vec<TicketBudget>> {
    if let Ok(guard) = store.try_lock() {
        return guard.session_ticket_budgets(session, None);
    }
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                store.blocking_lock().session_ticket_budgets(session, None)
            })
        }
        Ok(_) => Err(deny(COST_UNKNOWN)),
        Err(_) => store.blocking_lock().session_ticket_budgets(session, None),
    }
}

// Use the provider's catalogued maximum, rather than a context estimate: a
// request that the local tokenizer undercounts still cannot exceed that limit.
struct CallBound {
    model: String,
    output: u64,
    web_disabled: bool,
    explicit_endpoint: bool,
}
impl CallBound {
    fn usd(&self) -> Option<f64> {
        if !self.web_disabled {
            return None;
        }
        check_route(true, self.explicit_endpoint, Some(&self.model)).ok()?;
        let price = price_for_model(&self.model)?;
        let window = provider_context_maximum(&self.model)?;
        Some(call_upper_bound_usd(
            ModelPrice {
                input_per_mtok: price.input_per_mtok.max(price.cache_read_per_mtok?),
                ..price
            },
            window,
            self.output,
        ))
    }
}

struct TicketBudgetControl {
    inner: Arc<dyn ModelCallControl>,
    store: Arc<Mutex<Store>>,
    session: Uuid,
    budgets: Vec<TicketBudget>,
    call_bound: CallBound,
    pending: Uuid,
    slot: Arc<SessionSlot>,
}

impl TicketBudgetControl {
    async fn stop(&self, code: &'static str) -> Result<AdmittedModelCall> {
        let code = *self
            .slot
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(code);
        self.store
            .lock()
            .await
            .record_ticket_budget_stop(self.session, code)?;
        self.inner.fail_pending(code).await?;
        Err(deny(code))
    }
}

#[async_trait::async_trait]
impl ModelCallControl for TicketBudgetControl {
    async fn admit(
        &self,
        kind: ModelCallKind,
        dedup: &str,
        fingerprint: &str,
        retry: Option<Uuid>,
    ) -> Result<AdmittedModelCall> {
        let stopped = *self
            .slot
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(code) = stopped {
            return self.stop(code).await;
        }
        // A second concurrent call is refused, including calls through another
        // controller for this session. A dropped or unsettled call keeps this
        // slot closed; it must not allow a second call after losing its cost.
        if self
            .slot
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return self.stop(COST_UNKNOWN).await;
        }
        let verdict = {
            let store = self.store.lock().await;
            store
                .ticket_session_has_unsettled_call(self.session, self.pending)
                .map_err(|_| deny(COST_UNKNOWN))
                .and_then(|unsettled| {
                    if unsettled {
                        Err(deny(COST_UNKNOWN))
                    } else {
                        Ok(())
                    }
                })
                .and_then(|()| {
                    rsid_store_dag::ticket_budget::consult::ordinary_admission(
                        &store,
                        self.session,
                    )?;
                    self.budgets
                        .iter()
                        .try_for_each(|budget| check_budget(&store, budget))
                })
                .and_then(|()| match self.call_bound.usd() {
                    Some(cost) if cost.is_finite() && cost >= 0.0 => Ok(()),
                    _ => Err(deny(COST_UNKNOWN)),
                })
        };
        if let Err(error) = verdict {
            let code = if matches!(&error,DaemonError::PolicyDenied(code) if code==EXHAUSTED) {
                EXHAUSTED
            } else {
                COST_UNKNOWN
            };
            return self.stop(code).await;
        }
        // Only clear the slot after an observed settlement. Admission failure
        // (or cancellation at any await) stays closed for this controller.
        self.inner.admit(kind, dedup, fingerprint, retry).await
    }
    async fn complete(&self, call: ModelCallSettlement, usage: ModelCallUsage) -> Result<()> {
        self.inner.complete(call, usage).await?;
        self.slot.busy.store(false, Ordering::Release);
        Ok(())
    }
    async fn fail(&self, call: ModelCallSettlement, class: &str) -> Result<()> {
        self.inner.fail(call, class).await?;
        self.slot.busy.store(false, Ordering::Release);
        Ok(())
    }
    async fn fail_pending(&self, class: &str) -> Result<()> {
        self.inner.fail_pending(class).await
    }

    async fn record_call_telemetry(
        &self,
        invocation_id: uuid::Uuid,
        telemetry: &rsi_common::model_request_front::CallTelemetry,
    ) -> Result<()> {
        self.inner
            .record_call_telemetry(invocation_id, telemetry)
            .await
    }
}

#[cfg(test)]
mod tests;
