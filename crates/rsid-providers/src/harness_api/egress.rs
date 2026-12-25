//! SSRF-guarded HTTP for Harness network tools (#774) and remote MCP servers
//! (hub #7522).
//!
//! #9200: it lives beside the Harness HTTP adapter (`rsid` has no room under its crate-size ceiling), as `rsid_providers::harness_api::egress`.
//!
//! The one enforcement point for Harness code that reaches the network. A
//! caller builds an [`EgressFetcher`] from the `EgressPolicy` in its
//! `ToolContext` (`context.policy.egress`) and calls [`EgressFetcher::fetch`]
//! or [`EgressFetcher::open`]; it never opens its own HTTP client.
//!
//! Both entries send every request through one vetted hop
//! (`EgressFetcher::send_vetted`), and the check is made on the address the
//! connection will actually use, so DNS rebinding cannot swap it afterwards:
//!
//! 1. only `http` and `https`, no embedded credentials;
//! 2. an IP literal is classified directly; a name is resolved once, and the
//!    request is refused when ANY answer is loopback, link-local, cloud
//!    metadata, private, unspecified, multicast or reserved;
//! 3. the client is pinned to the vetted addresses (`resolve_to_addrs`), with
//!    no proxy and no automatic redirects, so nothing re-resolves the name;
//! 4. the body is read in chunks and refused once it passes its byte cap.
//!    Response decompression is not compiled in (reqwest has no
//!    gzip/brotli/deflate feature), no `Accept-Encoding` is sent and a
//!    `Content-Encoding` body is returned as raw bytes, so the cap counts the
//!    bytes on the wire and a compression bomb cannot expand past it.
//!
//! [`EgressFetcher::fetch`] is the buffered GET of the web tools: it follows
//! redirects by hand up to `max_redirects`, each target going back through
//! the hop, under one total deadline (`request_timeout_secs`).
//!
//! [`EgressFetcher::open`] is the streaming entry for a remote MCP server and
//! its sign-in endpoints: `GET`, `POST` or `DELETE` with a closed header set.
//! It is stricter than `fetch`:
//!
//! * `https` only;
//! * a redirect is **never** followed. A 3xx answer is the typed refusal
//!   `egress_redirect_refused`, which is what keeps an `Authorization` header
//!   from being replayed to another address;
//! * `harness_egress_mode=offline` and a daemon started with `SEED_OFFLINE`
//!   both refuse (`egress_offline`) before any name is resolved;
//! * its errors name the origin at most, never a path, query, header value or
//!   response text.
//!
//! The POST in the hop is the one production POST whose URL is not a source
//! literal. The model-control validator admits it only at that item
//! (`AllowedExclusionOperation::EgressVettedHttpPost`); see "Model-control
//! registry" in `crates/rsid-store/AGENTS.md`.

use crate::vault::SecretString;
use async_trait::async_trait;
use reqwest::Url;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue,
    LOCATION, WWW_AUTHENTICATE,
};
pub use rsi_common::egress_policy::EGRESS_OFFLINE;
use rsi_common::egress_policy::{
    BlockedClass, EGRESS_DENIED, EGRESS_FAILED, EGRESS_LIMIT_EXCEEDED, EgressError, EgressMode,
    EgressPolicy, blocked_class,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// Refusal code of [`EgressFetcher::open`] for a 3xx answer.
pub const EGRESS_REDIRECT_REFUSED: &str = "egress_redirect_refused";

const MCP_SESSION_ID: &str = "mcp-session-id";
const MCP_PROTOCOL_VERSION: &str = "mcp-protocol-version";
const LAST_EVENT_ID: &str = "last-event-id";

/// The DNS seam. Production resolves through the system resolver; tests inject
/// fixed answers so no real network is touched.
#[async_trait]
pub trait EgressResolver: Send + Sync {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<IpAddr>>;
}

pub struct SystemResolver;

#[async_trait]
impl EgressResolver for SystemResolver {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((host, port))
            .await?
            .map(|addr| addr.ip())
            .collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedResponse {
    /// The URL that produced the body, after redirects.
    pub final_url: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub redirects: u8,
    pub body: Vec<u8>,
}

/// The request methods [`EgressFetcher::open`] sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressMethod {
    Get,
    Post,
    Delete,
}

/// The closed set of request headers [`EgressFetcher::open`] sends. A caller
/// cannot name a header, so it cannot set `Host`, a cookie or a proxy header.
#[derive(Clone)]
pub enum EgressHeader {
    /// `Accept`, a compile-time media-type list.
    Accept(&'static str),
    /// `Content-Type`, a compile-time media type.
    ContentType(&'static str),
    /// `Authorization: Bearer <secret>`. The value is marked sensitive and is
    /// sent only to the vetted destination of this one request.
    Bearer(SecretString),
    /// `Mcp-Session-Id`, as the server issued it.
    McpSessionId(String),
    /// `MCP-Protocol-Version`.
    McpProtocolVersion(String),
    /// `Last-Event-ID`, to resume a server-sent event stream.
    LastEventId(String),
}

impl EgressHeader {
    fn name(&self) -> HeaderName {
        match self {
            Self::Accept(_) => ACCEPT,
            Self::ContentType(_) => CONTENT_TYPE,
            Self::Bearer(_) => AUTHORIZATION,
            Self::McpSessionId(_) => HeaderName::from_static(MCP_SESSION_ID),
            Self::McpProtocolVersion(_) => HeaderName::from_static(MCP_PROTOCOL_VERSION),
            Self::LastEventId(_) => HeaderName::from_static(LAST_EVENT_ID),
        }
    }

    /// The wire pair. A value that is not legal header text (a control
    /// character, a line break) is refused by name; the value is never echoed.
    fn pair(&self) -> Result<(HeaderName, HeaderValue), EgressError> {
        let name = self.name();
        let value = match self {
            Self::Accept(value) | Self::ContentType(value) => HeaderValue::from_str(value),
            Self::Bearer(secret) => {
                let text = Zeroizing::new(format!("Bearer {}", secret.expose()));
                HeaderValue::from_str(&text).map(|mut value| {
                    value.set_sensitive(true);
                    value
                })
            }
            Self::McpSessionId(value)
            | Self::McpProtocolVersion(value)
            | Self::LastEventId(value) => HeaderValue::from_str(value),
        }
        .map_err(|_| {
            EgressError::Failed(format!("the {name} request header value is not valid text"))
        })?;
        Ok((name, value))
    }
}

/// Names the header only: a bearer, a session id or an event id is never
/// printed.
impl std::fmt::Debug for EgressHeader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "EgressHeader({})", self.name())
    }
}

/// One request for [`EgressFetcher::open`].
#[derive(Clone)]
pub struct EgressRequest {
    pub method: EgressMethod,
    pub url: String,
    pub headers: Vec<EgressHeader>,
    pub body: Option<Vec<u8>>,
    /// Cap on the response body of this call, in bytes on the wire. The
    /// policy's `max_response_bytes` stays the ceiling.
    pub max_response_bytes: u64,
    /// Limit for name resolution, connect and the response headers.
    pub header_timeout: Duration,
    /// Limit for the whole exchange including the body, counted from the
    /// start of `open`. `None` is for a long-lived event stream, which is
    /// bounded by the byte cap and by cancellation.
    pub total_timeout: Option<Duration>,
}

/// The method, the origin, the header names and the body length. Never the
/// path, the query, a header value or the body.
impl std::fmt::Debug for EgressRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let origin = Url::parse(&self.url)
            .map(|url| origin_label(&url))
            .unwrap_or_else(|_| "<invalid URL>".to_owned());
        formatter
            .debug_struct("EgressRequest")
            .field("method", &self.method)
            .field("origin", &origin)
            .field("headers", &self.headers)
            .field("body_bytes", &self.body.as_ref().map(Vec::len))
            .field("max_response_bytes", &self.max_response_bytes)
            .field("header_timeout", &self.header_timeout)
            .field("total_timeout", &self.total_timeout)
            .finish()
    }
}

/// The closed set of response headers a caller of [`EgressFetcher::open`]
/// reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressResponseHeader {
    ContentType,
    McpSessionId,
    /// The sign-in challenge of a 401. Remote-controlled text: parse it,
    /// never copy it into a tool result, an event or a log.
    WwwAuthenticate,
}

/// A typed refusal or failure of [`EgressFetcher::open`]. The code is stable;
/// the message says what to change and names the origin at most.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressOpenError {
    /// The session's egress mode is `offline`, or the daemon is offline.
    Offline(String),
    /// The destination is refused by policy.
    Denied(String),
    /// The server answered 3xx. Nothing was followed.
    RedirectRefused(String),
    /// A response-size or time cap was hit.
    LimitExceeded(String),
    /// A transport failure that is not a policy decision.
    Failed(String),
}

impl EgressOpenError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Offline(_) => EGRESS_OFFLINE,
            Self::Denied(_) => EGRESS_DENIED,
            Self::RedirectRefused(_) => EGRESS_REDIRECT_REFUSED,
            Self::LimitExceeded(_) => EGRESS_LIMIT_EXCEEDED,
            Self::Failed(_) => EGRESS_FAILED,
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Offline(m)
            | Self::Denied(m)
            | Self::RedirectRefused(m)
            | Self::LimitExceeded(m)
            | Self::Failed(m) => m,
        }
    }
}

impl std::fmt::Display for EgressOpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for EgressOpenError {}

impl From<EgressError> for EgressOpenError {
    fn from(error: EgressError) -> Self {
        match error {
            EgressError::Offline(message) => Self::Offline(message),
            EgressError::Denied(message) => Self::Denied(message),
            EgressError::LimitExceeded(message) => Self::LimitExceeded(message),
            EgressError::Failed(message) => Self::Failed(message),
        }
    }
}

/// The answer to [`EgressFetcher::open`]: the status, the response headers and
/// a body that is still on the wire.
pub struct EgressStream {
    status: u16,
    headers: HeaderMap,
    body: EgressBody,
}

impl EgressStream {
    #[must_use]
    pub const fn status(&self) -> u16 {
        self.status
    }

    /// The header's value when the server sent it as visible ASCII.
    #[must_use]
    pub fn header(&self, header: EgressResponseHeader) -> Option<&str> {
        let name = match header {
            EgressResponseHeader::ContentType => CONTENT_TYPE,
            EgressResponseHeader::McpSessionId => HeaderName::from_static(MCP_SESSION_ID),
            EgressResponseHeader::WwwAuthenticate => WWW_AUTHENTICATE,
        };
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    pub fn body_mut(&mut self) -> &mut EgressBody {
        &mut self.body
    }

    #[must_use]
    pub fn into_body(self) -> EgressBody {
        self.body
    }
}

/// The status only: response headers and body are remote-controlled text.
impl std::fmt::Debug for EgressStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EgressStream")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// A response body read chunk by chunk under a byte cap, an optional deadline
/// and the caller's cancellation token.
pub struct EgressBody {
    response: reqwest::Response,
    cap: u64,
    read: u64,
    deadline: Option<tokio::time::Instant>,
    limit_secs: u64,
    cancel: CancellationToken,
}

impl EgressBody {
    /// The next chunk, or `None` at the end of the body.
    ///
    /// # Errors
    /// `egress_limit_exceeded` once the body passes its byte cap or its
    /// deadline, `egress_failed` for cancellation or a transport failure.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, EgressError> {
        let deadline = self.deadline;
        let chunk = tokio::select! {
            biased;
            () = self.cancel.cancelled() => {
                return Err(EgressError::Failed("fetch cancelled".into()));
            }
            () = sleep_until_optional(deadline) => return Err(timeout_error(self.limit_secs)),
            chunk = self.response.chunk() => chunk.map_err(|error| {
                EgressError::Failed(format!("reading response failed: {}", error.without_url()))
            })?,
        };
        let Some(chunk) = chunk else {
            return Ok(None);
        };
        self.read = self.read.saturating_add(chunk.len() as u64);
        if self.read > self.cap {
            return Err(too_big(self.cap));
        }
        Ok(Some(chunk.to_vec()))
    }

    /// Read the rest of the body into memory, under the same cap.
    ///
    /// # Errors
    /// As [`EgressBody::chunk`].
    pub async fn collect(mut self) -> Result<Vec<u8>, EgressError> {
        let mut body = Vec::new();
        while let Some(chunk) = self.chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn timeout_error(limit_secs: u64) -> EgressError {
    EgressError::LimitExceeded(format!("fetch exceeded the {limit_secs} s time limit"))
}

fn too_big(cap: u64) -> EgressError {
    EgressError::LimitExceeded(format!("response body exceeds the {cap} byte limit"))
}

/// `scheme://host[:port]`: what an [`EgressFetcher::open`] error may name.
fn origin_label(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

pub struct EgressFetcher {
    policy: EgressPolicy,
    resolver: Arc<dyn EgressResolver>,
    /// Test seam: after a hop's addresses pass classification, connect here
    /// instead (a local test server standing in for a public host). Compiled
    /// only for tests: `test-seam` is reachable through dev-dependency edges
    /// alone and `build.rs` refuses it in a release build.
    #[cfg(any(test, feature = "test-seam"))]
    connect_override: Option<SocketAddr>,
}

enum Target {
    Ip(IpAddr),
    Domain(String),
}

/// One vetted request: what [`EgressFetcher::send_vetted`] sends.
struct Hop<'a> {
    method: EgressMethod,
    url: &'a Url,
    /// How an error names the destination: the whole URL for `fetch` (the
    /// model supplied it), the origin for `open`.
    shown: &'a str,
    headers: &'a [EgressHeader],
    body: Option<Vec<u8>>,
    /// Limit for name resolution, connect and the response headers.
    deadline: tokio::time::Instant,
    /// Limit for reading the body.
    body_deadline: Option<tokio::time::Instant>,
    /// The time limits an error names, for the headers and for the body.
    limit_secs: u64,
    body_limit_secs: u64,
    max_response_bytes: u64,
}

/// The `url` crate has already normalised numeric hosts (`2130706433`,
/// `0x7f.1`, `[::ffff:127.0.0.1]`) to canonical IP text, so a host that parses
/// as an IP here is an IP literal and everything else is a name.
fn host_target(url: &Url) -> Option<Target> {
    let host = url.host_str()?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    Some(match bare.parse::<IpAddr>() {
        Ok(ip) => Target::Ip(ip),
        Err(_) => Target::Domain(host.to_owned()),
    })
}

fn denied(message: String) -> EgressError {
    EgressError::Denied(message)
}

fn blocked_message(what: &str, class: BlockedClass) -> String {
    format!(
        "{what} is a {} address; Harness network tools reach public addresses only",
        class.as_str()
    )
}

impl EgressFetcher {
    #[must_use]
    pub fn with_resolver(policy: EgressPolicy, resolver: Arc<dyn EgressResolver>) -> Self {
        Self {
            policy,
            resolver,
            #[cfg(any(test, feature = "test-seam"))]
            connect_override: None,
        }
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_connect_override(mut self, addr: SocketAddr) -> Self {
        self.connect_override = Some(addr);
        self
    }

    /// GET `raw_url` under the egress policy.
    ///
    /// # Errors
    /// `egress_offline` when the session's egress mode is `offline` or the
    /// daemon runs with `SEED_OFFLINE` (nothing is resolved), exactly as
    /// [`EgressFetcher::open`] refuses it;
    /// `egress_denied` for a refused destination (including a redirect
    /// target), `egress_limit_exceeded` for the redirect, size or time caps,
    /// `egress_failed` for any other transport failure.
    pub async fn fetch(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<FetchedResponse, EgressError> {
        self.fetch_with_daemon_offline(raw_url, None, cancel, crate::offline::is_offline())
            .await
    }

    pub async fn fetch_accepting(
        &self,
        raw_url: &str,
        accept: &'static str,
        cancel: &CancellationToken,
    ) -> Result<FetchedResponse, EgressError> {
        self.fetch_with_daemon_offline(raw_url, Some(accept), cancel, crate::offline::is_offline())
            .await
    }

    /// [`EgressFetcher::fetch`] with the daemon-wide `SEED_OFFLINE` switch
    /// passed in, so a test can set it without a process-wide static.
    async fn fetch_with_daemon_offline(
        &self,
        raw_url: &str,
        accept: Option<&'static str>,
        cancel: &CancellationToken,
        daemon_offline: bool,
    ) -> Result<FetchedResponse, EgressError> {
        let request_headers: Vec<EgressHeader> =
            accept.map(EgressHeader::Accept).into_iter().collect();
        if let Some(refusal) = offline_refusal(self.policy.mode, daemon_offline) {
            return Err(refusal);
        }
        let mut url = Url::parse(raw_url)
            .map_err(|error| EgressError::Failed(format!("invalid URL {raw_url:?}: {error}")))?;
        let mut redirects: u8 = 0;
        let limit_secs = self.policy.request_timeout_secs.max(1);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(limit_secs);
        loop {
            let shown = url.to_string();
            let (status, headers, body) = self
                .send_vetted(
                    Hop {
                        method: EgressMethod::Get,
                        url: &url,
                        shown: &shown,
                        headers: &request_headers,
                        body: None,
                        deadline,
                        body_deadline: Some(deadline),
                        limit_secs,
                        body_limit_secs: limit_secs,
                        max_response_bytes: self.policy.max_response_bytes,
                    },
                    cancel,
                )
                .await?;
            if status.is_redirection()
                && let Some(location) = headers.get(LOCATION)
            {
                if redirects >= self.policy.max_redirects {
                    return Err(EgressError::LimitExceeded(format!(
                        "redirect limit of {} exceeded at {}",
                        self.policy.max_redirects, url
                    )));
                }
                redirects += 1;
                let location = location.to_str().map_err(|_| {
                    EgressError::Failed("redirect Location header is not valid text".into())
                })?;
                url = url.join(location).map_err(|error| {
                    EgressError::Failed(format!("invalid redirect target {location:?}: {error}"))
                })?;
                continue;
            }
            let content_type = headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            declared_length_fits(&headers, self.policy.max_response_bytes)?;
            let body = body.collect().await?;
            return Ok(FetchedResponse {
                final_url: url.to_string(),
                status: status.as_u16(),
                content_type,
                redirects,
                body,
            });
        }
    }

    /// Send one `GET`, `POST` or `DELETE` under the egress policy and hand
    /// back the status, the response headers and the body as a stream.
    ///
    /// Stricter than [`EgressFetcher::fetch`]: `https` only, and a redirect is
    /// never followed, so no request header reaches an address other than the
    /// vetted destination of `request.url`.
    ///
    /// # Errors
    /// `egress_offline` when the session's egress mode is `offline` or the
    /// daemon runs with `SEED_OFFLINE` (nothing is resolved);
    /// `egress_denied` for a refused destination or scheme;
    /// `egress_redirect_refused` for a 3xx answer;
    /// `egress_limit_exceeded` for a declared length over the cap or a passed
    /// time limit; `egress_failed` for any other transport failure.
    pub async fn open(
        &self,
        request: EgressRequest,
        cancel: &CancellationToken,
    ) -> Result<EgressStream, EgressOpenError> {
        if let Some(refusal) = offline_refusal(self.policy.mode, crate::offline::is_offline()) {
            return Err(refusal.into());
        }
        // A header named twice is refused, not deduplicated: which value
        // should win (two bearers?) is the caller's decision, and it is
        // refused before any name is resolved or byte sent (hub review #7624
        // N4).
        refuse_duplicate_headers(&request.headers)?;
        // The parse error would echo the input, so it is dropped.
        let url = Url::parse(&request.url).map_err(|_| {
            EgressOpenError::Failed("the request URL is not a valid absolute URL".into())
        })?;
        if url.scheme() != "https" && !self.plain_http_allowed() {
            return Err(EgressOpenError::Denied(format!(
                "scheme {:?} is not allowed here; only https (use an https URL)",
                url.scheme()
            )));
        }
        let shown = origin_label(&url);
        let limit_secs = request.header_timeout.as_secs().max(1);
        let started = tokio::time::Instant::now();
        let max_response_bytes = request
            .max_response_bytes
            .min(self.policy.max_response_bytes);
        let (status, headers, body) = self
            .send_vetted(
                Hop {
                    method: request.method,
                    url: &url,
                    shown: &shown,
                    headers: &request.headers,
                    body: request.body,
                    deadline: started + request.header_timeout,
                    body_deadline: request.total_timeout.map(|limit| started + limit),
                    limit_secs,
                    body_limit_secs: request
                        .total_timeout
                        .map_or(limit_secs, |limit| limit.as_secs().max(1)),
                    max_response_bytes,
                },
                cancel,
            )
            .await?;
        if status.is_redirection() {
            // The Location value is remote-controlled text and is not echoed.
            return Err(EgressOpenError::RedirectRefused(format!(
                "{shown} answered with redirect status {}; a redirect is never followed here, \
                 so no request header is replayed to another address. Configure the final URL \
                 of the server",
                status.as_u16()
            )));
        }
        declared_length_fits(&headers, max_response_bytes)?;
        Ok(EgressStream {
            status: status.as_u16(),
            headers,
            body,
        })
    }

    /// Plain `http` on the [`EgressFetcher::open`] path: only in a test build
    /// (`test-seam`) whose connection is overridden to a local server.
    fn plain_http_allowed(&self) -> bool {
        #[cfg(any(test, feature = "test-seam"))]
        {
            self.connect_override.is_some()
        }
        #[cfg(not(any(test, feature = "test-seam")))]
        {
            false
        }
    }

    /// Vet one hop and return the addresses its connection is pinned to.
    ///
    /// Name resolution runs under the same deadline and cancellation as
    /// connect and the response headers, so a stalled resolver cannot outlive
    /// the advertised time limit.
    async fn vet(
        &self,
        hop: &Hop<'_>,
        cancel: &CancellationToken,
    ) -> Result<Vec<SocketAddr>, EgressError> {
        let url = hop.url;
        let shown = hop.shown;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(denied(format!(
                "scheme {:?} is not allowed; only http and https",
                url.scheme()
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(denied("URLs with embedded credentials are refused".into()));
        }
        let port = url
            .port_or_known_default()
            .ok_or_else(|| EgressError::Failed(format!("URL {shown} has no usable port")))?;
        let addrs: Vec<IpAddr> = match host_target(url) {
            None => return Err(EgressError::Failed(format!("URL {shown} has no host"))),
            Some(Target::Ip(ip)) => vec![ip],
            Some(Target::Domain(name)) => {
                let bare = name.trim_end_matches('.').to_ascii_lowercase();
                if bare == "localhost" || bare.ends_with(".localhost") {
                    return Err(denied(blocked_message(&name, BlockedClass::Loopback)));
                }
                let lookup = self.resolver.resolve(&name, port);
                let answers = tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        return Err(EgressError::Failed("fetch cancelled".into()));
                    }
                    () = tokio::time::sleep_until(hop.deadline) => {
                        return Err(timeout_error(hop.limit_secs));
                    }
                    answers = lookup => answers.map_err(|error| {
                        EgressError::Failed(format!("could not resolve {name}: {error}"))
                    })?,
                };
                if answers.is_empty() {
                    return Err(EgressError::Failed(format!("{name} did not resolve")));
                }
                answers
            }
        };
        for ip in &addrs {
            if let Some(class) = blocked_class(*ip) {
                return Err(denied(blocked_message(
                    &format!("{} ({ip})", url.host_str().unwrap_or_default()),
                    class,
                )));
            }
        }
        #[cfg(any(test, feature = "test-seam"))]
        if let Some(addr) = self.connect_override {
            return Ok(vec![addr]);
        }
        Ok(addrs
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect())
    }

    /// The one hop every egress request takes: vet the destination, pin a
    /// client to the vetted addresses with no proxy and no automatic
    /// redirects, send, and return the answer with its body unread.
    ///
    /// This item holds the daemon's only POST to a URL that is not a source
    /// literal. The model-control validator admits it here and nowhere else,
    /// and checks this shape (`EgressVettedHttpPost`): keep the `vet` call,
    /// the redirect policy, `no_proxy` and the address pin in this function.
    async fn send_vetted(
        &self,
        hop: Hop<'_>,
        cancel: &CancellationToken,
    ) -> Result<(reqwest::StatusCode, HeaderMap, EgressBody), EgressError> {
        let pinned = self.vet(&hop, cancel).await?;
        let mut builder = rsi_common::http_client::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .pool_max_idle_per_host(0)
            .user_agent("rsi-harness-fetch");
        if let Some(Target::Domain(name)) = host_target(hop.url) {
            builder = builder.resolve_to_addrs(&name, &pinned);
        }
        let client = builder
            .build()
            .map_err(|error| EgressError::Failed(format!("http client: {error}")))?;
        let mut request = match hop.method {
            EgressMethod::Get => client.get(hop.url.clone()),
            EgressMethod::Post => client.post(hop.url.clone()),
            EgressMethod::Delete => client.delete(hop.url.clone()),
        };
        for header in hop.headers {
            let (name, value) = header.pair()?;
            request = request.header(name, value);
        }
        if let Some(body) = hop.body {
            request = request.body(body);
        }
        let shown = hop.shown;
        let pending = request.send();
        let response = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EgressError::Failed("fetch cancelled".into())),
            () = tokio::time::sleep_until(hop.deadline) => {
                return Err(timeout_error(hop.limit_secs));
            }
            response = pending => response.map_err(|error| EgressError::Failed(
                format!("request to {shown} failed: {}", error.without_url())
            ))?,
        };
        let status = response.status();
        let headers = response.headers().clone();
        Ok((
            status,
            headers,
            EgressBody {
                response,
                cap: hop.max_response_bytes,
                read: 0,
                deadline: hop.body_deadline,
                limit_secs: hop.body_limit_secs,
                cancel: cancel.clone(),
            },
        ))
    }
}

/// The refusal of [`EgressFetcher::fetch`] and [`EgressFetcher::open`] when
/// nothing may leave the host: the session's egress mode is `offline`, or the
/// daemon itself is (`SEED_OFFLINE`, `rsid_core::offline`). Checked before a
/// URL is parsed or a name resolved.
#[must_use]
pub fn offline_refusal(mode: EgressMode, daemon_offline: bool) -> Option<EgressError> {
    if mode == EgressMode::Offline {
        return Some(EgressError::Offline(
            "network egress is offline for this session (harness_egress_mode=offline); \
             set harness_egress_mode=deny_private to reach the network"
                .into(),
        ));
    }
    daemon_offline.then(|| {
        EgressError::Offline(
            "the daemon is offline (SEED_OFFLINE is set); start it without SEED_OFFLINE to \
             reach the network"
                .into(),
        )
    })
}

/// Refuse a request that names one header of the closed set twice. The
/// message names the header, never a value.
fn refuse_duplicate_headers(headers: &[EgressHeader]) -> Result<(), EgressOpenError> {
    let mut seen: Vec<HeaderName> = Vec::with_capacity(headers.len());
    for header in headers {
        let name = header.name();
        if seen.contains(&name) {
            return Err(EgressOpenError::Failed(format!(
                "the {name} request header is given more than once; send it once"
            )));
        }
        seen.push(name);
    }
    Ok(())
}

/// Refuse a body whose declared length is already over the cap, before any of
/// it is read.
fn declared_length_fits(headers: &HeaderMap, cap: u64) -> Result<(), EgressError> {
    match headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
    {
        Some(declared) if declared > cap => Err(too_big(cap)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Fixed DNS answers; an unknown name is an error, and every lookup is
    /// recorded so a test can prove a literal never reached the resolver.
    struct FixedResolver {
        answers: HashMap<&'static str, Vec<IpAddr>>,
        lookups: std::sync::Mutex<Vec<String>>,
    }

    impl FixedResolver {
        fn new(answers: &[(&'static str, &[&str])]) -> Arc<Self> {
            Arc::new(Self {
                answers: answers
                    .iter()
                    .map(|(name, ips)| (*name, ips.iter().map(|ip| ip.parse().unwrap()).collect()))
                    .collect(),
                lookups: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl EgressResolver for FixedResolver {
        async fn resolve(&self, host: &str, _port: u16) -> std::io::Result<Vec<IpAddr>> {
            self.lookups.lock().unwrap().push(host.to_owned());
            self.answers
                .get(host)
                .cloned()
                .ok_or_else(|| std::io::Error::other("no such host"))
        }
    }

    fn resolver() -> Arc<FixedResolver> {
        FixedResolver::new(&[
            ("public.test", &["8.8.8.8"]),
            ("rebind.test", &["127.0.0.1"]),
            ("metadata.test", &["169.254.169.254"]),
            ("mixed.test", &["8.8.8.8", "10.0.0.5"]),
            ("v6private.test", &["fd12:3456::1"]),
        ])
    }

    /// Serve `respond(path)` for every connection until the test ends. The
    /// handler returns the whole raw HTTP response.
    async fn serve<F>(respond: F) -> SocketAddr
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let respond = Arc::new(respond);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let respond = Arc::clone(&respond);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let _ = stream.write_all(respond(&path).as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn redirect(location: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    fn fetcher(resolver: Arc<FixedResolver>) -> EgressFetcher {
        EgressFetcher::with_resolver(EgressPolicy::default(), resolver)
    }

    async fn fetch(fetcher: &EgressFetcher, url: &str) -> Result<FetchedResponse, EgressError> {
        fetcher.fetch(url, &CancellationToken::new()).await
    }

    fn assert_denied(result: Result<FetchedResponse, EgressError>, needle: &str) {
        match result {
            Err(EgressError::Denied(message)) => {
                assert!(message.contains(needle), "{message:?} lacks {needle:?}");
            }
            other => panic!("expected egress_denied ({needle}), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ip_literals_in_every_blocked_class_are_denied_without_a_lookup() {
        let resolver = resolver();
        let fetcher = fetcher(Arc::clone(&resolver));
        for (url, class) in [
            ("http://127.0.0.1/", "loopback"),
            ("http://127.0.0.1:8080/admin", "loopback"),
            ("http://[::1]/", "loopback"),
            ("http://[::ffff:127.0.0.1]/", "loopback"),
            ("http://2130706433/", "loopback"),
            ("http://0x7f.1/", "loopback"),
            ("http://169.254.169.254/latest/meta-data/", "cloud metadata"),
            ("http://[fd00:ec2::254]/", "cloud metadata"),
            ("http://169.254.10.10/", "link-local"),
            ("http://[fe80::1]/", "link-local"),
            ("http://10.0.0.1/", "private range"),
            ("http://172.16.5.5/", "private range"),
            ("http://192.168.1.1/", "private range"),
            ("http://100.64.0.1/", "private range"),
            ("http://[fc00::1]/", "private range"),
            ("http://0.0.0.0/", "unspecified"),
            ("https://224.0.0.1/", "multicast"),
        ] {
            assert_denied(fetch(&fetcher, url).await, class);
        }
        assert!(resolver.lookups.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn localhost_names_and_bad_schemes_and_credentials_are_denied() {
        let fetcher = fetcher(resolver());
        assert_denied(fetch(&fetcher, "http://localhost:3000/").await, "loopback");
        assert_denied(fetch(&fetcher, "http://LOCALHOST./").await, "loopback");
        assert_denied(fetch(&fetcher, "http://app.localhost/").await, "loopback");
        assert_denied(fetch(&fetcher, "file:///etc/passwd").await, "scheme");
        assert_denied(fetch(&fetcher, "ftp://public.test/x").await, "scheme");
        assert_denied(
            fetch(&fetcher, "http://user:pw@public.test/").await,
            "credentials",
        );
    }

    #[tokio::test]
    async fn a_hostname_resolving_to_a_blocked_address_is_denied() {
        let fetcher = fetcher(resolver());
        assert_denied(fetch(&fetcher, "http://rebind.test/").await, "loopback");
        assert_denied(
            fetch(&fetcher, "http://metadata.test/").await,
            "cloud metadata",
        );
        assert_denied(
            fetch(&fetcher, "http://v6private.test/").await,
            "private range",
        );
        // One private answer among public ones poisons the whole name.
        assert_denied(fetch(&fetcher, "http://mixed.test/").await, "private range");
    }

    /// `fetch` refuses offline exactly as `open` does (hub review #7624 N3):
    /// the same typed error, before any name is resolved or request sent.
    #[tokio::test]
    async fn fetch_is_refused_offline_with_the_typed_error_open_returns() {
        let resolver = resolver();
        let fetcher = EgressFetcher::with_resolver(
            EgressPolicy::for_mode(EgressMode::Offline),
            resolver.clone(),
        );
        let session = fetch(&fetcher, "http://public.test/")
            .await
            .expect_err("a session in offline mode reaches nothing");
        assert_eq!(session.code(), EGRESS_OFFLINE, "{session}");
        assert!(
            session.message().contains("harness_egress_mode=offline"),
            "{session}"
        );
        let opened = open(
            &fetcher,
            open_request(EgressMethod::Get, "https://public.test/"),
        )
        .await
        .expect_err("open is refused alike");
        assert_eq!(EgressOpenError::from(session), opened);

        // The daemon-wide switch (`SEED_OFFLINE`) refuses whatever the
        // session's mode is, and nothing is looked up or contacted.
        let (server, seen) = serve_recording(|_| ok("hi")).await;
        let online = EgressFetcher::with_resolver(EgressPolicy::default(), resolver.clone())
            .with_connect_override(server);
        let daemon = online
            .fetch_with_daemon_offline("http://public.test/", None, &CancellationToken::new(), true)
            .await
            .expect_err("a daemon started with SEED_OFFLINE reaches nothing");
        assert_eq!(daemon.code(), EGRESS_OFFLINE, "{daemon}");
        assert!(daemon.message().contains("SEED_OFFLINE"), "{daemon}");
        assert_eq!(*resolver.lookups.lock().unwrap(), Vec::<String>::new());
        assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());
        // With the switch off the same fetcher reaches the server.
        let reached = online
            .fetch_with_daemon_offline(
                "http://public.test/",
                None,
                &CancellationToken::new(),
                false,
            )
            .await
            .expect("online fetch");
        assert_eq!(reached.status, 200);
    }

    #[tokio::test]
    async fn an_allowed_public_address_is_fetched() {
        let server = serve(|path| ok(&format!("hello from {path}"))).await;
        let fetcher = fetcher(resolver()).with_connect_override(server);
        let response = fetch(&fetcher, "http://public.test/page").await.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"hello from /page");
        assert_eq!(response.content_type.as_deref(), Some("text/plain"));
        assert_eq!(response.redirects, 0);
    }

    #[tokio::test]
    async fn a_redirect_to_a_public_address_is_followed() {
        let server = serve(|path| match path {
            "/start" => redirect("/landing"),
            _ => ok("landed"),
        })
        .await;
        let fetcher = fetcher(resolver()).with_connect_override(server);
        let response = fetch(&fetcher, "http://public.test/start").await.unwrap();
        assert_eq!(response.body, b"landed");
        assert_eq!(response.redirects, 1);
        assert_eq!(response.final_url, "http://public.test/landing");
    }

    #[tokio::test]
    async fn a_redirect_to_a_blocked_address_is_denied() {
        for (target, class) in [
            ("http://127.0.0.1:1/secret", "loopback"),
            ("http://169.254.169.254/latest/meta-data/", "cloud metadata"),
            ("http://[::1]/", "loopback"),
            ("http://rebind.test/", "loopback"),
            ("//10.0.0.7/internal", "private range"),
        ] {
            let target = target.to_owned();
            let server = serve(move |_| redirect(&target)).await;
            let fetcher = fetcher(resolver()).with_connect_override(server);
            assert_denied(fetch(&fetcher, "http://public.test/").await, class);
        }
    }

    #[tokio::test]
    async fn redirect_and_size_caps_are_enforced_with_a_visible_error() {
        let looping = serve(|_| redirect("/again")).await;
        let mut policy = EgressPolicy::default();
        policy.max_redirects = 3;
        let fetcher =
            EgressFetcher::with_resolver(policy, resolver()).with_connect_override(looping);
        match fetch(&fetcher, "http://public.test/").await {
            Err(EgressError::LimitExceeded(message)) => {
                assert!(message.contains("redirect limit of 3"), "{message}");
            }
            other => panic!("expected the redirect cap, got {other:?}"),
        }

        let big = serve(|_| ok(&"x".repeat(2048))).await;
        let mut policy = EgressPolicy::default();
        policy.max_response_bytes = 1024;
        let fetcher = EgressFetcher::with_resolver(policy, resolver()).with_connect_override(big);
        let error = fetch(&fetcher, "http://public.test/").await.unwrap_err();
        assert_eq!(
            error.code(),
            rsi_common::egress_policy::EGRESS_LIMIT_EXCEEDED
        );
        assert!(error.to_string().contains("1024 byte limit"), "{error}");
    }

    #[tokio::test]
    async fn an_undeclared_length_body_is_capped_while_streaming() {
        // No Content-Length: the cap must trip on the bytes actually read.
        let server = serve(|_| {
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                "y".repeat(4096)
            )
        })
        .await;
        let mut policy = EgressPolicy::default();
        policy.max_response_bytes = 1000;
        let fetcher =
            EgressFetcher::with_resolver(policy, resolver()).with_connect_override(server);
        let error = fetch(&fetcher, "http://public.test/").await.unwrap_err();
        assert!(matches!(error, EgressError::LimitExceeded(_)), "{error:?}");
    }

    /// A resolver that never answers for `hang.test` (a stalled DNS server).
    struct StalledResolver {
        inner: Arc<FixedResolver>,
    }

    #[async_trait]
    impl EgressResolver for StalledResolver {
        async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<IpAddr>> {
            if host == "hang.test" {
                std::future::pending::<()>().await;
            }
            self.inner.resolve(host, port).await
        }
    }

    fn stalled_fetcher(server: Option<SocketAddr>) -> EgressFetcher {
        let mut policy = EgressPolicy::default();
        policy.request_timeout_secs = 1;
        let fetcher =
            EgressFetcher::with_resolver(policy, Arc::new(StalledResolver { inner: resolver() }));
        match server {
            Some(server) => fetcher.with_connect_override(server),
            None => fetcher,
        }
    }

    fn assert_time_limit(
        result: Result<FetchedResponse, EgressError>,
        started: std::time::Instant,
    ) {
        match result {
            Err(EgressError::LimitExceeded(message)) => {
                assert!(message.contains("1 s time limit"), "{message}");
            }
            other => panic!("expected the visible time limit, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the resolver stall outlived the deadline: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_resolver_that_never_answers_hits_the_time_limit_on_the_first_hop() {
        let started = std::time::Instant::now();
        let result = fetch(&stalled_fetcher(None), "http://hang.test/").await;
        assert_time_limit(result, started);
    }

    #[tokio::test]
    async fn a_resolver_that_never_answers_hits_the_time_limit_on_a_redirect_hop() {
        let server = serve(|path| match path {
            "/start" => redirect("http://hang.test/next"),
            _ => ok("unreachable"),
        })
        .await;
        let started = std::time::Instant::now();
        let result = fetch(&stalled_fetcher(Some(server)), "http://public.test/start").await;
        assert_time_limit(result, started);
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_stalled_resolver() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let error = stalled_fetcher(None)
            .fetch("http://hang.test/", &cancel)
            .await
            .unwrap_err();
        assert_eq!(error, EgressError::Failed("fetch cancelled".into()));
    }

    /// A server that records the raw request and answers with `response`.
    async fn serve_capturing(response: String) -> (SocketAddr, Arc<std::sync::Mutex<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                *record.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (addr, seen)
    }

    /// Decompression is disabled: no `Accept-Encoding` is offered and a
    /// `Content-Encoding` body comes back as the raw bytes on the wire, which
    /// is what the byte cap counts.
    #[tokio::test]
    async fn compressed_responses_are_not_decoded_and_the_cap_counts_wire_bytes() {
        let raw = "not-actually-gzip-bytes";
        let (server, seen) = serve_capturing(format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{raw}",
            raw.len()
        ))
        .await;
        let response = fetch(
            &fetcher(resolver()).with_connect_override(server),
            "http://public.test/",
        )
        .await
        .unwrap();
        assert_eq!(response.body, raw.as_bytes());
        assert!(
            !seen
                .lock()
                .unwrap()
                .to_ascii_lowercase()
                .contains("accept-encoding"),
            "{:?}",
            seen.lock().unwrap()
        );

        // A compressed body over the cap is refused on its wire size, with or
        // without a declared length.
        for headers in ["Content-Length: 4096\r\n", ""] {
            let (server, _) = serve_capturing(format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n{headers}Connection: close\r\n\r\n{}",
                "z".repeat(4096)
            ))
            .await;
            let mut policy = EgressPolicy::default();
            policy.max_response_bytes = 1000;
            let fetcher =
                EgressFetcher::with_resolver(policy, resolver()).with_connect_override(server);
            let error = fetch(&fetcher, "http://public.test/").await.unwrap_err();
            assert!(
                matches!(&error, EgressError::LimitExceeded(m) if m.contains("1000 byte limit")),
                "{error:?}"
            );
        }
    }

    // ---- `open`: the streaming entry (hub #7522, slice S2) -----------------

    /// A stand-in bearer. Not a credential: it only proves where the header
    /// value does and does not travel.
    const BEARER_CANARY: &str = "canary-bearer-not-a-credential";
    const SESSION_CANARY: &str = "canary-session-id";

    /// Read one whole request: the head and the body its length declares.
    async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            let Some(head_end) = data.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&data[..head_end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if data.len() >= head_end + 4 + length {
                break;
            }
        }
        String::from_utf8_lossy(&data).into_owned()
    }

    /// Record every whole request and answer each with `respond(request)`.
    async fn serve_recording<F>(respond: F) -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let respond = Arc::new(respond);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let record = Arc::clone(&record);
                let respond = Arc::clone(&respond);
                tokio::spawn(async move {
                    let request = read_request(&mut stream).await;
                    let response = respond(&request);
                    record.lock().unwrap().push(request);
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (addr, seen)
    }

    fn answer(status_line: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status_line}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn open_request(method: EgressMethod, url: &str) -> EgressRequest {
        EgressRequest {
            method,
            url: url.to_owned(),
            headers: Vec::new(),
            body: None,
            max_response_bytes: 1024 * 1024,
            header_timeout: Duration::from_secs(5),
            total_timeout: Some(Duration::from_secs(5)),
        }
    }

    fn bearer() -> EgressHeader {
        EgressHeader::Bearer(SecretString::new(BEARER_CANARY.to_owned()))
    }

    async fn open(
        fetcher: &EgressFetcher,
        request: EgressRequest,
    ) -> Result<EgressStream, EgressOpenError> {
        fetcher.open(request, &CancellationToken::new()).await
    }

    fn assert_open_refused(
        result: Result<EgressStream, EgressOpenError>,
        code: &str,
        needle: &str,
    ) -> String {
        let error = result.expect_err("the request must be refused");
        assert_eq!(error.code(), code, "{error}");
        assert!(error.message().contains(needle), "{error} lacks {needle:?}");
        error.to_string()
    }

    #[tokio::test]
    async fn open_posts_the_body_and_the_closed_header_set_and_streams_the_answer() {
        let (server, seen) = serve_recording(|_| {
            answer(
                "200 OK",
                "Content-Type: application/json\r\nMcp-Session-Id: issued-by-server\r\n",
                "{\"ok\":true}",
            )
        })
        .await;
        let fetcher = fetcher(resolver()).with_connect_override(server);
        let mut request = open_request(EgressMethod::Post, "http://public.test/mcp");
        request.headers = vec![
            EgressHeader::Accept("application/json, text/event-stream"),
            EgressHeader::ContentType("application/json"),
            bearer(),
            EgressHeader::McpSessionId(SESSION_CANARY.to_owned()),
            EgressHeader::McpProtocolVersion("2026-07-28".to_owned()),
            EgressHeader::LastEventId("7".to_owned()),
        ];
        request.body = Some(b"{\"jsonrpc\":\"2.0\"}".to_vec());
        let mut stream = open(&fetcher, request).await.unwrap();
        assert_eq!(stream.status(), 200);
        assert_eq!(
            stream.header(EgressResponseHeader::ContentType),
            Some("application/json")
        );
        assert_eq!(
            stream.header(EgressResponseHeader::McpSessionId),
            Some("issued-by-server")
        );
        assert_eq!(stream.header(EgressResponseHeader::WwwAuthenticate), None);
        let first = stream.body_mut().chunk().await.unwrap().unwrap();
        let mut body = first;
        body.extend(stream.into_body().collect().await.unwrap());
        assert_eq!(body, b"{\"ok\":true}");

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert!(request.starts_with("POST /mcp HTTP/1.1\r\n"), "{request}");
        let lower = request.to_ascii_lowercase();
        for expected in [
            "accept: application/json, text/event-stream\r\n",
            "content-type: application/json\r\n",
            "authorization: bearer canary-bearer-not-a-credential\r\n",
            "mcp-session-id: canary-session-id\r\n",
            "mcp-protocol-version: 2026-07-28\r\n",
            "last-event-id: 7\r\n",
        ] {
            assert!(
                lower.contains(expected),
                "missing {expected:?} in {request}"
            );
        }
        assert!(
            request.ends_with("\r\n\r\n{\"jsonrpc\":\"2.0\"}"),
            "{request}"
        );
        // Nothing is sent that the caller did not name: no cookie, no proxy
        // header, no compression offer.
        for absent in ["cookie:", "proxy-", "accept-encoding:"] {
            assert_eq!(lower.matches(absent).count(), 0, "{absent} in {request}");
        }
    }

    #[tokio::test]
    async fn open_sends_get_and_delete_with_their_own_methods() {
        let (server, seen) = serve_recording(|_| answer("200 OK", "", "")).await;
        let fetcher = fetcher(resolver()).with_connect_override(server);
        for method in [EgressMethod::Get, EgressMethod::Delete] {
            let stream = open(&fetcher, open_request(method, "http://public.test/mcp"))
                .await
                .unwrap();
            assert_eq!(stream.status(), 200);
        }
        let lines: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.lines().next().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(lines, ["GET /mcp HTTP/1.1", "DELETE /mcp HTTP/1.1"]);
    }

    /// The wire proof of "no redirect is ever followed with a bearer": the
    /// first server answers every redirect status, pointing at a second
    /// listener (another host) or at itself; the request fails typed, the
    /// first server saw one request per attempt and the second none at all.
    #[tokio::test]
    async fn open_never_follows_a_redirect_so_the_bearer_reaches_no_other_listener() {
        let (other, other_seen) = serve_recording(|_| answer("200 OK", "", "stolen")).await;
        let targets = [
            format!("http://{other}/steal"),
            format!("//{other}/steal"),
            "http://other.test/steal".to_owned(),
            "/same-origin".to_owned(),
        ];
        let mut attempts = 0;
        for status in [
            "301 Moved",
            "302 Found",
            "303 See Other",
            "307 Temporary",
            "308 Permanent",
        ] {
            for target in &targets {
                let location = target.clone();
                let (server, seen) = serve_recording(move |_| {
                    answer(status, &format!("Location: {location}\r\n"), "")
                })
                .await;
                let fetcher = fetcher(resolver()).with_connect_override(server);
                for method in [EgressMethod::Post, EgressMethod::Get, EgressMethod::Delete] {
                    let mut request = open_request(method, "http://public.test/mcp");
                    request.headers = vec![bearer()];
                    let shown = assert_open_refused(
                        open(&fetcher, request).await,
                        EGRESS_REDIRECT_REFUSED,
                        "a redirect is never followed",
                    );
                    assert!(shown.contains("Configure the final URL"), "{shown}");
                    // The refusal names the origin and the status, never the
                    // remote-chosen target or the header value.
                    assert!(shown.contains("http://public.test answered"), "{shown}");
                    assert_eq!(shown.matches("steal").count(), 0, "{shown}");
                    assert_eq!(shown.matches(BEARER_CANARY).count(), 0, "{shown}");
                    attempts += 1;
                }
                assert_eq!(seen.lock().unwrap().len(), 3, "{status} {target}");
            }
        }
        assert_eq!(attempts, 60);
        assert_eq!(*other_seen.lock().unwrap(), Vec::<String>::new());
        // A 3xx with no Location is refused the same way.
        let (server, _) = serve_recording(|_| answer("304 Not Modified", "", "")).await;
        assert_open_refused(
            open(
                &fetcher(resolver()).with_connect_override(server),
                open_request(EgressMethod::Get, "http://public.test/mcp"),
            )
            .await,
            EGRESS_REDIRECT_REFUSED,
            "redirect status 304",
        );
    }

    #[tokio::test]
    async fn open_refuses_private_loopback_and_metadata_destinations_without_connecting() {
        // A literal address is refused with no lookup.
        let resolver = resolver();
        let fetcher = fetcher(Arc::clone(&resolver));
        for (url, class) in [
            ("https://127.0.0.1/mcp", "loopback"),
            ("https://127.0.0.1:8443/mcp", "loopback"),
            ("https://[::1]/mcp", "loopback"),
            ("https://[::ffff:127.0.0.1]/mcp", "loopback"),
            ("https://2130706433/mcp", "loopback"),
            ("https://localhost/mcp", "loopback"),
            ("https://app.localhost/mcp", "loopback"),
            (
                "https://169.254.169.254/latest/meta-data/",
                "cloud metadata",
            ),
            ("https://[fd00:ec2::254]/mcp", "cloud metadata"),
            ("https://169.254.10.10/mcp", "link-local"),
            ("https://10.0.0.1/mcp", "private range"),
            ("https://172.16.5.5/mcp", "private range"),
            ("https://192.168.1.1/mcp", "private range"),
            ("https://100.64.0.1/mcp", "private range"),
            ("https://[fc00::1]/mcp", "private range"),
            ("https://0.0.0.0/mcp", "unspecified"),
        ] {
            let mut request = open_request(EgressMethod::Post, url);
            request.headers = vec![bearer()];
            assert_open_refused(open(&fetcher, request).await, EGRESS_DENIED, class);
        }
        assert_eq!(*resolver.lookups.lock().unwrap(), Vec::<String>::new());

        // A name is refused when any answer is not public, and the server that
        // stands in for the destination is never contacted.
        let (server, seen) = serve_recording(|_| answer("200 OK", "", "reached")).await;
        let fetcher = EgressFetcher::with_resolver(EgressPolicy::default(), resolver.clone())
            .with_connect_override(server);
        for (url, class) in [
            ("https://rebind.test/mcp", "loopback"),
            ("http://rebind.test/mcp", "loopback"),
            ("https://metadata.test/mcp", "cloud metadata"),
            ("https://v6private.test/mcp", "private range"),
            ("https://mixed.test/mcp", "private range"),
        ] {
            let mut request = open_request(EgressMethod::Post, url);
            request.headers = vec![bearer()];
            assert_open_refused(open(&fetcher, request).await, EGRESS_DENIED, class);
        }
        assert_open_refused(
            open(
                &fetcher,
                open_request(EgressMethod::Post, "https://user:pw@public.test/mcp"),
            )
            .await,
            EGRESS_DENIED,
            "embedded credentials",
        );
        assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());
    }

    /// There is no host allow-list to pass: a destination is reachable only
    /// when the policy admits its scheme and every address it resolves to.
    #[tokio::test]
    async fn open_admits_https_only_and_refuses_a_host_the_policy_cannot_vet() {
        let resolver = resolver();
        let fetcher = fetcher(Arc::clone(&resolver));
        // Outside the test seam (no connection override) plain http is
        // refused before any lookup, and the refusal names the fix.
        for url in [
            "http://public.test/mcp",
            "ftp://public.test/mcp",
            "file:///etc/hosts",
        ] {
            let shown = assert_open_refused(
                open(&fetcher, open_request(EgressMethod::Get, url)).await,
                EGRESS_DENIED,
                "only https",
            );
            assert!(shown.contains("use an https URL"), "{shown}");
        }
        assert_eq!(*resolver.lookups.lock().unwrap(), Vec::<String>::new());
        // A name the resolver does not know is a failure, never a fallback to
        // another address.
        let error = open(
            &fetcher,
            open_request(EgressMethod::Get, "https://unlisted.test/mcp"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), rsi_common::egress_policy::EGRESS_FAILED);
        assert!(error.message().contains("could not resolve"), "{error}");
        assert_eq!(*resolver.lookups.lock().unwrap(), ["unlisted.test"]);
    }

    #[tokio::test]
    async fn open_is_refused_offline_before_any_lookup_and_names_the_setting() {
        let resolver = resolver();
        let offline = EgressFetcher::with_resolver(
            EgressPolicy::for_mode(EgressMode::Offline),
            resolver.clone(),
        );
        let shown = assert_open_refused(
            open(
                &offline,
                open_request(EgressMethod::Post, "https://public.test/mcp"),
            )
            .await,
            EGRESS_OFFLINE,
            "harness_egress_mode=offline",
        );
        assert!(
            shown.contains("harness_egress_mode=deny_private"),
            "{shown}"
        );
        assert_eq!(*resolver.lookups.lock().unwrap(), Vec::<String>::new());

        // The daemon-wide switch refuses whatever the session's mode is.
        let daemon = offline_refusal(EgressMode::DenyPrivate, true).unwrap();
        assert_eq!(daemon.code(), EGRESS_OFFLINE);
        assert!(daemon.message().contains("SEED_OFFLINE"), "{daemon}");
        assert_eq!(
            offline_refusal(EgressMode::Offline, true).unwrap().code(),
            EGRESS_OFFLINE
        );
        assert_eq!(offline_refusal(EgressMode::DenyPrivate, false), None);
    }

    #[tokio::test]
    async fn open_refuses_an_oversize_response_declared_or_streamed() {
        // Declared over the request's cap: refused before a body byte is read.
        let (declared, _) = serve_recording(|_| answer("200 OK", "", &"x".repeat(4096))).await;
        let fetcher_declared = fetcher(resolver()).with_connect_override(declared);
        let mut request = open_request(EgressMethod::Post, "http://public.test/mcp");
        request.max_response_bytes = 1000;
        assert_open_refused(
            open(&fetcher_declared, request).await,
            rsi_common::egress_policy::EGRESS_LIMIT_EXCEEDED,
            "1000 byte limit",
        );

        // No declared length: the cap trips on the bytes actually read.
        let (undeclared, _) = serve_recording(|_| {
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                "y".repeat(4096)
            )
        })
        .await;
        let fetcher_undeclared = fetcher(resolver()).with_connect_override(undeclared);
        let mut request = open_request(EgressMethod::Get, "http://public.test/mcp");
        request.max_response_bytes = 1000;
        let stream = open(&fetcher_undeclared, request).await.unwrap();
        let error = stream.into_body().collect().await.unwrap_err();
        assert!(
            matches!(&error, EgressError::LimitExceeded(m) if m.contains("1000 byte limit")),
            "{error:?}"
        );

        // The policy stays the ceiling when a request asks for more.
        let (big, _) = serve_recording(|_| answer("200 OK", "", &"z".repeat(4096))).await;
        let mut policy = EgressPolicy::default();
        policy.max_response_bytes = 2000;
        let capped = EgressFetcher::with_resolver(policy, resolver()).with_connect_override(big);
        let mut request = open_request(EgressMethod::Get, "http://public.test/mcp");
        request.max_response_bytes = u64::MAX;
        assert_open_refused(
            open(&capped, request).await,
            rsi_common::egress_policy::EGRESS_LIMIT_EXCEEDED,
            "2000 byte limit",
        );
    }

    /// A server that sends one event and then holds the stream open.
    async fn serve_stalling_stream() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let _ = read_request(&mut stream).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: one\n\n",
                        )
                        .await;
                    let _ = stream.flush().await;
                    std::future::pending::<()>().await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn an_open_stream_ends_at_its_total_timeout_or_on_cancellation() {
        let server = serve_stalling_stream().await;
        let fetcher = fetcher(resolver()).with_connect_override(server);

        let mut request = open_request(EgressMethod::Get, "http://public.test/events");
        request.total_timeout = Some(Duration::from_millis(300));
        let mut stream = open(&fetcher, request).await.unwrap();
        assert_eq!(
            stream.header(EgressResponseHeader::ContentType),
            Some("text/event-stream")
        );
        assert_eq!(
            stream.body_mut().chunk().await.unwrap().as_deref(),
            Some(&b"data: one\n\n"[..])
        );
        let error = stream.body_mut().chunk().await.unwrap_err();
        assert!(
            matches!(&error, EgressError::LimitExceeded(m) if m.contains("time limit")),
            "{error:?}"
        );

        // With no total limit the stream stays open until it is cancelled.
        let mut request = open_request(EgressMethod::Get, "http://public.test/events");
        request.total_timeout = None;
        let cancel = CancellationToken::new();
        let mut stream = fetcher.open(request, &cancel).await.unwrap();
        assert!(stream.body_mut().chunk().await.unwrap().is_some());
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        assert_eq!(
            stream.body_mut().chunk().await.unwrap_err(),
            EgressError::Failed("fetch cancelled".into())
        );
    }

    #[tokio::test]
    async fn open_errors_and_debug_output_name_the_origin_only() {
        // A destination that refuses the connection: bind, note the port, drop.
        let closed = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };
        let fetcher = fetcher(resolver()).with_connect_override(closed);
        let mut request = open_request(
            EgressMethod::Post,
            "http://public.test:8443/tenant-path?access=canary-query",
        );
        request.headers = vec![
            bearer(),
            EgressHeader::McpSessionId(SESSION_CANARY.to_owned()),
        ];
        request.body = Some(b"canary-body".to_vec());

        let debug = format!("{request:?}");
        assert!(debug.contains("http://public.test:8443"), "{debug}");
        assert!(debug.contains("authorization"), "{debug}");
        assert!(debug.contains("mcp-session-id"), "{debug}");
        assert!(debug.contains("body_bytes: Some(11)"), "{debug}");

        let error = open(&fetcher, request).await.unwrap_err();
        assert_eq!(error.code(), rsi_common::egress_policy::EGRESS_FAILED);
        let shown = format!("{error} {error:?}");
        assert!(
            shown.contains("request to http://public.test:8443 failed"),
            "{shown}"
        );

        for text in [&debug, &shown] {
            for canary in [
                BEARER_CANARY,
                SESSION_CANARY,
                "tenant-path",
                "canary-query",
                "canary-body",
            ] {
                assert_eq!(text.matches(canary).count(), 0, "{canary} in {text}");
            }
        }

        // An unparsable URL is refused without echoing it.
        let error = open(
            &fetcher,
            open_request(EgressMethod::Get, "not a url canary-query"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "egress_failed: the request URL is not a valid absolute URL"
        );
    }

    #[tokio::test]
    async fn open_refuses_a_header_value_that_is_not_header_text_and_sends_nothing() {
        let (server, seen) = serve_recording(|_| answer("200 OK", "", "")).await;
        let fetcher = fetcher(resolver()).with_connect_override(server);
        for header in [
            EgressHeader::McpSessionId("id\r\nX-Injected: canary-injected".to_owned()),
            EgressHeader::LastEventId("7\ncanary-injected".to_owned()),
            EgressHeader::Bearer(SecretString::new(
                "canary-injected\r\nHost: other".to_owned(),
            )),
        ] {
            let mut request = open_request(EgressMethod::Post, "http://public.test/mcp");
            request.headers = vec![header];
            let shown = assert_open_refused(
                open(&fetcher, request).await,
                rsi_common::egress_policy::EGRESS_FAILED,
                "request header value is not valid text",
            );
            assert_eq!(shown.matches("canary-injected").count(), 0, "{shown}");
        }
        assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());
    }

    /// A header of the closed set named twice is refused before anything is
    /// resolved or sent, not sent twice (hub review #7624 N4). The refusal
    /// names the header and never a value.
    #[tokio::test]
    async fn open_refuses_a_header_named_twice_and_sends_nothing() {
        let resolver = resolver();
        let (server, seen) = serve_recording(|_| answer("200 OK", "", "")).await;
        let fetcher = EgressFetcher::with_resolver(EgressPolicy::default(), resolver.clone())
            .with_connect_override(server);
        let other_bearer = || EgressHeader::Bearer(SecretString::new("second-canary".to_owned()));
        for (name, headers) in [
            ("authorization", vec![bearer(), other_bearer()]),
            (
                "accept",
                vec![
                    EgressHeader::Accept("application/json"),
                    bearer(),
                    EgressHeader::Accept("text/event-stream"),
                ],
            ),
            (
                "mcp-session-id",
                vec![
                    EgressHeader::McpSessionId("one".to_owned()),
                    EgressHeader::McpSessionId("two".to_owned()),
                ],
            ),
        ] {
            let mut request = open_request(EgressMethod::Post, "http://public.test/mcp");
            request.headers = headers;
            let shown = assert_open_refused(
                open(&fetcher, request).await,
                rsi_common::egress_policy::EGRESS_FAILED,
                &format!("the {name} request header is given more than once"),
            );
            for canary in [BEARER_CANARY, "second-canary"] {
                assert!(!shown.contains(canary), "{shown}");
            }
        }
        assert_eq!(*resolver.lookups.lock().unwrap(), Vec::<String>::new());
        assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());

        // Each header once, in any order, is sent.
        let mut request = open_request(EgressMethod::Post, "http://public.test/mcp");
        request.headers = vec![
            EgressHeader::Accept("application/json"),
            EgressHeader::ContentType("application/json"),
            bearer(),
        ];
        open(&fetcher, request).await.expect("distinct headers");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}
