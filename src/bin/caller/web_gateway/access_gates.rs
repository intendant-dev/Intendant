//! Gateway access gates: session bearer-token minting + verification,
//! HTTP operation classification for IAM, and per-frame websocket control
//! authorization.

use super::*;

/// Client-visible upstream-failure text. Vendor error bodies and
/// reqwest's error `Display` (which embeds the request URL — the Gemini
/// auth-token URL carries the API key as a query parameter) must never
/// reach a response body unmasked, so every upstream-derived error
/// string in this module is formatted through here.
fn masked_upstream_error(context: &str, detail: impl std::fmt::Display) -> String {
    crate::provider::mask_api_keys(&format!("{context}: {detail}"))
}

/// Mint a short-lived vendor session token server-side so the browser
/// never handles (or stores) a long-lived API key.
pub(crate) async fn mint_session_token(provider: &str, model: &str) -> Result<String, String> {
    match provider {
        "openai" => {
            let api_key = crate::credential_leases::provider_api_key("OPENAI_API_KEY")
                .ok_or_else(|| "OPENAI_API_KEY not set on server".to_string())?;
            let body = serde_json::json!({
                "model": model,
            });
            let resp = reqwest::Client::new()
                .post("https://api.openai.com/v1/realtime/sessions")
                .header("Authorization", format!("Bearer {}", api_key))
                .json(&body)
                .send()
                .await
                .map_err(|e| masked_upstream_error("OpenAI request failed", e))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(masked_upstream_error(
                    &format!("OpenAI HTTP {status}"),
                    text,
                ));
            }
            let data: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| masked_upstream_error("OpenAI parse failed", e))?;
            // Response may have token at top level or nested under client_secret
            let token = data["client_secret"]["value"]
                .as_str()
                .or_else(|| data["value"].as_str())
                .ok_or_else(|| masked_upstream_error("No token in OpenAI response", &data))?;
            let expires_at = data["client_secret"]["expires_at"]
                .as_i64()
                .or_else(|| data["expires_at"].as_i64())
                .unwrap_or(0);
            Ok(serde_json::json!({
                "client_secret": { "value": token },
                "expires_at": expires_at
            })
            .to_string())
        }
        "gemini" => {
            let api_key = crate::credential_leases::provider_api_key("GEMINI_API_KEY")
                .ok_or_else(|| "GEMINI_API_KEY not set on server".to_string())?;
            let body = serde_json::json!({
                "uses": 1,
                "bidi_generate_content_setup": {
                    "model": format!("models/{}", model),
                    "generation_config": {
                        "response_modalities": ["AUDIO"],
                        "speech_config": {
                            "voice_config": {
                                "prebuilt_voice_config": {
                                    "voice_name": "Aoede"
                                }
                            }
                        }
                    }
                }
            });
            let url = format!(
                "https://generativelanguage.googleapis.com/v1alpha/auth_tokens?key={}",
                api_key
            );
            let resp = reqwest::Client::new()
                .post(&url)
                .json(&body)
                .send()
                .await
                .map_err(|e| masked_upstream_error("Gemini request failed", e))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(masked_upstream_error(
                    &format!("Gemini HTTP {status}"),
                    text,
                ));
            }
            let data: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| masked_upstream_error("Gemini parse failed", e))?;
            let token = data["name"]
                .as_str()
                .ok_or("No 'name' in Gemini response")?;
            Ok(serde_json::json!({ "token": token }).to_string())
        }
        _ => Err(format!("Unknown provider: {}", provider)),
    }
}

// Browser-facing external replay is a live UI bootstrap, not an archival export.
// Keep it bounded; native rollout files and session search remain the audit source.

/// True for HTTP requests that hit the federation REST surface:
/// `/api/peers*`, `/api/coordinator/*`, `/api/sessions`, and
/// `/api/worktrees`. These
/// are the endpoints the bearer-token enforcement layer protects
/// when `[server.auth] bearer_token` is set. Discovery
/// (`/.well-known/agent-card.json`), browser bootstrap (`/config`,
/// `/`, `/static/*`), and `/ws` are exempt — see
/// `spawn_web_gateway::inbound_bearer_token` docs for why.
pub(crate) fn is_federation_path(request_line: &str) -> bool {
    let (_, path, _) = parse_request_target(request_line);
    path_is_or_under(path, "/api/peers")
        || path.starts_with("/api/coordinator/")
        || path_is_or_under(path, "/api/sessions")
        || path_is_or_under(path, "/api/worktrees")
}

pub(crate) fn dashboard_http_operation(
    req_method: &str,
    req_path: &str,
) -> Option<crate::peer::access_policy::PeerOperation> {
    // Pure table lookup: every dispatched route is declared in
    // gateway_routes::ROUTES with its IAM operation, and an undeclared
    // (method, path) is not a route — nothing to gate. (The hand-written
    // match this function used to be lived and died with the route-table
    // migration; the invariants in gateway_routes.rs hold in its place.)
    match crate::gateway_routes::classify(req_method, req_path) {
        crate::gateway_routes::TableClassification::Matched(op) => op,
        crate::gateway_routes::TableClassification::NoMatch => None,
    }
}

/// IAM classification for the small legacy non-table read surface. These
/// handlers predate `gateway_routes::ROUTES`; keeping their classification in
/// one explicit residue prevents unknown/revoked mTLS certificates from
/// bypassing the table gate while they are migrated.
pub(crate) fn legacy_protected_http_operation(
    path: &str,
) -> Option<crate::peer::access_policy::PeerOperation> {
    use crate::peer::access_policy::PeerOperation;

    if path.starts_with("/recordings/") || path == "/recordings" {
        Some(PeerOperation::RuntimeControl)
    } else if path.starts_with("/frames/") || path == "/debug" {
        Some(PeerOperation::SessionInspect)
    } else if path == "/config" {
        // The dashboard needs ICE/TURN configuration before its realtime
        // surfaces can boot. Every usable builtin human role carries
        // presence.read; role:none and narrower scoped grants do not.
        Some(PeerOperation::PresenceRead)
    } else {
        None
    }
}

pub(crate) fn http_access_forbidden_response(
    access: &HttpAccessContext,
    decision: crate::access::iam::AccessDecision,
) -> String {
    json_response(
        "403 Forbidden",
        serde_json::json!({
            "error": "principal does not allow this operation",
            "principal": access.principal.as_value(),
            "permission": decision.permission,
            "reason": decision.reason,
        })
        .to_string(),
    )
}

pub(crate) fn is_public_connect_bootstrap_path(request_line: &str) -> bool {
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return false;
    };
    let path = path.split('?').next().unwrap_or(path);
    method == "GET" && matches!(path, "/connect/bootstrap" | "/connect/status")
}

pub(crate) fn is_connect_dashboard_signaling_path(path: &str) -> bool {
    matches!(
        path,
        "/connect/dashboard/offer" | "/connect/dashboard/ice" | "/connect/dashboard/close"
    )
}

/// Dashboard authority outside a direct loopback browser connection always
/// needs a verified client identity.
/// TLS encryption, a bearer copied from the daemon page, and an
/// `intendant://` Origin are transport/CSRF properties, not an IAM anchor.
/// The local/debug exception requires five facts the daemon can verify:
/// the public gateway listener accepted the connection directly, its socket
/// peer is loopback, its Host authority is loopback, it carries no
/// reverse-proxy provenance headers, and it presents the daemon's per-boot
/// loopback admission token (`loopback_token.rs`) — transport facts alone
/// stopped minting owner posture when the token shipped: TCP loopback is
/// not uid-scoped, and on Linux/Windows even sandboxed shells can reach
/// the port. A proxy or reachability-relay dial-back
/// cannot inherit root merely because its last hop terminates on loopback.
pub(crate) fn remote_dashboard_client_auth_missing(
    gateway_ingress: GatewayIngress,
    peer_addr: std::net::SocketAddr,
    header_text: &str,
    tls_client_cert_fingerprint: Option<&str>,
    peer_identity: Option<&PeerConnectionIdentity>,
) -> bool {
    !(direct_loopback_dashboard_request(gateway_ingress, peer_addr, header_text)
        && crate::loopback_token::loopback_token_presented(header_text))
        && tls_client_cert_fingerprint
            .map(str::trim)
            .is_none_or(str::is_empty)
        && peer_identity.is_none()
}

/// THE cleartext-loopback admission predicate — deliberately the single
/// copy of this logic (ratified transport ruling, 2026-07-20), consulted
/// by BOTH the listener's strict-TLS 426 peek and the HTTP dispatch
/// mTLS/remote-auth gate. A cleartext connection on a TLS-posture daemon
/// is admitted only when it is host-local AND credentialed:
///
/// - `Direct` ingress admits the `/mcp` token carve-out (supervised
///   backends' bootstrap URLs, which cannot do custom-CA HTTPS) and —
///   the ruling's widening — any loopback request presenting the
///   per-boot loopback admission token: CLI-class owner clients (`ctl`,
///   rigs) stay cleartext-with-token until the credential-custody
///   migration gives them TLS client identity, at which point
///   ctl-over-HTTPS arrives with actual payoff.
/// - `SessionMcp` ingress stays exactly the `/mcp` carve-out — its own
///   single-rung session-token ladder governs past transport, and the
///   owner token must never widen that listener.
/// - Reachability-relay ingress admits nothing.
///
/// Browser-originated requests never qualify (origin markers excluded):
/// browsers keep the 426 on cleartext and keep the printed https URL.
pub(crate) fn cleartext_loopback_admitted(
    gateway_ingress: GatewayIngress,
    peer_addr: std::net::SocketAddr,
    is_tls: bool,
    header_text: &str,
) -> bool {
    let mcp_carveout = is_loopback_cleartext_mcp_request(peer_addr, is_tls, header_text);
    match gateway_ingress {
        GatewayIngress::Direct => {
            mcp_carveout
                || (!is_tls
                    && client_ip_is_loopback(peer_addr.ip())
                    && !has_browser_origin_headers(header_text)
                    && crate::loopback_token::loopback_token_presented(header_text))
        }
        GatewayIngress::SessionMcp => mcp_carveout,
        GatewayIngress::ReachabilityRelay => false,
    }
}

/// True when this request sits on the direct-loopback transport lane but
/// did not present the per-boot admission token: the caller is local, so
/// the refusal should be the named, actionable token error
/// ([`crate::loopback_token::refusal_error_message`]) rather than the
/// generic remote-certificate error.
pub(crate) fn direct_loopback_missing_admission_token(
    gateway_ingress: GatewayIngress,
    peer_addr: std::net::SocketAddr,
    header_text: &str,
) -> bool {
    direct_loopback_dashboard_request(gateway_ingress, peer_addr, header_text)
        && !crate::loopback_token::loopback_token_presented(header_text)
}

fn direct_loopback_dashboard_request(
    gateway_ingress: GatewayIngress,
    peer_addr: std::net::SocketAddr,
    header_text: &str,
) -> bool {
    if gateway_ingress != GatewayIngress::Direct {
        return false;
    }
    // A dual-stack wildcard listener reports a 127.0.0.1 client as
    // ::ffff:127.0.0.1 on several platforms. Canonicalize before the
    // loopback check so the trusted-local lane matches the actual network
    // boundary rather than the listener's address-family representation.
    if !client_ip_is_loopback(peer_addr.ip()) || has_reverse_proxy_provenance(header_text) {
        return false;
    }
    let Some(authority) = extract_host_header(header_text) else {
        return false;
    };
    // Parse as an authority, then reject every URL component a legal Host
    // header cannot carry. This avoids treating `localhost/path` or
    // `user@localhost` as a local authority.
    let Ok(url) = url::Url::parse(&format!("http://{}", authority.trim())) else {
        return false;
    };
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => client_ip_is_loopback(ip.into()),
        Some(url::Host::Ipv6(ip)) => client_ip_is_loopback(ip.into()),
        None => false,
    }
}

pub(crate) fn has_reverse_proxy_provenance(header_text: &str) -> bool {
    header_text.lines().skip(1).any(|line| {
        let Some((name, _)) = line.split_once(':') else {
            return false;
        };
        let name = name.trim().to_ascii_lowercase();
        matches!(name.as_str(), "forwarded" | "via" | "x-real-ip")
            || name.starts_with("x-forwarded-")
    })
}

/// Public, authority-free bytes a remote browser may fetch before it has an
/// enrolled client identity: daemon-served application code and the public
/// agent card. Dynamic `/config` is intentionally excluded (it can contain
/// ICE/TURN configuration) and every state/action route stays behind IAM.
pub(crate) fn is_public_dashboard_shell_or_asset(method: &str, path: &str) -> bool {
    matches!(method, "GET" | "HEAD")
        && (matches!(path, "/" | "/index.html" | "/app" | "/access")
            || path == "/.well-known/agent-card.json"
            || embedded_static_asset(path).is_some())
}

/// The complete authority-free HTTP carve-out for a remote client that has
/// no verified certificate/peer identity. Keep this explicit and test-pinned:
/// bootstrap/status are inert discovery bytes, while all signaling mutations,
/// dynamic config, debug/media reads, source-viewer fallthroughs, and state or
/// action APIs still require an authenticated anchor.
pub(crate) fn allows_remote_certless_http(request_line: &str, method: &str, path: &str) -> bool {
    is_public_peer_access_request_path(request_line)
        || is_public_org_grant_path(request_line)
        || is_public_connect_bootstrap_path(request_line)
        || is_public_codex_cloud_enroll_path(request_line)
        || is_public_github_manifest_callback_path(request_line)
        || is_public_dashboard_shell_or_asset(method, path)
}

pub(crate) fn peer_identity_allows_ws_control(
    identity: Option<&PeerConnectionIdentity>,
    ctrl: &ControlMsg,
    bus: &EventBus,
) -> bool {
    if matches!(ctrl, ControlMsg::HostedCertificateWitness { .. }) {
        if identity.is_some() {
            return true;
        }
        bus.send(AppEvent::PresenceLog {
            message:
                "[ws] denied hosted certificate witness without an authenticated peer identity"
                    .to_string(),
            level: Some(LogLevel::Warn),
            turn: None,
        });
        return false;
    }
    let Some(identity) = identity else {
        return true;
    };
    // The dashboard-control tunnel is multi-capability; its signaling relay
    // opens for any profile that can use something inside it, and every
    // method/frame is then individually authorized on this same identity.
    if matches!(ctrl, ControlMsg::PeerDashboardControlSignal { .. }) {
        if crate::peer::access_policy::profile_allows_dashboard_control_tunnel(&identity.profile) {
            return true;
        }
        bus.send(AppEvent::PresenceLog {
            message: format!(
                "[ws] denied peer dashboard-control signaling from {}: profile={} allows no tunnel capability",
                identity.label, identity.profile,
            ),
            level: Some(LogLevel::Warn),
            turn: None,
        });
        return false;
    }
    let op = crate::peer::access_policy::control_msg_operation(ctrl);
    let decision = crate::access::iam::evaluate_principal_operation(
        &peer_identity_access_principal(identity, "peer-ws"),
        op,
    );
    if decision.allowed {
        return true;
    }
    bus.send(AppEvent::PresenceLog {
        message: format!(
            "[ws] denied peer control frame from {}: profile={} permission={} reason={}",
            identity.label, identity.profile, decision.permission, decision.reason,
        ),
        level: Some(LogLevel::Warn),
        turn: None,
    });
    false
}

/// Map a typed `/ws` frame to the `PeerOperation` it exercises — the
/// `/ws` lookup into the shared [`access_policy::FRAME_LANES`] declaration
/// (the tunnel's `dashboard_control_frame_operation` reads the same table),
/// so the same IAM grant answers the same way whichever transport a client
/// speaks — parity by construction. `None` means the frame carries no
/// blanket authority of its own here; each table row's `note` says why.
pub(crate) fn ws_frame_operation(
    frame_type: &str,
) -> Option<crate::peer::access_policy::PeerOperation> {
    crate::peer::access_policy::frame_operation(
        crate::peer::access_policy::FrameLane::Ws,
        frame_type,
    )
}

/// Per-frame IAM gate for the direct `/ws` path. Returns `true` when the
/// frame was denied and fully handled — a denial frame has been sent (plus
/// the pane-visible `terminal_error` shape for terminal frames) and a
/// once-per-frame-type warning logged — so the caller drops the frame.
/// Root-equivalent grants (the trusted-local dashboard and explicitly
/// enrolled direct-mTLS root principals) short-circuit to allow inside the
/// evaluator. Scoped grants revalidate their backing IAM or peer identity
/// record through stat-fingerprint caches on every frame, so revocation is
/// live without reparsing unchanged files at keystroke/audio-frame rates.
pub(crate) fn deny_ws_frame_if_unauthorized(
    grant: &crate::dashboard_control::DashboardControlGrant,
    json: &serde_json::Value,
    direct_tx: &mpsc::UnboundedSender<String>,
    bus: &EventBus,
    logged_denials: &mut std::collections::HashSet<String>,
) -> bool {
    let Some(frame_type) = json.get("t").and_then(|v| v.as_str()) else {
        if !grant.is_hosted_lease() || grant.hosted_ws_frame_allowed(json) {
            return false;
        }
        let denied = serde_json::json!({
            "t": "ws_denied",
            "frame": "untyped",
            "permission": "hosted.frame",
            "reason": "control action is outside the hosted lease projection",
        });
        let _ = direct_tx.send(denied.to_string());
        return true;
    };
    if grant.is_hosted_lease() && !grant.hosted_ws_frame_allowed(json) {
        let denied = serde_json::json!({
            "t": "ws_denied",
            "frame": frame_type,
            "permission": "hosted.frame",
            "reason": "frame or concrete action is outside the hosted lease projection",
        });
        let _ = direct_tx.send(denied.to_string());
        if logged_denials.insert(frame_type.to_string()) {
            bus.send(AppEvent::PresenceLog {
                message: format!("[ws] denied unclassified hosted frame {frame_type}"),
                level: Some(LogLevel::Warn),
                turn: None,
            });
        }
        return true;
    }
    let Some(op) = ws_frame_operation(frame_type) else {
        return false;
    };
    let mut decision = grant.access_decision(op);
    if frame_type == "set_diagnostics_visual_marker" && !grant.has_owner_dashboard_authority() {
        decision.allowed = false;
        decision.reason = "owner dashboard authority is required for this frame".to_string();
    }
    if decision.allowed {
        return false;
    }
    if frame_type.starts_with("terminal_") {
        let err = serde_json::json!({
            "t": "terminal_error",
            "host_id": json.get("host_id").and_then(|v| v.as_str()).unwrap_or("local"),
            "terminal_id": json.get("terminal_id").and_then(|v| v.as_str()).unwrap_or(""),
            "error": format!("not allowed: {}", decision.reason),
        });
        let _ = direct_tx.send(err.to_string());
    }
    let denied = serde_json::json!({
        "t": "ws_denied",
        "frame": frame_type,
        "permission": decision.permission,
        "reason": decision.reason,
    });
    let _ = direct_tx.send(denied.to_string());
    if logged_denials.insert(frame_type.to_string()) {
        bus.send(AppEvent::PresenceLog {
            message: format!(
                "[ws] denied {frame_type} frame for {}: permission={} reason={}",
                grant.wire_kind(),
                decision.permission,
                decision.reason,
            ),
            level: Some(LogLevel::Warn),
            turn: None,
        });
    }
    true
}

/// Grant-lane twin of `peer_identity_allows_ws_control` for the ControlMsg
/// fall-through on the direct `/ws` path: peer connections keep their
/// identity-based gate (which already ran in the preceding match guard),
/// every other connection answers to its dashboard-control grant through
/// the same ControlMsg→operation table the peer lane uses.
pub(crate) fn ws_grant_allows_control(
    grant: &crate::dashboard_control::DashboardControlGrant,
    peer_identity: Option<&PeerConnectionIdentity>,
    ctrl: &ControlMsg,
    bus: &EventBus,
) -> bool {
    if crate::access::access_policy::control_msg_requires_owner_dashboard(ctrl)
        && !grant.has_owner_dashboard_authority()
    {
        bus.send(AppEvent::PresenceLog {
            message: format!("[ws] denied {} owner-only control frame", grant.wire_kind(),),
            level: Some(LogLevel::Warn),
            turn: None,
        });
        return false;
    }
    if peer_identity.is_some() {
        return true;
    }
    // Relaying signaling to a connected peer delegates THIS daemon's peer
    // identity — the receiving peer authorizes the tunnel against its
    // grants for this daemon, not against the human grant that asked for
    // the relay. That delegation is its own named permission (peer.use),
    // never inferred from local capabilities.
    if matches!(
        ctrl,
        ControlMsg::PeerDashboardControlSignal { .. } | ControlMsg::PeerFileTransferSignal { .. }
    ) {
        let decision = grant.access_decision(crate::peer::access_policy::PeerOperation::PeerUse);
        if decision.allowed {
            return true;
        }
        bus.send(AppEvent::PresenceLog {
            message: format!(
                "[ws] denied {} peer signaling relay: permission={} reason={}",
                grant.wire_kind(),
                decision.permission,
                decision.reason,
            ),
            level: Some(LogLevel::Warn),
            turn: None,
        });
        return false;
    }
    let decision = grant.control_msg_access_decision(ctrl);
    if decision.allowed {
        return true;
    }
    bus.send(AppEvent::PresenceLog {
        message: format!(
            "[ws] denied {} control frame: permission={} reason={}",
            grant.wire_kind(),
            decision.permission,
            decision.reason,
        ),
        level: Some(LogLevel::Warn),
        turn: None,
    });
    false
}

/// Verify a WebSocket upgrade request carries the expected bearer
/// token. Browser WebSocket clients cannot natively set custom
/// headers on `WebSocket` opens, so this accepts the token in EITHER
/// an `Authorization: Bearer <token>` header (sent by
/// `IntendantWsTransport` from the daemon side) OR a `?token=...`
/// URL query parameter (sent by the browser dashboard). The dual
/// path is the standard pragmatic workaround for the browser
/// limitation.
///
/// Returns `Ok(())` when no token is required (no
/// `inbound_bearer_token` configured) or when the request presents
/// the matching token via either method. Returns `Err((401, body))`
/// otherwise — the caller writes a plain HTTP 401 response *before*
/// the WebSocket handshake and returns, so the rejected client never
/// sees a successful upgrade.
pub(crate) fn verify_bearer_for_ws(
    header_text: &str,
    expected_token: Option<&str>,
) -> Result<(), (u16, String)> {
    let Some(expected) = expected_token else {
        return Ok(());
    };

    // Try the Authorization header first (cheaper and the daemon-to-
    // daemon path uses it). On miss, fall back to the URL query.
    if verify_bearer_token(header_text, Some(expected)).is_ok() {
        return Ok(());
    }

    let request_line = header_text.lines().next().unwrap_or("");
    if extract_token_query_param(request_line).as_deref() == Some(expected) {
        return Ok(());
    }

    Err((
        401,
        serde_json::json!({
            "error": "missing or invalid bearer token (Authorization header or ?token=)"
        })
        .to_string(),
    ))
}

/// Verify a federation HTTP request carries the expected bearer
/// token in the `Authorization` header. Header name lookup is
/// case-insensitive per the HTTP spec; the `Bearer` scheme prefix
/// match accepts either case.
///
/// Returns `Ok(())` when no token is required (no
/// `inbound_bearer_token` configured) or when the request presents
/// the matching token. Returns `Err((401, body_json))` otherwise —
/// the caller writes that response and returns.
pub(crate) fn verify_bearer_token(
    header_text: &str,
    expected_token: Option<&str>,
) -> Result<(), (u16, String)> {
    let Some(expected) = expected_token else {
        return Ok(());
    };
    // The box-owner's per-boot loopback admission token satisfies any
    // bearer-gated lane (here and via `verify_bearer_for_ws`): the
    // dashboard reuses the shared `Authorization: Bearer` / `?token=`
    // channels for it, and owner possession is strictly stronger than
    // the federation bearer it would otherwise shadow.
    if crate::loopback_token::loopback_token_presented(header_text) {
        return Ok(());
    }
    let auth_header = header_text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("authorization") {
            Some(value.trim().to_string())
        } else {
            None
        }
    });
    let auth = match auth_header {
        Some(v) => v,
        None => {
            return Err((
                401,
                serde_json::json!({"error": "missing Authorization header"}).to_string(),
            ));
        }
    };
    let token = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "));
    let token = match token {
        Some(t) => t.trim(),
        None => {
            return Err((
                401,
                serde_json::json!({
                    "error": "Authorization header must use Bearer scheme"
                })
                .to_string(),
            ));
        }
    };
    if token == expected {
        Ok(())
    } else {
        Err((
            401,
            serde_json::json!({"error": "invalid bearer token"}).to_string(),
        ))
    }
}
