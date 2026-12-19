//! Server-side peer registry.
//!
//! Owns the `HashMap<PeerId, PeerHandle>` for all federated peers
//! the local daemon knows about, plus the construction path for
//! adding new peers (fetch Agent Card, pick a transport, spawn the
//! actor, store the handle).
//!
//! ## Log sink dependency injection
//!
//! The registry receives a pre-constructed
//! `mpsc::Sender<EnqueuedPeerEvent>` via its constructor and threads
//! it through to every peer actor's `spawn_peer` call. The writer
//! task on the receiver side is the caller's responsibility
//! (typically `main.rs` when it wires up the gateway) — keeping
//! the file I/O out of the registry makes it trivial to unit test
//! with a channel-based sink, and lets the caller choose between
//! JSONL file writer, in-memory buffer for tests, or a no-op
//! drain for throwaway diagnostic modes.
//!
//! ## Transport selection
//!
//! `add_peer` fetches a peer's Agent Card from its
//! `/.well-known/agent-card.json` URL, keeps every supported
//! [`TransportSpec`] in preference order, wraps the concrete
//! transports in `MultiTransport`, and hands that wrapper to
//! `spawn_peer`. `MultiTransport` probes the candidates top-down on
//! every connect until one succeeds. This build supports
//! [`IntendantWsTransport`]; non-Intendant transports in a card
//! are filtered out via `TransportSpec::Unknown` fallback (the
//! forward-compat discipline from the earlier pass) or skipped
//! explicitly for variants we recognize but haven't implemented
//! yet. If no supported transport is advertised, `add_peer` fails
//! cleanly with `PeerError::CardFetch`.

use crate::peer::card::{AgentCard, TransportSpec};
use crate::peer::event::PeerEvent;
use crate::peer::handle::{spawn_peer, PeerHandle, PeerSnapshot};
use crate::peer::id::PeerId;
use crate::peer::log_writer::EnqueuedPeerEvent;
use crate::peer::transport::tls_client::{self, ClientIdentityPaths};
use crate::peer::transport::IntendantWsTransport;
use crate::peer::PeerError;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

const CARD_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Capacity of the registry's broadcast channel for [`RegistryEvent`].
///
/// Lossy by design: slow subscribers fall behind and skip rather than
/// blocking the registry. The HTTP `GET /api/peers` endpoint is the
/// recovery path — a subscriber that lags can re-sync from the full
/// list at any time.
pub const REGISTRY_BROADCAST_CAPACITY: usize = 64;

/// Push-stream event emitted by the registry when peer membership or
/// state changes. Consumed by the gateway translator that broadcasts
/// these to dashboard clients via the primary WebSocket so peer rows
/// update in-place without polling.
///
/// Snapshot-shaped (not delta-shaped): every event carries the full
/// [`PeerSnapshot`] for the affected peer (or just the id for removal),
/// so the browser handler treats each event as "replace the row" or
/// "remove the row" without reasoning about which fields changed.
#[derive(Debug, Clone)]
#[allow(clippy::enum_variant_names)] // the Peer* names deliberately mirror their 1:1 OutboundEvent wire twins
pub enum RegistryEvent {
    /// A peer was just added to the registry. The snapshot captures
    /// the peer's state at registration time (typically `Initializing`
    /// or `Connecting`).
    PeerAdded(PeerSnapshot),
    /// A peer was removed from the registry. Emitted before
    /// `PeerHandle::disconnect` is awaited so the dashboard updates
    /// immediately; any trailing `PeerStateChanged` from the per-peer
    /// observer task as the actor transitions to `Disconnected` will
    /// be ignored by the browser handler if the row is no longer in
    /// its local list.
    PeerRemoved(PeerId),
    /// A peer's connection state, status, or card changed. Carries a
    /// fresh snapshot reflecting the new values.
    PeerStateChanged(PeerSnapshot),
    /// A peer-emitted [`PeerEvent`] forwarded from the per-peer
    /// transport's broadcast. Lets the dashboard subscribe to
    /// per-peer activity (logs, model output, approval requests,
    /// etc.) through the same registry channel as add/remove/state-
    /// change events instead of opening a separate WebSocket per
    /// peer from the browser.
    ///
    /// This is the server-side leg of the per-peer event stream
    /// migration: the local primary daemon already has the peer's
    /// PeerEvent stream via `PeerHandle::subscribe`, so reflecting
    /// those events out to dashboard clients through the existing
    /// push pipe is cheap and removes the browser's per-secondary
    /// WebSocket plumbing once the UI side migrates.
    ///
    /// Boxed: `PeerEvent` carries folded [`crate::peer::SessionInfo`]
    /// snapshots (goal + vitals inline), which would otherwise inflate
    /// every `RegistryEvent` clone on the broadcast fan-out.
    PeerEventForwarded { peer: PeerId, event: Box<PeerEvent> },
}

/// Server-side peer registry.
///
/// Cheap to clone — internally `Arc`-backed so the HTTP gateway,
/// the dashboard fan-out task, and the coordinator can all share
/// a reference without reboxing.
#[derive(Clone)]
pub struct PeerRegistry {
    inner: Arc<PeerRegistryInner>,
}

struct PeerRegistryInner {
    peers: RwLock<HashMap<PeerId, PeerHandle>>,
    log_sink: mpsc::Sender<EnqueuedPeerEvent>,
    events: broadcast::Sender<RegistryEvent>,
    /// Root for the per-paired-identity attestation high-water marks
    /// (RC-B2 anti-rollback). Threaded into every peer's
    /// [`TransportCredentials`]; `None` (tests, ad-hoc registries)
    /// leaves the transport on its temp-dir fallback.
    attestation_state_dir: RwLock<Option<std::path::PathBuf>>,
    /// Durable home for OpenClaw device identities + per-gateway device
    /// tokens, threaded into every peer's [`TransportCredentials`].
    /// `None` (tests, ad-hoc registries): the OpenClaw transport
    /// refuses to connect with a clear error instead of writing key
    /// files to an unowned location.
    openclaw_state_dir: RwLock<Option<std::path::PathBuf>>,
}

impl PeerRegistry {
    pub fn new(log_sink: mpsc::Sender<EnqueuedPeerEvent>) -> Self {
        let (events, _) = broadcast::channel(REGISTRY_BROADCAST_CAPACITY);
        Self {
            inner: Arc::new(PeerRegistryInner {
                peers: RwLock::new(HashMap::new()),
                log_sink,
                events,
                attestation_state_dir: RwLock::new(None),
                openclaw_state_dir: RwLock::new(None),
            }),
        }
    }

    /// Set the durable root for attestation high-water marks (A4).
    /// Called once at boot with the access-store location; peers added
    /// afterwards persist their monotonicity floors there.
    pub fn set_attestation_state_dir(&self, dir: std::path::PathBuf) {
        *self.inner.attestation_state_dir.write().unwrap() = Some(dir);
    }

    /// Set the durable home for OpenClaw device identities and
    /// per-gateway device tokens. Called once at boot with the
    /// access-store location; OpenClaw peers added afterwards persist
    /// their Ed25519 identity and minted device tokens there.
    pub fn set_openclaw_state_dir(&self, dir: std::path::PathBuf) {
        *self.inner.openclaw_state_dir.write().unwrap() = Some(dir);
    }

    /// Subscribe to the registry's push event stream. The receiver
    /// observes peer add / remove / state-change events for the lifetime
    /// of the registry. Lossy: lagging subscribers see
    /// [`broadcast::error::RecvError::Lagged`] and skip ahead. Recovery
    /// path is `GET /api/peers`, which always returns ground truth.
    pub fn subscribe(&self) -> broadcast::Receiver<RegistryEvent> {
        self.inner.events.subscribe()
    }

    /// Number of peers currently registered. Useful for tests and
    /// the aggregate dashboard indicator.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.inner.peers.read().unwrap().len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Return a snapshot of all registered peer handles. Each
    /// handle is cheaply cloneable so the return value can be
    /// iterated and held without the read lock staying acquired.
    pub fn list(&self) -> Vec<PeerHandle> {
        self.inner.peers.read().unwrap().values().cloned().collect()
    }

    /// Look up a single peer by id.
    pub fn get(&self, id: &PeerId) -> Option<PeerHandle> {
        self.inner.peers.read().unwrap().get(id).cloned()
    }

    /// Fetch a peer's Agent Card from its `/.well-known/agent-card.json`
    /// URL, pick a supported transport, spawn the actor, and store
    /// the resulting handle. Returns the peer's id from the fetched
    /// card. If the peer is already registered (same id), returns
    /// [`PeerError::Rejected`] — idempotent re-registration is a
    /// follow-up concern.
    #[allow(dead_code)]
    pub async fn add_peer(&self, card_url: &str) -> Result<PeerId, PeerError> {
        self.add_peer_with_via_and_auth(card_url, Vec::new(), None)
            .await
    }

    /// Variant of [`add_peer`] that lets the connecting operator
    /// override the card's transport URLs at peer-add time. See
    /// [`add_peer_with_via_and_auth`] for the auth-aware variant.
    #[allow(dead_code)]
    pub async fn add_peer_with_via(
        &self,
        card_url: &str,
        via_urls: Vec<String>,
    ) -> Result<PeerId, PeerError> {
        self.add_peer_with_via_and_auth(card_url, via_urls, None)
            .await
    }

    /// Wrapper over [`add_peer_with_credentials`] that doesn't pass
    /// pinned-fingerprint overrides or a browser-side TCP via URL.
    /// Kept for existing call sites that don't need either; new code
    /// should use `add_peer_with_credentials` directly.
    pub async fn add_peer_with_via_and_auth(
        &self,
        card_url: &str,
        via_urls: Vec<String>,
        bearer_token: Option<String>,
    ) -> Result<PeerId, PeerError> {
        self.add_peer_with_credentials(card_url, via_urls, bearer_token, Vec::new(), None)
            .await
    }

    /// Full add-peer entry point: card_url + optional via override +
    /// optional outbound bearer token + optional operator-side pinned
    /// fingerprint override. The token is sent on the initial card
    /// fetch (via `fetch_card`) and stored on the per-peer transport
    /// for subsequent requests.
    ///
    /// When `via_urls` is non-empty, the fetched card's `transports`
    /// field is replaced with one [`TransportSpec::IntendantWs`] per
    /// supplied URL, in the given preference order — the operator
    /// is asserting "reach this peer at these URLs, ignore what its
    /// card advertised."
    ///
    /// When `override_pinned_fingerprints` is non-empty, the fetched
    /// card's `auth.transport` is REPLACED with a fresh
    /// `PinnedMutualTls { server_cert_fingerprints: override... }`.
    /// Eliminates the TOFU window from card-driven pinning: the
    /// operator distrusts the card's auth claim and pins against
    /// fingerprints they got out-of-band. Empty list (the default)
    /// preserves the card's auth.transport unchanged — that's the
    /// "trust the card" path covered by follow-up B's auto-advertise.
    ///
    /// Use cases for `via_urls`:
    /// - Connecting daemon knows about a port-forward / proxy / named
    ///   tunnel that the advertising peer's card doesn't list.
    /// - Connecting daemon is on a Tailscale tailnet that the
    ///   advertising peer is also on, but the peer's card only lists
    ///   its LAN URL because that's what its `--advertise-url` set up.
    /// - Operator wants to force a specific path for testing.
    ///
    /// Use case for `bearer_token`: the peer requires application-
    /// layer auth (its card advertises
    /// `auth.application = Some(Bearer)`) and the operator has the
    /// matching credential in `[[peer]] bearer_token` in
    /// intendant.toml.
    ///
    /// Use case for `override_pinned_fingerprints`: the peer's card
    /// declares some fingerprint set (or none), and the operator
    /// wants to substitute their own out-of-band-trusted fingerprint
    /// list. Replaces the entire `auth.transport` field with
    /// `PinnedMutualTls { server_cert_fingerprints: override }`.
    ///
    /// The card's identity (`id`, `label`, `version`, `capabilities`,
    /// `auth.application`) is preserved — only `transports` and
    /// (conditionally) `auth.transport` are overridden. The peer is
    /// still uniquely identified by `card.id`, so duplicate
    /// registration still rejects with the same error.
    ///
    /// `browser_tcp_via_url` is orthogonal operator metadata: the
    /// URL the **browser** uses to reach the peer's HTTP port for
    /// WebRTC ICE-TCP. Stored on the resulting [`PeerHandle`] and
    /// surfaced to the dashboard via
    /// [`PeerSnapshot::browser_tcp_via_url`]; the dashboard sends it
    /// as the `advertise_tcp_via_url` hint in federated WebRTC
    /// offers. `None` falls back to the primary-side via URL (slice
    /// 3a.2 behavior). See [`crate::project::PeerConfig`]'s field
    /// of the same name for the motivation.
    pub async fn add_peer_with_credentials(
        &self,
        card_url: &str,
        via_urls: Vec<String>,
        bearer_token: Option<String>,
        override_pinned_fingerprints: Vec<String>,
        browser_tcp_via_url: Option<String>,
    ) -> Result<PeerId, PeerError> {
        self.add_peer_with_credentials_and_client_identity(
            card_url,
            via_urls,
            bearer_token,
            override_pinned_fingerprints,
            browser_tcp_via_url,
            None,
        )
        .await
    }

    /// Same as [`PeerRegistry::add_peer_with_credentials`], but with an
    /// explicit mTLS client identity for this peer. Used by config-driven
    /// peers that point at a peer-issued `client.crt` / `client.key`.
    pub async fn add_peer_with_credentials_and_client_identity(
        &self,
        card_url: &str,
        via_urls: Vec<String>,
        bearer_token: Option<String>,
        override_pinned_fingerprints: Vec<String>,
        browser_tcp_via_url: Option<String>,
        explicit_client_identity: Option<ClientIdentityPaths>,
    ) -> Result<PeerId, PeerError> {
        self.add_peer_with_credentials_and_client_identity_and_label(
            card_url,
            via_urls,
            bearer_token,
            override_pinned_fingerprints,
            browser_tcp_via_url,
            explicit_client_identity,
            None,
        )
        .await
    }

    /// Same as [`PeerRegistry::add_peer_with_credentials_and_client_identity`],
    /// with an optional operator display-label override.
    #[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
    pub async fn add_peer_with_credentials_and_client_identity_and_label(
        &self,
        card_url: &str,
        via_urls: Vec<String>,
        bearer_token: Option<String>,
        override_pinned_fingerprints: Vec<String>,
        browser_tcp_via_url: Option<String>,
        explicit_client_identity: Option<ClientIdentityPaths>,
        label_override: Option<String>,
    ) -> Result<PeerId, PeerError> {
        self.add_peer_with_credentials_and_client_identity_label_and_witness_vantage(
            card_url,
            via_urls,
            bearer_token,
            override_pinned_fingerprints,
            browser_tcp_via_url,
            explicit_client_identity,
            label_override,
            crate::peer::PeerWitnessVantage::Unknown,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_peer_with_credentials_and_client_identity_label_and_witness_vantage(
        &self,
        card_url: &str,
        via_urls: Vec<String>,
        bearer_token: Option<String>,
        override_pinned_fingerprints: Vec<String>,
        browser_tcp_via_url: Option<String>,
        explicit_client_identity: Option<ClientIdentityPaths>,
        label_override: Option<String>,
        certificate_witness_vantage: crate::peer::PeerWitnessVantage,
    ) -> Result<PeerId, PeerError> {
        self.add_peer_full(
            card_url,
            via_urls,
            bearer_token,
            override_pinned_fingerprints,
            browser_tcp_via_url,
            explicit_client_identity,
            label_override,
            certificate_witness_vantage,
            None,
        )
        .await
    }

    /// The full config-driven entry point: everything the `[[peer]]`
    /// block can express, including the paired daemon-identity public
    /// key that switches DNS-name candidates onto identity-attested
    /// verification (RC-B2).
    #[allow(clippy::too_many_arguments)]
    pub async fn add_peer_full(
        &self,
        card_url: &str,
        via_urls: Vec<String>,
        bearer_token: Option<String>,
        override_pinned_fingerprints: Vec<String>,
        browser_tcp_via_url: Option<String>,
        explicit_client_identity: Option<ClientIdentityPaths>,
        label_override: Option<String>,
        certificate_witness_vantage: crate::peer::PeerWitnessVantage,
        identity_public_key: Option<String>,
    ) -> Result<PeerId, PeerError> {
        let label_override = label_override
            .map(|label| label.trim().to_string())
            .filter(|label| !label.is_empty());
        let card_client_identity = if tls_client::url_uses_tls(card_url) {
            explicit_client_identity
                .clone()
                .or_else(|| client_identity_for_url(card_url))
        } else {
            None
        };
        let mut card = fetch_card(
            card_url,
            bearer_token.as_deref(),
            &override_pinned_fingerprints,
            card_client_identity.as_ref(),
        )
        .await?;
        // Apply the via-URL override to the initial card so the
        // first PeerSnapshot the dashboard sees (before the actor
        // completes its first connect) shows the operator's URL
        // — not the peer's self-advertised one that's likely
        // unreachable in NAT / tunnel topologies. Passed separately
        // to `add_peer_with_card_and_auth` so the actor can re-apply
        // it on every reconnect (the transport's `fetch_agent_card`
        // on reconnect would otherwise wipe it).
        if !via_urls.is_empty() {
            card.transports = via_urls
                .iter()
                .cloned()
                .map(|url| TransportSpec::IntendantWs { url, relay: false })
                .collect();
        }
        if !override_pinned_fingerprints.is_empty() {
            card.auth.transport = crate::peer::card::TransportAuth::PinnedMutualTls {
                server_cert_fingerprints: override_pinned_fingerprints,
            };
        }
        if let Some(label) = &label_override {
            card.label = label.clone();
        }
        self.add_peer_with_card_and_auth_and_client_identity(
            card,
            via_urls,
            bearer_token,
            browser_tcp_via_url,
            explicit_client_identity,
            label_override,
            certificate_witness_vantage,
            identity_public_key,
        )
        .await
    }

    /// Variant of [`add_peer`] that accepts a pre-fetched or
    /// locally-constructed card. Useful for:
    /// - Tests that don't want to spin up an HTTP fetch
    /// - Config-driven peer registration where the card is built
    ///   from `intendant.toml` `[[peer]]` sections
    /// - Loopback registration (registering the local daemon as a
    ///   "peer" of itself, for dashboard symmetry)
    #[allow(dead_code)]
    pub async fn add_peer_with_card(&self, card: AgentCard) -> Result<PeerId, PeerError> {
        self.add_peer_with_card_and_auth(card, Vec::new(), None, None)
            .await
    }

    /// Auth-aware variant of [`add_peer_with_card`] — stores the
    /// outbound bearer token on each per-peer transport so it's
    /// sent on subsequent connects (the agent-card HTTP fetch and
    /// the WebSocket upgrade), and parses pinned fingerprints from
    /// the card's `auth.transport = PinnedMutualTls` for use by the
    /// custom rustls verifier on subsequent TLS connects.
    ///
    /// This low-level path consumes the already-prepared card and parses
    /// whatever `auth.transport` it contains. Higher-level config entry
    /// points apply operator-side `[[peer]].pinned_fingerprints` overrides
    /// before calling here, replacing the card's declared pins when an
    /// out-of-band fingerprint is configured.
    pub async fn add_peer_with_card_and_auth(
        &self,
        card: AgentCard,
        via_urls: Vec<String>,
        bearer_token: Option<String>,
        browser_tcp_via_url: Option<String>,
    ) -> Result<PeerId, PeerError> {
        self.add_peer_with_card_and_auth_and_client_identity(
            card,
            via_urls,
            bearer_token,
            browser_tcp_via_url,
            None,
            None,
            crate::peer::PeerWitnessVantage::Unknown,
            None,
        )
        .await
    }

    /// The full pre-built-card entry point. `pub(crate)` for the boot
    /// path's card-less peer kinds (`[[peer]] transport = "openclaw-ws"`
    /// synthesizes its card locally — a gateway serves no
    /// `/.well-known/agent-card.json` to fetch) so they get the same
    /// label-override / witness-vantage plumbing as fetched cards.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn add_peer_with_card_and_auth_and_client_identity(
        &self,
        card: AgentCard,
        via_urls: Vec<String>,
        bearer_token: Option<String>,
        browser_tcp_via_url: Option<String>,
        explicit_client_identity: Option<ClientIdentityPaths>,
        label_override: Option<String>,
        certificate_witness_vantage: crate::peer::PeerWitnessVantage,
        identity_public_key: Option<String>,
    ) -> Result<PeerId, PeerError> {
        if self.inner.peers.read().unwrap().contains_key(&card.id) {
            return Err(PeerError::Rejected {
                code: "already_registered".into(),
                message: format!("peer {} is already in the registry", card.id),
            });
        }

        // Filter the card's transports to the ones this build can speak,
        // preserving the card's preference order. The first one whose
        // `connect()` succeeds wins (handled by `MultiTransport`).
        let supported_specs = pick_supported_transports(&card.transports);
        if supported_specs.is_empty() {
            return Err(PeerError::CardFetch(format!(
                "peer {} advertises no transport this build supports: {:?}",
                card.id, card.transports
            )));
        }
        let client_identity = if transports_use_tls(&supported_specs) {
            explicit_client_identity
                .clone()
                .or_else(|| client_identity_for_transports(&supported_specs))
        } else {
            None
        };

        // Parse pinned fingerprints once, surface parse errors at
        // registry-add time rather than at first connect. Empty
        // fingerprint list (when the card doesn't require pinning)
        // is the no-op case — transports treat empty as "default
        // TLS verification."
        let pinned_fingerprints =
            parse_card_pinned_fingerprints(&card.auth.transport).map_err(|e| {
                PeerError::Auth(format!(
                    "peer {} card has invalid pinned fingerprint: {e}",
                    card.id
                ))
            })?;

        let peer_id = card.id.clone();
        let log_sink = self.inner.log_sink.clone();

        // Retained on the handle for gateway HTTP side-channels (e.g.
        // POST /mcp): the transports below are built from CLONES of this
        // same bundle, so both paths present one identity to the peer AND
        // share one TlsClientCache cell (clones share the Arc) — the card
        // fetch, the WS connect, and /mcp calls reuse the same built TLS
        // material.
        let transport_credentials = crate::peer::transport::intendant::TransportCredentials {
            bearer_token,
            pinned_fingerprints,
            client_identity,
            identity_public_key: identity_public_key
                .map(|key| key.trim().to_string())
                .filter(|key| !key.is_empty()),
            attestation_state_dir: self.inner.attestation_state_dir.read().unwrap().clone(),
            openclaw_state_dir: self.inner.openclaw_state_dir.read().unwrap().clone(),
            effective_tls: Default::default(),
            tls: Default::default(),
        };
        let transport_factory_credentials = transport_credentials.clone();
        let transport_factory_card = card.clone();

        let handle = spawn_peer(
            peer_id.clone(),
            card,
            via_urls,
            browser_tcp_via_url,
            label_override,
            certificate_witness_vantage,
            transport_credentials,
            log_sink,
            move |events_tx| {
                // Build one concrete transport per supported spec (each
                // gets its own clone of `events_tx` and of the shared
                // credentials bundle) and wrap them in a `MultiTransport`
                // that probes them in order on connect.
                let candidates: Vec<Box<dyn crate::peer::traits::PeerTransport>> = supported_specs
                    .iter()
                    .map(|spec| {
                        build_transport(
                            spec,
                            &transport_factory_card,
                            events_tx.clone(),
                            transport_factory_credentials.clone(),
                        )
                    })
                    .collect();
                Box::new(crate::peer::transport::MultiTransport::new(candidates))
            },
        );

        self.inner
            .peers
            .write()
            .unwrap()
            .insert(peer_id.clone(), handle.clone());

        // Emit the initial snapshot and start observing state changes.
        // Send errors are ignored on purpose: a registry with no current
        // subscribers is a normal startup state, not a failure mode —
        // the next subscriber will resync via `GET /api/peers`.
        let _ = self
            .inner
            .events
            .send(RegistryEvent::PeerAdded(handle.snapshot()));
        spawn_state_observer(handle.clone(), self.inner.events.clone());
        spawn_event_forwarder(handle, self.inner.events.clone());

        Ok(peer_id)
    }

    /// Remove a peer from the registry and request explicit
    /// disconnect on its handle. The actor task exits cleanly
    /// (transitions through Disconnecting → Disconnected) before
    /// this method returns.
    ///
    /// The `PeerRemoved` event is emitted *before* the disconnect
    /// completes so the dashboard reacts immediately. The per-peer
    /// observer task will exit cleanly when the handle's watch
    /// channels close as the actor terminates; any trailing
    /// `PeerStateChanged` it emits during the disconnecting transition
    /// is harmless (the browser handler ignores updates for unknown ids).
    pub async fn remove_peer(&self, id: &PeerId) -> Result<(), PeerError> {
        let handle = {
            let mut peers = self.inner.peers.write().unwrap();
            peers.remove(id)
        };
        let handle = handle.ok_or_else(|| PeerError::NotFound(id.as_str().to_string()))?;
        let _ = self
            .inner
            .events
            .send(RegistryEvent::PeerRemoved(id.clone()));
        handle.disconnect().await
    }
}

/// Spawn the per-peer observer task that watches a handle's
/// connection-state, status, card, link, grant, and shared-view watch
/// channels and emits [`RegistryEvent::PeerStateChanged`] whenever any
/// of them change.
///
/// The task exits cleanly when the watch sender sides close —
/// which happens automatically when the per-peer actor task terminates
/// (via explicit disconnect or transport-level shutdown). No cancellation
/// token is needed; the lifetime is tied to the handle's lifetime via
/// the watch channels.
fn spawn_state_observer(handle: PeerHandle, events: broadcast::Sender<RegistryEvent>) {
    tokio::spawn(async move {
        let mut conn_rx = handle.connection_updates();
        let mut status_rx = handle.status_updates();
        let mut card_rx = handle.card_updates();
        let mut link_rx = handle.link_updates();
        let mut grant_rx = handle.grant_updates();
        // Enrollment-gate changes (pairing pending / cleared) are rare
        // one-shot facts, so they ride the wholesale-snapshot lane like
        // shared-view changes below.
        let mut pairing_rx = handle.pairing_updates();
        // Shared-view changes ride the same wholesale-snapshot lane:
        // they are rare (a handful per collaboration session), so a
        // full PeerStateChanged per change is cheap and saves the
        // browser from re-implementing the fold. Sessions/displays
        // stay on their dedicated per-event upserts — they are far
        // too chatty for this lane.
        let mut shared_view_rx = handle.shared_view_updates();

        // Mark current values as observed so we only react to *changes*
        // from this point forward — the initial values are already
        // reflected in the `PeerAdded` snapshot the registry emitted.
        let _ = conn_rx.borrow_and_update();
        let _ = status_rx.borrow_and_update();
        let _ = card_rx.borrow_and_update();
        let _ = link_rx.borrow_and_update();
        let _ = grant_rx.borrow_and_update();
        let _ = pairing_rx.borrow_and_update();
        let _ = shared_view_rx.borrow_and_update();

        loop {
            let changed = tokio::select! {
                r = conn_rx.changed() => r,
                r = status_rx.changed() => r,
                r = card_rx.changed() => r,
                r = link_rx.changed() => r,
                r = grant_rx.changed() => r,
                r = pairing_rx.changed() => r,
                r = shared_view_rx.changed() => r,
            };
            if changed.is_err() {
                // One of the watch senders dropped — peer actor has
                // exited. Stop observing.
                break;
            }
            let _ = events.send(RegistryEvent::PeerStateChanged(handle.snapshot()));
        }
    });
}

/// Spawn the per-peer event forwarder task. Subscribes to the peer's
/// [`PeerEvent`] broadcast (via `PeerHandle::subscribe`) and republishes
/// each event as [`RegistryEvent::PeerEventForwarded`] tagged with the
/// peer's id, so the registry's single broadcast carries both
/// membership/state events *and* per-peer activity events.
///
/// Lossy on the input side: if the dashboard fan-out lags behind a
/// chatty peer (e.g. streaming model deltas), the per-peer broadcast's
/// `Lagged` error is logged at debug and the forwarder skips ahead.
/// This is intentional — durable per-peer events land on the session
/// log via the registry's
/// [`TaggedPeerEvent`](crate::peer::event::TaggedPeerEvent) log sink, so
/// the dashboard can drop intermediate frames safely.
///
/// Exits cleanly when the per-peer actor's broadcast sender drops
/// (`RecvError::Closed`), same lifetime model as `spawn_state_observer`.
///
/// Critical: we extract `peer_id` and `peer_events` *before* spawning,
/// so the closure captures only those — not the `PeerHandle` itself.
/// `PeerHandle` holds a clone of the peer's broadcast `Sender` inside
/// `PeerHandleInner`; if the spawn closure captured the handle, that
/// clone would keep the channel alive and `peer_events.recv()` would
/// never see `Closed` even after the peer actor exits and the registry
/// drops its handle. The result would be one stuck task per peer-add
/// over the lifetime of the registry.
fn spawn_event_forwarder(handle: PeerHandle, events: broadcast::Sender<RegistryEvent>) {
    let peer_id = handle.id().clone();
    let mut peer_events = handle.subscribe();
    // Drop the handle before the spawn so its inner broadcast Sender
    // refcount is released. The Receiver we just took stays valid
    // independently — broadcast Receivers can outlive every Sender,
    // they just see `Closed` once all Senders drop.
    drop(handle);
    tokio::spawn(async move {
        loop {
            match peer_events.recv().await {
                Ok(event) => {
                    let _ = events.send(RegistryEvent::PeerEventForwarded {
                        peer: peer_id.clone(),
                        event: Box::new(event),
                    });
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Slow consumers fall behind. Skip the missed
                    // window and keep streaming the current event.
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Fetch an Agent Card from the given URL via HTTP GET, optionally
/// sending `Authorization: Bearer <token>`.
///
/// Separate from [`IntendantWsTransport::fetch_agent_card`] because
/// the transport fetches as part of its own connect handshake (off
/// a WS URL), while the registry fetches from a card URL directly
/// (as provided by a user adding a peer). Small duplication; kept
/// here so the registry doesn't depend on a specific transport
/// implementation for its discovery step.
///
/// When `pinned_fingerprints` is non-empty, the HTTP client is built
/// with the same custom rustls config the transport's
/// [`IntendantWsTransport::fetch_agent_card`] uses — pinning the
/// server cert's SHA-256 fingerprint instead of validating against
/// the webpki root store. Without this, an operator who supplies
/// out-of-band fingerprints for a self-signed-TLS peer (the only
/// thing they *can* supply, since the cert isn't CA-issued) would
/// still hit a cert-validation failure on this discovery fetch
/// before the pin-aware transport layer ever runs. Threading the
/// pin here keeps the discovery fetch and the connect fetch on the
/// same trust decision.
async fn fetch_card(
    card_url: &str,
    bearer_token: Option<&str>,
    pinned_fingerprints: &[String],
    client_identity: Option<&ClientIdentityPaths>,
) -> Result<AgentCard, PeerError> {
    let parsed_pins = parse_pinned_fingerprint_strings(pinned_fingerprints)?;
    let client = tls_client::reqwest_client(CARD_FETCH_TIMEOUT, &parsed_pins, client_identity)?;
    let mut request = client.get(card_url);
    if let Some(token) = bearer_token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|e| PeerError::CardFetch(format!("GET {card_url}: {e}")))?;
    if !response.status().is_success() {
        return Err(PeerError::CardFetch(format!(
            "GET {card_url}: HTTP {}",
            response.status()
        )));
    }
    response
        .json::<AgentCard>()
        .await
        .map_err(|e| PeerError::CardFetch(format!("parse {card_url}: {e}")))
}

/// Filter the card's transports list to the variants this build
/// supports, preserving the card's original preference order.
/// Unknown variants (from forward-compat fallback) and unimplemented
/// variants are skipped. Returns an empty `Vec` when the card
/// advertises only transports we don't speak — the caller treats
/// that as a hard failure.
///
/// Phase 1: only `IntendantWs`. As A2A / OpenClaw / MCP transports
/// land, add their match arms here so cards advertising mixed
/// transport lists (e.g. an Intendant peer that also exposes A2A)
/// produce a multi-element supported set the connecting daemon can
/// probe through.
fn pick_supported_transports(transports: &[TransportSpec]) -> Vec<TransportSpec> {
    transports
        .iter()
        .filter(|spec| match spec {
            TransportSpec::IntendantWs { .. } => true,
            // Slice 1 speaks the operator role only; a node-role spec
            // stays unsupported so the card falls through to the clean
            // "advertises no transport this build supports" diagnostic.
            TransportSpec::OpenClawWs { role, .. } => {
                matches!(role, crate::peer::card::OpenClawRole::Operator)
            }
            _ => false,
        })
        .cloned()
        .collect()
}

/// Build a concrete transport from a selected spec. Factored out
/// so the closure passed to `spawn_peer` stays readable.
fn build_transport(
    spec: &TransportSpec,
    card: &crate::peer::card::AgentCard,
    events_tx: mpsc::Sender<crate::peer::event::PeerEvent>,
    credentials: crate::peer::transport::intendant::TransportCredentials,
) -> Box<dyn crate::peer::traits::PeerTransport> {
    match spec {
        TransportSpec::IntendantWs { .. } => Box::new(IntendantWsTransport::with_spec(
            spec.clone(),
            events_tx,
            credentials,
        )),
        TransportSpec::OpenClawWs { .. } => {
            let transport = crate::peer::transport::openclaw::OpenClawWsTransport::new(
                spec.clone(),
                card.clone(),
                credentials.bearer_token.clone(),
                credentials.openclaw_state_dir.clone(),
                events_tx,
            )
            // Unreachable by construction: `pick_supported_transports`
            // admits operator-role specs only, and the constructor
            // rejects nothing else. Same loud-failure convention as
            // the arm below.
            .expect("pick_supported_transports admitted an unbuildable openclaw spec");
            Box::new(transport)
        }
        other => {
            // Should be unreachable: `pick_supported_transports`
            // filters to variants this function knows. If we get
            // here it means somebody added a transport kind to
            // the selector without the matching constructor arm —
            // crash loudly rather than silently failing the spawn.
            panic!("unsupported transport spec reached build_transport: {other:?}")
        }
    }
}

fn client_identity_for_url(url: &str) -> Option<ClientIdentityPaths> {
    if tls_client::url_uses_tls(url) {
        tls_client::installed_access_client_identity_paths()
    } else {
        None
    }
}

fn client_identity_for_transports(specs: &[TransportSpec]) -> Option<ClientIdentityPaths> {
    if transports_use_tls(specs) {
        tls_client::installed_access_client_identity_paths()
    } else {
        None
    }
}

fn transports_use_tls(specs: &[TransportSpec]) -> bool {
    specs.iter().any(|spec| match spec {
        TransportSpec::IntendantWs { url, .. } => tls_client::url_uses_tls(url),
        _ => false,
    })
}

fn parse_pinned_fingerprint_strings(
    pinned_fingerprints: &[String],
) -> Result<Vec<crate::peer::transport::pinning::Fingerprint>, PeerError> {
    let mut out = Vec::with_capacity(pinned_fingerprints.len());
    for s in pinned_fingerprints {
        let fp = crate::peer::transport::pinning::parse_fingerprint(s)
            .map_err(|e| PeerError::Auth(format!("invalid pinned fingerprint {s:?}: {e}")))?;
        out.push(fp);
    }
    Ok(out)
}

/// Parse pinned fingerprints from a card's `TransportAuth`.
/// Returns an empty Vec when the card doesn't require pinning
/// (None / MutualTls / Unknown), or a Vec of pre-parsed fingerprints
/// when the card requires `PinnedMutualTls`. Parse errors are
/// returned so the registry surfaces them at peer-add time rather
/// than at first connect.
fn parse_card_pinned_fingerprints(
    transport_auth: &crate::peer::card::TransportAuth,
) -> Result<Vec<crate::peer::transport::pinning::Fingerprint>, String> {
    use crate::peer::card::TransportAuth;
    match transport_auth {
        TransportAuth::PinnedMutualTls {
            server_cert_fingerprints,
        } => {
            let mut out = Vec::with_capacity(server_cert_fingerprints.len());
            for s in server_cert_fingerprints {
                let fp = crate::peer::transport::pinning::parse_fingerprint(s)?;
                out.push(fp);
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}
