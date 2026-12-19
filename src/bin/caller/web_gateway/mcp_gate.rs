//! The /mcp HTTP gate: loopback and session-scoped token auth, request
//! token binding, the MCP-over-HTTP (Streamable HTTP) request/response
//! shapes, per-principal access context and tool filtering, and the
//! POST /mcp + GET/DELETE /mcp handlers.

use super::*;

pub(crate) fn is_mcp_request_path(request_line: &str) -> bool {
    let (_, path, _) = parse_request_target(request_line);
    path == "/mcp"
}

pub(crate) static LOOPBACK_MCP_AUTH_TOKEN: OnceLock<String> = OnceLock::new();

pub(crate) fn loopback_mcp_auth_token() -> &'static str {
    LOOPBACK_MCP_AUTH_TOKEN.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

/// Port of the dedicated session-MCP loopback listener
/// ([`GatewayIngress::SessionMcp`]), recorded at bind. The supervised
/// native launch arm reads it to build the runtime child's bootstrap URL —
/// that listener stays outside the sandbox's loopback guard because it can
/// only mint the calling session's own authority (session-scoped tokens
/// required; every other rung refused).
static SESSION_MCP_PORT: OnceLock<u16> = OnceLock::new();

pub(crate) fn record_session_mcp_port(port: u16) {
    let _ = SESSION_MCP_PORT.set(port);
}

pub(crate) fn session_mcp_port() -> Option<u16> {
    SESSION_MCP_PORT.get().copied()
}

/// Whether the request carries browser-origin provenance.
///
/// `Sec-Fetch-Mode` is deliberately insufficient by itself: Node's built-in
/// `fetch` adds `Sec-Fetch-Mode: cors` to server-side requests, including the
/// MCP SDK used by Kimi Code. Browsers also supply an Origin or another Fetch
/// Metadata context header, which keeps browser calls out of the cleartext
/// credential lanes without rejecting non-browser Node clients.
pub(crate) fn has_browser_origin_headers(header_text: &str) -> bool {
    http_header_present(header_text, "origin")
        || http_header_present(header_text, "sec-fetch-site")
        || http_header_present(header_text, "sec-fetch-dest")
        || http_header_present(header_text, "sec-fetch-user")
}

/// Derive the session-scoped MCP token injected into a supervised backend's
/// bootstrap URL. Unlike the shared per-process token, possession of a
/// derived token authenticates *which* supervised agent session is calling:
/// it is preimage-bound to one session id, so a backend cannot present
/// another session's identity (or recover the process token) from it.
pub(crate) fn session_scoped_mcp_token(base_token: &str, session_id: &str) -> String {
    expected_session_mcp_credential(base_token, session_id)
        .map(|(token, _)| token)
        .unwrap_or_else(|| {
            // Never drop authentication or fall back to the process credential
            // when registered-session state is unavailable. The gate has no
            // matching expectation for this deliberately unusable credential.
            derive_session_mcp_credential(
                base_token,
                session_id,
                Some(&uuid::Uuid::new_v4().to_string()),
            )
        })
}

fn derive_session_mcp_credential(
    base_token: &str,
    session_id: &str,
    epoch: Option<&str>,
) -> String {
    let mut input = Vec::with_capacity(base_token.len() + session_id.len() + 64);
    input.extend_from_slice(base_token.as_bytes());
    input.push(0);
    input.extend_from_slice(session_id.as_bytes());
    if let Some(epoch) = epoch {
        input.extend_from_slice(b"\0supervised-session-incarnation-v1\0");
        input.extend_from_slice(epoch.as_bytes());
    }
    ring::digest::digest(&ring::digest::SHA256, &input)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// One supervised backend session's daemon-side `/mcp` serve tracking.
///
/// The gate is the ground truth for *transport and serving*: it sees the
/// backend's MCP client connect (first `initialize`) and receive the tool
/// list (first successful `tools/list`) the moment they happen, while the
/// backend's own status echo (e.g. Claude Code's per-turn `system:init`
/// blob) only surfaces at the next turn boundary — and speaks to
/// client-side *registration*, a different fact (a client can accept the
/// transport yet reject the served tool list). Both truths are reported
/// into the session's timeline as complementary lines; the daemon-side
/// pair is emitted by [`note_supervised_mcp_serve`].
struct SupervisedMcpServeEntry {
    /// Weak so this registry never extends a session log's lifetime: when
    /// the owning session ends and its log is dropped, the entry is dead
    /// (skipped on serve, swept on the next registration).
    session_log: std::sync::Weak<Mutex<crate::session_log::SessionLog>>,
    // Same task/log respawns keep the epoch; replacing the session log rotates
    // it even if the old process still retains its old log and bearer token.
    credential_epoch: String,
    initialize_reported: bool,
    tools_reported: bool,
}

/// Supervised session id → serve tracking. Bounded: entries are created
/// only at backend construction ([`register_supervised_mcp_session`]),
/// die with their session's log (weak upgrade fails), and dead entries
/// are swept on every registration.
static SUPERVISED_MCP_SERVES: OnceLock<Mutex<HashMap<String, SupervisedMcpServeEntry>>> =
    OnceLock::new();

fn supervised_mcp_serves() -> &'static Mutex<HashMap<String, SupervisedMcpServeEntry>> {
    SUPERVISED_MCP_SERVES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Internal identity metadata only, not a bearer or permission. Consumers
/// must carry the epoch authenticated at ingress, never look up the latest
/// epoch and attach it to an older request.
pub(crate) fn supervised_mcp_registration_epoch(session_id: &str) -> Option<String> {
    let map = supervised_mcp_serves().lock().ok()?;
    let entry = map.get(session_id)?;
    entry.session_log.upgrade()?;
    Some(entry.credential_epoch.clone())
}

fn expected_session_mcp_credential(base: &str, session: &str) -> Option<(String, Option<String>)> {
    let map = supervised_mcp_serves().lock().ok()?;
    let epoch = match map.get(session) {
        Some(entry) => {
            entry.session_log.upgrade()?;
            Some(entry.credential_epoch.clone())
        }
        // Legacy/unregistered token lanes retain their existing semantics.
        // They have NO registration epoch and cannot acquire a delegated permit.
        None => None,
    };
    Some((
        derive_session_mcp_credential(base, session, epoch.as_deref()),
        epoch,
    ))
}

/// Register a supervised backend session for daemon-side `/mcp` serve
/// status lines. Called at backend construction, before the child process
/// spawns, so the client's very first request is attributable. A respawn
/// (credential reload) re-registers and resets the once-flags: a fresh
/// backend process reconnecting is a fresh transport fact worth fresh
/// lines.
pub(crate) fn register_supervised_mcp_session(
    session_id: &str,
    session_log: &Arc<Mutex<crate::session_log::SessionLog>>,
) {
    let Ok(mut map) = supervised_mcp_serves().lock() else {
        return;
    };
    map.retain(|_, entry| entry.session_log.strong_count() > 0);
    let log_identity = Arc::downgrade(session_log);
    let credential_epoch = map
        .get(session_id)
        .filter(|entry| entry.session_log.ptr_eq(&log_identity))
        .map(|entry| entry.credential_epoch.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    map.insert(
        session_id.to_string(),
        SupervisedMcpServeEntry {
            session_log: log_identity,
            credential_epoch,
            initialize_reported: false,
            tools_reported: false,
        },
    );
}

/// The serve milestones the daemon reports firsthand for a supervised
/// session's `/mcp` endpoint.
#[derive(Clone, Copy)]
pub(crate) enum McpServeMilestone {
    /// The session's client completed its first `initialize` handshake.
    Initialize,
    /// The first successful `tools/list`, with the tool count served
    /// (after IAM filtering — what the client was actually handed).
    ToolsServed(usize),
}

/// Emit the daemon-side serve status line for a supervised session, once
/// per milestone per registration: an `info` line into the session's own
/// log (replay) plus an `AppEvent::LogEntry` on the bus (live timeline) —
/// the same two sinks the external-supervision drain writes its status
/// lines through (`external_events`' `AgentEvent::Log` handler), so the
/// lines render everywhere those do. No-op for callers that never
/// registered (browser, mTLS, bare-loopback lanes) and for repeat serves.
pub(crate) fn note_supervised_mcp_serve(
    bus: &EventBus,
    session_id: &str,
    milestone: McpServeMilestone,
) {
    let session_log = {
        let Ok(mut map) = supervised_mcp_serves().lock() else {
            return;
        };
        let Some(entry) = map.get_mut(session_id) else {
            return;
        };
        let reported = match milestone {
            McpServeMilestone::Initialize => &mut entry.initialize_reported,
            McpServeMilestone::ToolsServed(_) => &mut entry.tools_reported,
        };
        if *reported {
            return;
        }
        let Some(session_log) = entry.session_log.upgrade() else {
            map.remove(session_id);
            return;
        };
        *reported = true;
        session_log
    };
    let content = match milestone {
        McpServeMilestone::Initialize => "Intendant MCP endpoint: client connected".to_string(),
        McpServeMilestone::ToolsServed(count) => {
            format!("Intendant MCP endpoint: served {count} tools")
        }
    };
    if let Ok(mut log) = session_log.lock() {
        log.info(&content);
    }
    bus.send(AppEvent::LogEntry {
        session_id: Some(session_id.to_string()),
        level: "info".to_string(),
        source: "Intendant".to_string(),
        content,
        turn: None,
    });
}

/// How a request authenticated against this daemon's MCP token, if at all.
#[derive(Debug, PartialEq)]
pub(crate) enum McpTokenBinding {
    /// No MCP token material presented. A non-matching `Authorization:
    /// Bearer` value deliberately lands here rather than in `Invalid`: that
    /// header is shared with federation tokens, which the dashboard's
    /// `authedFetch` attaches to every request when one is stored.
    Missing,
    /// The shared per-process token — daemon-minted, root-equivalent.
    Process,
    /// A token derived for exactly this request's (decoded) session id.
    Session(String),
    /// An explicit MCP token form (`mcp_token` query parameter or
    /// `x-intendant-mcp-token` header) was presented and matched nothing.
    Invalid,
}

pub(crate) fn mcp_request_token_binding(header_text: &str) -> McpTokenBinding {
    mcp_request_token_authentication(header_text).0
}

// The matched bearer and its epoch are one snapshot, taken under the same
// registry lock. A later session replacement cannot relabel this request.
fn mcp_request_token_authentication(header_text: &str) -> (McpTokenBinding, Option<String>) {
    let expected = loopback_mcp_auth_token();
    let request_line = header_text.lines().next().unwrap_or("");
    let (session_id, _, _) = mcp_context_from_request_line(request_line);
    let derived = session_id
        .as_deref()
        .and_then(|sid| expected_session_mcp_credential(expected, sid));
    let classify = |candidate: &str| {
        if candidate == expected {
            Some((McpTokenBinding::Process, None))
        } else if let (Some(sid), Some((token, epoch))) = (&session_id, &derived) {
            (token == candidate).then(|| (McpTokenBinding::Session(sid.clone()), epoch.clone()))
        } else {
            None
        }
    };
    let explicit = query_param(request_line, "mcp_token")
        .or_else(|| http_header_value(header_text, "x-intendant-mcp-token").map(str::to_string));
    if let Some(candidate) = explicit {
        return classify(&candidate).unwrap_or((McpTokenBinding::Invalid, None));
    }
    let bearer = http_header_value(header_text, "authorization").and_then(|value| {
        let value = value.trim();
        value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
            .map(str::trim)
    });
    if let Some(binding) = bearer.and_then(classify) {
        return binding;
    }
    (McpTokenBinding::Missing, None)
}

const REGISTRATION_AUTHN_KIND: &str = "supervised_mcp_registration";

fn stamp_mcp_registration(
    mut access: HttpAccessContext,
    epoch: Option<String>,
) -> HttpAccessContext {
    // Only the authenticated edge may mint this identity fact; remove any
    // same-kind carried metadata before appending the actual matched epoch.
    access
        .principal
        .authn
        .retain(|row| row["kind"] != REGISTRATION_AUTHN_KIND);
    if let Some(epoch) = epoch {
        access
            .principal
            .authn
            .push(serde_json::json!({"kind":REGISTRATION_AUTHN_KIND,"epoch":epoch}));
    }
    access
}

pub(crate) fn supervised_mcp_epoch_from_principal(
    principal: &crate::access::iam::AccessPrincipal,
) -> Option<String> {
    let mut records = principal
        .authn
        .iter()
        .filter(|row| row["kind"] == REGISTRATION_AUTHN_KIND);
    let epoch = records.next()?["epoch"].as_str()?;
    if records.next().is_some() || uuid::Uuid::parse_str(epoch).ok()?.to_string() != epoch {
        return None;
    }
    Some(epoch.to_owned())
}

/// The session identity the MCP token binding itself names, for actor
/// attribution: session-scoped possession binds its sid (a mismatched
/// query would have failed classification as `Invalid`); root-equivalent
/// process possession may declare one (the ladder's "its `session_id`
/// still scopes the request"). Every other caller gets `None` — a browser
/// or mTLS request's `session_id` query is context selection, never actor
/// identity. Pinned by `gate_session_never_trusts_unbound_query_ids`.
pub(crate) fn mcp_gate_session(header_text: &str) -> Option<String> {
    match mcp_request_token_binding(header_text) {
        McpTokenBinding::Session(session_id) => Some(session_id),
        McpTokenBinding::Process => {
            let request_line = header_text.lines().next().unwrap_or("");
            let (session_id, _, _) = mcp_context_from_request_line(request_line);
            session_id
        }
        McpTokenBinding::Missing | McpTokenBinding::Invalid => None,
    }
}

pub(crate) fn loopback_mcp_auth_matches(header_text: &str) -> bool {
    matches!(
        mcp_request_token_binding(header_text),
        McpTokenBinding::Process | McpTokenBinding::Session(_)
    )
}

/// Loopback test that also recognizes IPv4-mapped IPv6 loopback
/// (`::ffff:127.0.0.1`) — what a 127.0.0.1 client looks like to a daemon
/// bound on a dual-stack wildcard socket. `Ipv6Addr::is_loopback` alone is
/// false for mapped addresses, which wrongly 401'd tokenless loopback /mcp.
pub(crate) fn client_ip_is_loopback(ip: std::net::IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

pub(crate) fn is_loopback_cleartext_mcp_request(
    remote_addr: std::net::SocketAddr,
    is_tls: bool,
    header_text: &str,
) -> bool {
    let request_line = header_text.lines().next().unwrap_or("");
    !is_tls
        && client_ip_is_loopback(remote_addr.ip())
        && is_mcp_request_path(request_line)
        && !has_browser_origin_headers(header_text)
        && loopback_mcp_auth_matches(header_text)
}

#[derive(Deserialize)]
pub(crate) struct McpHttpRequest {
    #[serde(default)]
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<serde_json::Value>,
    method: String,
    #[serde(default)]
    params: Option<serde_json::Value>,
}

#[derive(Serialize)]
pub(crate) struct McpHttpResponse {
    jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<McpHttpError>,
}

#[derive(Serialize)]
pub(crate) struct McpHttpError {
    code: i64,
    message: String,
}

/// Result from handling an MCP-over-HTTP request.
pub(crate) enum McpHttpOutcome {
    /// JSON-RPC response (requests with `id`) -- return 200 OK + JSON body.
    Response(McpHttpResponse),
    /// Notification acknowledged -- return 202 Accepted with empty body.
    Accepted,
}

pub(crate) fn mcp_context_from_request_line(
    request_line: &str,
) -> (Option<String>, Option<bool>, Option<String>) {
    let Some(path) = request_line.split_whitespace().nth(1) else {
        return (None, None, None);
    };
    let Some((_, query)) = path.split_once('?') else {
        return (None, None, None);
    };
    let mut session_id = None;
    let mut managed_context = None;
    let mut tool_profile = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "session_id" | "session" | "intendant_session" => {
                if !value.trim().is_empty() {
                    session_id = Some(percent_decode_query_value(value));
                }
            }
            "managed_context" => {
                managed_context = Some(crate::project::codex_managed_context_enabled(value));
            }
            "tool_profile" | "tools" | "toolset" | "toolsets" if !value.trim().is_empty() => {
                tool_profile = Some(percent_decode_query_value(value));
            }
            _ => {}
        }
    }
    (session_id, managed_context, tool_profile)
}

/// CORS header segment for `/mcp` responses: echo the requesting origin
/// only when it is this daemon's own origin or the app-bundle scheme (the
/// macOS app's page is served from `intendant://` and genuinely needs the
/// echo); every other origin — and non-browser clients — gets no
/// `Access-Control-Allow-Origin` at all. The endpoint used to send the
/// wildcard, which would have let any page read a response it somehow
/// obtained; scoping the echo matches the access gate, which refuses
/// foreign-origin requests anyway.
pub(crate) fn mcp_cors_header_segment(header_text: &str, is_tls: bool) -> String {
    match extract_origin_header(header_text)
        .filter(|origin| is_own_or_app_origin(origin, is_tls, header_text))
    {
        // The allowed app-scheme browser must be able to read the negotiated
        // session id before it can return it on subsequent requests.
        Some(origin) => format!(
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Expose-Headers: Mcp-Session-Id\r\nVary: Origin\r\n"
        ),
        None => "Vary: Origin\r\n".to_string(),
    }
}

/// Drop tool definitions the bound principal may not call. Root-compatible
/// principals see everything; a scoped grant's `tools/list` matches what
/// `tools/call` would actually allow, so clients never advertise tools that
/// call-time enforcement will refuse.
pub(crate) fn filter_mcp_tools_by_access(
    listed: &mut serde_json::Value,
    access: &HttpAccessContext,
) {
    if let Some(tools) = listed
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
    {
        tools.retain(|tool| {
            tool.get("name")
                .and_then(serde_json::Value::as_str)
                .map(|name| {
                    // Facade meta-tools advertise by their own model — a
                    // lane is listed when the principal passes at least one
                    // of its commands — because the fixed name map only
                    // guards calls on ingresses without gate-side
                    // resolution and would otherwise hide the whole facade
                    // from exactly the scoped principals it serves.
                    crate::mcp::facade_tool_advertised(name, |op| access.decision(op).allowed)
                        .unwrap_or_else(|| {
                            access
                                .decision(crate::mcp::mcp_tool_operation(name))
                                .allowed
                        })
                })
                .unwrap_or(false)
        });
    }
}

/// The agent-visible refusal for an IAM-denied tool call: an `isError` tool
/// result (mirroring the managed-context gate) so supervised backends see
/// the reason and adapt instead of treating it as a transport fault.
pub(crate) fn mcp_permission_denied_result(
    name: &str,
    principal: &crate::access::iam::AccessPrincipal,
    decision: &crate::access::iam::AccessDecision,
) -> serde_json::Value {
    serde_json::json!({
        "content": [{
            "type": "text",
            "text": format!(
                "Permission denied for tool '{name}': {} (principal {}, permission {}). \
                 The daemon owner can adjust this principal's IAM grant under Access.",
                decision.reason, principal.id, decision.permission,
            ),
        }],
        "isError": true,
    })
}

/// Protocol revisions the stateless HTTP `/mcp` endpoint fully implements,
/// newest first. A revision is listed only when every MUST that applies to a
/// stateless, tools-only POST server is actually implemented here: 2025-03-26
/// is deliberately absent (it makes JSON-RPC batching mandatory, and this
/// endpoint parses single-object bodies only), and newer revisions stay off
/// until their mandatory surface (list cache metadata, `server/discover`,
/// header routing) lands. The stdio transport negotiates separately via rmcp.
pub(crate) const SUPPORTED_MCP_PROTOCOL_VERSIONS: [&str; 2] = ["2025-06-18", "2024-11-05"];

/// Command-log bookkeeping for one `tools/call` (see `command_log.rs`).
/// Inert — no argument copy, no queueing — when the command log is off or
/// the caller is a supervised session.
struct McpCallLogEntry<'a> {
    root: Option<std::path::PathBuf>,
    principal: &'a str,
    session: Option<&'a str>,
    tool: &'a str,
    args: Option<serde_json::Value>,
    started: std::time::Instant,
}

impl<'a> McpCallLogEntry<'a> {
    fn start(
        principal: &'a str,
        session: Option<&'a str>,
        tool: &'a str,
        args: &serde_json::Value,
    ) -> Self {
        // A supervised session's tool calls are already in its own session
        // log; recording them here would rotate the rest of the log away.
        let root = if session.is_some() {
            None
        } else {
            crate::command_log::default_root()
        };
        let args = root.as_ref().map(|_| args.clone());
        Self {
            root,
            principal,
            session,
            tool,
            args,
            started: std::time::Instant::now(),
        }
    }

    fn record(&self, outcome: crate::command_log::McpCallOutcome<'_>) {
        if let (Some(root), Some(args)) = (&self.root, &self.args) {
            crate::command_log::record_mcp_call(
                root,
                &crate::command_log::McpCall {
                    principal: self.principal,
                    session: self.session,
                    tool: self.tool,
                    args,
                    elapsed: self.started.elapsed(),
                },
                outcome,
            );
        }
    }

    fn denied(&self, result: &serde_json::Value) {
        self.record(crate::command_log::McpCallOutcome::Denied(result));
    }

    fn finish(&self, outcome: &Result<serde_json::Value, McpHttpError>) {
        self.record(match outcome {
            Ok(result) => crate::command_log::McpCallOutcome::Result(result),
            Err(error) => crate::command_log::McpCallOutcome::Error(&error.message),
        });
    }
}

/// Spec version negotiation for `initialize`: echo the client's requested
/// revision when this endpoint implements it; otherwise answer with the
/// newest implemented revision and let the client decide whether to proceed.
/// A missing or malformed `protocolVersion` also gets the newest — tolerant
/// reads beat guessing a caller's era wrong.
pub(crate) fn negotiated_mcp_protocol_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|req| {
            SUPPORTED_MCP_PROTOCOL_VERSIONS
                .iter()
                .find(|v| **v == req)
                .copied()
        })
        .unwrap_or(SUPPORTED_MCP_PROTOCOL_VERSIONS[0])
}

fn http_client_supports_tasks(request: &McpHttpRequest) -> bool {
    if request.method != "initialize" {
        return false;
    }
    request
        .params
        .as_ref()
        .and_then(|params| params.get("capabilities"))
        .cloned()
        .and_then(|caps| serde_json::from_value::<rmcp::model::ClientCapabilities>(caps).ok())
        .is_some_and(|caps| caps.supports_tasks())
}

fn http_task_session_header(header_text: &str) -> Result<Option<&str>, &'static str> {
    let mut values = http_header_values(header_text, "mcp-session-id");
    let id = values.next();
    if values.next().is_some()
        || id.is_some_and(|id| {
            id.is_empty()
                || id.len() > HTTP_TASK_SESSION_ID_MAX_BYTES
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && byte != b',')
        })
    {
        return Err("Mcp-Session-Id must be one nonempty session identifier");
    }
    Ok(id)
}

/// Validate before allocating or resolving any Tasks state. An initialize
/// notification cannot receive the minted id, and an already-sessionful
/// initialize must not allocate a second store or change its negotiation.
fn http_task_session_admission<'a>(
    request: &McpHttpRequest,
    header_text: &'a str,
) -> Result<Option<&'a str>, &'static str> {
    let id = http_task_session_header(header_text)?;
    if request.method == "initialize" {
        if id.is_some() {
            return Err("initialize must not carry Mcp-Session-Id");
        }
        if http_client_supports_tasks(request)
            && !request
                .id
                .as_ref()
                .is_some_and(|id| id.is_string() || id.is_i64() || id.is_u64())
        {
            return Err("Tasks initialize requires a string or integer request id");
        }
    }
    Ok(id)
}

fn mcp_error_data_to_http(error: rmcp::ErrorData) -> McpHttpError {
    McpHttpError {
        code: i64::from(error.code.0),
        message: error.message.into_owned(),
    }
}

fn serialize_call_tool_response(response: rmcp::model::CallToolResponse) -> serde_json::Value {
    let serialized = match response {
        rmcp::model::CallToolResponse::Complete(result) => serde_json::to_value(result),
        rmcp::model::CallToolResponse::InputRequired(result) => serde_json::to_value(result),
        rmcp::model::CallToolResponse::Task(result) => serde_json::to_value(result),
        _ => {
            return serde_json::json!({
                "content": [{
                    "type": "text",
                    "text": "Unsupported MCP tool response variant",
                }],
                "isError": true,
            });
        }
    };
    serialized.unwrap_or_else(|error| {
        serde_json::json!({
            "content": [{
                "type": "text",
                "text": format!("Failed to serialize MCP tool response: {error}"),
            }],
            "isError": true,
        })
    })
}

fn remote_task_permission_error(
    principal: &crate::access::iam::AccessPrincipal,
    decision: &crate::access::iam::AccessDecision,
) -> McpHttpError {
    McpHttpError {
        code: -32603,
        message: format!(
            "Permission denied for remote task operation: {} (principal {}, permission {}). \
             The daemon owner can adjust this principal's IAM grant under Access.",
            decision.reason, principal.id, decision.permission,
        ),
    }
}

/// Parse one wire body into its JSON-RPC request, or into the
/// `-32700` response the wire expects for malformed JSON. The POST
/// handler parses ONCE and shares the request between the SSE
/// decision and dispatch — a second decode of a body near the route
/// cap would double the heaviest per-POST cost for every client
/// whose `Accept` admits an event stream.
pub(crate) fn parse_mcp_http_request(body: &str) -> Result<McpHttpRequest, McpHttpOutcome> {
    serde_json::from_str(body).map_err(|e| {
        McpHttpOutcome::Response(McpHttpResponse {
            jsonrpc: "2.0".into(),
            id: None,
            result: None,
            error: Some(McpHttpError {
                code: -32700,
                message: format!("Parse error: {}", e),
            }),
        })
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_mcp_parsed_request(
    request: McpHttpRequest,
    server: &crate::mcp::IntendantServer,
    session_id: Option<&str>,
    codex_managed_context: Option<bool>,
    tool_profile: Option<&str>,
    access: &HttpAccessContext,
    task_session: Option<&HttpTaskSession>,
    // The session identity the token binding itself named (never a bare
    // query echo) — see `mcp_gate_session`. Feeds actor attribution and
    // the daemon-side serve status lines.
    gate_session: Option<String>,
    bus: &EventBus,
) -> McpHttpOutcome {
    // JSON-RPC notifications have no `id` and expect no response body.
    // The MCP Streamable HTTP spec requires 202 Accepted for these.
    let is_notification = request.id.is_none();

    let result = match request.method.as_str() {
        "initialize" => {
            // Daemon-side ground truth, immediately: the supervised
            // session's client reached this endpoint. The backend's own
            // echo of the same fact only arrives at a turn boundary.
            if let Some(sid) = gate_session.as_deref() {
                note_supervised_mcp_serve(bus, sid, McpServeMilestone::Initialize);
            }
            let requested = request
                .params
                .as_ref()
                .and_then(|params| params.get("protocolVersion"))
                .and_then(serde_json::Value::as_str);
            let mut capabilities = serde_json::json!({ "tools": {} });
            if task_session.is_some() {
                capabilities["extensions"] = serde_json::json!({
                    rmcp::model::TASKS_EXTENSION_ID: {}
                });
            }
            Ok(serde_json::json!({
                "protocolVersion": negotiated_mcp_protocol_version(requested),
                "capabilities": capabilities,
                "serverInfo": {
                    "name": "intendant",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }))
        }
        "notifications/initialized"
        | "notifications/cancelled"
        | "notifications/progress"
        | "notifications/roots/list_changed" => {
            // All notification methods: acknowledge and return 202.
            return McpHttpOutcome::Accepted;
        }
        "tools/list" => {
            let mut listed = server
                .list_tools_json_for_session(session_id, codex_managed_context, tool_profile)
                .await;
            filter_mcp_tools_by_access(&mut listed, access);
            if let Some(sid) = gate_session.as_deref() {
                let served = listed
                    .get("tools")
                    .and_then(serde_json::Value::as_array)
                    .map(|tools| tools.len())
                    .unwrap_or(0);
                note_supervised_mcp_serve(bus, sid, McpServeMilestone::ToolsServed(served));
            }
            Ok(listed)
        }
        "tools/call" => {
            let params = request.params.unwrap_or_default();
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            let call_log =
                McpCallLogEntry::start(&access.principal.id, gate_session.as_deref(), name, &args);
            // Facade meta-tools authorize as the RESOLVED command's
            // operation (resolve-before-authorize); a parse failure
            // authorizes at the read floor and surfaces from dispatch,
            // where the rewind-only pressure gate is applied first.
            let decision = match crate::mcp::facade_gate_operation(name, &args) {
                Some(op) => access.decision(op),
                None => access.decision(crate::mcp::mcp_tool_operation(name)),
            };
            if !decision.allowed {
                let denied = mcp_permission_denied_result(name, &access.principal, &decision);
                call_log.denied(&denied);
                return McpHttpOutcome::Response(McpHttpResponse {
                    jsonrpc: "2.0".into(),
                    id: request.id,
                    result: Some(denied),
                    error: None,
                });
            }
            if server.macos_browser_workspace_request(name, &args).await {
                for operation in [
                    crate::peer::access_policy::PeerOperation::DisplayView,
                    crate::peer::access_policy::PeerOperation::DisplayInput,
                ] {
                    let extra = access.decision(operation);
                    if !extra.allowed {
                        let denied = mcp_permission_denied_result(name, &access.principal, &extra);
                        call_log.denied(&denied);
                        return McpHttpOutcome::Response(McpHttpResponse {
                            jsonrpc: "2.0".into(),
                            id: request.id,
                            result: Some(denied),
                            error: None,
                        });
                    }
                }
            }
            let caller = crate::mcp::ToolCaller::from_gate(&access.principal, gate_session.clone())
                .with_fs_scope(access.fs_scope());
            let task_start = task_session.and_then(|_| {
                (name == "remote_command")
                    .then(|| {
                        serde_json::from_value::<crate::mcp::RemoteCommandParams>(args.clone()).ok()
                    })
                    .flatten()
                    .filter(|params| {
                        matches!(params, crate::mcp::RemoteCommandParams::Start { .. })
                    })
            });
            let outcome = if let (Some(task_session), Some(params)) = (task_session, task_start) {
                if let Some(preflight) = server
                    .remote_command_task_preflight(session_id, codex_managed_context)
                    .await
                {
                    Ok(serde_json::to_value(preflight).unwrap_or_default())
                } else {
                    match server.remote_command_context_for_actor(&caller.actor).await {
                        Ok((remote_caller, project_root)) => match task_session
                            .tasks()
                            .start_as(params, remote_caller, project_root)
                            .await
                        {
                            Ok(response) => Ok(serialize_call_tool_response(response)),
                            Err(error) => Err(mcp_error_data_to_http(error)),
                        },
                        Err(error) => Ok(serde_json::to_value(
                            rmcp::model::CallToolResult::success(vec![
                                rmcp::model::ContentBlock::text(
                                    serde_json::json!({"ok": false, "error": error}).to_string(),
                                ),
                            ]),
                        )
                        .unwrap_or_default()),
                    }
                }
            } else {
                match server
                    .call_tool_by_name_as_caller(
                        name,
                        args,
                        session_id,
                        codex_managed_context,
                        caller,
                    )
                    .await
                {
                    Ok(result) => Ok(serde_json::to_value(result).unwrap_or_else(|e| {
                        serde_json::json!({
                            "content": [{
                                "type": "text",
                                "text": format!("Failed to serialize MCP tool result: {}", e),
                            }],
                            "isError": true,
                        })
                    })),
                    Err(e) => Err(McpHttpError {
                        code: -32603,
                        message: e,
                    }),
                }
            };
            call_log.finish(&outcome);
            outcome
        }
        "tasks/get" => (|| -> Result<serde_json::Value, McpHttpError> {
            let task_session = task_session.ok_or_else(|| McpHttpError {
                code: -32601,
                message: "Method not found: tasks/get".to_string(),
            })?;
            let decision = access.decision(crate::mcp::mcp_tool_operation("remote_command"));
            if !decision.allowed {
                return Err(remote_task_permission_error(&access.principal, &decision));
            }
            let params = serde_json::from_value::<rmcp::model::GetTaskParams>(
                request.params.unwrap_or_default(),
            )
            .map_err(|error| McpHttpError {
                code: -32602,
                message: error.to_string(),
            })?;
            task_session
                .tasks()
                .get(&params.task_id)
                .map(rmcp::model::GetTaskResult::new)
                .map(|result| serde_json::to_value(result).unwrap_or_default())
                .map_err(mcp_error_data_to_http)
        })(),
        "tasks/update" => (|| -> Result<serde_json::Value, McpHttpError> {
            let task_session = task_session.ok_or_else(|| McpHttpError {
                code: -32601,
                message: "Method not found: tasks/update".to_string(),
            })?;
            let decision = access.decision(crate::mcp::mcp_tool_operation("remote_command"));
            if !decision.allowed {
                return Err(remote_task_permission_error(&access.principal, &decision));
            }
            let params = serde_json::from_value::<rmcp::model::UpdateTaskParams>(
                request.params.unwrap_or_default(),
            )
            .map_err(|error| McpHttpError {
                code: -32602,
                message: error.to_string(),
            })?;
            task_session
                .tasks()
                .update(&params.task_id, params.input_responses)
                .map(|()| {
                    serde_json::to_value(rmcp::model::TaskAckResult::new()).unwrap_or_default()
                })
                .map_err(mcp_error_data_to_http)
        })(),
        "tasks/cancel" => (|| -> Result<serde_json::Value, McpHttpError> {
            let task_session = task_session.ok_or_else(|| McpHttpError {
                code: -32601,
                message: "Method not found: tasks/cancel".to_string(),
            })?;
            let decision = access.decision(crate::mcp::mcp_tool_operation("remote_command"));
            if !decision.allowed {
                return Err(remote_task_permission_error(&access.principal, &decision));
            }
            let params = serde_json::from_value::<rmcp::model::CancelTaskParams>(
                request.params.unwrap_or_default(),
            )
            .map_err(|error| McpHttpError {
                code: -32602,
                message: error.to_string(),
            })?;
            task_session
                .tasks()
                .cancel(&params.task_id)
                .map(|()| {
                    serde_json::to_value(rmcp::model::TaskAckResult::new()).unwrap_or_default()
                })
                .map_err(mcp_error_data_to_http)
        })(),
        other => {
            // Unknown notification (no id): accept silently per spec.
            if is_notification {
                return McpHttpOutcome::Accepted;
            }
            Err(McpHttpError {
                code: -32601,
                message: format!("Method not found: {}", other),
            })
        }
    };

    // Move, don't clone: tool results can carry multi-MB payloads (fs
    // reads run under a 16 MB cap) and the original is dropped here anyway.
    let (result, error) = match result {
        Ok(value) => (Some(value), None),
        Err(error) => (None, Some(error)),
    };
    McpHttpOutcome::Response(McpHttpResponse {
        jsonrpc: "2.0".into(),
        id: request.id,
        result,
        error,
    })
}

// Which verbs stream is not this gate's call: `crate::mcp` classifies
// its held-POST tools (`mcp_held_post_tool`) beside its other per-tool
// gates, and this file only carries the SSE mechanics.
const MCP_SSE_KEEPALIVE_SECS: u64 = 15;
/// A progress token is a correlation handle (spec: string or integer),
/// not a payload: reflecting it in every keepalive means an unbounded
/// one would amplify a near-cap request into ~1 GiB over a 900 s ask
/// (review: bound before reflecting). Oversized or non-scalar tokens
/// downgrade to comment keepalives.
const MCP_SSE_PROGRESS_TOKEN_MAX_BYTES: usize = 256;
/// A keepalive write that cannot make progress within this window means
/// the client stopped reading: stop writing (the verb still runs to its
/// own lifecycle) instead of letting a blocked `write_all` starve the
/// select loop that polls the call future.
const MCP_SSE_WRITE_TIMEOUT_SECS: u64 = 10;

/// RFC 9110 Accept negotiation, narrowed to the one question asked:
/// does this header accept `text/event-stream` with a non-zero
/// quality? A bare substring check would treat `text/event-stream;q=0`
/// — an explicit rejection — as acceptance (review).
fn accepts_event_stream(accept: &str) -> bool {
    accept.split(',').any(|range| {
        let mut parts = range.split(';');
        let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        if media != "text/event-stream" {
            return false;
        }
        for param in parts {
            let param = param.trim().to_ascii_lowercase();
            if let Some(q) = param.strip_prefix("q=") {
                return q.trim().parse::<f32>().map(|q| q > 0.0).unwrap_or(false);
            }
        }
        true
    })
}

/// The per-request SSE decision for one parsed `POST /mcp` request —
/// the caller's single decode, shared with dispatch (MCP Streamable
/// HTTP, 2026-07-28 shape: the server may answer any POST as an
/// event stream). Streams only when the client accepts
/// `text/event-stream`, the message is a `tools/call` REQUEST (an id —
/// notifications take their 202), and the named (or facade-resolved)
/// tool is a held-POST verb. Argument VALUES are never parsed here —
/// facade resolution is argv-only, the same pre-auth cost class as the
/// gate.
struct McpSsePlan {
    /// The client's `_meta.progressToken`, when it sent one: keepalives
    /// ride as `notifications/progress` events. Without it they ride as
    /// SSE comment lines (progress notifications require the token).
    progress_token: Option<serde_json::Value>,
}

fn mcp_sse_plan(header_text: &str, request: &McpHttpRequest) -> Option<McpSsePlan> {
    // `Accept` is list-valued and may legally arrive split across
    // repeated field lines; fold every line (the parser is an ANY over
    // comma-separated ranges, so per-line ANY equals the joined list).
    let accepts_sse = http_header_values(header_text, "accept").any(accepts_event_stream);
    if !accepts_sse {
        return None;
    }
    if request.id.as_ref().is_none_or(|id| id.is_null()) {
        return None;
    }
    if request.method != "tools/call" {
        return None;
    }
    let params = request.params.as_ref()?;
    let name = params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !crate::mcp::mcp_held_post_tool(name) {
        static NULL_ARGS: serde_json::Value = serde_json::Value::Null;
        let args = params.get("arguments").unwrap_or(&NULL_ARGS);
        let tool = crate::mcp::facade_resolved_tool(name, args)?;
        if !crate::mcp::mcp_held_post_tool(tool) {
            return None;
        }
    }
    let progress_token = params
        .get("_meta")
        .and_then(|meta| meta.get("progressToken"))
        .filter(|token| match token {
            serde_json::Value::Number(_) => true,
            serde_json::Value::String(s) => s.len() <= MCP_SSE_PROGRESS_TOKEN_MAX_BYTES,
            _ => false,
        })
        .cloned();
    Some(McpSsePlan { progress_token })
}

/// The SSE response head. `X-Accel-Buffering: no` orders nginx-family
/// reverse proxies not to buffer the stream — a proxy that holds the
/// 15 s frames until the request completes recreates exactly the idle
/// silence the stream exists to prevent.
fn sse_response_head(mcp_cors: &str) -> String {
    HttpResponse::new("200 OK")
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("X-Accel-Buffering", "no")
        .header_segment(mcp_cors)
        .header("Connection", "close")
        .into_string()
}

/// One SSE event frame. Compact JSON carries no raw newlines, but data
/// lines split defensively — a newline inside a data payload would
/// otherwise break the frame grammar.
fn sse_frame(event: &str, data: &str) -> String {
    let mut out = format!("event: {event}\n");
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    out
}

/// A spec-shaped `notifications/progress` keepalive (progress counts
/// ticks; no total — the held verbs have none).
fn sse_progress_frame(token: &serde_json::Value, ticks: u64) -> String {
    let notification = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": token, "progress": ticks },
    });
    sse_frame("message", &notification.to_string())
}

// Parameter count rides until a request-context bundle collapses the
// shared per-connection arguments (open cleanup; not load-bearing).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_mcp_post(
    mut stream: DemuxStream,
    body_text: String,
    header_text: &str,
    request_line: &str,
    peer_connection_identity: Option<PeerConnectionIdentity>,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    is_tls: bool,
    tls_client_cert_present: bool,
    tls_client_cert_fingerprint: Option<String>,
    peer_addr: std::net::SocketAddr,
    bus: EventBus,
    // True on the dedicated session-MCP ingress: only session-scoped
    // tokens bind; every other rung (peer, process token, browser, mTLS,
    // tokenless loopback) is refused at the access edge.
    session_token_only: bool,
) {
    // MCP Streamable HTTP endpoint.
    //
    // rmcp expects:
    //   - Requests (has `id`):   200 OK + Content-Type: application/json
    //   - Notifications (no `id`): 202 Accepted + empty body
    //   - GET for SSE stream:    405 Method Not Allowed (we don't support SSE push)
    //   - DELETE for session:    negotiated Tasks cleanup; otherwise 405
    use tokio::io::AsyncWriteExt;
    if let Some(ref mcp) = mcp_server {
        let mcp_cors = mcp_cors_header_segment(header_text, is_tls);
        // Bind the request to an access principal before
        // touching the body. Loopback reachability or a
        // shared token alone no longer authorizes the
        // tool surface — see `mcp_http_access_context`.
        let cert_dir = crate::access::backend::select_backend().cert_dir();
        let mcp_access = match if session_token_only {
            session_only_mcp_access_context(&cert_dir, header_text)
        } else {
            mcp_http_access_context(
                &cert_dir,
                peer_connection_identity.as_ref(),
                tls_client_cert_fingerprint.as_deref(),
                tls_client_cert_present,
                is_tls,
                peer_addr,
                header_text,
            )
        } {
            Ok(access) => access,
            Err((status, message)) => {
                let reason = match status {
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    _ => "Error",
                };
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": serde_json::Value::Null,
                    "error": { "code": -32600, "message": message },
                })
                .to_string();
                let response = HttpResponse::with_content(
                    format!("{status} {reason}"),
                    "application/json",
                    body,
                )
                .header_segment(&mcp_cors)
                .header("Cache-Control", "no-cache")
                .header("Connection", "close")
                .into_string();
                let _ = stream.write_all(response.as_bytes()).await;
                finalize_http_stream(&mut stream).await;
                return;
            }
        };
        let (mcp_session_id, codex_managed_context, tool_profile) =
            mcp_context_from_request_line(request_line);
        // Per-request SSE (Streamable HTTP): a held-POST verb whose
        // client accepts an event stream answers as one — keepalives
        // (progress notifications when the request carried a token)
        // every 15 s defeat client/proxy idle timeouts, then the final
        // JSON-RPC response closes the stream. Everything else keeps
        // the plain-JSON leg below. Authorization is unchanged: the
        // per-tool decision still runs inside the dispatch, and a
        // denial simply arrives as the stream's only message. The body
        // is decoded exactly once — the SSE decision and dispatch
        // share the parse.
        let mut response_task_session_id: Option<String> = None;
        let outcome = match parse_mcp_http_request(&body_text) {
            Err(outcome) => outcome,
            Ok(request) => {
                let gate_session = mcp_gate_session(header_text);
                let presented_task_session_id =
                    match http_task_session_admission(&request, header_text) {
                        Ok(id) => id,
                        Err(message) => {
                            let response = HttpResponse::with_content(
                                "400 Bad Request",
                                "application/json",
                                serde_json::json!({
                                    "jsonrpc": "2.0", "id": request.id,
                                    "error": { "code": -32600, "message": message },
                                })
                                .to_string(),
                            )
                            .header_segment(&mcp_cors)
                            .header("Connection", "close")
                            .into_string();
                            let _ = stream.write_all(response.as_bytes()).await;
                            finalize_http_stream(&mut stream).await;
                            return;
                        }
                    };
                // Read-only/revoked callers may keep ordinary initialization, but
                // must not allocate globally counted Tasks state or advertise it.
                let task_session = if http_client_supports_tasks(&request)
                    && authorize_http_tasks(&mcp_access).is_ok()
                {
                    match create_http_task_session(&mcp_access, gate_session.as_deref()) {
                        Ok(session) => {
                            response_task_session_id = Some(session.id().to_string());
                            Some(session)
                        }
                        Err(message) => {
                            let response = HttpResponse::with_content(
                                "503 Service Unavailable",
                                "application/json",
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": request.id,
                                    "error": { "code": -32603, "message": message },
                                })
                                .to_string(),
                            )
                            .header_segment(&mcp_cors)
                            .header("Cache-Control", "no-cache")
                            .header("Connection", "close")
                            .into_string();
                            let _ = stream.write_all(response.as_bytes()).await;
                            finalize_http_stream(&mut stream).await;
                            return;
                        }
                    }
                } else if let Some(session_id) = presented_task_session_id {
                    match resolve_http_task_session(
                        session_id,
                        &mcp_access,
                        gate_session.as_deref(),
                    ) {
                        Ok(Some(session)) => {
                            response_task_session_id = Some(session.id().to_string());
                            Some(session)
                        }
                        Err(message) => {
                            let response = HttpResponse::with_content(
                                "403 Forbidden",
                                "application/json",
                                serde_json::json!({
                                    "jsonrpc": "2.0", "id": request.id,
                                    "error": { "code": -32603, "message": message },
                                })
                                .to_string(),
                            )
                            .header_segment(&mcp_cors)
                            .header("Cache-Control", "no-cache")
                            .header("Connection", "close")
                            .into_string();
                            let _ = stream.write_all(response.as_bytes()).await;
                            finalize_http_stream(&mut stream).await;
                            return;
                        }
                        Ok(None) => {
                            let response = HttpResponse::with_content(
                                "404 Not Found",
                                "application/json",
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": request.id,
                                    "error": { "code": -32600, "message": "MCP session not found" },
                                })
                                .to_string(),
                            )
                            .header_segment(&mcp_cors)
                            .header("Cache-Control", "no-cache")
                            .header("Connection", "close")
                            .into_string();
                            let _ = stream.write_all(response.as_bytes()).await;
                            finalize_http_stream(&mut stream).await;
                            return;
                        }
                    }
                } else {
                    None
                };
                if let Some(plan) = mcp_sse_plan(header_text, &request) {
                    let call = handle_mcp_parsed_request(
                        request,
                        mcp,
                        mcp_session_id.as_deref(),
                        codex_managed_context,
                        tool_profile.as_deref(),
                        &mcp_access,
                        task_session.as_ref(),
                        gate_session.clone(),
                        &bus,
                    );
                    tokio::pin!(call);
                    // Establish the stream. Flushed, not just written:
                    // over TLS a completed write can leave ciphertext
                    // buffered, and the whole point of the stream is
                    // 15 s of guaranteed WIRE activity. If the head
                    // cannot be written — the client or a proxy reset
                    // between delivering the POST and reading the
                    // response — the accepted call still runs to its
                    // own completion below: plain-POST semantics never
                    // let a disconnect cancel a held verb, so only the
                    // writing is skipped.
                    let head = sse_response_head(&mcp_cors);
                    let mut client_gone = stream.write_all(head.as_bytes()).await.is_err()
                        || stream.flush().await.is_err();
                    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(
                        MCP_SSE_KEEPALIVE_SECS,
                    ));
                    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    keepalive.tick().await; // consume the immediate first tick
                    let mut ticks = 0u64;
                    let outcome = loop {
                        tokio::select! {
                            outcome = &mut call => break outcome,
                            _ = keepalive.tick(), if !client_gone => {
                                ticks += 1;
                                let frame = match &plan.progress_token {
                                    Some(token) => sse_progress_frame(token, ticks),
                                    None => ": keepalive\n\n".to_string(),
                                };
                                // Flush each frame (wire activity, not
                                // buffer activity), and bound the
                                // write: a client that stopped reading
                                // must not park this loop on a blocked
                                // write_all — that would stop polling
                                // the call future itself (review).
                                let wrote = tokio::time::timeout(
                                    std::time::Duration::from_secs(MCP_SSE_WRITE_TIMEOUT_SECS),
                                    async {
                                        stream.write_all(frame.as_bytes()).await?;
                                        stream.flush().await
                                    },
                                )
                                .await;
                                if !matches!(wrote, Ok(Ok(()))) {
                                    // The client hung up (or stopped
                                    // reading). The verb still runs to
                                    // completion — plain-POST
                                    // semantics, where a disconnect is
                                    // only ever noticed at the final
                                    // write — so an in-flight ask
                                    // keeps its own lifecycle; we just
                                    // stop writing.
                                    client_gone = true;
                                }
                            }
                        }
                    };
                    if client_gone {
                        // The peer already failed a bounded write, so
                        // the graceful finalizer must not run: its
                        // unbounded flush + shutdown would push into
                        // the same backpressure (rustls can still hold
                        // ciphertext from the cancelled write) and
                        // park this task long after the verb finished.
                        // Dropping the stream closes the socket
                        // without the courtesy flush the peer stopped
                        // reading anyway.
                        return;
                    }
                    let final_frame = match outcome {
                        McpHttpOutcome::Response(resp) => {
                            sse_frame("message", &serde_json::to_string(&resp).unwrap_or_default())
                        }
                        // Unreachable for a planned tools/call request
                        // (notifications never plan); close the stream
                        // bare.
                        McpHttpOutcome::Accepted => String::new(),
                    };
                    let _ = stream.write_all(final_frame.as_bytes()).await;
                    let _ = stream.flush().await;
                    finalize_http_stream(&mut stream).await;
                    return;
                }
                handle_mcp_parsed_request(
                    request,
                    mcp,
                    mcp_session_id.as_deref(),
                    codex_managed_context,
                    tool_profile.as_deref(),
                    &mcp_access,
                    task_session.as_ref(),
                    gate_session,
                    &bus,
                )
                .await
            }
        };
        // Keep-alive opt-in (response leg): both shapes are self-framing
        // (Content-Length), and dispatch consumed the body under the /mcp
        // row's cap. Managed Codex/CC backends call /mcp once per tool
        // call — closing here made every call pay a fresh TCP (+TLS)
        // handshake, exactly the cost keep-alive removed elsewhere.
        let reuse = stream.exchange_reusable();
        let http_response = match outcome {
            McpHttpOutcome::Response(resp) => {
                let json = serde_json::to_string(&resp).unwrap_or_default();
                let mut response = HttpResponse::with_content("200 OK", "application/json", json)
                    .header_segment(&mcp_cors);
                if let Some(session_id) = response_task_session_id.as_deref() {
                    response = response.header("Mcp-Session-Id", session_id);
                }
                response.connection_reuse(reuse).into_string()
            }
            McpHttpOutcome::Accepted => {
                let mut response = HttpResponse::new("202 Accepted")
                    .header_segment(&mcp_cors)
                    .header("Content-Length", "0");
                if let Some(session_id) = response_task_session_id.as_deref() {
                    response = response.header("Mcp-Session-Id", session_id);
                }
                response.connection_reuse(reuse).into_string()
            }
        };
        let write_ok = stream.write_all(http_response.as_bytes()).await.is_ok();
        if reuse && write_ok {
            stream.park().await;
            return;
        }
    } else {
        let err =
            r#"{"jsonrpc":"2.0","error":{"code":-32603,"message":"MCP server not available"}}"#;
        let http = HttpResponse::with_content("503 Service Unavailable", "application/json", err)
            .into_string();
        let _ = stream.write_all(http.as_bytes()).await;
    }
    finalize_http_stream(&mut stream).await;
}

#[allow(
    clippy::too_many_arguments,
    reason = "stream cleanup reuses the POST authentication inputs; request-context bundling is separate cleanup"
)]
pub(crate) async fn handle_mcp_stream(
    mut stream: DemuxStream,
    header_text: &str,
    req_method: &str,
    peer_connection_identity: Option<PeerConnectionIdentity>,
    is_tls: bool,
    tls_client_cert_present: bool,
    tls_client_cert_fingerprint: Option<String>,
    peer_addr: std::net::SocketAddr,
    session_token_only: bool,
) {
    use tokio::io::AsyncWriteExt;
    let mcp_cors = mcp_cors_header_segment(header_text, is_tls);

    // GET remains unsupported: Tasks are polled through POST tasks/get, and
    // this endpoint still offers no server-push SSE stream.
    if req_method != "DELETE" || !http_header_present(header_text, "mcp-session-id") {
        let reuse = stream.exchange_reusable();
        let http = HttpResponse::new("405 Method Not Allowed")
            .header_segment(&mcp_cors)
            .header("Content-Length", "0")
            .connection_reuse(reuse)
            .into_string();
        let write_ok = stream.write_all(http.as_bytes()).await.is_ok();
        if reuse && write_ok {
            stream.park().await;
        } else {
            finalize_http_stream(&mut stream).await;
        }
        return;
    }

    // DELETE is meaningful only for a negotiated Tasks session. Re-run the
    // same authentication ladder as POST before looking up the opaque session
    // id; possession of Mcp-Session-Id alone is never authority.
    let cert_dir = crate::access::backend::select_backend().cert_dir();
    let access = match if session_token_only {
        session_only_mcp_access_context(&cert_dir, header_text)
    } else {
        mcp_http_access_context(
            &cert_dir,
            peer_connection_identity.as_ref(),
            tls_client_cert_fingerprint.as_deref(),
            tls_client_cert_present,
            is_tls,
            peer_addr,
            header_text,
        )
    } {
        Ok(access) => access,
        Err((status, message)) => {
            let reason = match status {
                401 => "Unauthorized",
                403 => "Forbidden",
                _ => "Error",
            };
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": serde_json::Value::Null,
                "error": { "code": -32600, "message": message },
            })
            .to_string();
            let response =
                HttpResponse::with_content(format!("{status} {reason}"), "application/json", body)
                    .header_segment(&mcp_cors)
                    .header("Cache-Control", "no-cache")
                    .header("Connection", "close")
                    .into_string();
            let _ = stream.write_all(response.as_bytes()).await;
            finalize_http_stream(&mut stream).await;
            return;
        }
    };

    let session_id = match http_task_session_header(header_text) {
        Ok(Some(id)) => id,
        Ok(None) => unreachable!("stateless DELETE returned above"),
        Err(message) => {
            let response = HttpResponse::with_content(
                "400 Bad Request",
                "application/json",
                serde_json::json!({
                    "jsonrpc": "2.0", "id": null,
                    "error": { "code": -32600, "message": message },
                })
                .to_string(),
            )
            .header_segment(&mcp_cors)
            .header("Connection", "close")
            .into_string();
            let _ = stream.write_all(response.as_bytes()).await;
            finalize_http_stream(&mut stream).await;
            return;
        }
    };
    let closed = match close_http_task_session(
        session_id,
        &access,
        mcp_gate_session(header_text).as_deref(),
    )
    .await
    {
        Ok(closed) => closed,
        Err(message) => {
            let response = HttpResponse::with_content(
                "403 Forbidden",
                "application/json",
                serde_json::json!({"jsonrpc":"2.0", "id":null,
                    "error":{"code":-32603,"message":message}})
                .to_string(),
            )
            .header_segment(&mcp_cors)
            .header("Connection", "close")
            .into_string();
            let _ = stream.write_all(response.as_bytes()).await;
            finalize_http_stream(&mut stream).await;
            return;
        }
    };
    let response = if closed {
        HttpResponse::new("202 Accepted")
            .header_segment(&mcp_cors)
            .header("Content-Length", "0")
            .header("Connection", "close")
            .into_string()
    } else {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": serde_json::Value::Null,
            "error": { "code": -32600, "message": "MCP session not found" },
        })
        .to_string();
        HttpResponse::with_content("404 Not Found", "application/json", body)
            .header_segment(&mcp_cors)
            .header("Cache-Control", "no-cache")
            .header("Connection", "close")
            .into_string()
    };
    let _ = stream.write_all(response.as_bytes()).await;
    finalize_http_stream(&mut stream).await;
}

/// The session-MCP ingress access ladder: exactly one rung. A
/// session-scoped token binds that agent session; everything else — peer
/// identity, the shared process token, browser origins, mTLS
/// certificates, tokenless loopback — is refused by name. This single
/// rung is what keeps the dedicated listener sound OUTSIDE the sandbox's
/// loopback guard: nothing reachable through it exceeds the calling
/// session's own gate-resolved authority, so a prompt-injected shell
/// gains nothing its session's tool loop does not already have.
pub(crate) fn session_only_mcp_access_context(
    cert_dir: &std::path::Path,
    header_text: &str,
) -> Result<HttpAccessContext, (u16, String)> {
    let (binding, epoch) = mcp_request_token_authentication(header_text);
    match binding {
        McpTokenBinding::Session(session_id) => {
            mcp_agent_session_context(cert_dir, &session_id, "http", true)
                .map(|access| stamp_mcp_registration(access, epoch))
        }
        McpTokenBinding::Invalid => Err((
            401,
            "invalid mcp_token; use the URL Intendant injected (INTENDANT_MCP_URL)".to_string(),
        )),
        McpTokenBinding::Process | McpTokenBinding::Missing => Err((
            403,
            "this listener serves session-scoped MCP tokens only — call with your \
             injected INTENDANT_MCP_URL, or use the daemon's main gateway port"
                .to_string(),
        )),
    }
}

/// Bind a `POST /mcp` request to an access principal, the same way the
/// dashboard HTTP APIs and federation surfaces bind theirs. Resolution
/// order:
///
/// 1. **Peer daemons** (mTLS peer identity) keep their profile-scoped
///    principal.
/// 2. **MCP token holders**: a session-derived token authenticates that
///    supervised agent session; the shared per-process token is
///    root-equivalent possession (its `session_id`, when present, still
///    scopes the request so owner grants apply). Both consult local IAM for
///    an `agent_session` binding (exact session id, then the `"*"`
///    wildcard). A known binding whose grant lapsed — expired or revoked —
///    binds the scoped principal and is denied by the evaluator (the
///    browser-cert pattern); only sessions with *no* binding at all fall
///    back to the default transport-trusted principal. An
///    explicit-but-wrong MCP token fails loud.
/// 3. **Browser pages**: requests carrying browser origin markers must come
///    from this daemon's own origin (or the app bundle scheme) and then
///    bind exactly like any dashboard HTTP request (mTLS certificate
///    principal or trusted-local root). Foreign origins are refused —
///    the same posture as the rest of `/api/*`.
/// 4. **mTLS client certificates** bind to their IAM principal.
/// 5. **Tokenless loopback** processes bind to the `local_process`
///    principal — root-compatible by default so bare `intendant ctl` keeps
///    working on a plain local daemon, scopeable/revocable via a local IAM
///    grant (a lapsed grant denies; it does not restore the default). Once
///    the owner has ever scoped agent sessions, this default fails closed
///    instead (a scoped agent must not escape its grant by shedding its
///    token — not even after its grant expires or is revoked), until an
///    explicit `local_process` grant states what bare loopback callers
///    get. Tokenless non-loopback requests are refused.
pub(crate) fn mcp_http_access_context(
    cert_dir: &std::path::Path,
    identity: Option<&PeerConnectionIdentity>,
    tls_client_cert_fingerprint: Option<&str>,
    tls_client_cert_present: bool,
    is_tls: bool,
    peer_addr: std::net::SocketAddr,
    header_text: &str,
) -> Result<HttpAccessContext, (u16, String)> {
    let loopback_admitted = crate::loopback_token::loopback_token_presented(header_text);
    let dashboard_equivalent_context = || {
        http_access_context(
            cert_dir,
            identity,
            tls_client_cert_fingerprint,
            tls_client_cert_present,
            is_tls,
            loopback_admitted,
        )
        .map_err(|message| (500u16, message))
    };
    if identity.is_some() {
        return dashboard_equivalent_context();
    }
    let transport = if is_tls { "https" } else { "http" };
    let load_state =
        || load_local_iam_state_for_request(cert_dir).map_err(|message| (500u16, message));
    let (binding, epoch) = mcp_request_token_authentication(header_text);
    match binding {
        McpTokenBinding::Invalid => Err((
            401,
            "invalid mcp_token; use the URL Intendant injected (INTENDANT_MCP_URL)".to_string(),
        )),
        McpTokenBinding::Session(session_id) => {
            mcp_agent_session_context(cert_dir, &session_id, transport, true)
                .map(|access| stamp_mcp_registration(access, epoch))
        }
        McpTokenBinding::Process => {
            let request_line = header_text.lines().next().unwrap_or("");
            let (session_id, _, _) = mcp_context_from_request_line(request_line);
            let Some(session_id) = session_id else {
                return Ok(HttpAccessContext {
                    principal: crate::access::iam::AccessPrincipal::mcp_token_holder(transport),
                    iam_state: None,
                    peer_filesystem: None,
                });
            };
            mcp_agent_session_context(cert_dir, &session_id, transport, false)
        }
        McpTokenBinding::Missing => {
            if has_browser_origin_headers(header_text) {
                let origin_allowed = extract_origin_header(header_text)
                    .map(|origin| is_own_or_app_origin(&origin, is_tls, header_text))
                    .unwrap_or(false);
                if !origin_allowed {
                    return Err((
                        403,
                        "cross-origin /mcp requests are refused; only pages served by this \
                         daemon (or its app bundle) may call /mcp without an mcp_token"
                            .to_string(),
                    ));
                }
                return dashboard_equivalent_context();
            }
            if tls_client_cert_fingerprint.is_some() {
                return dashboard_equivalent_context();
            }
            if !client_ip_is_loopback(peer_addr.ip()) {
                return Err((
                    401,
                    "mcp_token required: tokenless /mcp is only served to loopback clients"
                        .to_string(),
                ));
            }
            // The mcp_token-less loopback tail mints `local_process` —
            // owner posture. Like every owner-posture surface, it now
            // requires the per-boot loopback admission token; transport
            // reachability alone stopped being a credential when the
            // token shipped.
            if !loopback_admitted {
                return Err((401, crate::loopback_token::refusal_error_message()));
            }
            if let Some(state) = load_state()? {
                if let Some(principal) =
                    crate::access::iam::principal_for_loopback_mcp(&state, transport)
                {
                    return Ok(HttpAccessContext {
                        principal,
                        iam_state: Some(state),
                        peer_filesystem: None,
                    });
                }
                // A lapsed local_process grant binds and is denied by the
                // evaluator; it never restores the open default.
                if let Some(principal) =
                    crate::access::iam::principal_for_loopback_mcp_any_status(&state, transport)
                {
                    return Ok(HttpAccessContext {
                        principal,
                        iam_state: Some(state),
                        peer_filesystem: None,
                    });
                }
                if crate::access::iam::agent_session_scoping_present(&state) {
                    return Err((
                        401,
                        "agent sessions are scoped on this daemon, so tokenless loopback \
                         /mcp is disabled; call with your injected INTENDANT_MCP_URL, or \
                         create a local_process IAM grant to state what bare loopback \
                         callers may do"
                            .to_string(),
                    ));
                }
            }
            Ok(HttpAccessContext {
                principal: crate::access::iam::AccessPrincipal::local_loopback_mcp_default(
                    transport,
                ),
                iam_state: None,
                peer_filesystem: None,
            })
        }
    }
}

/// Resolve a supervised agent session's `/mcp` access context: an active
/// `agent_session` binding scopes it; a known-but-lapsed binding (expired
/// or revoked grant) still binds the scoped principal so the evaluator
/// denies with the real reason — expiry or revocation must never return an
/// agent to implicit root; only a session with no binding at all gets the
/// default transport-trusted principal.
pub(crate) fn mcp_agent_session_context(
    cert_dir: &std::path::Path,
    session_id: &str,
    transport: &str,
    authenticated: bool,
) -> Result<HttpAccessContext, (u16, String)> {
    if let Some(state) =
        load_local_iam_state_for_request(cert_dir).map_err(|message| (500u16, message))?
    {
        if let Some(principal) =
            crate::access::iam::principal_for_agent_session(&state, session_id, transport)
        {
            return Ok(HttpAccessContext {
                principal,
                iam_state: Some(state),
                peer_filesystem: None,
            });
        }
        if let Some(principal) = crate::access::iam::principal_for_agent_session_any_status(
            &state, session_id, transport,
        ) {
            return Ok(HttpAccessContext {
                principal,
                iam_state: Some(state),
                peer_filesystem: None,
            });
        }
    }
    Ok(HttpAccessContext {
        principal: crate::access::iam::AccessPrincipal::supervised_agent_session_default(
            session_id,
            transport,
            authenticated,
        ),
        iam_state: None,
        peer_filesystem: None,
    })
}
