//! JSON-RPC wire vocabulary for the codex app-server pipe, pending-request
//! bookkeeping, and the inherited-MCP-server config suppression overrides.

use super::*;

#[derive(Serialize)]
pub(crate) struct JsonRpcRequest {
    pub(crate) jsonrpc: String,
    pub(crate) id: u64,
    pub(crate) method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) params: Option<serde_json::Value>,
}

#[derive(Serialize)]
pub(crate) struct JsonRpcNotification {
    pub(crate) jsonrpc: String,
    pub(crate) method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) params: Option<serde_json::Value>,
}

/// Response sent back to server-initiated requests (e.g. approval responses).
#[derive(Serialize)]
pub(crate) struct JsonRpcResponse {
    pub(crate) jsonrpc: String,
    pub(crate) id: u64,
    pub(crate) result: serde_json::Value,
}

#[derive(Serialize)]
pub(crate) struct JsonRpcErrorResponse {
    pub(crate) jsonrpc: String,
    pub(crate) id: u64,
    pub(crate) error: JsonRpcResponseError,
}

#[derive(Serialize)]
pub(crate) struct JsonRpcResponseError {
    pub(crate) code: i64,
    pub(crate) message: String,
}

/// Unified incoming message: can be a response, notification, or server request.
#[derive(Deserialize)]
pub(crate) struct JsonRpcMessage {
    pub(crate) id: Option<u64>,
    pub(crate) method: Option<String>,
    pub(crate) params: Option<serde_json::Value>,
    pub(crate) result: Option<serde_json::Value>,
    pub(crate) error: Option<JsonRpcError>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct JsonRpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
}

/// Decode an already-parsed JSON-RPC envelope by moving its five known
/// fields out of the object — the reader loop's second pass. Equivalent to
/// `serde_json::from_value::<JsonRpcMessage>` (which re-walks and rebuilds
/// the entire tree, including multi-hundred-KB `params`) but O(fields):
/// `None` exactly where the serde derive would error — a non-object
/// envelope, a non-u64 `id`, a non-string `method`, or a malformed `error`
/// object. `null` fields decode as absent, unknown fields are ignored, both
/// as under the derive.
pub(crate) fn decode_jsonrpc_message(raw: serde_json::Value) -> Option<JsonRpcMessage> {
    let serde_json::Value::Object(mut envelope) = raw else {
        return None;
    };
    let id = match envelope.remove("id") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(id)) => Some(id.as_u64()?),
        Some(_) => return None,
    };
    let method = match envelope.remove("method") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(method)) => Some(method),
        Some(_) => return None,
    };
    let error = match envelope.remove("error") {
        None | Some(serde_json::Value::Null) => None,
        Some(error) => Some(serde_json::from_value::<JsonRpcError>(error).ok()?),
    };
    Some(JsonRpcMessage {
        id,
        method,
        params: envelope.remove("params").filter(|v| !v.is_null()),
        result: envelope.remove("result").filter(|v| !v.is_null()),
        error,
    })
}

// ---------------------------------------------------------------------------
// Pending-request bookkeeping
// ---------------------------------------------------------------------------

/// Value resolved for a pending outbound request: either `Ok(result)` or a
/// stringified error.
pub(crate) type RequestResult = Result<serde_json::Value, String>;

pub(crate) type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<RequestResult>>>>;

/// Maps our synthetic `request_id` strings back to the JSON-RPC `id` from
/// server-initiated approval requests.
/// Stores the original request shape so resolve_approval can answer each
/// approval method with the correct protocol response.
pub(crate) type PendingApprovals = Arc<Mutex<HashMap<String, PendingApproval>>>;

#[derive(Debug, Clone)]
pub(crate) struct PendingApproval {
    pub(crate) jsonrpc_id: u64,
    pub(crate) method: String,
    pub(crate) params: serde_json::Value,
}

/// Active Codex turns keyed by native thread id. Codex can run multiple
/// threads through one app-server process, so one global active turn is not
/// enough once `/side` can start while the parent turn is still running.
pub(crate) type ActiveTurns = Arc<Mutex<HashMap<String, String>>>;

pub(crate) fn codex_mcp_server_names_from_home(home: &Path) -> Vec<String> {
    let Ok(config) = std::fs::read_to_string(home.join("config.toml")) else {
        return Vec::new();
    };
    codex_mcp_server_names_from_config_toml(&config)
}

pub(crate) fn codex_mcp_server_names_from_config_toml(config: &str) -> Vec<String> {
    let Ok(value) = config.parse::<toml::Value>() else {
        return Vec::new();
    };
    let Some(servers) = value.get("mcp_servers").and_then(|value| value.as_table()) else {
        return Vec::new();
    };

    let mut names: Vec<String> = servers
        .keys()
        .filter_map(|name| {
            let trimmed = name.trim();
            if trimmed.eq_ignore_ascii_case("intendant") {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .collect();
    names.sort();
    names
}

/// The `command` of a `[mcp_servers.intendant]` entry in the Codex home
/// config, when one exists. Such a stdio-shaped entry cannot coexist with
/// the per-session `-c mcp_servers.intendant.{type,url}` overrides: Codex
/// `-c` overrides deep-merge into the config table at every level (they
/// never replace it, proven against codex-cli 0.147.0), so the merged
/// entry keeps `command` beside `url` and Codex refuses the whole
/// configuration — surfaced as an opaque JSON-RPC -32600 ("url is not
/// supported for stdio") when the first thread starts. Callers detect the
/// collision before spawn and fail with the remedy instead.
pub(crate) fn codex_home_conflicting_intendant_stdio_command(home: &Path) -> Option<String> {
    let config = std::fs::read_to_string(home.join("config.toml")).ok()?;
    conflicting_intendant_stdio_command_from_config_toml(&config)
}

pub(crate) fn conflicting_intendant_stdio_command_from_config_toml(config: &str) -> Option<String> {
    let value = config.parse::<toml::Value>().ok()?;
    let command = value.get("mcp_servers")?.get("intendant")?.get("command")?;
    Some(
        command
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| command.to_string()),
    )
}

/// Sanitize a Codex `config.toml` carried into a lease-materialized
/// `CODEX_HOME`: `Some(rewritten)` with the stdio-shaped
/// `[mcp_servers.intendant]` entry dropped when the config declares one,
/// `None` (keep the original bytes) otherwise. The materialized home only
/// ever serves Intendant-spawned Codex processes, which define the
/// `intendant` server exclusively through per-session `-c` overrides — a
/// carried stdio entry would deep-merge with those and make every session
/// unstartable (see [`codex_home_conflicting_intendant_stdio_command`]).
pub(crate) fn sanitize_carried_codex_config(bytes: &[u8]) -> Option<Vec<u8>> {
    let config = std::str::from_utf8(bytes).ok()?;
    conflicting_intendant_stdio_command_from_config_toml(config)?;
    let mut value: toml::Value = config.parse().ok()?;
    value
        .get_mut("mcp_servers")?
        .as_table_mut()?
        .remove("intendant");
    toml::to_string(&value).ok().map(String::into_bytes)
}

pub(crate) fn codex_mcp_server_disable_override(server_names: &[String]) -> Option<String> {
    if server_names.is_empty() {
        return None;
    }
    let servers = server_names
        .iter()
        .map(|name| format!("{}={{enabled=false}}", codex_toml_inline_key(name)))
        .collect::<Vec<_>>()
        .join(",");
    Some(format!("mcp_servers={{{servers}}}"))
}

pub(crate) fn codex_inherited_config_suppression_overrides(
    codex_home: Option<&Path>,
    managed_context: bool,
    inherit_configured_mcp_servers: bool,
) -> Vec<String> {
    if !managed_context || inherit_configured_mcp_servers {
        return Vec::new();
    }

    // Plugins can contribute app/connector MCP servers. Intendant-managed
    // Codex starts with only Intendant MCP unless inheritance is explicit.
    let mut overrides = vec!["features.plugins=false".to_string()];
    let server_names = codex_home
        .map(codex_mcp_server_names_from_home)
        .unwrap_or_default();
    if let Some(disable_override) = codex_mcp_server_disable_override(&server_names) {
        overrides.push(disable_override);
    }
    overrides
}

pub(crate) fn codex_toml_inline_key(name: &str) -> String {
    if codex_mcp_server_name_can_be_toml_bare_key(name) {
        name.to_string()
    } else {
        toml::Value::String(name.to_string()).to_string()
    }
}

pub(crate) fn codex_mcp_server_name_can_be_toml_bare_key(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(crate) fn inherit_configured_codex_mcp_servers() -> bool {
    std::env::var(CODEX_INHERIT_MCP_SERVERS_ENV)
        .ok()
        .as_deref()
        .map(codex_inherit_mcp_servers_env_value)
        .unwrap_or(false)
}

pub(crate) fn codex_inherit_mcp_servers_env_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "inherit" | "all"
    )
}

// ---------------------------------------------------------------------------
// CodexAgent
// ---------------------------------------------------------------------------
