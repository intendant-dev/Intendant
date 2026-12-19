//! The public [`PeerHandle`] struct, its command envelope, the
//! [`ConnectionState`] enum, and the [`spawn_peer`] constructor.
//!
//! A `PeerHandle` is what the registry stores and what the rest of
//! the code interacts with. It's a concrete struct (not a trait
//! object): a per-peer actor task owns the [`PeerTransport`] by value
//! and the handle holds channels + watch snapshots. This eliminates
//! trait-object downcasting and keeps heterogeneous peer storage
//! simple — the registry is just `HashMap<PeerId, PeerHandle>`.
//!
//! ## State model
//!
//! Two watch-backed states, deliberately separate:
//!
//! - [`ConnectionState`] — transport lifecycle (connecting, connected,
//!   reconnecting, etc). Transitions owned exclusively by the actor.
//! - [`PeerStatus`] — operational status reported by the peer itself
//!   (idle, working, needs approval, error). Updated from inbound
//!   [`PeerEvent::StatusChanged`] events.
//!
//! The dashboard composes them: e.g. "disconnected (last seen:
//! working)" combines `ConnectionState::Disconnected` with the last
//! observed `PeerStatus::Working`.

use crate::peer::card::AgentCard;
use crate::peer::event::{
    ApprovalDecision, MessageId, PeerDisplayInfo, PeerEvent, PeerMessage, PeerPairingInfo,
    PeerSharedViewInfo, PeerStatus, SessionInfo, TaskId, TaskUpdate, WebRtcSessionId, WebRtcSignal,
};
use crate::peer::id::PeerId;
use crate::peer::log_writer::EnqueuedPeerEvent;
use crate::peer::traits::{PeerOp, PeerOpAck, PeerTask, PeerTransport, TransportFeatures};
use crate::peer::transport::intendant::TransportCredentials;
use crate::peer::PeerError;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

// ---------------------------------------------------------------------------
// Channel capacities
// ---------------------------------------------------------------------------

/// Bounded capacity for the per-handle command channel.
/// Low volume — commands are user/coordinator initiated.
pub const COMMANDS_CAPACITY: usize = 64;

// ---------------------------------------------------------------------------
// Delegation delivery-receipt policy
// ---------------------------------------------------------------------------

/// How long [`PeerHandle::delegate_task`] waits for the peer's
/// [`PeerEvent::TaskReceipt`] after a StartTask frame was written and
/// the connection stayed up. Elapsing on a *stable* connection is the
/// old-receiver signature (pre-receipt builds read the frame but never
/// ack) → fall back to fire-and-forget semantics, and deliberately do
/// NOT re-send: the frame was read, and an old receiver has no dedup.
#[cfg(not(test))]
const DELEGATION_RECEIPT_GRACE: Duration = Duration::from_secs(5);
#[cfg(test)]
const DELEGATION_RECEIPT_GRACE: Duration = Duration::from_millis(900);

/// How long [`PeerHandle::delegate_task`] waits for the actor to
/// reconnect before re-sending after the connection dropped
/// mid-delegation (the actor's initial backoff is 500 ms, so a
/// transient blip retries quickly).
#[cfg(not(test))]
const DELEGATION_RECONNECT_WAIT: Duration = Duration::from_secs(10);
#[cfg(test)]
const DELEGATION_RECONNECT_WAIT: Duration = Duration::from_secs(3);

/// Upper bound on StartTask writes for one delegation: the first send
/// plus re-sends after connection loss. Receiver-side dedup by
/// delegation id keeps the re-sends at-least-once safe.
const MAX_DELEGATION_SENDS: u32 = 3;

/// Overall wall-clock bound on one `delegate_task` call, so a flapping
/// link (repeated connect/drop cycles that never consume the send
/// budget) still terminates in bounded time.
#[cfg(not(test))]
const DELEGATION_OVERALL_DEADLINE: Duration = Duration::from_secs(30);
#[cfg(test)]
const DELEGATION_OVERALL_DEADLINE: Duration = Duration::from_secs(20);

/// Bounded capacity for the transport→actor event channel.
/// Sized for streaming model output bursts. When this fills, the
/// transport's send side backpressures, which is correct behavior
/// when a downstream sink (log, broadcast) is saturated.
pub const EVENTS_CAPACITY: usize = 1024;

/// Broadcast capacity for the actor→subscribers fan-out.
/// Slow UI subscribers lag and skip rather than blocking the actor.
/// Durable consumers go through the registry's log sink, not here.
pub const BROADCAST_CAPACITY: usize = 256;

// ---------------------------------------------------------------------------
// Connection state
// ---------------------------------------------------------------------------

/// Transport lifecycle state, owned by the per-peer actor task.
///
/// Distinct from [`PeerStatus`] by design — this describes the *wire
/// connection*, not the peer's *operational state*. The dashboard
/// reads both: e.g. a peer could be in
/// `ConnectionState::Reconnecting { attempt: 3 }` while its last
/// observed `PeerStatus` is still `Working`.
///
/// Copy-able so `watch::Receiver::borrow()` is allocation-free.
/// Serialized via the internally-tagged `state` discriminator so
/// the `/api/peers` response embeds connection state cleanly in a
/// flat JSON object for the dashboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConnectionState {
    /// Actor task spawned, pre-connect.
    Initializing,
    /// `transport.connect()` in flight.
    Connecting,
    /// Connect succeeded; main command/event loop running.
    Connected,
    /// Transport disconnected, waiting in backoff before retrying.
    /// `attempt` is the number of failed reconnect attempts since the
    /// last successful connect (resets to 0 on every success).
    Reconnecting { attempt: u32 },
    /// Explicit shutdown requested; cleanup in progress.
    Disconnecting,
    /// Terminal state — actor task has exited.
    Disconnected,
}

/// Class of the transport candidate a live federation link is using.
/// Drives the dashboard's reachability honesty: media/datachannel
/// affordances (live display, file-transfer bytes, browser↔peer
/// dashboard-control tunnels) are rendered from this class, never
/// inferred from the peer row existing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerTransportClass {
    /// The candidate URL is dialed directly (operator via-URL, card
    /// address, direct IP/LAN/tailnet name).
    Direct,
    /// The candidate transits a reachability relay (Track RC Stage B:
    /// the fleet-name candidate through the Connect relay). Signaling
    /// and request/response work; ICE media and browser↔peer
    /// datachannels need a direct route or provisioned TURN.
    Relayed,
}

/// The transport candidate a live federation link is using, recorded
/// by the actor after each successful connect and cleared while
/// disconnected. `MultiTransport` re-walks candidates on every
/// reconnect, so this can change across the link's lifetime.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerLinkInfo {
    /// URL of the connected candidate.
    pub url: String,
    /// Reachability class of the connected candidate.
    pub transport_class: PeerTransportClass,
}

impl PeerLinkInfo {
    /// Derive link info from the connected candidate's spec.
    ///
    /// Classification seam: the spec itself carries the class. Every
    /// operator/card URL dialed directly classifies `Direct`; the one
    /// `Relayed` constructor is the relay-mode card render
    /// (`web_gateway::agent_card`), which stamps `relay: true` on the
    /// auto-appended fleet-name candidate (Track RC Stage B2).
    pub(crate) fn from_spec(spec: &crate::peer::card::TransportSpec) -> Option<Self> {
        use crate::peer::card::TransportSpec;
        let (url, transport_class) = match spec {
            TransportSpec::IntendantWs { url, relay } => (
                url.clone(),
                if *relay {
                    PeerTransportClass::Relayed
                } else {
                    PeerTransportClass::Direct
                },
            ),
            TransportSpec::A2A { url } => (url.clone(), PeerTransportClass::Direct),
            TransportSpec::Mcp { url, .. } => (url.clone(), PeerTransportClass::Direct),
            TransportSpec::OpenClawWs { url, .. } => (url.clone(), PeerTransportClass::Direct),
            TransportSpec::Unknown => return None,
        };
        Some(Self {
            url,
            transport_class,
        })
    }
}

/// The federation grant the peer advertised for this daemon's identity
/// on the current connection (see
/// [`crate::peer::PeerEvent::GrantAdvertised`]). Display metadata only
/// — the peer enforces authority per request regardless.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerGrantInfo {
    /// Profile name the peer granted (its own vocabulary).
    pub profile: String,
    /// Allowed operation permission ids derived by the peer from that
    /// profile (`access::iam::operation_permission_id` vocabulary).
    pub operations: Vec<String>,
}

// ---------------------------------------------------------------------------
// Command envelope
// ---------------------------------------------------------------------------

/// Commands sent from the handle to the actor. Internal to the peer
/// module — callers use [`PeerHandle`] methods which wrap these.
pub(crate) enum PeerCommand {
    Send {
        op: Box<PeerOp>,
        responder: oneshot::Sender<Result<PeerOpAck, PeerError>>,
    },
    Disconnect,
}

// ---------------------------------------------------------------------------
// Delegation outcome
// ---------------------------------------------------------------------------

/// What [`PeerHandle::delegate_task`] resolved to.
///
/// `confirmed: true` means the peer acknowledged *acceptance* — it
/// dispatched the task and `task_id` is its real local session
/// identity, so the id is actionable (follow-ups, session lookups on
/// the peer). `confirmed: false` is the fire-and-forget fallback
/// (old-receiver peer, or the link died repeatedly before an ack):
/// `task_id` is the transport's synthetic `task-out-{n}` marker and
/// proves only that a frame entered the socket. Callers surface the
/// difference (`delivery: acknowledged | unconfirmed` on the HTTP /
/// MCP responses) instead of flattening both to a bare id.
#[derive(Clone, Debug)]
pub struct TaskDelegation {
    /// Peer-local task identity when `confirmed`, synthetic otherwise.
    pub task_id: TaskId,
    /// The correlation id every send of this delegation carried; the
    /// receiver dedups by it, so retrying a delegation with the same
    /// `client_correlation_id` is idempotent.
    pub delegation_id: String,
    /// Whether the peer acknowledged acceptance with a
    /// [`PeerEvent::TaskReceipt`].
    pub confirmed: bool,
    /// StartTask frames written for this delegation (1 = no retries).
    pub sends: u32,
}

/// Outcome of one receipt grace window in
/// [`PeerHandle::delegate_task`].
enum GraceOutcome {
    /// The correlated receipt arrived; payload is the peer's task id.
    Confirmed(TaskId),
    /// The connection stayed up for the whole grace window with no
    /// ack — the old-receiver signature.
    GraceElapsed,
    /// The connection state changed during the window; the frame may
    /// have died unread.
    LinkUnstable,
    /// The actor task exited (watch senders dropped).
    ActorGone,
}

/// Wait until the actor reports `Connected`, bounded by `deadline`.
/// Returns `false` on timeout or actor exit.
async fn wait_for_connected(
    rx: &mut watch::Receiver<ConnectionState>,
    deadline: tokio::time::Instant,
) -> bool {
    let max = deadline
        .checked_duration_since(tokio::time::Instant::now())
        .unwrap_or(Duration::ZERO)
        .min(DELEGATION_RECONNECT_WAIT);
    matches!(
        tokio::time::timeout_at(
            tokio::time::Instant::now() + max,
            rx.wait_for(|s| matches!(s, ConnectionState::Connected)),
        )
        .await,
        Ok(Ok(_))
    )
}

/// One bounded receipt wait: resolves on the correlated receipt, on
/// any connection-state transition (the caller must have marked the
/// connection watch as seen before writing the frame), or on
/// [`DELEGATION_RECEIPT_GRACE`] elapsing.
async fn wait_receipt_grace(
    receipts: &mut watch::Receiver<Arc<HashMap<String, TaskId>>>,
    connection: &mut watch::Receiver<ConnectionState>,
    delegation_id: &str,
) -> GraceOutcome {
    if let Some(task_id) = receipts.borrow().get(delegation_id).cloned() {
        return GraceOutcome::Confirmed(task_id);
    }
    let grace = tokio::time::sleep(DELEGATION_RECEIPT_GRACE);
    tokio::pin!(grace);
    loop {
        tokio::select! {
            changed = receipts.changed() => {
                if changed.is_err() {
                    return GraceOutcome::ActorGone;
                }
                if let Some(task_id) = receipts.borrow().get(delegation_id).cloned() {
                    return GraceOutcome::Confirmed(task_id);
                }
                // Another delegation's receipt; keep waiting.
            }
            changed = connection.changed() => {
                return match changed {
                    Ok(()) => GraceOutcome::LinkUnstable,
                    Err(_) => GraceOutcome::ActorGone,
                };
            }
            _ = &mut grace => return GraceOutcome::GraceElapsed,
        }
    }
}

// ---------------------------------------------------------------------------
// The handle
// ---------------------------------------------------------------------------

/// Registry-facing handle for one peer. Cheaply cloneable
/// (`Arc`-backed); every clone refers to the same underlying actor
/// and channels.
#[derive(Clone)]
pub struct PeerHandle {
    inner: Arc<PeerHandleInner>,
}

struct PeerHandleInner {
    id: PeerId,
    features: TransportFeatures,
    connection: watch::Receiver<ConnectionState>,
    status: watch::Receiver<PeerStatus>,
    card: watch::Receiver<Arc<AgentCard>>,
    /// Folded view of the peer's sessions (see the actor's
    /// `sessions_tx` docs — connection-scoped, cleared on disconnect).
    sessions: watch::Receiver<Arc<Vec<SessionInfo>>>,
    /// Folded view of the peer's available displays (see the actor's
    /// `displays_tx` docs — connection-scoped, cleared on disconnect).
    displays: watch::Receiver<Arc<Vec<PeerDisplayInfo>>>,
    /// Folded view of the peer's live shared-view state (see the
    /// actor's `shared_view_tx` docs — connection-scoped, cleared on
    /// disconnect).
    shared_view: watch::Receiver<Option<PeerSharedViewInfo>>,
    /// The connected transport candidate (see [`PeerLinkInfo`]) —
    /// `Some` while connected, `None` otherwise.
    link: watch::Receiver<Option<PeerLinkInfo>>,
    /// The peer-advertised grant for this daemon's identity (see
    /// [`PeerGrantInfo`]) — connection-scoped; `None` means unknown
    /// (older peer or not yet advertised), not "nothing allowed".
    grant: watch::Receiver<Option<PeerGrantInfo>>,
    /// The peer-side enrollment gate blocking this daemon's connects
    /// (see [`PeerPairingInfo`]) — folded from
    /// [`PeerEvent::PairingStateChanged`]; survives disconnects and
    /// clears on the next successful connect.
    pairing: watch::Receiver<Option<PeerPairingInfo>>,
    /// Delegation-receipt ledger folded by the actor from
    /// [`PeerEvent::TaskReceipt`] (delegation id → the peer's local
    /// task/session identity). [`PeerHandle::delegate_task`] awaits an
    /// entry here to resolve delivery; NOT cleared on disconnect (see
    /// the actor's `receipts_tx` docs).
    receipts: watch::Receiver<Arc<HashMap<String, TaskId>>>,
    commands: mpsc::Sender<PeerCommand>,
    events: broadcast::Sender<PeerEvent>,
    /// Browser-side TCP via URL — immutable for the lifetime of the
    /// handle. Set at `spawn_peer` time from the operator's
    /// `AddPeerRequest.browser_tcp_via_url` or
    /// `PeerConfig.browser_tcp_via_url`. Surfaces on
    /// [`PeerSnapshot::browser_tcp_via_url`] so the dashboard can
    /// pick it over `ws_url` when sending federated WebRTC offers.
    browser_tcp_via_url: Option<String>,
    certificate_witness_vantage: crate::peer::PeerWitnessVantage,
    /// The auth material the registry assembled for this peer's
    /// transport (operator config + card auth + installed access
    /// identity), retained verbatim so side-channel HTTP calls to the
    /// same gateway — e.g. POST /mcp for direct tool invocation —
    /// present exactly the identity and pins the federation transport
    /// itself uses. The card snapshot is NOT a substitute: its
    /// `auth.transport` reverts to the peer's self-advertised value on
    /// reconnect, and a peer-issued client cert never appears there.
    credentials: TransportCredentials,
}

impl PeerHandle {
    pub fn id(&self) -> &PeerId {
        &self.inner.id
    }

    /// Snapshot of the peer's current Agent Card. Cheap: returns an
    /// `Arc<AgentCard>` that's stable for the caller's use. When the
    /// peer re-issues its card on reconnect, subsequent calls return
    /// the new one.
    pub fn card_snapshot(&self) -> Arc<AgentCard> {
        self.inner.card.borrow().clone()
    }

    /// Subscribe to card updates. Useful for UIs that reactively
    /// re-render when a peer advertises new capabilities.
    pub fn card_updates(&self) -> watch::Receiver<Arc<AgentCard>> {
        self.inner.card.clone()
    }

    pub fn status(&self) -> PeerStatus {
        *self.inner.status.borrow()
    }

    pub fn status_updates(&self) -> watch::Receiver<PeerStatus> {
        self.inner.status.clone()
    }

    pub fn connection_state(&self) -> ConnectionState {
        *self.inner.connection.borrow()
    }

    pub fn connection_updates(&self) -> watch::Receiver<ConnectionState> {
        self.inner.connection.clone()
    }

    /// Subscribe to connected-link changes (candidate URL + transport
    /// class). The registry's state observer folds these into
    /// `PeerStateChanged` pushes so the dashboard tracks link class
    /// without polling.
    pub fn link_updates(&self) -> watch::Receiver<Option<PeerLinkInfo>> {
        self.inner.link.clone()
    }

    /// Subscribe to peer-advertised grant changes (see
    /// [`PeerGrantInfo`]).
    pub fn grant_updates(&self) -> watch::Receiver<Option<PeerGrantInfo>> {
        self.inner.grant.clone()
    }

    /// Subscribe to enrollment-gate changes (see [`PeerPairingInfo`]).
    /// The registry's state observer folds these into `PeerStateChanged`
    /// pushes so the dashboard's "pairing pending" pill tracks the gate
    /// without polling.
    pub fn pairing_updates(&self) -> watch::Receiver<Option<PeerPairingInfo>> {
        self.inner.pairing.clone()
    }

    /// Watch the peer's folded shared-view state (see
    /// [`PeerSnapshot::shared_view`]). The registry's state observer
    /// selects on this so every change pushes a fresh `PeerStateChanged`
    /// snapshot to the dashboards — shared-view actions are rare, so the
    /// wholesale-snapshot lane is cheap and keeps the browser fold-free.
    pub fn shared_view_updates(&self) -> watch::Receiver<Option<PeerSharedViewInfo>> {
        self.inner.shared_view.clone()
    }

    #[allow(dead_code)]
    pub fn is_connected(&self) -> bool {
        matches!(*self.inner.connection.borrow(), ConnectionState::Connected)
    }

    pub fn features(&self) -> TransportFeatures {
        self.inner.features
    }

    /// Serializable snapshot of this peer's externally-visible state at
    /// call time. Cheap: reads the watch channels (no lock contention,
    /// no cross-task communication) and clones the card. Safe to call
    /// concurrently with peer state changes; the snapshot reflects
    /// whatever values were observable at call time.
    ///
    /// Used by both `GET /api/peers` (one snapshot per registry entry)
    /// and the dashboard push event stream emitted by [`PeerRegistry`]
    /// (one snapshot per state change). One type, two surfaces; the
    /// browser handler treats either source identically.
    pub fn snapshot(&self) -> PeerSnapshot {
        let card = self.card_snapshot();
        let ws_url = card.transports.iter().find_map(|t| match t {
            crate::peer::card::TransportSpec::IntendantWs { url, .. } => Some(url.clone()),
            _ => None,
        });
        let capabilities: Vec<serde_json::Value> = card
            .capabilities
            .iter()
            .filter_map(|c| serde_json::to_value(c).ok())
            .collect();
        PeerSnapshot {
            id: self.id().as_str().to_string(),
            label: card.label.clone(),
            version: card.version.clone(),
            git_sha: card.git_sha.clone(),
            connection_state: self.connection_state(),
            status: self.status(),
            ws_url,
            capabilities,
            browser_tcp_via_url: self.inner.browser_tcp_via_url.clone(),
            sessions: self.inner.sessions.borrow().as_ref().clone(),
            displays: self.inner.displays.borrow().as_ref().clone(),
            shared_view: self.inner.shared_view.borrow().clone(),
            link: self.inner.link.borrow().clone(),
            grant: self.inner.grant.borrow().clone(),
            pairing: self.inner.pairing.borrow().clone(),
        }
    }

    /// Operator-supplied browser-side TCP via URL for this peer.
    /// Exposed here for diagnostics; the dashboard reads the same
    /// value out of [`PeerSnapshot::browser_tcp_via_url`].
    #[allow(dead_code)]
    pub fn browser_tcp_via_url(&self) -> Option<&str> {
        self.inner.browser_tcp_via_url.as_deref()
    }

    pub fn certificate_witness_vantage(&self) -> crate::peer::PeerWitnessVantage {
        self.inner.certificate_witness_vantage
    }

    /// The transport-grade auth material for this peer (bearer,
    /// pinned server fingerprints, mTLS client identity). Use this —
    /// never the card snapshot — when making authenticated HTTP calls
    /// to the peer's gateway outside the WebSocket transport.
    pub fn transport_credentials(&self) -> &TransportCredentials {
        &self.inner.credentials
    }

    /// Subscribe to the peer's event stream. Fan-out is lossy for
    /// lagging subscribers —
    /// [`TaggedPeerEvent`](crate::peer::event::TaggedPeerEvent)s land on the session
    /// log via the registry's durable sink, so missed broadcast
    /// events are recoverable from the log (which is the authoritative
    /// record for replay).
    pub fn subscribe(&self) -> broadcast::Receiver<PeerEvent> {
        self.inner.events.subscribe()
    }

    // ---- Op methods ----

    pub async fn send_message(&self, msg: PeerMessage) -> Result<MessageId, PeerError> {
        if !self.features().send_message {
            return Err(PeerError::UnsupportedCapability("send_message".into()));
        }
        match self.exec(PeerOp::SendMessage { message: msg }).await? {
            PeerOpAck::MessageId(id) => Ok(id),
            other => Err(PeerError::Transport(format!(
                "expected MessageId ack, got {}",
                other.name()
            ))),
        }
    }

    /// Delegate a task to this peer with at-least-once delivery.
    ///
    /// The wire write is fire-and-forget (Intendant's `/ws` control
    /// plane echoes no request id), so delivery is resolved
    /// application-level: every send of this delegation carries one
    /// `delegation_id` (the caller's `client_correlation_id` when
    /// supplied, freshly minted otherwise), and a receiving daemon
    /// that *dispatches* the task answers with a correlated
    /// [`PeerEvent::TaskReceipt`] naming its real local session
    /// identity. This method waits (bounded) for that receipt:
    ///
    /// - **Receipt arrives** → `confirmed: true`, `task_id` is the
    ///   peer's real session id. "Accepted by the peer."
    /// - **Connection drops before the receipt** → wait for the
    ///   actor's reconnect and re-send the SAME delegation id, up to
    ///   [`MAX_DELEGATION_SENDS`] writes within
    ///   [`DELEGATION_OVERALL_DEADLINE`]. The receiver dedups by
    ///   delegation id (a duplicate re-acks with the original session
    ///   instead of starting a second task), so re-sending is safe.
    /// - **Connection stays up but no receipt within
    ///   [`DELEGATION_RECEIPT_GRACE`]** → the old-receiver signature
    ///   (pre-receipt builds never ack): return `confirmed: false`
    ///   with the transport's synthetic task id — today's
    ///   fire-and-forget semantics, clearly marked. Deliberately no
    ///   re-send in this case: the frame was read, and an old
    ///   receiver would start a duplicate task.
    ///
    /// Receipts carry no authority — the receiving peer's IAM gates
    /// the StartTask exactly as before; the receipt only reports what
    /// the receiver already decided to run.
    pub async fn delegate_task(&self, task: PeerTask) -> Result<TaskDelegation, PeerError> {
        if !self.features().task_delegation {
            return Err(PeerError::UnsupportedCapability("task_delegation".into()));
        }
        let delegation_id = task
            .client_correlation_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("dg-{}", uuid::Uuid::new_v4().simple()));
        let task = PeerTask {
            client_correlation_id: Some(delegation_id.clone()),
            ..task
        };

        let mut receipts = self.inner.receipts.clone();
        let mut connection = self.inner.connection.clone();
        let deadline = tokio::time::Instant::now() + DELEGATION_OVERALL_DEADLINE;
        let mut fallback_task_id: Option<TaskId> = None;
        let mut last_send_error: Option<PeerError> = None;
        let mut sends: u32 = 0;

        loop {
            // A receipt may already be ledgered: the caller reused a
            // correlation id an earlier call got acked under, or the
            // ack landed while we waited out a reconnect below.
            if let Some(task_id) = receipts.borrow().get(&delegation_id).cloned() {
                return Ok(TaskDelegation {
                    task_id,
                    delegation_id,
                    confirmed: true,
                    sends,
                });
            }
            if sends >= MAX_DELEGATION_SENDS || tokio::time::Instant::now() >= deadline {
                break;
            }

            // Mark the connection watch as seen BEFORE the send: any
            // state transition after this point — even a fast
            // drop→reconnect round-trip back to Connected — wakes the
            // grace select below, so an unstable link can never
            // masquerade as the stable-but-silent old-peer signature.
            let _ = connection.borrow_and_update();
            sends += 1;
            match self.exec(PeerOp::DelegateTask { task: task.clone() }).await {
                Ok(PeerOpAck::TaskId(id)) => fallback_task_id = Some(id),
                Ok(other) => {
                    return Err(PeerError::Transport(format!(
                        "expected TaskId ack, got {}",
                        other.name()
                    )))
                }
                Err(PeerError::NotConnected) => {
                    // Actor is mid-reconnect (sends fail fast there) or
                    // gone. Nothing was written, so this doesn't spend
                    // a send; wait bounded for a reconnect and retry.
                    sends -= 1;
                    if !wait_for_connected(&mut connection, deadline).await {
                        break;
                    }
                    continue;
                }
                Err(e @ PeerError::Transport(_)) => {
                    // Failed write: nothing reached the wire (the
                    // socket usually died under us). It still burns
                    // the send so a deterministic failure (e.g.
                    // serialization) can't spin until the deadline;
                    // retry after the link settles.
                    last_send_error = Some(e);
                    if !wait_for_connected(&mut connection, deadline).await {
                        break;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }

            // Frame written. Bounded wait for: the correlated receipt,
            // any connection-state transition (link instability ⇒ the
            // frame may have died unread ⇒ re-send), or grace elapsing
            // on a stable link (old receiver ⇒ fire-and-forget).
            match wait_receipt_grace(&mut receipts, &mut connection, &delegation_id).await {
                GraceOutcome::Confirmed(task_id) => {
                    return Ok(TaskDelegation {
                        task_id,
                        delegation_id,
                        confirmed: true,
                        sends,
                    });
                }
                GraceOutcome::GraceElapsed => {
                    let task_id = fallback_task_id
                        .take()
                        .expect("a send preceded every grace wait");
                    return Ok(TaskDelegation {
                        task_id,
                        delegation_id,
                        confirmed: false,
                        sends,
                    });
                }
                GraceOutcome::LinkUnstable => {
                    if !wait_for_connected(&mut connection, deadline).await {
                        break;
                    }
                    continue;
                }
                GraceOutcome::ActorGone => break,
            }
        }

        // Send budget / deadline exhausted (or the actor exited)
        // without an ack. If at least one frame was written, report it
        // as unconfirmed fire-and-forget rather than erroring — the
        // task may well be running on the peer.
        match fallback_task_id {
            Some(task_id) => Ok(TaskDelegation {
                task_id,
                delegation_id,
                confirmed: false,
                sends,
            }),
            None => Err(last_send_error.unwrap_or(PeerError::NotConnected)),
        }
    }

    #[allow(dead_code)]
    pub async fn cancel_task(&self, task: &TaskId) -> Result<(), PeerError> {
        if !self.features().task_cancel {
            return Err(PeerError::UnsupportedCapability("task_cancel".into()));
        }
        match self.exec(PeerOp::CancelTask { task: task.clone() }).await? {
            PeerOpAck::Ok => Ok(()),
            other => Err(PeerError::Transport(format!(
                "expected Ok ack, got {}",
                other.name()
            ))),
        }
    }

    #[allow(dead_code)]
    pub async fn query_task(&self, task: &TaskId) -> Result<TaskUpdate, PeerError> {
        if !self.features().task_query {
            return Err(PeerError::UnsupportedCapability("task_query".into()));
        }
        match self
            .exec(PeerOp::QueryTaskStatus { task: task.clone() })
            .await?
        {
            PeerOpAck::TaskStatus(u) => Ok(u),
            other => Err(PeerError::Transport(format!(
                "expected TaskStatus ack, got {}",
                other.name()
            ))),
        }
    }

    #[allow(dead_code)]
    pub async fn invoke(
        &self,
        capability: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, PeerError> {
        if !self.features().invoke_capability {
            return Err(PeerError::UnsupportedCapability("invoke_capability".into()));
        }
        match self
            .exec(PeerOp::InvokeCapability {
                name: capability.to_string(),
                args,
            })
            .await?
        {
            PeerOpAck::Value(v) => Ok(v),
            other => Err(PeerError::Transport(format!(
                "expected Value ack, got {}",
                other.name()
            ))),
        }
    }

    pub async fn resolve_approval(
        &self,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), PeerError> {
        if !self.features().resolve_approval {
            return Err(PeerError::UnsupportedCapability("resolve_approval".into()));
        }
        match self
            .exec(PeerOp::ResolveApproval {
                request_id: request_id.to_string(),
                decision,
            })
            .await?
        {
            PeerOpAck::Ok => Ok(()),
            other => Err(PeerError::Transport(format!(
                "expected Ok ack, got {}",
                other.name()
            ))),
        }
    }

    /// Forward a session-lifecycle `ControlMsg` to this peer
    /// (host-scoped session actions: interrupt, resume, rename,
    /// stop/restart, follow-up, approvals, …). Fire-and-forget like
    /// approvals — outcomes come back on the event stream. The peer
    /// authorizes the message per-action against the profile it
    /// granted this daemon; this method carries no authority of its
    /// own. Callers must pre-filter through
    /// `dashboard_control::peer_session_control_allowed` so the
    /// Settings/credentials/access planes stay closed to peer routing
    /// with an honest local error instead of a remote deny.
    pub async fn session_control(
        &self,
        message: crate::event::ControlMsg,
    ) -> Result<(), PeerError> {
        if !self.features().session_control {
            return Err(PeerError::UnsupportedCapability("session_control".into()));
        }
        match self
            .exec(PeerOp::SessionControl {
                message: Box::new(message),
            })
            .await?
        {
            PeerOpAck::Ok => Ok(()),
            other => Err(PeerError::Transport(format!(
                "expected Ok ack, got {}",
                other.name()
            ))),
        }
    }

    /// Send one leg of a WebRTC signaling exchange to this peer.
    /// Returns immediately on dispatch; the peer's response (Answer,
    /// trickled IceCandidates) flows back asynchronously through the
    /// per-peer event stream as [`PeerEvent::WebRtcSignal`].
    pub async fn webrtc_signal(
        &self,
        display_id: u32,
        session_id: WebRtcSessionId,
        signal: WebRtcSignal,
    ) -> Result<(), PeerError> {
        if !self.features().webrtc_signal {
            return Err(PeerError::UnsupportedCapability("webrtc_signal".into()));
        }
        match self
            .exec(PeerOp::WebRtcSignal {
                display_id,
                session_id,
                signal,
            })
            .await?
        {
            PeerOpAck::Ok => Ok(()),
            other => Err(PeerError::Transport(format!(
                "expected Ok ack, got {}",
                other.name()
            ))),
        }
    }

    /// Send one leg of a direct browser-to-peer file-transfer WebRTC signaling
    /// exchange to this peer. The peer's answer and trickled ICE candidates
    /// flow back asynchronously as PeerEvent::PeerFileTransferSignal.
    pub async fn peer_file_transfer_signal(
        &self,
        session_id: WebRtcSessionId,
        signal: WebRtcSignal,
    ) -> Result<(), PeerError> {
        if !self.features().file_transfer_signal {
            return Err(PeerError::UnsupportedCapability(
                "peer_file_transfer_signal".into(),
            ));
        }
        match self
            .exec(PeerOp::PeerFileTransferSignal { session_id, signal })
            .await?
        {
            PeerOpAck::Ok => Ok(()),
            other => Err(PeerError::Transport(format!(
                "expected Ok ack, got {}",
                other.name()
            ))),
        }
    }

    /// Send one leg of a direct browser-to-peer dashboard-control WebRTC
    /// signaling exchange to this peer. The peer's answer and trickled ICE
    /// candidates flow back asynchronously as PeerEvent::PeerDashboardControlSignal.
    pub async fn peer_dashboard_control_signal(
        &self,
        session_id: WebRtcSessionId,
        signal: WebRtcSignal,
    ) -> Result<(), PeerError> {
        if !self.features().dashboard_control_signal {
            return Err(PeerError::UnsupportedCapability(
                "peer_dashboard_control_signal".into(),
            ));
        }
        match self
            .exec(PeerOp::PeerDashboardControlSignal { session_id, signal })
            .await?
        {
            PeerOpAck::Ok => Ok(()),
            other => Err(PeerError::Transport(format!(
                "expected Ok ack, got {}",
                other.name()
            ))),
        }
    }

    /// Submit this daemon's signed observation of the peer's hosted fleet
    /// certificate over the already-authenticated peer transport.
    pub async fn submit_certificate_witness(
        &self,
        report: crate::access::hosted_control::HostedCertificateWitnessReport,
    ) -> Result<(), PeerError> {
        if !self.features().certificate_witness {
            return Err(PeerError::UnsupportedCapability(
                "hosted_certificate_witness".into(),
            ));
        }
        match self
            .exec(PeerOp::HostedCertificateWitness { report })
            .await?
        {
            PeerOpAck::Ok => Ok(()),
            other => Err(PeerError::Transport(format!(
                "expected Ok ack, got {}",
                other.name()
            ))),
        }
    }

    /// Request explicit disconnect. Awaits until the actor has
    /// transitioned to [`ConnectionState::Disconnected`] so callers
    /// know the transport is actually torn down when this returns.
    pub async fn disconnect(&self) -> Result<(), PeerError> {
        // Fire the command; mapping SendError to NotConnected is
        // correct — if the actor is already gone, the effect we want
        // (disconnected) has already happened.
        if self
            .inner
            .commands
            .send(PeerCommand::Disconnect)
            .await
            .is_err()
        {
            return Ok(());
        }
        let mut rx = self.inner.connection.clone();
        loop {
            if matches!(*rx.borrow(), ConnectionState::Disconnected) {
                return Ok(());
            }
            if rx.changed().await.is_err() {
                // Sender dropped → actor is gone → effectively disconnected.
                return Ok(());
            }
        }
    }

    // ---- Internal exec helper ----

    /// Send a command to the actor and await the response.
    ///
    /// Uses `.send().await`, not `try_send`, so load pressure from a
    /// slow actor propagates naturally to the caller as wait time
    /// rather than spurious `NotConnected` errors. `NotConnected` is
    /// only returned when the command channel is actually closed
    /// (actor has exited).
    async fn exec(&self, op: PeerOp) -> Result<PeerOpAck, PeerError> {
        let (tx, rx) = oneshot::channel();
        self.inner
            .commands
            .send(PeerCommand::Send {
                op: Box::new(op),
                responder: tx,
            })
            .await
            .map_err(|_| PeerError::NotConnected)?;
        rx.await.map_err(|_| PeerError::NotConnected)?
    }
}

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

/// Serializable snapshot of one peer's externally-visible state.
///
/// Built from a [`PeerHandle`] via [`PeerHandle::snapshot`]. Used by:
/// - `GET /api/peers` as the canonical list payload the dashboard reads
///   at startup and after add/remove operations.
/// - Dashboard push events emitted by [`crate::peer::registry::PeerRegistry`]
///   so the browser updates rows in-place without re-fetching the full
///   list.
///
/// `Deserialize` is derived only because `OutboundEvent` round-trips
/// through serde and embeds this type — local Rust code constructs
/// snapshots from a handle, never from JSON. The dashboard deserializes
/// at the JS layer.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PeerSnapshot {
    pub id: String,
    pub label: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    pub connection_state: ConnectionState,
    pub status: PeerStatus,
    /// Native Intendant WebSocket URL from the peer's card, if any.
    /// The browser uses this to open a secondary WASM connection for
    /// live event streaming (the `/api/peers` payload is a state
    /// snapshot; live per-peer events still flow through the WASM path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
    /// Capability list serialized to opaque JSON values so the dashboard
    /// renders badges without the snapshot type having to re-derive
    /// the full Capability schema. Each element matches the wire format
    /// of [`crate::peer::card::Capability`] (`{kind: "computer-use"}` for
    /// built-in variants, `{kind: "custom", name: "..."}` for `Custom`).
    pub capabilities: Vec<serde_json::Value>,
    /// Operator-supplied URL the browser uses to reach this peer's
    /// HTTP port for WebRTC ICE-TCP. Decoupled from `ws_url` (the
    /// primary-side via URL) so browsers on a different network
    /// position from the primary can still form a TCP ICE pair. When
    /// `None`, the dashboard falls back to `ws_url` — identical to
    /// the slice 3a.2 behavior.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_tcp_via_url: Option<String>,
    /// The peer's sessions as folded from its live event stream
    /// (newest first; see [`crate::peer::SessionInfo`]). Seeds the
    /// dashboard's per-host session view at load/refetch; live
    /// `session_updated` events keep it fresh in between. Empty when
    /// the connection is down or nothing has been observed yet —
    /// `serde(default)` keeps older producers parseable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SessionInfo>,
    /// The peer's available displays as folded from its live event
    /// stream (ascending display id; see
    /// [`crate::peer::PeerDisplayInfo`]). Seeds the dashboard's
    /// per-host display affordances at load/refetch; live
    /// `display_ready` / `display_lost` events keep it fresh in
    /// between. Same connection-scoped semantics as `sessions` —
    /// `serde(default)` keeps older producers parseable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<PeerDisplayInfo>,
    /// The peer's live shared-view state as folded from its
    /// `shared_view` events (see [`PeerSharedViewInfo`]):
    /// its agent's current "look here" announcement, if any. Seeds the
    /// dashboard's peer shared-view banner at load/refetch; live
    /// `shared_view` events keep it fresh in between. Connection-
    /// scoped like `displays`, with no reconnect replay — `None` after
    /// a link drop until the peer agent's next shared-view action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_view: Option<PeerSharedViewInfo>,
    /// The connected transport candidate (URL + reachability class).
    /// `None` while disconnected. The dashboard derives
    /// media/datachannel availability from `link.transport_class` —
    /// never from the peer row merely existing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<PeerLinkInfo>,
    /// The grant the peer advertised for this daemon's identity on the
    /// current connection (profile + derived operation permission
    /// ids). `None` = unknown (older peer, or disconnected) — the
    /// dashboard treats unknown as "act and report the outcome", not
    /// as denial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<PeerGrantInfo>,
    /// The peer-side enrollment gate blocking this daemon's connects,
    /// when one is pending (see [`PeerPairingInfo`] — OpenClaw Gateway
    /// pairing is the canonical producer). The dashboard renders it as
    /// a "pairing pending" pill carrying the request id the operator
    /// approves on the peer's side (`openclaw devices approve <id>`).
    /// `None` = no known gate. Survives disconnects (it explains the
    /// failing reconnect loop); cleared by the next successful
    /// connect. `serde(default)` keeps older producers parseable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PeerPairingInfo>,
}

// ---------------------------------------------------------------------------
// Spawn
// ---------------------------------------------------------------------------

/// Spawn a new peer actor task and return the public handle.
///
/// `build_transport` is called exactly once with the sender side of
/// the transport→actor event channel, and must return a boxed
/// transport that pushes [`PeerEvent`]s to that sender. Typical use:
///
/// ```ignore
/// let handle = spawn_peer(
///     peer_id, initial_card, via_urls, browser_tcp_via_url,
///     label_override, certificate_witness_vantage, credentials, log_sink,
///     |events_tx| Box::new(IntendantWsTransport::with_credentials(url, events_tx, crate::loopback_token::test_transport_credentials())),
/// );
/// ```
///
/// `initial_card` is the "last known card" — typically whatever was
/// fetched at discovery time from the peer's
/// `/.well-known/agent-card.json`, with any operator overrides
/// (via_urls, pinned fingerprints) already applied by the caller.
/// The actor overwrites it with the card returned from
/// `transport.connect()` as soon as the first handshake completes,
/// applying `via_urls` to the fresh card so the operator's override
/// persists across reconnects.
///
/// `via_urls` is the same list the caller passed through
/// [`crate::peer::PeerRegistry::add_peer_with_credentials`] — stored
/// on the actor and re-applied to every card it publishes. Empty
/// means "no override; trust what the peer advertises."
///
/// `browser_tcp_via_url` is operator-supplied metadata for the
/// dashboard: the URL the **browser** uses to reach this peer's
/// HTTP port for WebRTC ICE-TCP. Orthogonal to `via_urls` (which
/// governs how the primary reaches the peer's /ws). Stored on
/// [`PeerHandle`] and surfaced via
/// [`PeerSnapshot::browser_tcp_via_url`]; the dashboard reads it
/// back and sends it as the `advertise_tcp_via_url` hint in the
/// federated WebRTC offer. `None` falls back to `ws_url` — slice
/// 3a.2 behavior.
///
/// `label_override` is operator-supplied display text for this peer. The actor
/// reapplies it to every refreshed Agent Card so reconnects cannot revert the
/// row to the peer's self-advertised label.
///
/// `credentials` is the same auth bundle the caller feeds into
/// `build_transport` — retained on the handle (see
/// [`PeerHandle::transport_credentials`]) so gateway HTTP calls made
/// outside the transport reuse the identical identity and pins.
#[allow(clippy::too_many_arguments)]
pub fn spawn_peer<F>(
    id: PeerId,
    initial_card: AgentCard,
    via_urls: Vec<String>,
    browser_tcp_via_url: Option<String>,
    label_override: Option<String>,
    certificate_witness_vantage: crate::peer::PeerWitnessVantage,
    credentials: TransportCredentials,
    log_sink: mpsc::Sender<EnqueuedPeerEvent>,
    build_transport: F,
) -> PeerHandle
where
    F: FnOnce(mpsc::Sender<PeerEvent>) -> Box<dyn PeerTransport>,
{
    let (events_in_tx, events_in_rx) = mpsc::channel::<PeerEvent>(EVENTS_CAPACITY);
    let (events_out_tx, _) = broadcast::channel::<PeerEvent>(BROADCAST_CAPACITY);
    let (commands_tx, commands_rx) = mpsc::channel::<PeerCommand>(COMMANDS_CAPACITY);
    let (connection_tx, connection_rx) = watch::channel(ConnectionState::Initializing);
    let (status_tx, status_rx) = watch::channel(PeerStatus::Idle);
    let (card_tx, card_rx) = watch::channel(Arc::new(initial_card));
    let (sessions_tx, sessions_rx) = watch::channel(Arc::new(Vec::new()));
    let (displays_tx, displays_rx) = watch::channel(Arc::new(Vec::new()));
    let (shared_view_tx, shared_view_rx) = watch::channel(None);
    let (receipts_tx, receipts_rx) = watch::channel(Arc::new(HashMap::new()));
    let (link_tx, link_rx) = watch::channel(None);
    let (grant_tx, grant_rx) = watch::channel(None);
    let (pairing_tx, pairing_rx) = watch::channel(None);

    let transport = build_transport(events_in_tx);
    let features = transport.features();

    let actor = crate::peer::actor::PeerActor {
        peer_id: id.clone(),
        transport,
        commands_rx,
        events_in_rx,
        events_out_tx: events_out_tx.clone(),
        log_sink,
        connection_tx,
        status_tx,
        card_tx,
        sessions_tx,
        sessions: std::collections::BTreeMap::new(),
        displays_tx,
        displays: std::collections::BTreeMap::new(),
        shared_view_tx,
        shared_view: None,
        link_tx,
        grant_tx,
        pairing_tx,
        receipts_tx,
        receipts: HashMap::new(),
        receipt_order: std::collections::VecDeque::new(),
        pending_partials: HashMap::new(),
        pending_partial_order: std::collections::VecDeque::new(),
        seq: 0,
        via_urls,
        label_override,
    };

    tokio::spawn(actor.run());

    PeerHandle {
        inner: Arc::new(PeerHandleInner {
            id,
            features,
            connection: connection_rx,
            status: status_rx,
            card: card_rx,
            sessions: sessions_rx,
            displays: displays_rx,
            shared_view: shared_view_rx,
            link: link_rx,
            grant: grant_rx,
            pairing: pairing_rx,
            receipts: receipts_rx,
            commands: commands_tx,
            events: events_out_tx,
            browser_tcp_via_url,
            certificate_witness_vantage,
            credentials,
        }),
    }
}
