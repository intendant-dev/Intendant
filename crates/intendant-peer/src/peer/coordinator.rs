//! Capability-based task routing across federated peers.
//!
//! The coordinator sits above [`PeerRegistry`] and [`PeerHandle`]:
//! it takes a [`TaskRequest`] with required capabilities, selects
//! an eligible peer from the registry, and dispatches through
//! [`PeerHandle::delegate_task`]. The peer selection is the only
//! decision this module makes — everything else (transport
//! encoding, actor lifecycle, reconnect) is handled by the layers
//! below.
//!
//! ## Selection strategy (phase 1)
//!
//! First eligible peer in lexicographic `PeerId` order. Eligible
//! means:
//!
//! 1. `ConnectionState::Connected` — a peer in `Reconnecting` or
//!    `Disconnected` is not a viable target even if its card
//!    advertises the right capabilities.
//! 2. Every capability in `TaskRequest::required_capabilities` is
//!    present in the peer's `AgentCard::capabilities`.
//!
//! The lexicographic tie-break is deterministic given the same
//! registry state, which matters for idempotent retry logic
//! (retrying the same request without changing the peer set
//! routes to the same peer). A round-robin or weighted strategy
//! is a phase-2 extension — swap the sort + first-pick with a
//! pluggable `RoutingStrategy` trait when the need arises.

use crate::peer::card::Capability;
use crate::peer::event::TaskId;
use crate::peer::handle::{ConnectionState, PeerHandle};
use crate::peer::id::PeerId;
use crate::peer::registry::PeerRegistry;
use crate::peer::traits::PeerTask;
use crate::peer::PeerError;
use std::fmt;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A task delegation request with routing metadata.
///
/// `required_capabilities` tells the coordinator what the
/// executing peer must be able to do; `task` is the wire-level
/// payload the winning peer receives via its transport's
/// `PeerTransport::send(DelegateTask { task })`.
#[derive(Debug)]
pub struct TaskRequest {
    pub required_capabilities: Vec<Capability>,
    pub task: PeerTask,
}

/// The result of a successfully routed task.
#[derive(Debug)]
pub struct RoutedTask {
    /// Which peer was selected.
    pub peer_id: PeerId,
    /// The peer's task identity: its real session id when `confirmed`,
    /// the transport's synthetic marker otherwise.
    pub task_id: TaskId,
    /// Whether the peer acknowledged acceptance with a delivery
    /// receipt (see `PeerHandle::delegate_task`).
    pub confirmed: bool,
    /// The delegation's dedup/correlation id — pass it back as
    /// `client_correlation_id` to retry idempotently.
    pub delegation_id: String,
}

/// Errors from the coordinator's routing logic.
#[derive(Debug)]
pub enum CoordinatorError {
    /// No connected peer matches the required capabilities.
    NoRoute {
        required: Vec<Capability>,
        /// Peers that were in the registry but didn't qualify
        /// (for diagnostics — the caller can see *why* no route
        /// was found: wrong capabilities? all disconnected?).
        considered: Vec<PeerId>,
    },
    /// A peer was selected but the delegation failed at the
    /// transport layer.
    DelegationFailed { peer: PeerId, error: PeerError },
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRoute {
                required,
                considered,
            } => {
                write!(
                    f,
                    "no route: required capabilities {:?}, considered {} peer(s)",
                    required,
                    considered.len()
                )
            }
            Self::DelegationFailed { peer, error } => {
                write!(f, "delegation to {} failed: {}", peer, error)
            }
        }
    }
}

impl std::error::Error for CoordinatorError {}

// ---------------------------------------------------------------------------
// Coordinator
// ---------------------------------------------------------------------------

/// Capability-based task router.
///
/// Cheaply cloneable (holds a `PeerRegistry` clone which is
/// `Arc`-backed internally). Thread the same coordinator into
/// the agent loop, MCP handlers, and the dashboard API so they
/// all route through the same registry state.
#[derive(Clone)]
pub struct Coordinator {
    registry: PeerRegistry,
}

impl Coordinator {
    pub fn new(registry: PeerRegistry) -> Self {
        Self { registry }
    }

    /// Route a task to an eligible peer.
    ///
    /// See the [module docs](self) for the selection strategy.
    /// Returns [`RoutedTask`] on success, [`CoordinatorError`] on
    /// failure. The caller is responsible for retry / fallback
    /// policy — the coordinator makes a single attempt at the
    /// first matching peer and does not internally retry against
    /// alternatives.
    pub async fn route_task(&self, request: TaskRequest) -> Result<RoutedTask, CoordinatorError> {
        let handles = self.registry.list();

        let mut eligible: Vec<&PeerHandle> = handles
            .iter()
            .filter(|h| matches!(h.connection_state(), ConnectionState::Connected))
            .filter(|h| {
                let card = h.card_snapshot();
                request
                    .required_capabilities
                    .iter()
                    .all(|req| card.capabilities.contains(req))
            })
            .collect();

        if eligible.is_empty() {
            return Err(CoordinatorError::NoRoute {
                required: request.required_capabilities,
                considered: handles.iter().map(|h| h.id().clone()).collect(),
            });
        }

        // Stable tie-break: lexicographic order by PeerId string.
        eligible.sort_by(|a, b| a.id().as_str().cmp(b.id().as_str()));
        let winner = eligible[0];
        let peer_id = winner.id().clone();

        match winner.delegate_task(request.task).await {
            Ok(delegation) => Ok(RoutedTask {
                peer_id,
                task_id: delegation.task_id,
                confirmed: delegation.confirmed,
                delegation_id: delegation.delegation_id,
            }),
            Err(error) => Err(CoordinatorError::DelegationFailed {
                peer: peer_id,
                error,
            }),
        }
    }

    /// Convenience: list peers that are connected and have all
    /// the given capabilities. Useful for UI that wants to show
    /// "which peers could handle this task?" without actually
    /// dispatching.
    pub fn eligible_peers(&self, required: &[Capability]) -> Vec<PeerHandle> {
        self.registry
            .list()
            .into_iter()
            .filter(|h| matches!(h.connection_state(), ConnectionState::Connected))
            .filter(|h| {
                let card = h.card_snapshot();
                required.iter().all(|req| card.capabilities.contains(req))
            })
            .collect()
    }
}
