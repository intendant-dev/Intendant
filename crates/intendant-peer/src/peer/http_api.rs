//! Read-only dashboard-API fetches on a peer's gateway over the
//! federation HTTP lane: one authenticated GET against the same origin
//! that serves the peer's `/ws`, using the exact mTLS identity, pins,
//! and bearer the federation transport uses (the [`super::mcp_http`]
//! pattern — request/response, so it works over every link class the
//! control WS works over, including a reachability relay; no WebRTC
//! datachannel is involved).
//!
//! Authority stays entirely peer-side: the caller presents its daemon
//! identity and the *peer's* route IAM evaluates the profile it granted
//! that identity for the route's operation class (`GET /api/session/{id}`
//! is `SessionInspect`). A peer-side denial comes back as the peer's own
//! HTTP status + JSON error body, passed through verbatim so the
//! dashboard can surface the governing daemon's honest refusal.

use super::handle::PeerHandle;
use super::transport::intendant::{PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE};
use super::transport::ws_url_to_http_base;
use std::time::Duration;

/// Ceiling for one transcript-page round trip. Matches the dashboard's
/// peer-lane request budget; connection-level failures surface earlier.
const PEER_API_TIMEOUT: Duration = Duration::from_secs(30);

/// Ceiling on a fetched response body. A transcript page is bounded by
/// the peer's own `SESSION_DETAIL_ENTRY_LIMIT_MAX` page cap, but the
/// fetch must not trust the remote end to be well-behaved with this
/// daemon's memory.
const PEER_API_MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// One passed-through peer HTTP reply: the peer's own status and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerApiReply {
    pub status: u16,
    pub body: String,
}

/// Derive the peer's gateway HTTP origin from its Agent Card: the
/// gateway that serves `/ws` serves the dashboard API on the same
/// origin. Operator `via_urls` overrides are already folded into the
/// card snapshot by the actor.
fn gateway_http_base(card: &super::card::AgentCard) -> Option<String> {
    for spec in &card.transports {
        if let super::card::TransportSpec::IntendantWs { url, .. } = spec {
            return Some(ws_url_to_http_base(url));
        }
    }
    None
}

/// True when every byte is safe to splice into a URL path segment or
/// query value without encoding. Deliberately conservative — session
/// ids and backend source ids live well inside this set, and the peer's
/// own handler rejects unsafe ids anyway; refusing locally gives the
/// caller an honest error instead of a mangled URL.
fn url_safe(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Fetch one page of a peer session's transcript: authenticated
/// `GET {gateway}/api/session/{id}?source=&limit=&before=` with the
/// federation credentials. Returns the peer's status + body verbatim
/// (including peer-side 403/404 refusals); `Err` is reserved for
/// transport-level failures and local refusals.
pub async fn fetch_peer_session_detail(
    handle: &PeerHandle,
    session_id: &str,
    source: Option<&str>,
    limit: Option<u64>,
    before: Option<u64>,
) -> Result<PeerApiReply, String> {
    if !url_safe(session_id) {
        return Err(format!(
            "session id {session_id:?} contains characters outside the safe URL set"
        ));
    }
    if let Some(source) = source {
        if !url_safe(source) {
            return Err(format!(
                "source {source:?} contains characters outside the safe URL set"
            ));
        }
    }
    let card = handle.card_snapshot();
    let base = gateway_http_base(&card).ok_or_else(|| {
        format!(
            "peer {} advertises no transport a gateway HTTP origin can be derived from",
            handle.id().0
        )
    })?;
    let mut url = format!("{base}/api/session/{session_id}");
    let mut sep = '?';
    if let Some(source) = source {
        url.push(sep);
        url.push_str(&format!("source={source}"));
        sep = '&';
    }
    if let Some(limit) = limit {
        url.push(sep);
        url.push_str(&format!("limit={limit}"));
        sep = '&';
    }
    if let Some(before) = before {
        url.push(sep);
        url.push_str(&format!("before={before}"));
    }
    let creds = handle.transport_credentials();
    // Ride the live link's resolved verification policy (RC-B2): for an
    // identity-attested peer the raw stored pin no longer matches what a
    // fleet-name endpoint presents, so this side-channel shares the
    // transport's trust decision like `/mcp` and the witness fetch.
    let client = creds
        .tls
        .http_client_for_policy(
            &creds.effective_tls_policy(),
            creds.client_identity.as_ref(),
        )
        .map_err(|e| format!("build peer http client: {e}"))?;
    // The peer-client marker opts into fail-closed handling on the
    // gateway: an unresolvable client cert is a 403, never a silent
    // downgrade to the anonymous path.
    let mut request = client
        .get(&url)
        .timeout(PEER_API_TIMEOUT)
        .header(PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE);
    if let Some(token) = &creds.bearer_token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    let status = response.status().as_u16();
    let body = read_body_bounded(response, PEER_API_MAX_RESPONSE_BYTES)
        .await
        .map_err(|e| format!("read {url} response: {e}"))?;
    Ok(PeerApiReply { status, body })
}

/// Read exactly one pending QR over the existing peer's pinned mTLS
/// route. Neither browser-supplied URLs nor redirects are accepted, and
/// the response never enters the transcript or a transport diagnostic.
pub async fn collect_phone_offer(
    handle: &PeerHandle,
    target: &super::introduction::Introduction,
) -> Option<String> {
    let live = super::introduction::Introduction::from_connected(handle, &handle.snapshot())?;
    if live.address != target.address || live.peer_id != target.peer_id {
        return None;
    }
    let (origin, pin) = super::introduction::parse(&live.address).ok()??;
    let creds = handle.transport_credentials();
    let policy = creds.effective_tls_policy();
    if policy.pins.as_slice() != [super::transport::pinning::parse_fingerprint(pin).ok()?] {
        return None;
    }
    let config = creds
        .tls
        .client_config_for_policy(&policy, Some(creds.client_identity.as_ref()?))
        .ok()??;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .use_preconfigured_tls((*config).clone())
        .build()
        .ok()?;
    let mut request = client
        .post(format!("{origin}/api/access/phone/offer"))
        .header(PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE);
    if let Some(token) = &creds.bearer_token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    let body = read_body_bounded(response, 2048).await.ok()?;
    let envelope: serde_json::Value = serde_json::from_str(&body).ok()?;
    let qr = envelope.get("invitation")?.as_str()?;
    let offer: serde_json::Value = serde_json::from_str(qr).ok()?;
    (offer.get("sha256")?.as_str()? == pin && qr.len() <= 1024).then(|| qr.to_owned())
}

/// Read a response body with a hard byte ceiling — a misbehaving peer
/// must not be able to balloon this daemon's memory through one fetch.
async fn read_body_bounded(response: reqwest::Response, max: usize) -> Result<String, String> {
    use futures_util::StreamExt as _;
    let mut bytes: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if bytes.len().saturating_add(chunk.len()) > max {
            return Err(format!("response exceeds the {max}-byte ceiling"));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|e| format!("response is not UTF-8: {e}"))
}
