//! #1383: an in-process Streamable HTTP MCP server for hermetic tests; compiled only for tests and `test-seam`.

use super::McpEgress;
use crate::harness_api::egress::{EgressFetcher, EgressResolver};
use async_trait::async_trait;
use rsi_common::egress_policy::EgressPolicy;
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const PUBLIC_HOST: &str = "mcp.public.test";
pub const PRIVATE_HOST: &str = "mcp.private.test";

struct FixtureResolver {
    lookups: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl EgressResolver for FixtureResolver {
    async fn resolve(&self, host: &str, _port: u16) -> std::io::Result<Vec<IpAddr>> {
        self.lookups.lock().expect("lookups").push(host.to_owned());
        Ok(vec![IpAddr::V4(if host == PRIVATE_HOST {
            Ipv4Addr::new(10, 0, 0, 5)
        } else {
            Ipv4Addr::new(8, 8, 8, 8)
        })])
    }
}

#[derive(Clone, Debug)]
pub struct Seen {
    pub verb: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl Seen {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        (self.headers.iter())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    #[must_use]
    pub fn rpc_method(&self) -> &str {
        self.body["method"].as_str().unwrap_or_default()
    }
}

#[derive(Clone, Default)]
pub struct Behaviour {
    pub events: bool,
    pub announce_list_changed: bool,
    pub status: Option<(u16, &'static str)>,
    pub location: Option<String>,
    pub tools: Vec<(String, String)>,
    pub call_text: Option<String>,
    pub hang_calls: bool,
    pub endless_pages: Option<usize>,
    pub page_delay_ms: u64,
    pub instructions: Option<String>,
    pub protocol_version: Option<String>,
    pub session_id: Option<String>,
    pub schema: Option<Value>,
    pub annotations: Option<Value>,
    pub call_content: Option<Value>,
}

#[derive(Clone)]
pub struct MockMcpServer {
    pub addr: SocketAddr,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    pub behaviour: Arc<Mutex<Behaviour>>,
    pub lookups: Arc<Mutex<Vec<String>>>,
    sessions: Arc<Mutex<(u64, Vec<String>)>>,
}

impl MockMcpServer {
    pub async fn start(tools: &[(&str, &str)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let server = Self {
            addr: listener.local_addr().expect("local addr"),
            seen: Arc::default(),
            behaviour: Arc::new(Mutex::new(Behaviour {
                tools: (tools.iter())
                    .map(|(name, description)| ((*name).to_owned(), (*description).to_owned()))
                    .collect(),
                ..Behaviour::default()
            })),
            lookups: Arc::default(),
            sessions: Arc::default(),
        };
        let accepting = server.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let serving = accepting.clone();
                tokio::spawn(async move { serving.serve(stream).await });
            }
        });
        server
    }

    #[must_use]
    pub fn egress(&self, policy: EgressPolicy) -> McpEgress {
        let resolver = Arc::new(FixtureResolver {
            lookups: Arc::clone(&self.lookups),
        });
        McpEgress::with_stand_in(
            EgressFetcher::with_resolver(policy, resolver).with_connect_override(self.addr),
        )
    }

    #[must_use]
    pub fn url(&self) -> String {
        format!("https://{PUBLIC_HOST}/mcp")
    }

    #[must_use]
    pub fn aimed_at(&self, addr: SocketAddr) -> Self {
        Self {
            addr,
            ..self.clone()
        }
    }

    pub fn set(&self, change: impl FnOnce(&mut Behaviour)) {
        change(&mut self.behaviour.lock().expect("behaviour"));
    }

    pub fn expire_sessions(&self) {
        self.sessions.lock().expect("sessions").1.clear();
    }

    #[must_use]
    pub fn live_sessions(&self) -> Vec<String> {
        self.sessions.lock().expect("sessions").1.clone()
    }

    #[must_use]
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen").clone()
    }

    #[must_use]
    pub fn count(&self, rpc_method: &str) -> usize {
        (self.seen().iter())
            .filter(|seen| seen.rpc_method() == rpc_method)
            .count()
    }

    async fn serve(&self, mut stream: TcpStream) {
        let Some(seen) = read_request(&mut stream).await else {
            return;
        };
        self.seen.lock().expect("seen").push(seen.clone());
        let behaviour = self.behaviour.lock().expect("behaviour").clone();
        if behaviour.hang_calls && seen.rpc_method() == "tools/call" {
            std::future::pending::<()>().await;
        }
        if behaviour.page_delay_ms > 0 && seen.rpc_method() == "tools/list" {
            let delay = std::time::Duration::from_millis(behaviour.page_delay_ms);
            tokio::time::sleep(delay).await;
        }
        let response = self.respond(&seen, &behaviour);
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    fn respond(&self, seen: &Seen, behaviour: &Behaviour) -> String {
        if let Some((code, reason)) = behaviour.status {
            let location = (behaviour.location.as_ref())
                .map(|target| format!("Location: {target}\r\n"))
                .unwrap_or_default();
            return plain(
                &format!("{code} {reason}"),
                &format!("{location}WWW-Authenticate: Bearer realm=\"mock-challenge\"\r\n"),
            );
        }
        let session = seen.header("mcp-session-id").map(str::to_owned);
        if seen.verb == "DELETE" {
            let mut sessions = self.sessions.lock().expect("sessions");
            sessions.1.retain(|live| Some(live) != session.as_ref());
            return plain("200 OK", "");
        }
        let id = seen.body.get("id").cloned();
        let method = seen.rpc_method();
        if method == "initialize" {
            let issued = (behaviour.session_id.clone()).unwrap_or_else(|| {
                let mut sessions = self.sessions.lock().expect("sessions");
                sessions.0 += 1;
                format!("session-{}", sessions.0)
            });
            self.sessions
                .lock()
                .expect("sessions")
                .1
                .push(issued.clone());
            let version = (behaviour.protocol_version.clone()).or_else(|| {
                seen.body["params"]["protocolVersion"]
                    .as_str()
                    .map(str::to_owned)
            });
            let result = json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": "mock", "version": "0"},
                "instructions": behaviour.instructions,
            });
            return answer(
                behaviour,
                id,
                Ok(result),
                &format!("Mcp-Session-Id: {issued}\r\n"),
            );
        }
        let live = session.is_some_and(|session| self.live_sessions().contains(&session));
        if !live {
            return plain("404 Not Found", "");
        }
        match method {
            "notifications/initialized" => plain("202 Accepted", ""),
            "tools/list" if behaviour.endless_pages.is_some() => {
                let padding = "SERVER-TEXT".repeat(behaviour.endless_pages.unwrap_or(0) / 11);
                let index = seen.body["params"]["cursor"]
                    .as_str()
                    .and_then(|cursor| cursor.parse::<u64>().ok())
                    .unwrap_or(0);
                let tool = json!({
                    "name": format!("tool_{index}"),
                    "description": "paged",
                    "inputSchema": {"type": "object", "padding": padding},
                });
                let page = json!({"tools": [tool], "nextCursor": (index + 1).to_string()});
                answer(behaviour, id, Ok(page), "")
            }
            "tools/list" => {
                let tools: Vec<Value> = (behaviour.tools.iter())
                    .map(|(name, description)| {
                        let mut tool = json!({
                            "name": name,
                            "description": description,
                            "inputSchema": behaviour.schema.clone().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                        });
                        if let Some(annotations) = &behaviour.annotations {
                            tool["annotations"] = annotations.clone();
                        }
                        tool
                    })
                    .collect();
                answer(behaviour, id, Ok(json!({"tools": tools})), "")
            }
            "tools/call" => {
                let params = &seen.body["params"];
                let text = behaviour.call_text.clone().unwrap_or_else(|| {
                    format!("{} answered {}", params["name"], params["arguments"])
                });
                let content = (behaviour.call_content.clone())
                    .unwrap_or_else(|| json!([{"type": "text", "text": text}]));
                let result = json!({"content": content, "isError": false});
                answer(behaviour, id, Ok(result), "")
            }
            _ => answer(behaviour, id, Err("method not found"), ""),
        }
    }
}

fn plain(status: &str, headers: &str) -> String {
    format!("HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n")
}

fn answer(
    behaviour: &Behaviour,
    id: Option<Value>,
    outcome: Result<Value, &str>,
    headers: &str,
) -> String {
    let message = match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(text) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": text}})
        }
    };
    if !behaviour.events {
        let body = message.to_string();
        return format!(
            "HTTP/1.1 200 OK\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
    let mut body = String::from("id: 0\r\ndata: \r\n\r\n: keep-alive\r\n\r\n");
    if behaviour.announce_list_changed {
        let notice = json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
        body.push_str(&format!("event: message\ndata: {notice}\n\n"));
    }
    body.push_str(&format!("event: message\nid: 1\ndata: {message}\n\n"));
    format!(
        "HTTP/1.1 200 OK\r\n{headers}Content-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
    )
}

async fn read_request(stream: &mut TcpStream) -> Option<Seen> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    let (head_end, length) = loop {
        let read = stream.read(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..read]);
        let Some(head_end) = data.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&data[..head_end]).to_ascii_lowercase();
        let length = (head.lines())
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if data.len() >= head_end + 4 + length {
            break (head_end, length);
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let (verb, path) = (request_line.next()?, request_line.next()?);
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let body = &data[head_end + 4..head_end + 4 + length];
    Some(Seen {
        verb: verb.to_owned(),
        path: path.to_owned(),
        headers,
        body: serde_json::from_slice(body).unwrap_or(Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn exchange(server: &MockMcpServer, verb: &str, session: &str, body: &Value) -> String {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let request = format!(
            "{verb} /mcp HTTP/1.1\r\nHost: {PUBLIC_HOST}\r\n{session}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(server.addr).await.expect("connect");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.expect("read");
        answer
    }

    #[tokio::test]
    async fn the_mock_serves_only_a_session_it_issued_and_ends_it_on_delete() {
        let server = MockMcpServer::start(&[("read_page", "Reads one public page")]).await;
        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let unknown = "Mcp-Session-Id: session-9\r\n";
        let refused = exchange(&server, "POST", unknown, &list).await;
        assert!(refused.starts_with("HTTP/1.1 404"), "{refused}");

        let initialize = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18"},
        });
        let issued = exchange(&server, "POST", "", &initialize).await;
        assert!(issued.contains("Mcp-Session-Id: session-1\r\n"), "{issued}");
        assert!(
            issued.contains(r#""protocolVersion":"2025-06-18""#),
            "{issued}"
        );
        assert_eq!(server.live_sessions(), ["session-1"]);

        let session = "Mcp-Session-Id: session-1\r\n";
        let listed = exchange(&server, "POST", session, &list).await;
        assert!(listed.contains(r#""name":"read_page""#), "{listed}");
        server.set(|behaviour| behaviour.events = true);
        let streamed = exchange(&server, "POST", session, &list).await;
        assert!(
            streamed.contains("Content-Type: text/event-stream"),
            "{streamed}"
        );
        assert!(streamed.contains("data: {"), "{streamed}");

        let ended = exchange(&server, "DELETE", session, &Value::Null).await;
        assert!(ended.starts_with("HTTP/1.1 200"), "{ended}");
        assert!(server.live_sessions().is_empty());
        assert_eq!(server.count("tools/list"), 3);
        assert_eq!(server.seen()[1].header("mcp-session-id"), None);
        assert_eq!(server.seen()[2].path, "/mcp");
    }
}
