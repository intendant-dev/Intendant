//! Direct MCP tool invocation on a peer's gateway: one stateless
//! JSON-RPC `tools/call` POST to the peer's `/mcp` endpoint,
//! authenticated with the exact mTLS identity, pins, and bearer the
//! federation transport uses (retained on the handle — see
//! [`PeerHandle::transport_credentials`]).
//!
//! This is the trust architecture working as designed: the caller
//! presents its daemon identity, and the *peer's* IAM — its `/mcp`
//! gate binds the client cert to the profile granted to this daemon
//! and evaluates each tool's `PeerOperation` against it — is the only
//! authority over what happens on the peer. Tool-level denials come
//! back as `isError` tool results with diagnostic text, not transport
//! failures.
//!
//! The peer's `/mcp` needs no `initialize` handshake, session, or SSE
//! stream: each POST is a self-contained JSON-RPC exchange, which is
//! why request/response computer use (screenshot in, actions out)
//! works over it without any WebRTC plumbing.

use super::card::{AgentCard, McpTransportKind, TransportSpec};
use super::handle::PeerHandle;
use super::transport::intendant::{PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE};
use super::transport::ws_url_to_http_base;
use std::time::Duration;

/// Ceiling for one peer tool round-trip. Generous because
/// `execute_cu_actions` legitimately carries `wait` actions and
/// post-action screenshot settling; connection-level failures surface
/// long before this fires.
const PEER_MCP_TIMEOUT: Duration = Duration::from_secs(120);

/// One image content part from a peer tool reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerImageContent {
    /// MIME type as advertised by the peer (`image/png` in practice).
    pub media_type: String,
    /// Base64-encoded image bytes, unmodified.
    pub data: String,
}

/// One parsed `tools/call` reply from a peer's `/mcp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerToolReply {
    /// The text content parts joined with newlines: metadata JSON,
    /// per-action status lines, or the diagnostic when `is_error`.
    pub text: String,
    /// Image content parts in reply order (screenshots).
    pub images: Vec<PeerImageContent>,
    /// The MCP `isError` flag: the peer handled the call and reports a
    /// tool-level failure — e.g. its IAM profile denied the operation.
    pub is_error: bool,
}

/// Derive the peer's `/mcp` endpoint from its Agent Card.
///
/// Prefers an explicitly advertised streamable-HTTP MCP transport;
/// otherwise derives from the first native WebSocket transport, since
/// the gateway that serves `/ws` serves `/mcp` on the same origin.
/// Cards list transports in preference order, and operator `via_urls`
/// overrides are already folded into the snapshot by the actor.
pub fn mcp_endpoint(card: &AgentCard) -> Option<String> {
    for spec in &card.transports {
        if let TransportSpec::Mcp {
            url,
            transport: McpTransportKind::StreamableHttp,
        } = spec
        {
            return Some(url.clone());
        }
    }
    for spec in &card.transports {
        if let TransportSpec::IntendantWs { url, .. } = spec {
            return Some(format!("{}/mcp", ws_url_to_http_base(url)));
        }
    }
    None
}

/// Invoke one MCP tool on the peer's gateway and parse the reply.
///
/// Transport/protocol problems (unreachable, TLS, bad envelope,
/// JSON-RPC error object) are `Err`; a delivered tool result — even a
/// peer-side denial — is `Ok` so callers can surface the peer's own
/// diagnostic text verbatim.
pub async fn call_peer_mcp_tool(
    handle: &PeerHandle,
    tool: &str,
    arguments: serde_json::Value,
) -> Result<PeerToolReply, String> {
    let card = handle.card_snapshot();
    let endpoint = mcp_endpoint(&card).ok_or_else(|| {
        format!(
            "peer {} advertises no transport a /mcp endpoint can be derived from",
            handle.id().0
        )
    })?;
    let creds = handle.transport_credentials();
    // Shared with the transport's card fetch: one pooled client per
    // credentials bundle, so a CU loop's dozens of tool calls reuse the
    // TCP+TLS connection instead of a fresh handshake (and root-store
    // load) per call. The effective policy keeps this side-channel on
    // the same trust decision as the live link — for an identity-
    // attested peer the raw stored pin no longer matches what a
    // fleet-name endpoint presents.
    let client = creds
        .tls
        .http_client_for_policy(
            &creds.effective_tls_policy(),
            creds.client_identity.as_ref(),
        )
        .map_err(|e| format!("build peer http client: {e}"))?;
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    // The peer-client marker opts into fail-closed handling on the
    // gateway: an unresolvable client cert is a 403, never a silent
    // downgrade to the anonymous path.
    let mut request = client
        .post(&endpoint)
        .timeout(PEER_MCP_TIMEOUT)
        .header(PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE)
        .json(&body);
    if let Some(token) = &creds.bearer_token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("POST {endpoint}: {e}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| format!("read {endpoint} response: {e}"))?;
    if !status.is_success() {
        return Err(format!("peer /mcp returned HTTP {status}: {text}"));
    }
    let envelope: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("peer /mcp returned invalid JSON-RPC: {e}"))?;
    parse_tool_reply(&envelope)
}

/// Split a JSON-RPC `tools/call` envelope into text, images, and the
/// tool-level error flag.
fn parse_tool_reply(envelope: &serde_json::Value) -> Result<PeerToolReply, String> {
    if let Some(error) = envelope.get("error") {
        let code = error.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
        let message = error
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        return Err(format!("peer /mcp error {code}: {message}"));
    }
    let result = envelope
        .get("result")
        .ok_or_else(|| "peer /mcp reply carries neither result nor error".to_string())?;
    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut texts: Vec<&str> = Vec::new();
    let mut images = Vec::new();
    for item in result
        .get("content")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        match item.get("type").and_then(|v| v.as_str()) {
            Some("text") => {
                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                    texts.push(text);
                }
            }
            Some("image") => {
                if let Some(data) = item.get("data").and_then(|v| v.as_str()) {
                    images.push(PeerImageContent {
                        media_type: item
                            .get("mimeType")
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png")
                            .to_string(),
                        data: data.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(PeerToolReply {
        text: texts.join("\n"),
        images,
        is_error,
    })
}
