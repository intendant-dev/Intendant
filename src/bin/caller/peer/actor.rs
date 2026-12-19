//! The per-peer actor task.
//!
//! Owns the [`PeerTransport`] by value, runs the
//! connect → main-loop → reconnect state machine, and fans inbound
//! events out to:
//!
//! 1. The durable `log_sink` (bounded mpsc → session log writer).
//!    Must not drop; if the sink is slow, the actor pauses draining
//!    the transport, which transitively backpressures the wire.
//! 2. The broadcast `events_out_tx` (lossy; slow UI subscribers skip).
//!
//! The order matters: durable first, broadcast second. If the log is
//! stuck, the actor is stuck, and the transport is stuck — never the
//! other way around.
//!
//! Reconnect policy: indefinite, exponential backoff with jitter,
//! reset on every successful connect. No command buffering while
//! disconnected — commands pulled off the queue during reconnecting
//! states would be ambiguous (is the user expecting them to apply to
//! the old connection or the new one?). During reconnect the actor drains
//! the command channel only to let `Disconnect` short-circuit the backoff;
//! `Send` commands fail fast with `NotConnected` so callers choose their
//! own retry policy.

use crate::peer::card::AgentCard;
use crate::peer::event::{
    MessageContent, MessageId, MessageRole, PeerDisplayInfo, PeerEvent, PeerPairingInfo,
    PeerSharedViewInfo, PeerStatus, SessionInfo, TaggedPeerEvent, TaskId,
};
use crate::peer::handle::{ConnectionState, PeerCommand, PeerGrantInfo, PeerLinkInfo};
use crate::peer::id::PeerId;
use crate::peer::log_writer::EnqueuedPeerEvent;
use crate::peer::traits::PeerTransport;
use crate::peer::upcast::{MAX_TRACKED_PEER_DISPLAYS, MAX_TRACKED_PEER_SESSIONS};
use crate::peer::PeerError;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};

/// Bound on the delegation-receipt ledger (see [`PeerActor::receipts`]).
/// Receipts are only needed while a `PeerHandle::delegate_task` call is
/// awaiting one (seconds), so a small FIFO window is generous; the bound
/// exists so a chatty or hostile peer can't grow the map without limit.
pub(crate) const MAX_TRACKED_TASK_RECEIPTS: usize = 64;

/// In-flight streaming messages whose partial text is folded for the
/// disconnect salvage record (see `PeerActor::pending_partials`). At the
/// cap the OLDEST fold is silently evicted — salvage records exist for
/// disconnect/abort only, so a healthy connection streaming a 9th
/// concurrent message must never mint one (the evicted message merely
/// loses crash-salvage coverage; its final is unaffected).
pub(crate) const MAX_PENDING_PARTIAL_MESSAGES: usize = 8;

/// Per-fold byte cap on LENGTH: the fold keeps the TAIL of the
/// accumulated text (the most recent output is the valuable part of an
/// interrupted reply), trimming down to half the cap so trims amortize.
/// Buffer capacity is bounded at ~2× this figure (String doubling from
/// at most cap, with an advisory shrink as the safety valve), so the
/// whole fold structure holds ~[`MAX_PENDING_PARTIAL_MESSAGES`] × 512 KiB
/// of heap per peer worst case.
pub(crate) const MAX_PENDING_PARTIAL_TEXT_BYTES: usize = 256 * 1024;

// ---------------------------------------------------------------------------
// Backoff
// ---------------------------------------------------------------------------

const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Exponential backoff with deterministic jitter, capped at
/// [`MAX_BACKOFF`]. Resets to [`INITIAL_BACKOFF`] on every successful
/// connect — a long-running session that survives multiple transient
/// blips doesn't get stuck at a 30-second delay.
struct Backoff {
    current: Duration,
    attempt: u32,
    /// Per-actor jitter phase. Deriving jitter from the attempt counter
    /// alone put every peer actor on an identical schedule — after a
    /// network blip the whole fleet reconnected in lockstep (thundering
    /// herd). Seeding by peer identity keeps jitter deterministic per
    /// actor (tests stay reproducible) while decorrelating actors.
    seed: u32,
}

impl Backoff {
    fn new(seed: u32) -> Self {
        Self {
            current: INITIAL_BACKOFF,
            attempt: 0,
            seed,
        }
    }

    fn reset(&mut self) {
        self.current = INITIAL_BACKOFF;
        self.attempt = 0;
    }

    /// Return the next delay and advance internal state. Jitter is
    /// deterministic (derived from the attempt counter and the actor's
    /// seed) so tests are reproducible; a real rng can be swapped in
    /// later without changing the shape.
    fn next_delay(&mut self) -> Duration {
        let base_ms = self.current.as_millis() as i64;
        // ±20% jitter, stepping through 40 positions based on attempt,
        // phase-shifted per actor.
        let jitter_bps = ((self.attempt as i64 * 137) + self.seed as i64) % 40 - 20;
        let jittered_ms = (base_ms * (100 + jitter_bps) / 100).max(0) as u64;
        self.current = (self.current * 2).min(MAX_BACKOFF);
        self.attempt = self.attempt.saturating_add(1);
        Duration::from_millis(jittered_ms)
    }
}

/// One in-flight streaming message's accumulated partial text (see
/// `PeerActor::pending_partials`).
pub(crate) struct PendingPartialMessage {
    role: MessageRole,
    /// Whether the first chunk was a `Reasoning` part — the salvage
    /// record keeps the kind the stream started with.
    reasoning: bool,
    text: String,
}

/// Stable per-actor jitter seed from the peer id (FNV-1a over the bytes).
fn backoff_seed(peer_id: &PeerId) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in peer_id.0.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

// ---------------------------------------------------------------------------
// Keepalive
// ---------------------------------------------------------------------------

/// Dialer-originated keepalive cadence for the peer control link. The
/// Connect relay tears down splices idle for
/// [`crate::relay_tunnel::SPLICE_IDLE`] (120 s, enforced on both relay
/// sides), so without traffic an idle relayed federation link dies by
/// construction; on direct links, half-open detection is otherwise
/// TCP-timeout-only. One wire ping per jittered ~30 s keeps both alive.
/// Pinned by `keepalive_cadence_is_pinned_comfortably_under_relay_idle`:
/// base + max jitter must stay at or under half the relay idle window.
const KEEPALIVE_BASE: Duration = Duration::from_secs(30);
/// Upper bound on the deterministic per-tick jitter added to
/// [`KEEPALIVE_BASE`], decorrelating peer actors like the backoff jitter.
const KEEPALIVE_JITTER_MAX: Duration = Duration::from_secs(5);

/// Next keepalive delay: base plus deterministic jitter in
/// `[0, KEEPALIVE_JITTER_MAX]`, stepped per tick and phase-shifted per
/// actor — the same reproducible-jitter approach as [`Backoff`].
fn keepalive_delay(seed: u32, tick: u32) -> Duration {
    let span_ms = KEEPALIVE_JITTER_MAX.as_millis() as u64 + 1;
    let jitter_ms = u64::from(tick)
        .wrapping_mul(137)
        .wrapping_add(u64::from(seed))
        % span_ms;
    KEEPALIVE_BASE + Duration::from_millis(jitter_ms)
}

// ---------------------------------------------------------------------------
// The actor
// ---------------------------------------------------------------------------

pub(crate) struct PeerActor {
    pub peer_id: PeerId,
    pub transport: Box<dyn PeerTransport>,
    pub commands_rx: mpsc::Receiver<PeerCommand>,
    pub events_in_rx: mpsc::Receiver<PeerEvent>,
    pub events_out_tx: broadcast::Sender<PeerEvent>,
    pub log_sink: mpsc::Sender<EnqueuedPeerEvent>,
    pub connection_tx: watch::Sender<ConnectionState>,
    pub status_tx: watch::Sender<PeerStatus>,
    pub card_tx: watch::Sender<Arc<AgentCard>>,
    /// Published view of the peer's sessions, folded from the
    /// `SessionStarted` / `SessionUpdated` / `SessionEnded` stream the
    /// transport emits. Cleared on disconnect — the stream is
    /// connection-scoped (a fresh connection re-learns live sessions
    /// from their next events), so carrying entries across a reconnect
    /// would leave ghosts if the peer restarted meanwhile.
    pub sessions_tx: watch::Sender<Arc<Vec<SessionInfo>>>,
    /// Fold backing `sessions_tx`, keyed by session id.
    pub sessions: BTreeMap<String, SessionInfo>,
    /// Published view of the peer's available displays, folded from the
    /// `DisplayReady` / `DisplayLost` stream. Connection-scoped like
    /// `sessions_tx` — cleared on disconnect; the peer's gateway replays
    /// `display_ready` for every live display on reconnect, so the view
    /// re-converges without carrying ghosts across a peer restart.
    pub displays_tx: watch::Sender<Arc<Vec<PeerDisplayInfo>>>,
    /// Fold backing `displays_tx`, keyed by display id.
    pub displays: BTreeMap<u32, PeerDisplayInfo>,
    /// Published view of the peer's live shared-view state, folded
    /// from the `SharedView` stream with the same last-event-wins
    /// semantics the peer's own dashboards apply (`hide` retires,
    /// `focus_clear` strips the annotation). Connection-scoped like
    /// `displays_tx` — cleared on disconnect; there is no reconnect
    /// replay for shared views, so the state resurfaces on the peer
    /// agent's next shared-view action.
    pub shared_view_tx: watch::Sender<Option<PeerSharedViewInfo>>,
    /// Fold backing `shared_view_tx`.
    pub shared_view: Option<PeerSharedViewInfo>,
    /// Published view of the connected transport candidate (URL +
    /// reachability class), recorded after every successful connect
    /// and cleared while disconnected. `MultiTransport` re-walks
    /// candidates each reconnect, so the value can change across the
    /// link's lifetime.
    pub link_tx: watch::Sender<Option<PeerLinkInfo>>,
    /// Published view of the grant the peer advertised for this
    /// daemon's identity, folded from [`PeerEvent::GrantAdvertised`].
    /// Connection-scoped like `sessions_tx` — cleared on disconnect;
    /// re-advertised by the peer on every connect.
    pub grant_tx: watch::Sender<Option<PeerGrantInfo>>,
    /// Published view of the peer-side enrollment gate, folded from
    /// [`PeerEvent::PairingStateChanged`] (OpenClaw pairing is the
    /// canonical producer). Deliberately NOT connection-scoped — the
    /// state exists to explain failed connect attempts, so it survives
    /// disconnects and clears on the next successful connect (or an
    /// explicit `pending: None` from the transport).
    pub pairing_tx: watch::Sender<Option<PeerPairingInfo>>,
    /// Published delegation-receipt ledger, folded from
    /// [`PeerEvent::TaskReceipt`]: delegation id → the peer's local
    /// identity for the accepted task. `PeerHandle::delegate_task`
    /// awaits an entry here (via `watch::Receiver::wait_for`) to
    /// resolve at-least-once delivery. Deliberately NOT cleared on
    /// disconnect, unlike `sessions_tx`/`displays_tx`: a receipt is a
    /// one-shot correlation fact, not connection-scoped live state —
    /// clearing would lose an ack that raced the disconnect and force
    /// a redundant (though harmless, deduped) re-send. Bounded by
    /// [`MAX_TRACKED_TASK_RECEIPTS`], oldest-inserted evicted.
    pub receipts_tx: watch::Sender<Arc<HashMap<String, TaskId>>>,
    /// Fold backing `receipts_tx`, keyed by delegation id.
    pub receipts: HashMap<String, TaskId>,
    /// Insertion order for `receipts` eviction.
    pub receipt_order: VecDeque<String>,
    /// Accumulated text of in-flight streaming messages (partials are
    /// elided from the durable log; the fold preserves an interrupted
    /// reply). A final for the same id clears its fold; on disconnect
    /// every remaining fold lands in the log as ONE coalesced record
    /// still marked `partial: true` — in the durable log that marker
    /// appears ONLY on these interruption salvage records. Bounded by
    /// [`MAX_PENDING_PARTIAL_MESSAGES`] (oldest evicted, never salvaged)
    /// and [`MAX_PENDING_PARTIAL_TEXT_BYTES`] per fold (tail kept).
    pub pending_partials: HashMap<MessageId, PendingPartialMessage>,
    /// Insertion order for `pending_partials` eviction and deterministic
    /// flush order (the `receipt_order` pattern).
    pub pending_partial_order: VecDeque<MessageId>,
    pub seq: u64,
    /// Operator's via-URL override, preserved across card refreshes.
    ///
    /// The transport calls `fetch_agent_card()` on every connect and
    /// returns a fresh card — which, without intervention, wipes the
    /// via-override the registry applied to the card's transports at
    /// peer-add time. Storing it here lets the actor re-apply the
    /// override to every card it publishes to the watch channel,
    /// preserving operator intent across reconnects.
    ///
    /// Empty `Vec` means "no override" — the fresh card's transports
    /// stand as-is. Non-empty means "replace the card's transports
    /// with exactly this list of `IntendantWs` URLs, in this order."
    /// Identical semantics to how the registry applies it at
    /// [`crate::peer::PeerRegistry::add_peer_with_credentials`].
    pub via_urls: Vec<String>,
    /// Optional operator display-label override, preserved across card
    /// refreshes just like `via_urls`.
    pub label_override: Option<String>,
}

impl PeerActor {
    /// Re-apply operator overrides to a fresh card.
    /// Called every place we receive a card from outside (transport
    /// `connect()` return value, inbound `PeerEvent::Connected`) so
    /// overrides persist across reconnects instead of getting
    /// wiped on the first successful handshake.
    fn apply_operator_overrides(&self, card: &mut AgentCard) {
        if let Some(label) = &self.label_override {
            card.label = label.clone();
        }
        if !self.via_urls.is_empty() {
            card.transports = self
                .via_urls
                .iter()
                .map(|url| crate::peer::card::TransportSpec::IntendantWs {
                    url: url.clone(),
                    relay: false,
                })
                .collect();
        }
    }
}

impl PeerActor {
    pub async fn run(mut self) {
        let mut backoff = Backoff::new(backoff_seed(&self.peer_id));

        loop {
            // ---- Attempt connect ----
            let _ = self.connection_tx.send(ConnectionState::Connecting);
            match self.transport.connect().await {
                Ok(mut new_card) => {
                    backoff.reset();
                    // Re-apply the operator's via-URL override so it
                    // persists across the fresh card the transport
                    // just fetched. Without this, the first successful
                    // connect wipes via_urls and PeerSnapshot.ws_url
                    // reverts to the peer's self-advertised URL —
                    // which is often unreachable from the browser in
                    // NAT / tunnel / overlay topologies.
                    self.apply_operator_overrides(&mut new_card);
                    let card_arc = Arc::new(new_card.clone());
                    let _ = self.card_tx.send(card_arc);
                    // Record which candidate won this connect. Post-
                    // connect, `MultiTransport::spec()` returns the
                    // active candidate's spec (not the preferred one),
                    // so this is the live link — the one fact the
                    // dashboard's reachability honesty derives from.
                    let _ = self
                        .link_tx
                        .send(PeerLinkInfo::from_spec(self.transport.spec()));
                    // A successful connect proves any enrollment gate
                    // (OpenClaw pairing) has been passed — clear the
                    // pending-pairing fold so the dashboard stops
                    // telling the operator to approve it.
                    self.pairing_tx.send_if_modified(|pending| {
                        let had = pending.is_some();
                        *pending = None;
                        had
                    });
                    let _ = self.connection_tx.send(ConnectionState::Connected);
                    let _ = self.status_tx.send(PeerStatus::Idle);
                    self.emit_event(PeerEvent::Connected { card: new_card })
                        .await;

                    // ---- Main loop: exits on StreamEnded or Disconnect ----
                    match self.main_loop().await {
                        MainLoopExit::Disconnect => {
                            let _ = self.connection_tx.send(ConnectionState::Disconnecting);
                            let _ = self.transport.disconnect().await;
                            let _ = self.link_tx.send(None);
                            let _ = self.connection_tx.send(ConnectionState::Disconnected);
                            self.emit_event(PeerEvent::Disconnected {
                                reason: "explicit disconnect".to_string(),
                            })
                            .await;
                            return;
                        }
                        MainLoopExit::StreamEnded => {
                            // Transition from Connected → (briefly Reconnecting).
                            // Emit Disconnected so observers see the transition
                            // on the event stream, in addition to the state
                            // change on connection_state.
                            self.emit_event(PeerEvent::Disconnected {
                                reason: "transport stream ended".to_string(),
                            })
                            .await;
                        }
                    }
                }
                Err(_e) => {
                    // Initial connect failed. We deliberately do NOT emit a
                    // PeerEvent::Disconnected here: observers can see the
                    // connect attempt via ConnectionState::Connecting →
                    // ConnectionState::Reconnecting, and emitting Disconnected
                    // on every failed retry would spam the log.
                }
            }

            // ---- Reconnect window ----
            //
            // During the backoff sleep we also drain the command
            // channel, for two reasons:
            //
            // 1. PeerCommand::Disconnect must short-circuit the
            //    sleep. Without this, `PeerHandle::disconnect` and
            //    `PeerRegistry::remove_peer` would block until the
            //    backoff timer elapsed (up to 30s) — or forever
            //    across multiple reconnect attempts if the remote
            //    stays down. The explicit-shutdown path transitions
            //    connection_state to Disconnected and exits cleanly.
            //
            // 2. PeerCommand::Send arriving during reconnect must
            //    fail fast with NotConnected instead of queueing.
            //    Queueing means the caller's command would apply to
            //    the *next* connection once the peer comes back,
            //    which is almost never what they want — fresh
            //    sessions have different state, stale commands hit
            //    wrong contexts, approvals race with newly-arrived
            //    requests. Fast-failing lets callers decide their
            //    retry policy explicitly.
            let attempt = backoff.attempt;
            let _ = self
                .connection_tx
                .send(ConnectionState::Reconnecting { attempt });
            let delay = backoff.next_delay();
            let sleep = tokio::time::sleep(delay);
            tokio::pin!(sleep);
            // Transports may emit events from *failed* connect attempts
            // — the OpenClaw transport reports its pairing gate
            // (`PeerEvent::PairingStateChanged`) before `connect()`
            // returns the error. Drain and fold those during the
            // backoff too; otherwise they'd sit queued (invisible to
            // the dashboard) until the first successful connect, which
            // for a pairing-gated peer is exactly the moment they stop
            // mattering. `events_open` guards the branch after the
            // channel closes so a dropped sender can't busy-loop the
            // select.
            let mut events_open = true;
            let cancelled = loop {
                tokio::select! {
                    _ = &mut sleep => break false,
                    maybe_cmd = self.commands_rx.recv() => {
                        match maybe_cmd {
                            Some(PeerCommand::Disconnect) => {
                                break true;
                            }
                            Some(PeerCommand::Send { responder, .. }) => {
                                let _ = responder.send(Err(PeerError::NotConnected));
                            }
                            None => {
                                // All handles dropped — shut down.
                                break true;
                            }
                        }
                    }
                    maybe_event = self.events_in_rx.recv(), if events_open => {
                        match maybe_event {
                            Some(event) => self.handle_event(event).await,
                            None => events_open = false,
                        }
                    }
                }
            };
            if cancelled {
                let _ = self.connection_tx.send(ConnectionState::Disconnecting);
                let _ = self.connection_tx.send(ConnectionState::Disconnected);
                self.emit_event(PeerEvent::Disconnected {
                    reason: "disconnected during reconnect".to_string(),
                })
                .await;
                return;
            }
        }
    }

    /// Main command/event pump while the transport is connected.
    ///
    /// Exits with `StreamEnded` on either:
    ///
    /// 1. `events_in_rx.recv()` returns `None` — all senders
    ///    dropped. This happens during explicit disconnect when
    ///    the transport drops its `events_tx`.
    /// 2. `PeerEvent::Disconnected` arrives on the stream —
    ///    emitted by the transport's drain task when the
    ///    underlying connection closes while the transport struct
    ///    still holds its `events_tx` clone (the normal wire-lost
    ///    case). We still fan the event out to observers before
    ///    exiting so the log and broadcast see the disconnect
    ///    narrative, then trip `StreamEnded` so the outer run
    ///    loop transitions to Reconnecting.
    async fn main_loop(&mut self) -> MainLoopExit {
        // Dialer-originated liveness (see the keepalive constants above).
        // The deadline is absolute, so serving events or commands does
        // not defer the next ping — a receive-active link still writes
        // bytes inside the relay's idle window.
        let keepalive_seed = backoff_seed(&self.peer_id);
        let mut keepalive_tick: u32 = 0;
        let mut keepalive_at =
            tokio::time::Instant::now() + keepalive_delay(keepalive_seed, keepalive_tick);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(keepalive_at) => {
                    if self.transport.keepalive().await.is_err() {
                        // The wire refused a ping: the connection is
                        // unusable. Same exit as a drain-task disconnect —
                        // the run loop emits Disconnected and walks the
                        // reconnect backoff.
                        return MainLoopExit::StreamEnded;
                    }
                    keepalive_tick = keepalive_tick.wrapping_add(1);
                    keepalive_at = tokio::time::Instant::now()
                        + keepalive_delay(keepalive_seed, keepalive_tick);
                }
                maybe_event = self.events_in_rx.recv() => {
                    match maybe_event {
                        Some(event) => {
                            let is_disconnect =
                                matches!(event, PeerEvent::Disconnected { .. });
                            self.handle_event(event).await;
                            if is_disconnect {
                                return MainLoopExit::StreamEnded;
                            }
                        }
                        None => return MainLoopExit::StreamEnded,
                    }
                }
                maybe_cmd = self.commands_rx.recv() => {
                    match maybe_cmd {
                        Some(PeerCommand::Send { op, responder }) => {
                            let result = self.transport.send(*op).await;
                            let _ = responder.send(result);
                        }
                        Some(PeerCommand::Disconnect) => {
                            return MainLoopExit::Disconnect;
                        }
                        None => {
                            // All PeerHandle clones dropped — no one can
                            // ever send another command. Treat as explicit
                            // disconnect to clean up gracefully.
                            return MainLoopExit::Disconnect;
                        }
                    }
                }
            }
        }
    }

    async fn handle_event(&mut self, event: PeerEvent) {
        // Update snapshots from inbound events so handle reads stay
        // consistent with the most recent peer-reported state.
        match &event {
            PeerEvent::StatusChanged { status } => {
                let _ = self.status_tx.send(*status);
            }
            PeerEvent::Connected { card } => {
                // Same operator override preservation as the transport-connect
                // path above. Inbound Connected events happen when a peer
                // re-announces itself mid-session.
                let mut patched = card.clone();
                self.apply_operator_overrides(&mut patched);
                let _ = self.card_tx.send(Arc::new(patched));
                // Same pairing-clear as the transport-connect path: a
                // live (re-)announce proves the enrollment gate is open.
                self.pairing_tx.send_if_modified(|pending| {
                    let had = pending.is_some();
                    *pending = None;
                    had
                });
            }
            PeerEvent::SessionStarted { session } | PeerEvent::SessionUpdated { session } => {
                self.sessions
                    .insert(session.session_id.clone(), session.clone());
                // Same bound as the upcaster fold — defense in depth for
                // transports that construct SessionUpdated directly.
                while self.sessions.len() > MAX_TRACKED_PEER_SESSIONS {
                    let oldest = self
                        .sessions
                        .iter()
                        .min_by(|a, b| a.1.started_at.cmp(&b.1.started_at))
                        .map(|(id, _)| id.clone());
                    match oldest {
                        Some(id) => {
                            self.sessions.remove(&id);
                        }
                        None => break,
                    }
                }
                self.publish_sessions();
            }
            PeerEvent::SessionEnded { session_id, .. } => {
                if self.sessions.remove(session_id).is_some() {
                    self.publish_sessions();
                }
            }
            PeerEvent::DisplayReady { display } => {
                // Same bound as the upcaster fold — defense in depth for
                // transports that construct DisplayReady directly. New
                // ids are refused at the cap; existing ids keep updating.
                if self.displays.contains_key(&display.display_id)
                    || self.displays.len() < MAX_TRACKED_PEER_DISPLAYS
                {
                    self.displays.insert(display.display_id, display.clone());
                    self.publish_displays();
                }
            }
            PeerEvent::DisplayLost { display_id, .. } => {
                if self.displays.remove(display_id).is_some() {
                    self.publish_displays();
                }
            }
            PeerEvent::SharedView {
                session_id,
                action,
                display_target,
                display_id,
                reason,
                region,
                note,
            } => match action.as_str() {
                "hide" => {
                    if self.shared_view.take().is_some() {
                        self.publish_shared_view();
                    }
                }
                "focus_clear" => {
                    // Mirror the dashboard: the annotation clears but the
                    // view stays shown; a focus-only action demotes to
                    // plain "show" so the label stays honest.
                    let mut changed = false;
                    if let Some(view) = self.shared_view.as_mut() {
                        view.region = None;
                        view.note = None;
                        if view.action == "focus" {
                            view.action = "show".to_string();
                        }
                        changed = true;
                    }
                    if changed {
                        self.publish_shared_view();
                    }
                }
                _ => {
                    self.shared_view = Some(PeerSharedViewInfo {
                        action: action.clone(),
                        display_id: *display_id,
                        display_target: display_target.clone(),
                        reason: reason.clone(),
                        note: note.clone(),
                        session_id: session_id.clone(),
                        region: region.clone(),
                    });
                    self.publish_shared_view();
                }
            },
            PeerEvent::TaskReceipt {
                delegation_id,
                task,
            } => {
                // Re-acks for an already-recorded id (receiver-side
                // dedup answering a re-send) update in place without
                // burning an eviction slot.
                if self.receipts.contains_key(delegation_id) {
                    self.receipts.insert(delegation_id.clone(), task.clone());
                } else {
                    while self.receipt_order.len() >= MAX_TRACKED_TASK_RECEIPTS {
                        if let Some(evicted) = self.receipt_order.pop_front() {
                            self.receipts.remove(&evicted);
                        } else {
                            break;
                        }
                    }
                    self.receipt_order.push_back(delegation_id.clone());
                    self.receipts.insert(delegation_id.clone(), task.clone());
                }
                let _ = self.receipts_tx.send(Arc::new(self.receipts.clone()));
            }
            PeerEvent::Message {
                id,
                role,
                content,
                partial,
            } => {
                if *partial {
                    self.fold_pending_partial(id, *role, content);
                } else {
                    // The final carries the complete text; the fold is
                    // no longer needed for salvage.
                    if self.pending_partials.remove(id).is_some() {
                        self.pending_partial_order.retain(|held| held != id);
                    }
                }
            }
            PeerEvent::GrantAdvertised {
                profile,
                operations,
            } => {
                let _ = self.grant_tx.send(Some(PeerGrantInfo {
                    profile: profile.clone(),
                    operations: operations.clone(),
                }));
            }
            PeerEvent::PairingStateChanged { pending } => {
                // `send_if_modified` so a transport re-reporting the
                // same pending request on every retry (the normal
                // pairing-gated reconnect loop) doesn't push a
                // redundant PeerStateChanged snapshot per attempt.
                self.pairing_tx.send_if_modified(|state| {
                    if state == pending {
                        false
                    } else {
                        state.clone_from(pending);
                        true
                    }
                });
            }
            PeerEvent::Disconnected { .. } => {
                if !self.sessions.is_empty() {
                    self.sessions.clear();
                    self.publish_sessions();
                }
                if !self.displays.is_empty() {
                    self.displays.clear();
                    self.publish_displays();
                }
                if self.shared_view.take().is_some() {
                    self.publish_shared_view();
                }
                // Link + grant are connection-scoped like the folds
                // above: the next connect re-records the winning
                // candidate, and the peer re-advertises its grant.
                // `pairing_tx` is deliberately NOT cleared here — a
                // pending enrollment gate is what *explains* the
                // disconnected/reconnecting loop, so it must outlive
                // the failed attempts (cleared on successful connect).
                self.link_tx.send_if_modified(|link| {
                    let had = link.is_some();
                    *link = None;
                    had
                });
                self.grant_tx.send_if_modified(|grant| {
                    let had = grant.is_some();
                    *grant = None;
                    had
                });
                // Interrupted replies: land each accumulated fold as one
                // coalesced durable record before the Disconnected event
                // itself is logged.
                self.flush_pending_partials_to_log().await;
            }
            _ => {}
        }
        self.emit_event(event).await;
    }

    /// Fold one streaming chunk into the per-message salvage accumulator.
    /// Non-text chunks (images, parts, unknown) don't fold — they don't
    /// stream as deltas.
    ///
    /// Bounds: at [`MAX_PENDING_PARTIAL_MESSAGES`] concurrent folds the
    /// OLDEST is evicted WITHOUT a salvage record (salvage is for
    /// disconnect/abort only — a healthy 9th stream must not mint one;
    /// the evicted message loses crash-salvage coverage, its final is
    /// unaffected). Each fold keeps at most
    /// [`MAX_PENDING_PARTIAL_TEXT_BYTES`] — the TAIL, because the most
    /// recent text is the valuable part of an interrupted reply.
    fn fold_pending_partial(
        &mut self,
        id: &MessageId,
        role: MessageRole,
        content: &MessageContent,
    ) {
        let (delta, reasoning) = match content {
            MessageContent::Text { text } => (text.as_str(), false),
            MessageContent::Reasoning { text } => (text.as_str(), true),
            _ => return,
        };
        if !self.pending_partials.contains_key(id) {
            while self.pending_partials.len() >= MAX_PENDING_PARTIAL_MESSAGES {
                match self.pending_partial_order.pop_front() {
                    Some(oldest) => {
                        self.pending_partials.remove(&oldest);
                    }
                    None => break,
                }
            }
            self.pending_partial_order.push_back(id.clone());
        }
        let entry =
            self.pending_partials
                .entry(id.clone())
                .or_insert_with(|| PendingPartialMessage {
                    role,
                    reasoning,
                    text: String::new(),
                });
        // Trim BEFORE appending so the length never overshoots the cap,
        // and trim down to HALF the cap so the front-shift amortizes to
        // one move per ~128 KiB of streamed text instead of one per
        // delta at the boundary.
        if entry.text.len().saturating_add(delta.len()) > MAX_PENDING_PARTIAL_TEXT_BYTES {
            if delta.len() >= MAX_PENDING_PARTIAL_TEXT_BYTES {
                // The delta alone exceeds the cap: keep only its tail.
                entry.text.clear();
                let tail_start = delta.len() - MAX_PENDING_PARTIAL_TEXT_BYTES;
                let cut = (tail_start..=delta.len())
                    .find(|index| delta.is_char_boundary(*index))
                    .unwrap_or(delta.len());
                entry.text.push_str(&delta[cut..]);
            } else {
                let keep = (MAX_PENDING_PARTIAL_TEXT_BYTES / 2).saturating_sub(delta.len());
                let excess = entry.text.len().saturating_sub(keep);
                let cut = (excess..=entry.text.len())
                    .find(|index| entry.text.is_char_boundary(*index))
                    .unwrap_or(entry.text.len());
                entry.text.drain(..cut);
                entry.text.push_str(delta);
            }
        } else {
            entry.text.push_str(delta);
        }
        // The length invariant (≤ cap) bounds the buffer's growth at
        // ~2× cap (String doubling from at most cap). `shrink_to` is
        // advisory, so it stays a rare safety valve rather than a
        // per-delta call — the earlier per-delta drain+shrink thrashed
        // ~256 KiB of moves on every chunk at the boundary.
        if entry.text.capacity() > 2 * MAX_PENDING_PARTIAL_TEXT_BYTES {
            entry.text.shrink_to(MAX_PENDING_PARTIAL_TEXT_BYTES);
        }
    }

    /// Write every accumulated fold to the DURABLE log as one coalesced
    /// `partial: true` record (the live broadcast already carried the
    /// deltas). Preserves the pre-elision durability property — an
    /// interrupted reply's text survives — at one record instead of N.
    async fn flush_pending_partials_to_log(&mut self) {
        let mut pending = std::mem::take(&mut self.pending_partials);
        let order = std::mem::take(&mut self.pending_partial_order);
        let ordered = order
            .into_iter()
            .filter_map(|id| pending.remove(&id).map(|fold| (id, fold)));
        for (id, fold) in ordered {
            if fold.text.is_empty() {
                continue;
            }
            let content = if fold.reasoning {
                MessageContent::Reasoning { text: fold.text }
            } else {
                MessageContent::Text { text: fold.text }
            };
            self.seq = self.seq.saturating_add(1);
            let tagged = TaggedPeerEvent {
                peer: self.peer_id.clone(),
                payload: PeerEvent::Message {
                    id,
                    role: fold.role,
                    content,
                    partial: true,
                },
                seq: self.seq,
            };
            let _ = self.log_sink.send(tagged.into()).await;
        }
    }

    /// Publish the current sessions fold, newest first (matching how
    /// renderers list them; `started_at` is RFC3339 so string order is
    /// chronological).
    fn publish_sessions(&mut self) {
        let mut sessions: Vec<SessionInfo> = self.sessions.values().cloned().collect();
        sessions.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        let _ = self.sessions_tx.send(Arc::new(sessions));
    }

    /// Publish the current displays fold, ascending display id (the
    /// BTreeMap order — stable for pickers and chips).
    fn publish_displays(&mut self) {
        let displays: Vec<PeerDisplayInfo> = self.displays.values().cloned().collect();
        let _ = self.displays_tx.send(Arc::new(displays));
    }

    /// Publish the current shared-view fold.
    fn publish_shared_view(&mut self) {
        let _ = self.shared_view_tx.send(self.shared_view.clone());
    }

    /// Durable-first fan-out: await on the log sink (must not drop),
    /// then broadcast (lossy, slow subscribers skip).
    ///
    /// Streaming `Message { partial: true }` deltas stay off the durable
    /// log: the final message carries the complete text, so logging every
    /// delta stored the streamed output twice and made `peers.jsonl` grow
    /// at model-streaming rate (≤25 Hz per busy peer session) instead of
    /// the "few hundred events per minute" its writer was sized for. Live
    /// consumers still get every partial via the broadcast. Elided
    /// partials still advance `seq`, so a gap in the log's sequence marks
    /// exactly where deltas were skipped. An INTERRUPTED reply is not
    /// lost: `pending_partials` folds the deltas and lands one coalesced
    /// `partial: true` record at disconnect.
    async fn emit_event(&mut self, event: PeerEvent) {
        self.seq = self.seq.saturating_add(1);
        if !matches!(&event, PeerEvent::Message { partial: true, .. }) {
            let tagged = TaggedPeerEvent {
                peer: self.peer_id.clone(),
                payload: event.clone(),
                seq: self.seq,
            };
            // Durable sink: await. If closed, the log writer is gone
            // (process shutdown) and we drop silently.
            let _ = self.log_sink.send(tagged.into()).await;
        }
        // Broadcast: non-blocking. Err means no subscribers — that's
        // fine, we still wrote to the durable sink.
        let _ = self.events_out_tx.send(event);
    }
}

enum MainLoopExit {
    Disconnect,
    StreamEnded,
}
