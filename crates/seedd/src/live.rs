//! #9531. Subscribe on a dedicated connection. The acknowledgement is a
//! fence: the receiver already exists. Buffer pushes while reading ListSessions
//! and GetConversation (or GetConversationsSince) on the RPC connection, then
//! append only sequences above each snapshot's last sequence. On reset start
//! again from the last contiguous sequence, never from a post-gap event.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rsi_common::rpc::{
    BusEvent, INTERNAL_ERROR, ListSessionChildrenParams, METHOD_NOT_FOUND, RpcRequest,
    SubscribeParams,
};
use rsi_common::types::{Session, SessionStatus};
use rsid_core::error::{DaemonError, Result};
use rsid_core::store_lock;
use rsid_store::bus::{DaemonEvent, EventBus};
use rsid_store::store::{Store, row_mappers::str_to_session_status};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Semaphore, SemaphorePermit, broadcast, watch};
use uuid::Uuid;

use crate::daemon::Daemon;

pub const METHODS: &[&str] = &["Subscribe", "ListSessionChildren"];

/// Built from the two dispatch matches. The generated expression references
/// each module's METHODS directly so editing that list also changes the wire.
pub fn served_methods() -> Vec<String> {
    const GROUPS: &[&[&str]] = include!(concat!(env!("OUT_DIR"), "/served_methods.rs"));
    let mut methods: Vec<_> = GROUPS
        .iter()
        .flat_map(|group| group.iter().copied())
        .collect();
    methods.sort_unstable();
    methods.dedup();
    methods.into_iter().map(str::to_owned).collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Change {
    Session(i64),
    Event(i64),
}

struct Previous {
    id: Uuid,
    status: SessionStatus,
    had_question: bool,
}

/// Retain identity and status, never a second copy of session bodies or
/// transcript history. This is per daemon, independent of subscriber count.
fn baseline(store: &Store) -> Result<HashMap<i64, Previous>> {
    let mut stmt = store
        .conn
        .prepare("SELECT rowid, id, status, pending_question_json IS NOT NULL FROM sessions")?;
    let mut rows = stmt.query([])?;
    let mut known = HashMap::new();
    while let Some(row) = rows.next()? {
        let Ok(id) = Uuid::parse_str(&row.get::<_, String>(1)?) else {
            continue;
        };
        let Ok(status) = str_to_session_status(&row.get::<_, String>(2)?) else {
            continue;
        };
        known.insert(
            row.get(0)?,
            Previous {
                id,
                status,
                had_question: row.get(3)?,
            },
        );
    }
    Ok(known)
}

/// Every writer, including sandbox creation and queued message delivery,
/// shares this store. SQLite gives us *candidate* rowids during each write.
/// Only the committed readback, under the same guard, may enter the bus.
/// No socket, task scheduling or per-subscriber queue is on the store path.
pub fn observe(
    store: Store,
    bus: Arc<EventBus>,
    reset: watch::Sender<()>,
) -> Result<store_lock::Mutex<Store>> {
    let known = Mutex::new(baseline(&store)?);
    let changes = Arc::new(Mutex::new(Vec::new()));
    let sessions = Arc::clone(&changes);
    let events = Arc::clone(&changes);
    store.observe_session_rows(
        move |id| {
            sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(Change::Session(id))
        },
        move |id| {
            events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(Change::Event(id))
        },
    );
    Ok(
        store_lock::Mutex::new(store).with_before_unlock(move |store| {
            let mut dirty = changes.lock().unwrap_or_else(PoisonError::into_inner);
            if dirty.is_empty() || !store.conn.is_autocommit() {
                return;
            }
            let changes = std::mem::take(&mut *dirty);
            drop(dirty);
            let mut known = known.lock().unwrap_or_else(PoisonError::into_inner);
            // Multiple statements/triggers can touch the same row in one
            // operation. Publish its final state once, in first-touch order.
            let mut seen = HashSet::new();
            for change in changes {
                if seen.insert(change)
                    && let Err(error) = publish(store, &bus, &mut known, change)
                {
                    tracing::warn!(%error, "live row read failed, resetting subscribers");
                    reset.send_replace(());
                }
            }
        }),
    )
}

fn publish(
    store: &Store,
    bus: &EventBus,
    known: &mut HashMap<i64, Previous>,
    change: Change,
) -> Result<()> {
    let rowid = match change {
        Change::Event(id) => {
            if bus.subscriber_count() > 0
                && let Some(event) = store.load_event_by_id(id)?
            {
                bus.publish(DaemonEvent::ConversationEvent {
                    session_id: event.session_id,
                    event,
                });
            }
            return Ok(());
        }
        Change::Session(rowid) => rowid,
    };

    let mut stmt = store.conn.prepare_cached(
        "SELECT id, status, pending_question_json IS NOT NULL FROM sessions WHERE rowid=?1",
    )?;
    let mut rows = stmt.query([rowid])?;
    let Some(row) = rows.next()? else {
        if let Some(old) = known.remove(&rowid) {
            bus.publish(DaemonEvent::SessionDeleted { session_id: old.id });
        }
        return Ok(());
    };
    let id = Uuid::parse_str(&row.get::<_, String>(0)?)
        .map_err(|error| DaemonError::Store(error.to_string()))?;
    let status = str_to_session_status(&row.get::<_, String>(1)?)?;
    let previous = known.insert(
        rowid,
        Previous {
            id,
            status,
            had_question: row.get(2)?,
        },
    );
    if bus.subscriber_count() == 0 {
        return Ok(());
    }
    if let Some(old) = &previous
        && old.status != status
    {
        bus.publish(DaemonEvent::SessionStatusChanged {
            session_id: id,
            old_status: old.status,
            new_status: status,
        });
        match status {
            SessionStatus::Archived => bus.publish(DaemonEvent::SessionArchived {
                session_id: id,
                projection_id: None,
            }),
            SessionStatus::Deleted => bus.publish(DaemonEvent::SessionDeleted { session_id: id }),
            _ if old.status == SessionStatus::Archived => {
                bus.publish(DaemonEvent::SessionUnarchived { session_id: id });
            }
            _ => {}
        }
    }
    if matches!(status, SessionStatus::Archived | SessionStatus::Deleted) {
        return Ok(());
    }
    let mut session = store
        .get_session(id)?
        .ok_or(DaemonError::SessionNotFound(id))?;
    store.stamp_usage_limit_holds(std::slice::from_mut(&mut session), chrono::Utc::now());
    if previous.as_ref().is_some_and(|old| old.status == status) {
        metadata(bus, &session);
    }
    let question = session.pending_question.clone();
    // The kept client's session_created is its full-row upsert. The metadata
    // delta alone cannot express title, usage, or clearing a nullable field.
    // Deliver status first so completion notices see the old running state.
    bus.publish(DaemonEvent::SessionCreated { session });
    if let Some(question) = question
        && !previous.is_some_and(|old| old.had_question)
    {
        bus.publish(DaemonEvent::SessionQuestionRaised {
            session_id: id,
            question,
        });
    }
    Ok(())
}

fn metadata(bus: &EventBus, row: &Session) {
    bus.publish(DaemonEvent::SessionMetadataChanged {
        session_id: row.id,
        model: row.model.clone(),
        pinned_at: Some(row.pinned_at.map(|v| v.to_rfc3339())),
        project_id: Some(row.project_id),
        parent_id: Some(row.parent_id),
        lead_session_id: Some(row.lead_session_id),
        testing_needed_at: Some(row.testing_needed_at.map(|v| v.to_rfc3339())),
        rotation_disabled_at: Some(row.rotation_disabled_at.map(|v| v.to_rfc3339())),
        resolved_context_budget: row.resolved_context_budget.clone(),
    });
}

// One daemon per process. Only a quarter of the connection budget may
// become long-lived streams. Acquire atomically before registering on the
// bus and release on every exit, including a failed acknowledgement.
static SUBSCRIBERS: Semaphore = Semaphore::const_new(16);

pub struct Subscription {
    _permit: SemaphorePermit<'static>,
    params: SubscribeParams,
    bus: Arc<EventBus>,
    events: broadcast::Receiver<Arc<DaemonEvent>>,
    reset: watch::Receiver<()>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.bus.unsubscribe();
    }
}

pub async fn handle(
    daemon: &Arc<Daemon>,
    request: &RpcRequest,
    subscription: &mut Option<Subscription>,
) -> Result<Value> {
    match request.method.as_str() {
        "ListSessionChildren" => {
            let params: ListSessionChildrenParams = if request.params.is_null() {
                ListSessionChildrenParams { parent_id: None }
            } else {
                serde_json::from_value(request.params.clone()).map_err(|error| {
                    DaemonError::InvalidParam(format!("Invalid parent: {error}"))
                })?
            };
            let children = daemon
                .read(move |store| {
                    let mut rows = store.list_children(params.parent_id)?;
                    store.stamp_usage_limit_holds(&mut rows, chrono::Utc::now());
                    Ok(rows)
                })
                .await?;
            Ok(serde_json::to_value(children)?)
        }
        "Subscribe" => {
            let params = serde_json::from_value(request.params.clone()).map_err(|error| {
                DaemonError::InvalidParam(format!("Invalid subscribe params: {error}"))
            })?;
            let permit = SUBSCRIBERS
                .try_acquire()
                .map_err(|_| DaemonError::StructuredRpc {
                    rpc_code: INTERNAL_ERROR,
                    message: "subscriber_limit: too many live subscriptions".into(),
                    data: json!({"code": "subscriber_limit", "retryable": true}),
                })?;
            *subscription = Some(Subscription {
                _permit: permit,
                params,
                bus: Arc::clone(&daemon.bus),
                reset: daemon.live_reset.subscribe(),
                events: daemon.bus.subscribe(),
            });
            Ok(json!({"ok": true}))
        }
        _ => Err(DaemonError::StructuredRpc {
            rpc_code: METHOD_NOT_FOUND,
            message: format!("Method not found: {}", request.method),
            data: Value::Null,
        }),
    }
}

impl Subscription {
    fn accepts(&self, event: &DaemonEvent) -> bool {
        if !self.params.event_types.is_empty()
            && !self
                .params
                .event_types
                .iter()
                .any(|kind| kind == event.kind())
        {
            return false;
        }
        let Some(id) = self.params.session_id else {
            return true;
        };
        use DaemonEvent::*;
        match event {
            SessionCreated { session } => session.id == id,
            SessionStatusChanged { session_id, .. }
            | SessionQuestionRaised { session_id, .. }
            | ConversationEvent { session_id, .. }
            | SessionDeleted { session_id }
            | SessionArchived { session_id, .. }
            | SessionUnarchived { session_id }
            | SessionMetadataChanged { session_id, .. } => *session_id == id,
            ModelInvocationAdmitted { session_id, .. }
            | ModelInvocationDenied { session_id, .. }
            | ModelInvocationCancellationRequested { session_id, .. }
            | ModelInvocationCancellationSkipped { session_id, .. }
            | ModelInvocationCancelled { session_id, .. } => session_id.is_none_or(|sid| sid == id),
            ModelInvocationCompleted { .. }
            | ModelBudgetNearLimit { .. }
            | ModelControlModeChanged { .. }
            | ModelControlCircuitChanged { .. }
            | ProviderRateLimitUpdated { .. }
            | SystemMessage { .. }
            | IssueBoardChanged { .. }
            | GoalTreeLeafRegressed { .. } => true,
            _ => false,
        }
    }

    pub async fn stream(
        mut self,
        daemon: &Daemon,
        reader: &mut BufReader<OwnedReadHalf>,
        writer: &mut OwnedWriteHalf,
    ) {
        // Dedicated socket: peer EOF or another request ends the stream.
        // Race shutdown against blocked writes as well as idle receives.
        tokio::select! {
            biased;
            () = daemon.shutdown.cancelled() => {}
            _ = reader.fill_buf() => {}
            () = self.forward(writer) => {}
        }
    }

    async fn forward(&mut self, writer: &mut OwnedWriteHalf) {
        use broadcast::error::RecvError;
        loop {
            let received = tokio::select! {
                biased;
                _ = self.reset.changed() => Err(RecvError::Lagged(1)),
                event = self.events.recv() => event,
            };
            let event = match received {
                Ok(event) if self.accepts(&event) => BusEvent::from((*event).clone()),
                Ok(_) => continue,
                Err(RecvError::Closed) => return,
                Err(RecvError::Lagged(missed)) => {
                    self.bus.record_lagged(missed);
                    // Do not let the retained tail advance a client cursor
                    // over the hole. Reset invalidates caches and EOF makes
                    // the kept client bootstrap a fresh connection.
                    let reset = BusEvent {
                        event_type: "subscription_reset".into(),
                        timestamp: chrono::Utc::now(),
                        data: json!({ "missed": missed }),
                    };
                    let _ = write_event(writer, &reset).await;
                    return;
                }
            };
            if !write_event(writer, &event).await {
                return;
            }
        }
    }
}

async fn write_event(writer: &mut OwnedWriteHalf, event: &BusEvent) -> bool {
    let Ok(mut line) = serde_json::to_vec(event) else {
        return false;
    };
    line.push(b'\n');
    matches!(
        tokio::time::timeout(Duration::from_secs(10), writer.write_all(&line)).await,
        Ok(Ok(()))
    )
}
