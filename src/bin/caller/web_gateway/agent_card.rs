//! Advertisement + agent card: advertise-URL resolution/auto-detection,
//! the local agent card, and gateway config assembly.

use super::*;

/// Build a `WebGatewayConfig` from the presence config's live fields,
/// falling back to environment variable detection.
///
/// Returns voice/runtime fields only. Daemon identity (host label,
/// version, git sha) lives on the Agent Card at
/// `/.well-known/agent-card.json` and is assembled at gateway spawn
/// time via [`build_local_agent_card`].
pub fn build_config(
    live_provider: Option<&str>,
    live_model: Option<&str>,
    transcription_enabled: bool,
    ice_config: crate::display::IceConfig,
    federation_allow_h264: bool,
) -> WebGatewayConfig {
    let mut config = build_config_inner(
        live_provider,
        live_model,
        transcription_enabled,
        ice_config.ice_servers,
        federation_allow_h264,
    );
    // Stamped once here — the /config route and the tunnel `config` RPC both
    // serve this instance, so every lane reports the same served-bundle
    // build and stale tabs can nudge themselves to reload.
    config.app_build = super::static_assets::app_build().to_string();
    config
}

// ---------------------------------------------------------------------------
// /api/peers helpers
// ---------------------------------------------------------------------------

/// Resolve the list of WebSocket URLs to advertise in the Agent
/// Card for this daemon, in preference order.
///
/// **Additive auto-detection.** Mirrors WebRTC's host-candidate
/// gathering pattern: the daemon enumerates its own routable
/// interfaces via [`crate::access::routable_local_addrs`] and emits one
/// URL per address by default, so the operator doesn't need to type
/// their own LAN IP into `--advertise-url`. The operator's overrides
/// (CLI `--advertise-url` or `[server.advertise]` in intendant.toml)
/// are *prepended* — they win on preference order, but the auto-
/// detected entries still ride along as fallbacks. The connecting
/// peer's `MultiTransport::connect` walks the merged list top-down
/// and picks the first that succeeds.
///
/// ## Bind-address rules
///
/// - **Specific bind** (e.g. `192.168.1.42:8765`): only that one IP
///   is auto-detected. The operator narrowed the listener for a
///   reason; we don't second-guess by also enumerating other
///   interfaces.
/// - **Wildcard bind** (`0.0.0.0` / `::`): every routable interface
///   becomes one URL. Loopback is excluded — advertising loopback to
///   remote peers is useless. If the operator wants to expose
///   loopback (e.g. for self-peering tests), they can pass it via
///   `--advertise-url`.
///
/// ## Fallbacks (in order, when auto-detection finds nothing)
///
/// 1. Resolved host label ([`crate::access::resolve_host_label`]) —
///    works on a trusted LAN with mDNS, fragile elsewhere. Last-
///    ditch best-effort.
/// 2. `ws://localhost:0/ws` if there's no listener at all
///    (shouldn't happen in practice; the listener is always bound by
///    the time spawn is called). Card stays valid; URL won't work.
///
/// Dedup: exact-string match. If the operator's override happens to
/// match an auto-detected URL, only the operator's copy is kept.
///
/// ## Scheme
///
/// `tls_enabled` selects the auto-detected URL scheme: `wss://` when the
/// dashboard is served over TLS (`--tls` / `[server.tls]`), `ws://`
/// otherwise. This keeps advertised peer URLs honest — a TLS daemon is
/// HTTPS/WSS-only (see the strict-TLS demux in `spawn_web_gateway`), so a
/// peer handed a `ws://` URL would be refused. Operator overrides are
/// taken verbatim (the operator owns their scheme) and the final
/// no-listener fallback tracks the flag too.
pub(crate) fn resolve_advertise_urls(
    local_addr: Option<std::net::SocketAddr>,
    overrides: &[String],
    tls_enabled: bool,
) -> Vec<String> {
    let port = local_addr.map(|a| a.port()).unwrap_or(0);

    // Auto-detect. Operator overrides come first; auto entries append.
    let auto = auto_detect_advertise_urls(local_addr, port, tls_enabled);

    let mut out: Vec<String> = Vec::with_capacity(overrides.len() + auto.len());
    for url in overrides {
        if !out.contains(url) {
            out.push(url.clone());
        }
    }
    for url in auto {
        if !out.contains(&url) {
            out.push(url);
        }
    }

    if out.is_empty() {
        // No bind, no overrides, no interfaces. Card stays valid;
        // URL just won't work until the next daemon restart. Match the
        // TLS scheme so even this degenerate fallback is scheme-honest.
        out.push(format_ws_url("localhost", 0, tls_enabled));
    }
    out
}

/// Build the auto-detected URL list from the listener bind address.
/// See [`resolve_advertise_urls`] for the full resolution rules.
/// `tls_enabled` selects `wss://` vs `ws://` (see that fn's docstring).
pub(crate) fn auto_detect_advertise_urls(
    local_addr: Option<std::net::SocketAddr>,
    port: u16,
    tls_enabled: bool,
) -> Vec<String> {
    use std::net::IpAddr;
    let Some(addr) = local_addr else {
        return Vec::new();
    };

    // Specific bind: that one IP wins, no enumeration.
    match addr.ip() {
        IpAddr::V4(v4) if !v4.is_unspecified() => {
            return vec![format_ws_url(&v4.to_string(), port, tls_enabled)];
        }
        IpAddr::V6(v6) if !v6.is_unspecified() => {
            return vec![format_ws_url(&format!("[{v6}]"), port, tls_enabled)];
        }
        _ => {}
    }

    // Wildcard bind: enumerate every non-loopback routable interface.
    // IPv4 entries sort before IPv6 — WebRTC ICE-TCP in WebKit/WKWebView
    // silently drops IPv6 ULA candidates (seen empirically against
    // fdc2::/8 addresses on macOS 15), so the *first* URL in the list
    // — which slice 3b's `maybe_rewrite_federated_answer` takes as the
    // relay candidate verbatim — needs to be the one browsers actually
    // dial. Within each address family we preserve `getifaddrs` order
    // (`stable_sort_by`), so a multi-NIC host that already had a
    // preferred primary interface keeps it.
    let mut ips = crate::access::routable_local_addrs(false);
    ips.sort_by(|a, b| match (a, b) {
        (IpAddr::V4(_), IpAddr::V6(_)) => std::cmp::Ordering::Less,
        (IpAddr::V6(_), IpAddr::V4(_)) => std::cmp::Ordering::Greater,
        _ => std::cmp::Ordering::Equal,
    });
    let mut urls: Vec<String> = ips
        .into_iter()
        .map(|ip| match ip {
            IpAddr::V6(v6) => format_ws_url(&format!("[{v6}]"), port, tls_enabled),
            ip => format_ws_url(&ip.to_string(), port, tls_enabled),
        })
        .collect();

    // No interfaces found (unusual — host with no networking?). Fall
    // back to the resolved host label so the card carries *something*
    // dialable on a trusted LAN with mDNS.
    if urls.is_empty() {
        urls.push(format_ws_url(
            &crate::access::resolve_host_label(),
            port,
            tls_enabled,
        ));
    }
    urls
}

/// Format one advertised WebSocket URL. `tls_enabled` picks the secure
/// scheme (`wss://`) so a TLS daemon never advertises a `ws://` URL a peer
/// would be refused on.
pub(crate) fn format_ws_url(host: &str, port: u16, tls_enabled: bool) -> String {
    let scheme = if tls_enabled { "wss" } else { "ws" };
    format!("{scheme}://{host}:{port}/ws")
}

/// Assemble the [`crate::peer::AgentCard`] for this daemon from live
/// runtime state.
///
/// Called once per `spawn_web_gateway` invocation, right after the
/// config is serialized — the result is cached as `agent_card_json`
/// and cloned into each per-connection handler, matching the pattern
/// used for `/config`.
///
/// Capabilities:
/// - `ComputerUse` and `Display` are advertised by every build. `Display`
///   offers are handled against whatever the local dashboard has activated;
///   an unopened display returns "no such display".
/// - Additional capabilities are not advertised here; doing so requires
///   runtime capability plumbing that does not yet exist.
///
/// `advertise_urls` is the preference-ordered list of WebSocket URLs
/// peers should try when dialing this daemon. Each becomes a
/// [`crate::peer::TransportSpec::IntendantWs`] entry in the card.
/// Built by [`resolve_advertise_urls`], which merges operator
/// overrides (`--advertise-url`, `[server.advertise]`) with auto-
/// detected fallback. The list is non-empty by construction.
///
/// `auth` is the [`crate::peer::AuthRequirements`] to advertise —
/// what connecting peers should send. Built by
/// `crate::main::build_local_advertised_auth` from
/// `[server.auth]` (advertised_transport + bearer_token) and the
/// access cert dir (for `pin-self-cert` fingerprint). Phase 1 of slice
/// 2c always passed `AuthRequirements::none()`; this signature
/// change lets the operator advertise mTLS / pinned-mTLS / bearer
/// in the card so connecting peers know what to send.
pub fn build_local_agent_card(
    advertise_urls: Vec<String>,
    auth: crate::peer::AuthRequirements,
) -> crate::peer::AgentCard {
    use crate::peer::{Capability, TransportSpec};
    let transports: Vec<TransportSpec> = advertise_urls
        .into_iter()
        .map(|url| TransportSpec::IntendantWs { url, relay: false })
        .collect();
    crate::peer::AgentCard::local_intendant(
        crate::access::resolve_host_label(),
        env!("CARGO_PKG_VERSION").to_string(),
        Some(intendant_build_info::git_sha().to_string()),
        transports,
        vec![Capability::ComputerUse, Capability::Display],
        auth,
    )
}

// ---------------------------------------------------------------------------
// Live card rendering (RC-B2): identity attestation + relay candidate
// ---------------------------------------------------------------------------

/// Pure compose step for the card's dynamic blocks, split from
/// [`AgentCardLive`] so it is unit-testable without process-global
/// certificate or fleet state.
///
/// - `attestation` grafts the `identity_attestation` block (see
///   [`crate::access::identity_attestation`]).
/// - `relay_candidate_url` appends one relay-classed `intendant-ws`
///   transport **last** — operator overrides and auto-detected entries
///   in `base` keep walk-order precedence (`MultiTransport` probes in
///   card order) — deduplicated against URLs the operator already
///   listed (their verbatim entry wins, unmarked).
pub(crate) fn render_card_with_dynamics(
    base: &serde_json::Value,
    attestation: Option<&crate::access::identity_attestation::DaemonIdentityAttestation>,
    relay_candidate_url: Option<&str>,
) -> serde_json::Value {
    let mut value = base.clone();
    if let Some(attestation) = attestation {
        if let Ok(block) = serde_json::to_value(attestation) {
            value["identity_attestation"] = block;
        }
    }
    if let Some(url) = relay_candidate_url {
        if let Some(transports) = value
            .get_mut("transports")
            .and_then(serde_json::Value::as_array_mut)
        {
            let already_listed = transports
                .iter()
                .any(|t| t.get("url").and_then(serde_json::Value::as_str) == Some(url));
            if !already_listed {
                transports.push(serde_json::json!({
                    "type": "intendant-ws",
                    "url": url,
                    "relay": true,
                }));
            }
        }
    }
    value
}

/// Inputs that decide one rendered card revision. Re-rendering (and
/// re-signing the attestation) happens exactly when one of them moves —
/// which is how certificate rotation re-signs on the
/// `install_fleet_certificate` hook path (B0 ruling A5): the hook swaps
/// the resolver state this key is derived from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CardRenderKey {
    access_fingerprint: Option<String>,
    fleet_fingerprint: Option<String>,
    fleet_name: Option<String>,
}

/// The live agent card: the spawn-built base plus the dynamic blocks —
/// the daemon-identity attestation over the *current* TLS leaves, and
/// the relay-mode fleet-name candidate. Serve-time state because both
/// inputs move while the gateway runs (certificate renewal; the fleet
/// name arriving from Connect registration after spawn).
pub(crate) struct AgentCardLive {
    base: serde_json::Value,
    fallback_json: Arc<String>,
    /// Injection point for the signing identity (the
    /// `hosted_control_identity_path` pattern): production wires the
    /// daemon identity store's key path; tests inject a temp path or
    /// leave `None`, which serves the card without an attestation.
    attestation_identity_path: Option<std::path::PathBuf>,
    identity: std::sync::OnceLock<Option<crate::daemon_identity::DaemonIdentity>>,
    daemon_id: Option<String>,
    access_cert_dir: std::path::PathBuf,
    /// `Some(port)` exactly when the relay candidate is advertised:
    /// `[connect] relay_enabled` AND `relay_peer_admission` (the B0
    /// ruling's OPEN-3 auto-append condition), with the port taken from
    /// the relay endpoint. The fleet name itself is read live per
    /// render — it only exists after Connect registration.
    relay_candidate_port: Option<u16>,
    cache: Mutex<Option<(CardRenderKey, Arc<String>)>>,
}

impl AgentCardLive {
    pub(crate) fn new(
        base: serde_json::Value,
        config: &WebGatewayConfig,
        access_cert_dir: std::path::PathBuf,
    ) -> Self {
        let fallback_json =
            Arc::new(serde_json::to_string(&base).unwrap_or_else(|_| "{}".to_string()));
        let relay_candidate_port = (config.connect.relay_enabled
            && config.connect.relay_peer_admission)
            .then(|| relay_public_port(config.connect.relay_endpoint.as_deref()))
            .flatten();
        Self {
            base,
            fallback_json,
            attestation_identity_path: config.attestation_identity_path.clone(),
            identity: std::sync::OnceLock::new(),
            daemon_id: config
                .connect
                .daemon_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string),
            access_cert_dir,
            relay_candidate_port,
            cache: Mutex::new(None),
        }
    }

    fn identity(&self) -> Option<&crate::daemon_identity::DaemonIdentity> {
        self.identity
            .get_or_init(|| {
                let path = self.attestation_identity_path.as_ref()?;
                match crate::daemon_identity::DaemonIdentity::load_or_create(path) {
                    Ok(identity) => Some(identity),
                    Err(e) => {
                        // Served-without-attestation is the honest
                        // degradation: identity-paired dialers then fail
                        // closed on public-name candidates (A2) instead
                        // of trusting an unattested leaf.
                        eprintln!(
                            "[agent-card] daemon identity unavailable ({e}); serving the card without an identity attestation"
                        );
                        None
                    }
                }
            })
            .as_ref()
    }

    /// This daemon's identity public key, for pairing surfaces that
    /// stamp it into approval results (the doorbell).
    pub(crate) fn identity_public_key(&self) -> Option<String> {
        self.identity()
            .map(crate::daemon_identity::DaemonIdentity::public_key_b64u)
    }

    /// The card JSON to serve right now. Cached; re-rendered (and the
    /// attestation re-signed) when the live inputs move.
    pub(crate) fn render_json(&self) -> Arc<String> {
        let access_fingerprint =
            crate::access::certs::read_server_cert_fingerprint(&self.access_cert_dir);
        let fleet_fingerprint = crate::web_tls::current_fleet_leaf_fingerprint();
        let fleet_name = self.relay_candidate_port.and_then(|_| {
            crate::fleet_cert::status_snapshot()
                .name
                .filter(|name| !name.trim().is_empty())
        });
        let key = CardRenderKey {
            access_fingerprint,
            fleet_fingerprint,
            fleet_name,
        };
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_key, json)) = cache.as_ref() {
                if *cached_key == key {
                    return json.clone();
                }
            }
        }

        let attestation = match self.identity() {
            Some(identity)
                if key.access_fingerprint.is_some() || key.fleet_fingerprint.is_some() =>
            {
                let now_unix_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                Some(crate::access::identity_attestation::sign_attestation(
                    identity,
                    self.daemon_id.as_deref(),
                    key.access_fingerprint.as_deref(),
                    key.fleet_fingerprint.as_deref(),
                    now_unix_ms,
                ))
            }
            _ => None,
        };
        let relay_url = match (&key.fleet_name, self.relay_candidate_port) {
            (Some(name), Some(port)) => Some(format!("wss://{name}:{port}/ws")),
            _ => None,
        };
        if attestation.is_none() && relay_url.is_none() {
            return self.fallback_json.clone();
        }
        let value =
            render_card_with_dynamics(&self.base, attestation.as_ref(), relay_url.as_deref());
        let json = Arc::new(serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string()));
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, json.clone()));
        json
    }
}

/// The public dial-in port of the relay, from the daemon's own
/// `[connect] relay_endpoint` (`host:port`; a bare host means 443, the
/// wss default). The relay serves dial-ins and daemon dial-backs on the
/// same listener, so the endpoint this daemon tunnels to is also where
/// peers dial its fleet name.
fn relay_public_port(relay_endpoint: Option<&str>) -> Option<u16> {
    let endpoint = relay_endpoint.map(str::trim).filter(|e| !e.is_empty())?;
    let url = url::Url::parse(&format!("wss://{endpoint}")).ok()?;
    Some(url.port().unwrap_or(443))
}

pub(crate) fn build_config_inner(
    live_provider: Option<&str>,
    live_model: Option<&str>,
    transcription_enabled: bool,
    ice_servers: Vec<crate::display::IceServer>,
    federation_allow_h264: bool,
) -> WebGatewayConfig {
    // If an explicit provider is given, use it directly.
    if let Some(provider) = live_provider {
        let model = live_model.unwrap_or(match provider {
            "openai" => "gpt-4o-realtime-preview",
            // Pre-start display label only; the resolved backing model
            // arrives on voice_status after every realtime start.
            "chatgpt" => "chatgpt-subscription-voice",
            _ => "gemini-2.5-flash-native-audio-preview-12-2025",
        });
        // The chatgpt lane's media rides WebRTC (rates are the browser
        // pipeline's concern only on the base64-PCM lanes).
        let (input_rate, output_rate) = if provider == "openai" || provider == "chatgpt" {
            (24000, 24000)
        } else {
            (16000, 24000)
        };
        return WebGatewayConfig {
            provider: provider.to_string(),
            model: model.to_string(),
            input_sample_rate: input_rate,
            output_sample_rate: output_rate,
            transcription_enabled,
            ice_servers,
            federation_allow_h264,
            ..Default::default()
        };
    }

    // If an explicit live model is given, detect provider from the model name.
    if let Some(model) = live_model {
        if model.starts_with("gpt")
            || model.starts_with("o1")
            || model.starts_with("o3")
            || model.starts_with("o4")
        {
            return WebGatewayConfig {
                provider: "openai".to_string(),
                model: model.to_string(),
                input_sample_rate: 24000,
                output_sample_rate: 24000,
                transcription_enabled,
                ice_servers,
                federation_allow_h264,
                ..Default::default()
            };
        }
        return WebGatewayConfig {
            provider: "gemini".to_string(),
            model: model.to_string(),
            input_sample_rate: 16000,
            output_sample_rate: 24000,
            transcription_enabled,
            ice_servers,
            federation_allow_h264,
            ..Default::default()
        };
    }

    // Fall back to usable-key detection (leases shadow env vars).
    if crate::credential_leases::provider_key_available("OPENAI_API_KEY")
        && !crate::credential_leases::provider_key_available("GEMINI_API_KEY")
    {
        WebGatewayConfig {
            provider: "openai".to_string(),
            model: "gpt-4o-realtime-preview".to_string(),
            input_sample_rate: 24000,
            output_sample_rate: 24000,
            transcription_enabled,
            ice_servers,
            federation_allow_h264,
            ..Default::default()
        }
    } else {
        WebGatewayConfig {
            transcription_enabled,
            ice_servers,
            federation_allow_h264,
            ..Default::default()
        }
    }
}
