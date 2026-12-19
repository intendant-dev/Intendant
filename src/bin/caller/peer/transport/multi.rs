//! Multi-transport wrapper: walks a list of candidate transports and
//! uses the first one whose `connect()` succeeds.
//!
//! Why this exists: an Agent Card may advertise several reachable
//! addresses for the same peer (LAN IP, Tailscale tailnet IP,
//! port-forwarded WAN URL, etc.) in preference order. The connecting
//! daemon should probe them in order and use the first that works,
//! instead of requiring the operator to know which URL is reachable
//! from where. See `web_gateway::resolve_advertise_urls` for the
//! advertise side and `peer/registry::pick_supported_transports` for
//! how the candidate list is filtered before reaching this wrapper.
//!
//! ## Connect behavior
//!
//! `connect()` walks `candidates` in card order, attempting each
//! one's `connect()` until one succeeds. The successful candidate
//! becomes the active transport; subsequent `send()` and
//! `disconnect()` calls delegate to it. If all candidates fail, the
//! error from the *last* attempt is returned and earlier errors are
//! logged at warning level so the operator can see why each path
//! failed.
//!
//! ## Re-probe on reconnect
//!
//! Every call to `connect()` (including the actor's reconnect path
//! after a transport drop) re-walks the full list from the top. This
//! is intentional — if a more-preferred path comes back online while
//! we were running on a fallback, the next reconnect picks it up.
//! The cost is small because failing transports fail fast (connect
//! timeout is short and there is no per-transport retry at this
//! layer; the actor handles retries).
//!
//! ## Capability reporting
//!
//! Before any candidate has connected, `features()` returns the
//! union of all candidates' features — assume the best case until
//! we know which path will win, so coordinator-level capability
//! checks don't prematurely reject ops a candidate could support
//! once it connects. After connect, it returns the active
//! transport's actual features.
//!
//! ## Lifecycle
//!
//! All candidates are constructed up front (each gets its own clone
//! of the per-peer events sender). Only the active candidate is
//! connected at any given time; non-active ones sit idle and emit
//! nothing. `disconnect` asks the active one to disconnect and
//! clears `active`, so the next `connect()` starts fresh from the
//! top of the list.

use crate::peer::card::{AgentCard, TransportSpec};
use crate::peer::traits::{PeerOp, PeerOpAck, PeerTransport, TransportFeatures};
use crate::peer::PeerError;
use async_trait::async_trait;

pub struct MultiTransport {
    candidates: Vec<Box<dyn PeerTransport>>,
    /// Index into `candidates` of the currently-connected candidate.
    /// `None` before the first successful connect or after `disconnect`.
    active: Option<usize>,
}

impl MultiTransport {
    /// Construct from a non-empty list of candidate transports. List
    /// order is preference order — the first successful `connect()`
    /// wins and becomes the active transport for the next
    /// connect→disconnect cycle.
    pub fn new(candidates: Vec<Box<dyn PeerTransport>>) -> Self {
        debug_assert!(
            !candidates.is_empty(),
            "MultiTransport requires at least one candidate"
        );
        Self {
            candidates,
            active: None,
        }
    }

    /// Index of the currently-active candidate, if any. Exposed for
    /// tests; production code should use [`PeerTransport::is_connected`].
    #[cfg(test)]
    pub(crate) fn active_index(&self) -> Option<usize> {
        self.active
    }
}

#[async_trait]
impl PeerTransport for MultiTransport {
    fn spec(&self) -> &TransportSpec {
        // Active when connected, first candidate's spec otherwise.
        // Both are stable enough for log/UI use; the field's main
        // consumer is the actor's reconnect logging.
        let i = self.active.unwrap_or(0);
        self.candidates[i].spec()
    }

    fn features(&self) -> TransportFeatures {
        match self.active {
            Some(i) => self.candidates[i].features(),
            None => union_features(&self.candidates),
        }
    }

    async fn connect(&mut self) -> Result<AgentCard, PeerError> {
        let mut last_error: Option<PeerError> = None;
        for (i, candidate) in self.candidates.iter_mut().enumerate() {
            match candidate.connect().await {
                Ok(card) => {
                    self.active = Some(i);
                    return Ok(card);
                }
                Err(e) => {
                    eprintln!(
                        "multi-transport: candidate {i} ({:?}) connect failed: {e}",
                        candidate.spec()
                    );
                    last_error = Some(e);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            PeerError::Transport("multi-transport: no candidates available".into())
        }))
    }

    async fn disconnect(&mut self) -> Result<(), PeerError> {
        let result = match self.active {
            Some(i) => self.candidates[i].disconnect().await,
            None => Ok(()),
        };
        self.active = None;
        result
    }

    fn is_connected(&self) -> bool {
        match self.active {
            Some(i) => self.candidates[i].is_connected(),
            None => false,
        }
    }

    async fn send(&mut self, op: PeerOp) -> Result<PeerOpAck, PeerError> {
        match self.active {
            Some(i) => self.candidates[i].send(op).await,
            None => Err(PeerError::NotConnected),
        }
    }

    async fn keepalive(&mut self) -> Result<(), PeerError> {
        match self.active {
            Some(i) => self.candidates[i].keepalive().await,
            // No live connection to keep alive; the actor is between
            // connects and the reconnect walk owns liveness there.
            None => Ok(()),
        }
    }
}

/// Union of all candidates' features. Used by `MultiTransport::features`
/// before any candidate has connected — reports the most permissive
/// view so coordinator-level capability checks don't reject ops that
/// *could* be supported once a candidate actually connects.
fn union_features(candidates: &[Box<dyn PeerTransport>]) -> TransportFeatures {
    let mut u = TransportFeatures::default();
    for c in candidates {
        let f = c.features();
        u.bidirectional |= f.bidirectional;
        u.streaming_events |= f.streaming_events;
        u.send_message |= f.send_message;
        u.task_delegation |= f.task_delegation;
        u.task_cancel |= f.task_cancel;
        u.task_query |= f.task_query;
        u.invoke_capability |= f.invoke_capability;
        u.resolve_approval |= f.resolve_approval;
        u.webrtc_signal |= f.webrtc_signal;
        u.file_transfer_signal |= f.file_transfer_signal;
        u.dashboard_control_signal |= f.dashboard_control_signal;
        u.certificate_witness |= f.certificate_witness;
        u.session_control |= f.session_control;
    }
    u
}
