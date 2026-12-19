//! The access surface of the gateway: connection-identity and
//! principal resolution (mTLS fingerprints, peer certs, IAM state),
//! the access overview / IAM / enrollment / org REST endpoints, the
//! fleet-CORS origin policy, filesystem access authorization, and
//! the dashboard fleet-targets endpoint.

use super::*;

#[derive(Debug, Clone)]
pub(crate) struct PeerConnectionIdentity {
    pub(crate) fingerprint: String,
    pub(crate) label: String,
    pub(crate) profile: String,
    /// The identity record's lane (`Peer` = federated daemon, `Agent`
    /// = enrolled R1 agent client). Every consumer that treats the two
    /// differently BRANCHES on this — the principal binding, the relay
    /// admission scope — so an agent credential can never ride a
    /// peer-shaped code path by omission, and vice versa.
    pub(crate) class: crate::peer::access_policy::IdentityClass,
    pub(crate) filesystem: crate::peer::access_policy::FilesystemAccessPolicy,
    pub(crate) record: Option<crate::peer::access_policy::PeerIdentityRecord>,
}

/// Build the canonical dashboard target list.
///
/// A dashboard target is a daemon the browser can select for operator
/// workflows. This deliberately separates the product-level target from the
/// underlying security domain:
///
/// - the local daemon is user/client dashboard access and reports only the
///   authority of the principal authenticated on this request;
/// - registry entries are daemon-to-daemon peer routes and carry peer-profile
///   authority, refined by the peer dashboard-control handshake when opened.
pub(crate) fn dashboard_targets_response_value(
    agent_card: &serde_json::Value,
    registry: Option<&crate::peer::PeerRegistry>,
    local_tier: Option<&str>,
    current_principal: Option<&crate::access::iam::AccessPrincipal>,
) -> serde_json::Value {
    let local_id = agent_card
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .unwrap_or("local");
    let local_label = agent_card
        .get("label")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .unwrap_or("This daemon");
    let local_capabilities = agent_card
        .get("capabilities")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let (route, route_label, auth, auth_label, effective_role, effective_role_label, connected) =
        match current_principal {
            Some(principal) => {
                let role = principal
                    .role_id
                    .strip_prefix("role:")
                    .unwrap_or(principal.role_id.as_str());
                let role = if role.trim().is_empty() { "none" } else { role };
                let role_label = match role {
                    "root" => "Root".to_string(),
                    "none" => "No access".to_string(),
                    "scoped-human" => "Scoped human".to_string(),
                    "session-reader" => "Session reader".to_string(),
                    "files-read" => "Files read".to_string(),
                    "files-write" => "Files write".to_string(),
                    "peer-user" => "Peer user".to_string(),
                    other => {
                        let mut chars = other.replace('-', " ").chars().collect::<Vec<_>>();
                        if let Some(first) = chars.first_mut() {
                            first.make_ascii_uppercase();
                        }
                        chars.into_iter().collect()
                    }
                };
                let browser_mtls = principal.kind == "browser_certificate"
                    || principal.authn_kind.as_deref() == Some("browser_mtls_cert");
                let peer_mtls = principal.kind == "peer_daemon";
                let trusted_local = principal.kind == "root_session";
                let (route, route_label, auth) = if browser_mtls {
                    ("browser_mtls", "Browser mTLS", "browser_mtls_cert")
                } else if peer_mtls {
                    ("peer_mtls", "Peer mTLS", "daemon_mutual_tls")
                } else if trusted_local {
                    (
                        "trusted_local",
                        "Trusted local dashboard",
                        "trusted_dashboard",
                    )
                } else {
                    (
                        "authenticated_principal",
                        "Authenticated principal",
                        "principal",
                    )
                };
                (
                    route,
                    route_label,
                    auth,
                    principal.label.clone(),
                    role.to_string(),
                    role_label,
                    true,
                )
            }
            None => (
                "locked",
                "Locked",
                "none",
                "No authenticated anchor".to_string(),
                "none".to_string(),
                "No access".to_string(),
                false,
            ),
        };

    let mut local_target = serde_json::json!({
        "id": local_id,
        "host_id": local_id,
        "label": local_label,
        "local": true,
        "source": "agent-card",
        "access_domain": "user_client",
        "access_domain_label": "User/client access",
        "route": route,
        "route_label": route_label,
        "auth": auth,
        "auth_label": auth_label,
        "effective_role": effective_role,
        "effective_role_label": effective_role_label,
        "connected": connected,
        "connection_state": { "state": if connected { "connected" } else { "locked" } },
        "capabilities": local_capabilities,
    });
    // Phase 7: surface the advertised rendezvous so the dashboard's fleet
    // records learn the signaling base from the daemon itself.
    for key in ["rendezvous_base", "connect_daemon_id"] {
        if let Some(value) = agent_card.get(key).and_then(|v| v.as_str()) {
            local_target[key] = serde_json::Value::String(value.to_string());
        }
    }
    // Trust tier rides the *targets* payload, deliberately not the public
    // agent card: the card is unauthenticated and CORS-open, and an
    // "integrated" label there would advertise which boxes are worth
    // attacking. Here it reaches only sessions the daemon already
    // authorized, and the browser folds it into the signed fleet record
    // (payload v4) so the owner's other devices see each daemon's zone —
    // offline daemons included — without the store being able to forge it
    // (docs/src/trust-tiers.md § metadata carriers).
    if let Some(tier) = local_tier.map(str::trim).filter(|t| !t.is_empty()) {
        local_target["tier"] = serde_json::Value::String(tier.to_string());
    }
    let mut targets = vec![local_target];

    if let Some(registry) = registry {
        for handle in registry.list() {
            let snapshot = handle.snapshot();
            let connected = matches!(
                snapshot.connection_state,
                crate::peer::ConnectionState::Connected
            );
            let id = snapshot.id.clone();
            let url = snapshot
                .browser_tcp_via_url
                .clone()
                .or_else(|| snapshot.ws_url.clone());
            targets.push(serde_json::json!({
                "id": id,
                "host_id": snapshot.id,
                "label": snapshot.label,
                "local": false,
                "source": "peer-registry",
                "access_domain": "peer",
                "access_domain_label": "Peer access",
                "route": "peer_route",
                "route_label": "Peer route",
                "auth": "daemon_mutual_tls",
                "auth_label": "Daemon mTLS grant",
                "effective_role": "peer_profile",
                "effective_role_label": "Peer profile",
                "profile": serde_json::Value::Null,
                "connected": connected,
                "connection_state": snapshot.connection_state,
                "operational_status": snapshot.status,
                "url": url,
                "ws_url": snapshot.ws_url,
                "browser_tcp_via_url": snapshot.browser_tcp_via_url,
                "capabilities": snapshot.capabilities,
                // Reachability honesty (RC-C1): the live link's candidate
                // URL + transport class, and the peer-advertised grant for
                // this daemon's identity. Both None while disconnected;
                // grant is None for peers that predate the echo.
                "link": snapshot.link,
                "grant": snapshot.grant,
            }));
        }
    }

    serde_json::json!({
        "schema_version": 1,
        "targets": targets,
    })
}

pub(crate) fn dashboard_targets_response_body(
    agent_card: &serde_json::Value,
    registry: Option<&crate::peer::PeerRegistry>,
    local_tier: Option<&str>,
    current_principal: Option<&crate::access::iam::AccessPrincipal>,
) -> String {
    dashboard_targets_response_value(agent_card, registry, local_tier, current_principal)
        .to_string()
}

/// The daemon's own trust tier for the targets payload, resolved from
/// local IAM at request time so a tier change on the Access card shows
/// up without a daemon restart. Missing/unreadable state reads as no
/// tier (the doctrine's "unset" — the UI shows nothing).
pub(crate) fn local_daemon_tier(cert_dir: &std::path::Path) -> Option<String> {
    crate::access::iam::load_state_for_overview(cert_dir)
        .state
        .tier
}

/// Build the shared access overview model.
///
/// This is intentionally descriptive rather than a new enforcement engine. It
/// gives every dashboard route the same vocabulary - principals, targets,
/// grants, policies, and transports - while the existing mTLS, Connect, and
/// peer-profile paths continue to enforce their current rules.
/// `cert_dir` arrives from the transport edges (the identity and IAM
/// stores are read under it), so tests inject a tempdir instead of
/// reading the live account's stores (the CLAUDE.md tests-are-hermetic
/// convention).
pub(crate) fn access_overview_response_value_for_principal(
    cert_dir: &std::path::Path,
    agent_card: &serde_json::Value,
    registry: Option<&crate::peer::PeerRegistry>,
    current_principal: Option<&crate::access::iam::AccessPrincipal>,
) -> serde_json::Value {
    let inbound_peer_identities = access_overview_inbound_peer_identities(cert_dir);
    let iam_state = crate::access::iam::load_state_for_overview(cert_dir);
    access_overview_response_value_with_identities_and_iam(
        agent_card,
        registry,
        &inbound_peer_identities,
        &iam_state,
        current_principal,
    )
}

pub(crate) fn access_overview_inbound_peer_identities(
    cert_dir: &std::path::Path,
) -> Vec<crate::peer::access_policy::PeerIdentityRecord> {
    match crate::peer::access_policy::list_identities(cert_dir) {
        Ok(records) => records,
        Err(e) => {
            eprintln!("intendant: failed to list inbound peer identities for access overview: {e}");
            Vec::new()
        }
    }
}

pub(crate) async fn handle_dashboard_targets(
    stream: DemuxStream,
    peer_registry: Option<crate::peer::PeerRegistry>,
    agent_card_value_for_targets: std::sync::Arc<serde_json::Value>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
    local_tier: Option<&str>,
    current_principal: crate::access::iam::AccessPrincipal,
) {
    let response = dashboard_targets_api_response(
        &agent_card_value_for_targets,
        peer_registry.as_ref(),
        local_tier,
        Some(&current_principal),
    );
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Same-home sibling loopback-token handoff (ratified 2026-07-20).
/// Enumerates the per-instance loopback admission tokens THIS daemon's
/// state root holds so an owner surface (the trusted dashboard's
/// open-sibling action) can hand each sibling its own tokened URL.
///
/// Binding guards, per the ruling:
/// - The route is owner-posture only: gated on `CredentialsManage`
///   (the credential-custody class no peer profile or scoped default
///   carries), so the caller is already authenticated to this daemon
///   at owner level.
/// - Same-home membership is state-root identity: only files under
///   this daemon's own `loopback-tokens/` subtree are read — the same
///   files this process could already read — never across a home
///   boundary.
/// - Tokens are read per-request and never persisted into any
///   server-side store.
/// - This route relays within one trust class and dies naturally when
///   the fleet-identity arc supersedes per-home token handoff.
///
/// Entries are as-found on disk: a crashed daemon's stale file yields
/// an entry whose port simply refuses or does not answer.
pub(crate) fn local_daemon_tokens_response_value(
    state_root: &std::path::Path,
    self_port: Option<u16>,
) -> serde_json::Value {
    let mut instances = Vec::new();
    let dir = crate::loopback_token::loopback_token_dir(state_root);
    let mut ports: Vec<u16> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(|entry| {
                    entry
                        .ok()?
                        .file_name()
                        .to_str()?
                        .strip_suffix(".token")?
                        .parse()
                        .ok()
                })
                .collect()
        })
        .unwrap_or_default();
    ports.sort_unstable();
    for port in ports {
        let Some(token) = crate::loopback_token::discover_client_token(None, state_root, port)
        else {
            continue;
        };
        let scheme = std::fs::read_to_string(crate::loopback_token::loopback_sidecar_path(
            state_root, port,
        ))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|meta| {
            meta.get("scheme")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "http".to_string());
        instances.push(serde_json::json!({
            "port": port,
            "scheme": scheme,
            "self": Some(port) == self_port,
            "dashboard_url": format!("{scheme}://127.0.0.1:{port}/?token={token}"),
            "token": token,
        }));
    }
    serde_json::json!({ "schema_version": 1, "instances": instances })
}

pub(crate) async fn handle_local_daemon_tokens(
    stream: DemuxStream,
    cors: crate::gateway_routes::CorsPosture,
) {
    // Transport edge resolves the real state root and own port; the
    // value builder stays hermetic (tests inject temp roots).
    let payload = local_daemon_tokens_response_value(
        &crate::platform::intendant_home(),
        crate::sandbox::gateway_loopback_port(),
    );
    // Secrets in the body: never cache (`no-store`, not the envelope's
    // `no-cache`), never decorate with any cross-origin allowance
    // (`fleet_origin: None` keeps the bare same-origin tail even on
    // fleet-decorated deployments).
    let response = ApiResponse::Json {
        status: 200,
        body: JsonBody::Value(payload),
        headers: vec![
            ("Cache-Control", "no-store".to_string()),
            ("Connection", "close".to_string()),
        ],
    };
    write_api_response(stream, response, cors, None).await;
}

/// Run a synchronous authority-store operation off the async reactor.
/// `authority_store::with_lock` waits for its process/file locks with
/// blocking `std::thread::sleep` retries (up to its 2s timeout), so a
/// daemon+CLI contention window would otherwise park a tokio worker —
/// and every connection multiplexed on it — for the duration.
async fn blocking_access_response(
    task: impl FnOnce() -> ApiResponse + Send + 'static,
) -> ApiResponse {
    tokio::task::spawn_blocking(task)
        .await
        .unwrap_or_else(|error| {
            ApiResponse::json_error(500, format!("authority task failed: {error}"))
        })
}

pub(crate) async fn handle_access_org_grant_present(
    stream: DemuxStream,
    body_text: String,
    cert_dir: std::path::PathBuf,
    agent_card_value_for_targets: std::sync::Arc<serde_json::Value>,
    source_hint: String,
    cors: crate::gateway_routes::CorsPosture,
) {
    // Transport-owned body decode; the doorbell's parse-error 400 rides
    // the same public tail as its value errors.
    let response = match serde_json::from_str::<serde_json::Value>(&body_text) {
        Ok(params) => {
            // Materializes grants — an authority transaction.
            blocking_access_response(move || {
                access_org_present_api_response_from_source(
                    &cert_dir,
                    &source_hint,
                    params,
                    &agent_card_value_for_targets,
                )
            })
            .await
        }
        Err(e) => ApiResponse::json_error(400, format!("invalid JSON: {e}")),
    };
    write_api_response(stream, response, cors, None).await;
}

pub(crate) async fn handle_access_org_revocations(
    stream: DemuxStream,
    req_path: &str,
    cert_dir: std::path::PathBuf,
    cors: crate::gateway_routes::CorsPosture,
) {
    let handle = req_path
        .strip_prefix("/api/access/orgs/")
        .and_then(|rest| rest.strip_suffix("/revocations"))
        .unwrap_or("");
    let response = access_org_orl_api_response(&cert_dir, handle);
    write_api_response(stream, response, cors, None).await;
}

pub(crate) async fn handle_access_org_apply_renew(
    stream: DemuxStream,
    body_text: String,
    req_path: &str,
    cert_dir: std::path::PathBuf,
    source_hint: String,
    cors: crate::gateway_routes::CorsPosture,
) {
    // The per-path caps (ORL vs grant-doc) live on the two table rows;
    // dispatch already read under the right one.
    let is_orl_apply = req_path == "/api/access/orgs/revocations/apply";
    let response = match serde_json::from_str::<serde_json::Value>(&body_text) {
        Ok(params) => {
            // Both leaves run authority transactions.
            blocking_access_response(move || {
                if is_orl_apply {
                    access_org_orl_apply_api_response_from_source(&cert_dir, &source_hint, params)
                } else {
                    access_org_renew_api_response_from_source(&cert_dir, &source_hint, params)
                }
            })
            .await
        }
        Err(e) => ApiResponse::json_error(400, format!("invalid JSON: {e}")),
    };
    write_api_response(stream, response, cors, None).await;
}

pub(crate) async fn handle_access_iam_grants(
    stream: DemuxStream,
    body_text: String,
    req_path: &str,
    cert_dir: std::path::PathBuf,
    http_access_context: HttpAccessContext,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Belt-and-suspenders manage re-check (see the claim-code shim):
    // historical PLAIN 403, own-origin render.
    let decision =
        http_access_context.decision(crate::peer::access_policy::PeerOperation::AccessManage);
    if !decision.allowed {
        let response = access_manage_denied_api_response(&http_access_context, decision);
        write_api_response(
            stream,
            response,
            crate::gateway_routes::CorsPosture::OwnOrigin,
            None,
        )
        .await;
        return;
    }
    let is_update = req_path == "/api/access/iam/grants/update";
    let response = match parse_access_request_body(&body_text) {
        Ok(params) => {
            // Grant upsert/update are authority transactions.
            let actor = http_access_context.principal.clone();
            blocking_access_response(move || {
                if is_update {
                    access_iam_update_grant_api_response(&cert_dir, params, &actor)
                } else {
                    access_iam_upsert_user_client_grant_api_response(&cert_dir, params, &actor)
                }
            })
            .await
        }
        Err(error) => *error,
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_access_org_manage(
    stream: DemuxStream,
    body_text: String,
    req_path: &str,
    cert_dir: std::path::PathBuf,
    http_access_context: HttpAccessContext,
    fleet_origin: Option<&str>,
) {
    // Belt-and-suspenders manage re-check (see the claim-code shim).
    let decision =
        http_access_context.decision(crate::peer::access_policy::PeerOperation::AccessManage);
    if !decision.allowed {
        let response = access_manage_denied_api_response(&http_access_context, decision);
        write_api_response(
            stream,
            response,
            crate::gateway_routes::CorsPosture::OwnOrigin,
            None,
        )
        .await;
        return;
    }
    let leaf = OrgManageLeaf::from_req_path(req_path);
    let response = match parse_access_request_body(&body_text) {
        // Every org-manage leaf mutates or signs authority state.
        Ok(params) => {
            blocking_access_response(move || {
                access_org_manage_api_response(&cert_dir, leaf, params)
            })
            .await
        }
        Err(error) => *error,
    };
    // Historical framing quirk, byte-pinned by the golden transcripts:
    // this handler has always rendered through the fleet decorator
    // regardless of leaf, so the five own-origin leaves (issue,
    // revoke-member, issuers/*) carry an inert `Vary: Origin` tail and
    // can never see an echo — dispatch's origin gate refuses foreign
    // origins on non-fleet paths before dispatch, so `fleet_origin` is
    // always None for them. Purifying them onto the row posture would
    // be a (harmless-looking but real) wire change — not part of the S6
    // conversion.
    write_api_response(
        stream,
        response,
        crate::gateway_routes::CorsPosture::FleetAllowlist,
        fleet_origin,
    )
    .await;
}

pub(crate) async fn handle_access_enrollment_decide(
    stream: DemuxStream,
    body_text: String,
    cert_dir: std::path::PathBuf,
    http_access_context: HttpAccessContext,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Belt-and-suspenders manage re-check (see the claim-code shim).
    let decision =
        http_access_context.decision(crate::peer::access_policy::PeerOperation::AccessManage);
    if !decision.allowed {
        let response = access_manage_denied_api_response(&http_access_context, decision);
        write_api_response(
            stream,
            response,
            crate::gateway_routes::CorsPosture::OwnOrigin,
            None,
        )
        .await;
        return;
    }
    let response = match parse_access_request_body(&body_text) {
        Ok(params) => {
            // Approval upserts a grant — an authority transaction.
            let actor = http_access_context.principal.clone();
            blocking_access_response(move || {
                access_enrollment_decide_api_response(&cert_dir, params, &actor)
            })
            .await
        }
        Err(error) => *error,
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_access_enrollment_requests(
    stream: DemuxStream,
    cert_dir: std::path::PathBuf,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = access_enrollment_requests_api_response(&cert_dir);
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_access_iam_state(
    stream: DemuxStream,
    cert_dir: std::path::PathBuf,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = access_iam_state_api_response(&cert_dir);
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Connect status for the Access card — inspect-grade. Everything EXCEPT
/// the one-time claim code/URL: those are manage-gated on their own route
/// (`/api/access/connect/claim-code`), so this response only says whether
/// a code exists and when it expires.
pub(crate) fn access_connect_status_response_value() -> serde_json::Value {
    let status = crate::connect_rendezvous::status_snapshot();
    let fleet_cert = crate::fleet_cert::status_snapshot();
    let fleet_cert_value = serde_json::json!({
        "zone": fleet_cert.zone,
        "name": fleet_cert.name,
        "state": fleet_cert.state,
        "not_after_unix_ms": fleet_cert.not_after_unix_ms,
        "last_error": fleet_cert.last_error,
        "addresses": fleet_cert.addresses,
        "ct_state": fleet_cert.ct_state,
        "ct_unknown": fleet_cert.ct_unknown,
        "ct_checked_unix_ms": fleet_cert.ct_checked_unix_ms,
        "ct_last_error": fleet_cert.ct_last_error,
    });
    // Hosted-bundle code-transparency tripwire (hosted_verify.rs): does
    // the rendezvous serve the dashboard code its public log commits to.
    let hosted_bundle = crate::hosted_verify::status_snapshot();
    serde_json::json!({
        "schema_version": 1,
        "configured": status.configured,
        "phone_service": status.phone_service(),
        "env_forced": status.env_forced,
        "rendezvous_url": status.rendezvous_url,
        "daemon_id": status.daemon_id,
        "running": status.running,
        "registered": status.registered,
        "last_register_unix_ms": status.last_register_unix_ms,
        "last_error": status.last_error,
        "claimed": status.claimed,
        "claimed_by_user_id": status.claimed_by_user_id,
        "claimed_by_handle": status.claimed_by_handle,
        "claim_binding": status.claim_binding,
        "claim_authority": "none",
        "signed_claim": status.signed_claim,
        "claim_code_available": status.claim_code.is_some(),
        "claim_code_expires_unix_ms": status.claim_code_expires_unix_ms,
        "default_rendezvous_url": crate::project::DEFAULT_CONNECT_RENDEZVOUS_URL,
        "fleet_cert": fleet_cert_value,
        "hosted_bundle_state": hosted_bundle.state,
        "hosted_bundle_checked_unix_ms": hosted_bundle.checked_unix_ms,
        "hosted_bundle_last_error": hosted_bundle.last_error,
        "hosted_bundle_mismatches": hosted_bundle.mismatches,
        "hosted_bundle_rendezvous_url": hosted_bundle.rendezvous_url,
    })
}

pub(crate) async fn handle_access_connect_status(
    stream: DemuxStream,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    write_api_response(
        stream,
        access_connect_status_api_response(),
        cors,
        fleet_origin,
    )
    .await;
}

pub(crate) fn access_connect_claim_code_response_value() -> serde_json::Value {
    let status = crate::connect_rendezvous::status_snapshot();
    serde_json::json!({
        "schema_version": 1,
        "claimed": status.claimed,
        "claim_authority": "none",
        "claim_code": status.claim_code,
        "claim_url": status.claim_url,
        "claim_code_expires_unix_ms": status.claim_code_expires_unix_ms,
    })
}

pub(crate) async fn handle_access_connect_claim_code(
    stream: DemuxStream,
    http_access_context: HttpAccessContext,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Belt and suspenders on the sensitive one-time-code response: the
    // pre-dispatch gate already enforced AccessManage from the route
    // row; re-verify so a dispatch refactor can't quietly downgrade the
    // one-time claim code to inspect-grade. The denial keeps its historical
    // PLAIN tail (own-origin render, no fleet echo).
    let decision =
        http_access_context.decision(crate::peer::access_policy::PeerOperation::AccessManage);
    if !decision.allowed {
        let response = access_manage_denied_api_response(&http_access_context, decision);
        write_api_response(
            stream,
            response,
            crate::gateway_routes::CorsPosture::OwnOrigin,
            None,
        )
        .await;
        return;
    }
    write_api_response(
        stream,
        access_connect_claim_code_api_response(),
        cors,
        fleet_origin,
    )
    .await;
}

/// Enable/disable the Connect client: persist `[connect]` to the
/// daemon's Connect store — the project's intendant.toml when rooted,
/// the daemon-scoped connect.toml when projectless (the bundled app's
/// normal shape) — then apply the effective config to the running client
/// (start/stop live). The environment override always wins over the
/// file, so the response reports both what was written and what is
/// actually in effect.
pub(crate) fn access_connect_config_response_value(
    params: serde_json::Value,
    project_root: Option<&std::path::Path>,
) -> Result<serde_json::Value, String> {
    access_connect_config_response_value_in(
        params,
        &crate::project::ConnectConfigStore::for_project_root(project_root),
    )
}

fn access_connect_config_response_value_in(
    params: serde_json::Value,
    store: &crate::project::ConnectConfigStore,
) -> Result<serde_json::Value, String> {
    let enabled = params
        .get("enabled")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| "enabled must be true or false".to_string())?;
    let rendezvous_url = params
        .get("rendezvous_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut config = store.load()?;
    config.enabled = enabled;
    if let Some(url) = rendezvous_url {
        config.rendezvous_url = Some(url);
    }
    store.save(&config)?;
    let effective = config.effective_with_env();
    let running = crate::connect_rendezvous::apply_config(effective.clone())?;
    Ok(serde_json::json!({
        "schema_version": 1,
        "written_enabled": enabled,
        "enabled": effective.enabled,
        "env_forced": crate::project::ConnectConfig::env_forced(),
        "rendezvous_url": effective.rendezvous_url,
        "running": running,
    }))
}

pub(crate) async fn handle_access_connect_config(
    stream: DemuxStream,
    body_text: String,
    http_access_context: HttpAccessContext,
    project_root: Option<std::path::PathBuf>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Belt-and-suspenders manage re-check (see the claim-code shim).
    let decision =
        http_access_context.decision(crate::peer::access_policy::PeerOperation::AccessManage);
    if !decision.allowed {
        let response = access_manage_denied_api_response(&http_access_context, decision);
        write_api_response(
            stream,
            response,
            crate::gateway_routes::CorsPosture::OwnOrigin,
            None,
        )
        .await;
        return;
    }
    // Transport-owned body decode; this endpoint's parse-error 400
    // historically rides the fleet tail like its value errors.
    let response = match serde_json::from_str::<serde_json::Value>(&body_text) {
        Ok(params) => access_connect_config_api_response(params, project_root.as_deref()),
        Err(e) => ApiResponse::json_error(400, format!("invalid request body: {e}")),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_access_connect_unclaim(
    stream: DemuxStream,
    http_access_context: HttpAccessContext,
    project_root: Option<std::path::PathBuf>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Belt-and-suspenders manage re-check (see the claim-code shim).
    let decision =
        http_access_context.decision(crate::peer::access_policy::PeerOperation::AccessManage);
    if !decision.allowed {
        let response = access_manage_denied_api_response(&http_access_context, decision);
        write_api_response(
            stream,
            response,
            crate::gateway_routes::CorsPosture::OwnOrigin,
            None,
        )
        .await;
        return;
    }
    let response = access_connect_unclaim_api_response(project_root).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Shared by the HTTP route and the dashboard-control method: resolve the
/// effective Connect config for this daemon and post the daemon-signed
/// release to the rendezvous.
pub(crate) async fn access_connect_unclaim_response_value(
    project_root: Option<std::path::PathBuf>,
) -> Result<serde_json::Value, String> {
    let store = crate::project::ConnectConfigStore::for_project_root(project_root.as_deref());
    let mut config = store.load()?.effective_with_env();
    if config.rendezvous_url.is_none() {
        // Enabled-by-dashboard-then-restarted edge: fall back to whatever
        // rendezvous the running client used.
        config.rendezvous_url = crate::connect_rendezvous::status_snapshot().rendezvous_url;
    }
    let changed = crate::connect_rendezvous::request_unclaim(&config).await?;
    Ok(serde_json::json!({
        "schema_version": 1,
        "released": true,
        "changed": changed,
    }))
}

// ── Transport-neutral cores (transport-unification design §2.1, S6):
//    the access inspect/connect/tier family. Each fn is the single
//    response builder both lanes render — the HTTP shims hand them to
//    `write_api_response` under the row's CORS posture; the tunnel twins
//    frame them through the ok/error dispatch adapter. Store paths
//    arrive from the transport edges (hermeticity convention).

/// The family's shared `Result` framing: `Ok` bodies answer 200, `Err`
/// strings answer `error_status` as the historical `{"error": …}` body.
fn access_result_api_response(
    result: Result<serde_json::Value, String>,
    error_status: u16,
) -> ApiResponse {
    match result {
        Ok(value) => ApiResponse::json(200, JsonBody::PreSerialized(value.to_string())),
        Err(error) => ApiResponse::json_error(error_status, error),
    }
}

/// The in-handler manage re-check's 403 (belt and suspenders under the
/// pre-dispatch row gate; kept so a dispatch refactor cannot quietly
/// downgrade these writes). Historically written under the PLAIN
/// canonical tail — no fleet decoration even for an allowlisted origin —
/// so the shims render it with an own-origin posture on purpose.
pub(crate) fn access_manage_denied_api_response(
    context: &HttpAccessContext,
    decision: crate::access::iam::AccessDecision,
) -> ApiResponse {
    ApiResponse::json(
        403,
        JsonBody::Value(serde_json::json!({
            "error": "principal does not allow this operation",
            "principal": context.principal.as_value(),
            "permission": decision.permission,
            "reason": decision.reason,
        })),
    )
}

/// GET /api/dashboard/targets + the tunnel's `api_dashboard_targets`.
pub(crate) fn dashboard_targets_api_response(
    agent_card: &serde_json::Value,
    registry: Option<&crate::peer::PeerRegistry>,
    local_tier: Option<&str>,
    current_principal: Option<&crate::access::iam::AccessPrincipal>,
) -> ApiResponse {
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(dashboard_targets_response_body(
            agent_card,
            registry,
            local_tier,
            current_principal,
        )),
    )
}

/// GET /api/access/overview + the tunnel's `api_access_overview`.
pub(crate) fn access_overview_api_response(
    cert_dir: &std::path::Path,
    agent_card: &serde_json::Value,
    registry: Option<&crate::peer::PeerRegistry>,
    current_principal: &crate::access::iam::AccessPrincipal,
) -> ApiResponse {
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(access_overview_response_body_for_principal(
            cert_dir,
            agent_card,
            registry,
            current_principal,
        )),
    )
}

/// GET /api/access/iam/state + the tunnel's `api_access_iam_state`.
pub(crate) fn access_iam_state_api_response(cert_dir: &std::path::Path) -> ApiResponse {
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(access_iam_state_response_body(cert_dir)),
    )
}

/// GET /api/access/enrollment-requests + the tunnel's
/// `api_access_enrollment_requests`.
pub(crate) fn access_enrollment_requests_api_response(cert_dir: &std::path::Path) -> ApiResponse {
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(access_enrollment_requests_response_body(cert_dir)),
    )
}

/// GET /api/access/connect/status + the tunnel's
/// `api_access_connect_status`.
pub(crate) fn access_connect_status_api_response() -> ApiResponse {
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(access_connect_status_response_value().to_string()),
    )
}

/// GET /api/access/connect/claim-code + the tunnel's
/// `api_access_connect_claim_code` (the manage gate stays at each
/// transport's edge: the row/method op plus the HTTP shim's re-check).
pub(crate) fn access_connect_claim_code_api_response() -> ApiResponse {
    ApiResponse::Json {
        status: 200,
        body: JsonBody::PreSerialized(access_connect_claim_code_response_value().to_string()),
        // Unlike `no-cache`, `no-store` forbids an intermediary or browser
        // cache from retaining this one-time plaintext claim code/URL. The
        // tunnel adapter ignores HTTP headers and emits the body only in its
        // solicited response frame; neither lane logs or persists the value.
        headers: vec![
            ("Cache-Control", "no-store".to_string()),
            ("Connection", "close".to_string()),
        ],
    }
}

/// POST /api/access/connect/config + the tunnel's
/// `api_access_connect_config`. `params` is the canonical structured
/// shape (design §2.1) — the HTTP shim owns the body parse.
pub(crate) fn access_connect_config_api_response(
    params: serde_json::Value,
    project_root: Option<&std::path::Path>,
) -> ApiResponse {
    access_result_api_response(
        access_connect_config_response_value(params, project_root),
        400,
    )
}

/// POST /api/access/connect/unclaim + the tunnel's
/// `api_access_connect_unclaim`.
pub(crate) async fn access_connect_unclaim_api_response(
    project_root: Option<std::path::PathBuf>,
) -> ApiResponse {
    access_result_api_response(
        access_connect_unclaim_response_value(project_root).await,
        400,
    )
}

/// POST /api/access/tier + the tunnel's `api_access_set_tier`.
pub(crate) fn access_tier_settings_api_response(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    actor: &crate::access::iam::AccessPrincipal,
) -> ApiResponse {
    access_result_api_response(access_set_tier_response_value(cert_dir, params, actor), 400)
}

/// Transport-owned body decode for the manage POST shims: the
/// historical "invalid request body" 400 (rendered under the row's own
/// posture, matching this family's fleet-decorated value errors).
fn parse_access_request_body(body_text: &str) -> Result<serde_json::Value, Box<ApiResponse>> {
    serde_json::from_str(body_text).map_err(|e| {
        Box::new(ApiResponse::json_error(
            400,
            format!("invalid request body: {e}"),
        ))
    })
}

/// POST /api/access/iam/user-client-grants + the tunnel's
/// `api_access_iam_upsert_user_client_grant`.
pub(crate) fn access_iam_upsert_user_client_grant_api_response(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    actor: &crate::access::iam::AccessPrincipal,
) -> ApiResponse {
    access_result_api_response(
        access_iam_upsert_user_client_grant_response_value_with_cert_dir(cert_dir, params, actor),
        400,
    )
}

/// POST /api/access/iam/grants/update + the tunnel's
/// `api_access_iam_update_grant`.
pub(crate) fn access_iam_update_grant_api_response(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    actor: &crate::access::iam::AccessPrincipal,
) -> ApiResponse {
    access_result_api_response(
        access_iam_update_grant_response_value_with_cert_dir(cert_dir, params, actor),
        400,
    )
}

/// POST /api/access/enrollment-requests/decide + the tunnel's
/// `api_access_enrollment_decide`.
pub(crate) fn access_enrollment_decide_api_response(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    actor: &crate::access::iam::AccessPrincipal,
) -> ApiResponse {
    access_result_api_response(
        access_enrollment_decide_response_value(cert_dir, params, actor),
        400,
    )
}

/// The seven org administration leaves, addressed by request path on
/// HTTP (the historical match, issue as the default arm) and by method
/// name on the tunnel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrgManageLeaf {
    Trust,
    Revoke,
    Issue,
    RevokeMember,
    IssuerInit,
    IssuerDelegate,
    IssuerInstall,
}

impl OrgManageLeaf {
    pub(crate) fn from_req_path(req_path: &str) -> Self {
        match req_path {
            "/api/access/orgs/trust" => OrgManageLeaf::Trust,
            "/api/access/orgs/revoke" => OrgManageLeaf::Revoke,
            "/api/access/org-grants/revoke-member" => OrgManageLeaf::RevokeMember,
            "/api/access/org-grants/issuers/init" => OrgManageLeaf::IssuerInit,
            "/api/access/org-grants/issuers/delegate" => OrgManageLeaf::IssuerDelegate,
            "/api/access/org-grants/issuers/install" => OrgManageLeaf::IssuerInstall,
            _ => OrgManageLeaf::Issue,
        }
    }

    pub(crate) fn from_control_method(method: &str) -> Option<Self> {
        Some(match method {
            "api_access_org_trust" => OrgManageLeaf::Trust,
            "api_access_org_revoke" => OrgManageLeaf::Revoke,
            "api_access_org_issue" => OrgManageLeaf::Issue,
            "api_access_org_revoke_member" => OrgManageLeaf::RevokeMember,
            "api_access_org_issuer_init" => OrgManageLeaf::IssuerInit,
            "api_access_org_issuer_delegate" => OrgManageLeaf::IssuerDelegate,
            "api_access_org_issuer_install" => OrgManageLeaf::IssuerInstall,
            _ => return None,
        })
    }
}

/// The seven org-manage rows + their tunnel twins: one leaf fan-out
/// over the shared cores, one `Result` framing.
pub(crate) fn access_org_manage_api_response(
    cert_dir: &std::path::Path,
    leaf: OrgManageLeaf,
    params: serde_json::Value,
) -> ApiResponse {
    let result = match leaf {
        OrgManageLeaf::Trust => access_org_trust_response_value(cert_dir, params),
        OrgManageLeaf::Revoke => access_org_revoke_response_value(cert_dir, params),
        OrgManageLeaf::Issue => access_org_issue_response_value(cert_dir, params),
        OrgManageLeaf::RevokeMember => access_org_revoke_member_response_value(cert_dir, params),
        OrgManageLeaf::IssuerInit => access_org_issuer_init_response_value(cert_dir, params),
        OrgManageLeaf::IssuerDelegate => {
            access_org_issuer_delegate_response_value(cert_dir, params)
        }
        OrgManageLeaf::IssuerInstall => access_org_issuer_install_response_value(cert_dir, params),
    };
    access_result_api_response(result, 400)
}

/// Doorbell bucket for the dashboard-control tunnel twins of the org
/// doorbell quartet: tunnel callers are authenticated, IAM-gated
/// dashboard sessions rather than listener sources, so the whole lane
/// shares one fixed bucket (distinct from any peer address, which keeps
/// public-door scanners from starving it past the global backstop).
const ORG_DOORBELL_TUNNEL_SOURCE: &str = "dashboard-control";

/// POST /api/access/org-grants (the doorbell class: the signed document
/// is the authorization). `source` is the listener's per-client bucket —
/// the peer IP on direct ingress, the relay-preamble bucket on
/// reachability-relay ingress.
pub(crate) fn access_org_present_api_response_from_source(
    cert_dir: &std::path::Path,
    source: &str,
    params: serde_json::Value,
    agent_card: &serde_json::Value,
) -> ApiResponse {
    access_result_api_response(
        access_org_present_response_value(cert_dir, source, params, agent_card),
        400,
    )
}

/// The tunnel's `api_access_org_present`, on the fixed tunnel-lane
/// doorbell bucket.
pub(crate) fn access_org_present_api_response(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    agent_card: &serde_json::Value,
) -> ApiResponse {
    access_org_present_api_response_from_source(
        cert_dir,
        ORG_DOORBELL_TUNNEL_SOURCE,
        params,
        agent_card,
    )
}

/// GET /api/access/orgs/{handle}/revocations + the tunnel's
/// `api_access_org_orl` — the one doorbell leaf whose error is the
/// historical 404 (unknown org / no root key held).
pub(crate) fn access_org_orl_api_response(cert_dir: &std::path::Path, handle: &str) -> ApiResponse {
    access_result_api_response(access_org_orl_response_value(cert_dir, handle), 404)
}

/// POST /api/access/orgs/revocations/apply, with the listener's
/// per-client doorbell bucket as `source`.
pub(crate) fn access_org_orl_apply_api_response_from_source(
    cert_dir: &std::path::Path,
    source: &str,
    params: serde_json::Value,
) -> ApiResponse {
    access_result_api_response(
        access_org_orl_apply_response_value(cert_dir, source, params),
        400,
    )
}

/// The tunnel's `api_access_org_orl_apply`, on the fixed tunnel-lane
/// doorbell bucket.
pub(crate) fn access_org_orl_apply_api_response(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> ApiResponse {
    access_org_orl_apply_api_response_from_source(cert_dir, ORG_DOORBELL_TUNNEL_SOURCE, params)
}

/// POST /api/access/org-grants/renew, with the listener's per-client
/// doorbell bucket as `source`.
pub(crate) fn access_org_renew_api_response_from_source(
    cert_dir: &std::path::Path,
    source: &str,
    params: serde_json::Value,
) -> ApiResponse {
    access_result_api_response(
        access_org_renew_response_value(cert_dir, source, params),
        400,
    )
}

/// The tunnel's `api_access_org_renew`, on the fixed tunnel-lane
/// doorbell bucket.
pub(crate) fn access_org_renew_api_response(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> ApiResponse {
    access_org_renew_api_response_from_source(cert_dir, ORG_DOORBELL_TUNNEL_SOURCE, params)
}

/// POST /api/access/fleet-cert/request + the tunnel's
/// `api_fleet_cert_request` (the S6 ROW-NEW: the tunnel method finally
/// gets its HTTP twin): publish this daemon's routable addresses under
/// its fleet name and start the ACME DNS-01 order (fleet_cert.rs).
/// Async-start semantics preserved — the flow is spawned and progress
/// rides the connect status payload. Explicit `addresses` in params
/// override the routable-local-address default.
pub(crate) fn fleet_cert_request_api_response(params: serde_json::Value) -> ApiResponse {
    let addresses: Vec<String> = params
        .get("addresses")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .filter(|list: &Vec<String>| !list.is_empty())
        .unwrap_or_else(crate::fleet_cert::default_publish_addresses);
    if crate::fleet_cert::status_snapshot().name.is_none() {
        return ApiResponse::json_error(
            400,
            "this daemon has no fleet name — enable Connect against a \
             rendezvous with fleet DNS and let it register first",
        );
    }
    let spawned_addresses = addresses.clone();
    tokio::spawn(async move {
        if let Err(error) = crate::fleet_cert::request_certificate(spawned_addresses).await {
            eprintln!("[fleet-cert] request failed: {error}");
        }
    });
    ApiResponse::json(
        200,
        JsonBody::Value(serde_json::json!({ "started": true, "addresses": addresses })),
    )
}

/// HTTP shim for the fleet-cert request row: manage-belt + empty-body
/// tolerance (`{}`), matching the access admin family.
pub(crate) async fn handle_fleet_cert_request(
    stream: DemuxStream,
    body_text: String,
    http_access_context: HttpAccessContext,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Belt-and-suspenders manage re-check (see the claim-code shim).
    let decision =
        http_access_context.decision(crate::peer::access_policy::PeerOperation::AccessManage);
    if !decision.allowed {
        let response = access_manage_denied_api_response(&http_access_context, decision);
        write_api_response(
            stream,
            response,
            crate::gateway_routes::CorsPosture::OwnOrigin,
            None,
        )
        .await;
        return;
    }
    let params = if body_text.trim().is_empty() {
        Ok(serde_json::json!({}))
    } else {
        parse_access_request_body(&body_text)
    };
    let response = match params {
        // The request path persists fleet-origin provenance under the
        // authority-store lock.
        Ok(params) => {
            blocking_access_response(move || fleet_cert_request_api_response(params)).await
        }
        Err(error) => *error,
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_access_overview(
    stream: DemuxStream,
    cert_dir: std::path::PathBuf,
    http_access_context: HttpAccessContext,
    peer_registry: Option<crate::peer::PeerRegistry>,
    agent_card_value_for_targets: std::sync::Arc<serde_json::Value>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = access_overview_api_response(
        &cert_dir,
        &agent_card_value_for_targets,
        peer_registry.as_ref(),
        &http_access_context.principal,
    );
    write_api_response(stream, response, cors, fleet_origin).await;
}

#[cfg(test)]
pub(crate) fn access_overview_response_value_with_identities(
    agent_card: &serde_json::Value,
    registry: Option<&crate::peer::PeerRegistry>,
    inbound_peer_identities: &[crate::peer::access_policy::PeerIdentityRecord],
) -> serde_json::Value {
    let iam_state = crate::access::iam::LoadedIamState {
        path: std::path::PathBuf::from(crate::access::iam::IAM_STATE_FILE),
        state: crate::access::iam::LocalIamState::default(),
        status: crate::access::iam::IamStateStatus::Missing,
    };
    access_overview_response_value_with_identities_and_iam(
        agent_card,
        registry,
        inbound_peer_identities,
        &iam_state,
        None,
    )
}

pub(crate) fn access_overview_response_value_with_identities_and_iam(
    agent_card: &serde_json::Value,
    registry: Option<&crate::peer::PeerRegistry>,
    inbound_peer_identities: &[crate::peer::access_policy::PeerIdentityRecord],
    iam_state: &crate::access::iam::LoadedIamState,
    current_principal: Option<&crate::access::iam::AccessPrincipal>,
) -> serde_json::Value {
    let targets_value = dashboard_targets_response_value(
        agent_card,
        registry,
        iam_state.state.tier.as_deref(),
        current_principal,
    );
    let targets = targets_value
        .get("targets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let local_target = targets.iter().find(|target| {
        target
            .get("local")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    });
    let local_target_id = local_target
        .and_then(|target| target.get("id").and_then(|v| v.as_str()))
        .filter(|v| !v.trim().is_empty())
        .unwrap_or("local")
        .to_string();
    let local_target_label = local_target
        .and_then(|target| target.get("label").and_then(|v| v.as_str()))
        .filter(|v| !v.trim().is_empty())
        .unwrap_or("This daemon")
        .to_string();

    let (mut principals, mut grants, mut transports) =
        current_access_overview_subject(&local_target_id, current_principal);
    let current_principal_id = principals
        .first()
        .and_then(|principal| principal.get("id"))
        .and_then(|id| id.as_str())
        .map(ToOwned::to_owned);

    for target in targets.iter().filter(|target| {
        !target
            .get("local")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }) {
        let target_id = target
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .or_else(|| target.get("host_id").and_then(|v| v.as_str()))
            .unwrap_or("peer")
            .to_string();
        let target_label = target
            .get("label")
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| target_id.clone());
        let connected = target
            .get("connected")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let principal_id = format!("principal:peer-daemon:{target_id}");
        let transport_id = format!("transport:peer-route:{target_id}");
        principals.push(serde_json::json!({
            "id": principal_id.clone(),
            "kind": "peer_daemon",
            "kind_label": "Peer daemon",
            "label": target_label.clone(),
            "source": "peer_registry",
            "target_id": target_id.clone(),
            "local": false,
            "account": serde_json::Value::Null,
            "organization": serde_json::Value::Null,
            "authn": [{
                "kind": "daemon_mutual_tls",
                "label": "Daemon mTLS identity"
            }]
        }));
        grants.push(serde_json::json!({
            "id": format!("grant:peer-route:{target_id}:profile"),
            "principal_id": principal_id,
            "target_id": target_id.clone(),
            "kind": "daemon_peer_profile",
            "kind_label": "Daemon peer profile",
            "policy_id": "policy:peer-profile",
            "role": "peer_profile",
            "role_label": "Peer profile",
            "transport_id": transport_id.clone(),
            "source": "peer_registry",
            "status": if connected { "active" } else { "offline" }
        }));
        transports.push(serde_json::json!({
            "id": transport_id,
            "kind": "peer_route",
            "kind_label": "Peer route",
            "label": target_label,
            "status": if connected { "connected" } else { "offline" },
            "implementation": "daemon_mutual_tls_plus_optional_browser_datachannel",
            "target_id": target_id
        }));
    }

    for identity in inbound_peer_identities {
        let fingerprint = identity.fingerprint.trim();
        if fingerprint.is_empty() {
            continue;
        }
        // Effective status matches the gateway auth gate (is_active): an
        // approved-but-expired org materialization must read "expired"
        // here, not "active" — the overview is where an operator checks
        // what can actually reach this daemon.
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let status = match identity.status {
            crate::peer::access_policy::PeerIdentityStatus::Approved
                if identity.is_active(now_unix) =>
            {
                "active"
            }
            crate::peer::access_policy::PeerIdentityStatus::Approved => "expired",
            crate::peer::access_policy::PeerIdentityStatus::Revoked => "revoked",
        };
        // The overview projects the record's class faithfully — an
        // enrolled agent client must never read as a federated daemon
        // on the IAM topology the owner audits (it would contradict the
        // identity listing and misstate what the grant admits).
        let is_agent = matches!(
            identity.class,
            crate::peer::access_policy::IdentityClass::Agent
        );
        let (principal_id, grant_id, transport_id) = if is_agent {
            (
                format!("principal:agent-client:{fingerprint}"),
                format!("grant:agent-client:{fingerprint}:{}", identity.profile),
                format!("transport:agent-client-mtls:{fingerprint}"),
            )
        } else {
            (
                format!("principal:inbound-peer-daemon:{fingerprint}"),
                format!("grant:inbound-peer:{fingerprint}:{}", identity.profile),
                format!("transport:inbound-peer-mtls:{fingerprint}"),
            )
        };
        principals.push(serde_json::json!({
            "id": principal_id.clone(),
            "kind": if is_agent { "agent_client" } else { "peer_daemon" },
            "kind_label": if is_agent { "Agent client" } else { "Peer daemon" },
            "label": identity.label.clone(),
            "source": "peer_access_identity",
            "target_id": local_target_id.clone(),
            "local": false,
            "fingerprint": fingerprint,
            "card_url": identity.card_url.clone(),
            "request_id": identity.request_id.clone(),
            "account": serde_json::Value::Null,
            "organization": serde_json::Value::Null,
            "authn": [{
                "kind": "daemon_mutual_tls",
                "label": if is_agent { "Agent mTLS identity" } else { "Daemon mTLS identity" }
            }]
        }));
        grants.push(serde_json::json!({
            "id": grant_id,
            "principal_id": principal_id,
            "target_id": local_target_id.clone(),
            "kind": if is_agent { "agent_client_profile" } else { "inbound_daemon_peer_profile" },
            "kind_label": if is_agent { "Agent client profile" } else { "Inbound daemon peer profile" },
            "policy_id": if is_agent { "policy:agent-profile" } else { "policy:peer-profile" },
            "role": if is_agent { "agent_profile" } else { "peer_profile" },
            "role_label": if is_agent { "Agent profile" } else { "Peer profile" },
            "profile": identity.profile.clone(),
            "transport_id": transport_id.clone(),
            "source": "peer_access_identity",
            "status": status,
            "created_at_unix": identity.created_at_unix,
            "revoked_at_unix": identity.revoked_at_unix,
            "expires_at_unix": identity.expires_at_unix,
            "identity_source": identity.source.clone(),
            "org_grant_id": identity.org_grant_id.clone(),
            "issued_via": identity.issued_via.clone()
        }));
        transports.push(serde_json::json!({
            "id": transport_id,
            "kind": if is_agent { "agent_client_mtls" } else { "inbound_peer_mtls" },
            "kind_label": if is_agent { "Agent client mTLS" } else { "Inbound peer mTLS" },
            "label": identity.label.clone(),
            "status": status,
            "implementation": "daemon_mutual_tls_inbound",
            "target_id": local_target_id.clone(),
            "fingerprint": fingerprint
        }));
    }

    principals.extend(
        crate::access::iam::principal_overview_values(&iam_state.state)
            .into_iter()
            .filter(|principal| {
                let Some(current_principal_id) = current_principal_id.as_deref() else {
                    return true;
                };
                principal.get("id").and_then(|id| id.as_str()) != Some(current_principal_id)
            }),
    );
    grants.extend(crate::access::iam::grant_overview_values(
        &iam_state.state,
        &local_target_id,
    ));
    if iam_state.state.managed_grant_count() > 0 {
        transports.push(serde_json::json!({
            "id": "transport:local-user-client-binding",
            "kind": "local_user_client_binding",
            "kind_label": "Local user/client binding",
            "label": "Local user/client binding",
            "status": "active",
            "implementation": "mTLS fingerprints authenticate; browser identity keys are record-only in this alpha; Connect account data is metadata only",
            "target_id": local_target_id.clone()
        }));
    }

    serde_json::json!({
        "schema_version": 1,
        "scope": {
            "kind": "local_daemon",
            "label": local_target_label,
            "target_id": local_target_id,
            "account": serde_json::Value::Null,
            "organization": serde_json::Value::Null,
            "hosted_account_configured": false
        },
        "targets": targets,
        "principals": principals,
        "grants": grants,
        "policies": crate::access::iam::policy_overview_values(&iam_state.state),
        "permissions": crate::access::iam::permission_catalog_values(),
        "transports": transports,
        "supported_principal_kinds": [{
            "kind": "browser_session",
            "label": "Browser session",
            "status": "current"
        }, {
            "kind": "passkey_account",
            "label": "Passkey account",
            "status": "account_metadata_only"
        }, {
            "kind": "browser_certificate",
            "label": "Browser certificate",
            "status": "current_self_hosted_transport"
        }, {
            "kind": "human_user",
            "label": "Human user",
            "status": "current_local_iam"
        }, {
            "kind": "peer_daemon",
            "label": "Peer daemon",
            "status": "current"
        }, {
            "kind": "organization_group",
            "label": "Organization group",
            "status": "planned"
        }],
        "architecture": {
            "unresolved": [
                "external identity provider and Sybil-resistance policy",
                "organization ownership, billing, and recovery semantics",
                "final IAM policy language and editing UX"
            ]
        },
        "iam": crate::access::iam::overview_metadata(iam_state)
    })
}

pub(crate) fn current_access_overview_subject(
    local_target_id: &str,
    current_principal: Option<&crate::access::iam::AccessPrincipal>,
) -> (
    Vec<serde_json::Value>,
    Vec<serde_json::Value>,
    Vec<serde_json::Value>,
) {
    let Some(principal) = current_principal else {
        return (
            vec![serde_json::json!({
                "id": "principal:current-browser-unauthenticated",
                "kind": "browser_session",
                "kind_label": "Unauthenticated browser",
                "label": "Unauthenticated browser",
                "source": "no_authenticated_anchor",
                "local": true,
                "account": serde_json::Value::Null,
                "organization": serde_json::Value::Null,
                "authn": [],
                "role_id": "role:none"
            })],
            Vec::new(),
            vec![serde_json::json!({
                "id": "transport:current-dashboard",
                "kind": "current_dashboard",
                "kind_label": "Current dashboard transport",
                "label": "Current dashboard",
                "status": "locked",
                "implementation": "no authenticated local, native-mTLS, direct-mTLS, or peer anchor",
                "target_id": local_target_id
            })],
        );
    };

    let principal_id = if principal.id.trim().is_empty() {
        "principal:current-dashboard".to_string()
    } else {
        principal.id.clone()
    };
    let role_id = if principal.role_id.trim().is_empty() {
        "role:none"
    } else {
        principal.role_id.as_str()
    };
    let role_value = if role_id == "role:root" {
        "root"
    } else {
        role_id
    };
    let (grant_kind, grant_kind_label) = match principal.kind.as_str() {
        "root_session" => ("user_client_root", "User/client root"),
        "peer_daemon" => ("daemon_peer_profile", "Daemon peer profile"),
        _ => ("user_client_local_iam", "Local IAM user/client grant"),
    };
    let (transport_id, transport_kind, transport_label, implementation) =
        current_access_overview_transport(principal);
    let grants = if role_id == "role:none" || principal.grant_id.is_none() {
        Vec::new()
    } else {
        vec![serde_json::json!({
            "id": principal.grant_id.as_deref().expect("checked above"),
            "principal_id": principal_id.clone(),
            "target_id": local_target_id,
            "kind": grant_kind,
            "kind_label": grant_kind_label,
            "policy_id": if role_id == "role:root" { "policy:root" } else { "policy:local-user-client" },
            "role": role_value,
            "role_label": current_access_overview_role_label(role_id),
            "transport_id": transport_id,
            "source": principal.source.clone(),
            "status": "active"
        })]
    };
    (
        vec![serde_json::json!({
            "id": principal_id.clone(),
            "kind": principal.kind.clone(),
            "kind_label": current_access_overview_principal_kind_label(&principal.kind),
            "label": principal.label.clone(),
            "source": principal.source.clone(),
            "local": true,
            "account": principal.account.clone(),
            "organization": principal.organization.clone(),
            "authn": principal.authn.clone(),
            "role_id": principal.role_id.clone(),
            "grant_id": principal.grant_id.clone(),
            "transport": principal.transport.clone()
        })],
        grants,
        vec![serde_json::json!({
            "id": transport_id,
            "kind": transport_kind,
            "kind_label": transport_label,
            "label": transport_label,
            "status": "connected",
            "implementation": implementation,
            "target_id": local_target_id
        })],
    )
}

pub(crate) fn current_access_overview_principal_kind_label(kind: &str) -> &'static str {
    match kind {
        "root_session" => "Root dashboard session",
        "browser_certificate" => "Browser certificate",
        "connect_account" => "Connect account (legacy metadata only)",
        "human_user" => "Human user",
        "peer_daemon" => "Peer daemon",
        _ => "Current access principal",
    }
}

pub(crate) fn current_access_overview_role_label(role_id: &str) -> &'static str {
    match role_id {
        "role:none" | "none" => "No access",
        "role:root" | "root" => "Root",
        "role:peer-profile" | "peer_profile" => "Peer profile",
        "role:scoped-human" | "scoped_human" => "Scoped human",
        "role:observer" | "observer" => "Observer",
        "role:session-reader" | "session_reader" => "Session reader",
        "role:terminal" | "terminal" => "Terminal",
        "role:files-read" | "files_read" => "Files read",
        "role:files-write" | "files_write" => "Files write",
        "role:operator" | "operator" => "Operator",
        _ => "IAM role",
    }
}

pub(crate) fn current_access_overview_transport(
    principal: &crate::access::iam::AccessPrincipal,
) -> (&'static str, &'static str, &'static str, &'static str) {
    let source = principal.source.as_str();
    let transport = principal.transport.as_str();
    if source == "connect-account" || transport.contains("connect") {
        (
            "transport:connect-rendezvous",
            "connect_rendezvous",
            "Intendant Connect rendezvous",
            "hosted rendezvous metadata only; no daemon authority",
        )
    } else if principal.kind == "browser_certificate"
        || principal.authn_kind.as_deref() == Some("browser_mtls_cert")
        || source == "browser-mtls"
    {
        (
            "transport:browser-mtls",
            "browser_mtls",
            "Browser mTLS",
            "browser client certificate with daemon-local enforcement",
        )
    } else if source.contains("peer") || transport.contains("peer") {
        (
            "transport:peer-dashboard-control",
            "peer_dashboard_control",
            "Peer dashboard control",
            "daemon peer identity with peer-profile enforcement",
        )
    } else {
        (
            "transport:current-dashboard",
            "current_dashboard",
            "Current dashboard transport",
            "local trusted dashboard transport",
        )
    }
}

pub(crate) fn access_overview_response_body_for_principal(
    cert_dir: &std::path::Path,
    agent_card: &serde_json::Value,
    registry: Option<&crate::peer::PeerRegistry>,
    current_principal: &crate::access::iam::AccessPrincipal,
) -> String {
    access_overview_response_value_for_principal(
        cert_dir,
        agent_card,
        registry,
        Some(current_principal),
    )
    .to_string()
}

/// `cert_dir` arrives from the transport edges (hermeticity convention).
pub(crate) fn access_iam_state_response_value(cert_dir: &std::path::Path) -> serde_json::Value {
    let iam_state = crate::access::iam::load_state_for_overview(cert_dir);
    serde_json::json!({
        "schema_version": 1,
        "iam": crate::access::iam::overview_metadata(&iam_state),
        "state": iam_state.state
    })
}

pub(crate) fn access_iam_state_response_body(cert_dir: &std::path::Path) -> String {
    access_iam_state_response_value(cert_dir).to_string()
}

pub(crate) fn access_iam_upsert_user_client_grant_response_value_with_cert_dir(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    actor: &crate::access::iam::AccessPrincipal,
) -> Result<serde_json::Value, String> {
    let request: crate::access::iam::UserClientGrantUpsertRequest =
        serde_json::from_value(params).map_err(|e| format!("invalid request body: {e}"))?;
    let result = crate::access::iam::transact_state(cert_dir, |state, _transaction| {
        let result = crate::access::iam::upsert_user_client_grant(state, request, actor)?;
        Ok((result, true))
    })
    .map_err(|e| format!("update local IAM state: {e}"))?;
    let loaded = crate::access::iam::load_state_for_overview(cert_dir);
    Ok(serde_json::json!({
        "schema_version": 1,
        "principal": result.principal,
        "grant": result.grant,
        "created_principal": result.created_principal,
        "created_grant": result.created_grant,
        "iam": crate::access::iam::overview_metadata(&loaded),
        "state": loaded.state
    }))
}

/// Set (or clear) this daemon's trust tier (docs/src/trust-tiers.md):
/// `{"tier": "integrated" | "disposable" | null}`. Shared by the HTTP
/// route and the dashboard-control method. `cert_dir` arrives from the
/// transport edges (the IAM state under it is read AND written), so
/// tests inject a tempdir (hermeticity convention).
pub(crate) fn access_set_tier_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    actor: &crate::access::iam::AccessPrincipal,
) -> Result<serde_json::Value, String> {
    let tier = match params.get("tier") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err("tier must be a string or null".to_string()),
    };
    let stored = crate::access::iam::transact_state(cert_dir, |state, _transaction| {
        let before = state.tier.clone();
        let stored = crate::access::iam::set_daemon_tier(state, tier, actor)?;
        let changed = state.tier != before;
        Ok((stored, changed))
    })
    .map_err(|e| format!("update local IAM state: {e}"))?;
    let loaded = crate::access::iam::load_state_for_overview(cert_dir);
    Ok(serde_json::json!({
        "schema_version": 1,
        "tier": stored,
        "iam": crate::access::iam::overview_metadata(&loaded),
    }))
}

/// Manage-gated trust-tier mutation shared by the HTTP and tunnel edges.
pub(crate) async fn handle_access_tier_settings(
    stream: DemuxStream,
    body_text: String,
    cert_dir: std::path::PathBuf,
    http_access_context: HttpAccessContext,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Belt-and-suspenders manage re-check (see the claim-code shim).
    let decision =
        http_access_context.decision(crate::peer::access_policy::PeerOperation::AccessManage);
    if !decision.allowed {
        let response = access_manage_denied_api_response(&http_access_context, decision);
        write_api_response(
            stream,
            response,
            crate::gateway_routes::CorsPosture::OwnOrigin,
            None,
        )
        .await;
        return;
    }
    // Transport-owned body decode: an empty body reads as `{}`, and the
    // parse-error 400 keeps its historical PLAIN tail (own-origin
    // render, no fleet echo) unlike this pair's fleet-decorated value
    // errors.
    let params: serde_json::Value = if body_text.trim().is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_str(&body_text) {
            Ok(value) => value,
            Err(e) => {
                write_api_response(
                    stream,
                    ApiResponse::json_error(400, format!("invalid request body: {e}")),
                    crate::gateway_routes::CorsPosture::OwnOrigin,
                    None,
                )
                .await;
                return;
            }
        }
    };
    // Tier changes are authority transactions.
    let actor = http_access_context.principal.clone();
    let response = blocking_access_response(move || {
        access_tier_settings_api_response(&cert_dir, params, &actor)
    })
    .await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// The Access API paths that participate in fleet cross-origin access: the
/// anchor-served Access page manages sibling daemons by calling these
/// directly, so they get an origin allowlist instead of the wildcard CORS
/// used by harmless bootstrap endpoints. The same allowlist doubles as a
/// write-side origin gate: browser-attached mTLS certificates would
/// otherwise let any website fire state-changing requests cross-site.
///
/// Derived from the route table (derive, don't mirror): a path is
/// fleet-scoped exactly when its rows declare
/// [`crate::gateway_routes::CorsPosture::FleetAllowlist`] — the same
/// declaration that drives dispatch rendering and the preflight, so a
/// new fleet row's write-side origin gate can never lag its posture
/// (the hand-kept list this replaces silently missed exactly that way).
pub(crate) fn is_fleet_cors_access_path(req_path: &str) -> bool {
    matches!(
        crate::gateway_routes::preflight_posture(req_path),
        Some(crate::gateway_routes::CorsPosture::FleetAllowlist)
    )
}

pub(crate) fn normalized_origin(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let url = url::Url::parse(trimmed).ok()?;
    let scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        other => other,
    };
    let host = url.host_str()?.to_ascii_lowercase();
    match url.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

pub(crate) fn fleet_access_origin_allowed(
    origin: &str,
    is_tls: bool,
    header_text: &str,
    peer_registry: Option<&crate::peer::PeerRegistry>,
    cert_dir: &std::path::Path,
) -> bool {
    let origin = origin.trim();
    if is_own_or_app_origin(origin, is_tls, header_text) {
        return true;
    }
    let Some(normalized) = normalized_origin(origin) else {
        return false;
    };
    if let Some(registry) = peer_registry {
        for handle in registry.list() {
            // Only two URL strings feed this gate — read them straight
            // off the handle (the card snapshot is an `Arc` clone from
            // the watch channel) instead of building a full
            // `PeerSnapshot`, which re-serializes every capability and
            // clones the folded sessions + displays vectors per peer,
            // per fleet-CORS request and preflight.
            let card = handle.card_snapshot();
            let ws_url = card.transports.iter().find_map(|t| match t {
                crate::peer::card::TransportSpec::IntendantWs { url, .. } => Some(url.as_str()),
                _ => None,
            });
            for candidate in [ws_url, handle.browser_tcp_via_url()].into_iter().flatten() {
                if normalized_origin(candidate).as_deref() == Some(&normalized) {
                    return true;
                }
            }
        }
    }
    let now_unix = crate::access::client_key::now_unix_ms() / 1000;
    for identity_origin in fleet_identity_origins(cert_dir).iter() {
        // Expiry stays a per-request check (the record's approval status
        // is baked into the cached set — the fingerprint catches status
        // rewrites — but time passes without touching the files).
        let unexpired = identity_origin
            .expires_at_unix
            .map(|expires| expires > now_unix)
            .unwrap_or(true);
        if unexpired && identity_origin.origin == normalized {
            return true;
        }
    }
    false
}

/// Whether `origin` is a loopback-host page origin: an `http`/`https`
/// page served from `localhost`, `127.0.0.0/8`, or `[::1]` on any port.
/// The trimmed value must BE its own canonical ASCII origin
/// serialization (`scheme://host[:port]`, lowercased, default port
/// elided) — exactly the form browsers emit in `Origin`. Every
/// normalization-equivalent spelling is refused (fail closed):
/// userinfo (even the empty `@`), paths (dot-segments included),
/// queries, fragments, uppercase spellings, explicit default ports,
/// non-canonical IP forms, `null`, custom schemes, and anything
/// unparseable. A page can only carry a loopback origin if something
/// on the browser's own machine served it — remote DNS names never
/// produce one.
pub(crate) fn origin_is_loopback_host(origin: &str) -> bool {
    let origin = origin.trim();
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    // The scheme allowlist stays ahead of the round-trip: other special
    // schemes (ws, ftp) would otherwise round-trip their own canonical
    // origins.
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    // Round-trip canonicalization. URL parsing normalizes before any
    // component can be inspected (lowercasing, dot-segment resolution,
    // host decoding, default-port elision), so component checks on the
    // PARSED value would launder non-canonical raw forms like
    // `http://@localhost:3000` or `http://localhost:3000/.`. Requiring
    // the raw value to equal its own serialized origin refuses every
    // such spelling — and subsumes the userinfo/path/query/fragment
    // checks this replaces (any of those makes the serialization
    // differ).
    if origin != url.origin().ascii_serialization() {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(host)) => {
            host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        }
        Some(url::Host::Ipv4(ip)) => client_ip_is_loopback(ip.into()),
        Some(url::Host::Ipv6(ip)) => client_ip_is_loopback(ip.into()),
        None => false,
    }
}

/// Decide whether a cross-origin caller may read the session-data lanes
/// ([`crate::gateway_routes::CorsPosture::FleetOrLoopback`]): the fleet
/// origin allowlist (the cross-daemon Stats lane), plus same-machine
/// loopback pages — a sibling daemon's dashboard on another loopback
/// port fetching this daemon for the Stats tab. The loopback half
/// requires the connection itself to arrive over loopback with no
/// reverse-proxy provenance, so a remote browser (whose loopback pages
/// belong to a *different* machine) never qualifies.
///
/// This gate decides CORS **readability only** — which pages a browser
/// may hand the response bytes to. It deliberately performs no
/// authentication of its own and relies on the auth layer running on
/// the same request: `remote_dashboard_client_auth_missing` (Host +
/// client-cert/peer-identity checks) and the per-route IAM decision
/// still decide whether any data is produced at all. Do not "harden"
/// this predicate with auth concerns or relax that layer because this
/// one looks strict — each covers exactly its half.
pub(crate) fn session_data_origin_allowed(
    origin: &str,
    peer_addr: std::net::SocketAddr,
    is_tls: bool,
    header_text: &str,
    peer_registry: Option<&crate::peer::PeerRegistry>,
    cert_dir: &std::path::Path,
) -> bool {
    let same_machine_loopback = client_ip_is_loopback(peer_addr.ip())
        && !has_reverse_proxy_provenance(header_text)
        && origin_is_loopback_host(origin);
    same_machine_loopback
        || fleet_access_origin_allowed(origin, is_tls, header_text, peer_registry, cert_dir)
}

/// The pre-dispatch verdict on a request that carries an `Origin`
/// header (the browser-origin gate in `serve_http_request`): foreign
/// origins are refused unless the path's declared CORS posture admits
/// them, and an admitted foreign origin is echoed back exactly (with
/// `Vary: Origin`) by the response renderer. Extracted so the gate's
/// whole ladder — including the authority-free exclusion and the
/// `/config` carve-out — is unit-testable; behavior is the gate's
/// historical ladder plus the [`session_data_origin_allowed`] lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CrossOriginDecision {
    /// An authority-free route (public doorbells/bootstrap/shell):
    /// deliberately cross-origin by design, so the gate does not apply
    /// and no origin is echoed here (those responses carry their own
    /// public CORS decision).
    AuthorityFree,
    /// The daemon's own origin or the packaged-app scheme: proceed, no
    /// echo needed.
    OwnOrigin,
    /// A foreign origin this path's posture admits: echo it exactly.
    EchoOrigin(String),
    /// A foreign origin with no business on this path: refuse before
    /// any transport authority is consulted.
    Refuse,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cross_origin_request_decision(
    origin: &str,
    req_path: &str,
    authority_free_request: bool,
    peer_addr: std::net::SocketAddr,
    is_tls: bool,
    header_text: &str,
    peer_registry: Option<&crate::peer::PeerRegistry>,
    cert_dir: &std::path::Path,
) -> CrossOriginDecision {
    if authority_free_request {
        return CrossOriginDecision::AuthorityFree;
    }
    if is_own_or_app_origin(origin, is_tls, header_text) {
        return CrossOriginDecision::OwnOrigin;
    }
    if (is_fleet_cors_access_path(req_path) || req_path == "/config")
        && fleet_access_origin_allowed(origin, is_tls, header_text, peer_registry, cert_dir)
    {
        return CrossOriginDecision::EchoOrigin(origin.to_string());
    }
    if matches!(
        crate::gateway_routes::preflight_posture(req_path),
        Some(crate::gateway_routes::CorsPosture::FleetOrLoopback)
    ) && session_data_origin_allowed(
        origin,
        peer_addr,
        is_tls,
        header_text,
        peer_registry,
        cert_dir,
    ) {
        return CrossOriginDecision::EchoOrigin(origin.to_string());
    }
    CrossOriginDecision::Refuse
}

/// One approved peer identity's contribution to the fleet-CORS origin
/// allowlist: its card URL's normalized origin, plus the expiry the
/// per-request check still evaluates against "now".
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FleetIdentityOrigin {
    origin: String,
    expires_at_unix: Option<i64>,
}

struct FleetIdentityOriginsCacheEntry {
    fingerprint: String,
    origins: Arc<Vec<FleetIdentityOrigin>>,
}

fn fleet_identity_origins_cache() -> &'static Mutex<HashMap<PathBuf, FleetIdentityOriginsCacheEntry>>
{
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, FleetIdentityOriginsCacheEntry>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Static fallback for `access_policy`'s private `POLICY_DIR`. The
/// `fleet_origin_cache_tracks_identity_writes` test pins this mirror by
/// driving the real identity writers and asserting the cached gate
/// follows — a moved store fails the suite instead of shipping as a
/// permanently-stale fingerprint.
const PEER_IDENTITIES_DIR_NAME: &str = "peer-access-identities";

/// Stat-level fingerprint of the peer-identities store: the dir's own
/// mtime plus every record's (name, len, mtime). Approvals add files (dir
/// mtime + entry set move), revocations rewrite a record IN PLACE (only
/// that file's len/mtime moves — the dir mtime does not), so the
/// per-file stats are load-bearing for prompt revocation, not a nicety.
fn peer_identities_fingerprint(cert_dir: &std::path::Path) -> String {
    let dir = cert_dir.join(PEER_IDENTITIES_DIR_NAME);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return "missing".to_string();
    };
    let mut parts: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".json") {
            continue;
        }
        let (len, mtime_nanos) = entry
            .metadata()
            .map(|metadata| {
                let mtime = metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                (metadata.len(), mtime)
            })
            .unwrap_or((0, 0));
        parts.push(format!("{name}\0{len}\0{mtime_nanos}"));
    }
    parts.sort();
    let dir_mtime = std::fs::metadata(&dir)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{dir_mtime}\x1f{}", parts.join("\x1f"))
}

/// The derived fleet-CORS origin set, cached against the identity store's
/// stat fingerprint. Before this cache the gate re-read and re-parsed
/// every peer-identity record from disk on each API request AND each
/// OPTIONS preflight; now an unchanged store costs one readdir + stats.
pub(crate) fn fleet_identity_origins(cert_dir: &std::path::Path) -> Arc<Vec<FleetIdentityOrigin>> {
    let fingerprint = peer_identities_fingerprint(cert_dir);
    {
        let cache = fleet_identity_origins_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache
            .get(cert_dir)
            .filter(|entry| entry.fingerprint == fingerprint)
        {
            return entry.origins.clone();
        }
    }
    let mut origins = Vec::new();
    if let Ok(identities) = crate::peer::access_policy::list_identities(cert_dir) {
        for identity in identities {
            // Approved-only, like `is_active` — but expiry is evaluated
            // by the caller at request time, so an identity crossing its
            // expiry needs no file change to stop authenticating.
            if !matches!(
                identity.status,
                crate::peer::access_policy::PeerIdentityStatus::Approved
            ) {
                continue;
            }
            let Some(origin) = identity.card_url.as_deref().and_then(normalized_origin) else {
                continue;
            };
            origins.push(FleetIdentityOrigin {
                origin,
                expires_at_unix: identity.expires_at_unix,
            });
        }
    }
    let origins = Arc::new(origins);
    let mut cache = fleet_identity_origins_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 8 && !cache.contains_key(cert_dir) {
        cache.clear();
    }
    cache.insert(
        cert_dir.to_path_buf(),
        FleetIdentityOriginsCacheEntry {
            fingerprint,
            origins: origins.clone(),
        },
    );
    origins
}

/// The agent-card names this gateway adds to the shared org-grant target
/// id set (`access::org::org_target_daemon_ids`): the card's id and label.
pub(crate) fn org_target_agent_card_ids(agent_card: &serde_json::Value) -> Vec<String> {
    ["id", "label"]
        .iter()
        .filter_map(|key| agent_card.get(key).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

/// The org doorbell surface: presentation, renewal, the served revocation
/// list, and revocation-list delivery. All are public by design — the
/// signed document/list is the authorization, and each is rate-limited
/// and size-capped.
pub(crate) fn is_public_org_grant_path(request_line: &str) -> bool {
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return false;
    };
    let path = path.split('?').next().unwrap_or(path);
    (method == "POST"
        && matches!(
            path,
            "/api/access/org-grants"
                | "/api/access/org-grants/renew"
                | "/api/access/orgs/revocations/apply"
        ))
        || (method == "GET"
            && path
                .strip_prefix("/api/access/orgs/")
                .and_then(|rest| rest.strip_suffix("/revocations"))
                .is_some_and(crate::access::org::valid_org_handle))
}

/// Public presentation of a signed org grant document. The document itself
/// is the authorization (verified against locally trusted org keys), so
/// this sits in the doorbell class: unauthenticated, rate-limited, and
/// size-capped. Peer authority is enabled only after its IAM audit commits;
/// a failed identity write may leave inert audit history, never extra access.
/// `cert_dir` arrives from the transport edges (hermeticity convention)
/// — as on the other doorbell fns below.
pub(crate) fn access_org_present_response_value(
    cert_dir: &std::path::Path,
    source: &str,
    params: serde_json::Value,
    agent_card: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let outcome = crate::access::org::present_org_grant_value(
        cert_dir,
        source,
        &params,
        &org_target_agent_card_ids(agent_card),
        crate::access::client_key::now_unix_ms() as u64,
    )?;
    let mut response = serde_json::json!({
        "schema_version": 1,
        "materialized": true,
        "org_handle": outcome.org_handle(),
    });
    match &outcome {
        crate::access::org::PresentedOrgGrant::Human(human) => {
            response["principal"] = serde_json::to_value(&human.principal).unwrap_or_default();
            response["grant"] = serde_json::to_value(&human.grant).unwrap_or_default();
        }
        crate::access::org::PresentedOrgGrant::Peer(peer) => {
            response["peer_identity"] = serde_json::to_value(&peer.record).unwrap_or_default();
        }
    }
    Ok(response)
}

/// `cert_dir` arrives from the transport edges (hermeticity convention)
/// — as on every org fn below.
pub(crate) fn access_org_trust_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let handle = params
        .get("handle")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let root_key = params
        .get("root_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let max_role = params.get("max_role").and_then(|v| v.as_str());
    let entry = crate::access::iam::transact_state(cert_dir, |state, _transaction| {
        let entry = crate::access::org::trust_org(
            state,
            &handle,
            &root_key,
            max_role,
            params.get("max_peer_profile").and_then(|v| v.as_str()),
            crate::access::client_key::now_unix_ms() as u64,
        )?;
        Ok((entry, true))
    })
    .map_err(|e| format!("update local IAM state: {e}"))?;
    let loaded = crate::access::iam::load_state_for_overview(cert_dir);
    Ok(serde_json::json!({
        "schema_version": 1,
        "org": entry,
        "iam": crate::access::iam::overview_metadata(&loaded),
    }))
}

pub(crate) fn access_org_revoke_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let handle = params
        .get("handle")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let revoked = crate::access::iam::transact_state(cert_dir, |state, _transaction| {
        let revoked = crate::access::org::revoke_org(
            state,
            cert_dir,
            &handle,
            crate::access::client_key::now_unix_ms() as u64,
        )?;
        Ok((revoked, true))
    })
    .map_err(|e| format!("update local authority state: {e}"))?;
    let loaded = crate::access::iam::load_state_for_overview(cert_dir);
    Ok(serde_json::json!({
        "schema_version": 1,
        "revoked_grants": revoked,
        "iam": crate::access::iam::overview_metadata(&loaded),
    }))
}

pub(crate) fn access_org_issue_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let handle = params
        .get("handle")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let root_identity = crate::access::org::load_org_identity(cert_dir, &handle)?;
    let deputy = if root_identity.is_none() {
        match (
            crate::access::org::load_issuer_identity(cert_dir, &handle)?,
            crate::access::org::load_issuer_cert(cert_dir, &handle)?,
        ) {
            (Some(issuer), Some(cert)) => Some((issuer, cert)),
            _ => None,
        }
    } else {
        None
    };
    if root_identity.is_none() && deputy.is_none() {
        return Err(format!(
            "this daemon holds no root key or installed issuer certificate for org {handle:?}; run `intendant org init {handle}` on the org's designated daemon, or initialize + install a delegated issuer here"
        ));
    }
    let state = crate::access::iam::load_state(cert_dir)
        .map_err(|e| format!("load local IAM state: {e}"))?;
    let targets = params
        .get("targets")
        .and_then(|v| v.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let request = crate::access::org::IssueOrgGrantRequest {
        handle: &handle,
        client_key_fingerprint: params
            .get("client_key_fingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        peer_fingerprint: params
            .get("peer_fingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        subject_label: params.get("label").and_then(|v| v.as_str()).unwrap_or(""),
        role_id: params
            .get("role_id")
            .and_then(|v| v.as_str())
            .unwrap_or("role:observer"),
        targets,
        ttl_ms: params.get("ttl_ms").and_then(|v| v.as_u64()),
    };
    let now = crate::access::client_key::now_unix_ms() as u64;
    let (doc, org_root_key) = if let Some(identity) = root_identity.as_ref() {
        (
            crate::access::org::issue_org_grant(identity, &state, request, now)
                .map_err(|e| e.to_string())?,
            identity.public_key_b64u(),
        )
    } else {
        let (issuer, cert) = deputy.as_ref().expect("deputy checked above");
        let root_key = cert.org.root_key.clone();
        (
            crate::access::org::issue_org_grant_via(issuer, cert, &state, request, now)
                .map_err(|e| e.to_string())?,
            root_key,
        )
    };
    Ok(serde_json::json!({
        "schema_version": 1,
        "document": doc,
        "org_root_key": org_root_key,
    }))
}

/// Deputy action: create (or show) this daemon's issuer keypair for an
/// org. The key grants nothing until the org root signs a certificate
/// for it and it is installed here.
pub(crate) fn access_org_issuer_init_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let handle = params
        .get("handle")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let issuer = crate::access::org::load_or_create_issuer_identity(cert_dir, &handle)?;
    let cert = crate::access::org::load_issuer_cert(cert_dir, &handle)?;
    Ok(serde_json::json!({
        "schema_version": 1,
        "handle": handle,
        "issuer_key": issuer.public_key_b64u(),
        "certificate_installed": cert.is_some(),
    }))
}

/// Root-daemon action: sign a delegation certificate for an issuer key.
pub(crate) fn access_org_issuer_delegate_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let handle = params
        .get("handle")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let identity = crate::access::org::load_org_identity(cert_dir, &handle)?.ok_or_else(|| {
        format!("this daemon holds no root key for org {handle:?}; delegate from the org's designated daemon")
    })?;
    let cert = crate::access::org::delegate_org_issuer(
        &identity,
        &handle,
        params
            .get("issuer_key")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        params.get("label").and_then(|v| v.as_str()).unwrap_or(""),
        params
            .get("max_role")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        params.get("ttl_ms").and_then(|v| v.as_u64()),
        crate::access::client_key::now_unix_ms() as u64,
    )?;
    Ok(serde_json::json!({
        "schema_version": 1,
        "certificate": cert,
    }))
}

/// Deputy action: install the root-signed certificate for the local
/// issuer key.
pub(crate) fn access_org_issuer_install_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let handle = params
        .get("handle")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let cert: crate::access::org::OrgIssuerCert = serde_json::from_value(
        params
            .get("certificate")
            .cloned()
            .ok_or_else(|| "certificate is required".to_string())?,
    )
    .map_err(|e| format!("invalid issuer certificate: {e}"))?;
    crate::access::org::install_issuer_cert(
        cert_dir,
        &handle,
        &cert,
        crate::access::client_key::now_unix_ms() as u64,
    )?;
    Ok(serde_json::json!({
        "schema_version": 1,
        "installed": true,
        "handle": handle,
        "issuer_key": cert.issuer_key,
    }))
}

/// Public: the org daemon's current signed revocation list (signed empty
/// seq-0 list when nothing was revoked yet). Only meaningful on the
/// daemon holding the org root key.
pub(crate) fn access_org_orl_response_value(
    cert_dir: &std::path::Path,
    handle: &str,
) -> Result<serde_json::Value, String> {
    let handle = handle.trim();
    let identity = crate::access::org::load_org_identity(cert_dir, handle)?.ok_or_else(|| {
        format!("this daemon holds no root key for org {handle:?}; fetch the revocation list from the org's daemon")
    })?;
    let orl = crate::access::org::load_or_init_orl(
        &identity,
        cert_dir,
        handle,
        crate::access::client_key::now_unix_ms() as u64,
    )?;
    Ok(serde_json::json!({ "schema_version": 1, "orl": orl }))
}

/// Public doorbell: anyone may carry a signed revocation list here; the
/// signature is the authority and a stale `seq` is refused, so the
/// courier is irrelevant. Peer revocations commit before the IAM sequence;
/// a partial failure is therefore fail-closed and remains retryable.
pub(crate) fn access_org_orl_apply_response_value(
    cert_dir: &std::path::Path,
    source: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let now = crate::access::client_key::now_unix_ms() as u64;
    if !crate::access::org::presentation_rate_ok(source, now) {
        return Err("too many org grant presentations; retry shortly".to_string());
    }
    if serde_json::to_string(&params)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > crate::access::org::MAX_ORG_ORL_BYTES
    {
        return Err("org revocation list is too large".to_string());
    }
    let orl: crate::access::org::OrgRevocationList =
        serde_json::from_value(params).map_err(|e| format!("invalid org revocation list: {e}"))?;
    let applied = crate::access::iam::transact_state(cert_dir, |state, _transaction| {
        let applied = crate::access::org::apply_orl(state, cert_dir, &orl, now)?;
        let changed = applied.changed;
        Ok((applied, changed))
    })
    .map_err(|e| format!("update local authority state: {e}"))?;
    Ok(serde_json::json!({ "schema_version": 1, "applied": applied }))
}

/// Org-daemon manage action: extend the revocation list (by document
/// grant_id and/or subject fingerprint), bump `seq`, re-sign — then apply
/// it to this daemon's own IAM when it trusts its own org. A local apply is
/// mandatory in that case: returning success while a revoked member remains
/// live here would make the owner-facing revocation result misleading.
pub(crate) fn access_org_revoke_member_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let handle = params
        .get("handle")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut grant_ids: Vec<String> = params
        .get("grant_ids")
        .and_then(|v| v.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(id) = params.get("grant_id").and_then(|v| v.as_str()) {
        grant_ids.push(id.to_string());
    }
    let mut subjects: Vec<String> = params
        .get("subjects")
        .and_then(|v| v.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(subject) = params.get("subject").and_then(|v| v.as_str()) {
        subjects.push(subject.to_string());
    }
    let mut issuer_keys: Vec<String> = params
        .get("issuer_keys")
        .and_then(|v| v.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(key) = params.get("issuer_key").and_then(|v| v.as_str()) {
        issuer_keys.push(key.to_string());
    }
    let identity = crate::access::org::load_org_identity(cert_dir, &handle)?.ok_or_else(|| {
        format!(
            "this daemon holds no root key for org {handle:?}; revoke members from the org's designated daemon"
        )
    })?;
    let now = crate::access::client_key::now_unix_ms() as u64;
    let revoke_result = crate::access::org::orl_revoke(
        &identity,
        cert_dir,
        &handle,
        &grant_ids,
        &subjects,
        &issuer_keys,
        now,
    );
    let requested_any = grant_ids.iter().any(|value| !value.trim().is_empty())
        || subjects.iter().any(|value| !value.trim().is_empty())
        || issuer_keys.iter().any(|value| !value.trim().is_empty());
    let orl = match revoke_result {
        Ok(orl) => orl,
        // The ORL may have committed before a local IAM apply failed. Treat
        // an exact retry as delivery of the current list so the owner can
        // finish the local revocation without minting another sequence.
        Err(error) if requested_any && error.starts_with("nothing new to revoke:") => {
            crate::access::org::load_or_init_orl(&identity, cert_dir, &handle, now)?
        }
        Err(error) => return Err(error),
    };
    let root_key = identity.public_key_b64u();
    let applied = crate::access::iam::transact_state(cert_dir, |state, _transaction| {
        let trusted_here = state.trusted_orgs.iter().any(|trusted| {
            trusted.handle == handle
                && trusted.root_key == root_key
                && crate::access::iam::is_enforced_status(&trusted.status)
        });
        if !trusted_here {
            return Ok((None, false));
        }
        let applied = crate::access::org::apply_orl(state, cert_dir, &orl, now)?;
        let changed = applied.changed;
        Ok((Some(applied), changed))
    })
    .map_err(|error| {
        format!(
            "org revocation list seq {} was persisted, but applying it to this daemon's trusted IAM failed: {error}; retry this revocation to finish the local apply",
            orl.seq
        )
    })?;
    Ok(serde_json::json!({
        "schema_version": 1,
        "orl": orl,
        "applied": applied,
    }))
}

/// Public doorbell on the org daemon: re-sign a still-valid document with
/// a fresh window. Same grant_id, original lifetime span; the org's own
/// revocation list gates it.
pub(crate) fn access_org_renew_response_value(
    cert_dir: &std::path::Path,
    source: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let now = crate::access::client_key::now_unix_ms() as u64;
    if !crate::access::org::presentation_rate_ok(source, now) {
        return Err("too many org grant presentations; retry shortly".to_string());
    }
    if serde_json::to_string(&params)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > crate::access::org::MAX_ORG_GRANT_DOC_BYTES
    {
        return Err("org grant document is too large".to_string());
    }
    let doc: crate::access::org::OrgGrantDocument =
        serde_json::from_value(params).map_err(|e| format!("invalid org grant document: {e}"))?;
    let handle = doc.org.handle.trim().to_string();
    let identity = crate::access::org::load_org_identity(cert_dir, &handle)?.ok_or_else(|| {
        format!(
            "this daemon holds no root key for org {handle:?}; renew against the org's designated daemon"
        )
    })?;
    let orl = crate::access::org::load_or_init_orl(&identity, cert_dir, &handle, now)?;
    let renewed = crate::access::org::renew_org_grant(&identity, &orl, &doc, now)?;
    Ok(serde_json::json!({
        "schema_version": 1,
        "document": renewed,
        "org_root_key": identity.public_key_b64u(),
    }))
}

/// `cert_dir` arrives from the transport edges (hermeticity convention).
pub(crate) fn access_enrollment_requests_response_value(
    cert_dir: &std::path::Path,
) -> serde_json::Value {
    // Route provenance is classified daemon-side (derive, don't mirror):
    // the browser gets a ready `origin_class` per request instead of
    // re-deriving hosted/fleet membership from its own copies.
    let hosted_origins = crate::access::iam::load_state_cached_arc(cert_dir)
        .map(|state| state.hosted_origins.clone())
        .unwrap_or_else(|_| crate::access::iam::default_hosted_origins());
    let fleet_zone = crate::fleet_cert::fleet_zone();
    let requests: Vec<serde_json::Value> =
        crate::access::enrollment::pending_enrollments(crate::access::client_key::now_unix_ms())
            .into_iter()
            .map(|pending| {
                let origin_class = crate::access::iam::origin_route_class(
                    &pending.origin,
                    &hosted_origins,
                    fleet_zone.as_deref(),
                );
                let mut value =
                    serde_json::to_value(&pending).unwrap_or_else(|_| serde_json::json!({}));
                if let Some(map) = value.as_object_mut() {
                    map.insert(
                        "origin_class".to_string(),
                        serde_json::Value::String(origin_class.to_string()),
                    );
                }
                value
            })
            .collect();
    serde_json::json!({
        "schema_version": 1,
        // Capability truth for clients: this queue is deliberately unwired
        // in the default product. Tests can seed it through the cfg(test)
        // fixture writer, but ordinary daemon traffic cannot add requests.
        "status": "staged",
        "writer_available": false,
        "requests": requests,
    })
}

pub(crate) fn access_enrollment_requests_response_body(cert_dir: &std::path::Path) -> String {
    access_enrollment_requests_response_value(cert_dir).to_string()
}

/// Staged decision half of browser-key enrollment. The default product has no
/// queue writer, so this is reachable only for test-seeded/legacy in-memory
/// entries. Approval reuses the ordinary user-client grant upsert; its active
/// hosted/fleet-key guard remains authoritative.
pub(crate) fn access_enrollment_decide_response_value(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    actor: &crate::access::iam::AccessPrincipal,
) -> Result<serde_json::Value, String> {
    let fingerprint = params
        .get("fingerprint")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "fingerprint is required".to_string())?;
    let approve = params
        .get("approve")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| "approve must be true or false".to_string())?;
    let Some(pending) = crate::access::enrollment::take_enrollment(fingerprint) else {
        return Err(format!(
            "no pending enrollment for fingerprint {fingerprint}"
        ));
    };
    if !approve {
        return Ok(serde_json::json!({
            "schema_version": 1,
            "decided": true,
            "approved": false,
            "fingerprint": pending.fingerprint,
        }));
    }
    let label = params
        .get("label")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if pending.account_hint.is_empty() {
                None
            } else {
                Some(format!("{} (enrolled device)", pending.account_hint))
            }
        });
    let upsert = serde_json::json!({
        "kind": "client_key",
        "label": label,
        "client_key_fingerprint": pending.fingerprint,
        "client_key": pending.public_key_b64u,
        "client_key_origin": pending.origin,
        "role_id": params.get("role_id").and_then(|v| v.as_str()),
        "status": "active",
        "reason": format!(
            "Approved device enrollment via {}",
            if pending.transport.is_empty() { "dashboard" } else { pending.transport.as_str() }
        ),
    });
    let mut value =
        access_iam_upsert_user_client_grant_response_value_with_cert_dir(cert_dir, upsert, actor)?;
    if let Some(object) = value.as_object_mut() {
        object.insert("decided".to_string(), serde_json::json!(true));
        object.insert("approved".to_string(), serde_json::json!(true));
    }
    Ok(value)
}

pub(crate) fn access_iam_update_grant_response_value_with_cert_dir(
    cert_dir: &std::path::Path,
    params: serde_json::Value,
    actor: &crate::access::iam::AccessPrincipal,
) -> Result<serde_json::Value, String> {
    let request: crate::access::iam::IamGrantUpdateRequest =
        serde_json::from_value(params).map_err(|e| format!("invalid request body: {e}"))?;
    let result = crate::access::iam::transact_state(cert_dir, |state, _transaction| {
        let result = crate::access::iam::update_user_client_grant(state, request, actor)?;
        Ok((result, true))
    })
    .map_err(|e| format!("update local IAM state: {e}"))?;
    let loaded = crate::access::iam::load_state_for_overview(cert_dir);
    Ok(serde_json::json!({
        "schema_version": 1,
        "principal": result.principal,
        "grant": result.grant,
        "iam": crate::access::iam::overview_metadata(&loaded),
        "state": loaded.state
    }))
}

/// The HTTP lane's name for the unified [`RequestAuthority`]
/// (transport-unification design §2.3): the principal + pre-loaded IAM
/// state pair built once per connection from the transport facts (peer
/// identity / browser-mTLS binding / trusted local fallback). Kept as an
/// alias so every existing gate and handler reads unchanged while the
/// tunnel lane converges on the same type.
pub(crate) type HttpAccessContext = RequestAuthority;

fn browser_mtls_state_for_request(
    cert_dir: &std::path::Path,
    _fingerprint: &str,
) -> Result<std::sync::Arc<crate::access::iam::LocalIamState>, String> {
    // Compatibility enrollment of the exact daemon-generated owner client.crt
    // runs at trusted web startup. Request authentication may durably apply a
    // fail-closed IAM schema migration, but it cannot mint or grant authority.
    load_local_iam_state_for_request(cert_dir).map(|state| state.unwrap_or_default())
}

pub(crate) fn authority_free_http_access_context(is_tls: bool) -> HttpAccessContext {
    HttpAccessContext {
        principal: crate::access::iam::AccessPrincipal::authority_free_http(if is_tls {
            "https"
        } else {
            "http"
        }),
        iam_state: None,
        peer_filesystem: None,
    }
}

fn browser_mtls_principal_for_state(
    state: &crate::access::iam::LocalIamState,
    fingerprint: Option<&str>,
    transport: &str,
) -> crate::access::iam::AccessPrincipal {
    fingerprint
        .and_then(|fingerprint| {
            crate::access::iam::principal_for_browser_mtls_cert(state, fingerprint, transport)
                .or_else(|| {
                    crate::access::iam::principal_for_browser_mtls_cert_any_status(
                        state,
                        fingerprint,
                        transport,
                    )
                })
        })
        .unwrap_or_else(|| {
            crate::access::iam::AccessPrincipal::ungranted_browser_mtls(fingerprint, transport)
        })
}

pub(crate) fn http_access_context(
    cert_dir: &std::path::Path,
    identity: Option<&PeerConnectionIdentity>,
    tls_client_cert_fingerprint: Option<&str>,
    tls_client_cert_present: bool,
    is_tls: bool,
    trusted_local_admitted: bool,
) -> Result<HttpAccessContext, String> {
    if let Some(identity) = identity {
        return Ok(HttpAccessContext {
            principal: peer_identity_access_principal(identity, "peer-http"),
            iam_state: None,
            // The peer's filesystem policy must travel with the
            // authority: peer principals have no local grant, and
            // dropping it here would read the peer as an unrestricted
            // owner surface at every fs-scoped consumer (scoped shell
            // spawns above all).
            peer_filesystem: Some(identity.filesystem.clone()),
        });
    }
    let transport = if is_tls { "https" } else { "http" };
    if let Some(fingerprint) = tls_client_cert_fingerprint {
        let state = browser_mtls_state_for_request(cert_dir, fingerprint)?;
        let principal = browser_mtls_principal_for_state(&state, Some(fingerprint), transport);
        return Ok(HttpAccessContext {
            principal,
            iam_state: Some(state),
            peer_filesystem: None,
        });
    }
    if tls_client_cert_present {
        let state = load_local_iam_state_for_request(cert_dir)?.unwrap_or_default();
        return Ok(HttpAccessContext {
            principal: browser_mtls_principal_for_state(&state, None, transport),
            iam_state: Some(state),
            peer_filesystem: None,
        });
    }
    // The certless fallback is the trusted-local owner lane. Its
    // admission fact (direct loopback + per-boot token, or the /mcp
    // token carve-out) is decided at the transport edge and passed in;
    // minting root here without it would let any gate-bypassing path
    // recreate tokenless loopback. Fail closed.
    if !trusted_local_admitted {
        return Err(crate::loopback_token::refusal_error_message());
    }
    Ok(HttpAccessContext {
        principal: crate::access::iam::AccessPrincipal::root_dashboard_session(
            "trusted-dashboard-http",
            transport,
        ),
        iam_state: None,
        peer_filesystem: None,
    })
}

pub(crate) fn load_local_iam_state_for_request(
    cert_dir: &std::path::Path,
) -> Result<Option<std::sync::Arc<crate::access::iam::LocalIamState>>, String> {
    let path = crate::access::iam::iam_state_path(cert_dir);
    if !path.exists() {
        return Ok(None);
    }
    // Cached by stat fingerprint: this runs per HTTP request (including
    // statics) under browser mTLS, and the raw load re-reads + re-parses
    // the file every time. The cache re-checks the fingerprint on every
    // call, so out-of-process writers are still picked up immediately.
    // The shared Arc keeps the per-request path free of deep clones —
    // every consumer reads one consistent snapshot.
    crate::access::iam::load_state_cached_arc(cert_dir)
        .map(Some)
        .map_err(|e| format!("local IAM state is invalid: {e}"))
}

pub(crate) fn dashboard_control_grant_for_client(
    cert_dir: &std::path::Path,
    identity: Option<&PeerConnectionIdentity>,
    tls_client_cert_fingerprint: Option<&str>,
    tls_client_cert_present: bool,
    trusted_local_admitted: bool,
) -> Result<crate::dashboard_control::DashboardControlGrant, String> {
    if let Some(identity) = identity {
        // The agent lane has NO dashboard-control surface in its first
        // cut: the R1 charter is `/mcp` alone, and this grant's Peer
        // arm hardcodes the peer principal — admitting an agent here
        // would walk it into peer-only tenant edges (memory propose)
        // under the wrong actor class. Refused by name until an owner
        // ruling gives agents their own grant class.
        if matches!(
            identity.class,
            crate::peer::access_policy::IdentityClass::Agent
        ) {
            return Err(
                "agent identities have no dashboard-control surface; the agent lane is /mcp only"
                    .to_string(),
            );
        }
        return Ok(crate::dashboard_control::DashboardControlGrant::Peer {
            fingerprint: identity.fingerprint.clone(),
            label: identity.label.clone(),
            profile: identity.profile.clone(),
            filesystem: identity.filesystem.clone(),
            identity_record: identity.record.clone(),
            iam_cert_dir: Some(cert_dir.to_path_buf()),
            // The mTLS entrance carries no signed-offer fields today;
            // attribution rides the relayed-signaling path.
            attributed: None,
        });
    }
    if let Some(fingerprint) = tls_client_cert_fingerprint {
        let state = browser_mtls_state_for_request(cert_dir, fingerprint)?;
        let principal =
            browser_mtls_principal_for_state(&state, Some(fingerprint), "webrtc-datachannel");
        return Ok(
            crate::dashboard_control::DashboardControlGrant::UserClient {
                principal,
                iam_state: state,
                iam_cert_dir: Some(cert_dir.to_path_buf()),
                authority_memo: Default::default(),
            },
        );
    }
    if tls_client_cert_present {
        let state = load_local_iam_state_for_request(cert_dir)?.unwrap_or_default();
        let principal = browser_mtls_principal_for_state(&state, None, "webrtc-datachannel");
        return Ok(
            crate::dashboard_control::DashboardControlGrant::UserClient {
                principal,
                iam_state: state,
                iam_cert_dir: Some(cert_dir.to_path_buf()),
                authority_memo: Default::default(),
            },
        );
    }
    // Same admission contract as `http_access_context`'s certless arm:
    // TrustedLocal is the loopback owner lane, reachable only with the
    // per-boot admission token. Callers refuse earlier with the named
    // token error; this is the fail-closed backstop.
    if !trusted_local_admitted {
        return Err(crate::loopback_token::refusal_error_message());
    }
    Ok(crate::dashboard_control::DashboardControlGrant::TrustedLocal)
}

pub(crate) fn peer_identity_access_principal(
    identity: &PeerConnectionIdentity,
    transport: &str,
) -> crate::access::iam::AccessPrincipal {
    // The one place a resolved connection identity becomes a principal:
    // the record class picks the principal kind, so an agent identity
    // can never mint `peer_daemon` authority or vice versa.
    match identity.class {
        crate::peer::access_policy::IdentityClass::Peer => {
            crate::access::iam::AccessPrincipal::peer_daemon(
                identity.fingerprint.clone(),
                identity.label.clone(),
                identity.profile.clone(),
                transport,
            )
        }
        crate::peer::access_policy::IdentityClass::Agent => {
            crate::access::iam::AccessPrincipal::agent_client(
                identity.fingerprint.clone(),
                identity.label.clone(),
                identity.profile.clone(),
                transport,
            )
        }
    }
}

pub(crate) fn authorize_http_filesystem_access(
    access: &HttpAccessContext,
    identity: Option<&PeerConnectionIdentity>,
    op: crate::peer::access_policy::PeerOperation,
    kind: crate::peer::access_policy::FilesystemAccessKind,
    raw_path: &str,
    bus: &EventBus,
) -> Result<(), String> {
    let decision = access.decision(op);
    if !decision.allowed {
        if let Some(identity) = identity {
            audit_peer_filesystem_access(bus, identity, op, raw_path, false, &decision.reason);
        }
        return Err(decision.reason);
    }

    let Some(identity) = identity else {
        // Not a peer connection: enforce the session grant's fs scope, if
        // the active grant carries one (None = unrestricted).
        let Some(scope) = access
            .iam_state
            .as_ref()
            .and_then(|state| crate::access::iam::fs_scope_for_principal(state, &access.principal))
        else {
            return Ok(());
        };
        let path = expand_dashboard_fs_path(raw_path)?;
        return match crate::peer::access_policy::filesystem_access_allowed(scope, kind, &path) {
            Ok(()) => Ok(()),
            Err(e) => {
                bus.send(AppEvent::PresenceLog {
                    message: format!(
                        "[grant-fs] denied principal={} op={:?} path={} detail={}",
                        access.principal.label, op, raw_path, e
                    ),
                    level: Some(LogLevel::Warn),
                    turn: None,
                });
                Err(e)
            }
        };
    };

    let denied = |message: String| {
        audit_peer_filesystem_access(bus, identity, op, raw_path, false, &message);
        Err(message)
    };

    let path = match expand_dashboard_fs_path(raw_path) {
        Ok(path) => path,
        Err(e) => return denied(e),
    };

    match crate::peer::access_policy::filesystem_access_allowed(&identity.filesystem, kind, &path) {
        Ok(()) => {
            audit_peer_filesystem_access(bus, identity, op, raw_path, true, "allowed");
            Ok(())
        }
        Err(e) => denied(e),
    }
}

pub(crate) fn audit_peer_filesystem_access(
    bus: &EventBus,
    identity: &PeerConnectionIdentity,
    op: crate::peer::access_policy::PeerOperation,
    raw_path: &str,
    allowed: bool,
    detail: &str,
) {
    bus.send(AppEvent::PresenceLog {
        message: format!(
            "[peer-fs] {} peer={} fingerprint={} profile={} op={:?} path={} detail={}",
            if allowed { "allowed" } else { "denied" },
            identity.label,
            identity.fingerprint,
            identity.profile,
            op,
            raw_path,
            detail,
        ),
        level: Some(if allowed {
            LogLevel::Info
        } else {
            LogLevel::Warn
        }),
        turn: None,
    });
}

pub(crate) fn peer_client_header_present(header_text: &str) -> bool {
    lane_header_present(
        header_text,
        crate::peer::transport::intendant::PEER_CLIENT_HEADER,
        crate::peer::transport::intendant::PEER_CLIENT_HEADER_VALUE,
    )
}

pub(crate) fn agent_client_header_present(header_text: &str) -> bool {
    lane_header_present(
        header_text,
        crate::peer::transport::intendant::AGENT_CLIENT_HEADER,
        crate::peer::transport::intendant::AGENT_CLIENT_HEADER_VALUE,
    )
}

fn lane_header_present(header_text: &str, header: &str, expected: &str) -> bool {
    header_text.lines().any(|line| {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        name.eq_ignore_ascii_case(header) && value.trim() == expected
    })
}

pub(crate) fn resolve_peer_connection_identity_from_cert_dir(
    cert_dir: &Path,
    header_text: &str,
    tls_client_cert_fingerprint: Option<&str>,
) -> Result<Option<PeerConnectionIdentity>, (u16, String)> {
    // No TLS client certificate → resolve as anonymous. Peer relationship
    // policy is a property of a paired mTLS identity, so without a
    // certificate there is no identity to police. Whether a certless
    // connection may proceed at all is the transport-auth layer's decision,
    // not this resolver's: when mTLS is required, the
    // `tls_client_cert_required` gates reject certless connections (modulo
    // the public pairing doorbell), and the documented certless federation
    // modes (`AuthRequirements::none()` on trusted networks, legacy bearer
    // tokens, plaintext `--no-tls` local/debug) must keep working even
    // though the peer transport always sends `x-intendant-peer`. Rejecting
    // on that client-controlled header alone adds no security — a hostile
    // client simply omits it.
    let Some(fingerprint) = tls_client_cert_fingerprint else {
        return Ok(None);
    };
    let peer_mode = peer_client_header_present(header_text);
    let agent_mode = agent_client_header_present(header_text);

    let record = crate::peer::access_policy::lookup_identity(cert_dir, fingerprint)
        .map_err(|e| (500, serde_json::json!({"error": e.to_string()}).to_string()))?;
    let now_unix = crate::access::client_key::now_unix_ms() / 1000;
    match record {
        Some(record) if record.is_active(now_unix) => {
            // Lane-declaration discipline: a client that DECLARES one
            // lane while holding the other class's identity is refused
            // outright — misconfiguration or replay, never something to
            // silently reinterpret. (Header-less requests resolve by
            // the record class alone, matching the peer transport's
            // long-standing contract that the header is an opt-in.)
            let is_agent = matches!(
                record.class,
                crate::peer::access_policy::IdentityClass::Agent
            );
            if (peer_mode && is_agent) || (agent_mode && !is_agent) {
                return Err((
                    403,
                    serde_json::json!({
                        "error": "identity class does not match the declared lane",
                        "fingerprint": record.fingerprint,
                        "label": record.label,
                    })
                    .to_string(),
                ));
            }
            Ok(Some(PeerConnectionIdentity {
                fingerprint: record.fingerprint.clone(),
                label: record.label.clone(),
                profile: record.profile.clone(),
                class: record.class,
                filesystem: record.filesystem.clone(),
                record: Some(record),
            }))
        }
        Some(record) => Err((
            403,
            serde_json::json!({
                "error": match (
                    matches!(
                        record.status,
                        crate::peer::access_policy::PeerIdentityStatus::Approved
                    ),
                    matches!(record.class, crate::peer::access_policy::IdentityClass::Agent),
                ) {
                    (true, false) => "peer identity expired",
                    (false, false) => "peer identity revoked",
                    (true, true) => "agent identity expired",
                    (false, true) => "agent identity revoked",
                },
                "fingerprint": record.fingerprint,
                "label": record.label,
            })
            .to_string(),
        )),
        None if peer_mode || agent_mode => Err((
            403,
            serde_json::json!({
                "error": if agent_mode {
                    "unknown agent client certificate"
                } else {
                    "unknown peer client certificate"
                },
                "fingerprint": fingerprint,
            })
            .to_string(),
        )),
        None => Ok(None),
    }
}
