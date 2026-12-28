//! Ephemeral stdio MCP gateway for the closed, token-bound agent RPC catalog.
//!
//! This binary is launched only as a child of a Codex or Claude CLI session
//! (the daemon passes it as a session-ephemeral MCP server). It has no
//! configuration file and never accepts an authority token from tool input.

use rsi_common::agent_authority_catalog::{
    ManagerToolPreloadV1, manager_tool_preload_for_reply, manager_tool_preload_probe_request,
};
use rsi_common::agent_control_compact::{abridge_schema, compact_description};
use rsi_common::agent_control_schema::{
    AgentControlVerbV1, MANAGER_PRELOADED_NATIVE_TOOLS, MCP_ALWAYS_LOAD_META_KEY,
    NativeAgentControlToolV1, agent_control_catalog_v1,
};
use rsi_common::rpc::RpcResponse;
use serde_json::{Value, json};
use std::io::{BufRead as _, Read as _, Write as _};
use std::time::{Duration, Instant};

/// #3565: how long `tools/list` waits for the daemon to name the caller's
/// roles. A slow or failed answer leaves every tool deferred, as before.
const ROLE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// #7557: after a probe that errored or timed out, how long before the gateway
/// asks again. A caller whose daemon stays unreachable is not re-probed (and
/// blocked up to `ROLE_PROBE_TIMEOUT`) on every call.
const ROLE_PROBE_BACKOFF: Duration = Duration::from_secs(30);

// #9635: CLI flag selecting the closed Seed verb catalog (`SEED_VERBS`) with zero role-probing or `rsi_hook_ask`.
const SEED_MODE_ARG: &str = "--seed";

/// What one `tools/list` answer advertises.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Listing {
    /// Mark the manager seat's hot tools `_meta["anthropic/alwaysLoad"] = true`
    /// (#3565), so Claude Code puts them in the prompt instead of deferring them
    /// behind `ToolSearch`. Every other tool carries no marker and stays deferred.
    preload_manager_tools: bool,
    /// #7548: advertise those preloaded tools abridged. Set only for a Claude
    /// Code client; Codex keeps the catalog's full definitions.
    abridge_preloaded: bool,
    /// #8739: also list the tool Claude Code hands an unanswerable permission prompt.
    permission_tool: bool,
    // #9635: Serve strictly `SEED_VERBS` MCP tools with no manager probing or `rsi_hook_ask`.
    seed_mode: bool,
    // #9764: In `--seed --on-demand` mode, list only the 2 compact discovery/call tools.
    on_demand: bool,
}

/// The MCP `clientInfo.name` of Claude Code (`[observed]` in the claude 2.1.x
/// binary: `{name:"claude-code",title:"Claude Code",...}`).
const CLAUDE_CODE_CLIENT_NAME: &str = "claude-code";

/// Whether an `initialize` request comes from Claude Code.
fn initialize_is_claude_code(request: &Value) -> bool {
    request["params"]["clientInfo"]["name"].as_str() == Some(CLAUDE_CODE_CLIENT_NAME)
}

// #9635: Build MCP `tools/list` strictly from `SEED_VERBS` entries with `tool_name.is_some()`.
fn seed_tool_entries() -> Vec<Value> {
    rsi_common::seed_verbs::mcp_tools()
        .filter_map(|verb| {
            let name = verb.tool_name?;
            Some(json!({
                "name": name,
                "description": verb.description,
                "inputSchema": verb.parameters(),
            }))
        })
        .collect()
}

// #9764: Compact 2-tool catalog advertised when `--seed --on-demand` is active (~470 bytes vs 24,335 bytes).
fn seed_on_demand_tool_entries() -> Vec<Value> {
    vec![
        json!({
            "name": "rsi_control_authority_catalog",
            "description": "List Seed control verbs ({}) or load one verb's schema and example ({\"verb\":\"<name>\"}).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "fields": { "type": "string", "enum": ["summary", "full"] },
                    "verb": { "type": "string" }
                }
            }
        }),
        json!({
            "name": rsi_common::session_profile::ON_DEMAND_CALL_TOOL,
            "description": "Call a Seed control verb loaded from rsi_control_authority_catalog.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["verb"],
                "properties": {
                    "verb": { "type": "string" },
                    "params": { "type": "object" }
                }
            }
        }),
    ]
}

fn tool_entries(listing: Listing) -> Vec<Value> {
    if listing.seed_mode {
        return if listing.on_demand {
            seed_on_demand_tool_entries()
        } else {
            seed_tool_entries()
        };
    }
    // #9279: only a manager seat is offered the main-promotion tool; a worker never sees it listed.
    agent_control_catalog_v1()
        .iter()
        .filter(|descriptor| {
            listing.preload_manager_tools || descriptor.verb != AgentControlVerbV1::PromoteMain
        })
        .filter_map(|descriptor| {
            descriptor.native_tool.map(|native| {
                let name = native.name();
                let preloaded =
                    listing.preload_manager_tools && MANAGER_PRELOADED_NATIVE_TOOLS.contains(&name);
                let abridged = preloaded && listing.abridge_preloaded;
                let mut entry = json!({
                    "name": name,
                    "description": abridged
                        .then(|| compact_description(name))
                        .flatten()
                        .unwrap_or_else(|| descriptor.description.to_string()),
                    "inputSchema": if abridged {
                        abridge_schema(&descriptor.parameters())
                    } else {
                        descriptor.parameters()
                    },
                });
                if preloaded {
                    entry["_meta"] = json!({ MCP_ALWAYS_LOAD_META_KEY: true });
                }
                entry
            })
        })
        .chain(
            listing
                .permission_tool
                .then(rsi_common::hook_ask::permission_tool_entry),
        )
        .collect()
}

/// #9280: the RSI tool schemas one client and role carries on its first API call.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct ListingFootprint {
    variant: &'static str,
    advertised_tools: usize,
    advertised_bytes: usize,
    always_loaded_tools: usize,
    always_loaded_bytes: usize,
    deferred_tools: usize,
    deferred_name_bytes: usize,
    first_call_bytes: usize,
}

/// #9280: Claude Code shows only the name of an unmarked tool; Codex loads every definition.
fn listing_footprint(
    variant: &'static str,
    listing: Listing,
    defers_unmarked: bool,
) -> ListingFootprint {
    let entries = tool_entries(listing);
    let size = |entry: &Value| serde_json::to_string(entry).map_or(0, |text| text.len());
    let advertised_bytes = entries.iter().map(size).sum();
    let (loaded, deferred): (Vec<&Value>, Vec<&Value>) = entries
        .iter()
        .partition(|entry| !defers_unmarked || entry["_meta"][MCP_ALWAYS_LOAD_META_KEY] == true);
    let always_loaded_bytes: usize = loaded.iter().map(|entry| size(entry)).sum();
    let deferred_name_bytes: usize = deferred
        .iter()
        .map(|entry| entry["name"].as_str().map_or(0, str::len) + 1)
        .sum();
    ListingFootprint {
        variant,
        advertised_tools: entries.len(),
        advertised_bytes,
        always_loaded_tools: loaded.len(),
        always_loaded_bytes,
        deferred_tools: deferred.len(),
        deferred_name_bytes,
        first_call_bytes: always_loaded_bytes + deferred_name_bytes,
    }
}

/// #9280: one footprint per provider and role the gateway serves.
fn listing_footprints() -> Vec<ListingFootprint> {
    let worker = Listing::default();
    let manager = |abridge_preloaded| Listing {
        preload_manager_tools: true,
        abridge_preloaded,
        ..Listing::default()
    };
    vec![
        listing_footprint("claude_worker", worker, true),
        listing_footprint("claude_manager", manager(true), true),
        listing_footprint("codex_worker", worker, false),
        listing_footprint("codex_manager", manager(false), false),
    ]
}

/// What one role probe learned (#7557).
#[derive(Clone, Debug, PartialEq, Eq)]
enum RoleProbe {
    /// The daemon named the caller a manager seat.
    Manager,
    /// #7567: the caller continues a manager seat whose rotation or
    /// `succeed_manager` has not published yet. A context-cap successor's
    /// provider starts before that commit, and Claude Code reads the tool list
    /// once at start, so this is answered as the seat the caller is becoming.
    SeatPending,
    /// The daemon answered with roles that carry no manager: definite.
    NotManager,
    /// No usable answer (transport error, timeout, daemon refusal, malformed
    /// reply). The caller's roles are unknown, so the answer is never cached.
    Unavailable(String),
}

/// Ask the daemon for the caller's roles. A failure is `Unavailable`, never a
/// guess that the caller is not a manager.
fn probe_caller_roles<F>(dispatch: F) -> RoleProbe
where
    F: FnOnce(&str, Value) -> std::io::Result<RpcResponse>,
{
    let rpc = match dispatch(
        "AgentGetAuthorityCatalog",
        manager_tool_preload_probe_request(),
    ) {
        Ok(rpc) => rpc,
        Err(error) => return RoleProbe::Unavailable(error.to_string()),
    };
    if let Some(error) = rpc.error {
        return RoleProbe::Unavailable(format!("daemon refused: {}", error.message));
    }
    match rpc.result.as_ref().and_then(manager_tool_preload_for_reply) {
        Some(ManagerToolPreloadV1::Seat) => RoleProbe::Manager,
        Some(ManagerToolPreloadV1::SeatPublicationPending) => RoleProbe::SeatPending,
        Some(ManagerToolPreloadV1::NotASeat) => RoleProbe::NotManager,
        None => RoleProbe::Unavailable("reply carried no roles".to_string()),
    }
}

/// The gateway's memory of the caller's roles (#7557). Only a definite answer
/// is kept for the life of the gateway; a failed probe is retried after a
/// short backoff.
#[derive(Debug, Default)]
struct RoleCache {
    /// `Some(preload)` once the daemon answered definitively: a manager seat,
    /// a successor whose seat publication is pending (#7567), or neither.
    settled: Option<bool>,
    /// While set and in the future, a failed probe is not repeated.
    retry_at: Option<Instant>,
    /// A `tools/list` was answered with every tool deferred because the probe
    /// failed: if a later probe names a manager, the client must re-list.
    fallback_served: bool,
}

impl RoleCache {
    fn preload(&self) -> bool {
        self.settled == Some(true)
    }

    /// Run `probe` when nothing is settled and the backoff has passed.
    fn refresh<F: FnOnce() -> RoleProbe>(&mut self, now: Instant, probe: F) {
        if self.settled.is_some() || self.retry_at.is_some_and(|retry_at| now < retry_at) {
            return;
        }
        match probe() {
            RoleProbe::Manager => self.settled = Some(true),
            RoleProbe::SeatPending => {
                // #7567: settled as the seat, with no wait. The rotation
                // either publishes the seat or stops this successor, and a
                // wait here can only be as long as the provider holds its
                // first turn for this listing, which a busy daemon outlasts.
                self.settled = Some(true);
                eprintln!(
                    "seed-agent-mcp: manager seat publication pending; manager tools preloaded"
                );
            }
            RoleProbe::NotManager => self.settled = Some(false),
            RoleProbe::Unavailable(reason) => {
                self.retry_at = Some(now + ROLE_PROBE_BACKOFF);
                eprintln!(
                    "seed-agent-mcp: role probe failed ({reason}); manager tools stay deferred, retrying in {}s",
                    ROLE_PROBE_BACKOFF.as_secs()
                );
            }
        }
    }

    /// A `tools/list` is being answered: probe if due, and say whether the
    /// manager tools are preloaded in this answer.
    fn on_tools_list<F: FnOnce() -> RoleProbe>(&mut self, now: Instant, probe: F) -> bool {
        self.refresh(now, probe);
        if self.settled.is_some() {
            // This answer already carries the definite result.
            self.fallback_served = false;
        } else {
            self.fallback_served = true;
        }
        self.preload()
    }

    /// Any other message was just answered: after a fallback listing, probe
    /// again if due. Returns whether the client must be told to re-list, that
    /// is, a manager seat was newly named after a fallback listing.
    fn after_request<F: FnOnce() -> RoleProbe>(&mut self, now: Instant, probe: F) -> bool {
        if !self.fallback_served {
            return false;
        }
        self.refresh(now, probe);
        if self.settled.is_some() {
            self.fallback_served = false;
        }
        self.preload() && !self.fallback_served
    }
}

/// The MCP notification that makes the client call `tools/list` again.
fn tools_list_changed_notification() -> Value {
    json!({"jsonrpc":"2.0", "method":"notifications/tools/list_changed"})
}

fn probe_roles_over_socket() -> RoleProbe {
    probe_caller_roles(|method, params| {
        rsi_common::agent_rpc_client::dispatch_with_timeout(
            &rsi_common::agent_rpc_client::resolve_socket_path(),
            method,
            params,
            ROLE_PROBE_TIMEOUT,
        )
    })
}

fn tool_by_name(name: &str) -> Option<NativeAgentControlToolV1> {
    agent_control_catalog_v1()
        .iter()
        .filter_map(|descriptor| descriptor.native_tool)
        .find(|native| native.name() == name)
}

fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "result":result})
}

fn tool_error(code: &str, detail: Value) -> Value {
    json!({
        "content": [{"type":"text", "text": serde_json::to_string(&json!({"code":code, "detail":detail})).expect("static JSON serializes")}],
        "isError": true,
    })
}

/// Test entry point: a worker's gateway (no hot tools preloaded).
#[cfg(test)]
fn handle_request<F>(request: Value, dispatch: F) -> Option<Value>
where
    F: FnOnce(&str, Value) -> std::io::Result<RpcResponse>,
{
    handle_request_for(request, dispatch, Listing::default())
}

fn handle_request_for<F>(request: Value, dispatch: F, listing: Listing) -> Option<Value>
where
    F: FnOnce(&str, Value) -> std::io::Result<RpcResponse>,
{
    let id = request.get("id")?.clone();
    let method = request.get("method")?.as_str()?;
    match method {
        "initialize" => Some(response(
            id,
            json!({
                "protocolVersion":"2024-11-05",
                "capabilities":{"tools":{"listChanged": !listing.seed_mode}},
                "serverInfo":{"name":"seed-agent-mcp","version":env!("CARGO_PKG_VERSION")},
            }),
        )),
        "notifications/initialized" => None,
        "tools/list" => Some(response(id, json!({"tools":tool_entries(listing)}))),
        "tools/call" => {
            let Some(params) = request.get("params").and_then(Value::as_object) else {
                return Some(response(
                    id,
                    tool_error("invalid_input", json!({"field":"params"})),
                ));
            };
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(response(
                    id,
                    tool_error("invalid_input", json!({"field":"name"})),
                ));
            };
            // #9635: In `--seed` mode forward strictly `SEED_VERBS` MCP tools (never `rsi_hook_ask` or legacy catalog).
            if listing.seed_mode {
                let (verb, arguments) = if listing.on_demand
                    && name == rsi_common::session_profile::ON_DEMAND_CALL_TOOL
                {
                    let raw_args = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let Some(arg_obj) = raw_args.as_object() else {
                        return Some(response(
                            id,
                            tool_error("invalid_input", json!({"field":"arguments"})),
                        ));
                    };
                    if arg_obj
                        .keys()
                        .any(|k| !matches!(k.as_str(), "verb" | "params"))
                    {
                        return Some(response(
                            id,
                            tool_error("invalid_input", json!({"field":"arguments"})),
                        ));
                    }
                    let Some(verb_name) = arg_obj
                        .get("verb")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return Some(response(
                            id,
                            tool_error("invalid_input", json!({"field":"verb"})),
                        ));
                    };
                    let Some(verb) = rsi_common::seed_verbs::by_method_or_tool(verb_name)
                        .filter(|v| v.tool_name.is_some())
                    else {
                        return Some(response(
                            id,
                            tool_error("invalid_input", json!({"field":"verb"})),
                        ));
                    };
                    let forwarded = match arg_obj.get("params") {
                        None | Some(Value::Null) => json!({}),
                        Some(v @ Value::Object(_)) => v.clone(),
                        Some(_) => {
                            return Some(response(
                                id,
                                tool_error("invalid_input", json!({"field":"params"})),
                            ));
                        }
                    };
                    (verb, forwarded)
                } else {
                    let Some(verb) = rsi_common::seed_verbs::by_tool_name(name) else {
                        return Some(response(
                            id,
                            tool_error("invalid_input", json!({"field":"name"})),
                        ));
                    };
                    let arguments = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    (verb, arguments)
                };
                if let Err((code, message)) = verb.validate_params(&arguments) {
                    return Some(response(
                        id,
                        tool_error(
                            "invalid_input",
                            json!({"field":"params","code":code,"message":message}),
                        ),
                    ));
                }
                let normalized = match dispatch(verb.method, arguments) {
                    Ok(rpc) if rpc.error.is_none() => {
                        json!({"code":"accepted", "result":rpc.result})
                    }
                    Ok(rpc) => json!({"code":"rpc_error", "error":rpc.error}),
                    Err(error) => {
                        let timed_out =
                            rsi_common::agent_rpc_client::response_timeout(&error).is_some();
                        json!({
                            "code": if timed_out { "rpc_response_timeout" } else { "rpc_error" },
                            "message": error.to_string(),
                        })
                    }
                };
                return Some(response(
                    id,
                    json!({
                        "content":[{"type":"text", "text":serde_json::to_string(&normalized).expect("normalized response serializes")}],
                        "isError": normalized["code"] != "accepted",
                    }),
                ));
            }
            if listing.permission_tool && name == rsi_common::hook_ask::PERMISSION_TOOL {
                let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                let text = rsi_common::hook_ask::permission_tool_reply(&arguments, |ask| {
                    let rpc = dispatch(
                        rsi_common::hook_ask::RESOLVE_METHOD,
                        serde_json::to_value(ask).ok()?,
                    )
                    .ok()?;
                    rpc.error.is_none().then_some(rpc.result).flatten()
                });
                return Some(response(
                    id,
                    json!({"content":[{"type":"text", "text":text}], "isError": false}),
                ));
            }
            let Some(tool) = tool_by_name(name) else {
                return Some(response(
                    id,
                    tool_error("invalid_input", json!({"field":"name"})),
                ));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let verb = tool.verb();
            if let Err(error) = verb.validate_params(&arguments) {
                let mut detail = json!({"field": error.field});
                error.enrich(&mut detail);
                return Some(response(id, tool_error(error.class, detail)));
            }
            let normalized = match dispatch(verb.descriptor().method, arguments) {
                Ok(rpc) if rpc.error.is_none() => json!({"code":"accepted", "result":rpc.result}),
                Ok(rpc) => json!({"code":"rpc_error", "error":rpc.error}),
                // A transport failure keeps `rpc_error` and now says why; a
                // response timeout keeps its own typed code and hint (#2622).
                Err(error) => {
                    let timed_out =
                        rsi_common::agent_rpc_client::response_timeout(&error).is_some();
                    json!({
                        "code": if timed_out { "rpc_response_timeout" } else { "rpc_error" },
                        "message": error.to_string(),
                    })
                }
            };
            Some(response(
                id,
                json!({
                    "content":[{"type":"text", "text":serde_json::to_string(&normalized).expect("normalized response serializes")}],
                    "isError": normalized["code"] != "accepted",
                }),
            ))
        }
        _ => Some(
            json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"method not found"}}),
        ),
    }
}

fn canvas_frame_refusal(line: &str) -> Option<Value> {
    let (id, error) = rsi_common::canvas::tool_frame_error(line, "tools/call")?;
    Some(response(
        id.unwrap_or(Value::Null),
        tool_error(error.code(), json!({})),
    ))
}

// #9635: True when `--seed` was passed on the command line.
fn seed_mode_requested(mut args: impl Iterator<Item = String>) -> bool {
    args.any(|arg| arg == SEED_MODE_ARG)
}

// #9764: True when `--on-demand` was passed alongside `--seed`.
fn on_demand_requested(mut args: impl Iterator<Item = String>) -> bool {
    args.any(|arg| arg == rsi_common::session_profile::ON_DEMAND_MCP_ARG)
}

/// #8739: the launch that names the permission prompt tool asks for it by argument, so listing it never rests on a client's name.
fn permission_tool_requested(mut args: impl Iterator<Item = String>) -> bool {
    args.any(|arg| arg == rsi_common::hook_ask::GATEWAY_ARG)
}

/// #8739: the daemon's proof before a launch names the tool: the names this start would list, with no daemon call.
/// Format: `["rsi_control_status", ..., "rsi_hook_ask"]`
fn listed_tool_names(args: &[String]) -> Option<String> {
    if !args
        .iter()
        .any(|arg| arg == rsi_common::hook_ask::GATEWAY_PRINT_ARG)
    {
        return None;
    }
    let seed_mode = seed_mode_requested(args.iter().cloned());
    let on_demand = seed_mode && on_demand_requested(args.iter().cloned());
    let names: Vec<Value> = tool_entries(Listing {
        permission_tool: !seed_mode && permission_tool_requested(args.iter().cloned()),
        seed_mode,
        on_demand,
        ..Listing::default()
    })
    .into_iter()
    .map(|mut entry| entry["name"].take())
    .collect();
    Some(Value::Array(names).to_string())
}

fn main() {
    // #9517: first, before anything is read or started: shed the old harness's environment.
    rsi_common::identity::enter_process();
    if std::env::args().nth(1).as_deref() == Some("--listing-footprint") {
        println!(
            "{}",
            serde_json::to_string_pretty(&listing_footprints()).expect("footprints serialize")
        );
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(names) = listed_tool_names(&args) {
        println!("{names}");
        return;
    }
    // #9635: Seed mode disables manager role-probing and `rsi_hook_ask`.
    let seed_mode = seed_mode_requested(args.iter().cloned());
    let on_demand = seed_mode && on_demand_requested(args.iter().cloned());
    let permission_tool = !seed_mode && permission_tool_requested(args.into_iter());
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let mut roles = RoleCache::default();
    let mut claude_code_client = false;
    let mut stdin = stdin.lock();
    let mut line = String::new();
    let cap = rsi_common::canvas::MAX_FRAME_BYTES;
    loop {
        line.clear();
        let Ok(size) = (&mut stdin).take((cap + 2) as u64).read_line(&mut line) else {
            break;
        };
        if size == 0 {
            break;
        }
        let terminated = line.ends_with("\n");
        let line = rsi_common::canvas::strip_frame_terminator(&line);
        if line.len() > cap || (size == cap + 2 && !terminated) {
            let refusal = response(Value::Null, tool_error("too_large", json!({})));
            let _ = writeln!(stdout, "{refusal}").and_then(|()| stdout.flush());
            break;
        }
        if let Some(refusal) = canvas_frame_refusal(line) {
            if writeln!(stdout, "{refusal}")
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
            continue;
        }
        let Ok(request) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let method = request.get("method").and_then(Value::as_str);
        if method == Some("initialize") {
            claude_code_client = initialize_is_claude_code(&request);
        }
        let is_tools_list = method == Some("tools/list");
        // The roles are asked on `tools/list`. A definite answer is kept for
        // the life of this gateway (one provider session); a failed probe is
        // retried after a backoff (#7557).
        // #9635: Skip role probing completely in `--seed` mode.
        let preload = !seed_mode
            && is_tools_list
            && roles.on_tools_list(Instant::now(), probe_roles_over_socket);
        let reply = handle_request_for(
            request,
            rsi_common::agent_rpc_client::dispatch_from_env,
            Listing {
                preload_manager_tools: preload,
                abridge_preloaded: preload && claude_code_client,
                permission_tool,
                seed_mode,
                on_demand,
            },
        );
        if let Some(reply) = reply
            && (writeln!(
                stdout,
                "{}",
                serde_json::to_string(&reply).expect("MCP reply serializes")
            )
            .is_err()
                || stdout.flush().is_err())
        {
            break;
        }
        // After a fallback listing, a later message re-probes (the probe runs
        // after the reply, so it never delays that call); a newly named
        // manager seat gets `tools/list_changed` so the client re-lists.
        if !seed_mode
            && !is_tools_list
            && roles.after_request(Instant::now(), probe_roles_over_socket)
            && (writeln!(
                stdout,
                "{}",
                serde_json::to_string(&tools_list_changed_notification())
                    .expect("MCP notification serializes")
            )
            .is_err()
                || stdout.flush().is_err())
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::rpc::RpcResponse;
    use std::cell::Cell;

    #[test]
    fn codegraph_gateway_lists_and_forwards_shared_native_queries() {
        use rsi_common::codegraph::NativeCodegraphToolKind;
        let listing =
            handle_request(json!({"id":1,"method":"tools/list"}), |_, _| unreachable!()).unwrap();
        for kind in NativeCodegraphToolKind::ALL {
            let tool = listing["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == kind.name())
                .unwrap();
            assert_eq!(tool["inputSchema"], kind.schema());
            let args =
                rsi_common::agent_control_schema::AgentControlVerbV1::Codegraph(kind).example();
            let response = handle_request(json!({"id":2,"method":"tools/call","params":{"name":kind.name(),"arguments":args}}), |method, forwarded| {
                assert_eq!(method, kind.agent_method());
                assert_eq!(forwarded, args);
                Ok(RpcResponse::success(Some(json!(2)), json!({"availability":"unavailable","reason":"no_ready_snapshot"})))
            }).unwrap();
            assert_eq!(response["result"]["isError"], false);
        }
    }

    #[test]
    fn tool_list_is_exactly_the_native_catalog_without_rpc_only_verbs() {
        let manager = listed(true);
        let reply =
            handle_request(json!({"id":1,"method":"tools/list"}), |_, _| unreachable!()).unwrap();
        let worker = reply["result"]["tools"].as_array().unwrap().clone();
        assert!(
            !worker
                .iter()
                .any(|tool| tool["name"] == "rsi_control_promote_main"),
            "a worker listing never advertises the main-promotion tool"
        );
        assert!(
            manager
                .iter()
                .any(|tool| tool["name"] == "rsi_control_promote_main")
        );
        let reply = json!({"result":{"tools":manager}});
        let names = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            names.len(),
            agent_control_catalog_v1()
                .iter()
                .filter(|entry| entry.native_tool.is_some())
                .count()
        );
        assert_eq!(names, rsi_common::rpc_verb_registry::native_tool_names());
        assert!(!names.contains(&"AgentArchiveChild"));
        assert!(!names.contains(&"rsi_control_archive_child"));
        for prepared_tool in [
            "rsi_control_manager_prepare_control",
            "rsi_control_manager_commit_prepared_control",
            "rsi_control_manager_get_action",
            "rsi_control_topology_upsert",
            "rsi_control_topology_list",
            "rsi_control_topology_get",
            "rsi_control_topology_execute",
            "rsi_control_topology_get_execution",
            "rsi_control_topology_interrupt",
            "rsi_control_topology_resolve_attempt",
        ] {
            assert!(names.contains(&prepared_tool));
        }
        // #3774: the verbs that were seed-rpc-only are native tools whose input
        // schema is exactly the verb schema.
        let tools = reply["result"]["tools"].as_array().unwrap();
        for descriptor in agent_control_catalog_v1() {
            let Some(native) = descriptor.native_tool else {
                continue;
            };
            let tool = tools
                .iter()
                .find(|tool| tool["name"] == native.name())
                .unwrap_or_else(|| panic!("{} not listed", native.name()));
            assert_eq!(
                tool["inputSchema"],
                descriptor.parameters(),
                "{}",
                native.name()
            );
            assert_eq!(tool_by_name(native.name()), Some(native));
        }
        for rpc_layer_tool in [
            "rsi_control_enqueue_landing_source",
            "rsi_control_send_satellite_message",
            "rsi_control_cancel_wake",
            "rsi_control_submit_job",
            "rsi_control_get_job",
            "rsi_control_list_jobs",
            "rsi_control_cancel_job",
            "rsi_control_request_deploy",
            "rsi_control_publish_source",
            "rsi_control_get_daemon_info",
            "rsi_control_get_provider_status",
            "rsi_control_continue_child",
            "rsi_control_manager_delegate_node",
            "rsi_control_manager_escalate",
            "rsi_control_manager_list_escalations",
            "rsi_control_manager_resolve_escalation",
        ] {
            assert!(names.contains(&rpc_layer_tool), "{rpc_layer_tool}");
        }
    }

    /// #9280: the footprint report states what each provider and role loads.
    #[test]
    fn listing_footprints_split_loaded_from_deferred_per_provider_and_role() {
        let footprints = listing_footprints();
        let by = |name: &str| footprints.iter().find(|f| f.variant == name).unwrap();
        let worker_tools = tool_entries(Listing::default()).len();
        let manager_tools = worker_tools + 1;

        let (claude_worker, claude_manager) = (by("claude_worker"), by("claude_manager"));
        assert_eq!(claude_worker.always_loaded_tools, 0);
        assert_eq!(claude_worker.deferred_tools, worker_tools);
        assert_eq!(claude_worker.always_loaded_bytes, 0);
        assert_eq!(
            claude_manager.always_loaded_tools,
            MANAGER_PRELOADED_NATIVE_TOOLS.len()
        );
        assert_eq!(
            claude_manager.always_loaded_tools + claude_manager.deferred_tools,
            manager_tools
        );
        assert!(claude_manager.first_call_bytes > claude_worker.first_call_bytes);

        for name in ["codex_worker", "codex_manager"] {
            let codex = by(name);
            let expected = if name == "codex_worker" {
                worker_tools
            } else {
                manager_tools
            };
            assert_eq!(codex.always_loaded_tools, expected, "{name}");
            assert_eq!(codex.deferred_tools, 0, "{name}");
            assert_eq!(codex.first_call_bytes, codex.advertised_bytes, "{name}");
        }
        assert!(by("codex_worker").first_call_bytes > claude_worker.first_call_bytes);
        assert!(by("codex_worker").first_call_bytes > claude_manager.first_call_bytes);
    }

    fn listed(preload_manager_tools: bool) -> Vec<Value> {
        listed_as(Listing {
            preload_manager_tools,
            ..Listing::default()
        })
    }

    fn listed_as(listing: Listing) -> Vec<Value> {
        handle_request_for(
            json!({"id":1,"method":"tools/list"}),
            |_, _| unreachable!(),
            listing,
        )
        .unwrap()["result"]["tools"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// #3565: a manager seat gets exactly the hot tools preloaded.
    #[test]
    fn manager_seat_preloads_exactly_the_hot_tools() {
        let tools = listed(true);
        let loaded = tools
            .iter()
            .filter(|tool| tool["_meta"][MCP_ALWAYS_LOAD_META_KEY] == true)
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        let mut expected = MANAGER_PRELOADED_NATIVE_TOOLS.to_vec();
        let mut got = loaded.clone();
        expected.sort_unstable();
        got.sort_unstable();
        assert_eq!(got, expected);
        // The rest of the catalog carries no marker (stays deferred).
        assert!(tools.len() > loaded.len());
        assert!(
            tools
                .iter()
                .filter(|tool| !loaded.contains(&tool["name"].as_str().unwrap()))
                .all(|tool| tool.get("_meta").is_none())
        );
    }

    /// #3565: a worker (or an unknown caller) preloads nothing.
    #[test]
    fn worker_preloads_no_tool() {
        assert!(listed(false).iter().all(|tool| tool.get("_meta").is_none()));
    }

    /// #7548: a Claude Code manager seat sees its preloaded tools abridged,
    /// under 25 KB in all; every other tool keeps its full definition, and a
    /// tool dropped from the preload is still listed (deferred behind
    /// `ToolSearch`).
    #[test]
    fn claude_code_manager_seat_sees_its_preloaded_tools_abridged_7548() {
        let abridged = listed_as(Listing {
            preload_manager_tools: true,
            abridge_preloaded: true,
            ..Listing::default()
        });
        let full = listed(true);
        assert_eq!(abridged.len(), full.len());
        let mut preloaded_bytes = 0;
        for (tool, full_tool) in abridged.iter().zip(&full) {
            let name = tool["name"].as_str().unwrap();
            assert_eq!(full_tool["name"], name);
            assert_eq!(tool.get("_meta"), full_tool.get("_meta"), "{name}");
            if MANAGER_PRELOADED_NATIVE_TOOLS.contains(&name) {
                preloaded_bytes += tool.to_string().len();
                assert_eq!(
                    tool["description"].as_str(),
                    compact_description(name).as_deref(),
                    "{name}"
                );
                assert_eq!(
                    tool["inputSchema"],
                    abridge_schema(&full_tool["inputSchema"]),
                    "{name}"
                );
                assert!(
                    tool.to_string().len() < full_tool.to_string().len(),
                    "{name}"
                );
            } else {
                assert_eq!(tool, full_tool, "{name} keeps its full definition");
            }
        }
        eprintln!("7548 preloaded bytes: {preloaded_bytes}");
        assert!(
            preloaded_bytes < 25_000,
            "{preloaded_bytes} bytes preloaded"
        );
        for dropped in [
            "rsi_control_check_landing_candidate",
            "rsi_control_request_deploy",
            "rsi_control_manager_send",
        ] {
            let tool = abridged
                .iter()
                .find(|tool| tool["name"] == dropped)
                .unwrap();
            assert!(tool.get("_meta").is_none(), "{dropped} is deferred");
            assert!(
                tool_by_name(dropped).is_some(),
                "{dropped} is still callable"
            );
        }
        // A Codex manager seat (no abridging) keeps every full definition.
        for descriptor in agent_control_catalog_v1() {
            let Some(native) = descriptor.native_tool else {
                continue;
            };
            let tool = full
                .iter()
                .find(|tool| tool["name"] == native.name())
                .unwrap();
            assert_eq!(tool["description"], descriptor.description);
            assert_eq!(tool["inputSchema"], descriptor.parameters());
        }
    }

    /// #7548: only Claude Code's `initialize` turns abridging on.
    #[test]
    fn only_claude_code_initialize_is_recognised_7548() {
        let initialize = |name: &str| json!({"id":0,"method":"initialize","params":{"clientInfo":{"name":name,"version":"1"}}});
        assert!(initialize_is_claude_code(&initialize("claude-code")));
        assert!(!initialize_is_claude_code(&initialize("codex-mcp-client")));
        assert!(!initialize_is_claude_code(
            &json!({"id":0,"method":"initialize","params":{}})
        ));
    }

    /// #7567: the daemon's answer to a context-cap successor of a manager seat
    /// before the rotation publishes (#6173: worker roles, `pending`, the typed
    /// reason) is not the definite answer "worker".
    #[test]
    fn a_seat_successor_probed_before_its_publication_preloads_the_manager_tools_7567() {
        use rsi_common::agent_authority_catalog::MANAGER_SEAT_PUBLICATION_PENDING;
        let pending_seat = || {
            Ok(RpcResponse::success(
                Some(json!(1)),
                json!({
                    "roles": ["worker"],
                    "pending": true,
                    "pending_reason": format!(
                        "{MANAGER_SEAT_PUBLICATION_PENDING}: this session continues manager seat x"
                    ),
                }),
            ))
        };
        assert_eq!(
            probe_caller_roles(|_, _| pending_seat()),
            RoleProbe::SeatPending
        );
        // Any other pending publication is still the definite worker answer.
        assert_eq!(
            probe_caller_roles(|_, _| Ok(RpcResponse::success(
                Some(json!(1)),
                json!({"roles": ["worker"], "pending": true}),
            ))),
            RoleProbe::NotManager
        );

        // The first `tools/list` already preloads: the answer is kept, nothing
        // is re-probed, and no `list_changed` is owed.
        let t0 = Instant::now();
        let mut cache = RoleCache::default();
        assert!(cache.on_tools_list(t0, || probe_caller_roles(|_, _| pending_seat())));
        assert_eq!(cache.settled, Some(true));
        assert!(!cache.fallback_served);
        assert!(!cache.after_request(t0, || panic!("re-probed a pending seat")));
        assert!(cache.on_tools_list(t0 + ROLE_PROBE_BACKOFF, || panic!(
            "re-probed a pending seat"
        )));

        // That listing marks exactly the manager seat's hot tools.
        let reply = handle_request_for(
            json!({"id":1,"method":"tools/list"}),
            |_, _| unreachable!(),
            Listing {
                preload_manager_tools: cache.preload(),
                ..Listing::default()
            },
        )
        .unwrap();
        let preloaded = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["_meta"][MCP_ALWAYS_LOAD_META_KEY] == true)
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(preloaded.len(), MANAGER_PRELOADED_NATIVE_TOOLS.len());
        assert!(
            preloaded
                .iter()
                .all(|name| MANAGER_PRELOADED_NATIVE_TOOLS.contains(name))
        );

        // A fallback listing (the daemon was unreachable) followed by the
        // pending-seat answer announces the re-list once.
        let mut cache = RoleCache::default();
        assert!(!cache.on_tools_list(t0, unavailable));
        assert!(cache.after_request(t0 + ROLE_PROBE_BACKOFF, || RoleProbe::SeatPending));
        assert!(!cache.after_request(t0 + ROLE_PROBE_BACKOFF, || panic!("settled")));
    }

    fn catalog_reply(roles: Value) -> std::io::Result<RpcResponse> {
        Ok(RpcResponse::success(
            Some(json!(1)),
            json!({"roles": roles}),
        ))
    }

    fn refused_reply() -> std::io::Result<RpcResponse> {
        Ok(RpcResponse::error(
            Some(json!(1)),
            rsi_common::rpc::RpcError {
                code: -32000,
                message: "refused".into(),
                data: None,
            },
        ))
    }

    #[test]
    fn role_probe_names_manager_seats_and_separates_failure_from_non_manager() {
        let asked = Cell::new(false);
        assert_eq!(
            probe_caller_roles(|method, params| {
                asked.set(true);
                assert_eq!(method, "AgentGetAuthorityCatalog");
                assert_eq!(params["verb"], "rsi_control_authority_catalog");
                catalog_reply(json!(["worker", "manager"]))
            }),
            RoleProbe::Manager
        );
        assert!(asked.get());
        assert_eq!(
            probe_caller_roles(|_, _| catalog_reply(json!([
                "worker",
                "manager",
                "global_manager"
            ]))),
            RoleProbe::Manager
        );
        assert_eq!(
            probe_caller_roles(|_, _| catalog_reply(json!(["worker", "epic_lead"]))),
            RoleProbe::NotManager
        );
        // Failures are unknown roles, never a non-manager answer.
        assert!(matches!(
            probe_caller_roles(|_, _| Err(std::io::Error::other("daemon down"))),
            RoleProbe::Unavailable(reason) if reason.contains("daemon down")
        ));
        assert!(matches!(
            probe_caller_roles(|_, _| Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out"
            ))),
            RoleProbe::Unavailable(_)
        ));
        assert!(matches!(
            probe_caller_roles(|_, _| refused_reply()),
            RoleProbe::Unavailable(reason) if reason.contains("refused")
        ));
        assert!(matches!(
            probe_caller_roles(|_, _| Ok(RpcResponse::success(Some(json!(1)), json!({})))),
            RoleProbe::Unavailable(_)
        ));
    }

    fn unavailable() -> RoleProbe {
        RoleProbe::Unavailable("daemon starting".into())
    }

    /// #7557: a failed probe is not cached; it is retried after the backoff and
    /// not before.
    #[test]
    fn failed_probe_is_retried_after_backoff_and_not_cached_7557() {
        let t0 = Instant::now();
        let mut cache = RoleCache::default();
        let calls = Cell::new(0);
        let probe = |outcome: RoleProbe| {
            let calls = &calls;
            move || {
                calls.set(calls.get() + 1);
                outcome
            }
        };
        assert!(!cache.on_tools_list(t0, probe(unavailable())));
        assert_eq!(cache.settled, None);
        assert_eq!(calls.get(), 1);
        // Inside the backoff: no probe, still deferred.
        assert!(!cache.on_tools_list(
            t0 + ROLE_PROBE_BACKOFF - Duration::from_secs(1),
            probe(RoleProbe::Manager)
        ));
        assert_eq!(calls.get(), 1);
        // Backoff over: asks again, and a second failure backs off again.
        let t1 = t0 + ROLE_PROBE_BACKOFF;
        assert!(!cache.on_tools_list(t1, probe(unavailable())));
        assert_eq!(calls.get(), 2);
        assert!(!cache.on_tools_list(t1 + Duration::from_secs(1), probe(RoleProbe::Manager)));
        assert_eq!(calls.get(), 2);
        // A later success preloads and is then kept.
        let t2 = t1 + ROLE_PROBE_BACKOFF;
        assert!(cache.on_tools_list(t2, probe(RoleProbe::Manager)));
        assert_eq!(calls.get(), 3);
        assert!(cache.on_tools_list(t2 + Duration::from_secs(3600), probe(unavailable())));
        assert_eq!(calls.get(), 3);
    }

    /// #7557: a definite non-manager answer stays cached; no re-probe, no
    /// `list_changed`.
    #[test]
    fn definite_non_manager_answer_stays_cached_7557() {
        let t0 = Instant::now();
        let mut cache = RoleCache::default();
        assert!(!cache.on_tools_list(t0, || RoleProbe::NotManager));
        assert_eq!(cache.settled, Some(false));
        let later = t0 + ROLE_PROBE_BACKOFF * 10;
        assert!(!cache.on_tools_list(later, || panic!("re-probed a non-manager")));
        assert!(!cache.after_request(later, || panic!("re-probed a non-manager")));
    }

    /// #7557: `list_changed` is due only when a manager seat is newly named
    /// after a fallback listing, once.
    #[test]
    fn list_changed_follows_a_late_manager_answer_once_7557() {
        let t0 = Instant::now();
        let mut cache = RoleCache::default();
        // No fallback listing was served yet: nothing to re-probe.
        assert!(!cache.after_request(t0, || panic!("probed before any listing")));
        assert!(!cache.on_tools_list(t0, unavailable));
        // Inside the backoff nothing is probed or announced.
        assert!(!cache.after_request(t0 + Duration::from_secs(1), || panic!(
            "probed inside the backoff"
        )));
        // A failing retry announces nothing and keeps waiting.
        let t1 = t0 + ROLE_PROBE_BACKOFF;
        assert!(!cache.after_request(t1, unavailable));
        assert!(cache.fallback_served);
        // The manager seat appears: announce once, and the re-list preloads.
        let t2 = t1 + ROLE_PROBE_BACKOFF;
        assert!(cache.after_request(t2, || RoleProbe::Manager));
        assert!(!cache.after_request(t2, || panic!("probed after settling")));
        assert!(cache.on_tools_list(t2, || panic!("probed after settling")));
    }

    /// #7557: a fallback listing followed by a successful `tools/list` needs no
    /// notification (that reply already preloads), and a definite non-manager
    /// retry announces nothing.
    #[test]
    fn list_changed_not_sent_when_the_relist_already_carries_the_answer_7557() {
        let t0 = Instant::now();
        let mut cache = RoleCache::default();
        assert!(!cache.on_tools_list(t0, unavailable));
        assert!(cache.on_tools_list(t0 + ROLE_PROBE_BACKOFF, || RoleProbe::Manager));
        assert!(!cache.after_request(t0 + ROLE_PROBE_BACKOFF, || panic!("settled")));

        let mut cache = RoleCache::default();
        assert!(!cache.on_tools_list(t0, unavailable));
        assert!(!cache.after_request(t0 + ROLE_PROBE_BACKOFF, || RoleProbe::NotManager));
        assert!(!cache.fallback_served);
    }

    #[test]
    fn list_changed_notification_is_a_bare_notification_and_declared_7557() {
        let notification = tools_list_changed_notification();
        assert_eq!(notification["method"], "notifications/tools/list_changed");
        assert!(notification.get("id").is_none());
        let reply =
            handle_request(json!({"id":1,"method":"initialize"}), |_, _| unreachable!()).unwrap();
        assert_eq!(
            reply["result"]["capabilities"]["tools"]["listChanged"],
            true
        );
    }

    #[test]
    fn malformed_call_is_rejected_before_dispatch() {
        let called = Cell::new(false);
        let reply = handle_request(json!({
            "id":1, "method":"tools/call", "params":{"name":"rsi_control_spawn", "arguments":{"kind":"Task"}}
        }), |_, _| { called.set(true); unreachable!() }).unwrap();
        assert!(!called.get());
        assert_eq!(reply["result"]["isError"], true);
        let error: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(error["code"], "invalid_input");
        assert_eq!(error["detail"]["field"], "params");
        assert_eq!(error["detail"]["path"], "params.query");
        assert_eq!(error["detail"]["constraint"], "required \"query\"");
    }

    fn permission_call(reply: std::io::Result<RpcResponse>) -> (Value, Option<(String, Value)>) {
        let seen = std::cell::RefCell::new(None);
        let input = json!({"file_path": "/repo/guarded.txt", "content": "hi"});
        let reply = handle_request_for(
            json!({"id":1, "method":"tools/call", "params":{
                "name": rsi_common::hook_ask::PERMISSION_TOOL,
                "arguments": {"tool_name":"Write", "input": input, "tool_use_id":"toolu_1"},
            }}),
            |method, params| {
                *seen.borrow_mut() = Some((method.to_string(), params));
                reply
            },
            Listing {
                permission_tool: true,
                ..Listing::default()
            },
        )
        .unwrap();
        assert_eq!(reply["result"]["isError"], false);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        (serde_json::from_str(text).unwrap(), seen.into_inner())
    }

    #[test]
    fn the_permission_tool_asks_the_daemon_and_passes_its_verdict_to_the_cli_8739() {
        let input = json!({"file_path": "/repo/guarded.txt", "content": "hi"});
        let (denied, seen) = permission_call(Ok(RpcResponse::success(
            Some(json!(1)),
            json!({"behavior":"deny", "message":"[rsi:hook_ask_unanswerable_headless] raised"}),
        )));
        let (method, params) = seen.expect("the daemon is asked");
        assert_eq!(method, "ResolveHookAsk");
        assert_eq!(
            params,
            json!({"tool_name":"Write", "input": input, "tool_use_id":"toolu_1"})
        );
        assert_eq!(
            denied,
            json!({"behavior":"deny", "message":"[rsi:hook_ask_unanswerable_headless] raised"})
        );
        let (allowed, _) = permission_call(Ok(RpcResponse::success(
            Some(json!(1)),
            json!({"behavior":"allow"}),
        )));
        assert_eq!(allowed, json!({"behavior":"allow", "updatedInput": input}));
    }

    #[test]
    fn the_permission_tool_denies_when_the_daemon_cannot_be_asked_8739() {
        let (denied, _) = permission_call(Err(std::io::Error::other("socket closed")));
        assert_eq!(denied["behavior"], "deny");
        assert!(
            denied["message"]
                .as_str()
                .unwrap()
                .starts_with("[rsi:hook_ask_unanswerable_headless] ")
        );
        assert!(denied.get("updatedInput").is_none());
    }

    #[test]
    fn only_a_launch_that_asks_for_it_is_listed_the_permission_tool_8739() {
        let args = |words: &[&str]| -> std::vec::IntoIter<String> {
            words
                .iter()
                .map(|word| (*word).to_string())
                .collect::<Vec<_>>()
                .into_iter()
        };
        assert!(permission_tool_requested(args(&["--hook-ask-tool"])));
        assert!(!permission_tool_requested(args(&[])));
        assert!(!permission_tool_requested(args(&["--listing-footprint"])));
        let names = |listing| -> Vec<String> {
            tool_entries(listing)
                .iter()
                .map(|entry| entry["name"].as_str().unwrap().to_string())
                .collect()
        };
        let tool = rsi_common::hook_ask::PERMISSION_TOOL.to_string();
        assert!(!names(Listing::default()).contains(&tool));
        let asked = names(Listing {
            permission_tool: true,
            ..Listing::default()
        });
        assert_eq!(asked.iter().filter(|name| **name == tool).count(), 1);
        assert_eq!(asked.len(), names(Listing::default()).len() + 1);
    }

    #[test]
    fn the_listing_proof_prints_what_this_start_would_list_and_an_unlisted_tool_is_not_served_8739()
    {
        let words = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_string()).collect()
        };
        assert_eq!(listed_tool_names(&words(&["--hook-ask-tool"])), None);
        let with: Vec<String> = serde_json::from_str(
            &listed_tool_names(&words(&["--hook-ask-tool", "--print-listed-tools"])).unwrap(),
        )
        .unwrap();
        assert_eq!(
            with.iter().filter(|name| *name == "rsi_hook_ask").count(),
            1
        );
        assert!(with.iter().any(|name| name == "rsi_control_status"));
        let without: Vec<String> =
            serde_json::from_str(&listed_tool_names(&words(&["--print-listed-tools"])).unwrap())
                .unwrap();
        assert!(!without.iter().any(|name| name == "rsi_hook_ask"));
        assert_eq!(without.len() + 1, with.len());

        let reply = handle_request(
            json!({"id":1, "method":"tools/call", "params":{
                "name": rsi_common::hook_ask::PERMISSION_TOOL,
                "arguments": {"tool_name":"Write", "input": {}},
            }}),
            |_, _| unreachable!("a gateway that does not list the tool never asks the daemon"),
        )
        .unwrap();
        assert_eq!(reply["result"]["isError"], true);
    }

    #[test]
    fn valid_call_normalizes_daemon_result_without_claiming_completion() {
        let reply = handle_request(json!({
            "id":1, "method":"tools/call", "params":{"name":"rsi_control_status", "arguments":{}}
        }), |method, _| {
            assert_eq!(method, "AgentGetStatus");
            Ok(RpcResponse::success(Some(json!(1)), json!({"state":"queued"})))
        }).unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("accepted"));
        assert!(text.contains("queued"));
    }

    #[test]
    fn prepared_manager_call_routes_to_the_closed_agent_verb() {
        let epic = "5d73c05d-1040-49f7-92ab-0123456789ab";
        let reply = handle_request(json!({
            "id":1,
            "method":"tools/call",
            "params":{
                "name":"rsi_control_manager_prepare_control",
                "arguments":{"operation":{"action":"resume_lead","epic_id":epic,"message":"continue"}}
            }
        }), |method, arguments| {
            assert_eq!(method, "AgentManagerPrepareControl");
            assert_eq!(arguments["operation"]["epic_id"], epic);
            Ok(RpcResponse::success(Some(json!(1)), json!({"readiness":"ready"})))
        }).unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("accepted"));
        assert!(text.contains("ready"));
    }

    #[test]
    fn tool_call_dispatches_without_caller_supplied_identity() {
        let reply = handle_request(
            json!({
                "id":1,
                "method":"tools/call",
                "params":{
                    "name":"rsi_control_status",
                    "arguments":{
                        "session_token":"must-not-be-accepted",
                        "caller_session_id":"must-not-be-accepted"
                    }
                }
            }),
            |method, arguments| {
                assert_eq!(method, "AgentGetStatus");
                assert!(arguments.get("session_token").is_none());
                assert!(arguments.get("caller_session_id").is_none());
                Ok(RpcResponse::success(
                    Some(json!(1)),
                    json!({"state":"queued"}),
                ))
            },
        )
        .unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let normalized: Value = serde_json::from_str(text).unwrap();
        assert_eq!(normalized["code"], "invalid_input");
        assert_eq!(normalized["detail"]["field"], "params");
    }
    #[test]
    fn audit_response_timeout_is_typed_and_does_not_advise_a_replay() {
        let reply = handle_request(
            json!({
                "id":1,
                "method":"tools/call",
                "params":{
                    "name":"rsi_control_audit_source_worktree_cohort",
                    "arguments":{"repository_identity":"repo:example"}
                }
            }),
            |method, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    rsi_common::agent_rpc_client::RpcResponseTimeout {
                        method: method.to_string(),
                        timeout: std::time::Duration::from_secs(30),
                    },
                ))
            },
        )
        .unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let normalized: Value = serde_json::from_str(text).unwrap();
        assert_eq!(normalized["code"], "rpc_response_timeout");
        let message = normalized["message"].as_str().unwrap();
        assert!(
            message.contains("AgentAuditSourceWorktreeCohort"),
            "{message}"
        );
        assert!(!message.contains("Replay it"), "{message}");
        assert_eq!(reply["result"]["isError"], true);
    }

    // #9635: Verify `--seed` mode lists strictly `SEED_VERBS` MCP tools, omits `rsi_hook_ask`,
    // #9635: forwards only `SEED_VERBS` tools, and rejects `playbook` and legacy catalog tools.
    #[test]
    fn seed_mode_lists_and_forwards_only_seed_verbs_mcp_tools() {
        let seed_listing = Listing {
            seed_mode: true,
            on_demand: false,
            permission_tool: true,
            preload_manager_tools: true,
            abridge_preloaded: true,
        };
        let init = handle_request_for(
            json!({"id": 1, "method": "initialize"}),
            |_, _| unreachable!("initialize must not dispatch"),
            seed_listing,
        )
        .unwrap();
        assert_eq!(
            init["result"]["capabilities"]["tools"]["listChanged"],
            false
        );

        let reply = handle_request_for(
            json!({"id": 2, "method": "tools/list"}),
            |_, _| unreachable!("seed tools/list must not probe daemon"),
            seed_listing,
        )
        .unwrap();
        let tools = reply["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        let expected: Vec<&str> = rsi_common::seed_verbs::mcp_tools()
            .filter_map(|v| v.tool_name)
            .collect();
        assert_eq!(names, expected);
        // #9664: S4a expands Seed MCP tools to 24 (adding bounded jobs runner verbs).
        assert_eq!(
            names,
            vec![
                "rsi_control_authority_catalog",
                "rsi_control_get_issue",
                "rsi_control_list_issues",
                "rsi_control_create_issue",
                "rsi_control_update_issue",
                "rsi_control_update_issue_status",
                "rsi_control_get_status",
                "rsi_control_read_session_events",
                "rsi_control_spawn_child",
                "rsi_control_continue_child",
                "rsi_control_halt",
                "rsi_control_set_issue_dependency",
                "rsi_control_list_issue_events",
                "rsi_control_archive_issue",
                "rsi_control_restore_issue",
                "rsi_control_send_message",
                "rsi_control_archive_child",
                "rsi_control_schedule_wake",
                "rsi_control_list_wakes",
                "rsi_control_cancel_wake",
                "rsi_control_submit_job",
                "rsi_control_get_job",
                "rsi_control_list_jobs",
                "rsi_control_cancel_job",
            ]
        );
        assert!(tools.iter().all(|entry| entry.get("_meta").is_none()));

        let printed = listed_tool_names(&[
            SEED_MODE_ARG.to_string(),
            rsi_common::hook_ask::GATEWAY_ARG.to_string(),
            rsi_common::hook_ask::GATEWAY_PRINT_ARG.to_string(),
        ])
        .unwrap();
        assert_eq!(
            printed,
            r#"["rsi_control_authority_catalog","rsi_control_get_issue","rsi_control_list_issues","rsi_control_create_issue","rsi_control_update_issue","rsi_control_update_issue_status","rsi_control_get_status","rsi_control_read_session_events","rsi_control_spawn_child","rsi_control_continue_child","rsi_control_halt","rsi_control_set_issue_dependency","rsi_control_list_issue_events","rsi_control_archive_issue","rsi_control_restore_issue","rsi_control_send_message","rsi_control_archive_child","rsi_control_schedule_wake","rsi_control_list_wakes","rsi_control_cancel_wake","rsi_control_submit_job","rsi_control_get_job","rsi_control_list_jobs","rsi_control_cancel_job"]"#
        );

        let ok = handle_request_for(
            json!({
                "id": 3,
                "method": "tools/call",
                "params": {"name": "rsi_control_authority_catalog", "arguments": {"fields": "full"}}
            }),
            |method, arguments| {
                assert_eq!(method, "AgentGetAuthorityCatalog");
                assert_eq!(arguments, json!({"fields": "full"}));
                Ok(RpcResponse::success(
                    Some(json!(3)),
                    json!({"schema_version": 1}),
                ))
            },
            seed_listing,
        )
        .unwrap();
        assert_eq!(ok["result"]["isError"], false);

        let bad_playbook = handle_request_for(
            json!({
                "id": 4,
                "method": "tools/call",
                "params": {"name": "rsi_control_authority_catalog", "arguments": {"playbook": "index"}}
            }),
            |_, _| unreachable!("playbook must be rejected before dispatch"),
            seed_listing,
        )
        .unwrap();
        assert_eq!(bad_playbook["result"]["isError"], true);

        for refused_tool in [
            "rsi_control_status",
            "rsi_control_publish_source",
            rsi_common::hook_ask::PERMISSION_TOOL,
        ] {
            let refused = handle_request_for(
                json!({
                    "id": 5,
                    "method": "tools/call",
                    "params": {"name": refused_tool, "arguments": {}}
                }),
                |_, _| unreachable!("non-seed tool `{refused_tool}` must not dispatch"),
                seed_listing,
            )
            .unwrap();
            assert_eq!(refused["result"]["isError"], true, "{refused_tool}");
        }

        // #9642: Dropped legacy `AgentReadSessionEvents` params and malformed prefixes are rejected locally.
        // #9646: Dropped S6/S4c child lifecycle params, container kinds, and targetless halt are rejected locally.
        // #9649: Dropped `project_id` and non-object arrays on all 4 S2b Issue tools are rejected locally.
        for bad_call in [
            json!({"name": "rsi_control_get_status", "arguments": {"session_id": "--------"}}),
            json!({"name": "rsi_control_read_session_events", "arguments": {"session_id": "12345678", "final_message_full": true}}),
            json!({"name": "rsi_control_read_session_events", "arguments": {"session_id": "12345678", "full_fields": true}}),
            json!({"name": "rsi_control_spawn_child", "arguments": {"query": "q", "idempotency_key": "k1", "kind": "Epic"}}),
            json!({"name": "rsi_control_spawn_child", "arguments": {"query": "q", "idempotency_key": "k1", "working_dir": "/tmp"}}),
            json!({"name": "rsi_control_continue_child", "arguments": {"session_id": "12345678", "query": "q", "idempotency_key": "k1"}}),
            json!({"name": "rsi_control_halt", "arguments": {}}),
            json!({"name": "rsi_control_set_issue_dependency", "arguments": {"display_number": 2, "blocked_by_display_number": 1, "action": "add", "idempotency_key": "k1", "project_id": "12345678-1234-4123-8123-123456789abc"}}),
            json!({"name": "rsi_control_set_issue_dependency", "arguments": {"display_number": 2, "blocked_by_display_number": 1, "action": {"add": null}, "idempotency_key": "k1"}}),
            json!({"name": "rsi_control_set_issue_dependency", "arguments": [null, 2, null, 1, "add", "k1"]}),
            json!({"name": "rsi_control_list_issue_events", "arguments": {"display_number": 1, "project_id": "12345678-1234-4123-8123-123456789abc"}}),
            json!({"name": "rsi_control_list_issue_events", "arguments": [null, 1, 0, 64]}),
            json!({"name": "rsi_control_archive_issue", "arguments": {"display_number": 1, "expected_row_version": 2, "idempotency_key": "k1", "project_id": "12345678-1234-4123-8123-123456789abc"}}),
            json!({"name": "rsi_control_archive_issue", "arguments": [null, 1, 2, "k1"]}),
            json!({"name": "rsi_control_restore_issue", "arguments": {"display_number": 1, "expected_row_version": 3, "idempotency_key": "k1", "project_id": "12345678-1234-4123-8123-123456789abc"}}),
            json!({"name": "rsi_control_restore_issue", "arguments": [null, 1, 3, "k1"]}),
            // #9652: Reject dropped fields, positional arrays, and degenerate prefixes on S6b tools locally.
            json!({"name": "rsi_control_send_message", "arguments": ["01234567", "hi", "k1"]}),
            json!({"name": "rsi_control_send_message", "arguments": {"session_id": "--------", "message": "hi", "idempotency_key": "k1"}}),
            json!({"name": "rsi_control_send_message", "arguments": {"session_id": "01234567", "message": "hi", "idempotency_key": "k1", "expires_at": "2027-01-01T00:00:00Z"}}),
            json!({"name": "rsi_control_archive_child", "arguments": ["01234567", "k1"]}),
            json!({"name": "rsi_control_archive_child", "arguments": {"session_id": "--------", "idempotency_key": "k1"}}),
            json!({"name": "rsi_control_archive_child", "arguments": {"session_id": "01234567", "idempotency_key": "k1", "force": true}}),
            // #9661: Reject dropped fields, arrays, invalid modes, and reserved names on S4b wake tools locally.
            json!({"name": "rsi_control_schedule_wake", "arguments": ["resume", 60, null, null, null, "hi"]}),
            json!({"name": "rsi_control_schedule_wake", "arguments": {"in_seconds": 60, "message": "hi", "idempotency_key": "k1"}}),
            json!({"name": "rsi_control_schedule_wake", "arguments": {"mode": "when", "in_seconds": 60, "message": "hi"}}),
            json!({"name": "rsi_control_schedule_wake", "arguments": {"in_seconds": 60, "name": "background-process-1", "message": "hi"}}),
            json!({"name": "rsi_control_list_wakes", "arguments": [null, false, 50]}),
            json!({"name": "rsi_control_list_wakes", "arguments": {"limit": 101}}),
            json!({"name": "rsi_control_cancel_wake", "arguments": {}}),
            json!({"name": "rsi_control_cancel_wake", "arguments": {"job_id": "12345678-1234-4123-8123-123456789abc", "name": "both"}}),
            // #9664: Reject flag smuggling, unknown keys, and arrays on S4a job tools locally.
            json!({"name": "rsi_control_submit_job", "arguments": ["build", "k1"]}),
            json!({"name": "rsi_control_submit_job", "arguments": {"kind": "landing", "idempotency_key": "k1"}}),
            json!({"name": "rsi_control_submit_job", "arguments": {"kind": "build", "idempotency_key": "k1", "params": {"features": ["foo"]}}}),
            json!({"name": "rsi_control_submit_job", "arguments": {"kind": "test", "idempotency_key": "k1", "params": {"filters": ["--nocapture"]}}}),
            json!({"name": "rsi_control_get_job", "arguments": {}}),
            json!({"name": "rsi_control_list_jobs", "arguments": {"state": "queued"}}),
            json!({"name": "rsi_control_cancel_job", "arguments": ["12345678-1234-4123-8123-123456789abc"]}),
        ] {
            let rejected = handle_request_for(
                json!({
                    "id": 6,
                    "method": "tools/call",
                    "params": bad_call,
                }),
                |_, _| unreachable!("invalid S3/S6 params must be rejected before dispatch"),
                seed_listing,
            )
            .unwrap();
            assert_eq!(rejected["result"]["isError"], true);
        }
    }

    #[test]
    fn seed_on_demand_lists_two_compact_tools_and_dispatches_all_seed_mcp_verbs() {
        let full_bytes: usize = seed_tool_entries()
            .iter()
            .map(|e| serde_json::to_string(e).unwrap().len())
            .sum();
        let on_demand_listing = Listing {
            seed_mode: true,
            on_demand: true,
            ..Listing::default()
        };
        let compact = listed_as(on_demand_listing);
        assert_eq!(compact.len(), 2);
        let compact_bytes: usize = compact
            .iter()
            .map(|e| serde_json::to_string(e).unwrap().len())
            .sum();
        assert!(
            compact_bytes < 750 && full_bytes > 20_000,
            "compact={compact_bytes}, full={full_bytes}"
        );

        let ok_call = handle_request_for(
            json!({
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "rsi_control_call",
                    "arguments": {
                        "verb": "AgentGetStatus",
                        "params": {}
                    }
                }
            }),
            |method, forwarded| {
                assert_eq!(method, "AgentGetStatus");
                assert_eq!(forwarded, json!({}));
                Ok(RpcResponse::success(Some(json!(10)), json!({"status": "Running"})))
            },
            on_demand_listing,
        )
        .unwrap();
        assert_eq!(ok_call["result"]["isError"], false);

        for forbidden_verb in ["ClaimBoundaryMail", "ConfirmBoundaryMail", "GetHealthStatus", "GetSession"] {
            let denied = handle_request_for(
                json!({
                    "id": 11,
                    "method": "tools/call",
                    "params": {
                        "name": "rsi_control_call",
                        "arguments": { "verb": forbidden_verb }
                    }
                }),
                |_, _| unreachable!("non-MCP verb must be rejected before dispatch"),
                on_demand_listing,
            )
            .unwrap();
            assert_eq!(denied["result"]["isError"], true, "{forbidden_verb}");
        }
    }
}
