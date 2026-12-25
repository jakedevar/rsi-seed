use super::fixture::{MockMcpServer, PRIVATE_HOST, PUBLIC_HOST};
use super::*;
use rsi_common::egress_policy::EgressMode;
use serde_json::json;

const TOOLS: [(&str, &str); 1] = [("read_page", "Reads one public page")];

fn limits() -> McpLimits {
    McpLimits {
        initialize_timeout: Duration::from_secs(5),
        call_timeout: Duration::from_secs(5),
        cleanup_timeout: Duration::from_secs(2),
        ..McpLimits::default()
    }
}

async fn connected(server: &MockMcpServer) -> Connected {
    connect(
        &server.url(),
        &server.egress(EgressPolicy::default()),
        limits(),
    )
    .await
    .expect("the public server connects under deny_private")
}

async fn refused(server: &MockMcpServer, url: &str, policy: EgressPolicy) -> McpError {
    match connect(url, &server.egress(policy), limits()).await {
        Ok(_) => panic!("{url} must be refused"),
        Err(error) => error,
    }
}

async fn call(client: &mut Box<dyn McpClient>) -> Result<McpToolCallOutput, McpError> {
    let cancel = CancellationToken::new();
    (client.call_tool("read_page", Some(json!({"page": "home"})), &cancel)).await
}

#[tokio::test]
async fn a_public_read_only_server_lists_and_calls_under_the_egress_policy_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    server.set(|behaviour| behaviour.instructions = Some("Read-only pages.".into()));
    let (mut client, tools) = connected(&server).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "read_page");
    assert_eq!(
        tools[0].description.as_deref(),
        Some("Reads one public page")
    );
    assert_eq!(
        tools[0].input_schema.as_ref().expect("schema")["type"],
        "object"
    );
    assert_eq!(client.instructions().as_deref(), Some("Read-only pages."));

    let output = call(&mut client).await.expect("call");
    assert!(!output.is_error);
    assert_eq!(output.text, r#""read_page" answered {"page":"home"}"#);
    assert!(!client.is_dead() && !client.take_tools_changed());

    let seen = server.seen();
    let methods: Vec<&str> = seen.iter().map(|request| request.rpc_method()).collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call"
        ]
    );
    assert_eq!(seen[0].header("mcp-session-id"), None);
    assert_eq!(seen[0].header("mcp-protocol-version"), None);
    assert_eq!(seen[0].body["params"]["protocolVersion"], "2025-11-25");
    for request in &seen {
        assert_eq!(request.verb, "POST");
        assert_eq!(request.path, "/mcp");
        assert_eq!(
            request.header("authorization"),
            None,
            "no credential is sent in S3"
        );
        assert_eq!(request.header("cookie"), None);
        assert_eq!(
            request.header("accept"),
            Some("application/json, text/event-stream")
        );
        assert_eq!(request.header("content-type"), Some("application/json"));
    }
    for request in &seen[1..] {
        assert_eq!(request.header("mcp-session-id"), Some("session-1"));
        assert_eq!(request.header("mcp-protocol-version"), Some("2025-11-25"));
    }
    let lookups = server.lookups.lock().expect("lookups").clone();
    assert_eq!(
        lookups,
        vec![PUBLIC_HOST; 4],
        "every request is vetted again"
    );
}

#[tokio::test]
async fn an_event_stream_answer_is_read_and_a_changed_tool_list_is_noticed_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    server.set(|behaviour| behaviour.events = true);
    let (mut client, tools) = connected(&server).await;
    assert_eq!(tools.len(), 1);
    assert!(!client.take_tools_changed());

    server.set(|behaviour| {
        behaviour.announce_list_changed = true;
        behaviour
            .tools
            .push(("read_index".into(), "Lists pages".into()));
    });
    let output = call(&mut client).await.expect("call over an event stream");
    assert_eq!(output.text, r#""read_page" answered {"page":"home"}"#);
    assert!(client.take_tools_changed());
    assert!(!client.take_tools_changed());
    server.set(|behaviour| behaviour.announce_list_changed = false);
    let names: Vec<String> = (client
        .list_tools(&CancellationToken::new())
        .await
        .expect("list again"))
    .into_iter()
    .map(|tool| tool.name)
    .collect();
    assert_eq!(names, ["read_page", "read_index"]);
}

#[test]
fn event_lines_join_data_across_chunks_and_skip_comments_and_empty_events() {
    let mut lines = EventLines::default();
    assert_eq!(
        lines.feed(b"id: 0\r\ndata: \r\n\r\n: ping\n\nda"),
        Vec::<String>::new()
    );
    assert_eq!(lines.feed(b"ta: {\"a\":\ndata:1}\n"), Vec::<String>::new());
    assert_eq!(
        lines.feed(b"\nevent: message\ndata:x\n\n"),
        ["{\"a\":\n1}", "x"]
    );
    assert_eq!(lines.feed(b"data: unfinished"), Vec::<String>::new());
}

#[tokio::test]
async fn a_server_that_wants_a_credential_is_sign_in_required_and_nothing_is_sent_or_kept_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    server.set(|behaviour| behaviour.status = Some((401, "Unauthorized")));
    let error = refused(&server, &server.url(), EgressPolicy::default()).await;
    assert_eq!(error, McpError::SignInRequired);
    assert_eq!(error.unavailable_reason(), Some("sign_in_required"));
    assert_eq!(
        error.to_string(),
        "mcp_sign_in_required: this MCP server needs operator sign-in"
    );
    let seen = server.seen();
    assert_eq!(seen.len(), 1, "one attempt, no retry");
    assert_eq!(seen[0].header("authorization"), None);

    server.set(|behaviour| behaviour.status = None);
    let (mut client, _) = connected(&server).await;
    server.set(|behaviour| behaviour.status = Some((401, "Unauthorized")));
    assert_eq!(call(&mut client).await, Err(McpError::SignInRequired));
    assert!(client.is_dead());
    assert!(matches!(
        client.reconnect(&CancellationToken::new()).await,
        Err(McpError::SignInRequired)
    ));
    for request in server.seen() {
        assert_eq!(request.header("authorization"), None);
    }
}

#[tokio::test]
async fn a_redirect_is_refused_and_the_other_listener_sees_nothing_1383() {
    let other = MockMcpServer::start(&TOOLS).await;
    for code in [301, 302, 303, 307, 308] {
        let server = MockMcpServer::start(&TOOLS).await;
        server.set(|behaviour| {
            behaviour.status = Some((code, "Redirect"));
            behaviour.location = Some(format!("https://{}/mcp", other.addr));
        });
        let error = refused(&server, &server.url(), EgressPolicy::default()).await;
        assert_eq!(error, McpError::RedirectRefused, "{code}");
        assert_eq!(error.unavailable_reason(), Some("egress_redirect_refused"));
        assert_eq!(server.seen().len(), 1, "{code}");
    }
    assert!(other.seen().is_empty());
}

#[tokio::test]
async fn private_loopback_offline_and_plain_http_destinations_are_refused_unsent_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let private = format!("https://{PRIVATE_HOST}/mcp");
    let error = refused(&server, &private, EgressPolicy::default()).await;
    assert_eq!(error, McpError::EgressDenied);
    assert_eq!(error.unavailable_reason(), Some("egress_denied"));
    server.lookups.lock().expect("lookups").clear();

    for literal in [
        "http://127.0.0.1/mcp",
        "http://169.254.169.254/mcp",
        "http://10.1.2.3/mcp",
        "http://[::1]/mcp",
        "http://localhost/mcp",
        "http://user:pass@mcp.public.test/mcp",
    ] {
        let error = refused(&server, literal, EgressPolicy::default()).await;
        assert_eq!(error, McpError::EgressDenied, "{literal}");
    }
    let offline = EgressPolicy::for_mode(EgressMode::Offline);
    let error = refused(&server, &server.url(), offline).await;
    assert_eq!(error, McpError::EgressOffline);
    assert_eq!(error.unavailable_reason(), Some("egress_offline"));
    assert!(server.lookups.lock().expect("lookups").is_empty());

    let production = McpEgress::default();
    let plain_url = format!("http://{PUBLIC_HOST}/mcp");
    let plain = connect(&plain_url, &production, limits()).await;
    assert!(matches!(plain, Err(McpError::EgressDenied)), "https only");
    assert!(
        server.seen().is_empty(),
        "no refused request reached the server"
    );
}

#[tokio::test]
async fn an_expired_session_leaves_the_client_dead_and_reconnect_opens_a_new_one_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let (mut client, _) = connected(&server).await;
    server.expire_sessions();
    assert_eq!(call(&mut client).await, Err(McpError::Protocol));
    assert!(client.is_dead());

    let (mut fresh, tools) = client
        .reconnect(&CancellationToken::new())
        .await
        .expect("reconnect");
    assert_eq!(tools.len(), 1);
    assert!(!fresh.is_dead());
    call(&mut fresh).await.expect("call on the new session");
    let last = server.seen().pop().expect("a request");
    assert_eq!(last.rpc_method(), "tools/call");
    assert_eq!(last.header("mcp-session-id"), Some("session-2"));
}

#[tokio::test]
async fn limits_bound_the_answer_the_tool_list_and_the_time_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let egress = server.egress(EgressPolicy::default());
    let small = McpLimits {
        max_response_bytes: 4096,
        ..limits()
    };
    let (mut client, _) = connect(&server.url(), &egress, small)
        .await
        .expect("connect");
    server.set(|behaviour| behaviour.call_text = Some("x".repeat(64 * 1024)));
    assert_eq!(call(&mut client).await, Err(McpError::ResponseTooLarge));
    assert!(client.is_dead());
    server.set(|behaviour| behaviour.events = true);
    let (mut client, _) = connect(&server.url(), &egress, small)
        .await
        .expect("connect");
    assert_eq!(call(&mut client).await, Err(McpError::ResponseTooLarge));
    server.set(|behaviour| {
        behaviour.events = false;
        behaviour.call_text = None;
    });

    let one_tool = McpLimits {
        max_tools: 1,
        ..limits()
    };
    server.set(|behaviour| {
        behaviour
            .tools
            .push(("read_index".into(), "Lists pages".into()))
    });
    let listed = connect(&server.url(), &egress, one_tool).await;
    assert!(matches!(listed, Err(McpError::ToolCountExceeded)));
    let short_descriptions = McpLimits {
        max_description_bytes: 4,
        ..limits()
    };
    let listed = connect(&server.url(), &egress, short_descriptions).await;
    assert!(matches!(listed, Err(McpError::DescriptionTooLarge)));

    let brief = McpLimits {
        call_timeout: Duration::from_millis(200),
        ..limits()
    };
    let (mut client, _) = connect(&server.url(), &egress, brief)
        .await
        .expect("connect");
    server.set(|behaviour| behaviour.hang_calls = true);
    assert_eq!(call(&mut client).await, Err(McpError::CallTimeout));
    assert!(client.is_dead());

    let (mut client, _) = connect(&server.url(), &egress, limits())
        .await
        .expect("connect");
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let cancelled = client.call_tool("read_page", None, &cancel).await;
    assert_eq!(cancelled, Err(McpError::Cancelled));
    assert!(client.is_dead());
    let not_an_object = (client.call_tool("read_page", Some(json!([1])), &cancel)).await;
    assert_eq!(not_an_object, Err(McpError::Protocol));

    let hung = McpLimits {
        initialize_timeout: Duration::from_millis(200),
        ..limits()
    };
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let silent_server = server.aimed_at(silent.local_addr().expect("addr"));
    let egress = silent_server.egress(EgressPolicy::default());
    let stalled = connect(&server.url(), &egress, hung).await;
    assert!(matches!(stalled, Err(McpError::InitializeTimeout)));
}

#[tokio::test]
async fn a_handshake_outside_the_supported_revisions_or_with_a_bad_session_id_is_refused_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    server.set(|behaviour| behaviour.protocol_version = Some("2024-11-05".into()));
    let error = refused(&server, &server.url(), EgressPolicy::default()).await;
    assert_eq!(error, McpError::Protocol);
    assert_eq!(error.unavailable_reason(), None);

    server.set(|behaviour| {
        behaviour.protocol_version = Some("2025-06-18".into());
        behaviour.session_id = Some("s".repeat(MAX_SESSION_ID_BYTES + 1));
    });
    let error = refused(&server, &server.url(), EgressPolicy::default()).await;
    assert_eq!(error, McpError::Protocol);

    server.set(|behaviour| behaviour.session_id = None);
    let (mut client, _) = connected(&server).await;
    call(&mut client)
        .await
        .expect("an older supported revision works");
    let seen = server.seen();
    let last = (seen.iter().rev())
        .find(|request| request.rpc_method() == "tools/call")
        .expect("the call");
    assert_eq!(last.header("mcp-protocol-version"), Some("2025-06-18"));
}

async fn sessions_end(server: &MockMcpServer) {
    for _ in 0..200 {
        if server.live_sessions().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the session was not ended: {:?}", server.live_sessions());
}

#[tokio::test]
async fn terminate_and_drop_end_the_session_at_the_server_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let (mut client, _) = connected(&server).await;
    assert_eq!(server.live_sessions(), ["session-1"]);
    assert!(client.terminate().await);
    assert!(client.is_dead());
    assert!(server.live_sessions().is_empty());
    let last = server.seen().pop().expect("a request");
    assert_eq!(last.verb, "DELETE");
    assert_eq!(last.header("mcp-session-id"), Some("session-1"));
    assert_eq!(last.header("authorization"), None);
    assert!(
        client.terminate().await,
        "a second terminate has nothing to end"
    );
    assert_eq!(server.seen().len(), 4);

    let (client, _) = connected(&server).await;
    assert_eq!(server.live_sessions(), ["session-2"]);
    drop(client);
    sessions_end(&server).await;
}

#[tokio::test]
async fn a_relist_that_never_ends_is_cut_at_one_deadline_not_one_per_page_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let brief = McpLimits {
        call_timeout: Duration::from_millis(300),
        ..limits()
    };
    let (mut client, _) = connect(
        &server.url(),
        &server.egress(EgressPolicy::default()),
        brief,
    )
    .await
    .expect("connect");
    server.set(|behaviour| {
        behaviour.endless_pages = Some(0);
        behaviour.page_delay_ms = 100;
    });
    let started = std::time::Instant::now();
    let listed = client.list_tools(&CancellationToken::new()).await;
    assert_eq!(listed, Err(McpError::CallTimeout));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(client.is_dead());
}

#[tokio::test]
async fn a_turn_cancel_stops_a_relist_and_a_cancelled_token_never_starts_one_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let (mut client, _) = connected(&server).await;
    server.set(|behaviour| {
        behaviour.endless_pages = Some(0);
        behaviour.page_delay_ms = 100;
    });
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    assert_eq!(client.list_tools(&cancel).await, Err(McpError::Cancelled));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );

    server.set(|behaviour| {
        behaviour.endless_pages = None;
        behaviour.page_delay_ms = 0;
    });
    let (mut client, _) = connected(&server).await;
    let sent = server.count("tools/list");
    assert_eq!(client.list_tools(&cancel).await, Err(McpError::Cancelled));
    assert_eq!(server.count("tools/list"), sent);
}

#[tokio::test]
async fn a_catalog_over_the_total_cap_is_refused_with_a_closed_reason_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let small = McpLimits {
        max_response_bytes: 4096,
        ..limits()
    };
    let egress = server.egress(EgressPolicy::default());
    let (mut client, _) = connect(&server.url(), &egress, small)
        .await
        .expect("connect");
    server.set(|behaviour| behaviour.endless_pages = Some(1500));
    let listed = client.list_tools(&CancellationToken::new()).await;
    let error = listed.expect_err("every page is under the response cap, the catalog is not");
    assert_eq!(error, McpError::ResponseTooLarge);
    assert!(!format!("{error:?} {error}").contains("SERVER-TEXT"));
    let pages = server.count("tools/list");
    assert!(pages > 1 && pages < MAX_TOOL_PAGES, "{pages}");
    assert!(client.is_dead());

    server.set(|behaviour| behaviour.events = true);
    let again = connect(&server.url(), &egress, small).await;
    assert!(matches!(again, Err(McpError::ResponseTooLarge)));
}

#[test]
fn a_page_is_given_what_is_left_of_the_catalog_budget_and_none_when_it_is_spent_1383() {
    assert_eq!(page_budget(100, 0, 40), Ok(40));
    assert_eq!(page_budget(100, 70, 40), Ok(30));
    assert_eq!(page_budget(100, 100, 40), Err(McpError::ResponseTooLarge));
    assert_eq!(page_budget(100, 130, 40), Err(McpError::ResponseTooLarge));
}

#[tokio::test]
async fn a_reconnect_inherits_the_turns_cancel_and_sends_nothing_after_it_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let (mut client, _) = connected(&server).await;
    server.expire_sessions();
    assert_eq!(call(&mut client).await, Err(McpError::Protocol));
    assert!(client.is_dead());

    let turn = CancellationToken::new();
    turn.cancel();
    let sent = server.seen().len();
    assert!(matches!(
        client.reconnect(&turn).await,
        Err(McpError::Cancelled)
    ));
    assert_eq!(server.seen().len(), sent, "a cancelled turn sends nothing");

    server.set(|behaviour| behaviour.page_delay_ms = 400);
    let turn = CancellationToken::new();
    let trigger = turn.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    assert!(matches!(
        client.reconnect(&turn).await,
        Err(McpError::Cancelled)
    ));
    assert!(started.elapsed() < Duration::from_millis(390));
    tokio::time::sleep(Duration::from_millis(600)).await;
    let after: Vec<String> = (server.seen().iter().skip(sent))
        .filter(|request| request.verb == "POST")
        .map(|request| request.rpc_method().to_owned())
        .collect();
    assert_eq!(
        after,
        ["initialize", "notifications/initialized", "tools/list"],
        "the handshake stopped at the cancel"
    );
}

#[tokio::test]
async fn an_oversize_page_is_cut_in_the_read_and_the_next_page_is_never_asked_for_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let small = McpLimits {
        max_response_bytes: 4096,
        ..limits()
    };
    let egress = server.egress(EgressPolicy::default());
    for events in [false, true] {
        server.set(|behaviour| {
            behaviour.events = false;
            behaviour.endless_pages = None;
        });
        let (mut client, _) = connect(&server.url(), &egress, small)
            .await
            .expect("connect");
        server.set(|behaviour| {
            behaviour.events = events;
            behaviour.endless_pages = Some(20_000);
        });
        let before = server.count("tools/list");
        let listed = client.list_tools(&CancellationToken::new()).await;
        assert_eq!(listed, Err(McpError::ResponseTooLarge), "events={events}");
        assert_eq!(server.count("tools/list"), before + 1, "events={events}");
        assert!(client.is_dead());
    }
}

#[tokio::test]
async fn a_running_total_over_the_cap_cuts_the_page_that_crosses_it_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let small = McpLimits {
        max_response_bytes: 4096,
        ..limits()
    };
    let egress = server.egress(EgressPolicy::default());
    let (mut client, _) = connect(&server.url(), &egress, small)
        .await
        .expect("connect");
    server.set(|behaviour| behaviour.endless_pages = Some(2500));
    let before = server.count("tools/list");
    let listed = client.list_tools(&CancellationToken::new()).await;
    assert_eq!(listed, Err(McpError::ResponseTooLarge));
    let asked = server.count("tools/list") - before;
    assert!((2..=8).contains(&asked), "{asked}");
}

#[tokio::test]
async fn a_too_deep_or_malformed_schema_refuses_the_page_and_keeps_nothing_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let (mut client, _) = connected(&server).await;
    let mut deep = json!({"type": "object"});
    for _ in 0..20 {
        deep = json!({"nested": deep});
    }
    let shapes = [deep, json!([1, 2]), json!("object"), Value::Null];
    for schema in shapes {
        server.set(|behaviour| behaviour.schema = Some(schema.clone()));
        let listed = client.list_tools(&CancellationToken::new()).await;
        assert_eq!(listed, Err(McpError::Protocol), "{schema}");
        assert!(client.is_dead());
        let egress = server.egress(EgressPolicy::default());
        let refused = connect(&server.url(), &egress, limits()).await;
        assert!(matches!(refused, Err(McpError::Protocol)), "{schema}");
        (client, _) = {
            server.set(|behaviour| behaviour.schema = None);
            connected(&server).await
        };
    }
    server.set(|behaviour| behaviour.schema = Some(json!({"type": "object", "a": {"b": {}}})));
    let listed = (client.list_tools(&CancellationToken::new()).await).expect("a shallow schema");
    assert_eq!(listed.len(), 1);
}

#[tokio::test]
async fn a_schema_small_serialized_but_large_decoded_is_over_the_catalog_budget_7723() {
    let server = MockMcpServer::start(&TOOLS).await;
    let small = McpLimits {
        max_response_bytes: 4096,
        ..limits()
    };
    let egress = server.egress(EgressPolicy::default());
    let (mut client, _) = connect(&server.url(), &egress, small)
        .await
        .expect("connect");
    let zeros = vec![0; 1000];
    let schema = json!({"type": "object", "enum": zeros});
    assert!(schema.to_string().len() < 4096);
    server.set(|behaviour| behaviour.schema = Some(schema));
    let listed = client.list_tools(&CancellationToken::new()).await;
    assert_eq!(listed, Err(McpError::ResponseTooLarge));
    assert!(client.is_dead());
}

#[tokio::test]
async fn the_session_is_ended_by_the_drop_of_a_client_whose_turn_was_cancelled_7723() {
    let server = MockMcpServer::start(&TOOLS).await;
    let (mut client, _) = connected(&server).await;
    assert_eq!(server.live_sessions(), ["session-1"]);
    server.set(|behaviour| {
        behaviour.endless_pages = Some(0);
        behaviour.page_delay_ms = 100;
    });
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        trigger.cancel();
    });
    assert_eq!(client.list_tools(&cancel).await, Err(McpError::Cancelled));
    assert!(client.is_dead());
    assert!(cancel.is_cancelled());
    drop(client);
    sessions_end(&server).await;
    let deletes: Vec<_> = (server.seen().into_iter())
        .filter(|request| request.verb == "DELETE")
        .collect();
    assert_eq!(deletes.len(), 1, "one DELETE, sent on the dropped client");
    assert_eq!(deletes[0].header("mcp-session-id"), Some("session-1"));
    assert_eq!(deletes[0].header("authorization"), None);
}

/// #7517 #7967: a remote tool's `readOnlyHint` reaches its definition, and a long binary block is replaced by its size, as for a stdio server.
#[tokio::test]
async fn a_remote_read_only_hint_is_kept_and_long_binary_content_is_bounded_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let (_, tools) = connected(&server).await;
    assert!(!tools[0].read_only);
    let image = "A".repeat(4096);
    server.set(|behaviour| {
        behaviour.annotations = Some(json!({"readOnlyHint": true}));
        behaviour.call_content = Some(json!([
            {"type": "text", "text": "page:"},
            {"type": "image", "data": image, "mimeType": "image/png"},
        ]));
    });
    let (mut client, tools) = connected(&server).await;
    assert!(tools[0].read_only);
    let output = call(&mut client).await.expect("call");
    let bounded =
        json!({"type": "image", "data": "<omitted: 4096 base64 bytes>", "mimeType": "image/png"});
    assert_eq!(output.text, format!("page:{bounded}"));
}

/// #1383 #7644: a session the server ended (404) is forgotten, so stopping or dropping the client sends no DELETE for it.
#[tokio::test]
async fn a_session_the_server_ended_is_never_deleted_1383() {
    let server = MockMcpServer::start(&TOOLS).await;
    let (mut client, _) = connected(&server).await;
    server.expire_sessions();
    assert_eq!(call(&mut client).await, Err(McpError::Protocol));
    assert!(client.is_dead());
    let sent = server.seen().len();
    assert!(client.terminate().await);
    drop(client);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        server.seen().len(),
        sent,
        "{:?}",
        server.seen().last().map(|seen| seen.verb.clone())
    );
}
