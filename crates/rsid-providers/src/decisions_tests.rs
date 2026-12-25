use super::*;
use rsi_common::decision::DuplicateState;
use rsi_common::external_report::Redactions;
use rsi_common::model_control::ModelInvocationStatus;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Fixture {
    asker: AdmittedDecisionAsker,
    _worker: Arc<ModelCallSettlementWorker>,
}

fn fixture() -> Fixture {
    let store = Arc::new(rsid_core::store_lock::Mutex::new(
        Store::open_in_memory().unwrap(),
    ));
    let event_bus = Arc::new(EventBus::new(16));
    let worker = Arc::new(
        ModelCallSettlementWorker::new(Arc::clone(&store), Arc::clone(&event_bus)).unwrap(),
    );
    Fixture {
        asker: AdmittedDecisionAsker {
            store,
            event_bus,
            config: RuntimeConfig::from_config(&crate::config::Config::from_env()),
            settlements: Arc::downgrade(&worker),
        },
        _worker: worker,
    }
}

fn call(server: &MockServer, key: &str) -> DecisionCall {
    let state = DuplicateState::build(
        "queue stalls",
        "body",
        &[],
        &[(7, "queue stall".into(), "older".into())],
        &Redactions::default(),
    );
    DecisionCall {
        project_id: Uuid::new_v4(),
        call_key: key.into(),
        endpoint: DecisionEndpoint::parse(&format!("{}/api/alpha/decisions", server.uri()))
            .unwrap(),
        request: state.question("local/decider", false).request,
        gate: SendGate::current(|| true),
    }
}

async fn statuses(fixture: &Fixture) -> Vec<(ModelInvocationStatus, Option<String>)> {
    fixture
        .asker
        .store
        .lock()
        .await
        .list_model_invocation_records(
            10,
            false,
            Some(ModelInvocationPurpose::DecisionQuestion),
            None,
        )
        .unwrap()
        .into_iter()
        .map(|record| (record.status, record.error_class))
        .collect()
}

#[tokio::test]
async fn a_loopback_call_sends_the_request_without_a_credential_and_settles_once() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/alpha/decisions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "model": "local/decider",
            "answers": {"duplicate": {"type": "choice", "choice": "k01", "confidence": 0.9}},
            "usage": {"input_tokens": 120, "output_tokens": 8}
        })))
        .mount(&server)
        .await;
    let fixture = fixture();
    let first = call(&server, "row-1");
    let sent = serde_json::to_value(&first.request).unwrap();
    let reply = fixture.asker.ask(first.clone()).await;
    let response = reply.response.unwrap();
    assert_eq!(response.answers["duplicate"].choice.as_deref(), Some("k01"));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body_json::<serde_json::Value>().unwrap(), sent);
    assert!(requests[0].headers.get("authorization").is_none());
    assert_eq!(
        statuses(&fixture).await,
        [(ModelInvocationStatus::Completed, None)]
    );

    assert_eq!(
        fixture.asker.ask(first).await.response,
        Err("duplicate_call")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_failed_or_redirected_call_is_a_failure_code_never_an_answer() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(307).insert_header("location", "http://127.0.0.1:9/elsewhere"),
        )
        .mount(&server)
        .await;
    let fixture = fixture();
    assert_eq!(
        fixture.asker.ask(call(&server, "row-1")).await.response,
        Err("http_status")
    );
    assert_eq!(
        statuses(&fixture).await,
        [(
            ModelInvocationStatus::Failed,
            Some("http_status".to_string())
        )]
    );
}

#[tokio::test]
async fn a_closed_send_gate_sends_nothing_before_or_after_admission() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "answers": {"duplicate": {"type": "choice", "choice": "k01", "confidence": 0.9}}
        })))
        .mount(&server)
        .await;
    let fixture = fixture();
    let mut closed = call(&server, "row-closed");
    closed.gate = SendGate::current(|| false);
    assert_eq!(
        fixture.asker.ask(closed).await.response,
        Err(POLICY_CHANGED)
    );
    assert!(statuses(&fixture).await.is_empty());

    let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut admitted = call(&server, "row-admitted");
    let seen = Arc::clone(&checks);
    admitted.gate =
        SendGate::current(move || seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0);
    assert_eq!(
        fixture.asker.ask(admitted).await.response,
        Err(POLICY_CHANGED)
    );
    assert_eq!(checks.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(
        statuses(&fixture).await,
        [(
            ModelInvocationStatus::Failed,
            Some(POLICY_CHANGED.to_string())
        )]
    );
}

#[tokio::test]
async fn a_setting_or_list_change_during_the_authority_wait_closes_the_send() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "answers": {"duplicate": {"type": "choice", "choice": "k01", "confidence": 0.9}}
        })))
        .mount(&server)
        .await;
    let fixture = fixture();
    let current = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut waiting = call(&server, "row-waiting");
    let (signal, wait) = (Arc::clone(&entered), Arc::clone(&release));
    let still = Arc::clone(&current);
    waiting.gate = SendGate::new(move || {
        let (signal, wait, still) = (Arc::clone(&signal), Arc::clone(&wait), Arc::clone(&still));
        async move {
            signal.notify_one();
            wait.notified().await;
            still.load(std::sync::atomic::Ordering::SeqCst)
        }
    });
    let change = async {
        entered.notified().await;
        release.notify_one();
        entered.notified().await;
        current.store(false, std::sync::atomic::Ordering::SeqCst);
        release.notify_one();
    };
    let (reply, ()) = tokio::join!(fixture.asker.ask(waiting), change);
    assert_eq!(reply.response, Err(POLICY_CHANGED));
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(
        statuses(&fixture).await,
        [(
            ModelInvocationStatus::Failed,
            Some(POLICY_CHANGED.to_string())
        )]
    );
}

#[tokio::test]
async fn an_off_write_after_the_final_read_prevents_dispatch_8265() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "answers": {"duplicate": {"type": "choice", "choice": "k01", "confidence": 0.9}}
        })))
        .mount(&server)
        .await;
    let fixture = fixture();
    let mut waiting = call(&server, "row-waiting");
    let config = Arc::clone(&fixture.asker.config);
    let setting = rsi_common::decision::DUPLICATE_ISSUE_FIELD;
    let initial = format!(
        "shadow model=local/decider endpoint={}",
        waiting.endpoint.url()
    );
    config.update_field(setting, &initial.into()).unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (signal, wait, live) = (
        Arc::clone(&entered),
        Arc::clone(&release),
        Arc::clone(&config),
    );
    let reads = std::sync::atomic::AtomicUsize::new(0);
    waiting.gate = SendGate::new(move || {
        let policy = live.duplicate_decision_policy();
        let is_final = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1;
        let (signal, wait) = (Arc::clone(&signal), Arc::clone(&wait));
        async move {
            if is_final {
                signal.notify_one();
                wait.notified().await;
            }
            policy.mode != DecisionMode::Off
        }
    });
    let change = async {
        entered.notified().await;
        config.update_field(setting, &"off".into()).unwrap();
        release.notify_one();
    };
    let (reply, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(fixture.asker.ask(waiting), change)
    })
    .await
    .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert_eq!(reply.response, Err(POLICY_CHANGED));
}

#[tokio::test]
async fn an_off_write_after_dispatch_discards_the_reply_8265() {
    let server = MockServer::start().await;
    let fixture = fixture();
    let waiting = call(&server, "row-in-flight");
    let setting = rsi_common::decision::DUPLICATE_ISSUE_FIELD;
    let initial = serde_json::json!(format!(
        "act model=local/decider act=0.9 endpoint={}",
        waiting.endpoint.url()
    ));
    let config = Arc::clone(&fixture.asker.config);
    config.update_field(setting, &initial).unwrap();
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            config.update_field(setting, &"off".into()).unwrap();
            config.update_field(setting, &initial).unwrap();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "answers": {"duplicate": {"type": "choice", "choice": "k01", "confidence": 0.9}}
            }))
        })
        .mount(&server)
        .await;
    let reply = fixture.asker.ask(waiting).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert_eq!(reply.response, Err(POLICY_CHANGED));
    assert_eq!(
        statuses(&fixture).await,
        [(ModelInvocationStatus::Completed, None)]
    );
}

fn step_call(key: &str) -> rsi_common::decision_step::DecisionStepCall {
    rsi_common::decision_step::DecisionStepCall {
        project_id: Some(Uuid::new_v4()),
        call_key: key.into(),
        question: "Which implementer fits?".into(),
        options: std::collections::BTreeMap::from([
            ("large".into(), "Several crates change.".into()),
            ("small".into(), "One file changes.".into()),
        ]),
        issue: Some("fix one typo".into()),
        outputs: Vec::new(),
    }
}

fn wanted_for(checks: usize) -> rsi_common::decision_step::SendFence {
    let asked = std::sync::atomic::AtomicUsize::new(0);
    Arc::new(move || {
        let open = asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < checks;
        Box::pin(std::future::ready(open))
    })
}

#[tokio::test]
async fn a_topology_decision_is_sent_only_under_topology_on() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/alpha/decisions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "answers": {"route": {"type": "choice", "choice": "k02", "confidence": 0.9,
                "probabilities": {"k01": 0.1, "k02": 0.9}}}
        })))
        .mount(&server)
        .await;
    let fixture = fixture();
    let config = Arc::clone(&fixture.asker.config);
    let endpoint = format!("{}/api/alpha/decisions", server.uri());
    let list = std::path::Path::new("/nonexistent/outbound-denylist.txt");
    let set = |raw: String| {
        config
            .update_field(
                rsi_common::decision::DUPLICATE_ISSUE_FIELD,
                &serde_json::json!(raw),
            )
            .unwrap();
    };

    set(format!("shadow model=local/decider endpoint={endpoint}"));
    let decide = |key: &str, checks: usize| {
        decide_step(
            &fixture.asker,
            &config,
            step_call(key),
            list,
            wanted_for(checks),
        )
    };
    let off = decide("a", usize::MAX).await;
    assert_eq!(off, Err("decision_disabled"));
    assert!(server.received_requests().await.unwrap().is_empty());

    set(format!(
        "off model=local/decider topology=on endpoint={endpoint}"
    ));
    let answer = decide("b", usize::MAX).await.unwrap();
    assert_eq!((answer.choice.as_str(), answer.confidence), ("small", 0.9));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    let withdrawn = decide("c", 1).await;
    assert_eq!(withdrawn, Err(POLICY_CHANGED));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    set("off model=local/decider topology=on".into());
    let unset = decide("d", usize::MAX).await;
    assert_eq!(unset, Err(rsi_common::decision::ENDPOINT_UNSET));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
