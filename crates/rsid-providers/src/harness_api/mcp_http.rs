//! #1383: the Streamable HTTP MCP client; every request it sends is one `EgressFetcher::open` call.

use super::egress::{
    EgressFetcher, EgressHeader, EgressMethod, EgressOpenError, EgressRequest,
    EgressResponseHeader, EgressStream, SystemResolver,
};
use async_trait::async_trait;
use rsi_common::egress_policy::{EgressError, EgressPolicy};
use rsid_harness::mcp::client::{Connected, McpClient};
use rsid_harness::mcp::naming::{decoded_bytes, schema_shape_ok};
use rsid_harness::mcp::stdio::{
    McpError, McpLimits, McpToolCallOutput, McpToolInfo, bound_binary_content,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// #1383: the revisions that open with `initialize`; 2026-07-28 needs request headers outside the closed egress set.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const ACCEPT_JSON_OR_EVENTS: &str = "application/json, text/event-stream";
const JSON_BODY: &str = "application/json";
const EVENT_STREAM: &str = "text/event-stream";
const TOOL_LIST_CHANGED: &str = "notifications/tools/list_changed";
const MAX_SESSION_ID_BYTES: usize = 512;
const MAX_TOOL_PAGES: usize = 64;
const CATALOG_BYTES_FACTOR: usize = 4;
const EGRESS_TIMEOUT_SLACK: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct McpEgress {
    fetcher: Arc<EgressFetcher>,
    #[cfg(any(test, feature = "test-seam"))]
    plain_http_stand_in: bool,
}

impl McpEgress {
    #[must_use]
    pub fn new(policy: EgressPolicy) -> Self {
        Self {
            fetcher: Arc::new(EgressFetcher::with_resolver(
                policy,
                Arc::new(SystemResolver),
            )),
            #[cfg(any(test, feature = "test-seam"))]
            plain_http_stand_in: false,
        }
    }

    /// #1383: a test reaches its local plain-HTTP stand-in for the `https` address a definition must name.
    #[cfg(any(test, feature = "test-seam"))]
    #[must_use]
    pub fn with_stand_in(fetcher: EgressFetcher) -> Self {
        Self {
            fetcher: Arc::new(fetcher),
            plain_http_stand_in: true,
        }
    }

    fn wire_url(&self, url: &str) -> String {
        #[cfg(any(test, feature = "test-seam"))]
        if self.plain_http_stand_in {
            return url.replacen("https://", "http://", 1);
        }
        url.to_owned()
    }
}

impl Default for McpEgress {
    fn default() -> Self {
        Self::new(EgressPolicy::default())
    }
}

pub struct HttpMcpClient {
    url: String,
    egress: McpEgress,
    limits: McpLimits,
    session_id: Option<String>,
    protocol_version: Option<String>,
    instructions: Option<String>,
    next_id: u64,
    dead: bool,
    tools_changed: AtomicBool,
}

struct Answer {
    result: Option<Value>,
    session_id: Option<String>,
    raw_bytes: usize,
}

#[derive(Deserialize)]
struct Initialized {
    #[serde(rename = "protocolVersion")]
    protocol_version: String,
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Deserialize)]
struct ToolsPage {
    tools: Vec<ListedTool>,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct ListedTool {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "inputSchema", deserialize_with = "present_schema")]
    input_schema: Option<Value>,
    #[serde(default)]
    annotations: Option<Value>,
}

/// #7723: an explicit `null` is kept as `Null`, so the shape check refuses it; only a missing field means no schema.
fn present_schema<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct CallResult {
    #[serde(default)]
    content: Vec<Value>,
    #[serde(default, rename = "structuredContent")]
    structured_content: Option<Value>,
    #[serde(default, rename = "isError")]
    is_error: Option<bool>,
}

/// # Errors
/// The typed refusal or failure; nothing of the address or of the server's answer is in it.
pub async fn connect(
    url: &str,
    egress: &McpEgress,
    limits: McpLimits,
) -> Result<Connected, McpError> {
    connect_until(url, egress, limits, &CancellationToken::new()).await
}

/// # Errors
/// As [`connect`]; `Cancelled`, with no request sent, once `cancel` is cancelled.
pub async fn connect_until(
    url: &str,
    egress: &McpEgress,
    limits: McpLimits,
    cancel: &CancellationToken,
) -> Result<Connected, McpError> {
    let mut client = HttpMcpClient {
        url: url.to_owned(),
        egress: egress.clone(),
        limits,
        session_id: None,
        protocol_version: None,
        instructions: None,
        next_id: 0,
        dead: false,
        tools_changed: AtomicBool::new(false),
    };
    let handshake = async {
        client.initialize(cancel).await?;
        client.list(cancel).await
    };
    let listed = tokio::time::timeout(limits.initialize_timeout, handshake).await;
    match listed {
        Ok(Ok(tools)) => Ok((Box::new(client), tools)),
        Ok(Err(McpError::CallTimeout)) | Err(_) => Err(McpError::InitializeTimeout),
        Ok(Err(error)) => Err(error),
    }
}

fn open_error(error: &EgressOpenError) -> McpError {
    match error {
        EgressOpenError::Offline(_) => McpError::EgressOffline,
        EgressOpenError::Denied(_) => McpError::EgressDenied,
        EgressOpenError::RedirectRefused(_) => McpError::RedirectRefused,
        EgressOpenError::LimitExceeded(_) => McpError::ResponseTooLarge,
        EgressOpenError::Failed(_) => McpError::Protocol,
    }
}

fn body_error(error: &EgressError) -> McpError {
    match error {
        EgressError::LimitExceeded(_) => McpError::ResponseTooLarge,
        _ => McpError::Protocol,
    }
}

/// #1383: what one more page may read: the page limit, cut to the catalog budget left; none left refuses the page unsent.
fn page_budget(cap: usize, read: usize, per_page: usize) -> Result<usize, McpError> {
    match cap.saturating_sub(read) {
        0 => Err(McpError::ResponseTooLarge),
        left => Ok(left.min(per_page)),
    }
}

fn valid_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SESSION_ID_BYTES
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn parsed<T: for<'de> Deserialize<'de>>(result: Option<Value>) -> Result<T, McpError> {
    result
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or(McpError::Protocol)
}

#[derive(Default)]
struct EventLines {
    pending: Vec<u8>,
    data: String,
}

impl EventLines {
    fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        while let Some(length) = self.pending[start..].iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8_lossy(&self.pending[start..start + length]);
            let line = line.strip_suffix('\r').unwrap_or(line.as_ref());
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(std::mem::take(&mut self.data));
                }
            } else if let Some(value) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
            }
            start += length + 1;
        }
        self.pending.drain(..start);
        events
    }
}

impl HttpMcpClient {
    fn headers(&self) -> Vec<EgressHeader> {
        let mut headers = vec![
            EgressHeader::Accept(ACCEPT_JSON_OR_EVENTS),
            EgressHeader::ContentType(JSON_BODY),
        ];
        if let Some(session_id) = &self.session_id {
            headers.push(EgressHeader::McpSessionId(session_id.clone()));
        }
        if let Some(version) = &self.protocol_version {
            headers.push(EgressHeader::McpProtocolVersion(version.clone()));
        }
        headers
    }

    fn settle(&self, message: &Value, expected: Option<u64>) -> Option<Result<Value, McpError>> {
        let message = message.as_object()?;
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if method == TOOL_LIST_CHANGED {
                self.tools_changed.store(true, Ordering::Release);
            }
            return None;
        }
        if message.get("id").and_then(Value::as_u64) != expected || expected.is_none() {
            return None;
        }
        Some(match message.get("result") {
            Some(result) if !message.contains_key("error") => Ok(result.clone()),
            _ => Err(McpError::Protocol),
        })
    }

    fn settle_document(
        &self,
        text: &str,
        expected: Option<u64>,
    ) -> Option<Result<Value, McpError>> {
        let Ok(document) = serde_json::from_str::<Value>(text) else {
            return Some(Err(McpError::Protocol));
        };
        match &document {
            Value::Array(batch) => batch.iter().find_map(|item| self.settle(item, expected)),
            single => self.settle(single, expected),
        }
    }

    /// #1383: the read stops at `limit` bytes, before anything of the body is parsed.
    async fn read_answer(
        &self,
        stream: EgressStream,
        expected: Option<u64>,
        limit: usize,
    ) -> Result<(Option<Value>, usize), McpError> {
        if expected.is_none() {
            return Ok((None, 0));
        }
        let events = (stream.header(EgressResponseHeader::ContentType))
            .is_some_and(|kind| kind.trim_start().starts_with(EVENT_STREAM));
        let mut body = stream.into_body();
        let mut lines = EventLines::default();
        let mut document = Vec::new();
        let mut raw = 0;
        while let Some(chunk) = body.chunk().await.map_err(|error| body_error(&error))? {
            raw += chunk.len();
            if raw > limit {
                return Err(McpError::ResponseTooLarge);
            }
            if !events {
                document.extend_from_slice(&chunk);
                continue;
            }
            for event in lines.feed(&chunk) {
                if let Some(settled) = self.settle_document(&event, expected) {
                    return settled.map(|value| (Some(value), raw));
                }
            }
        }
        if events {
            return Err(McpError::Protocol);
        }
        let text = String::from_utf8(document).map_err(|_| McpError::Protocol)?;
        let settled = (self.settle_document(&text, expected)).unwrap_or(Err(McpError::Protocol));
        settled.map(|value| (Some(value), raw))
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        expects_answer: bool,
        budget: Duration,
        cancel: &CancellationToken,
        max_response: usize,
    ) -> Result<Answer, McpError> {
        let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let expected = expects_answer.then(|| {
            self.next_id += 1;
            self.next_id
        });
        if let Some(id) = expected {
            message["id"] = json!(id);
        }
        let request = EgressRequest {
            method: EgressMethod::Post,
            url: self.egress.wire_url(&self.url),
            headers: self.headers(),
            body: Some(serde_json::to_vec(&message).map_err(|_| McpError::Protocol)?),
            max_response_bytes: max_response as u64,
            header_timeout: budget + EGRESS_TIMEOUT_SLACK,
            total_timeout: Some(budget + EGRESS_TIMEOUT_SLACK),
        };
        let has_session = self.session_id.is_some();
        let answer = async {
            let stream = (self.egress.fetcher.open(request, cancel).await)
                .map_err(|error| open_error(&error))?;
            match stream.status() {
                200..=299 => {}
                401 => return Err(McpError::SignInRequired),
                // #1383: a 404 on a session request means the server ended it, so no DELETE is owed.
                404 if has_session => {
                    self.session_id = None;
                    return Err(McpError::Protocol);
                }
                _ => return Err(McpError::Protocol),
            }
            let session_id = (!has_session)
                .then(|| stream.header(EgressResponseHeader::McpSessionId))
                .flatten()
                .map(str::to_owned);
            let (result, raw_bytes) = self.read_answer(stream, expected, max_response).await?;
            Ok(Answer {
                result,
                session_id,
                raw_bytes,
            })
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(McpError::Cancelled),
            () = tokio::time::sleep(budget) => Err(McpError::CallTimeout),
            answer = answer => answer,
        }
    }

    async fn initialize(&mut self, cancel: &CancellationToken) -> Result<(), McpError> {
        let budget = self.limits.initialize_timeout;
        let params = json!({
            "protocolVersion": PROTOCOL_VERSIONS[0],
            "capabilities": {},
            "clientInfo": {"name": "rsi-harness", "version": env!("CARGO_PKG_VERSION")},
        });
        let max = self.limits.max_response_bytes;
        let answer = (self.exchange("initialize", params, true, budget, cancel, max)).await?;
        let initialized: Initialized = parsed(answer.result)?;
        if !PROTOCOL_VERSIONS.contains(&initialized.protocol_version.as_str()) {
            return Err(McpError::Protocol);
        }
        if answer
            .session_id
            .as_deref()
            .is_some_and(|id| !valid_session_id(id))
        {
            return Err(McpError::Protocol);
        }
        self.session_id = answer.session_id;
        self.protocol_version = Some(initialized.protocol_version);
        self.instructions = initialized.instructions;
        (self.exchange(
            "notifications/initialized",
            json!({}),
            false,
            budget,
            cancel,
            max,
        ))
        .await?;
        Ok(())
    }

    async fn list(&mut self, cancel: &CancellationToken) -> Result<Vec<McpToolInfo>, McpError> {
        let whole = self.limits.call_timeout;
        match tokio::time::timeout(whole, self.list_pages(cancel)).await {
            Ok(listed) => listed,
            Err(_) => Err(McpError::CallTimeout),
        }
    }

    fn catalog_cap(&self) -> usize {
        self.limits
            .max_response_bytes
            .saturating_mul(CATALOG_BYTES_FACTOR)
    }

    /// #7723: `decoded` counts what the catalog keeps as parsed values, so it bounds the kept memory.
    fn checked_page(
        &self,
        page: Vec<ListedTool>,
        kept: usize,
        decoded: &mut usize,
    ) -> Result<Vec<McpToolInfo>, McpError> {
        let cap = self.catalog_cap();
        if kept + page.len() > self.limits.max_tools {
            return Err(McpError::ToolCountExceeded);
        }
        let mut checked = Vec::with_capacity(page.len());
        for tool in page {
            let described = tool.description.as_ref().map_or(0, String::len);
            if described > self.limits.max_description_bytes {
                return Err(McpError::DescriptionTooLarge);
            }
            if (tool.input_schema.as_ref()).is_some_and(|schema| !schema_shape_ok(schema)) {
                return Err(McpError::Protocol);
            }
            let schema = tool.input_schema.as_ref().map_or(0, decoded_bytes);
            *decoded += tool.name.len() + described + schema;
            if *decoded > cap {
                return Err(McpError::ResponseTooLarge);
            }
            let hint = (tool.annotations.as_ref()).and_then(|hints| hints.get("readOnlyHint"));
            checked.push(McpToolInfo {
                read_only: hint == Some(&Value::Bool(true)),
                name: tool.name,
                description: tool.description,
                input_schema: tool.input_schema,
            });
        }
        Ok(checked)
    }

    async fn list_pages(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Vec<McpToolInfo>, McpError> {
        let budget = self.limits.call_timeout;
        let cap = self.catalog_cap();
        let (mut raw, mut decoded) = (0, 0);
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let allowed = page_budget(cap, raw, self.limits.max_response_bytes)?;
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |cursor| json!({"cursor": cursor}));
            let answer =
                (self.exchange("tools/list", params, true, budget, cancel, allowed)).await?;
            raw += answer.raw_bytes;
            let page: ToolsPage = parsed(answer.result)?;
            tools.extend(self.checked_page(page.tools, tools.len(), &mut decoded)?);
            match page.next_cursor.filter(|next| !next.is_empty()) {
                Some(next) => cursor = Some(next),
                None => return Ok(tools),
            }
        }
        Err(McpError::Protocol)
    }

    async fn call(
        &mut self,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<McpToolCallOutput, McpError> {
        let budget = self.limits.call_timeout;
        let params = json!({"name": name, "arguments": arguments});
        let max = self.limits.max_response_bytes;
        let answer = (self.exchange("tools/call", params, true, budget, cancel, max)).await?;
        let result: CallResult = parsed(answer.result)?;
        let mut text = String::new();
        for block in result.content {
            match (block.get("type").and_then(Value::as_str), block.get("text")) {
                (Some("text"), Some(Value::String(part))) => text.push_str(part),
                _ => text.push_str(&bound_binary_content(block).to_string()),
            }
        }
        let output = McpToolCallOutput {
            is_error: result.is_error.unwrap_or(false),
            text,
            structured_content: result.structured_content,
        };
        let encoded = serde_json::to_vec(&output).map_err(|_| McpError::Protocol)?;
        if encoded.len() > self.limits.max_response_bytes {
            return Err(McpError::OutputTooLarge);
        }
        Ok(output)
    }

    fn kept<T>(&mut self, outcome: Result<T, McpError>) -> Result<T, McpError> {
        self.dead |= outcome.is_err();
        outcome
    }
}

async fn end_session(
    egress: McpEgress,
    url: String,
    session_id: String,
    protocol_version: Option<String>,
    limit: Duration,
) -> bool {
    let mut headers = vec![EgressHeader::McpSessionId(session_id)];
    headers.extend(protocol_version.map(EgressHeader::McpProtocolVersion));
    let request = EgressRequest {
        method: EgressMethod::Delete,
        url: egress.wire_url(&url),
        headers,
        body: None,
        max_response_bytes: 0,
        header_timeout: limit,
        total_timeout: Some(limit),
    };
    let cancel = CancellationToken::new();
    (tokio::time::timeout(limit, egress.fetcher.open(request, &cancel)).await).is_ok()
}

#[async_trait]
impl McpClient for HttpMcpClient {
    async fn list_tools(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Vec<McpToolInfo>, McpError> {
        let listed = self.list(cancel).await;
        self.kept(listed)
    }

    async fn call_tool(
        &mut self,
        name: &str,
        arguments: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<McpToolCallOutput, McpError> {
        let arguments = match arguments {
            None => json!({}),
            Some(arguments) if arguments.is_object() => arguments,
            Some(_) => return Err(McpError::Protocol),
        };
        let called = self.call(name, arguments, cancel).await;
        self.kept(called)
    }

    async fn reconnect(&self, cancel: &CancellationToken) -> Result<Connected, McpError> {
        connect_until(&self.url, &self.egress, self.limits, cancel).await
    }

    fn is_dead(&mut self) -> bool {
        self.dead
    }

    fn take_tools_changed(&self) -> bool {
        self.tools_changed.swap(false, Ordering::AcqRel)
    }

    fn instructions(&self) -> Option<String> {
        self.instructions.clone()
    }

    async fn terminate(&mut self) -> bool {
        self.dead = true;
        let Some(session_id) = self.session_id.take() else {
            return true;
        };
        let (egress, url) = (self.egress.clone(), self.url.clone());
        let version = self.protocol_version.clone();
        end_session(
            egress,
            url,
            session_id,
            version,
            self.limits.cleanup_timeout,
        )
        .await
    }
}

impl Drop for HttpMcpClient {
    fn drop(&mut self) {
        let Some(session_id) = self.session_id.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (egress, url) = (self.egress.clone(), self.url.clone());
            let version = self.protocol_version.take();
            let limit = self.limits.cleanup_timeout;
            runtime.spawn(end_session(egress, url, session_id, version, limit));
        }
    }
}

#[cfg(any(test, feature = "test-seam"))]
#[path = "mcp_http_fixture.rs"]
pub mod fixture;

#[cfg(test)]
#[path = "mcp_http_tests.rs"]
mod tests;
