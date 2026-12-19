//! The gateway listener: TLS accept + failure rate-limiting, dead-listener
//! rebind, and `spawn_web_gateway` — the accept loop and per-connection
//! demux/upgrade head. Each connection's tail work lives in named tasks:
//! websocket sessions run [`ws_inbound_task`] / [`ws_outbound_task`]
//! (`ws_session.rs`) and plain HTTP requests run [`serve_http_request`]
//! (`http_dispatch.rs`), each handed a per-connection context struct built
//! here at the spawn/call site.

use super::*;

pub(crate) const TLS_FAILURE_LOG_INTERVAL_SECS: u64 = 30;

/// Wall-clock budget for a connection to get through the pre-auth
/// handshake phase — the initial peek, the TLS handshake, and the first
/// request head (or the first ICE-TCP frame). One shared deadline spans
/// all of them, so a peer that connects and then dribbles (or sends
/// nothing) is dropped instead of pinning an accept task forever. It
/// does not apply once the connection is established: WebSocket
/// sessions, the ICE-TCP media tunnel, and HTTP keep-alive follow-ups
/// (which carry their own idle timeout) all run past it.
const PRE_AUTH_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Ceiling on connections still in that pre-auth handshake phase at
/// once. Beyond it, new connections are dropped (with a debug log)
/// rather than queued, bounding a slowloris-style flood of half-open
/// connections. Established connections have already released their
/// slot, so this never throttles live dashboards, peers, or media.
const MAX_PRE_AUTH_CONNECTIONS: usize = 256;

/// Transport edge that accepted a gateway connection.
///
/// A loopback socket address is only proof of local presence on the public
/// gateway listener. Reachability-relay dial-backs arrive on a separate
/// loopback-only listener and are explicitly marked here so their last local
/// hop can never synthesize the trusted-local dashboard principal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GatewayIngress {
    Direct,
    ReachabilityRelay,
    /// The dedicated session-MCP loopback listener: serves ONLY `/mcp`,
    /// and only to callers presenting a session-scoped `mcp_token` — never
    /// the tokenless root-capable `local_process` default, never dashboard
    /// or API routes. It exists for the sandboxed runtime's shell
    /// commands: the macOS Seatbelt loopback guard deliberately cuts the
    /// runtime off from the daemon's MAIN port (tokenless loopback there
    /// is root-equivalent — a sandbox escape), while this listener can
    /// only ever mint the calling session's own `agent_session` authority,
    /// which the session's tool loop already holds.
    SessionMcp,
}

impl GatewayIngress {
    pub(crate) fn is_reachability_relay(self) -> bool {
        matches!(self, Self::ReachabilityRelay)
    }

    pub(crate) fn is_session_mcp(self) -> bool {
        matches!(self, Self::SessionMcp)
    }
}

async fn accept_gateway_connection(
    listener: &TcpListener,
    relay_ingress_listener: Option<&TcpListener>,
    session_mcp_listener: Option<&TcpListener>,
) -> (
    GatewayIngress,
    std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>,
) {
    match (relay_ingress_listener, session_mcp_listener) {
        (Some(relay), Some(session)) => tokio::select! {
            accepted = listener.accept() => (GatewayIngress::Direct, accepted),
            accepted = relay.accept() => (GatewayIngress::ReachabilityRelay, accepted),
            accepted = session.accept() => (GatewayIngress::SessionMcp, accepted),
        },
        (Some(relay), None) => tokio::select! {
            accepted = listener.accept() => (GatewayIngress::Direct, accepted),
            accepted = relay.accept() => (GatewayIngress::ReachabilityRelay, accepted),
        },
        (None, Some(session)) => tokio::select! {
            accepted = listener.accept() => (GatewayIngress::Direct, accepted),
            accepted = session.accept() => (GatewayIngress::SessionMcp, accepted),
        },
        (None, None) => (GatewayIngress::Direct, listener.accept().await),
    }
}

async fn read_relay_source_bucket(
    stream: &mut tokio::net::TcpStream,
    handshake_deadline: tokio::time::Instant,
) -> Option<String> {
    use tokio::io::AsyncReadExt as _;

    let deadline = std::cmp::min(
        handshake_deadline,
        tokio::time::Instant::now() + std::time::Duration::from_secs(2),
    );
    let mut line = Vec::with_capacity(52);
    let mut byte = [0u8; 1];
    loop {
        match tokio::time::timeout_at(deadline, stream.read_exact(&mut byte)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => return None,
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > crate::relay_tunnel::GATEWAY_RELAY_SOURCE_MAX_BYTES {
            return None;
        }
    }
    let line = std::str::from_utf8(&line).ok()?;
    let (magic, bucket) = line.split_once(' ')?;
    if magic != crate::relay_tunnel::GATEWAY_RELAY_SOURCE_MAGIC
        || bucket.len() != 43
        || !bucket
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some(bucket.to_string())
}

/// Bind the dedicated session-MCP loopback listener (see
/// [`GatewayIngress::SessionMcp`]) and record its port for the supervised
/// native launch arm. IPv4 loopback, kernel-assigned port; the injected
/// bootstrap URL names `127.0.0.1` so the sandboxed client never depends
/// on `localhost` resolution order. Failure is non-fatal: without the
/// listener, native in-runtime `ctl` degrades to unattributed writes
/// exactly as before this listener existed.
fn bind_session_mcp_ingress() -> Option<TcpListener> {
    let socket = match tokio::net::TcpSocket::new_v4() {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("[web_gateway] failed to create session-mcp ingress socket: {error}");
            return None;
        }
    };
    if let Err(error) = socket.bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0))) {
        eprintln!("[web_gateway] failed to bind session-mcp loopback ingress: {error}");
        return None;
    }
    match socket.listen(128) {
        Ok(listener) => {
            if let Ok(addr) = listener.local_addr() {
                super::mcp_gate::record_session_mcp_port(addr.port());
            }
            Some(listener)
        }
        Err(error) => {
            eprintln!("[web_gateway] failed to listen on session-mcp ingress: {error}");
            None
        }
    }
}

fn bind_relay_gateway_ingress(config: &crate::project::ConnectConfig) -> Option<TcpListener> {
    if !config.relay_enabled {
        return None;
    }
    let socket = match tokio::net::TcpSocket::new_v4() {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("[relay] failed to create dedicated gateway ingress: {error}");
            return None;
        }
    };
    if let Err(error) = socket.bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0))) {
        eprintln!("[relay] failed to bind dedicated loopback gateway ingress: {error}");
        return None;
    }
    match socket.listen(128) {
        Ok(listener) => Some(listener),
        Err(error) => {
            eprintln!("[relay] failed to listen on dedicated gateway ingress: {error}");
            None
        }
    }
}

/// Size cap for the rate-limiter map: entries are keyed by
/// `kind|peer|detail`, so an internet-exposed port collects one entry per
/// distinct scanner address for the daemon's lifetime. At the cap, entries
/// stale for a full log interval are swept; if everything is somehow live,
/// the map is reset (worst case: one duplicate log line per key).
pub(crate) const TLS_FAILURE_LOG_MAX_ENTRIES: usize = 4096;

#[derive(Debug)]
pub(crate) struct TlsFailureLogEntry {
    last_logged: std::time::Instant,
    /// Updated on EVERY hit, suppressed ones included — the eviction
    /// signal. `last_logged` alone is recency-BLIND for a continuously
    /// hot suppressed key (it never re-logs inside the window), which
    /// made exactly the keys the limiter exists for look "oldest".
    last_seen: std::time::Instant,
    suppressed: u64,
}

pub(crate) type TlsFailureLogState = Arc<Mutex<HashMap<String, TlsFailureLogEntry>>>;

pub(crate) fn log_tls_failure_rate_limited(
    state: &TlsFailureLogState,
    peer: &str,
    kind: &str,
    detail: &str,
) {
    let now = std::time::Instant::now();
    let key = format!("{kind}|{peer}|{detail}");
    let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= TLS_FAILURE_LOG_MAX_ENTRIES && !map.contains_key(&key) {
        map.retain(|_, entry| {
            now.duration_since(entry.last_seen)
                < std::time::Duration::from_secs(TLS_FAILURE_LOG_INTERVAL_SECS)
        });
        if map.len() >= TLS_FAILURE_LOG_MAX_ENTRIES {
            // Everything is inside the window (key churn): evict the
            // least-recently-SEEN entries down to half the cap instead of
            // clearing — a clear-all would wipe the HOT keys' suppression
            // state and let them log again every churn cycle. Log-budget
            // only, so the sort on this rare overflow path is fine.
            let mut by_age: Vec<(String, std::time::Instant)> = map
                .iter()
                .map(|(key, entry)| (key.clone(), entry.last_seen))
                .collect();
            by_age.sort_by_key(|(_, last_seen)| *last_seen);
            let excess = map.len().saturating_sub(TLS_FAILURE_LOG_MAX_ENTRIES / 2);
            for (stale_key, _) in by_age.into_iter().take(excess) {
                map.remove(&stale_key);
            }
        }
    }
    match map.get_mut(&key) {
        Some(entry)
            if now.duration_since(entry.last_logged)
                < std::time::Duration::from_secs(TLS_FAILURE_LOG_INTERVAL_SECS) =>
        {
            entry.last_seen = now;
            entry.suppressed = entry.suppressed.saturating_add(1);
        }
        Some(entry) => {
            let suppressed = entry.suppressed;
            entry.last_logged = now;
            entry.last_seen = now;
            entry.suppressed = 0;
            drop(map);
            if suppressed > 0 {
                eprintln!(
                    "[web_gateway] {kind} from {peer}: {detail} \
                     (suppressed {suppressed} repeats in the last {TLS_FAILURE_LOG_INTERVAL_SECS}s)"
                );
            } else {
                eprintln!("[web_gateway] {kind} from {peer}: {detail}");
            }
        }
        None => {
            map.insert(
                key,
                TlsFailureLogEntry {
                    last_logged: now,
                    last_seen: now,
                    suppressed: 0,
                },
            );
            drop(map);
            eprintln!("[web_gateway] {kind} from {peer}: {detail}");
        }
    }
}

#[cfg(test)]
mod tls_log_budget_tests {
    use super::*;

    /// A continuously hot key whose repeats are all SUPPRESSED (so its
    /// `last_logged` never moves) must survive an overflow eviction —
    /// evicting by log recency instead of seen recency recreated the
    /// original per-cycle log flood for exactly the hottest keys.
    #[test]
    fn overflow_eviction_keeps_hot_suppressed_keys() {
        let state: TlsFailureLogState = Arc::new(Mutex::new(HashMap::new()));
        log_tls_failure_rate_limited(&state, "10.0.0.1:1", "tls handshake failed", "hot");
        // Churn: distinct scanner keys fill the map to the cap.
        for index in 0..(TLS_FAILURE_LOG_MAX_ENTRIES - 1) {
            log_tls_failure_rate_limited(
                &state,
                &format!("10.0.{}.{}:2", index / 256, index % 256),
                "tls handshake failed",
                "churn",
            );
        }
        // The hot key keeps hitting — suppressed (inside the interval),
        // so only `last_seen` moves.
        log_tls_failure_rate_limited(&state, "10.0.0.1:1", "tls handshake failed", "hot");
        {
            let map = state.lock().unwrap();
            assert_eq!(map.len(), TLS_FAILURE_LOG_MAX_ENTRIES);
            let hot = map
                .get("tls handshake failed|10.0.0.1:1|hot")
                .expect("hot key present before overflow");
            assert_eq!(hot.suppressed, 1, "second hit rides suppression");
        }
        // One more distinct key overflows the cap and triggers eviction.
        log_tls_failure_rate_limited(&state, "10.9.9.9:3", "tls handshake failed", "overflow");
        let map = state.lock().unwrap();
        assert!(
            map.len() <= TLS_FAILURE_LOG_MAX_ENTRIES / 2 + 1,
            "eviction trims to half cap (+ the new key), got {}",
            map.len()
        );
        let hot = map
            .get("tls handshake failed|10.0.0.1:1|hot")
            .expect("hot suppressed key must survive eviction");
        assert_eq!(
            hot.suppressed, 1,
            "suppression state rides through the eviction"
        );
    }
}

/// Apply a dashboard-control authority request only while its display is
/// present in the live registry. The active-session and registry read guards
/// stay held through the synchronous authority mutation, so a concurrent
/// session replacement or display removal cannot clear the display and then
/// lose a race to a stale grant. `try_read` keeps this synchronous bridge
/// non-blocking; contention rejects the request closed and the user can retry.
fn apply_dashboard_grant_for_existing_display(
    shared_session: &SharedActiveSession,
    display_id: u32,
    include_private: bool,
    session_id: &str,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> bool {
    let Ok(session) = shared_session.try_read() else {
        return false;
    };
    let Some(session_registry) = session.session_registry.as_ref() else {
        return false;
    };
    let Ok(registry) = session_registry.try_read() else {
        return false;
    };
    let display_exists = if include_private {
        registry.get_any(display_id).is_some()
    } else {
        registry.get(display_id).is_some()
    };
    if !display_exists {
        return false;
    }
    apply_grant_input_authority_dashboard_control(
        display_id,
        session_id.to_string(),
        authority,
        authority_change_tx,
    );
    true
}

#[cfg(test)]
mod authority_grant_validation_tests {
    use super::*;

    struct AuthorityTestDisplayBackend;

    #[async_trait::async_trait]
    impl crate::display::DisplayBackend for AuthorityTestDisplayBackend {
        async fn start_capture(
            &self,
            _fps: u32,
        ) -> Result<mpsc::Receiver<crate::display::Frame>, crate::error::CallerError> {
            let (_tx, rx) = mpsc::channel(1);
            Ok(rx)
        }

        async fn stop_capture(&self) {}

        async fn inject_input(
            &self,
            _event: crate::display::InputEvent,
        ) -> Result<(), crate::error::CallerError> {
            Ok(())
        }

        fn resolution(&self) -> (u32, u32) {
            (64, 64)
        }

        fn kind(&self) -> &'static str {
            "authority-test"
        }
    }

    #[test]
    fn nonexistent_dashboard_authority_requests_do_not_grow_global_maps() {
        let session_registry = Arc::new(tokio::sync::RwLock::new(
            crate::display::SessionRegistry::new(),
        ));
        let shared_session = ActiveSessionState::empty();
        shared_session
            .try_write()
            .expect("fresh active session is uncontended")
            .session_registry = Some(Arc::clone(&session_registry));
        let authority = Arc::new(DisplayInputAuthority::default());
        let (change_tx, mut change_rx) = broadcast::channel(8);

        for display_id in 1..=2_048 {
            assert!(!apply_dashboard_grant_for_existing_display(
                &shared_session,
                display_id,
                false,
                "dashboard-session",
                &authority,
                &change_tx,
            ));
        }

        assert_eq!(authority.tracked_entry_counts(), (0, 0));
        assert!(
            change_rx.try_recv().is_err(),
            "rejected requests must not publish authority changes"
        );

        let private = Arc::new(crate::display::DisplaySession::new(
            9,
            Arc::new(AuthorityTestDisplayBackend),
        ));
        private.set_agent_visible(false);
        session_registry
            .try_write()
            .expect("registry is uncontended")
            .insert(9, private);
        assert!(!apply_dashboard_grant_for_existing_display(
            &shared_session,
            9,
            false,
            "non-owner-session",
            &authority,
            &change_tx,
        ));
        assert!(apply_dashboard_grant_for_existing_display(
            &shared_session,
            9,
            true,
            "owner-session",
            &authority,
            &change_tx,
        ));
    }
}

// Exact fork baselines are a synchronous `/api/sessions` refinement. The scanner
// below parses compact Codex token lines without materializing full JSON values.
// Exact fork baselines come from scanning the parent's log (results
// persist per file-state in the codex-parent-baseline namespace, so each
// scan happens once). The per-file cap covers the largest observed
// rollouts; parents past the per-build budget pick up their baseline on a
// later list pass.

pub(crate) use intendant_core::net::{
    rebind_dead_tcp_listener, should_continue_after_accept_error, FATAL_ACCEPT_REBIND_THRESHOLD,
};

#[cfg(not(test))]
fn default_access_cert_dir() -> std::path::PathBuf {
    crate::access::backend::select_backend().cert_dir()
}

/// Unit-test callers historically reached the production wrapper and thereby
/// read the runner's live access store. Keep those transport tests isolated by
/// giving every gateway its own temp store, removed when the test that spawned
/// the gateway finishes (a process-lifetime static never drops, which left one
/// store per test gateway behind in the temp dir). Tests that need a populated
/// store use `spawn_web_gateway_from_cert_dir` explicitly.
#[cfg(test)]
fn default_access_cert_dir() -> std::path::PathBuf {
    crate::test_support::thread_scratch_dir("intendant-test-access-store-")
}

/// The state root the gateway's persisted caches (worktree scan mirror)
/// live under. Production resolves the real state root here at the
/// transport edge; unit-test gateways get one isolated per-process temp
/// root instead — same discipline as [`default_access_cert_dir`] above,
/// and necessary for the same reason: `intendant-core` compiles without
/// `cfg(test)` in this crate's test binary, so the ambient
/// `intendant_home()` would resolve (and CREATE) the runner's live
/// `~/.intendant` from tests.
#[cfg(not(test))]
fn gateway_state_root() -> std::path::PathBuf {
    crate::platform::intendant_home()
}

#[cfg(test)]
fn gateway_state_root() -> std::path::PathBuf {
    static TEST_ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    TEST_ROOT
        .get_or_init(|| tempfile::tempdir().expect("create isolated gateway state root"))
        .path()
        .to_path_buf()
}

#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
pub fn spawn_web_gateway(
    listener: TcpListener,
    bus: EventBus,
    broadcast_tx: broadcast::Sender<String>,
    config: WebGatewayConfig,
    shared_session: SharedActiveSession,
    transcriber: Option<Arc<dyn crate::transcription::Transcriber>>,
    task_tx: Option<tokio::sync::mpsc::Sender<presence_core::TaskEnvelope>>,
    project_root: Option<std::path::PathBuf>,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    peer_registry: Option<crate::peer::PeerRegistry>,
    advertise_urls: Vec<String>,
    inbound_bearer_token: Option<String>,
    local_card_auth: crate::peer::AuthRequirements,
    tls_client_cert_required: bool,
    tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
    voice_broker: Option<Arc<crate::voice_broker::VoiceBroker>>,
) -> tokio::task::JoinHandle<()> {
    spawn_web_gateway_from_cert_dir(
        listener,
        bus,
        broadcast_tx,
        config,
        shared_session,
        transcriber,
        task_tx,
        project_root,
        mcp_server,
        peer_registry,
        advertise_urls,
        inbound_bearer_token,
        local_card_auth,
        tls_client_cert_required,
        tls_acceptor,
        voice_broker,
        default_access_cert_dir(),
    )
}

/// Spawn a gateway against an explicit access-certificate store.
///
/// Production resolves the installed platform store in [`spawn_web_gateway`].
/// Keeping the path explicit below that transport edge makes request IAM and
/// peer-identity resolution testable without reading the runner's real home.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_web_gateway_from_cert_dir(
    listener: TcpListener,
    bus: EventBus,
    broadcast_tx: broadcast::Sender<String>,
    config: WebGatewayConfig,
    shared_session: SharedActiveSession,
    transcriber: Option<Arc<dyn crate::transcription::Transcriber>>,
    task_tx: Option<tokio::sync::mpsc::Sender<presence_core::TaskEnvelope>>,
    project_root: Option<std::path::PathBuf>,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    peer_registry: Option<crate::peer::PeerRegistry>,
    advertise_urls: Vec<String>,
    // Inbound bearer token enforcement. When `Some`, federation REST
    // endpoints (/api/peers*, /api/coordinator/*, /api/sessions)
    // require `Authorization: Bearer <token>` matching the configured
    // value; missing or wrong token returns 401. When `None`, no
    // application-layer auth is enforced — the operator's expected to
    // rely on transport security (mTLS proxy, tailnet, loopback).
    // Sourced from `[server.auth] bearer_token` in intendant.toml.
    //
    // /.well-known/agent-card.json, /config, the dashboard HTML, and static
    // assets are intentionally exempt. /ws is enforced separately below:
    // daemons use Authorization, browsers use a ?token= query parameter, and
    // every browser Origin must be the daemon's own or the signed app scheme.
    inbound_bearer_token: Option<String>,
    // What to advertise in the local Agent Card's `auth` field —
    // tells connecting peers what wire-layer (transport) and
    // application-layer (bearer) auth they need to satisfy.
    // Built by `crate::main::build_local_advertised_auth` from
    // `[server.auth] advertised_transport` (`"none"` /
    // `"mutual-tls"` / `"pin-self-cert"`) and
    // `[server.auth] bearer_token`. The `pin-self-cert` path reads
    // the daemon's own `server.crt` from the access cert dir and
    // pre-fills the fingerprint so operators don't have to compute
    // it manually.
    //
    // Test call sites pass `AuthRequirements::none()` since they
    // don't exercise the advertise path; production call sites in
    // main.rs build the requirements from the project config.
    local_card_auth: crate::peer::AuthRequirements,
    // When true, the TLS layer may complete without a client certificate so
    // authority-free shell/discovery bytes and public access-request doors
    // remain reachable. Protected HTTP and every WS path still require a
    // rustls-verified client certificate (or authenticated peer identity).
    tls_client_cert_required: bool,
    // Native TLS for the dashboard. `Some(acceptor)` (built in main.rs
    // from `[server.tls]` / `--tls`) makes the per-connection demux wrap
    // any connection whose first bytes are a TLS ClientHello, serving the
    // dashboard over HTTPS/WSS. `None` (the default) preserves the
    // current plain-HTTP behavior. Either way the raw ICE-TCP (STUN-
    // framed) demux branch is unaffected — TLS is distinguished by its
    // `0x16` handshake-record first byte, which is disjoint from both the
    // STUN length-prefix and HTTP method bytes.
    tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
    voice_broker: Option<Arc<crate::voice_broker::VoiceBroker>>,
    access_cert_dir: std::path::PathBuf,
) -> tokio::task::JoinHandle<()> {
    let relay_ingress_listener = bind_relay_gateway_ingress(&config.connect);
    spawn_web_gateway_from_cert_dir_with_relay_listener(
        listener,
        bus,
        broadcast_tx,
        config,
        shared_session,
        transcriber,
        task_tx,
        project_root,
        mcp_server,
        peer_registry,
        advertise_urls,
        inbound_bearer_token,
        local_card_auth,
        tls_client_cert_required,
        tls_acceptor,
        voice_broker,
        access_cert_dir,
        relay_ingress_listener,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_web_gateway_from_cert_dir_with_relay_listener(
    listener: TcpListener,
    bus: EventBus,
    broadcast_tx: broadcast::Sender<String>,
    config: WebGatewayConfig,
    shared_session: SharedActiveSession,
    transcriber: Option<Arc<dyn crate::transcription::Transcriber>>,
    task_tx: Option<tokio::sync::mpsc::Sender<presence_core::TaskEnvelope>>,
    project_root: Option<std::path::PathBuf>,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    peer_registry: Option<crate::peer::PeerRegistry>,
    advertise_urls: Vec<String>,
    inbound_bearer_token: Option<String>,
    local_card_auth: crate::peer::AuthRequirements,
    tls_client_cert_required: bool,
    tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
    voice_broker: Option<Arc<crate::voice_broker::VoiceBroker>>,
    access_cert_dir: std::path::PathBuf,
    relay_ingress_listener: Option<TcpListener>,
) -> tokio::task::JoinHandle<()> {
    bus.macos_monitors
        .task_browsers
        .configure(access_cert_dir.clone());
    let config_json = serde_json::to_string(&config).unwrap_or_else(|_| "{}".to_string());
    let peer_access_request_config = config.peer_access_requests.clone();
    let display_media_relay_configured = config.ice_servers.iter().any(|server| {
        server
            .urls
            .iter()
            .any(|url| matches!(url.split(':').next(), Some("turn" | "turns")))
    });
    let custom_domain_configured = config
        .connect
        .custom_domain
        .validated()
        .ok()
        .flatten()
        .is_some();
    let public_control_configured =
        config.connect.hosted_control_enabled || custom_domain_configured;
    let hosted_control_daemon_label = if public_control_configured {
        config
            .hosted_control_daemon_label
            .clone()
            .unwrap_or_else(crate::access::resolve_host_label)
    } else {
        String::new()
    };
    let hosted_control = Arc::new(crate::access::hosted_control::HostedControlRuntime::new(
        public_control_configured,
        access_cert_dir.clone(),
        config.hosted_control_identity_path.as_deref(),
        config.connect.daemon_id.as_deref(),
        hosted_control_daemon_label,
        display_media_relay_configured,
    ));
    if let Some(registry) = peer_registry.clone() {
        crate::peer::certificate_witness::spawn_certificate_witness_loop(
            Arc::clone(&hosted_control),
            registry,
        );
    }
    // Cache the most recent worktree inventory scan. Scanning can walk
    // large worktree directories for disk-size accounting, so the
    // dashboard explicitly triggers refreshes instead of doing it on
    // every GET. Shared by HTTP and the dashboard WebRTC control tunnel,
    // mirrored to disk so a restarted daemon serves the previous scan
    // instead of forcing the pane into a blocking full rescan.
    let worktree_inventory_cache =
        Arc::new(crate::worktree_inventory::WorktreeScanCache::new(Some(
            crate::worktree_inventory::WorktreeScanCache::default_disk_path(
                &gateway_state_root(),
                project_root.as_deref(),
            ),
        )));

    // Build the local Agent Card from live runtime state so
    // `/.well-known/agent-card.json` can serve it. The transport URLs
    // come from [`resolve_advertise_urls`], which uses operator
    // overrides verbatim when provided and otherwise falls back to a
    // single auto-detected URL derived from the listener's bind
    // address. Multiple URLs let one daemon advertise itself reachable
    // via several paths (LAN IP, Tailscale, host port-forward, etc.)
    // — the connecting peer probes them in order.
    //
    // TLS state drives the advertised scheme: when a TLS acceptor is
    // present the dashboard is HTTPS/WSS-only (strict demux below), so
    // auto-detected URLs must be `wss://`, not `ws://`, or peers handed a
    // `ws://` URL would be refused.
    let advertise_urls = resolve_advertise_urls(
        listener.local_addr().ok(),
        &advertise_urls,
        tls_acceptor.is_some(),
    );
    let agent_card = build_local_agent_card(advertise_urls, local_card_auth);
    let mut agent_card_value =
        serde_json::to_value(&agent_card).unwrap_or_else(|_| serde_json::json!({}));
    // Phase 7: the signed card names the rendezvous this daemon actually
    // polls, so browsers learn the signaling base from the daemon record
    // instead of assuming the default hosted instance.
    if config.connect.enabled {
        if let Some(base) = config
            .connect
            .rendezvous_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            agent_card_value["rendezvous_base"] =
                serde_json::Value::String(base.trim_end_matches('/').to_string());
            if let Some(id) = config
                .connect
                .daemon_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                agent_card_value["connect_daemon_id"] = serde_json::Value::String(id.to_string());
            }
        }
    }
    // Live card renderer (RC-B2): the spawn-built base above plus the
    // dynamic blocks — the daemon-identity attestation over the current
    // TLS leaves and the relay-mode fleet-name candidate — re-rendered
    // when those inputs move (certificate renewal, Connect registration).
    let agent_card_live = Arc::new(AgentCardLive::new(
        agent_card_value.clone(),
        &config,
        access_cert_dir.clone(),
    ));
    // Arc'd once at spawn: the per-request `HttpRequestCtx` rebuild used to
    // deep-clone this multi-KB JSON tree for every request since keep-alive.
    let agent_card_value_for_targets = Arc::new(agent_card_value.clone());
    let bootstrap_caches = crate::dashboard_control::DashboardBootstrapCaches::default();

    // Warm the session list in the background so the first dashboard
    // request doesn't pay the initial scan. The persistent per-session
    // index makes this mostly stat calls + one parallel index sweep; the
    // results land in the ordinary response caches.
    //
    // Not under test: unit tests spawn hundreds of gateways, and the warm
    // scan walks the REAL ~/.intendant of whoever runs the tests — on a
    // dev box with a long session history that is a stat storm per test
    // (the dominant cost of the whole suite before this gate) and a
    // hermeticity leak. Tests that exercise session lists inject their
    // own home via list_sessions_from_home.
    #[cfg(not(test))]
    tokio::task::spawn_blocking(|| {
        preload_session_index();
        // 600 matches the dashboard's default recent-list request size;
        // the unlimited list feeds the Stats tab's usage view. Sequential
        // so the second scan reuses everything the first one warmed.
        let _ = cached_list_sessions_with_limit(SESSION_LIST_STREAM_QUICK_LIMIT);
        let _ = cached_list_sessions();
    });

    // Pre-build ICE config for WebRTC display sessions from the gateway config.
    let ice_config = crate::display::IceConfig {
        ice_servers: config.ice_servers.clone(),
    };

    // Shared ICE-TCP peer registry + advertised TCP port.
    //
    // We multiplex ICE-TCP onto the HTTP listener port: the per-connection
    // accept handler (later in this function) peeks every accepted TCP
    // connection's first bytes to tell HTTP vs. WebSocket vs. STUN-framed
    // traffic apart. STUN traffic is read through one RFC 4571 frame and
    // handed to this registry, which demuxes to the matching peer by the
    // STUN USERNAME's local-ufrag half. The advertised TCP candidate port
    // is the HTTP port itself, so ICE-TCP flows through the exact same
    // tunnel/port-forward that already carries the dashboard — users
    // don't configure anything extra beyond what the dashboard already
    // requires.
    let http_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let tcp_peer_registry = crate::display::webrtc::TcpPeerRegistry::new();
    let tcp_advertised_port: Option<u16> = if http_port != 0 {
        Some(http_port)
    } else {
        None
    };
    let peer_file_transfer_registry =
        Arc::new(crate::peer_file_transfer::PeerFileTransferRegistry::new(
            ice_config.clone(),
            bus.clone(),
            Arc::clone(&tcp_peer_registry),
        ));

    // Slice 3b: TCP relay registry for primary-as-media-relay. When
    // a federated WebRTC `Answer` flows from a peer back to the
    // browser, the translator (below) extracts the peer's ICE ufrag
    // from the SDP, resolves the peer's outbound TCP address, and
    // registers the mapping here. The accept loop (below) then
    // dispatches incoming STUN-framed TCP connections whose ufrag
    // matches an entry to the relay byte-forwarding path instead of
    // the local WebRtcPeer path — the primary opens a fresh TCP
    // connection to the peer and shuttles bytes between browser and
    // peer until either side closes. Browser ICE treats this as a
    // TCP candidate alongside the peer's direct candidate; direct
    // wins on reachable topologies, relay covers the browser-can-
    // only-reach-primary case (e.g. hypervisor-isolated VMs).
    let tcp_relay_registry = crate::display::webrtc::TcpRelayRegistry::new();

    // Primary's relay TCP URL, used to inject a relay candidate into
    // forwarded `Answer` SDPs. Derived from the agent card's first
    // IntendantWs transport — that's the URL the primary advertises
    // to peers, which on most deployments is also what browsers use
    // to reach the primary. Stored as a string so DNS resolution
    // happens lazily at per-Answer rewrite time rather than once at
    // startup (hostnames may not resolve at boot for Tailscale /
    // mDNS / etc).
    let relay_advertise_url: Option<String> = agent_card.transports.iter().find_map(|t| match t {
        crate::peer::TransportSpec::IntendantWs { url, .. } => Some(url.clone()),
        _ => None,
    });

    // Inject content-hash version into WASM/JS URLs for cache-busting.
    let v = asset_version().to_string();
    let session_provider = config.provider.clone();
    let session_model = config.model.clone();
    let voice_debug = Arc::new(Mutex::new(VoiceDebugState::default()));
    let active_presence: Arc<Mutex<Option<ActivePresence>>> = Arc::new(Mutex::new(None));
    // Bind the ChatGPT-lane voice broker to this gateway's collaborators:
    // the owner anchor is "this connection holds the active presence
    // slot right now", probed live at call start and again at every
    // authority-bearing dispatch.
    if let Some(broker) = voice_broker.as_ref() {
        let probe_slot = active_presence.clone();
        broker.wire(crate::voice_broker::VoiceBrokerWiring {
            shared_session: shared_session.clone(),
            task_tx: task_tx.clone(),
            anchor_probe: Arc::new(move |conn: &str| {
                probe_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .map(|a| a.connection_id == conn)
                    .unwrap_or(false)
            }),
        });
    }
    // Per-display input authority (phase 5).  Entry absence = unclaimed
    // (any connection can input — pre-phase-5 default); entry presence =
    // exclusive ownership by that one `connection_id`.
    //
    // Synchronous `StdRwLock` (5a.1): the WebRTC data-channel input
    // handler in `intendant-display`'s `handle_offer_pool_mode` is an
    // `Arc<dyn Fn(InputEvent) + Send + Sync>` invoked from rtc's sync
    // receive context, and reads this map through the per-peer
    // `input_authorized` closure each time an event arrives.  Tokio's
    // RwLock can't be read from sync code without `block_on`; std's
    // can.  The map is small, write-rare (grant/release/WS-close only),
    // read-frequent on the hot input path; std::sync::RwLock is the
    // correct lock here.
    let display_input_authority = Arc::new(DisplayInputAuthority::default());

    // Tab presence (Access pane): live connections on both event lanes,
    // with voice/input ownership joined from the two handles above at
    // query time. The /ws lane registers below at accept; the control
    // tunnel registers inside DashboardControlRegistry's answer/close.
    let dashboard_tabs =
        DashboardTabsRegistry::new(active_presence.clone(), display_input_authority.clone());

    // Phase 5a.1 authority transition channel.  Each per-connection
    // outbound task subscribes; emit sites are the Request/Release
    // ControlMsg handlers, transport cleanup, and the synchronous display
    // registry lifecycle observer installed before the accept loop starts.
    let (authority_change_tx, _authority_change_rx0) =
        broadcast::channel::<DisplayInputAuthorityChange>(AUTHORITY_CHANGE_CAPACITY);

    let (dashboard_authority_change_tx, _dashboard_authority_change_rx0) =
        broadcast::channel::<u32>(AUTHORITY_CHANGE_CAPACITY);
    {
        let mut authority_change_rx = authority_change_tx.subscribe();
        let dashboard_authority_change_tx = dashboard_authority_change_tx.clone();
        let authority_shared_session = shared_session.clone();
        let observer_authority = Arc::clone(&display_input_authority);
        tokio::spawn(async move {
            let mut last_holders: HashMap<u32, DisplayInputHolder> = HashMap::new();
            loop {
                match authority_change_rx.recv().await {
                    Ok(change) => {
                        // Mutation and broadcast are intentionally separated so
                        // no channel send happens under the hot holder lock.
                        // A concurrent newer mutation can therefore broadcast
                        // first; never regress derived state to its stale event.
                        if !change.is_current(&observer_authority) {
                            continue;
                        }
                        let identity_changed =
                            match (last_holders.get(&change.display_id), change.holder.as_ref()) {
                                (Some(previous), Some(current)) => !previous.same_identity(current),
                                (None, None) => false,
                                _ => true,
                            };
                        match change.holder.as_ref() {
                            Some(holder) => {
                                last_holders.insert(change.display_id, holder.clone());
                            }
                            None => {
                                last_holders.remove(&change.display_id);
                            }
                        }
                        // Every holder transition advances the display input
                        // epoch and clears its backlog, even when no native
                        // edge is held yet. Otherwise a queued A event could
                        // survive a fast A -> B -> A sequence and become true
                        // under A's identity-only guard again.
                        if identity_changed {
                            let session_registry = authority_shared_session
                                .read()
                                .await
                                .session_registry
                                .clone();
                            if let Some(session_registry) = session_registry {
                                if let Some(session) =
                                    session_registry.read().await.get_any(change.display_id)
                                {
                                    session.reset_browser_input_before_authority_revision(
                                        change.revision,
                                        "display input authority changed",
                                    );
                                }
                            }
                        }
                        let _ = dashboard_authority_change_tx.send(change.display_id);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        last_holders.clear();
                        let session_registry = authority_shared_session
                            .read()
                            .await
                            .session_registry
                            .clone();
                        if let Some(session_registry) = session_registry {
                            let sessions = {
                                let registry = session_registry.read().await;
                                registry
                                    .all_display_ids()
                                    .into_iter()
                                    .filter_map(|display_id| {
                                        registry
                                            .get_any(display_id)
                                            .map(|session| (display_id, session))
                                    })
                                    .collect::<Vec<_>>()
                            };
                            for (display_id, session) in sessions {
                                let revision = observer_authority
                                    .revision(display_id)
                                    .load(Ordering::SeqCst);
                                session.reset_browser_input_before_authority_revision(
                                    revision,
                                    "display input authority updates were lost",
                                );
                            }
                        }
                    }
                }
            }
        });
    }

    let dashboard_display_authority = {
        let snapshot_authority = Arc::clone(&display_input_authority);
        let state_authority = Arc::clone(&display_input_authority);
        let request_authority = Arc::clone(&display_input_authority);
        let request_change_tx = authority_change_tx.clone();
        let request_shared_session = shared_session.clone();
        let release_authority = Arc::clone(&display_input_authority);
        let release_change_tx = authority_change_tx.clone();
        let input_authority = Arc::clone(&display_input_authority);
        let input_revision_authority = Arc::clone(&display_input_authority);
        let cleanup_authority = Arc::clone(&display_input_authority);
        let cleanup_change_tx = authority_change_tx.clone();
        let subscribe_tx = dashboard_authority_change_tx.clone();
        crate::dashboard_control::DashboardDisplayAuthorityBridge::new(
            move |session_id, display_ids| {
                dashboard_control_authority_snapshot_frames(
                    session_id,
                    display_ids,
                    &snapshot_authority,
                )
            },
            move |session_id, display_id| {
                Some(dashboard_control_authority_state_frame(
                    session_id,
                    display_id,
                    &state_authority,
                ))
            },
            move |session_id, display_id, include_private| {
                if !apply_dashboard_grant_for_existing_display(
                    &request_shared_session,
                    display_id,
                    include_private,
                    session_id,
                    &request_authority,
                    &request_change_tx,
                ) {
                    return Vec::new();
                }
                vec![dashboard_control_authority_state_frame(
                    session_id,
                    display_id,
                    &request_authority,
                )]
            },
            move |session_id, display_id| {
                apply_release_input_authority_dashboard_control(
                    display_id,
                    session_id,
                    &release_authority,
                    &release_change_tx,
                );
                vec![dashboard_control_authority_state_frame(
                    session_id,
                    display_id,
                    &release_authority,
                )]
            },
            move |session_id, display_id| {
                dashboard_control_input_authorized(session_id, display_id, &input_authority)
            },
            move |display_id| input_revision_authority.revision(display_id),
            move |session_id| {
                apply_dashboard_control_close_input_authority(
                    session_id,
                    &cleanup_authority,
                    &cleanup_change_tx,
                );
            },
            move || subscribe_tx.subscribe(),
        )
    };

    // Process-wide registry of standalone shell PTY sessions, keyed by
    // (host_id, terminal_id). Lives as long as the web gateway task and
    // is cloned into each per-connection handler so reconnects reattach
    // to existing shells. Keyed on host_id even though there's only one
    // host today so multi-host phase 1 can add siblings without refactor.
    let terminal_registry: Arc<crate::terminal::TerminalRegistry> = Arc::new(
        crate::terminal::TerminalRegistry::new(project_root.clone().unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        }))
        .with_command_log(crate::command_log::default_root()),
    );
    if let Some(runtime) = mcp_server
        .as_ref()
        .and_then(|server| server.handover_runtime_now())
    {
        terminal_registry.bind_handover(&runtime);
        runtime.set_terminal_registry(&terminal_registry);
    }
    // The MCP terminal tool family shares the same pool: a shell opened
    // over MCP is attachable from the dashboard and vice versa.
    if let Some(server) = mcp_server.as_ref() {
        if !server.set_terminal_registry_now(terminal_registry.clone()) {
            eprintln!(
                "[web_gateway] terminal registry not wired into MCP state (lock contended at \
                 boot) — terminal tools will answer unavailable"
            );
        }
    }

    let dashboard_presence = {
        let connect_active_presence = active_presence.clone();
        let connect_voice_debug = voice_debug.clone();
        let connect_shared_session = shared_session.clone();
        let connect_bus = bus.clone();
        let connect_provider = config.provider.clone();
        let connect_model = config.model.clone();

        let disconnect_active_presence = active_presence.clone();
        let disconnect_voice_debug = voice_debug.clone();
        let disconnect_shared_session = shared_session.clone();
        let disconnect_bus = bus.clone();

        let make_active_presence = active_presence.clone();
        let make_voice_debug = voice_debug.clone();
        let make_shared_session = shared_session.clone();
        let make_bus = bus.clone();
        let make_provider = config.provider.clone();
        let make_model = config.model.clone();

        let cleanup_active_presence = active_presence.clone();
        let cleanup_voice_debug = voice_debug.clone();
        let cleanup_shared_session = shared_session.clone();
        let cleanup_bus = bus.clone();

        let log_voice_debug = voice_debug.clone();

        crate::dashboard_control::DashboardPresenceBridge::new(
            move |request| {
                Box::pin(dashboard_control_presence_connect(
                    request,
                    connect_active_presence.clone(),
                    connect_voice_debug.clone(),
                    connect_shared_session.clone(),
                    connect_bus.clone(),
                    connect_provider.clone(),
                    connect_model.clone(),
                ))
            },
            move |request| {
                Box::pin(dashboard_control_presence_disconnect(
                    request,
                    disconnect_active_presence.clone(),
                    disconnect_voice_debug.clone(),
                    disconnect_shared_session.clone(),
                    disconnect_bus.clone(),
                ))
            },
            move |request| {
                Box::pin(dashboard_control_presence_make_active(
                    request,
                    make_active_presence.clone(),
                    make_voice_debug.clone(),
                    make_shared_session.clone(),
                    make_bus.clone(),
                    make_provider.clone(),
                    make_model.clone(),
                ))
            },
            move |session_id| {
                Box::pin(dashboard_control_presence_cleanup(
                    session_id,
                    cleanup_active_presence.clone(),
                    cleanup_voice_debug.clone(),
                    cleanup_shared_session.clone(),
                    cleanup_bus.clone(),
                ))
            },
            move |text| {
                let mut vd = log_voice_debug.lock().unwrap_or_else(|e| e.into_inner());
                vd.voice_log_count += 1;
                vd.last_voice_log = text;
            },
        )
    };

    let dashboard_control = Arc::new(crate::dashboard_control::DashboardControlRegistry::new(
        config.clone(),
        tls_client_cert_required,
        broadcast_tx.clone(),
        bus.clone(),
        peer_registry.clone(),
        mcp_server.clone(),
        shared_session.clone(),
        project_root.clone(),
        worktree_inventory_cache.clone(),
        terminal_registry.clone(),
        task_tx.clone(),
        agent_card_value,
        bootstrap_caches.clone(),
        Some(dashboard_display_authority),
        Some(dashboard_presence),
        ice_config.clone(),
        Arc::clone(&tcp_peer_registry),
        dashboard_tabs.clone(),
    ));
    // A custom owner-name lane must not become authoritative from stale
    // provenance while the currently enabled rendezvous is still unknown.
    // The Connect registration response flips this shared gate only after
    // its fleet-zone observation has been accepted durably.
    let fleet_zone_observed = Arc::new(std::sync::atomic::AtomicBool::new(!config.connect.enabled));
    let (relay_lifecycle_tx, relay_lifecycle_rx) =
        tokio::sync::watch::channel(config.connect.enabled);
    crate::connect_rendezvous::spawn_connect_rendezvous_client(
        config.connect.clone(),
        dashboard_control.clone(),
        tcp_advertised_port,
        Arc::clone(&hosted_control),
        Arc::clone(&fleet_zone_observed),
        relay_lifecycle_tx,
        // Track HS5 (Q9): rendezvous publication follows the scheduler
        // lease — only the holder speaks for this installation.
        mcp_server.as_ref().and_then(|s| s.handover_runtime_now()),
    );
    // Reachability relay tunnel: hold a control channel to Connect and splice
    // relayed browser connections into the dedicated loopback-only ingress
    // (the fleet cert still serves the end-to-end handshake). Accepting that
    // last hop on its own listener gives the gateway immutable relay
    // provenance before TLS or HTTP parsing; its loopback peer address can
    // therefore never synthesize trusted-local authority.
    let relay_ingress_addr = relay_ingress_listener
        .as_ref()
        .and_then(|listener| listener.local_addr().ok());
    crate::relay_tunnel::spawn_relay_tunnel_client(
        config.connect.clone(),
        relay_ingress_addr,
        Arc::clone(&fleet_zone_observed),
        relay_lifecycle_rx,
    );
    // Pending-request attention nudges: watch approvals/questions on the bus
    // and ping the Connect rendezvous when they age with no dashboard around.
    crate::attention_nudge::spawn_attention_nudge_monitor(bus.clone());
    // An owner surface (dashboards on this gateway) now exists in this
    // process: display requests may block on the popup instead of failing
    // closed with the headless no-approver refusal.
    crate::display_requests::mark_approver_surface_available();
    // Fleet certificates: restore any stored certificate into the live
    // SNI resolver and keep it renewed (fleet_cert.rs).
    crate::fleet_cert::refresh_installed_state_in(&access_cert_dir);
    crate::fleet_cert::spawn_renewal_loop();
    let custom_domain = Arc::new(crate::custom_domain::CustomDomainRuntime::new(
        &config.connect.custom_domain,
        access_cert_dir.clone(),
        Arc::clone(&hosted_control),
        Some(fleet_zone_observed),
    ));
    custom_domain.spawn_certificate_loop();
    // Hosted-bundle code transparency: when Connect is enabled,
    // periodically verify what the rendezvous serves against its public
    // transparency log (hosted_verify.rs — advisory and fail-open, the
    // CT tripwire's sibling).
    crate::hosted_verify::spawn_hosted_bundle_monitor();

    // F-1.3b3 federated authority subscribers. Federated counterpart
    // to local 5c's per-WS subscriber loop: federated browsers don't
    // share the local 5c WS path, so the gateway needs an explicit
    // registry of `(federation_connection_id, session_id, display_id)`
    // → `WebRtcPeer` to fan personalized state out to. Owned here at
    // gateway scope so cleanup edges (federated `Close`, federation
    // WS close) can locate entries by either single-identity or
    // bulk-by-connection key. See the F-1.3b3 helpers above.
    let federated_authority_subscribers: FederatedAuthoritySubscribers =
        Arc::new(StdRwLock::new(HashMap::new()));

    // Cache the latest usage_update JSON so late-connecting browsers get it
    // without sending ControlMsg (which would pollute the event log).
    let last_usage_json = bootstrap_caches.last_usage_json.clone();
    // Cache the latest live_usage_update JSON for late-connecting browsers.
    let last_live_usage_json = bootstrap_caches.last_live_usage_json.clone();
    // Cache the latest status event (has autonomy, session_id, task).
    let last_status_json = bootstrap_caches.last_status_json.clone();
    // Cache standalone autonomy changes so reconnecting dashboards do not
    // fall back to the stale autonomy value in the latest status event.
    let last_autonomy_json = bootstrap_caches.last_autonomy_json.clone();
    // Cache the latest capacity_state so a refreshed browser on a
    // pressured daemon still renders the pressure chip (the event fires
    // on change only).
    let last_capacity_json = bootstrap_caches.last_capacity_json.clone();
    // Cache the latest external_agent_changed event so a refreshed
    // browser learns the current value without having to re-fetch
    // settings. Without this the dashboard dropdown snaps back to
    // "None (internal agent)" on every page refresh even though the
    // daemon still has the value in memory.
    let last_external_agent_json = bootstrap_caches.last_external_agent_json.clone();
    // Cache all currently externally-attached sessions so refreshed browsers
    // can rehydrate every open Activity window with the same compact
    // transcript shown in the Sessions tab. This must be a set, not "last
    // attached", because multiple Codex/Claude/Kimi/Pi/legacy-Gemini session windows may be
    // open at once.
    let attached_external_sessions = bootstrap_caches.attached_external_sessions.clone();
    // Cache the latest user_display_granted event. The authoritative
    // state lives in AutonomyState.user_display_granted on the server,
    // but the dashboard only learns about it via the broadcast; without
    // this cache a refreshed browser shows "off" regardless of whether
    // the user has actually granted access. Cleared on user_display_revoked
    // so a stale grant doesn't get replayed after the user revokes.
    let last_user_display_json = bootstrap_caches.last_user_display_json.clone();
    // Cache the latest change-detected per-session state (session_vitals /
    // session_goal). Those emit only on change — an idle session never
    // repeats them — so late joiners (browser refresh on an idle daemon, a
    // peer transport attaching) would otherwise never see state that last
    // changed before they connected. Pruned on session_ended.
    let session_state_lines = bootstrap_caches.session_state_lines.clone();
    // Pending daemon-scoped approvals (no session), replayed for the same
    // reason: the arming gates' pending sets are process memory the
    // reconnecting dashboard must re-derive. Cleared on approval_resolved.
    let daemon_approval_lines = bootstrap_caches.daemon_approval_lines.clone();
    // Cache display_ready JSON per display_id for late-connecting browsers.
    // Using a HashMap so multiple concurrent display sessions are all replayed.
    let display_ready_cache: Arc<Mutex<HashMap<u32, String>>> =
        Arc::new(Mutex::new(HashMap::new()));
    // Bootstrap-cache maintenance rides the TYPED bus (4096-slot), not the
    // 256-slot serialized channel it used to sniff with `line.contains`
    // probes: a lag on the old channel silently poisoned every future
    // tab's bootstrap (ghost approvals, ghost sessions). The typed
    // maintainer matches AppEvent variants, serializes only the relevant
    // ones through the same canonical converter the broadcaster uses, and
    // on Lagged clears the affected sections so the next bootstrap omits
    // stale lines instead of replaying ghosts (see
    // `BootstrapCacheMaintainer::clear_on_gap` for the per-section
    // ground-truth story). Authority is tied synchronously to the session
    // registry; this maintainer only clears it as fail-closed gap recovery.
    spawn_bootstrap_cache_maintainer(
        &bus,
        BootstrapCacheMaintainer {
            caches: bootstrap_caches.clone(),
            display_ready_cache: display_ready_cache.clone(),
            display_input_authority: Arc::clone(&display_input_authority),
            authority_change_tx: authority_change_tx.clone(),
        },
    );

    // Peer registry → dashboard push translator.
    //
    // When the registry is wired (the daemon was started with
    // federation enabled), subscribe to its [`RegistryEvent`] stream
    // and translate each event into the matching wire-format
    // [`OutboundEvent`] variant, broadcast over the same channel as
    // every other dashboard event. The browser's existing primary
    // WebSocket pipeline picks them up and updates peer rows in-place
    // without polling `GET /api/peers`.
    //
    // Lagged events are skipped on purpose: the dashboard's recovery
    // path is to re-fetch `/api/peers`, which always returns ground
    // truth. Closed receiver = registry was dropped, exit cleanly.
    if let Some(reg) = peer_registry.as_ref() {
        let mut reg_rx = reg.subscribe();
        let push_tx = broadcast_tx.clone();
        let reg_for_task = reg.clone();
        let relay_registry_for_task = Arc::clone(&tcp_relay_registry);
        let relay_url_for_task = relay_advertise_url.clone();
        let bus_for_task = bus.clone();
        tokio::spawn(async move {
            loop {
                match reg_rx.recv().await {
                    Ok(event) => {
                        let outbound = match event {
                            crate::peer::RegistryEvent::PeerAdded(snap) => {
                                crate::types::OutboundEvent::PeerAdded { peer: snap }
                            }
                            crate::peer::RegistryEvent::PeerRemoved(id) => {
                                crate::types::OutboundEvent::PeerRemoved {
                                    id: id.as_str().to_string(),
                                }
                            }
                            crate::peer::RegistryEvent::PeerStateChanged(snap) => {
                                crate::types::OutboundEvent::PeerStateChanged { peer: snap }
                            }
                            crate::peer::RegistryEvent::PeerEventForwarded { peer, event } => {
                                // Slice 3b: when a federated Answer
                                // comes back toward the browser, rewrite
                                // the SDP to inject a TCP candidate
                                // pointing at the primary's own relay
                                // address, and register the peer's ufrag
                                // in the relay registry so incoming
                                // browser TCP connections with that
                                // ufrag get forwarded to the peer. Other
                                // event variants pass through verbatim.
                                let rewritten_event = maybe_rewrite_federated_answer(
                                    &peer,
                                    *event,
                                    &reg_for_task,
                                    &relay_registry_for_task,
                                    relay_url_for_task.as_deref(),
                                    &bus_for_task,
                                )
                                .await;
                                crate::types::OutboundEvent::PeerEventForwarded {
                                    peer_id: peer.as_str().to_string(),
                                    payload: Box::new(rewritten_event),
                                }
                            }
                        };
                        crate::control::broadcast_event(&push_tx, &outbound);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    let app_html = Arc::new(rewrite_app_html_asset_urls(APP_HTML.to_string(), &v));
    // INTENDANT_APP_HTML_PATH (dev override): read once at spawn; when
    // set, every dashboard request re-reads that path instead of serving
    // the embedded `app_html` above.
    let app_html_override: Option<Arc<std::path::Path>> = app_html_override_path().map(Arc::from);
    if let Some(path) = &app_html_override {
        eprintln!(
            "[web_gateway] INTENDANT_APP_HTML_PATH: serving the dashboard from {} \
             (re-read per request; the embedded copy is ignored)",
            path.display()
        );
        if let Err(err) = std::fs::metadata(path) {
            eprintln!(
                "[web_gateway] WARNING: INTENDANT_APP_HTML_PATH is not readable right now: {err}"
            );
        }
    }
    // Lazily computed (ETag token, gzipped body) for the rewritten
    // app.html — once per gateway spawn, on the first page load. The
    // rewritten HTML is gateway-scoped (unlike the `include_*!` constants
    // behind `embedded_static_asset`), so its cache lives here.
    let app_html_cache: Arc<OnceLock<(String, Vec<u8>)>> = Arc::new(OnceLock::new());
    let tls_failure_log_state: TlsFailureLogState = Arc::new(Mutex::new(HashMap::new()));
    // Bound before the accept task spawns (not inside it) so the port is
    // recorded by the time any supervised session launches — the launch arm
    // reads it synchronously when building the runtime bootstrap env. Only
    // meaningful where /mcp can serve at all.
    let session_mcp_listener = if mcp_server.is_some() {
        bind_session_mcp_ingress()
    } else {
        None
    };
    let lifecycle_shared_session = shared_session.clone();
    let lifecycle_authority = Arc::clone(&display_input_authority);
    let lifecycle_authority_change_tx = authority_change_tx.clone();

    tokio::spawn(async move {
        // Install the authority invalidator before accepting any browser.
        // SessionRegistry invokes it synchronously under its write guard and
        // before insert/remove publication, closing the display-ID reuse race
        // that an asynchronous DisplayReady/CaptureLost subscriber cannot.
        if let Some(session_registry) = lifecycle_shared_session
            .read()
            .await
            .session_registry
            .clone()
        {
            session_registry
                .write()
                .await
                .set_lifecycle_observer(Some(Arc::new(move |display_id| {
                    let (_, revision) = lifecycle_authority.clear_display(display_id);
                    let _ = lifecycle_authority_change_tx.send(DisplayInputAuthorityChange {
                        display_id,
                        holder: None,
                        revision,
                    });
                })));
        }

        let mut listener = listener;
        let mut relay_ingress_listener = relay_ingress_listener;
        let mut session_mcp_listener = session_mcp_listener;
        let bind_addr = listener.local_addr().ok();
        let phone_pairing = Arc::new(phone_pairing::PhonePairing::new(
            bind_addr,
            config
                .connect
                .relay_endpoint
                .clone()
                .filter(|_| config.connect.relay_enabled && relay_ingress_listener.is_some()),
        ));
        let port = bind_addr.map(|a| a.port()).unwrap_or(0);

        if let Some(p) = tcp_advertised_port {
            eprintln!("[web_gateway] ICE-TCP candidates advertise port {p}");
        }

        let mut fatal_accept_streak: u32 = 0;
        let mut relay_fatal_accept_streak: u32 = 0;
        let mut session_mcp_fatal_accept_streak: u32 = 0;
        // Bounds concurrent connections still in the pre-auth handshake
        // phase (see `MAX_PRE_AUTH_CONNECTIONS`). Each accepted connection
        // takes a permit at the top of its task and releases it once it is
        // established (or on any early return).
        let preauth_slots = Arc::new(tokio::sync::Semaphore::new(MAX_PRE_AUTH_CONNECTIONS));
        loop {
            let (gateway_ingress, accepted) = accept_gateway_connection(
                &listener,
                relay_ingress_listener.as_ref(),
                session_mcp_listener.as_ref(),
            )
            .await;
            let (stream, peer_addr) = match (gateway_ingress, accepted) {
                (GatewayIngress::Direct, Ok(conn)) => {
                    fatal_accept_streak = 0;
                    conn
                }
                (GatewayIngress::ReachabilityRelay, Ok(conn)) => {
                    relay_fatal_accept_streak = 0;
                    conn
                }
                (GatewayIngress::SessionMcp, Ok(conn)) => {
                    session_mcp_fatal_accept_streak = 0;
                    conn
                }
                (GatewayIngress::SessionMcp, Err(error)) => {
                    if should_continue_after_accept_error(&error) {
                        eprintln!(
                            "[web_gateway] session-mcp ingress accept failed: {error} (continuing)"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        continue;
                    }
                    session_mcp_fatal_accept_streak += 1;
                    if session_mcp_fatal_accept_streak < FATAL_ACCEPT_REBIND_THRESHOLD {
                        eprintln!(
                            "[web_gateway] session-mcp ingress accept failed: {error} \
                             (retry {session_mcp_fatal_accept_streak}/{FATAL_ACCEPT_REBIND_THRESHOLD} before disabling)"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        continue;
                    }
                    eprintln!(
                        "[web_gateway] session-mcp ingress failed persistently: {error}; \
                         disabling it (in-runtime ctl degrades to unattributed writes)"
                    );
                    session_mcp_listener = None;
                    session_mcp_fatal_accept_streak = 0;
                    continue;
                }
                (GatewayIngress::ReachabilityRelay, Err(error)) => {
                    if should_continue_after_accept_error(&error) {
                        eprintln!(
                            "[relay] dedicated gateway ingress accept failed: {error} (continuing)"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        continue;
                    }
                    relay_fatal_accept_streak += 1;
                    if relay_fatal_accept_streak < FATAL_ACCEPT_REBIND_THRESHOLD {
                        eprintln!(
                            "[relay] dedicated gateway ingress accept failed: {error} \
                             (retry {relay_fatal_accept_streak}/{FATAL_ACCEPT_REBIND_THRESHOLD} before disabling)"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        continue;
                    }
                    eprintln!(
                        "[relay] dedicated gateway ingress failed persistently: {error}; \
                         disabling reachability relay ingress"
                    );
                    relay_ingress_listener = None;
                    relay_fatal_accept_streak = 0;
                    continue;
                }
                (GatewayIngress::Direct, Err(e)) => {
                    if should_continue_after_accept_error(&e) {
                        eprintln!("[web_gateway] accept failed on port {port}: {e} (continuing)");
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        continue;
                    }
                    // "Fatal" classifications (EINVAL class) have been
                    // observed spuriously on macOS: accept() failed while
                    // the socket remained LISTEN at the kernel (backlog
                    // still completing handshakes), correlated with
                    // external-agent spawns. Give the same socket a short
                    // streak of retries before declaring it dead.
                    fatal_accept_streak += 1;
                    if fatal_accept_streak < FATAL_ACCEPT_REBIND_THRESHOLD {
                        eprintln!(
                            "[web_gateway] accept failed on port {port}: {e} (retry {fatal_accept_streak}/{FATAL_ACCEPT_REBIND_THRESHOLD} before rebind)"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        continue;
                    }
                    fatal_accept_streak = 0;
                    // Persistent: the listening socket really is dead.
                    // Exiting here would leave the daemon half-alive
                    // (established WebSockets keep the UI looking healthy
                    // while every new request fails) — rebind the original
                    // address instead, backing off up to 30s.
                    let Some(addr) = bind_addr else {
                        eprintln!(
                            "[web_gateway] accept failed on port {port}: {e} (bind address unknown; listener task exiting)"
                        );
                        break;
                    };
                    eprintln!(
                        "[web_gateway] accept failed on port {port}: {e} (rebinding listener)"
                    );
                    // Drop the dead listener before rebinding: it still owns
                    // the port at the kernel level, and SO_REUSEADDR only
                    // bypasses TIME_WAIT — a live (even unusable) LISTEN
                    // socket makes every rebind fail with EADDRINUSE, so
                    // holding it across the loop wedged recovery forever.
                    // Its backlog also keeps completing handshakes for
                    // requests nothing will ever read.
                    drop(listener);
                    let mut delay = std::time::Duration::from_millis(250);
                    listener = loop {
                        tokio::time::sleep(delay).await;
                        match rebind_dead_tcp_listener(addr) {
                            Ok(fresh) => {
                                eprintln!("[web_gateway] listener rebound on port {port}");
                                break fresh;
                            }
                            Err(err) => {
                                delay = (delay * 2).min(std::time::Duration::from_secs(30));
                                eprintln!(
                                    "[web_gateway] listener rebind on port {port} failed: {err} (retrying in {:.1}s)",
                                    delay.as_secs_f32()
                                );
                            }
                        }
                    };
                    continue;
                }
            };

            let bus = bus.clone();
            let broadcast_tx = broadcast_tx.clone();
            let config_json = config_json.clone();
            let agent_card_live = agent_card_live.clone();
            let agent_card_value_for_targets = agent_card_value_for_targets.clone();
            let peer_access_request_config = peer_access_request_config.clone();
            let peer_registry = peer_registry.clone();
            let dashboard_control = Arc::clone(&dashboard_control);
            let peer_file_transfer_registry = Arc::clone(&peer_file_transfer_registry);
            let ice_config = ice_config.clone();
            let tcp_peer_registry = Arc::clone(&tcp_peer_registry);
            let tcp_relay_registry = Arc::clone(&tcp_relay_registry);
            let tcp_advertised_port = tcp_advertised_port;
            let shared_session = shared_session.clone();
            let voice_debug = voice_debug.clone();
            let voice_broker = voice_broker.clone();
            let session_provider = session_provider.clone();
            let session_model = session_model.clone();
            let app_html = app_html.clone();
            let app_html_cache = app_html_cache.clone();
            let app_html_override = app_html_override.clone();
            let transcriber = transcriber.clone();
            let active_presence = active_presence.clone();
            let display_input_authority = display_input_authority.clone();
            let dashboard_tabs = dashboard_tabs.clone();
            let authority_change_tx = authority_change_tx.clone();
            let federated_authority_subscribers = federated_authority_subscribers.clone();
            let last_usage_json = last_usage_json.clone();
            let last_live_usage_json = last_live_usage_json.clone();
            let last_status_json = last_status_json.clone();
            let last_autonomy_json = last_autonomy_json.clone();
            let last_capacity_json = last_capacity_json.clone();
            let last_external_agent_json = last_external_agent_json.clone();
            let attached_external_sessions = attached_external_sessions.clone();
            let last_user_display_json = last_user_display_json.clone();
            let session_state_lines = session_state_lines.clone();
            let daemon_approval_lines = daemon_approval_lines.clone();
            let display_ready_cache = display_ready_cache.clone();
            let bootstrap_caches = bootstrap_caches.clone();
            let task_tx = task_tx.clone();
            let project_root = project_root.clone();
            let mcp_server = mcp_server.clone();
            let terminal_registry = terminal_registry.clone();
            let inbound_bearer_token = inbound_bearer_token.clone();
            let worktree_inventory_cache = worktree_inventory_cache.clone();
            let access_cert_dir = access_cert_dir.clone();
            let phone_pairing = Arc::clone(&phone_pairing);
            let hosted_control = Arc::clone(&hosted_control);
            let custom_domain = Arc::clone(&custom_domain);
            let tls_client_cert_required = tls_client_cert_required;
            let direct_source_hint = peer_addr.ip().to_string();
            let tls_failure_log_state = Arc::clone(&tls_failure_log_state);
            // `TlsAcceptor` wraps an `Arc<ServerConfig>`, so cloning is cheap
            // (one Arc bump). `None` when TLS is disabled.
            let tls_acceptor = tls_acceptor.clone();
            let preauth_slots = Arc::clone(&preauth_slots);

            tokio::spawn(async move {
                // Take a pre-auth slot for the duration of the handshake
                // phase. A full table means too many half-open connections
                // already in flight — drop this one rather than pile on.
                let preauth_permit = match preauth_slots.try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        eprintln!(
                            "[web_gateway] dropping connection from {peer_addr}: \
                             pre-auth handshake slots exhausted ({MAX_PRE_AUTH_CONNECTIONS})"
                        );
                        return;
                    }
                };
                // One shared budget across peek + TLS accept + first head
                // read; consumed via `timeout_at` on each pre-auth await.
                let handshake_deadline = tokio::time::Instant::now() + PRE_AUTH_HANDSHAKE_TIMEOUT;
                // Snapshot session state at connection time
                let session_snap = shared_session.read().await;
                let daemon_session_id = session_snap.daemon_session_id.clone();
                let query_ctx = session_snap.query_ctx.clone();
                let frame_registry = session_snap.frame_registry.clone();
                let session_log = session_snap.session_log.clone();
                let recording_registry = session_snap.recording_registry.clone();
                let session_registry = session_snap.session_registry.clone();
                let snapshot_dir = session_snap.snapshot_dir.clone();
                let project_root_for_changes = session_snap.project_root_for_changes.clone();
                let file_watcher = session_snap.file_watcher.clone();
                let runtime_settings = session_snap.runtime_settings.clone();
                drop(session_snap);
                // Peek at the first bytes to detect (in order):
                //  1. ICE-TCP STUN-framed traffic (RFC 4571 length prefix
                //     followed by a STUN message whose magic cookie
                //     0x2112A442 sits at payload offset 4 = peek offset 6).
                //     First byte (length MSB) is 0x00 for STUN-sized frames.
                //  2. TLS ClientHello (handshake record: first byte 0x16,
                //     then version major 0x03) — only when a TLS acceptor
                //     is configured. Wrapped in the rustls acceptor; the
                //     decrypted stream then flows through the WS/HTTP paths
                //     below exactly as a plain connection would.
                //  3. WebSocket upgrade (HTTP header containing
                //     "Upgrade: websocket")
                //  4. Plain HTTP (everything else)
                //
                // Cases 3 and 4 are cleartext. When a TLS acceptor is
                // configured the dashboard is HTTPS/WSS-only, so such
                // cleartext connections are refused (see the strict-TLS
                // rejection below) — only the TLS-wrapped path serves them.
                // Case 1 (raw ICE-TCP for the WebRTC media tunnel) stays
                // cleartext regardless: it returns above before that check.
                //
                // The three first-byte classes are mutually exclusive:
                // STUN length-prefix MSB 0x00, TLS handshake 0x16, HTTP
                // method ASCII letters (>= 0x41). So one peeked byte
                // disambiguates raw ICE-TCP from TLS from cleartext HTTP.
                //
                // `peek()` does not consume the data, so the ICE-TCP, TLS,
                // WebSocket, and HTTP branches all still get the full
                // first segment. The ICE-TCP branch reads (and consumes)
                // the first RFC 4571 frame and hands the rest to the
                // WebRTC peer reader; the TLS branch lets the handshake
                // consume the peeked ClientHello and re-reads the
                // decrypted request head before dispatching.
                let mut buf = [0u8; 2048];
                let mut raw_stream = stream;
                let source_hint = if gateway_ingress.is_reachability_relay() {
                    let Some(bucket) =
                        read_relay_source_bucket(&mut raw_stream, handshake_deadline).await
                    else {
                        return;
                    };
                    bucket
                } else {
                    direct_source_hint
                };
                let peeked =
                    match tokio::time::timeout_at(handshake_deadline, raw_stream.peek(&mut buf))
                        .await
                    {
                        Ok(Ok(n)) if n > 0 => n,
                        _ => return,
                    };

                // The hosted reachability relay is a TLS-SNI passthrough, not
                // another entrance to this port's raw ICE-TCP or cleartext MCP
                // demux lanes. Enforce that at the listener provenance edge,
                // before interpreting any attacker-controlled bytes. Direct
                // gateway connections retain the established multiplexing.
                if gateway_ingress.is_reachability_relay()
                    && !(tls_acceptor.is_some()
                        && crate::web_tls::looks_like_tls_client_hello(&buf[..peeked]))
                {
                    use tokio::io::AsyncWriteExt;
                    log_tls_failure_rate_limited(
                        &tls_failure_log_state,
                        &source_hint,
                        "non-TLS reachability-relay ingress reject",
                        "the relay ingress accepts TLS ClientHello bytes only",
                    );
                    let _ = raw_stream.shutdown().await;
                    return;
                }

                // ICE-TCP detection: look for a STUN binding request
                // wrapped in an RFC 4571 2-byte BE length prefix. STUN
                // binding request type is 0x0001 (first payload byte < 2),
                // magic cookie is 0x2112A442 at payload offset 4, which
                // lives at peek offset 6..10 once we account for the
                // length prefix. A valid HTTP request never starts with
                // these bytes (method chars are ASCII >= 0x41).
                let looks_like_stun_tcp =
                    peeked >= 22 && buf[2] < 2 && buf[6..10] == [0x21, 0x12, 0xA4, 0x42];
                if looks_like_stun_tcp && gateway_ingress.is_session_mcp() {
                    // The session-MCP ingress is an HTTP-only door; it is
                    // not another entrance to the ICE-TCP media lane.
                    use tokio::io::AsyncWriteExt;
                    let _ = raw_stream.shutdown().await;
                    return;
                }
                if looks_like_stun_tcp {
                    // Consume the first RFC 4571 frame from the stream
                    // (peek leaves it in the kernel buffer; we have to
                    // read it through to hand a clean stream to the peer
                    // reader task).
                    let first_frame = match tokio::time::timeout_at(
                        handshake_deadline,
                        crate::display::webrtc::read_rfc4571_frame_pub(&mut raw_stream),
                    )
                    .await
                    {
                        Ok(Ok(f)) => f,
                        Ok(Err(e)) => {
                            eprintln!("[web_gateway] ICE-TCP first-frame read failed: {e}");
                            return;
                        }
                        Err(_) => return,
                    };
                    let remote_addr = match raw_stream.peer_addr() {
                        Ok(a) => a,
                        Err(_) => return,
                    };

                    // Slice 3b dispatch: parse the frame's ufrag once,
                    // then check the local `TcpPeerRegistry` first (for
                    // local WebRtcPeers the daemon owns) and fall
                    // through to the `TcpRelayRegistry` (federated
                    // peers the primary relays to). Unknown ufrag =
                    // close with a diagnostic log.
                    //
                    // Local first keeps the existing behavior
                    // unchanged for non-federated topologies;
                    // relay-as-fallback adds the federation relay
                    // path without touching the local fast path.
                    match crate::display::webrtc::parse_first_frame_ufrag(&first_frame) {
                        Some(ufrag) if tcp_peer_registry.contains_ufrag(&ufrag) => {
                            if let Err(e) = tcp_peer_registry
                                .route_accepted(raw_stream, first_frame, remote_addr)
                                .await
                            {
                                eprintln!(
                                    "[web_gateway] ICE-TCP local routing for {remote_addr} failed: {e}"
                                );
                            }
                        }
                        Some(ufrag) if tcp_relay_registry.contains_ufrag(&ufrag) => {
                            if let Err(e) = tcp_relay_registry
                                .route_accepted(raw_stream, first_frame)
                                .await
                            {
                                eprintln!(
                                    "[web_gateway] ICE-TCP relay routing for ufrag={ufrag} from {remote_addr} failed: {e}"
                                );
                            }
                        }
                        Some(ufrag) => {
                            eprintln!(
                                "[web_gateway] ICE-TCP: no route for ufrag {ufrag:?} from {remote_addr} \
                                 (neither local peer nor registered relay)"
                            );
                        }
                        None => {
                            eprintln!(
                                "[web_gateway] ICE-TCP: first frame from {remote_addr} isn't a \
                                 STUN binding request with a parseable USERNAME"
                            );
                        }
                    }
                    return;
                }

                // Connection is not raw ICE-TCP. It is one of: TLS
                // (HTTPS/WSS), plain WebSocket, or plain HTTP. Convert the
                // raw `TcpStream` into a unified, boxed `DemuxStream` that
                // the WS/HTTP handling below operates through. The plain
                // path boxes the TcpStream verbatim (the peeked bytes stay
                // in the kernel buffer, unconsumed). The TLS path runs the
                // rustls handshake — which consumes the peeked ClientHello
                // — then re-reads the decrypted request head so the rest of
                // the handler sees cleartext HTTP.
                let is_tls = tls_acceptor.is_some()
                    && crate::web_tls::looks_like_tls_client_hello(&buf[..peeked]);

                let cleartext_header_text = if is_tls {
                    String::new()
                } else {
                    String::from_utf8_lossy(&buf[..peeked]).to_string()
                };
                // Cleartext admission is the ONE shared predicate
                // (`cleartext_loopback_admitted`): the /mcp token
                // carve-out (Direct + the session-MCP ingress, whose
                // clients are sandboxed local shells that cannot present
                // the dashboard certificate) and — per the ratified
                // transport ruling — Direct loopback requests bearing
                // the per-boot loopback admission token (CLI-class owner
                // clients). Browsers and relay ingress never qualify.
                let allow_loopback_cleartext = cleartext_loopback_admitted(
                    gateway_ingress,
                    peer_addr,
                    is_tls,
                    &cleartext_header_text,
                );

                // Strict TLS: when a TLS acceptor is configured the dashboard
                // is HTTPS/WSS-only. A connection that reaches this point is
                // neither raw ICE-TCP (handled and returned above — that path
                // stays cleartext for the WebRTC media tunnel and must keep
                // working) nor a TLS ClientHello, so it's a cleartext HTTP or
                // WebSocket client dialing the secure port in the clear.
                // Opportunistic TLS — quietly serving such a client over plain
                // HTTP — would undercut the project's "no unencrypted traffic"
                // guarantee, so we refuse it. The exceptions are host-local
                // and credentialed only (`cleartext_loopback_admitted`): the
                // loopback `/mcp` lane used by managed child CLIs, and
                // token-bearing loopback owner clients — neither transport
                // ever leaves the host. Browser-originated requests and
                // reachability-relay ingress do not qualify.
                if tls_acceptor.is_some() && !is_tls && !allow_loopback_cleartext {
                    use tokio::io::AsyncWriteExt;
                    log_tls_failure_rate_limited(
                        &tls_failure_log_state,
                        &source_hint,
                        "strict TLS cleartext reject",
                        "dashboard is HTTPS/WSS-only; use https:// or wss://",
                    );
                    let body = "This endpoint requires TLS. Use https:// (or wss://) instead of \
                                http:// / ws://.\n";
                    let response =
                        HttpResponse::with_content("426 Upgrade Required", "text/plain", body)
                            .header("Upgrade", "TLS/1.2")
                            .header("Connection", "close")
                            .into_string();
                    let _ = raw_stream.write_all(response.as_bytes()).await;
                    let _ = raw_stream.shutdown().await;
                    return;
                }

                let buf_owned: Vec<u8>;
                let mut stream: DemuxStream;
                let tls_server_name: Option<String>;
                let tls_fleet_origin: Option<String>;
                let tls_custom_domain: Option<String>;
                let relay_phone: bool;
                let tls_client_cert_present: bool;
                let tls_client_cert_fingerprint: Option<String>;
                if is_tls {
                    let acceptor = tls_acceptor
                        .as_ref()
                        .expect("is_tls implies acceptor present")
                        .clone();
                    let mut tls_stream = match tokio::time::timeout_at(
                        handshake_deadline,
                        acceptor.accept(raw_stream),
                    )
                    .await
                    {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            log_tls_failure_rate_limited(
                                &tls_failure_log_state,
                                &source_hint,
                                "TLS handshake failed",
                                &e.to_string(),
                            );
                            return;
                        }
                        Err(_) => {
                            log_tls_failure_rate_limited(
                                &tls_failure_log_state,
                                &source_hint,
                                "TLS handshake timed out",
                                "pre-auth handshake deadline elapsed",
                            );
                            return;
                        }
                    };
                    // Capture certificate-selection provenance at the TLS
                    // boundary. The public fleet/WebPKI name is a discovery
                    // endpoint, never an authority anchor; HTTP Host alone is
                    // mutable and cannot establish the stronger direct-mTLS
                    // ceremony.
                    tls_server_name = tls_stream
                        .get_ref()
                        .1
                        .server_name()
                        .map(|name| name.trim_end_matches('.').to_ascii_lowercase());
                    let selected_custom =
                        crate::web_tls::custom_domain_server_name(tls_server_name.as_deref());
                    // Preserve the selected custom-name provenance for every
                    // request on this TLS connection. Its live eligibility is
                    // rechecked per HTTP request / WS upgrade; erasing it here
                    // would let an ineligible owner-name lane fall through to
                    // the independently configured fleet-name switch.
                    tls_fleet_origin =
                        crate::web_tls::fleet_server_name(tls_server_name.as_deref());
                    tls_custom_domain = selected_custom;
                    let peer_certs = tls_stream
                        .get_ref()
                        .1
                        .peer_certificates()
                        .map(|certs| certs.to_vec())
                        .unwrap_or_default();
                    // This marker can exempt only the public browser gate.
                    // The ordinary mTLS certificate IAM lookup, every action
                    // check and the live WebSocket revocation guard still run.
                    let native_phone = gateway_ingress.is_reachability_relay()
                        && tls_client_cert_required
                        && config.connect.relay_enabled
                        && tls_custom_domain.is_none()
                        && tls_fleet_origin.is_some()
                        && tls_stream.get_ref().1.alpn_protocol()
                            == Some(crate::web_tls::PHONE_ALPN);
                    if native_phone && peer_certs.is_empty() {
                        // No client certificate yet. Only the pinned QR exchange
                        // is possible here. Never parse these bytes as HTTP/WS.
                        if let Some(name) = tls_fleet_origin.as_deref() {
                            let _ = tokio::time::timeout_at(
                                handshake_deadline,
                                phone_pairing.offer_relay(name, tls_stream),
                            )
                            .await;
                        }
                        return;
                    }
                    relay_phone = native_phone
                        && peer_certs.first().is_some_and(|cert| {
                            crate::access::certs::phone_relay_leaf(cert.as_ref())
                        });
                    tls_client_cert_present = !peer_certs.is_empty();
                    tls_client_cert_fingerprint = peer_certs
                        .first()
                        .map(|cert| crate::peer::access_policy::fingerprint_der(cert.as_ref()));
                    // Read the first segment of the *decrypted* request so
                    // we can route on the real HTTP request line/headers.
                    // This is the TLS analogue of the plain-path peek.
                    use tokio::io::AsyncReadExt;
                    let mut decrypted = vec![0u8; 8192];
                    let read_n = match tokio::time::timeout_at(
                        handshake_deadline,
                        tls_stream.read(&mut decrypted),
                    )
                    .await
                    {
                        Ok(Ok(0)) => return, // client closed right after handshake
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => {
                            eprintln!("[web_gateway] TLS first decrypted read failed: {e}");
                            return;
                        }
                        Err(_) => return, // pre-auth deadline: no request head in time
                    };
                    decrypted.truncate(read_n);
                    buf_owned = decrypted.clone();
                    // Replay the decrypted request head in front of the TLS
                    // stream so the WS upgrade / HTTP body reads downstream
                    // see the request from byte zero.
                    stream = DemuxStream::new(Box::pin(crate::web_tls::PrefixedStream::new(
                        decrypted, tls_stream,
                    )));
                } else {
                    // Plain HTTP/WS: the peeked bytes are still in the
                    // kernel buffer. Box the raw stream with an empty
                    // replay prefix — a zero-overhead pass-through that
                    // reads the request straight from the socket.
                    buf_owned = buf[..peeked].to_vec();
                    tls_server_name = None;
                    tls_fleet_origin = None;
                    tls_custom_domain = None;
                    relay_phone = false;
                    tls_client_cert_present = false;
                    tls_client_cert_fingerprint = None;
                    stream = DemuxStream::new(Box::pin(crate::web_tls::PrefixedStream::new(
                        Vec::new(),
                        raw_stream,
                    )));
                }
                // ── HTTP/1.1 keep-alive request loop ─────────────────
                // One accepted connection serves a sequence of requests:
                // each iteration processes the request head captured in
                // `head_segment` (request 1: the demux peek / first TLS
                // read; request N+1: read back below after the previous
                // response PARKED the stream instead of closing it).
                // Identity, IAM context, and the origin gates are
                // re-evaluated PER REQUEST inside `serve_http_request` —
                // only transport facts (TLS-ness, the client-cert
                // fingerprint, the peer address) are connection-scoped.
                // The loop ends when a write edge closes instead of
                // parking (the keep_alive module holds the decision
                // table), when the idle timeout / request budget runs
                // out, or when a WebSocket upgrade hands the whole
                // connection off below.
                // The pre-auth handshake phase is over: TLS is up and the
                // first request head is in hand. Release the slot so
                // long-lived keep-alive / WebSocket connections below never
                // count against the pre-auth cap. Follow-up request reads
                // carry their own idle timeout (`read_next_request_head`).
                drop(preauth_permit);
                let parked = DemuxStream::new_parked_slot();
                stream.arm_keep_alive(&parked);
                let mut served: u32 = 0;
                let mut head_segment: Vec<u8> = buf_owned;
                let (mut stream, header_text, peer_connection_identity, browser_host_ip) = loop {
                    served += 1;
                    let n = head_segment.len();
                    let header_text = String::from_utf8_lossy(&head_segment).to_string();
                    let peer_connection_identity =
                        match resolve_peer_connection_identity_from_cert_dir(
                            &access_cert_dir,
                            &header_text,
                            tls_client_cert_fingerprint.as_deref(),
                        ) {
                            Ok(identity) => identity,
                            Err((status, body)) => {
                                use tokio::io::AsyncWriteExt;
                                let reason = match status {
                                    401 => "Unauthorized",
                                    403 => "Forbidden",
                                    _ => "Error",
                                };
                                let response = HttpResponse::with_content(
                                    format!("{} {}", status, reason),
                                    "application/json",
                                    body,
                                )
                                .header("Cache-Control", "no-cache")
                                .header("Connection", "close")
                                .into_string();
                                let _ = stream.write_all(response.as_bytes()).await;
                                finalize_http_stream(&mut stream).await;
                                return;
                            }
                        };
                    let is_websocket = header_text
                        .lines()
                        .any(|l| l.to_lowercase().contains("upgrade: websocket"));

                    // Parse the `Host:` header to learn what address the
                    // browser thinks reaches us. We use this later as the IP
                    // for ICE-TCP host candidates: Firefox refuses to pair
                    // remote loopback candidates, so we need a non-loopback
                    // address the browser can actually connect to. The only
                    // one we know for sure the browser can reach is whatever
                    // it just used to reach us for HTTP — which is exactly
                    // what the Host header contains. If the user accessed
                    // via a hostname (`localhost`, `myserver.local`) rather
                    // than a literal IP, we get None here and skip the TCP
                    // candidate entirely; those users can still use UDP if
                    // their topology allows it.
                    let browser_host_ip: Option<std::net::IpAddr> =
                        extract_host_header_ip(&header_text);

                    if is_websocket {
                        // The session-MCP ingress serves exactly one thing;
                        // it has no WS surface (no event lane, no tunnel).
                        if gateway_ingress.is_session_mcp() {
                            use tokio::io::AsyncWriteExt;
                            let response = HttpResponse::with_content(
                                "403 Forbidden",
                                "text/plain",
                                "this listener serves session-scoped /mcp only\n",
                            )
                            .into_string();
                            let _ = stream.write_all(response.as_bytes()).await;
                            return;
                        }
                        // Upgrades never loop: the connection stops being
                        // HTTP. Hand the WS path everything it needs —
                        // whether this was request 1 or a kept-alive
                        // follow-up, the stream delivers the upgrade head
                        // from byte zero (kernel buffer / PrefixedStream /
                        // replay).
                        break (
                            stream,
                            header_text,
                            peer_connection_identity,
                            browser_host_ip,
                        );
                    }

                    // Request leg of the keep-alive verdict; the body and
                    // response legs are dispatch's and the write edges'.
                    stream.begin_request(
                        served < KEEP_ALIVE_MAX_REQUESTS
                            && request_allows_keep_alive(&header_text)
                            && segment_is_single_request(&head_segment),
                    );
                    let http_ctx = HttpRequestCtx {
                        phone_pairing: Arc::clone(&phone_pairing),
                        relay_phone,
                        access_cert_dir: access_cert_dir.clone(),
                        hosted_control: Arc::clone(&hosted_control),
                        custom_domain: Arc::clone(&custom_domain),
                        fleet_hosted_control_enabled: config.connect.hosted_control_enabled,
                        relay_peer_admission: config.connect.relay_peer_admission,
                        bus: bus.clone(),
                        config_json: config_json.clone(),
                        session_provider: session_provider.clone(),
                        session_model: session_model.clone(),
                        agent_card_live: agent_card_live.clone(),
                        agent_card_value_for_targets: agent_card_value_for_targets.clone(),
                        app_html: app_html.clone(),
                        app_html_override: app_html_override.clone(),
                        app_html_cache: app_html_cache.clone(),
                        worktree_inventory_cache: worktree_inventory_cache.clone(),
                        mcp_server: mcp_server.clone(),
                        peer_registry: peer_registry.clone(),
                        project_root: project_root.clone(),
                        inbound_bearer_token: inbound_bearer_token.clone(),
                        tls_client_cert_required,
                        peer_access_request_config: peer_access_request_config.clone(),
                        active_presence: active_presence.clone(),
                        voice_debug: voice_debug.clone(),
                        dashboard_control: Arc::clone(&dashboard_control),
                        daemon_session_id: daemon_session_id.clone(),
                        query_ctx: query_ctx.clone(),
                        frame_registry: frame_registry.clone(),
                        session_log: session_log.clone(),
                        recording_registry: recording_registry.clone(),
                        session_registry: session_registry.clone(),
                        snapshot_dir: snapshot_dir.clone(),
                        project_root_for_changes: project_root_for_changes.clone(),
                        runtime_settings: runtime_settings.clone(),
                        file_watcher: file_watcher.clone(),
                    };
                    serve_http_request(
                        http_ctx,
                        stream,
                        n,
                        &header_text,
                        peer_addr,
                        source_hint.clone(),
                        is_tls,
                        tls_server_name.clone(),
                        tls_fleet_origin.clone(),
                        tls_custom_domain.clone(),
                        tls_client_cert_present,
                        tls_client_cert_fingerprint.clone(),
                        peer_connection_identity,
                        gateway_ingress,
                    )
                    .await;

                    // The write edge either parked the stream for reuse
                    // or closed it (finalize); no parked stream means the
                    // connection is done.
                    let Some(back) = parked.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                        return;
                    };
                    stream = back;
                    let Some(next) = read_next_request_head(
                        &mut stream,
                        std::time::Duration::from_secs(KEEP_ALIVE_IDLE_SECS),
                    )
                    .await
                    else {
                        // Idle timeout, clean client close, or an
                        // unparseable follow-up: flush + shutdown ends the
                        // connection (the finalize contract's home is
                        // connection end now — parked responses were
                        // already flushed per response).
                        finalize_http_stream(&mut stream).await;
                        return;
                    };
                    // Serve the captured segment back to readers so
                    // dispatch (or a WS upgrade) sees the request from
                    // byte zero, exactly as request 1 arrives.
                    stream.push_replay(&next);
                    head_segment = next;
                };

                // ── WebSocket upgrade path — request 1 or any kept-alive
                //    follow-up whose head asked to upgrade. ──
                {
                    // Cloud workers are a separate, zero-authority socket
                    // lane — never dashboard clients. Prefer the enrolled
                    // mTLS identity. An explicitly trusted HTTPS reverse
                    // proxy may terminate that client-certificate handshake,
                    // so the dedicated attachment target also accepts a
                    // signed, timestamped, one-use proof from the SAME
                    // enrolled worker key. Route either proof before public
                    // dashboard/hosted-control classification; the result is
                    // passed only to the attachment broker and never minted
                    // into an IAM principal or dashboard grant.
                    let direct_worker_fingerprint = peer_connection_identity
                        .as_ref()
                        .filter(|identity| {
                            identity.profile == crate::access::access_policy::CLOUD_WORKER_PROFILE
                        })
                        .map(|identity| identity.fingerprint.clone());
                    let proxy_attachment_requested =
                        crate::codex_cloud_attach::proxy_attachment_requested(&header_text);
                    if (direct_worker_fingerprint.is_some() || proxy_attachment_requested)
                        && extract_origin_header(&header_text).is_some()
                    {
                        use tokio::io::AsyncWriteExt;
                        let response = json_error(
                            "403 Forbidden",
                            "browser-originated cloud-worker attachments are not allowed",
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        finalize_http_stream(&mut stream).await;
                        return;
                    }
                    let attachment_fingerprint = if direct_worker_fingerprint.is_some() {
                        direct_worker_fingerprint
                    } else if proxy_attachment_requested {
                        let verified = if is_tls && gateway_ingress == GatewayIngress::Direct {
                            crate::codex_cloud_attach::verify_proxy_attachment_request(
                                &header_text,
                                crate::codex_cloud::now_unix_ms(),
                            )
                        } else {
                            Err("cloud-worker proxy attachment requires direct TLS ingress".into())
                        };
                        match verified {
                            Ok(fingerprint) => Some(fingerprint),
                            Err(_) => {
                                use tokio::io::AsyncWriteExt;
                                let response = json_error(
                                    "401 Unauthorized",
                                    "cloud-worker attachment proof was not accepted",
                                );
                                let _ = stream.write_all(response.as_bytes()).await;
                                finalize_http_stream(&mut stream).await;
                                return;
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(fingerprint) = attachment_fingerprint {
                        let ws_stream = match tokio_tungstenite::accept_async(stream).await {
                            Ok(ws) => ws,
                            Err(_) => return,
                        };
                        crate::codex_cloud_attach::serve_attachment_socket(ws_stream, &fingerprint)
                            .await;
                        return;
                    }

                    let base_discovery_only_ws = gateway_ingress.is_reachability_relay()
                        || tls_fleet_origin.is_some()
                        || request_names_known_fleet_origin(&header_text);
                    let custom_domain_selected = tls_custom_domain.is_some();
                    let public_lane = classify_public_control_lane(
                        base_discovery_only_ws,
                        tls_custom_domain.as_deref(),
                        custom_domain.enabled(),
                        config.connect.hosted_control_enabled,
                    );
                    let public_lease_ws = public_lane.public_lease_ingress;
                    let configured_public_ws = public_lane.configured;
                    let live_tls_custom_domain = public_lane.live_custom_domain;
                    // Relay peer admission — the WS twin of the HTTP
                    // exemption in `http_dispatch.rs` (see the comment
                    // there for the full rationale): under the
                    // boot-pinned owner opt-in, an Approved, unexpired
                    // peer identity record passes the fleet/relay
                    // transport-provenance refusal below into the SAME
                    // ladder direct-lane peers walk (remote client auth,
                    // grant minting, per-frame profile authorization).
                    // Browser-enrolled certificates resolve no record and
                    // are refused byte-identically; the owner-name
                    // (custom-domain) lane stays lease-only.
                    // Peer daemons only: the agent class (R1 sidecar)
                    // has no relay WS admission at all — its scoped
                    // lane is `POST /mcp`, and nothing the sidecar
                    // does needs a socket.
                    let admitted_relay_peer_ws = config.connect.relay_peer_admission
                        && base_discovery_only_ws
                        && !custom_domain_selected
                        && peer_connection_identity.as_ref().is_some_and(|identity| {
                            matches!(
                                identity.class,
                                crate::peer::access_policy::IdentityClass::Peer
                            )
                        });
                    let hosted_ws_authority = if configured_public_ws && hosted_control.enabled() {
                        let ticket =
                            query_param(header_text.lines().next().unwrap_or(""), "hosted_ticket");
                        match ticket {
                            Some(ticket) => {
                                let origin = public_origin_from_request(
                                    &header_text,
                                    is_tls,
                                    tls_server_name.as_deref(),
                                    tls_fleet_origin.as_deref(),
                                    live_tls_custom_domain,
                                );
                                let result = match origin {
                                    Ok(origin) => {
                                        let runtime = Arc::clone(&hosted_control);
                                        let transport = if live_tls_custom_domain.is_some() {
                                            "custom-domain-wss"
                                        } else if gateway_ingress.is_reachability_relay() {
                                            "hosted-relay-wss"
                                        } else {
                                            "hosted-fleet-wss"
                                        };
                                        run_hosted_authority_io(move || {
                                            runtime.consume_ws_ticket(&ticket, &origin, transport)
                                        })
                                        .await
                                    }
                                    Err(error) => Err(error),
                                };
                                match result {
                                    Ok(verified) => Some(verified),
                                    Err(error) => {
                                        use tokio::io::AsyncWriteExt;
                                        let status = if error == HOSTED_AUTHORITY_BUSY_ERROR {
                                            "429 Too Many Requests"
                                        } else {
                                            "401 Unauthorized"
                                        };
                                        let response = json_error(status, error);
                                        let _ = stream.write_all(response.as_bytes()).await;
                                        finalize_http_stream(&mut stream).await;
                                        return;
                                    }
                                }
                            }
                            None => None,
                        }
                    } else {
                        None
                    };
                    if public_lease_ws
                        && hosted_ws_authority.is_none()
                        && !admitted_relay_peer_ws
                        && !relay_phone
                    {
                        use tokio::io::AsyncWriteExt;
                        let error = if custom_domain_selected {
                            "this public endpoint requires a valid bounded lease; use a trusted direct surface for root administration"
                        } else {
                            "the public fleet-name endpoint is discovery-only without a valid bounded lease; use loopback or the independently fingerprint-verified direct mTLS address for control"
                        };
                        let response = json_error("403 Forbidden", error);
                        let _ = stream.write_all(response.as_bytes()).await;
                        finalize_http_stream(&mut stream).await;
                        return;
                    }
                    // Browsers attach their page Origin to WebSocket
                    // handshakes, but WebSocket's same-origin protection is
                    // entirely server-enforced. Reject foreign pages before
                    // transport identity is converted into a dashboard grant:
                    // otherwise a hosted page can make the browser present an
                    // already-enrolled mTLS certificate and inherit that
                    // direct principal's daemon-local IAM grant. Native
                    // and daemon clients may omit Origin. The local wrapper's
                    // custom scheme is an origin allowance, not authentication
                    // or a shipped signed-native remote anchor; transport IAM
                    // checks below still apply.
                    if let Some(origin) = extract_origin_header(&header_text)
                        .filter(|origin| !is_own_or_app_origin(origin, is_tls, &header_text))
                    {
                        use tokio::io::AsyncWriteExt;
                        let body = serde_json::json!({
                            "error": "cross-origin caller is not allowed on this WebSocket",
                            "origin": origin,
                        })
                        .to_string();
                        let response =
                            HttpResponse::with_content("403 Forbidden", "application/json", body)
                                .header("Cache-Control", "no-cache")
                                .header("Vary", "Origin")
                                .header("Connection", "close")
                                .into_string();
                        let _ = stream.write_all(response.as_bytes()).await;
                        finalize_http_stream(&mut stream).await;
                        return;
                    }
                    let remote_client_auth_missing = remote_dashboard_client_auth_missing(
                        gateway_ingress,
                        peer_addr,
                        &header_text,
                        tls_client_cert_fingerprint.as_deref(),
                        peer_connection_identity.as_ref(),
                    );
                    if hosted_ws_authority.is_none()
                        && ((tls_client_cert_required && !tls_client_cert_present)
                            || remote_client_auth_missing)
                    {
                        use tokio::io::AsyncWriteExt;
                        // Local-but-tokenless gets the named token error,
                        // not certificate guidance.
                        let error_message = if direct_loopback_missing_admission_token(
                            gateway_ingress,
                            peer_addr,
                            &header_text,
                        ) {
                            crate::loopback_token::refusal_error_message()
                        } else if remote_client_auth_missing {
                            "verified client certificate or authenticated peer identity required for remote dashboard access"
                                .to_string()
                        } else {
                            "mTLS client certificate required".to_string()
                        };
                        let body = serde_json::json!({ "error": error_message }).to_string();
                        let response = HttpResponse::with_content(
                            "401 Unauthorized",
                            "application/json",
                            body,
                        )
                        .header("Cache-Control", "no-cache")
                        .header("Connection", "close")
                        .into_string();
                        let _ = stream.write_all(response.as_bytes()).await;
                        finalize_http_stream(&mut stream).await;
                        return;
                    }
                    // Bearer enforcement on /ws — dual-mode (Authorization
                    // header from daemons, ?token= query param from
                    // browsers). Reject with a plain HTTP 401 *before*
                    // the WebSocket handshake so the rejected client
                    // never sees a successful upgrade.
                    if hosted_ws_authority.is_none() {
                        if let Err((status, body)) =
                            verify_bearer_for_ws(&header_text, inbound_bearer_token.as_deref())
                        {
                            use tokio::io::AsyncWriteExt;
                            let reason = match status {
                                401 => "Unauthorized",
                                _ => "Error",
                            };
                            let response = HttpResponse::with_content(
                                format!("{} {}", status, reason),
                                "application/json",
                                body,
                            )
                            .header("WWW-Authenticate", "Bearer")
                            .header("Connection", "close")
                            .into_string();
                            let _ = stream.write_all(response.as_bytes()).await;
                            // Flush + cleanly shut down before the task returns and
                            // drops the stream. On the TLS path rustls buffers the
                            // ciphertext for this 401 inside the session; dropping
                            // without flushing discards it and the rejected client
                            // sees an *empty* response instead of the 401 (audit
                            // F2). A no-op pass-through on plain TCP.
                            finalize_http_stream(&mut stream).await;
                            return;
                        }
                    }
                    // Ticket consumption crosses the same authority-store
                    // worker boundary as HTTP proof verification. Recheck
                    // owner-name eligibility before converting the ticket
                    // into a live dashboard grant.
                    if custom_domain_hosted_authority_revoked(
                        custom_domain_selected,
                        hosted_ws_authority.is_some(),
                        || custom_domain.enabled(),
                    ) {
                        use tokio::io::AsyncWriteExt;
                        let response = json_error(
                            "403 Forbidden",
                            "custom-domain control became unavailable while WebSocket authority was being verified",
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        finalize_http_stream(&mut stream).await;
                        return;
                    }

                    let dashboard_control_grant_for_ws = match hosted_ws_authority {
                        Some(verified) => {
                            crate::dashboard_control::DashboardControlGrant::UserClient {
                                principal: verified.principal,
                                iam_state: verified.iam_state,
                                iam_cert_dir: Some(access_cert_dir.clone()),
                                authority_memo: Default::default(),
                            }
                        }
                        None => match dashboard_control_grant_for_client(
                            &access_cert_dir,
                            peer_connection_identity.as_ref(),
                            tls_client_cert_fingerprint.as_deref(),
                            tls_client_cert_present,
                            crate::loopback_token::loopback_token_presented(&header_text),
                        ) {
                            Ok(grant) => grant,
                            Err(message) => {
                                use tokio::io::AsyncWriteExt;
                                let response = json_error("500 Internal Server Error", message);
                                let _ = stream.write_all(response.as_bytes()).await;
                                finalize_http_stream(&mut stream).await;
                                return;
                            }
                        },
                    };
                    if !dashboard_control_grant_for_ws.allows_unfiltered_websocket_stream() {
                        use tokio::io::AsyncWriteExt;
                        let response = json_error(
                            "403 Forbidden",
                            "mTLS client lacks the complete observer read set required by the legacy WebSocket stream",
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        finalize_http_stream(&mut stream).await;
                        return;
                    }
                    let ws_authority_guard = WsAuthorityGuard::new(
                        live_tls_custom_domain
                            .is_some()
                            .then(|| Arc::clone(&custom_domain)),
                    );
                    let peer_identity_for_ws = peer_connection_identity.clone();
                    let ws_stream = match tokio_tungstenite::accept_async(stream).await {
                        Ok(ws) => ws,
                        Err(_) => return,
                    };

                    // Assign a collision-free peer ID before registering any
                    // connection state. Dashboard-control and federated
                    // viewers share each DisplaySession's peer map, so the
                    // central allocator reserves a distinct namespace for
                    // this legacy WS lane. Exhaustion closes the socket
                    // without leaving a phantom dashboard-tab registration.
                    let Some(peer_id) =
                        crate::display_peer_ids::allocate_legacy_ws_display_peer_id()
                    else {
                        eprintln!("[web_gateway] display peer-id namespace exhausted");
                        return;
                    };

                    let (ws_tx, ws_rx) = ws_stream.split();
                    let outbound_rx = broadcast_tx.subscribe();

                    // Per-connection identity for active/passive tracking
                    let connection_id = uuid::Uuid::new_v4().to_string();

                    // Tab presence: register this event-lane connection.
                    // The tab id is client-declared (`?tab=` beside the
                    // token — browsers can't set headers on WebSocket
                    // opens); ws_inbound_task unregisters on close.
                    dashboard_tabs.register(
                        &connection_id,
                        DashboardTabConnection {
                            lane: DashboardTabLane::LegacyWs,
                            kind: dashboard_control_grant_for_ws.connection_kind(),
                            label: dashboard_control_grant_for_ws.label().to_string(),
                            tab_id: extract_query_param(
                                header_text.lines().next().unwrap_or(""),
                                "tab",
                            ),
                            remote: browser_host_ip.map(|ip| ip.to_string()),
                            user_agent: extract_header_value(&header_text, "user-agent"),
                            connected_at_unix_ms: now_unix_ms(),
                        },
                    );

                    // Direct response channel: tool_response and state_snapshot
                    // messages for this specific connection (not broadcast).
                    let (direct_tx, direct_rx) = mpsc::unbounded_channel::<String>();
                    // Bounded PTY-output lane: terminal forwarders park on a
                    // stalled socket instead of flooding the direct lane.
                    let (terminal_forward_tx, terminal_forward_rx) =
                        mpsc::channel::<String>(crate::web_gateway::TERMINAL_FORWARD_LANE_CAP);

                    // Subscribe before reading the authority bootstrap. Any
                    // transition racing the snapshot is then either represented
                    // by the snapshot or retained for the outbound task. Waiting
                    // until after log replay left a long missed-update window.
                    let authority_change_rx = authority_change_tx.subscribe();

                    // Ordering barrier for the outbound task: live broadcast
                    // events stay gated until every bootstrap frame queued on
                    // `direct_tx` below has drained to the socket, so a live
                    // event can never interleave into (or precede) the
                    // bootstrap sequence. Fired after the last bootstrap
                    // enqueue; `ws_outbound_task`'s biased select drains
                    // direct frames first, then opens the broadcast lane.
                    // Dropping the sender without firing (a bootstrap stage
                    // died mid-generation) closes the connection instead —
                    // never a partial bootstrap followed by live events.
                    let (bootstrap_flushed_tx, bootstrap_flushed_rx) =
                        tokio::sync::oneshot::channel::<()>();

                    let ws_session_cancel = tokio_util::sync::CancellationToken::new();

                    // Outbound: broadcast + direct responses → WebSocket.
                    // Spawned BEFORE bootstrap generation so the frames
                    // queued below stream to the socket as they are
                    // produced instead of accumulating on the unbounded
                    // direct lane until generation finishes — the client's
                    // first byte no longer waits for the whole bootstrap,
                    // per-connection bootstrap memory is bounded by socket
                    // drain, and a client that disconnects mid-generation
                    // is noticed by the writer immediately. The ordering
                    // barrier above still holds: the task's biased select
                    // serves the direct lane ahead of the flush arm, so
                    // the broadcast + authority lanes stay shut until
                    // every bootstrap frame is on the wire.
                    let outbound = tokio::spawn(ws_outbound_task(
                        outbound_rx,
                        direct_rx,
                        terminal_forward_rx,
                        ws_tx,
                        authority_change_rx,
                        connection_id.clone(),
                        display_input_authority.clone(),
                        session_registry.clone(),
                        bootstrap_caches.clone(),
                        bootstrap_flushed_rx,
                        dashboard_control_grant_for_ws.clone(),
                        ws_authority_guard.clone(),
                        ws_session_cancel.clone(),
                    ));

                    // Send bootstrap state snapshot on connect (with connection_id).
                    // Include config (provider/model) since AgentStateSnapshot
                    // doesn't carry those. The top-level `session_id` is the
                    // stable daemon/process session, not the active worker log.
                    let mut state = query_ctx
                        .as_ref()
                        .map(|ctx| {
                            ctx.agent_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone()
                        })
                        .unwrap_or_default();
                    dashboard_control_grant_for_ws.sanitize_state_snapshot(&mut state);
                    let bootstrap_session_id = daemon_session_id
                        .clone()
                        .or_else(|| {
                            query_ctx
                                .as_ref()
                                .and_then(|ctx| replay_session_id_from_dir(&ctx.log_dir))
                        })
                        .or_else(|| session_log.as_ref().and_then(session_log_id));
                    if query_ctx.is_some() || bootstrap_session_id.is_some() {
                        let config: serde_json::Value =
                            serde_json::from_str(&config_json).unwrap_or_default();
                        let config = dashboard_control_grant_for_ws.project_runtime_config(&config);
                        let bootstrap = serde_json::json!({
                            "t": "state_snapshot",
                            "state": state,
                            "connection_id": connection_id,
                            "config": config,
                            "session_id": bootstrap_session_id.unwrap_or_default(),
                        });
                        let _ = direct_tx.send(bootstrap.to_string());
                    }

                    // Peer-identified connections (a federated daemon on
                    // its mTLS identity) get the grant echo: the profile
                    // this daemon resolved for that identity plus the
                    // operation permission ids derived from it. Display
                    // metadata for the dialer's dashboard honesty (no
                    // dead pills) — every request is still gated by the
                    // per-op evaluators regardless. Re-advertised on
                    // every connect, so a profile edit lands at the
                    // dialer on its next reconnect.
                    if let crate::dashboard_control::DashboardControlGrant::Peer {
                        profile, ..
                    } = &dashboard_control_grant_for_ws
                    {
                        let operations =
                            crate::access::access_policy::profile_operation_permission_ids(profile);
                        if let Ok(line) =
                            serde_json::to_string(&crate::types::OutboundEvent::PeerGrant {
                                profile: profile.clone(),
                                operations,
                            })
                        {
                            let _ = direct_tx.send(line);
                        }
                    }

                    // Send cached usage data so late-connecting browsers
                    // populate the Usage tab without sending ControlMsg.
                    if let Ok(guard) = last_usage_json.lock() {
                        if let Some(ref usage_json) = *guard {
                            let _ = direct_tx.send(usage_json.clone());
                        }
                    }

                    // Send cached live usage data.
                    if let Ok(guard) = last_live_usage_json.lock() {
                        if let Some(ref live_json) = *guard {
                            let _ = direct_tx.send(live_json.clone());
                        }
                    }

                    // Send cached status (autonomy, session_id, task).
                    if let Ok(guard) = last_status_json.lock() {
                        if let Some(ref status_json) = *guard {
                            let _ = direct_tx.send(status_json.clone());
                        }
                    }

                    // Re-send the latest change-detected per-session state
                    // (session_started / session_vitals / session_goal).
                    // These fire on change only, so without this a late
                    // joiner — a refreshed browser on an idle daemon, or a
                    // peer transport attaching — would never see state that
                    // last changed before this connection existed. Each
                    // session's `session_started` goes FIRST (windows must
                    // exist before state lands on them) and is stamped
                    // `replayed: true` so the frontend rebuilds the window
                    // without live-start side effects (thinking phase,
                    // focus steal, current-task clobber).
                    let session_state_replay: Vec<String> = session_state_lines
                        .lock()
                        .map(|guard| {
                            guard
                                .values()
                                .flat_map(|kinds| {
                                    let started = kinds.get("session_started").map(|line| {
                                        match serde_json::from_str::<serde_json::Value>(line) {
                                            Ok(mut parsed) => {
                                                parsed["replayed"] = serde_json::json!(true);
                                                parsed.to_string()
                                            }
                                            Err(_) => line.clone(),
                                        }
                                    });
                                    started.into_iter().chain(
                                        kinds
                                            .iter()
                                            .filter(|(kind, _)| **kind != "session_started")
                                            .map(|(_, line)| line.clone()),
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    for line in session_state_replay {
                        let _ = direct_tx.send(line);
                    }

                    // Re-send pending DAEMON-SCOPED approvals (no session —
                    // Vault installs, live-audio consent): their pending
                    // sets are process memory, so this replay is how a
                    // reconnecting dashboard re-derives which approval
                    // cards still stand — and after a daemon restart the
                    // (correctly empty) cache is what keeps dead cards
                    // dead. Cleared on approval_resolved, expiry included.
                    let daemon_approval_replay: Vec<String> = daemon_approval_lines
                        .lock()
                        .map(|guard| guard.values().cloned().collect())
                        .unwrap_or_default();
                    for line in daemon_approval_replay {
                        let _ = direct_tx.send(line);
                    }

                    // Send cached autonomy after cached status so it wins
                    // when the latest status event is older than the user's
                    // most recent autonomy switch.
                    if let Ok(guard) = last_autonomy_json.lock() {
                        if let Some(ref autonomy_json) = *guard {
                            let _ = direct_tx.send(autonomy_json.clone());
                        }
                    }

                    // Send the cached capacity view so the pressure chip
                    // reflects a pressured-but-quiet daemon on a fresh
                    // connection.
                    if let Ok(guard) = last_capacity_json.lock() {
                        if let Some(ref capacity_json) = *guard {
                            let _ = direct_tx.send(capacity_json.clone());
                        }
                    }

                    // Send cached external_agent_changed so the dropdown
                    // and status badge reflect the current value on a
                    // fresh browser connection.
                    if let Ok(guard) = last_external_agent_json.lock() {
                        if let Some(ref ea_json) = *guard {
                            let _ = direct_tx.send(ea_json.clone());
                        }
                    }

                    // Send cached user_display_granted so the "your display"
                    // status bar toggle reflects the current grant state on
                    // a refreshed browser. Cache is cleared on revoke so
                    // a revoked state simply results in nothing being sent
                    // (the dashboard's HTML default is "off").
                    if let Ok(guard) = last_user_display_json.lock() {
                        if let Some(ref ud_json) = *guard {
                            if dashboard_control_grant_for_ws.allows_dashboard_event_line(ud_json) {
                                let _ = direct_tx.send(ud_json.clone());
                            }
                        }
                    }

                    // Re-raise still-pending display requests so a
                    // late-connecting dashboard (the exact browser the
                    // attention nudge just summoned) shows the popup.
                    // Requests are short-lived; expired entries are
                    // filtered by the snapshot.
                    if dashboard_control_grant_for_ws.has_owner_dashboard_authority() {
                        for pending in crate::display_requests::registry()
                            .pending_snapshot(crate::display_requests::now_unix_ms())
                        {
                            let line = serde_json::to_string(
                                &crate::types::OutboundEvent::DisplayRequestRaised {
                                    session_id: Some(pending.session_key.clone())
                                        .filter(|s| s != "main"),
                                    id: pending.id,
                                    access: pending.access.as_str().to_string(),
                                    reason: pending.reason.clone(),
                                    expires_unix_ms: pending.expires_unix_ms,
                                },
                            );
                            if let Ok(line) = line {
                                let _ = direct_tx.send(line);
                            }
                        }
                    }

                    let browser_workspaces = dashboard_control_grant_for_ws
                        .project_browser_workspaces(
                            crate::browser_workspace::list_workspaces(&bus).await,
                        );
                    let browser_snapshot = serde_json::json!({
                        "t": "browser_workspace_snapshot",
                        "workspaces": browser_workspaces,
                    });
                    let _ = direct_tx.send(browser_snapshot.to_string());

                    // Replay display_ready for every active display session so
                    // late-connecting browsers (including refreshes) recreate
                    // their DisplaySlots and initiate WebRTC.  Prefer the
                    // live session registry over the broadcast cache — it is
                    // authoritative and handles multiple concurrent displays.
                    //
                    // Phase 5a.1: alongside each display_ready, send a
                    // personalized `display_input_authority_state` so the
                    // browser starts at the authoritative state instead of
                    // `unknown`.  Without this snapshot the chip would only
                    // resolve on the next authority transition, which may
                    // be never if no one ever takes control.
                    //
                    // Frame ordering: `display_ready` goes out now (so the
                    // slot exists before any log replay happens); the
                    // per-display `display_input_authority_state` frame is
                    // deferred until *after* `log_replay` below. **#59**:
                    // browser-side `addDisplaySlot` is now idempotent for
                    // an existing live slot, so a replayed historical
                    // `display_ready` no longer destroys the bootstrap
                    // slot. The deferral here is therefore defense-in-
                    // depth against message ordering and late-replay
                    // state — for example a grant→revoke→grant cycle in
                    // session.jsonl whose intermediate `user_display_revoked`
                    // does tear the bootstrap slot down, after which the
                    // replayed re-grant `display_ready` creates a fresh
                    // slot that needs the authority frame to land on it
                    // rather than on the destroyed predecessor. Sending
                    // the authority frame after replay guarantees it lands
                    // on the *final* slot in every replay shape.
                    let bootstrap_authority_snapshots: Vec<(u32, &'static str)> =
                        if let Some(ref sr) = session_registry {
                            let reg = sr.read().await;
                            let active_ids: Vec<u32> =
                                dashboard_control_grant_for_ws.display_ids(&reg);
                            // Snapshot resolutions + auth states under the
                            // std lock, then drop the guard before any
                            // direct_tx.send calls.
                            let resolutions: Vec<(u32, u32, u32, bool)> = active_ids
                                .iter()
                                .filter_map(|&did| {
                                    dashboard_control_grant_for_ws
                                        .display_session(&reg, did)
                                        .map(|session| {
                                            let (w, h) = session.resolution();
                                            (did, w, h, session.agent_visible())
                                        })
                                })
                                .collect();
                            let auth_snapshots = {
                                let auth = display_input_authority
                                    .read()
                                    .unwrap_or_else(|e| e.into_inner());
                                compute_bootstrap_authority_snapshots(
                                    resolutions.iter().map(|(did, _, _, _)| *did),
                                    &auth,
                                    &connection_id,
                                )
                            };
                            // Send the display_ready frames now; defer the
                            // authority frames until after log_replay.
                            for (did, w, h, agent_visible) in resolutions {
                                let ready = serde_json::json!({
                                    "event": "display_ready",
                                    "display_id": did,
                                    "width": w,
                                    "height": h,
                                    "agent_visible": agent_visible,
                                });
                                let _ = direct_tx.send(ready.to_string());
                            }
                            auth_snapshots
                        } else {
                            // Fallback: use the broadcast-derived cache when
                            // no session registry is available (shouldn't
                            // happen in practice, but keeps the old
                            // behaviour as safety net).  No authority frame
                            // to send in this branch — the cache only holds
                            // display_ready JSON, no holder state.
                            if let Ok(guard) = display_ready_cache.lock() {
                                for display_json in guard.values() {
                                    if dashboard_control_grant_for_ws
                                        .allows_dashboard_event_line(display_json)
                                    {
                                        let _ = direct_tx.send(display_json.clone());
                                    }
                                }
                            }
                            Vec::new()
                        };

                    // Replay session log so late-connecting browsers see
                    // historical events (not just real-time from now on).
                    // Each JSONL entry is converted to an OutboundEvent via
                    // session_log_entry_to_app_event → app_event_to_outbound
                    // so replay drives the same rendering path as live.
                    let replay_log_dir =
                        query_ctx
                            .as_ref()
                            .map(|ctx| ctx.log_dir.clone())
                            .or_else(|| {
                                session_log.as_ref().and_then(|sl| {
                                    sl.lock().ok().map(|log| log.dir().to_path_buf())
                                })
                            });
                    let mut replayed_external_session_ids: HashSet<String> = HashSet::new();
                    if let Some(log_dir) = replay_log_dir.clone() {
                        // Cache-fast after the first connect, but still file IO on a
                        // miss — keep it off the reactor (single-flight in the cache
                        // coalesces concurrent connects).
                        //
                        // The writer is already streaming; once it has exited
                        // (socket closed, grant revoked) nothing queued here
                        // can reach the client, so skip the replay read for a
                        // connection that is already gone. Teardown still runs
                        // through the normal inbound-spawn + join path below.
                        let replay_result = if direct_tx.is_closed() {
                            None
                        } else {
                            tokio::task::spawn_blocking(move || {
                                session_log_replay_payload_from_dir_with_limit(
                                    &log_dir,
                                    Some(WEBSOCKET_BOOTSTRAP_REPLAY_ENTRY_LIMIT),
                                )
                            })
                            .await
                            .ok()
                            .flatten()
                        };
                        if let Some((replay, external_session_id)) = replay_result {
                            if let Some(external_session_id) = external_session_id {
                                replayed_external_session_ids.insert(external_session_id);
                            }
                            if dashboard_control_grant_for_ws.has_owner_dashboard_authority() {
                                let _ = direct_tx.send(replay);
                            } else if let Ok(mut replay) =
                                serde_json::from_str::<serde_json::Value>(&replay)
                            {
                                dashboard_control_grant_for_ws
                                    .filter_dashboard_replay_payload(&mut replay);
                                let _ = direct_tx.send(replay.to_string());
                            } else {
                                eprintln!(
                                    "[web] refusing malformed session replay for scoped dashboard"
                                );
                            }
                        }
                    }

                    let mut active_external_sessions: Vec<(String, String)> =
                        attached_external_sessions
                            .lock()
                            .ok()
                            .map(|guard| {
                                guard
                                    .iter()
                                    .map(|(session_id, source)| {
                                        (session_id.clone(), source.clone())
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                    active_external_sessions.sort_by(|a, b| a.0.cmp(&b.0));
                    for (session_id, source) in active_external_sessions {
                        // Same early-out as the replay read above: the
                        // per-session external replay is file IO nobody can
                        // receive once the writer has exited.
                        if direct_tx.is_closed() {
                            break;
                        }
                        // Wrapper-covered sessions replay from the wrapper
                        // log ONLY. The old mtime tiebreak re-sent the whole
                        // external transcript whenever the backend's file
                        // was momentarily newer — which is the steady state
                        // (Claude Code flushes after the drain logs), so
                        // every connect triple-rendered supervised sessions
                        // (wrapper replay + external replay + hydration).
                        // Pre-attach history for resumed sessions still
                        // arrives via the window-hydration fetch, which
                        // merges instead of re-replaying. This matches the
                        // dashboard-control bootstrap lane, which never had
                        // the mtime override.
                        if replayed_external_session_ids.contains(&session_id) {
                            continue;
                        }
                        if let Some(replay) =
                            external_session_activity_replay_for_websocket(&source, &session_id)
                        {
                            if dashboard_control_grant_for_ws.has_owner_dashboard_authority() {
                                let _ = direct_tx.send(replay);
                            } else if let Ok(mut replay) =
                                serde_json::from_str::<serde_json::Value>(&replay)
                            {
                                dashboard_control_grant_for_ws
                                    .filter_dashboard_replay_payload(&mut replay);
                                let _ = direct_tx.send(replay.to_string());
                            }
                        }
                    }

                    // Phase 5a.1: now that log_replay has finished
                    // recreating display slots from historical events,
                    // send the personalized `display_input_authority_state`
                    // for each currently-active display.  Sending these
                    // before log_replay would land the chip on a slot that
                    // log_replay then destroys (see the slot lifecycle
                    // bookkeeping in `addDisplaySlot` / `removeDisplaySlot`
                    // on the browser side).
                    for (did, state) in bootstrap_authority_snapshots {
                        let auth_msg = serde_json::json!({
                            "t": "display_input_authority_state",
                            "display_id": did,
                            "state": state,
                        });
                        let _ = direct_tx.send(auth_msg.to_string());
                    }

                    // Bootstrap fully queued — open the outbound task's
                    // broadcast lane once these frames have drained.
                    let _ = bootstrap_flushed_tx.send(());

                    // Inbound: WebSocket → EventBus
                    // Handles message types:
                    //   {"t":"presence_connect",...}     → AppEvent::PresenceConnected
                    //   {"t":"presence_disconnect"}      → AppEvent::PresenceDisconnected
                    //   {"t":"voice_log",...}             → AppEvent::VoiceLog
                    //   {"t":"presence_checkpoint",...}   → AppEvent::PresenceCheckpointReceived
                    //   {"t":"voice_diagnostic",...}      → AppEvent::VoiceDiagnostic
                    //   {"t":"tool_request", "id":"...", "tool":"...", "args":{}} → tool_response
                    //   {"action":"status", ...}         → AppEvent::ControlCommand
                    let inbound_ctx = WsInboundCtx {
                        bus: bus.clone(),
                        query_ctx: query_ctx.clone(),
                        direct_tx: direct_tx.clone(),
                        terminal_forward_tx,
                        voice_debug: voice_debug.clone(),
                        live_provider: session_provider.clone(),
                        live_model: session_model.clone(),
                        transcriber: transcriber.clone(),
                        active_presence: active_presence.clone(),
                        display_input_authority: display_input_authority.clone(),
                        authority_change_tx: authority_change_tx.clone(),
                        federated_authority_subscribers: federated_authority_subscribers.clone(),
                        connection_id: connection_id.clone(),
                        dashboard_tabs: dashboard_tabs.clone(),
                        frame_registry: frame_registry.clone(),
                        recording_registry: recording_registry.clone(),
                        session_log: session_log.clone(),
                        session_registry: session_registry.clone(),
                        task_tx: task_tx.clone(),
                        terminal_registry: terminal_registry.clone(),
                        dashboard_control: Arc::clone(&dashboard_control),
                        dashboard_control_grant: dashboard_control_grant_for_ws.clone(),
                        authority_guard: ws_authority_guard,
                        peer_file_transfer_registry: Arc::clone(&peer_file_transfer_registry),
                        hosted_control: Arc::clone(&hosted_control),
                        peer_identity: peer_identity_for_ws.clone(),
                        browser_host_ip,
                        ice_config: ice_config.clone(),
                        tcp_advertised_port,
                        tcp_peer_registry: Arc::clone(&tcp_peer_registry),
                        session_cancel: ws_session_cancel.clone(),
                        voice_broker: voice_broker.clone(),
                    };
                    let inbound = tokio::spawn(ws_inbound_task(inbound_ctx, ws_rx, peer_id));

                    // Attention-nudge presence: a live `/ws` client is the
                    // "somebody is watching" signal that suppresses pushes.
                    crate::attention_nudge::dashboard_connected();

                    let _ = tokio::join!(inbound, outbound);
                    crate::attention_nudge::dashboard_disconnected();
                }
            });
        }
    })
}

// ---------------------------------------------------------------------------
// Bootstrap-cache maintenance (typed bus)
// ---------------------------------------------------------------------------

/// Serialize an AppEvent to the exact wire line browsers receive — the same
/// `app_event_to_outbound` + serde path the outbound broadcaster uses, so
/// cached lines are byte-identical to the broadcast copies they stand in for.
fn bootstrap_wire_line(event: &crate::event::AppEvent) -> Option<String> {
    crate::event::app_event_to_outbound(event)
        .and_then(|outbound| serde_json::to_string(&outbound).ok())
}

/// State fed by [`spawn_bootstrap_cache_maintainer`]: the shared bootstrap
/// caches every new `/ws` connection (and the tunnel's
/// `api_dashboard_bootstrap`) replays, the per-display `display_ready`
/// fallback cache, plus authority state used only for fail-closed recovery
/// when the typed event stream itself has a gap.
pub(crate) struct BootstrapCacheMaintainer {
    pub(crate) caches: crate::dashboard_control::DashboardBootstrapCaches,
    pub(crate) display_ready_cache: Arc<Mutex<HashMap<u32, String>>>,
    pub(crate) display_input_authority: Arc<DisplayInputAuthority>,
    pub(crate) authority_change_tx: broadcast::Sender<DisplayInputAuthorityChange>,
}

impl BootstrapCacheMaintainer {
    fn set_latest(cache: &Arc<Mutex<Option<String>>>, event: &crate::event::AppEvent) {
        if let Some(line) = bootstrap_wire_line(event) {
            if let Ok(mut guard) = cache.lock() {
                *guard = Some(line);
            }
        }
    }

    /// Latest change-detected per-session state (`session_started` /
    /// `session_vitals` / `session_goal` / pending `approval_required` /
    /// `user_question` / raised `coordination_radar`), replayed to late
    /// joiners. Bounded at 256 sessions
    /// against a runaway session-id source: `session_ended` is the normal
    /// prune; overflow evicts the lexicographically first key, which is
    /// arbitrary but keeps it finite.
    fn cache_session_state_line(
        &self,
        kind: &'static str,
        session_id: &str,
        event: &crate::event::AppEvent,
    ) {
        let Some(line) = bootstrap_wire_line(event) else {
            return;
        };
        if let Ok(mut guard) = self.caches.session_state_lines.lock() {
            guard
                .entry(session_id.to_string())
                .or_default()
                .insert(kind, line);
            if guard.len() > 256 {
                if let Some(first) = guard.keys().next().cloned() {
                    guard.remove(&first);
                }
            }
        }
    }

    /// Fold one typed event into the bootstrap caches. Only the variants a
    /// bootstrap replays are serialized; the high-volume stream events
    /// (deltas, context snapshots) fall through untouched.
    pub(crate) fn apply(&self, event: &crate::event::AppEvent) {
        use crate::event::AppEvent as E;
        match event {
            E::DisplayReady { display_id, .. } => {
                if let Some(line) = bootstrap_wire_line(event) {
                    if let Ok(mut guard) = self.display_ready_cache.lock() {
                        guard.insert(*display_id, line);
                    }
                }
            }
            // Evict display_ready on revoke / capture loss; a revoke also
            // clears the cached grant so a refreshed browser after a revoke
            // doesn't re-enable the badge.
            E::UserDisplayRevoked { display_id, .. } => {
                if let Ok(mut guard) = self.display_ready_cache.lock() {
                    guard.remove(display_id);
                }
                if let Ok(mut guard) = self.caches.last_user_display_json.lock() {
                    *guard = None;
                }
            }
            E::DisplayCaptureLost { display_id, .. } => {
                if let Ok(mut guard) = self.display_ready_cache.lock() {
                    guard.remove(display_id);
                }
            }
            E::UserDisplayGranted { .. } => {
                Self::set_latest(&self.caches.last_user_display_json, event)
            }
            E::UsageSnapshot { .. } => Self::set_latest(&self.caches.last_usage_json, event),
            E::LiveUsageUpdate { .. } => Self::set_latest(&self.caches.last_live_usage_json, event),
            E::StatusUpdate { .. } => Self::set_latest(&self.caches.last_status_json, event),
            E::AutonomyChanged { .. } => Self::set_latest(&self.caches.last_autonomy_json, event),
            E::CapacityState { .. } => Self::set_latest(&self.caches.last_capacity_json, event),
            E::ExternalAgentChanged { .. } => {
                Self::set_latest(&self.caches.last_external_agent_json, event)
            }
            E::SessionAttached { .. } | E::SessionIdentity { .. } => {
                if let Some(line) = bootstrap_wire_line(event) {
                    if let Ok(mut guard) = self.caches.attached_external_sessions.lock() {
                        update_external_attached_sessions_from_wire(&mut guard, &line);
                    }
                }
            }
            // A live session's birth announcement: replayed to late joiners
            // so their Activity grid rebuilds windows for work that predates
            // the connection (session_started routinely falls off the
            // tail-limited log replay).
            E::SessionStarted { session_id, .. } => {
                self.cache_session_state_line("session_started", session_id, event)
            }
            E::SessionVitals { session_id, .. } => {
                self.cache_session_state_line("session_vitals", session_id, event)
            }
            E::SessionGoal { session_id, .. } => {
                self.cache_session_state_line("session_goal", session_id, event)
            }
            // Pending approvals/questions: the daemon-side registry survives
            // a page reload but the panel state does not — replay the ask so
            // a reconnecting operator can still answer. Cleared on
            // ApprovalResolved below.
            E::ApprovalRequired {
                session_id: Some(session_id),
                ..
            } => self.cache_session_state_line("approval_required", session_id, event),
            // Daemon-scoped approvals (no session — Vault installs,
            // live-audio consent) get the same replay treatment in their
            // own id-keyed cache: their arming gates hold the only pending
            // state, and it is process memory. Bounded like the session
            // map; ids are monotonic, so evicting the first key drops the
            // oldest proposal.
            E::ApprovalRequired {
                session_id: None,
                id,
                ..
            } => {
                if let Some(line) = bootstrap_wire_line(event) {
                    if let Ok(mut guard) = self.caches.daemon_approval_lines.lock() {
                        guard.insert(*id, line);
                        while guard.len() > 64 {
                            let Some(first) = guard.keys().next().copied() else {
                                break;
                            };
                            guard.remove(&first);
                        }
                    }
                }
            }
            E::UserQuestionRequired {
                session_id: Some(session_id),
                ..
            } => self.cache_session_state_line("user_question", session_id, event),
            // A raised coordination-radar flag has no other daemon-side
            // registry the bootstrap could read, so without this cache a WS
            // flap or page reload silently dropped a still-raised flag from
            // the attention set (the SPA clears on disconnect by design and
            // rebuilds only from this replay). One flag per session — the
            // tracker's invariant — so one line per session; `resolved`
            // retracts it and `session_ended` prunes with the session.
            E::CoordinationRadar {
                session_id, state, ..
            } => match state {
                crate::types::CoordinationRadarState::Raised => {
                    self.cache_session_state_line("coordination_radar", session_id, event)
                }
                crate::types::CoordinationRadarState::Resolved => {
                    if let Ok(mut guard) = self.caches.session_state_lines.lock() {
                        if let Some(kinds) = guard.get_mut(session_id) {
                            kinds.remove("coordination_radar");
                        }
                    }
                }
            },
            E::ApprovalResolved { session_id, id, .. } => {
                // Ids are process-unique, so clearing the daemon-scoped
                // cache by id alone is exact regardless of which lane's
                // resolution announced it.
                if let Ok(mut guard) = self.caches.daemon_approval_lines.lock() {
                    guard.remove(id);
                }
                if let Some(session_id) = session_id {
                    if let Ok(mut guard) = self.caches.session_state_lines.lock() {
                        if let Some(kinds) = guard.get_mut(session_id) {
                            for kind in ["approval_required", "user_question"] {
                                let matches = kinds
                                    .get(kind)
                                    .and_then(|cached| {
                                        serde_json::from_str::<serde_json::Value>(cached).ok()
                                    })
                                    .is_some_and(|cached| cached["id"].as_u64() == Some(*id));
                                if matches {
                                    kinds.remove(kind);
                                }
                            }
                        }
                    }
                }
            }
            E::SessionEnded { session_id, .. } => {
                if let Some(line) = bootstrap_wire_line(event) {
                    if let Ok(mut guard) = self.caches.attached_external_sessions.lock() {
                        update_external_attached_sessions_from_wire(&mut guard, &line);
                    }
                }
                if let Ok(mut guard) = self.caches.session_state_lines.lock() {
                    guard.remove(session_id);
                }
            }
            _ => {}
        }
    }

    /// The maintainer lagged the typed bus: any number of grants, revokes,
    /// approvals, or session ends were missed, so every cached line may now
    /// be a ghost. Clear the affected sections — the next bootstrap omits
    /// stale lines instead of replaying them, and each cache refills on its
    /// next live event:
    /// - `display_ready_cache` is only the bootstrap's NO-registry fallback;
    ///   whenever a session registry exists the bootstrap already reads that
    ///   ground truth directly, so clearing here never blanks a live path.
    /// - the "latest line" caches (usage/status/autonomy/agent/grant) have
    ///   no in-scope authority to rebuild from; empty means the dashboard
    ///   falls back to its defaults instead of trusting a stale value.
    /// - pending approvals/questions clear rather than replay as ghosts;
    ///   the daemon-side approval registry still holds the real pending set
    ///   and live `approval_required` re-emissions repopulate the panel.
    pub(crate) fn clear_on_gap(&self) {
        for (display_id, revision) in self.display_input_authority.clear_all() {
            let _ = self.authority_change_tx.send(DisplayInputAuthorityChange {
                display_id,
                holder: None,
                revision,
            });
        }
        if let Ok(mut guard) = self.display_ready_cache.lock() {
            guard.clear();
        }
        for cache in [
            &self.caches.last_usage_json,
            &self.caches.last_live_usage_json,
            &self.caches.last_status_json,
            &self.caches.last_autonomy_json,
            &self.caches.last_capacity_json,
            &self.caches.last_external_agent_json,
            &self.caches.last_user_display_json,
        ] {
            if let Ok(mut guard) = cache.lock() {
                *guard = None;
            }
        }
        if let Ok(mut guard) = self.caches.attached_external_sessions.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.caches.session_state_lines.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.caches.daemon_approval_lines.lock() {
            guard.clear();
        }
    }
}

/// Drive a [`BootstrapCacheMaintainer`] from the typed event bus.
fn spawn_bootstrap_cache_maintainer(
    bus: &EventBus,
    maintainer: BootstrapCacheMaintainer,
) -> tokio::task::JoinHandle<()> {
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(event) => maintainer.apply(&event),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    eprintln!(
                        "[web_gateway] bootstrap-cache maintainer lagged the event bus \
                         ({skipped} events skipped); clearing caches so bootstraps omit \
                         stale state instead of replaying ghosts"
                    );
                    maintainer.clear_on_gap();
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod bootstrap_cache_tests {
    use super::*;
    use crate::event::AppEvent;

    fn maintainer() -> (
        BootstrapCacheMaintainer,
        broadcast::Receiver<DisplayInputAuthorityChange>,
    ) {
        let (authority_change_tx, authority_rx) = broadcast::channel(8);
        (
            BootstrapCacheMaintainer {
                caches: crate::dashboard_control::DashboardBootstrapCaches::default(),
                display_ready_cache: Arc::new(Mutex::new(HashMap::new())),
                display_input_authority: Arc::new(DisplayInputAuthority::default()),
                authority_change_tx,
            },
            authority_rx,
        )
    }

    fn status_event(session_id: &str, phase: &str) -> AppEvent {
        AppEvent::StatusUpdate {
            turn: 1,
            phase: phase.to_string(),
            autonomy: "medium".to_string(),
            session_id: session_id.to_string(),
            task: "task".to_string(),
        }
    }

    #[test]
    fn typed_events_fill_the_caches_with_wire_lines() {
        let (m, _authority_rx) = maintainer();
        let display_cache = m.display_ready_cache.clone();

        m.apply(&status_event("s-1", "running"));
        let status_line = m
            .caches
            .last_status_json
            .lock()
            .unwrap()
            .clone()
            .expect("status cached");
        let parsed: serde_json::Value = serde_json::from_str(&status_line).unwrap();
        assert_eq!(parsed["event"], "status", "cached line is the wire shape");
        assert_eq!(parsed["session_id"], "s-1");

        m.apply(&AppEvent::AutonomyChanged {
            autonomy: "High".to_string(),
        });
        assert!(m
            .caches
            .last_autonomy_json
            .lock()
            .unwrap()
            .as_deref()
            .unwrap()
            .contains("\"autonomy_changed\""));

        // display_ready caches per display. The synchronous session-registry
        // lifecycle observer owns authority invalidation and UI notification.
        m.apply(&AppEvent::DisplayReady {
            display_id: 3,
            width: 1280,
            height: 720,
            agent_visible: true,
        });
        assert!(display_cache.lock().unwrap().contains_key(&3));

        // Grant cached; revoke clears it AND evicts the display entry.
        m.apply(&AppEvent::UserDisplayGranted {
            display_id: 3,
            agent_visible: true,
        });
        assert!(m.caches.last_user_display_json.lock().unwrap().is_some());
        m.apply(&AppEvent::UserDisplayRevoked {
            display_id: 3,
            note: None,
        });
        assert!(m.caches.last_user_display_json.lock().unwrap().is_none());
        assert!(!display_cache.lock().unwrap().contains_key(&3));
    }

    #[test]
    fn pending_ask_lines_track_their_resolution_by_id() {
        let (m, _rx) = maintainer();
        m.apply(&AppEvent::ApprovalRequired {
            session_id: Some("s-1".to_string()),
            id: 41,
            command_preview: "rm -rf scratch".to_string(),
            category: crate::autonomy::ActionCategory::CommandExec,
        });
        assert!(
            m.caches.session_state_lines.lock().unwrap()["s-1"].contains_key("approval_required")
        );

        // A different id resolving must NOT clear the pending ask.
        m.apply(&AppEvent::ApprovalResolved {
            session_id: Some("s-1".to_string()),
            id: 40,
            action: "approved".to_string(),
        });
        assert!(
            m.caches.session_state_lines.lock().unwrap()["s-1"].contains_key("approval_required")
        );

        // The matching id clears it — no ghost approval on the next
        // bootstrap.
        m.apply(&AppEvent::ApprovalResolved {
            session_id: Some("s-1".to_string()),
            id: 41,
            action: "approved".to_string(),
        });
        assert!(
            !m.caches.session_state_lines.lock().unwrap()["s-1"].contains_key("approval_required")
        );
    }

    /// Daemon-scoped (sessionless) pending approvals — the Vault install /
    /// live-audio consent family — ride their own id-keyed replay cache:
    /// cached while pending so a reconnecting dashboard re-derives the
    /// card, cleared on ANY resolution of the id (the gates emit
    /// `ApprovalResolved` on every outcome, expiry included), bounded
    /// oldest-first, and swept by `clear_on_gap` like every other section.
    #[test]
    fn daemon_scoped_pending_approvals_replay_until_resolved() {
        let (m, _rx) = maintainer();
        let armed = |id: u64| AppEvent::ApprovalRequired {
            session_id: None,
            id,
            command_preview: "curl -fsSL https://example.invalid | bash".to_string(),
            category: crate::autonomy::ActionCategory::CommandExec,
        };
        m.apply(&armed(51));
        {
            let guard = m.caches.daemon_approval_lines.lock().unwrap();
            let line = guard.get(&51).expect("sessionless approval cached");
            let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(parsed["event"], "approval_required");
            assert_eq!(parsed["id"], 51);
        }

        // A different id resolving leaves it pending; the matching id —
        // sessionless or not — clears it.
        m.apply(&AppEvent::ApprovalResolved {
            session_id: None,
            id: 50,
            action: "approve".to_string(),
        });
        assert!(m
            .caches
            .daemon_approval_lines
            .lock()
            .unwrap()
            .contains_key(&51));
        m.apply(&AppEvent::ApprovalResolved {
            session_id: None,
            id: 51,
            action: "timeout".to_string(),
        });
        assert!(
            !m.caches
                .daemon_approval_lines
                .lock()
                .unwrap()
                .contains_key(&51),
            "an expired proposal must not replay as a ghost card"
        );

        // Bounded: 65 pending ids keep only the newest 64 (ids are
        // monotonic, so the first key is the oldest).
        for id in 100..165 {
            m.apply(&armed(id));
        }
        {
            let guard = m.caches.daemon_approval_lines.lock().unwrap();
            assert_eq!(guard.len(), 64);
            assert!(!guard.contains_key(&100), "oldest evicted at the bound");
            assert!(guard.contains_key(&164));
        }

        m.clear_on_gap();
        assert!(
            m.caches.daemon_approval_lines.lock().unwrap().is_empty(),
            "a lagged maintainer must not replay ghost approvals"
        );
    }

    #[test]
    fn radar_items_survive_ws_reconnect() {
        // A raised radar flag is cached as a per-session state line, so the
        // bootstrap replay rebuilds the SPA's `radar` attention item after a
        // WS flap or reload instead of letting it silently vanish (the SPA
        // clears its whole attention set on disconnect by design).
        let (m, _rx) = maintainer();
        m.apply(&AppEvent::CoordinationRadar {
            session_id: "s-9".to_string(),
            id: "space-key".to_string(),
            state: crate::types::CoordinationRadarState::Raised,
        });
        let line =
            m.caches.session_state_lines.lock().unwrap()["s-9"]["coordination_radar"].clone();
        assert!(
            line.contains("\"coordination_radar\"") && line.contains("\"raised\""),
            "cached line must be the raise wire event itself: {line}"
        );

        // Resolve retracts the cached raise — no ghost flag on the next
        // bootstrap.
        m.apply(&AppEvent::CoordinationRadar {
            session_id: "s-9".to_string(),
            id: "space-key".to_string(),
            state: crate::types::CoordinationRadarState::Resolved,
        });
        assert!(
            !m.caches.session_state_lines.lock().unwrap()["s-9"].contains_key("coordination_radar")
        );
    }

    #[test]
    fn session_end_prunes_session_state() {
        let (m, _rx) = maintainer();
        m.apply(&AppEvent::SessionStarted {
            session_id: "s-2".to_string(),
            task: Some("t".to_string()),
        });
        assert!(m
            .caches
            .session_state_lines
            .lock()
            .unwrap()
            .contains_key("s-2"));
        m.apply(&AppEvent::SessionEnded {
            session_id: "s-2".to_string(),
            reason: "done".to_string(),
            error_kind: None,
        });
        assert!(!m
            .caches
            .session_state_lines
            .lock()
            .unwrap()
            .contains_key("s-2"));
    }

    /// Lag policy: clear every affected section so a bootstrap after the
    /// gap omits possibly-stale lines instead of replaying ghosts.
    #[test]
    fn clear_on_gap_empties_every_cache_section() {
        let (m, mut authority_rx) = maintainer();
        let display_cache = m.display_ready_cache.clone();
        let revision = m.display_input_authority.revision(1);
        m.display_input_authority.write().unwrap().insert(
            1,
            DisplayInputHolder::LocalWs {
                connection_id: "stale-holder".to_string(),
                direct_tx: mpsc::unbounded_channel().0,
            },
        );
        m.apply(&status_event("s-1", "running"));
        m.apply(&AppEvent::DisplayReady {
            display_id: 1,
            width: 640,
            height: 480,
            agent_visible: true,
        });
        m.apply(&AppEvent::SessionStarted {
            session_id: "s-1".to_string(),
            task: None,
        });
        m.apply(&AppEvent::UserDisplayGranted {
            display_id: 1,
            agent_visible: true,
        });

        m.clear_on_gap();

        assert!(m.caches.last_status_json.lock().unwrap().is_none());
        assert!(m.caches.last_user_display_json.lock().unwrap().is_none());
        assert!(m.caches.session_state_lines.lock().unwrap().is_empty());
        assert!(m
            .caches
            .attached_external_sessions
            .lock()
            .unwrap()
            .is_empty());
        assert!(display_cache.lock().unwrap().is_empty());
        assert!(m.display_input_authority.read().unwrap().is_empty());
        assert_eq!(revision.load(Ordering::SeqCst), 1);
        let cleared = authority_rx.try_recv().expect("gap publishes unclaimed");
        assert_eq!(cleared.display_id, 1);
        assert!(cleared.holder.is_none());
    }

    /// End to end: intents flooding past the broadcast ring can lag the
    /// old string maintainer; the typed one keeps serving fresh state and
    /// resync lines mirror the bootstrap subset.
    #[test]
    fn resync_lines_replay_cached_state_with_session_started_stamped() {
        let (m, _rx) = maintainer();
        m.apply(&AppEvent::SessionStarted {
            session_id: "s-3".to_string(),
            task: Some("hello".to_string()),
        });
        m.apply(&status_event("s-3", "running"));
        let lines = crate::web_gateway::ws_session::bootstrap_cache_resync_lines(&m.caches);
        let started = lines
            .iter()
            .find(|line| line.contains("\"session_started\""))
            .expect("session_started replayed");
        let parsed: serde_json::Value = serde_json::from_str(started).unwrap();
        assert_eq!(
            parsed["replayed"], true,
            "resync must stamp session_started like the bootstrap replay"
        );
        assert!(lines
            .iter()
            .any(|line| line.contains("\"event\":\"status\"")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TEST_ENV_LOCK;
    use crate::types::OutboundEvent;
    use crate::web_gateway::tests::{next_ws_json_matching, EnvVarGuard};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct RelayIngressTestGateway {
        task: tokio::task::JoinHandle<()>,
        direct_addr: std::net::SocketAddr,
        relay_addr: std::net::SocketAddr,
        server_cert: rustls::pki_types::CertificateDer<'static>,
        access_dir: tempfile::TempDir,
        hosted_identity_path: std::path::PathBuf,
        bus: EventBus,
    }

    impl Drop for RelayIngressTestGateway {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn spawn_relay_ingress_test_gateway() -> RelayIngressTestGateway {
        spawn_relay_ingress_test_gateway_with_config(WebGatewayConfig::default()).await
    }

    async fn spawn_relay_ingress_test_gateway_with_config(
        mut config: WebGatewayConfig,
    ) -> RelayIngressTestGateway {
        let access_dir = tempfile::tempdir().expect("relay gateway test access store");
        let hosted_identity_path = access_dir.path().join("hosted-identity.pk8");
        config.hosted_control_identity_path = Some(hosted_identity_path.clone());
        config.hosted_control_daemon_label = Some("Test daemon".to_string());
        let identity = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_path = access_dir.path().join("server.crt");
        let key_path = access_dir.path().join("server.key");
        std::fs::write(&cert_path, identity.cert.pem()).unwrap();
        std::fs::write(&key_path, identity.signing_key.serialize_pem()).unwrap();
        let acceptor =
            crate::web_tls::build_single_cert_acceptor(&crate::web_tls::TlsCertSource::Files {
                cert_path,
                key_path,
            })
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = listener.local_addr().unwrap();
        let relay_ingress_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_ingress_listener.local_addr().unwrap();
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);
        let task = spawn_web_gateway_from_cert_dir_with_relay_listener(
            listener,
            bus.clone(),
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            Some(acceptor),
            None,
            access_dir.path().to_path_buf(),
            Some(relay_ingress_listener),
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        RelayIngressTestGateway {
            task,
            direct_addr,
            relay_addr,
            server_cert: identity.cert.der().clone(),
            access_dir,
            hosted_identity_path,
            bus,
        }
    }

    /// Insert this process's loopback admission token after the request
    /// line, the way every owner client presents it — raw-request tests
    /// stopped being admissible tokenless when the loopback gate
    /// shipped. Requests that already carry the header pass through.
    fn with_test_loopback_token(request: &str) -> String {
        if request
            .to_ascii_lowercase()
            .contains("\r\nx-intendant-loopback-token:")
        {
            return request.to_string();
        }
        request.replacen(
            "\r\n",
            &format!(
                "\r\nx-intendant-loopback-token: {}\r\n",
                crate::loopback_token::loopback_admission_token()
            ),
            1,
        )
    }

    async fn tls_request(
        addr: std::net::SocketAddr,
        server_cert: rustls::pki_types::CertificateDer<'static>,
        request: &str,
    ) -> String {
        let mut tls = tls_test_stream(addr, server_cert).await;
        tls.write_all(with_test_loopback_token(request).as_bytes())
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(
            tokio::time::Duration::from_secs(10),
            tls.read_to_end(&mut response),
        )
        .await
        .expect("relay ingress response timed out")
        .unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn relay_tls_request(
        addr: std::net::SocketAddr,
        server_cert: rustls::pki_types::CertificateDer<'static>,
        request: &str,
    ) -> String {
        let mut tls = relay_tls_test_stream(addr, server_cert).await;
        // Injected on the relay lane too — deliberately: the admission
        // token must never make relay ingress trusted-local, so these
        // tests' relay refusals hold WITH the token presented.
        tls.write_all(with_test_loopback_token(request).as_bytes())
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(
            tokio::time::Duration::from_secs(10),
            tls.read_to_end(&mut response),
        )
        .await
        .expect("relay ingress response timed out")
        .unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn tls_test_stream(
        addr: std::net::SocketAddr,
        server_cert: rustls::pki_types::CertificateDer<'static>,
    ) -> tokio_rustls::client::TlsStream<tokio::net::TcpStream> {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tls_test_stream_from_tcp(tcp, server_cert).await
    }

    async fn relay_tls_test_stream(
        addr: std::net::SocketAddr,
        server_cert: rustls::pki_types::CertificateDer<'static>,
    ) -> tokio_rustls::client::TlsStream<tokio::net::TcpStream> {
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            format!(
                "{} {}\n",
                crate::relay_tunnel::GATEWAY_RELAY_SOURCE_MAGIC,
                "a".repeat(43)
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        tls_test_stream_from_tcp(tcp, server_cert).await
    }

    async fn tls_test_stream_from_tcp(
        tcp: tokio::net::TcpStream,
        server_cert: rustls::pki_types::CertificateDer<'static>,
    ) -> tokio_rustls::client::TlsStream<tokio::net::TcpStream> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(server_cert).unwrap();
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let server_name = rustls::pki_types::ServerName::try_from("localhost".to_string()).unwrap();
        connector.connect(server_name, tcp).await.unwrap()
    }

    /// Relay-ingress gateway whose acceptor requests client certificates
    /// against a real access CA (`ClientAuth::OptionalCa`, the production
    /// shape from `startup/web.rs`), so tests can present CA-minted peer
    /// client identities and install identity records beside them.
    struct PeerAuthRelayGateway {
        gateway: RelayIngressTestGateway,
        /// The access CA certificate — the client-side trust root for the
        /// CA-signed server certificate.
        ca_der: rustls::pki_types::CertificateDer<'static>,
    }

    impl PeerAuthRelayGateway {
        fn access_dir(&self) -> &std::path::Path {
            self.gateway.access_dir.path()
        }
    }

    async fn spawn_relay_ingress_test_gateway_with_peer_auth(
        mut config: WebGatewayConfig,
    ) -> PeerAuthRelayGateway {
        let access_dir = tempfile::tempdir().expect("relay gateway test access store");
        let hosted_identity_path = access_dir.path().join("hosted-identity.pk8");
        config.hosted_control_identity_path = Some(hosted_identity_path.clone());
        let server_names = crate::access::certs::ServerNames::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            [],
            [],
        )
        .unwrap();
        crate::access::certs::ensure_certs(access_dir.path(), &server_names, "relay-test", false)
            .expect("generate access CA + server certificate");
        let acceptor = crate::web_tls::build_single_cert_acceptor_with_client_auth(
            &crate::web_tls::TlsCertSource::Files {
                cert_path: access_dir.path().join("server.crt"),
                key_path: access_dir.path().join("server.key"),
            },
            &crate::web_tls::ClientAuth::OptionalCa {
                ca_path: access_dir.path().join("ca.crt"),
            },
        )
        .unwrap();
        let ca_pem = std::fs::read_to_string(access_dir.path().join("ca.crt")).unwrap();
        let ca_der = rustls::pki_types::CertificateDer::from(
            pem::parse(ca_pem.as_bytes()).unwrap().contents().to_vec(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = listener.local_addr().unwrap();
        let relay_ingress_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_ingress_listener.local_addr().unwrap();
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);
        let task = spawn_web_gateway_from_cert_dir_with_relay_listener(
            listener,
            bus.clone(),
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            Some(acceptor),
            None,
            access_dir.path().to_path_buf(),
            Some(relay_ingress_listener),
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        PeerAuthRelayGateway {
            gateway: RelayIngressTestGateway {
                task,
                direct_addr,
                relay_addr,
                server_cert: ca_der.clone(),
                access_dir,
                hosted_identity_path,
                bus,
            },
            ca_der,
        }
    }

    /// TLS stream presenting a CA-minted client identity — the wire shape
    /// of a dialing peer daemon (or, without an identity record installed,
    /// of a browser-enrolled mTLS client).
    async fn tls_client_identity_stream(
        tcp: tokio::net::TcpStream,
        ca_der: rustls::pki_types::CertificateDer<'static>,
        identity: &crate::access::certs::IssuedClientIdentity,
    ) -> tokio_rustls::client::TlsStream<tokio::net::TcpStream> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca_der).unwrap();
        let chain = vec![rustls::pki_types::CertificateDer::from(
            pem::parse(identity.cert_pem.as_bytes())
                .unwrap()
                .contents()
                .to_vec(),
        )];
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            pem::parse(identity.key_pem.as_bytes())
                .unwrap()
                .contents()
                .to_vec()
                .into(),
        );
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)
            .unwrap();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let server_name = rustls::pki_types::ServerName::try_from("localhost".to_string()).unwrap();
        connector.connect(server_name, tcp).await.unwrap()
    }

    /// One request over the given lane with a client identity presented.
    /// `peer_header` mirrors the peer transport's `x-intendant-peer: 1`
    /// routing hint (a browser-enrolled client sends no such header).
    /// Reads to connection close — refusal lanes all close.
    async fn identity_request(
        addr: std::net::SocketAddr,
        via_relay: bool,
        ca_der: rustls::pki_types::CertificateDer<'static>,
        identity: &crate::access::certs::IssuedClientIdentity,
        peer_header: bool,
        request: &str,
    ) -> String {
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        if via_relay {
            tcp.write_all(
                format!(
                    "{} {}\n",
                    crate::relay_tunnel::GATEWAY_RELAY_SOURCE_MAGIC,
                    "a".repeat(43)
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        }
        let mut tls = tls_client_identity_stream(tcp, ca_der, identity).await;
        let request = if peer_header {
            request.replacen("\r\n", "\r\nx-intendant-peer: 1\r\n", 1)
        } else {
            request.to_string()
        };
        tls.write_all(with_test_loopback_token(&request).as_bytes())
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(
            tokio::time::Duration::from_secs(10),
            tls.read_to_end(&mut response),
        )
        .await
        .expect("identity request response timed out")
        .unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    /// Same as [`identity_request`] but returns as soon as the response
    /// head is complete — a successful WebSocket upgrade (101) never
    /// closes the stream, so reading to EOF would hang there.
    async fn identity_request_head(
        addr: std::net::SocketAddr,
        via_relay: bool,
        ca_der: rustls::pki_types::CertificateDer<'static>,
        identity: &crate::access::certs::IssuedClientIdentity,
        peer_header: bool,
        request: &str,
    ) -> String {
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        if via_relay {
            tcp.write_all(
                format!(
                    "{} {}\n",
                    crate::relay_tunnel::GATEWAY_RELAY_SOURCE_MAGIC,
                    "a".repeat(43)
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        }
        let mut tls = tls_client_identity_stream(tcp, ca_der, identity).await;
        let request = if peer_header {
            request.replacen("\r\n", "\r\nx-intendant-peer: 1\r\n", 1)
        } else {
            request.to_string()
        };
        tls.write_all(with_test_loopback_token(&request).as_bytes())
            .await
            .unwrap();
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        tokio::time::timeout(tokio::time::Duration::from_secs(10), async {
            while !response.ends_with(b"\r\n\r\n") {
                match tls.read(&mut byte).await {
                    Ok(0) => break,
                    Ok(_) => response.extend_from_slice(&byte),
                    Err(_) => break,
                }
            }
        })
        .await
        .expect("identity request head timed out");
        String::from_utf8_lossy(&response).into_owned()
    }

    const WS_UPGRADE_REQUEST: &str = "GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    const CONFIG_REQUEST: &str =
        "GET /config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    /// The exact fleet-lane refusal string pinned by
    /// `reachability_relay_ingress_is_discovery_only_not_trusted_local` —
    /// with the admission key OFF it must stay byte-identical for every
    /// credential class, active peer identities included.
    const DISCOVERY_ONLY_REFUSAL: &str = "the public fleet-name endpoint is discovery-only without a valid bounded lease; use loopback or the independently fingerprint-verified direct mTLS address for control";

    fn http_json(response: &str) -> serde_json::Value {
        let body = response
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .expect("HTTP response has a body separator");
        serde_json::from_str(body).expect("HTTP response body is JSON")
    }

    struct HostedBrowserKey {
        pair: ring::signature::EcdsaKeyPair,
        public_key: String,
    }

    fn hosted_browser_key() -> HostedBrowserKey {
        use ring::signature::KeyPair as _;

        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &rng,
        )
        .unwrap();
        let pair = ring::signature::EcdsaKeyPair::from_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8.as_ref(),
            &rng,
        )
        .unwrap();
        HostedBrowserKey {
            public_key: crate::daemon_identity::b64u(pair.public_key().as_ref()),
            pair,
        }
    }

    fn hosted_sign(key: &HostedBrowserKey, payload: &str) -> String {
        let rng = ring::rand::SystemRandom::new();
        crate::daemon_identity::b64u(key.pair.sign(&rng, payload.as_bytes()).unwrap().as_ref())
    }

    fn hosted_http_request(method: &str, target: &str, body: Option<&str>) -> String {
        let body = body.unwrap_or("");
        let content_headers = if body.is_empty() {
            String::new()
        } else {
            format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            )
        };
        format!(
            "{method} {target} HTTP/1.1\r\nHost: localhost\r\n{content_headers}Connection: close\r\n\r\n{body}"
        )
    }

    fn hosted_proof_headers(
        key: &HostedBrowserKey,
        lease: &crate::access::hosted_control::HostedLeaseDocument,
        method: &str,
        target: &str,
        nonce: &str,
    ) -> String {
        let timestamp = crate::access::client_key::now_unix_ms();
        let payload = format!(
            "{}\n{}\n{}\ndaemon-test\n{}\n{}\n{}",
            crate::access::hosted_control::REQUEST_PROOF_PROTOCOL,
            method.to_ascii_uppercase(),
            target,
            lease.document_sha256,
            nonce,
            timestamp,
        );
        format!(
            "X-Intendant-Hosted-Lease: {}\r\nX-Intendant-Hosted-Nonce: {nonce}\r\nX-Intendant-Hosted-Timestamp: {timestamp}\r\nX-Intendant-Hosted-Proof: {}\r\n",
            lease.lease_id,
            hosted_sign(key, &payload),
        )
    }

    async fn next_ws_json_type<S>(ws_rx: &mut S, ty: &str) -> serde_json::Value
    where
        S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        next_ws_json_matching(ws_rx, |json| json["t"] == ty).await
    }

    #[tokio::test]
    async fn test_spawn_web_gateway_lifecycle() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );

        // Give it a moment to start
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        handle.abort();
    }

    #[tokio::test]
    async fn relay_config_binds_a_dedicated_loopback_only_ingress() {
        let config = crate::project::ConnectConfig {
            enabled: false,
            relay_enabled: true,
            ..Default::default()
        };
        let listener = bind_relay_gateway_ingress(&config)
            .expect("boot-pinned relay config should bind even while Connect is disabled");
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);

        for enabled in [false, true] {
            let config = crate::project::ConnectConfig {
                enabled,
                relay_enabled: false,
                ..Default::default()
            };
            assert!(
                bind_relay_gateway_ingress(&config).is_none(),
                "Connect enablement must not create an ingress without relay opt-in"
            );
        }
    }

    #[tokio::test]
    async fn reachability_relay_ingress_is_discovery_only_not_trusted_local() {
        let gateway = spawn_relay_ingress_test_gateway().await;
        let direct = tls_request(
            gateway.direct_addr,
            gateway.server_cert.clone(),
            "GET /config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            direct.starts_with("HTTP/1.1 200"),
            "genuine direct loopback must retain the trusted-local lane: {direct}"
        );
        let dark_management = tls_request(
            gateway.direct_addr,
            gateway.server_cert.clone(),
            &hosted_http_request("GET", "/api/access/hosted-control", None),
        )
        .await;
        assert!(
            dark_management.starts_with("HTTP/1.1 404"),
            "the disabled program must remain absent from trusted dashboard APIs: {dark_management}"
        );

        for request in [
            "GET /config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        ] {
            let response = relay_tls_request(
                gateway.relay_addr,
                gateway.server_cert.clone(),
                request,
            )
            .await;
            assert!(
                response.starts_with("HTTP/1.1 403") && response.contains("discovery-only"),
                "relay ingress must refuse protected traffic independently of localhost SNI/Host and optional client-auth configuration: {response}"
            );
        }

        let public = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            "GET /connect/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            public.starts_with("HTTP/1.1 200"),
            "authority-free discovery bytes must remain reachable through the relay: {public}"
        );
        let dark_bootstrap = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &hosted_http_request("GET", "/api/hosted-control/bootstrap", None),
        )
        .await;
        assert!(
            dark_bootstrap.starts_with("HTTP/1.1 404"),
            "a dark hosted lane must be indistinguishable from an absent endpoint: {dark_bootstrap}"
        );
        assert!(
            !gateway.hosted_identity_path.exists(),
            "the dark path must not create hosted-control identity material"
        );

        let mut cleartext = tokio::net::TcpStream::connect(gateway.relay_addr)
            .await
            .unwrap();
        let token = loopback_mcp_auth_token();
        cleartext
            .write_all(
                format!(
                    "{} {}\n\
                     POST /mcp?mcp_token={token} HTTP/1.1\r\n\
                     Host: localhost\r\n\
                     Content-Length: 0\r\n\
                     Connection: close\r\n\r\n",
                    crate::relay_tunnel::GATEWAY_RELAY_SOURCE_MAGIC,
                    "a".repeat(43),
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut cleartext_response = Vec::new();
        let _ = tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            cleartext.read_to_end(&mut cleartext_response),
        )
        .await
        .expect("non-TLS relay ingress must close promptly");
        assert!(
            cleartext_response.is_empty(),
            "relay ingress must not enter the cleartext loopback MCP lane: {}",
            String::from_utf8_lossy(&cleartext_response)
        );
    }

    #[tokio::test]
    async fn hosted_lease_is_the_only_relay_control_authority() {
        use futures_util::{SinkExt as _, StreamExt as _};

        let mut config = WebGatewayConfig::default();
        config.connect.hosted_control_enabled = true;
        config.connect.daemon_id = Some("daemon-test".to_string());
        let gateway = spawn_relay_ingress_test_gateway_with_config(config).await;

        std::fs::write(
            gateway
                .access_dir
                .path()
                .join("fleet-origin-provenance.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": 1,
                "zone": "fleet.example.test",
                "name": "daemon.fleet.example.test",
                "known_names": ["daemon.fleet.example.test"],
                "provenance_incomplete": false,
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            gateway.access_dir.path().join("fleet-cert-serials.json"),
            serde_json::to_vec_pretty(&serde_json::json!([{
                "serial_hex": "00a1b2",
                "name": "daemon.fleet.example.test",
                "directory": "https://acme.example.test/directory",
                "issued_unix_ms": 1_700_000_000_000_u64,
            }]))
            .unwrap(),
        )
        .unwrap();
        let direct_ledger = tls_request(
            gateway.direct_addr,
            gateway.server_cert.clone(),
            &hosted_http_request("GET", "/api/hosted-control/certificate-ledger", None),
        )
        .await;
        assert!(
            direct_ledger.starts_with("HTTP/1.1 200"),
            "the signed ledger must be fetchable over the authenticated direct peer route: {direct_ledger}"
        );
        let direct_ledger: crate::access::hosted_control::HostedCertificateLedger =
            serde_json::from_value(http_json(&direct_ledger)).unwrap();
        crate::access::hosted_control::verify_certificate_ledger(&direct_ledger).unwrap();
        assert_eq!(
            direct_ledger.fleet_origin,
            "https://daemon.fleet.example.test"
        );
        assert_eq!(direct_ledger.serials, ["a1b2"]);

        let direct_bootstrap = tls_request(
            gateway.direct_addr,
            gateway.server_cert.clone(),
            &hosted_http_request("GET", "/api/hosted-control/bootstrap", None),
        )
        .await;
        assert!(
            direct_bootstrap.starts_with("HTTP/1.1 404"),
            "the hosted gate must not replace a direct trusted dashboard: {direct_bootstrap}"
        );

        let bootstrap_response = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &hosted_http_request("GET", "/api/hosted-control/bootstrap", None),
        )
        .await;
        assert!(
            bootstrap_response.starts_with("HTTP/1.1 200"),
            "enabled relay bootstrap must be public: {bootstrap_response}"
        );
        let bootstrap: crate::access::hosted_control::HostedControlBootstrap =
            serde_json::from_value(http_json(&bootstrap_response)).unwrap();
        assert_eq!(bootstrap.daemon_id, "daemon-test");
        assert_eq!(bootstrap.fleet_origin, "https://localhost");
        assert!(
            !bootstrap.display_media_relay_configured,
            "control relay must not be reported as display media reachability"
        );

        let key = hosted_browser_key();
        let mut input = crate::access::hosted_control::HostedLeaseRequestInput {
            browser_public_key: key.public_key.clone(),
            requested_preset: crate::access::hosted_control::HostedPreset::Tasks,
            requested_ttl_secs: 3600,
            requester_label: "Relay browser".to_string(),
            nonce: format!("nonce-{}", uuid::Uuid::new_v4().simple()),
            timestamp_unix_ms: crate::access::client_key::now_unix_ms(),
            signature: String::new(),
        };
        input.signature = hosted_sign(
            &key,
            &input.proof_payload("daemon-test", "https://localhost"),
        );
        let create_body = serde_json::to_string(&input).unwrap();
        let create_response = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &hosted_http_request("POST", "/api/hosted-control/requests", Some(&create_body)),
        )
        .await;
        assert!(
            create_response.starts_with("HTTP/1.1 200"),
            "signed doorbell creation failed: {create_response}"
        );
        let request: crate::access::hosted_control::HostedLeaseRequest =
            serde_json::from_value(http_json(&create_response)).unwrap();
        let pending_state = crate::access::iam::load_state(gateway.access_dir.path()).unwrap();
        assert!(
            pending_state
                .principals
                .iter()
                .all(|principal| principal.source != crate::access::hosted_control::HOSTED_SOURCE),
            "a pending doorbell must not create authority"
        );

        let decision_body = serde_json::json!({
            "request_id": request.request_id,
            "approve": true
        })
        .to_string();
        let decision_response = tls_request(
            gateway.direct_addr,
            gateway.server_cert.clone(),
            &hosted_http_request(
                "POST",
                "/api/access/hosted-control/requests/decide",
                Some(&decision_body),
            ),
        )
        .await;
        assert!(
            decision_response.starts_with("HTTP/1.1 200"),
            "trusted-local approval failed: {decision_response}"
        );
        let lease: crate::access::hosted_control::HostedLeaseDocument =
            serde_json::from_value(http_json(&decision_response)["lease"].clone()).unwrap();

        let poll_nonce = format!("poll-{}", uuid::Uuid::new_v4().simple());
        let poll_timestamp = crate::access::client_key::now_unix_ms();
        let poll_payload = format!(
            "{}\n{}\n{}\n{}\n{}",
            crate::access::hosted_control::POLL_PROOF_PROTOCOL,
            request.request_id,
            request.document_sha256(),
            poll_nonce,
            poll_timestamp,
        );
        let poll_body = serde_json::json!({
            "request_id": request.request_id,
            "nonce": poll_nonce,
            "timestamp_unix_ms": poll_timestamp,
            "signature": hosted_sign(&key, &poll_payload),
        })
        .to_string();
        let poll_response = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &hosted_http_request(
                "POST",
                "/api/hosted-control/requests/poll",
                Some(&poll_body),
            ),
        )
        .await;
        assert!(poll_response.starts_with("HTTP/1.1 200"));
        let polled: crate::access::hosted_control::HostedLeasePollResult =
            serde_json::from_value(http_json(&poll_response)).unwrap();
        assert_eq!(polled.lease.as_ref(), Some(&lease));

        let config_target = "/config?hosted_probe=1";
        let config_headers =
            hosted_proof_headers(&key, &lease, "GET", config_target, "config-proof");
        let config_request = format!(
            "GET {config_target} HTTP/1.1\r\nHost: localhost\r\n{config_headers}Connection: close\r\n\r\n"
        );
        let config_response = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &config_request,
        )
        .await;
        assert!(
            config_response.starts_with("HTTP/1.1 200"),
            "proved allowed route failed: {config_response}"
        );
        let projected_config = http_json(&config_response);
        assert!(projected_config.get("provider").is_some());
        assert!(projected_config.get("presence_enabled").is_none());
        assert!(projected_config.get("connect").is_none());

        let replay_response = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &config_request,
        )
        .await;
        assert!(
            replay_response.starts_with("HTTP/1.1 401") && replay_response.contains("already used"),
            "HTTP proof replay must fail: {replay_response}"
        );

        let unproved = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &hosted_http_request("GET", "/config", None),
        )
        .await;
        assert!(
            unproved.starts_with("HTTP/1.1 403") && unproved.contains("discovery-only"),
            "unproved relay control must retain the discovery-only refusal: {unproved}"
        );
        let mcp_headers = hosted_proof_headers(&key, &lease, "POST", "/mcp", "mcp-proof");
        let proved_mcp = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\n{mcp_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            proved_mcp.starts_with("HTTP/1.1 403") && proved_mcp.contains("discovery-only"),
            "a hosted proof must never open MCP: {proved_mcp}"
        );

        let ticket_target = "/api/hosted-control/ws-ticket";
        let ticket_headers =
            hosted_proof_headers(&key, &lease, "POST", ticket_target, "ticket-proof");
        let ticket_response = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &format!(
                "POST {ticket_target} HTTP/1.1\r\nHost: localhost\r\n{ticket_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            ticket_response.starts_with("HTTP/1.1 200"),
            "ticket mint failed: {ticket_response}"
        );
        let ticket = http_json(&ticket_response)["ticket"]
            .as_str()
            .unwrap()
            .to_string();

        let tls = relay_tls_test_stream(gateway.relay_addr, gateway.server_cert.clone()).await;
        let (mut ws, upgrade) = tokio_tungstenite::client_async(
            format!("wss://localhost/?hosted_ticket={ticket}"),
            tls,
        )
        .await
        .expect("ticketed hosted WSS upgrade");
        assert_eq!(
            upgrade.status(),
            tokio_tungstenite::tungstenite::http::StatusCode::SWITCHING_PROTOCOLS
        );

        let mut bus_rx = gateway.bus.subscribe();
        ws.send(Message::Text(r#"{"action":"status"}"#.into()))
            .await
            .unwrap();
        let allowed = tokio::time::timeout(tokio::time::Duration::from_secs(2), async {
            loop {
                if matches!(
                    bus_rx.recv().await.unwrap(),
                    AppEvent::ControlCommand(ControlMsg::Status { .. })
                ) {
                    break;
                }
            }
        })
        .await;
        assert!(
            allowed.is_ok(),
            "Tasks lease did not dispatch an allowed status"
        );

        ws.send(Message::Text(r#"{"action":"approve","id":7}"#.into()))
            .await
            .unwrap();
        let denied = next_ws_json_type(&mut ws, "ws_denied").await;
        assert_eq!(denied["frame"], "untyped");
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        while let Ok(event) = bus_rx.try_recv() {
            assert!(
                !matches!(event, AppEvent::ControlCommand(ControlMsg::Approve { .. })),
                "immutable approval floor reached the control bus"
            );
        }

        let reused_ticket = relay_tls_request(
            gateway.relay_addr,
            gateway.server_cert.clone(),
            &format!(
                "GET /?hosted_ticket={ticket} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            ),
        )
        .await;
        assert!(
            reused_ticket.starts_with("HTTP/1.1 401") && reused_ticket.contains("already used"),
            "a consumed WSS ticket must not upgrade again: {reused_ticket}"
        );

        let runtime = crate::access::hosted_control::HostedControlRuntime::new(
            true,
            gateway.access_dir.path().to_path_buf(),
            Some(&gateway.hosted_identity_path),
            Some("daemon-test"),
            "Test daemon".to_string(),
            false,
        );
        runtime
            .revoke_lease(
                &lease.lease_id,
                &crate::access::iam::AccessPrincipal::root_dashboard_session(
                    "test",
                    "trusted-local",
                ),
            )
            .unwrap();
        let closed = tokio::time::timeout(tokio::time::Duration::from_secs(2), async {
            loop {
                match ws.next().await {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "live hosted socket did not close after lease revocation"
        );
    }

    /// With `[connect] relay_peer_admission` at its default (off), an
    /// ACTIVE peer identity presented through the relay changes nothing:
    /// both lanes' refusals stay byte-identical to the anonymous ones the
    /// discovery-only pin already freezes.
    #[tokio::test]
    async fn relay_peer_admission_default_off_keeps_refusals_byte_identical() {
        let gw = spawn_relay_ingress_test_gateway_with_peer_auth(WebGatewayConfig::default()).await;
        let identity =
            crate::access::certs::issue_client_identity(gw.access_dir(), "peer-daemon").unwrap();
        let fingerprint = crate::peer::access_policy::fingerprint_pem(&identity.cert_pem).unwrap();
        crate::peer::access_policy::write_approved_identity(
            gw.access_dir(),
            &fingerprint,
            "peer-daemon",
            "admin-peer",
            None,
            None,
        )
        .unwrap();

        let with_identity = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &identity,
            true,
            CONFIG_REQUEST,
        )
        .await;
        let anonymous = relay_tls_request(
            gw.gateway.relay_addr,
            gw.gateway.server_cert.clone(),
            CONFIG_REQUEST,
        )
        .await;
        assert!(
            with_identity.starts_with("HTTP/1.1 403")
                && with_identity.contains(DISCOVERY_ONLY_REFUSAL),
            "key off: an active peer identity must not move the relay refusal: {with_identity}"
        );
        assert_eq!(
            with_identity, anonymous,
            "key off: the peer-identity refusal must be byte-identical to the anonymous one"
        );

        let ws_with_identity = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &identity,
            true,
            WS_UPGRADE_REQUEST,
        )
        .await;
        let ws_anonymous = relay_tls_request(
            gw.gateway.relay_addr,
            gw.gateway.server_cert.clone(),
            WS_UPGRADE_REQUEST,
        )
        .await;
        assert!(
            ws_with_identity.starts_with("HTTP/1.1 403")
                && ws_with_identity.contains(DISCOVERY_ONLY_REFUSAL),
            "key off: the WS upgrade refusal must hold against a peer identity: {ws_with_identity}"
        );
        assert_eq!(
            ws_with_identity, ws_anonymous,
            "key off: the WS refusal must be byte-identical to the anonymous one"
        );
    }

    /// Agent-class identities under the same admission key are scoped
    /// to `/mcp` on the relay (the amendment that created the class):
    /// the sidecar's endpoint is admitted, every other path keeps the
    /// discovery-only refusal, the `/ws` upgrade is refused outright —
    /// agents have no relay socket at all — and the direct mTLS lane
    /// stays ordinarily profile-gated, not path-scoped.
    #[tokio::test]
    async fn relay_agent_admission_is_scoped_to_mcp() {
        let mut config = WebGatewayConfig::default();
        config.connect.relay_peer_admission = true;
        let gw = spawn_relay_ingress_test_gateway_with_peer_auth(config).await;

        let agent =
            crate::access::certs::issue_client_identity(gw.access_dir(), "sidecar").unwrap();
        let agent_fp = crate::peer::access_policy::fingerprint_pem(&agent.cert_pem).unwrap();
        crate::peer::access_policy::write_approved_agent_identity(
            gw.access_dir(),
            &agent_fp,
            "sidecar",
            "agent-operator",
            None,
            None,
        )
        .unwrap();

        const MCP_POST: &str = "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        let via_relay_mcp = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &agent,
            false,
            MCP_POST,
        )
        .await;
        assert!(
            !via_relay_mcp.contains(DISCOVERY_ONLY_REFUSAL),
            "the agent lane must be admitted to /mcp through the relay: {via_relay_mcp}"
        );
        // This rig attaches no MCP server, so the gate's own ladder
        // answers with ITS unavailability shape — proof the request
        // cleared transport admission and reached the endpoint.
        assert!(
            via_relay_mcp.contains("MCP server not available"),
            "the admitted call lands in the MCP gate's own ladder: {via_relay_mcp}"
        );
        let via_relay_config = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &agent,
            false,
            CONFIG_REQUEST,
        )
        .await;
        assert!(
            via_relay_config.contains(DISCOVERY_ONLY_REFUSAL),
            "everything but /mcp keeps the discovery-only refusal for agents: {via_relay_config}"
        );
        let via_relay_ws = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &agent,
            false,
            WS_UPGRADE_REQUEST,
        )
        .await;
        assert!(
            via_relay_ws.contains(DISCOVERY_ONLY_REFUSAL),
            "agents have no relay WS admission: {via_relay_ws}"
        );
        let via_direct_config = identity_request(
            gw.gateway.direct_addr,
            false,
            gw.ca_der.clone(),
            &agent,
            false,
            CONFIG_REQUEST,
        )
        .await;
        assert!(
            via_direct_config.starts_with("HTTP/1.1 200"),
            "direct mTLS stays profile-gated, not path-scoped: {via_direct_config}"
        );
    }

    /// The `hosted_lease_is_the_only_relay_control_authority` sibling:
    /// with the admission key ON, an ACTIVE peer identity record is the
    /// only OTHER relay authority, and it lands in the EXISTING ladder —
    /// per-operation profile depth answers exactly as on the direct lane
    /// (org-materialized records admit like pairing-lane ones; every
    /// mint lane is owner-consented authority), while anonymous callers
    /// keep the discovery-only refusal.
    #[tokio::test]
    async fn relay_peer_admission_admits_active_records_into_the_existing_ladder() {
        let mut config = WebGatewayConfig::default();
        config.connect.relay_peer_admission = true;
        let gw = spawn_relay_ingress_test_gateway_with_peer_auth(config).await;

        // Pairing-lane record at the profile the federation control link
        // uses (admin-peer passes the legacy /ws observer-set gate).
        let control_peer =
            crate::access::certs::issue_client_identity(gw.access_dir(), "control-peer").unwrap();
        let control_fp =
            crate::peer::access_policy::fingerprint_pem(&control_peer.cert_pem).unwrap();
        crate::peer::access_policy::write_approved_identity(
            gw.access_dir(),
            &control_fp,
            "control-peer",
            "admin-peer",
            None,
            None,
        )
        .unwrap();
        // Org-materialized ACTIVE record (P1 admitted-set honesty): same
        // admission, narrower operator depth.
        let org_peer =
            crate::access::certs::issue_client_identity(gw.access_dir(), "org-peer").unwrap();
        let org_fp = crate::peer::access_policy::fingerprint_pem(&org_peer.cert_pem).unwrap();
        let mut org_record = crate::peer::access_policy::write_approved_identity_expiring(
            gw.access_dir(),
            &org_fp,
            "org-peer",
            "operator",
            None,
            None,
            Some(crate::access::client_key::now_unix_ms() / 1000 + 3600),
        )
        .unwrap();
        org_record.source = Some("org:acme".to_string());
        org_record.org_grant_id = Some("grant-1".to_string());
        crate::peer::access_policy::write_identity_record(gw.access_dir(), &org_record).unwrap();

        // HTTP through the relay = HTTP on the direct lane, same record.
        let via_relay = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &org_peer,
            true,
            CONFIG_REQUEST,
        )
        .await;
        let via_direct = identity_request(
            gw.gateway.direct_addr,
            false,
            gw.ca_der.clone(),
            &org_peer,
            true,
            CONFIG_REQUEST,
        )
        .await;
        assert!(
            via_relay.starts_with("HTTP/1.1 200"),
            "an active org-materialized peer identity must be admitted through the relay: {via_relay}"
        );
        assert_eq!(
            via_relay.lines().next(),
            via_direct.lines().next(),
            "relay admission must land in the direct lane's ladder, not a new one"
        );

        // The federation control link attaches through the relay.
        let ws_control = identity_request_head(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &control_peer,
            true,
            WS_UPGRADE_REQUEST,
        )
        .await;
        assert!(
            ws_control.starts_with("HTTP/1.1 101"),
            "an admin-peer identity must complete the /ws upgrade through the relay: {ws_control}"
        );

        // Profile depth still answers: an operator-profile record gets the
        // LADDER's own observer-set refusal — not the transport refusal —
        // and identically on both lanes.
        let ws_relay = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &org_peer,
            true,
            WS_UPGRADE_REQUEST,
        )
        .await;
        let ws_direct = identity_request(
            gw.gateway.direct_addr,
            false,
            gw.ca_der.clone(),
            &org_peer,
            true,
            WS_UPGRADE_REQUEST,
        )
        .await;
        assert!(
            ws_relay.starts_with("HTTP/1.1 403")
                && ws_relay.contains("observer read set")
                && !ws_relay.contains(DISCOVERY_ONLY_REFUSAL),
            "an admitted narrow profile must hit the ladder's own refusal: {ws_relay}"
        );
        assert_eq!(
            ws_relay, ws_direct,
            "profile-depth refusals must be identical on both lanes"
        );

        // Nothing else got opened: anonymous relay callers keep the
        // discovery-only refusal even with the key on.
        let anonymous = relay_tls_request(
            gw.gateway.relay_addr,
            gw.gateway.server_cert.clone(),
            CONFIG_REQUEST,
        )
        .await;
        assert!(
            anonymous.starts_with("HTTP/1.1 403") && anonymous.contains(DISCOVERY_ONLY_REFUSAL),
            "key on: anonymous relay callers must keep the discovery-only refusal: {anonymous}"
        );
    }

    /// Even with the admission key ON, the widening admits exactly the
    /// active-peer-record class: a browser-enrolled certificate (chain
    /// valid, no record) keeps the discovery-only refusal byte-identical,
    /// and revoked/expired records die at identity resolution.
    #[tokio::test]
    async fn relay_peer_admission_refuses_browser_certs_and_inactive_records() {
        let mut config = WebGatewayConfig::default();
        config.connect.relay_peer_admission = true;
        let gw = spawn_relay_ingress_test_gateway_with_peer_auth(config).await;

        // Browser-enrolled class: CA-minted certificate, NO peer identity
        // record (`resolve…` returns `Ok(None)`), no peer routing header.
        let browser =
            crate::access::certs::issue_client_identity(gw.access_dir(), "browser").unwrap();
        for request in [CONFIG_REQUEST, WS_UPGRADE_REQUEST] {
            let response = identity_request(
                gw.gateway.relay_addr,
                true,
                gw.ca_der.clone(),
                &browser,
                false,
                request,
            )
            .await;
            assert!(
                response.starts_with("HTTP/1.1 403")
                    && response.contains(DISCOVERY_ONLY_REFUSAL),
                "a browser-enrolled certificate must keep the discovery-only refusal with the key ON: {response}"
            );
        }

        // Revoked record: refused at resolution, on both lanes.
        let revoked =
            crate::access::certs::issue_client_identity(gw.access_dir(), "revoked-peer").unwrap();
        let revoked_fp = crate::peer::access_policy::fingerprint_pem(&revoked.cert_pem).unwrap();
        crate::peer::access_policy::write_approved_identity(
            gw.access_dir(),
            &revoked_fp,
            "revoked-peer",
            "admin-peer",
            None,
            None,
        )
        .unwrap();
        crate::peer::access_policy::revoke_identity(gw.access_dir(), &revoked_fp).unwrap();
        let response = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &revoked,
            true,
            CONFIG_REQUEST,
        )
        .await;
        assert!(
            response.starts_with("HTTP/1.1 403") && response.contains("peer identity revoked"),
            "a revoked record must be refused at resolution: {response}"
        );

        // Expired record: same fate.
        let expired =
            crate::access::certs::issue_client_identity(gw.access_dir(), "expired-peer").unwrap();
        let expired_fp = crate::peer::access_policy::fingerprint_pem(&expired.cert_pem).unwrap();
        crate::peer::access_policy::write_approved_identity_expiring(
            gw.access_dir(),
            &expired_fp,
            "expired-peer",
            "admin-peer",
            None,
            None,
            Some(crate::access::client_key::now_unix_ms() / 1000 - 60),
        )
        .unwrap();
        let response = identity_request(
            gw.gateway.relay_addr,
            true,
            gw.ca_der.clone(),
            &expired,
            true,
            WS_UPGRADE_REQUEST,
        )
        .await;
        assert!(
            response.starts_with("HTTP/1.1 403") && response.contains("peer identity expired"),
            "an expired record must be refused at resolution: {response}"
        );
    }

    #[tokio::test]
    async fn test_websocket_echo() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        // Bind to port 0 for a random free port
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Connect as WebSocket client
        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // Send a Status control message
        ws.send(Message::Text(r#"{"action":"status"}"#.into()))
            .await
            .unwrap();

        // Verify the EventBus receives the ControlCommand
        // (may be preceded by a PresenceLog debug event from the diagnostic logging)
        let mut found = false;
        for _ in 0..5 {
            let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("timeout")
                .expect("channel closed");

            if matches!(event, AppEvent::ControlCommand(ControlMsg::Status { .. })) {
                found = true;
                break;
            }
        }
        assert!(found, "expected ControlCommand(Status)");

        handle.abort();
    }

    #[tokio::test]
    async fn test_broadcast_to_websocket() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx.clone(),
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Connect as WebSocket client
        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let (_ws_tx, mut ws_rx) = ws.split();

        // Give the subscription a moment to register
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Broadcast an event
        let event = OutboundEvent::Status {
            turn: 1,
            phase: "thinking".to_string(),
            autonomy: "medium".to_string(),
            session_id: "test-session".to_string(),
            task: "test task".to_string(),
            external_agent: None,
        };
        crate::control::broadcast_event(&broadcast_tx, &event);

        // Verify the WebSocket client receives it. Other bootstrap snapshots may
        // be sent first.
        let json = next_ws_json_matching(&mut ws_rx, |json| json["event"] == "status").await;
        assert_eq!(json["turn"], 1);

        handle.abort();
    }

    #[tokio::test]
    async fn test_http_serves_html() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Plain HTTP GET
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port))
            .await
            .unwrap();
        stream
            .write_all(
                with_test_loopback_token(
                    "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        let mut response = Vec::new();
        // Read with timeout
        let _ = tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response),
        )
        .await;

        let response_str = String::from_utf8_lossy(&response);
        assert!(response_str.contains("200 OK"));
        assert!(response_str.contains("<!DOCTYPE html>"));

        handle.abort();
    }

    #[tokio::test]
    async fn test_http_serves_config() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig {
            provider: "openai".to_string(),
            model: "gpt-4o-realtime-preview".to_string(),
            input_sample_rate: 24000,
            output_sample_rate: 24000,
            transcription_enabled: false,
            ice_servers: Vec::new(),
            ..Default::default()
        };
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // GET /config
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port))
            .await
            .unwrap();
        stream
            .write_all(
                with_test_loopback_token(
                    "GET /config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        let mut response = Vec::new();
        let _ = tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response),
        )
        .await;

        let response_str = String::from_utf8_lossy(&response);
        assert!(response_str.contains("200 OK"));
        assert!(response_str.contains("application/json"));
        assert!(response_str.contains("\"provider\":\"openai\""));

        handle.abort();
    }

    /// `/config` is scoped to voice/runtime config only after the
    /// AgentCard split. Identity fields (host_label, version, git_sha)
    /// moved to /.well-known/agent-card.json. This test enforces the
    /// boundary so a future code change can't reintroduce drift
    /// between the two by sneaking identity fields back into
    /// WebGatewayConfig.
    #[tokio::test]
    async fn test_config_endpoint_has_no_identity_fields() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            WebGatewayConfig::default(),
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port))
            .await
            .unwrap();
        stream
            .write_all(
                with_test_loopback_token(
                    "GET /config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        let _ = tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response),
        )
        .await;

        let response_str = String::from_utf8_lossy(&response);
        assert!(response_str.contains("200 OK"));

        // Extract the JSON body (after the header terminator).
        let body = response_str
            .split("\r\n\r\n")
            .nth(1)
            .expect("body after headers");
        let parsed: serde_json::Value = serde_json::from_str(body).expect("body is JSON");
        let obj = parsed.as_object().expect("body is an object");

        assert!(
            obj.contains_key("provider"),
            "should still have runtime fields"
        );
        assert!(obj.contains_key("model"));
        assert!(
            !obj.contains_key("host_label"),
            "host_label must live on the agent card, not /config: {obj:?}"
        );
        assert!(
            !obj.contains_key("version"),
            "version must live on the agent card, not /config: {obj:?}"
        );
        assert!(
            !obj.contains_key("git_sha"),
            "git_sha must live on the agent card, not /config: {obj:?}"
        );

        handle.abort();
    }

    /// `/.well-known/agent-card.json` reflects live daemon state and
    /// deserializes into an [`crate::peer::AgentCard`] with the
    /// expected shape. This is the server-side guardrail the user
    /// asked for — if someone breaks the assembly in
    /// `build_local_agent_card`, the endpoint round-trip fails here
    /// before anyone hits it in the browser.
    #[tokio::test]
    async fn test_agent_card_endpoint_reflects_live_state() {
        use crate::peer::{AgentCard, Capability, TransportAuth, TransportSpec};

        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            WebGatewayConfig::default(),
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port))
            .await
            .unwrap();
        stream
            .write_all(with_test_loopback_token("GET /.well-known/agent-card.json HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = Vec::new();
        let _ = tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response),
        )
        .await;

        let response_str = String::from_utf8_lossy(&response);
        assert!(
            response_str.contains("200 OK"),
            "agent card endpoint should return 200: {response_str}"
        );
        assert!(response_str.contains("application/json"));

        let body = response_str
            .split("\r\n\r\n")
            .nth(1)
            .expect("body after headers");
        let card: AgentCard = serde_json::from_str(body).expect("body deserializes as AgentCard");

        // Identity fields must be populated from live state.
        assert_eq!(
            card.id.kind(),
            Some(crate::peer::id::PeerKind::Intendant),
            "local daemon must identify as Intendant kind: id = {:?}",
            card.id
        );
        assert!(
            card.id.as_str().starts_with("intendant:"),
            "PeerId must have intendant prefix: {}",
            card.id.as_str()
        );
        assert!(
            !card.label.is_empty(),
            "label must be resolved from access::resolve_host_label"
        );
        assert_eq!(
            card.version,
            env!("CARGO_PKG_VERSION"),
            "version must come from CARGO_PKG_VERSION"
        );
        assert_eq!(
            card.git_sha.as_deref(),
            Some(env!("INTENDANT_GIT_SHA")),
            "git_sha must come from INTENDANT_GIT_SHA"
        );

        // Transports must advertise at least the native Intendant WS
        // transport, with a URL that points back at this listener.
        assert_eq!(card.transports.len(), 1, "expected one transport");
        let expected_url_prefix = format!("ws://127.0.0.1:{port}");
        match &card.transports[0] {
            TransportSpec::IntendantWs { url, .. } => {
                assert!(
                    url.starts_with(&expected_url_prefix) && url.ends_with("/ws"),
                    "transport URL {url} should start with {expected_url_prefix} and end with /ws"
                );
            }
            other => panic!("expected IntendantWs transport, got {other:?}"),
        }

        // Phase 1 conservative capability set.
        assert!(
            card.capabilities.contains(&Capability::ComputerUse),
            "card should advertise ComputerUse capability: {:?}",
            card.capabilities
        );

        // Auth defaults to None in phase 1 (trust the network layer).
        assert!(
            matches!(card.auth.transport, TransportAuth::None) && card.auth.application.is_none(),
            "expected AuthRequirements::none() in phase 1, got {:?}",
            card.auth
        );

        handle.abort();
    }

    #[tokio::test]
    async fn test_presence_connect_disconnect() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // Send presence_connect (new protocol)
        ws.send(Message::Text(
            r#"{"t":"presence_connect","server_session_id":"sess-1","last_event_seq":5}"#.into(),
        ))
        .await
        .unwrap();

        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");

        match event {
            AppEvent::PresenceConnected {
                server_session_id,
                last_event_seq,
                ..
            } => {
                assert_eq!(server_session_id.as_deref(), Some("sess-1"));
                assert_eq!(last_event_seq, 5);
            }
            _ => panic!("expected PresenceConnected, got {:?}", event),
        }

        // Send presence_disconnect
        ws.send(Message::Text(r#"{"t":"presence_disconnect"}"#.into()))
            .await
            .unwrap();

        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");

        assert!(matches!(event, AppEvent::PresenceDisconnected));

        handle.abort();
    }

    #[tokio::test]
    async fn test_voice_log_forwarding() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        ws.send(Message::Text(
            r#"{"t":"voice_log","text":"hello","seq":3,"tool_context":"check_status"}"#.into(),
        ))
        .await
        .unwrap();

        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");

        match event {
            AppEvent::VoiceLog {
                text,
                seq,
                tool_context,
            } => {
                assert_eq!(text, "hello");
                assert_eq!(seq, 3);
                assert_eq!(tool_context.as_deref(), Some("check_status"));
            }
            _ => panic!("expected VoiceLog"),
        }

        handle.abort();
    }

    #[tokio::test]
    async fn test_tool_request_check_status() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Create a query context with a known agent state
        let agent_state = Arc::new(Mutex::new(AgentStateSnapshot {
            phase: "thinking".to_string(),
            turn: 3,
            budget_pct: 0.15,
            ..Default::default()
        }));
        let query_ctx = Some(WebQueryCtx {
            agent_state,
            project_root: PathBuf::from("/tmp"),
            log_dir: PathBuf::from("/tmp"),
            presence_session: None,
            context_injection: None,
        });

        let config = WebGatewayConfig::default();
        let handle = {
            let ss = ActiveSessionState::empty();
            ss.write().await.query_ctx = query_ctx;
            spawn_web_gateway(
                listener,
                bus,
                broadcast_tx,
                config,
                ss,
                None,
                None,
                None,
                None,
                None,
                Vec::new(),
                None,
                crate::peer::AuthRequirements::none(),
                false,
                None,
                None,
            )
        };
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let (_ws_tx_split, mut ws_rx) = ws.split();

        // First message should be the bootstrap state_snapshot
        let msg = tokio::time::timeout(tokio::time::Duration::from_secs(2), ws_rx.next())
            .await
            .expect("timeout")
            .unwrap()
            .unwrap();

        if let Message::Text(text) = msg {
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(json["t"], "state_snapshot");
            assert_eq!(json["state"]["phase"], "thinking");
            assert_eq!(json["state"]["turn"], 3);
        } else {
            panic!("expected text message for state_snapshot");
        }

        handle.abort();
    }

    #[tokio::test]
    async fn test_bootstrap_state_snapshot_uses_daemon_session_without_active_session() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = {
            let ss = ActiveSessionState::empty();
            ss.write().await.daemon_session_id = Some("daemon-session".to_string());
            spawn_web_gateway(
                listener,
                bus,
                broadcast_tx,
                config,
                ss,
                None,
                None,
                None,
                None,
                None,
                Vec::new(),
                None,
                crate::peer::AuthRequirements::none(),
                false,
                None,
                None,
            )
        };
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (_ws, mut ws_rx) = tokio_tungstenite::connect_async(&url)
            .await
            .unwrap()
            .0
            .split();

        let msg = tokio::time::timeout(tokio::time::Duration::from_secs(2), ws_rx.next())
            .await
            .expect("timeout")
            .unwrap()
            .unwrap();

        if let Message::Text(text) = msg {
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(json["t"], "state_snapshot");
            assert_eq!(json["session_id"], "daemon-session");
        } else {
            panic!("expected text message for state_snapshot");
        }

        handle.abort();
    }

    #[tokio::test]
    async fn test_bootstrap_state_snapshot_prefers_daemon_over_active_session_log() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let active_log = Arc::new(Mutex::new(
            crate::session_log::SessionLog::open(dir.path().join("active-worker")).unwrap(),
        ));

        let config = WebGatewayConfig::default();
        let handle = {
            let ss = ActiveSessionState::empty();
            {
                let mut state = ss.write().await;
                state.daemon_session_id = Some("daemon-session".to_string());
                state.session_log = Some(active_log);
            }
            spawn_web_gateway(
                listener,
                bus,
                broadcast_tx,
                config,
                ss,
                None,
                None,
                None,
                None,
                None,
                Vec::new(),
                None,
                crate::peer::AuthRequirements::none(),
                false,
                None,
                None,
            )
        };
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (_ws, mut ws_rx) = tokio_tungstenite::connect_async(&url)
            .await
            .unwrap()
            .0
            .split();

        let msg = tokio::time::timeout(tokio::time::Duration::from_secs(2), ws_rx.next())
            .await
            .expect("timeout")
            .unwrap()
            .unwrap();

        if let Message::Text(text) = msg {
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(json["t"], "state_snapshot");
            assert_eq!(json["session_id"], "daemon-session");
        } else {
            panic!("expected text message for state_snapshot");
        }

        handle.abort();
    }

    #[tokio::test]
    async fn test_tool_request_response_roundtrip() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // listener passed directly to spawn_web_gateway (no TOCTOU)

        let agent_state = Arc::new(Mutex::new(AgentStateSnapshot {
            phase: "running_agent".to_string(),
            turn: 5,
            budget_pct: 0.42,
            last_command_preview: "cargo test".to_string(),
            ..Default::default()
        }));
        let query_ctx = Some(WebQueryCtx {
            agent_state,
            project_root: PathBuf::from("/tmp"),
            log_dir: PathBuf::from("/tmp"),
            presence_session: None,
            context_injection: None,
        });

        let config = WebGatewayConfig::default();
        let handle = {
            let ss = ActiveSessionState::empty();
            ss.write().await.query_ctx = query_ctx;
            spawn_web_gateway(
                listener,
                bus,
                broadcast_tx,
                config,
                ss,
                None,
                None,
                None,
                None,
                None,
                Vec::new(),
                None,
                crate::peer::AuthRequirements::none(),
                false,
                None,
                None,
            )
        };
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // Send a check_status tool request
        ws.send(Message::Text(
            r#"{"t":"tool_request","id":"req_1","tool":"check_status","args":{}}"#.into(),
        ))
        .await
        .unwrap();

        let json = next_ws_json_type(&mut ws, "tool_response").await;
        assert_eq!(json["id"], "req_1");
        let result = json["result"].as_str().unwrap();
        assert!(result.contains("running_agent"), "result: {}", result);
        assert!(result.contains("Turn: 5"), "result: {}", result);

        handle.abort();
    }

    #[tokio::test]
    async fn test_tool_request_action_dispatches_control() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // listener passed directly to spawn_web_gateway (no TOCTOU)

        let agent_state = Arc::new(Mutex::new(AgentStateSnapshot::default()));
        let query_ctx = Some(WebQueryCtx {
            agent_state,
            project_root: PathBuf::from("/tmp"),
            log_dir: PathBuf::from("/tmp"),
            presence_session: None,
            context_injection: None,
        });

        let config = WebGatewayConfig::default();
        let handle = {
            let ss = ActiveSessionState::empty();
            ss.write().await.query_ctx = query_ctx;
            spawn_web_gateway(
                listener,
                bus,
                broadcast_tx,
                config,
                ss,
                None,
                None,
                None,
                None,
                None,
                Vec::new(),
                None,
                crate::peer::AuthRequirements::none(),
                false,
                None,
                None,
            )
        };
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // Send an approve_action tool request
        ws.send(Message::Text(
            r#"{"t":"tool_request","id":"req_2","tool":"approve_action","args":{"id":42}}"#.into(),
        ))
        .await
        .unwrap();

        // Should emit a ControlCommand(Approve) on the EventBus
        // (may be preceded by PresenceLog debug events)
        let mut found = false;
        for _ in 0..10 {
            let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("timeout")
                .expect("channel closed");
            if let AppEvent::ControlCommand(ControlMsg::Approve { id, .. }) = event {
                assert_eq!(id, 42);
                found = true;
                break;
            }
        }
        assert!(found, "expected ControlCommand(Approve)");

        // Should also get a tool_response back. Other bootstrap snapshots may
        // be sent first.
        let json = next_ws_json_type(&mut ws, "tool_response").await;
        assert_eq!(json["id"], "req_2");
        assert!(json["result"].as_str().unwrap().contains("Approved"));

        handle.abort();
    }

    /// When a WebSocket client that sent `presence_connect` drops without
    /// sending `presence_disconnect`, the server should auto-emit
    /// `PresenceDisconnected` to resume server-side presence.
    #[tokio::test]
    async fn test_ws_drop_auto_sends_presence_disconnected() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // Send presence_connect
        ws.send(Message::Text(
            r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
        ))
        .await
        .unwrap();

        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        assert!(matches!(event, AppEvent::PresenceConnected { .. }));

        // Drop the WebSocket WITHOUT sending presence_disconnect
        ws.close(None).await.unwrap();

        // Server should auto-send PresenceDisconnected
        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout waiting for auto PresenceDisconnected")
            .expect("channel closed");

        assert!(matches!(event, AppEvent::PresenceDisconnected));

        handle.abort();
    }

    /// When a client that never sent `presence_connect` drops, no
    /// `PresenceDisconnected` should be emitted.
    #[tokio::test]
    async fn test_ws_drop_no_auto_disconnect_without_presence() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // Send a control action (routes through EventBus regardless of active state)
        ws.send(Message::Text(r#"{"action":"status"}"#.into()))
            .await
            .unwrap();

        // Drain events until we see the Status control event
        // (may be preceded by PresenceLog debug events)
        let mut found = false;
        for _ in 0..5 {
            let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("timeout")
                .expect("channel closed");
            if matches!(event, AppEvent::ControlCommand(ControlMsg::Status { .. })) {
                found = true;
                break;
            }
        }
        assert!(found, "expected ControlCommand(Status)");

        // Drop the WebSocket
        ws.close(None).await.unwrap();

        // Should NOT receive PresenceDisconnected — only a timeout
        let result = tokio::time::timeout(tokio::time::Duration::from_millis(500), rx.recv()).await;
        assert!(result.is_err(), "expected timeout, got {:?}", result);

        handle.abort();
    }

    /// POST /session returns 502 when no API key is configured.
    #[tokio::test]
    async fn test_post_session_no_api_key() {
        let _env_lock = TEST_ENV_LOCK.lock().await;
        let _gemini_key = EnvVarGuard::unset("GEMINI_API_KEY");
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // POST /session without any API key env var set
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port))
            .await
            .unwrap();
        stream
            .write_all(with_test_loopback_token("POST /session HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .unwrap();

        let mut response = Vec::new();
        let _ = tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response),
        )
        .await;

        let response_str = String::from_utf8_lossy(&response);
        assert!(
            response_str.contains("502 Bad Gateway"),
            "response: {}",
            response_str
        );
        assert!(
            response_str.contains("not set on server"),
            "response: {}",
            response_str
        );

        handle.abort();
    }

    #[tokio::test]
    async fn test_http_serves_audio_processor_js() {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port))
            .await
            .unwrap();
        stream
            .write_all(
                b"GET /audio-processor.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

        let mut response = Vec::new();
        let _ = tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response),
        )
        .await;

        let response_str = String::from_utf8_lossy(&response);
        assert!(
            response_str.contains("200 OK"),
            "response: {}",
            response_str
        );
        assert!(
            response_str.contains("application/javascript"),
            "response: {}",
            response_str
        );
        assert!(
            response_str.contains("AudioCaptureProcessor"),
            "response: {}",
            response_str
        );

        handle.abort();
    }

    /// First browser to send presence_connect should become active.
    #[tokio::test]
    async fn test_first_browser_becomes_active() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // Send presence_connect
        ws.send(Message::Text(
            r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
        ))
        .await
        .unwrap();

        // Should get PresenceConnected on the bus (active browser emits it)
        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        assert!(matches!(event, AppEvent::PresenceConnected { .. }));

        // Should receive a presence_welcome with is_active: true via direct
        // channel. Other bootstrap snapshots may be sent first.
        let (_ws_tx_split, mut ws_rx) = ws.split();
        let json = next_ws_json_type(&mut ws_rx, "presence_welcome").await;
        assert_eq!(json["is_active"], true);

        handle.abort();
    }

    /// Second browser to send presence_connect should be passive (no PresenceConnected emitted).
    #[tokio::test]
    async fn test_second_browser_is_passive() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );

        // First browser connects — becomes active
        let (mut ws1, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws1.send(Message::Text(
            r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
        ))
        .await
        .unwrap();

        // Drain PresenceConnected from first browser
        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        assert!(matches!(event, AppEvent::PresenceConnected { .. }));

        // Second browser connects — should be passive
        let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws2.send(Message::Text(
            r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
        ))
        .await
        .unwrap();

        // Should NOT receive PresenceConnected on bus (passive)
        let result = tokio::time::timeout(tokio::time::Duration::from_millis(500), rx.recv()).await;
        assert!(
            result.is_err(),
            "passive browser should not emit PresenceConnected"
        );

        // Second browser should receive welcome with is_active: false
        // Drain bootstrap state_snapshot first
        let (_ws2_tx, mut ws2_rx) = ws2.split();
        let mut found_welcome = false;
        for _ in 0..5 {
            match tokio::time::timeout(tokio::time::Duration::from_secs(2), ws2_rx.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        if json["t"] == "presence_welcome" {
                            assert_eq!(
                                json["is_active"], false,
                                "second browser should be passive"
                            );
                            found_welcome = true;
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        assert!(
            found_welcome,
            "second browser should receive presence_welcome"
        );

        handle.abort();
    }

    /// When second browser sends make_active, the first should receive force_disconnect_voice.
    #[tokio::test]
    async fn test_make_active_handover() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );

        // Browser 1 connects and becomes active
        let (ws1, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let (mut ws1_tx, mut ws1_rx) = ws1.split();
        ws1_tx
            .send(Message::Text(
                r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
            ))
            .await
            .unwrap();

        // Drain PresenceConnected
        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("closed");
        assert!(matches!(event, AppEvent::PresenceConnected { .. }));

        // Drain ws1's bootstrap + welcome messages
        for _ in 0..3 {
            let _ =
                tokio::time::timeout(tokio::time::Duration::from_millis(300), ws1_rx.next()).await;
        }

        // Browser 2 connects (passive — no presence_connect yet, just make_active)
        let (ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let (mut ws2_tx, mut ws2_rx) = ws2.split();

        // Drain ws2's bootstrap state_snapshot
        let _ = tokio::time::timeout(tokio::time::Duration::from_millis(300), ws2_rx.next()).await;

        // Browser 2 sends make_active
        ws2_tx
            .send(Message::Text(r#"{"t":"make_active"}"#.into()))
            .await
            .unwrap();

        // Browser 1 should receive force_disconnect_voice
        let mut found_force_disconnect = false;
        for _ in 0..5 {
            match tokio::time::timeout(tokio::time::Duration::from_secs(2), ws1_rx.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        if json["t"] == "force_disconnect_voice" {
                            assert_eq!(json["reason"], "handover");
                            found_force_disconnect = true;
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        assert!(
            found_force_disconnect,
            "browser 1 should receive force_disconnect_voice"
        );

        // Browser 2 should receive active_granted
        let mut found_active_granted = false;
        for _ in 0..5 {
            match tokio::time::timeout(tokio::time::Duration::from_secs(2), ws2_rx.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        if json["t"] == "active_granted" {
                            assert_eq!(json["is_active"], true);
                            found_active_granted = true;
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        assert!(
            found_active_granted,
            "browser 2 should receive active_granted"
        );

        // EventBus should have received a new PresenceConnected for browser 2
        let mut found_connected = false;
        for _ in 0..5 {
            match tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv()).await {
                Ok(Ok(AppEvent::PresenceConnected { .. })) => {
                    found_connected = true;
                    break;
                }
                _ => continue,
            }
        }
        assert!(found_connected, "make_active should emit PresenceConnected");

        handle.abort();
    }

    /// When the active browser drops, the next browser to connect should get active.
    #[tokio::test]
    async fn test_active_drop_clears_slot() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );

        // First browser connects and becomes active
        let (mut ws1, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws1.send(Message::Text(
            r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
        ))
        .await
        .unwrap();

        // Drain PresenceConnected
        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("closed");
        assert!(matches!(event, AppEvent::PresenceConnected { .. }));

        // Drop the active browser
        ws1.close(None).await.unwrap();

        // Should get PresenceDisconnected
        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("closed");
        assert!(matches!(event, AppEvent::PresenceDisconnected));

        // Give server a moment to process the drop
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Second browser connects — should now become active
        let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws2.send(Message::Text(
            r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
        ))
        .await
        .unwrap();

        // Should get PresenceConnected (new active)
        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("closed");
        assert!(matches!(event, AppEvent::PresenceConnected { .. }));

        // Should receive welcome with is_active: true
        let (_ws2_tx, mut ws2_rx) = ws2.split();
        let mut found_welcome = false;
        for _ in 0..5 {
            match tokio::time::timeout(tokio::time::Duration::from_secs(2), ws2_rx.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        if json["t"] == "presence_welcome" {
                            assert_eq!(json["is_active"], true);
                            found_welcome = true;
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        assert!(
            found_welcome,
            "new browser should be active after old one dropped"
        );

        handle.abort();
    }

    /// An already-active browser re-sending presence_connect (e.g. after voice reconnect)
    /// should receive is_active: true and NOT emit a duplicate PresenceConnected.
    #[tokio::test]
    async fn test_active_browser_resend_presence_connect() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let config = WebGatewayConfig::default();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            config,
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!(
            "ws://127.0.0.1:{}/?token={}",
            port,
            crate::loopback_token::loopback_admission_token()
        );

        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let (mut ws_tx, mut ws_rx) = ws.split();

        // First presence_connect — becomes active
        ws_tx
            .send(Message::Text(
                r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
            ))
            .await
            .unwrap();

        // Drain PresenceConnected from first connect
        let event = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("closed");
        assert!(matches!(event, AppEvent::PresenceConnected { .. }));

        // Drain welcome + bootstrap messages
        for _ in 0..5 {
            let _ =
                tokio::time::timeout(tokio::time::Duration::from_millis(200), ws_rx.next()).await;
        }

        // Re-send presence_connect (simulates voice reconnect after handover)
        ws_tx
            .send(Message::Text(
                r#"{"t":"presence_connect","last_event_seq":0}"#.into(),
            ))
            .await
            .unwrap();

        // Should receive welcome with is_active: true (still active)
        let mut found_welcome = false;
        for _ in 0..5 {
            match tokio::time::timeout(tokio::time::Duration::from_secs(2), ws_rx.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        if json["t"] == "presence_welcome" {
                            assert_eq!(
                                json["is_active"], true,
                                "already-active browser should still be active on re-connect"
                            );
                            found_welcome = true;
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        assert!(found_welcome, "should receive presence_welcome");

        // Should NOT get a duplicate PresenceConnected on the bus
        let result = tokio::time::timeout(tokio::time::Duration::from_millis(500), rx.recv()).await;
        assert!(
            result.is_err(),
            "should not emit duplicate PresenceConnected for already-active browser"
        );

        handle.abort();
    }

    // ── HTTP/1.1 keep-alive (the per-connection request loop) ──

    /// Spawn a bare test gateway (no session state, no TLS) and return
    /// its port + task handle — the common preamble of the keep-alive
    /// tests below.
    async fn spawn_keep_alive_test_gateway() -> (u16, tokio::task::JoinHandle<()>) {
        let bus = EventBus::new();
        let (broadcast_tx, _) = broadcast::channel::<String>(16);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = spawn_web_gateway(
            listener,
            bus,
            broadcast_tx,
            WebGatewayConfig::default(),
            ActiveSessionState::empty(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::peer::AuthRequirements::none(),
            false,
            None,
            None,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        (port, handle)
    }

    /// Read exactly ONE HTTP response off a kept-alive connection: the
    /// head through `\r\n\r\n`, then exactly `Content-Length` body
    /// bytes. Asserts the server sent nothing beyond the response — on
    /// a parked connection stray bytes would be protocol corruption.
    async fn read_one_http_response(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut bytes: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n =
                tokio::time::timeout(tokio::time::Duration::from_secs(5), stream.read(&mut chunk))
                    .await
                    .expect("response head timed out")
                    .expect("response head read failed");
            assert!(n > 0, "connection closed mid-head");
            bytes.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
        let content_length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .map(|value| value.trim().parse().expect("Content-Length parses"))
            .unwrap_or(0);
        while bytes.len() < head_end + content_length {
            let n =
                tokio::time::timeout(tokio::time::Duration::from_secs(5), stream.read(&mut chunk))
                    .await
                    .expect("response body timed out")
                    .expect("response body read failed");
            assert!(n > 0, "connection closed mid-body");
            bytes.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(
            bytes.len(),
            head_end + content_length,
            "server sent bytes beyond the framed response"
        );
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn test_http_keep_alive_reuses_connection() {
        use tokio::io::AsyncWriteExt;
        let (port, handle) = spawn_keep_alive_test_gateway().await;
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();

        // Request 1: HTTP/1.1 defaults to keep-alive; the framed JSON
        // response advertises it and the connection stays open.
        stream
            .write_all(
                with_test_loopback_token("GET /config HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let resp1 = read_one_http_response(&mut stream).await;
        assert!(resp1.starts_with("HTTP/1.1 200 OK\r\n"), "{resp1}");
        assert!(resp1.contains("Connection: keep-alive\r\n"), "{resp1}");
        assert!(
            resp1.contains(&format!("Keep-Alive: timeout={KEEP_ALIVE_IDLE_SECS}\r\n")),
            "{resp1}"
        );

        // Request 2 rides the SAME connection through the route-table
        // funnel (write_api_response): the rewritten header tail must
        // advertise keep-alive there too.
        stream
            .write_all(
                with_test_loopback_token(
                    "GET /api/project-root HTTP/1.1\r\nHost: localhost\r\n\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let resp2 = read_one_http_response(&mut stream).await;
        assert!(resp2.starts_with("HTTP/1.1 200 OK\r\n"), "{resp2}");
        assert!(resp2.contains("Connection: keep-alive\r\n"), "{resp2}");
        assert!(!resp2.contains("Connection: close"), "{resp2}");

        // Request 3: a static-asset chain arm, same connection still.
        stream
            .write_all(
                with_test_loopback_token(
                    "GET /audio-processor.js HTTP/1.1\r\nHost: localhost\r\n\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let resp3 = read_one_http_response(&mut stream).await;
        assert!(resp3.starts_with("HTTP/1.1 200 OK\r\n"), "{resp3}");
        assert!(resp3.contains("Connection: keep-alive\r\n"), "{resp3}");

        // Request 4 says close: the server honors it and the connection
        // ends cleanly right after the response.
        stream
            .write_all(
                with_test_loopback_token(
                    "GET /config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let resp4 = read_one_http_response(&mut stream).await;
        assert!(resp4.starts_with("HTTP/1.1 200 OK\r\n"), "{resp4}");
        assert!(resp4.contains("Connection: close\r\n"), "{resp4}");
        assert!(!resp4.contains("Connection: keep-alive"), "{resp4}");
        let mut rest = Vec::new();
        let n = tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut rest),
        )
        .await
        .expect("EOF after Connection: close")
        .expect("clean EOF read");
        assert_eq!(n, 0, "no bytes may follow a Connection: close response");

        handle.abort();
    }

    #[tokio::test]
    async fn test_http10_request_closes_by_default() {
        use tokio::io::AsyncWriteExt;
        let (port, handle) = spawn_keep_alive_test_gateway().await;
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        stream
            .write_all(
                with_test_loopback_token("GET /config HTTP/1.0\r\nHost: localhost\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response),
        )
        .await
        .expect("HTTP/1.0 response must end in EOF promptly")
        .unwrap();
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("Connection: close\r\n"), "{response}");
        assert!(!response.contains("Connection: keep-alive"), "{response}");
        handle.abort();
    }

    #[tokio::test]
    async fn test_ws_upgrade_on_kept_alive_connection() {
        use tokio::io::AsyncWriteExt;
        let (port, handle) = spawn_keep_alive_test_gateway().await;
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();

        // Plain request first; the connection parks for reuse.
        stream
            .write_all(
                with_test_loopback_token("GET /config HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let resp = read_one_http_response(&mut stream).await;
        assert!(resp.contains("Connection: keep-alive\r\n"), "{resp}");

        // A WebSocket upgrade arrives as the SECOND request on the same
        // connection: the loop replays the captured head to the upgrade
        // handshake and hands the connection off — it must never keep
        // looping past an upgrade.
        let (ws, upgrade_response) = tokio_tungstenite::client_async(
            format!(
                "ws://127.0.0.1:{port}/ws?token={}",
                crate::loopback_token::loopback_admission_token()
            ),
            stream,
        )
        .await
        .expect("WS upgrade on a kept-alive connection");
        assert_eq!(
            upgrade_response.status(),
            tokio_tungstenite::tungstenite::http::StatusCode::SWITCHING_PROTOCOLS
        );
        drop(ws);
        handle.abort();
    }

    #[tokio::test]
    async fn test_http_keep_alive_request_budget_closes_at_cap() {
        use tokio::io::AsyncWriteExt;
        let (port, handle) = spawn_keep_alive_test_gateway().await;
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        for i in 1..=KEEP_ALIVE_MAX_REQUESTS {
            stream
                .write_all(
                    with_test_loopback_token("GET /config HTTP/1.1\r\nHost: localhost\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            let resp = read_one_http_response(&mut stream).await;
            if i < KEEP_ALIVE_MAX_REQUESTS {
                assert!(
                    resp.contains("Connection: keep-alive\r\n"),
                    "request {i}: {resp}"
                );
            } else {
                // The budget-exhausting request answers close…
                assert!(
                    resp.contains("Connection: close\r\n"),
                    "request {i}: {resp}"
                );
            }
        }
        // …and the connection really ends.
        let mut rest = Vec::new();
        let n = tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut rest),
        )
        .await
        .expect("EOF after the request budget is spent")
        .expect("clean EOF read");
        assert_eq!(n, 0);
        handle.abort();
    }
}
