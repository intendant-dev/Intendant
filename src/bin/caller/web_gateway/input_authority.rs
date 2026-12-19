//! Display input authority: the holder state machine, grant/release
//! application for local, dashboard-control, and federated websockets,
//! federated authority subscribers, federated authority continuity
//! across subscription churn, and bootstrap snapshots.

use super::*;
use std::time::{Duration, Instant};

/// Identity of who currently holds input authority for one display.
///
/// Three provenance kinds, with explicit identity per kind so the
/// arbitration / gate / cleanup paths can match on the source of the
/// hold without resorting to string-shape inference:
///
/// - **`LocalWs`**: holder is a WebSocket connection on this gateway.
///   Carries the WS connection id (identity) plus the connection's
///   `direct_tx` for the local-only `display_input_authority_revoked`
///   confirmation that fires when this holder is preempted by another
///   grant. Federated holders do NOT get a direct revoke — federated
///   state always flows through the personalized authority-state
///   broadcast on each federated WebRtcPeer's `display_input_authority`
///   data channel.
///
/// - **`FederatedWebRtc`**: holder is a federated `PeerDisplayConnection`
///   on a peer primary. Identified by `(federation_connection_id,
///   session_id)`. `federation_connection_id` is the gateway-WS
///   `connection_id` of the federation transport (one per primary's
///   federation client); `session_id` distinguishes multiple
///   `PeerDisplayConnection` tabs from the same primary. Field name
///   spelled out so it's not confused with the local-browser
///   `LocalWs::connection_id`.
///
///   The design doc originally specified `peer_id: PeerId`, but the
///   stable federation `PeerId` isn't carried in the
///   `ControlMsg::WebRtcSignal` wire format — it's implicit in which
///   `/ws` connection delivered the message. F-1.3b uses the federation
///   WS `connection_id` as the holder identity instead; it's
///   authenticated by the federation WS connection, unique per
///   primary's federation transport, and already covered by WS-close
///   cleanup. `connection_id` changes across federation WS reconnect
///   (a stable `PeerId` would survive); WS-close cleanup releases any
///   held authority on each disconnect, so the trade-off is a UX
///   nicety, not correctness. See
///   `docs/design-federated-input-authority.md` for the full note.
///
/// - **`DashboardControl`**: holder is one daemon-scoped dashboard
///   control DataChannel session. It has no WS `direct_tx`; state
///   changes are personalized and pushed through the control tunnel's
///   event stream.
///
/// The map is `HashMap<u32, DisplayInputHolder>` — no `Option`, no
/// wrapper struct. Entry absence = unclaimed; that's the pre-phase-5
/// backwards-compat state where every connection's input flowed
/// through (now: only the holder's input flows through; everyone
/// else's is dropped at the gate, federated input is dropped
/// unconditionally until F-2 lights up the federated input gate).
#[derive(Clone, Debug)]
pub(crate) enum DisplayInputHolder {
    LocalWs {
        connection_id: String,
        /// Outbound channel for sending this WS connection's
        /// `display_input_authority_revoked` confirmation when a
        /// later grant preempts this holder. Local-only — the
        /// federated path uses the personalized authority-state
        /// broadcast for the same notification.
        direct_tx: mpsc::UnboundedSender<String>,
    },
    FederatedWebRtc {
        federation_connection_id: String,
        session_id: String,
    },
    DashboardControl {
        session_id: String,
    },
}

impl DisplayInputHolder {
    /// True iff this holder is `LocalWs` with the given `connection_id`.
    /// Used by local gate / personalization sites; deliberately returns
    /// false for `FederatedWebRtc` rather than panicking, so a future
    /// caller that mistakenly passes a connection id from the federated
    /// side gets a silent drop rather than mis-authorization.
    pub(crate) fn matches_local_ws(&self, connection_id: &str) -> bool {
        match self {
            Self::LocalWs {
                connection_id: c, ..
            } => c == connection_id,
            Self::FederatedWebRtc { .. } | Self::DashboardControl { .. } => false,
        }
    }

    /// True iff this holder is `FederatedWebRtc` with the given
    /// `(federation_connection_id, session_id)` pair. Used by the
    /// federated input gate (in F-2) and the federated close-cleanup
    /// path.
    pub(crate) fn matches_federated(
        &self,
        federation_connection_id: &str,
        session_id: &str,
    ) -> bool {
        match self {
            Self::FederatedWebRtc {
                federation_connection_id: c,
                session_id: s,
            } => c == federation_connection_id && s == session_id,
            Self::LocalWs { .. } | Self::DashboardControl { .. } => false,
        }
    }

    /// True iff this holder is a daemon-scoped dashboard control
    /// session with the given `session_id`.
    pub(crate) fn matches_dashboard_control(&self, session_id: &str) -> bool {
        match self {
            Self::DashboardControl { session_id: s } => s == session_id,
            Self::LocalWs { .. } | Self::FederatedWebRtc { .. } => false,
        }
    }

    /// True iff `self` and `other` identify the same holder
    /// (provenance + identity). Used by release / preempt sites where
    /// we need to compare the requesting holder against the current
    /// one without unwrapping the variant manually. Deliberately
    /// ignores `direct_tx` (which isn't equality-comparable and isn't
    /// part of identity — it's a notification handle that can change
    /// if the same WS connection rebuilds its outbound queue).
    ///
    /// Distinct from a `PartialEq` impl on purpose: spelled-out method
    /// at call sites makes intent explicit and prevents accidental
    /// equality-comparison pitfalls in collections / `.contains()` /
    /// pattern guards.
    ///
    /// Grant installation uses this contract to make a repeated request by
    /// the current holder idempotent: the notification handle may refresh,
    /// but the authority epoch must not advance and break an in-flight drag.
    pub(crate) fn same_identity(&self, other: &DisplayInputHolder) -> bool {
        match (self, other) {
            (
                Self::LocalWs {
                    connection_id: a, ..
                },
                Self::LocalWs {
                    connection_id: b, ..
                },
            ) => a == b,
            (
                Self::FederatedWebRtc {
                    federation_connection_id: ca,
                    session_id: sa,
                },
                Self::FederatedWebRtc {
                    federation_connection_id: cb,
                    session_id: sb,
                },
            ) => ca == cb && sa == sb,
            (
                Self::DashboardControl { session_id: a },
                Self::DashboardControl { session_id: b },
            ) => a == b,
            _ => false,
        }
    }
}

/// Holder map and its monotonic identity-transition revision, owned by one
/// gateway. Identity changes advance `revision` while holding the write lock;
/// same-identity re-grants may refresh a notification handle without changing
/// the epoch. Queued input snapshots the revision at admission and rechecks it
/// at injection. Keeping both in one object prevents fast A -> B -> A handoffs
/// from resurrecting stale events without coupling independent gateways or
/// parallel tests.
///
/// `federated_continuity` rides in the same object because its records are
/// minted and consumed under the holder write lock (see
/// [`apply_lifecycle_release_input_authority_federated`] /
/// [`apply_resume_input_authority_federated`]) — a successor subscription
/// must never observe "holder removed but no continuity record yet".
pub(crate) struct DisplayInputAuthority {
    holders: StdRwLock<HashMap<u32, DisplayInputHolder>>,
    revisions: Mutex<HashMap<u32, Arc<AtomicU64>>>,
    federated_continuity: FederatedAuthorityContinuity,
}

impl Default for DisplayInputAuthority {
    fn default() -> Self {
        Self {
            holders: StdRwLock::new(HashMap::new()),
            revisions: Mutex::new(HashMap::new()),
            federated_continuity: FederatedAuthorityContinuity::default(),
        }
    }
}

impl DisplayInputAuthority {
    pub(crate) fn read(
        &self,
    ) -> std::sync::LockResult<std::sync::RwLockReadGuard<'_, HashMap<u32, DisplayInputHolder>>>
    {
        self.holders.read()
    }

    pub(crate) fn write(
        &self,
    ) -> std::sync::LockResult<std::sync::RwLockWriteGuard<'_, HashMap<u32, DisplayInputHolder>>>
    {
        self.holders.write()
    }

    pub(crate) fn revision(&self, display_id: u32) -> Arc<AtomicU64> {
        Arc::clone(
            self.revisions
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .entry(display_id)
                .or_insert_with(|| Arc::new(AtomicU64::new(0))),
        )
    }

    fn bump_revision(&self, display_id: u32) -> u64 {
        self.revision(display_id)
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
    }

    /// Install a holder and return `(prior, revision)`. Repeating a grant for
    /// the same provenance + identity replaces the stored value (refreshing a
    /// local WS notification sender) but deliberately preserves the revision;
    /// only a real authority handoff starts a new input epoch.
    fn install_holder(
        &self,
        display_id: u32,
        new_holder: DisplayInputHolder,
    ) -> (Option<DisplayInputHolder>, u64) {
        let mut holders = self.write().unwrap_or_else(|error| error.into_inner());
        self.install_holder_locked(&mut holders, display_id, new_holder)
    }

    /// Core of [`Self::install_holder`] for callers that already hold the
    /// holder write lock (the resume path gates and installs under one
    /// guard so a concurrent user grant cannot interleave).
    ///
    /// An identity-changing install also breaks any pending federated
    /// continuity window for the display: a fresh arbitration (user click,
    /// dashboard-control grant, another federated tab) supersedes an
    /// interrupted hold, so a later automatic resume must not yank the
    /// display back once that newer holder releases. Same-identity
    /// refreshes leave the window untouched (no arbitration happened).
    fn install_holder_locked(
        &self,
        holders: &mut HashMap<u32, DisplayInputHolder>,
        display_id: u32,
        new_holder: DisplayInputHolder,
    ) -> (Option<DisplayInputHolder>, u64) {
        let same_identity = holders
            .get(&display_id)
            .is_some_and(|current| current.same_identity(&new_holder));
        let prior = holders.insert(display_id, new_holder);
        let revision = if same_identity {
            self.revision(display_id).load(Ordering::SeqCst)
        } else {
            self.federated_continuity.clear_display(display_id);
            self.bump_revision(display_id)
        };
        (prior, revision)
    }

    #[cfg(test)]
    pub(crate) fn tracked_entry_counts(&self) -> (usize, usize) {
        let holder_count = self
            .holders
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        let revision_count = self
            .revisions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        (holder_count, revision_count)
    }

    fn revision_is_current(&self, display_id: u32, revision: u64) -> bool {
        self.revision(display_id).load(Ordering::SeqCst) == revision
    }

    pub(crate) fn clear_display(&self, display_id: u32) -> (Option<DisplayInputHolder>, u64) {
        let mut holders = self.write().unwrap_or_else(|error| error.into_inner());
        let removed = holders.remove(&display_id);
        // The display itself is going away — an interrupted federated hold
        // cannot survive its display's teardown.
        self.federated_continuity.clear_display(display_id);
        // Recreating an unclaimed display is still a new authority epoch.
        let revision = self.bump_revision(display_id);
        drop(holders);
        (removed, revision)
    }

    /// Fail-closed recovery after an authority/lifecycle event gap.
    ///
    /// The holder map and every revision already handed to a live input source
    /// advance under the same holder write lock. Returning the affected IDs
    /// lets callers publish an unclaimed state without exposing holder details.
    pub(crate) fn clear_all(&self) -> Vec<(u32, u64)> {
        let mut holders = self.write().unwrap_or_else(|error| error.into_inner());
        // Fail-closed recovery also voids interrupted-hold continuity — the
        // gap this path recovers from means the interruption records can no
        // longer be trusted to describe a still-standing user grant.
        self.federated_continuity.clear_all();
        let mut revisions = self
            .revisions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut display_ids = holders.keys().copied().collect::<Vec<_>>();
        for display_id in revisions.keys().copied() {
            if !display_ids.contains(&display_id) {
                display_ids.push(display_id);
            }
        }
        holders.clear();
        display_ids
            .into_iter()
            .map(|display_id| {
                let revision = revisions
                    .entry(display_id)
                    .or_insert_with(|| Arc::new(AtomicU64::new(0)))
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1);
                (display_id, revision)
            })
            .collect()
    }
}

/// How long an interrupted federated hold stays resumable. Covers the
/// viewer's bounded auto-reconnect ladder (a handful of backoff retries)
/// with margin, without leaving a stale automatic claim armed for long:
/// after this window an automatic `resume` re-request is refused and
/// taking control requires a fresh user click.
pub(crate) const FEDERATED_AUTHORITY_CONTINUITY_WINDOW: Duration = Duration::from_secs(45);

/// One interrupted federated hold: which federation transport's viewer
/// held input authority for a display when its per-subscriber lifecycle
/// (WebRTC peer) was torn down by transport churn rather than by an
/// explicit user release.
struct ContinuityWindow {
    federation_connection_id: String,
    /// Session id of the subscription that held the grant when it was
    /// interrupted. Diagnostics only — the successor subscription has a
    /// fresh session id, so matching is by `federation_connection_id`.
    predecessor_session_id: String,
    deadline: Instant,
}

/// Continuity records for interrupted federated input-authority holds.
///
/// ## Why (2026-08-02, federated ladder fallout)
///
/// The adaptive federated encoder ladder (`respec_federated`) evicts the
/// `(H264, fed)` encoder slot on every rung change. The viewer recovers
/// media by reconnecting — a fresh `PeerDisplayConnection`, hence a fresh
/// `session_id` — but the old subscription's teardown released the user's
/// input-authority grant, and nothing re-established it: the user saw
/// healthy video with dead input. This registry preserves the *standing
/// user grant* across that churn.
///
/// ## Contract
///
/// - A record is minted only when a **held** federated grant is released
///   by lifecycle churn (peer teardown / transport close), atomically with
///   the holder removal — never for a subscriber that wasn't holding, and
///   never for an explicit user release.
/// - A `resume` re-request (viewer-automatic, sent only by a pane whose
///   user held control and never released) is honored only inside the
///   window, only for the same federation transport, and only while the
///   display has no live holder — an automatic frame can never displace a
///   holder or win an arbitration a user click did not already win.
/// - Any identity-changing grant (a real arbitration) breaks the chain,
///   as do display teardown, federation-WS close, and fail-closed
///   recovery.
///
/// Time is injected (`now: Instant`) so the state machine is testable
/// without sleeping; production callers pass `Instant::now()`.
#[derive(Default)]
pub(crate) struct FederatedAuthorityContinuity {
    windows: Mutex<HashMap<u32, ContinuityWindow>>,
}

impl FederatedAuthorityContinuity {
    /// Record an interrupted hold for `display_id`. Overwrites any prior
    /// record (a chained interruption — e.g. two ladder steps inside one
    /// window — restarts the clock from the newest interruption).
    fn note_interrupted_hold(
        &self,
        display_id: u32,
        federation_connection_id: &str,
        predecessor_session_id: &str,
        now: Instant,
    ) {
        self.windows
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                display_id,
                ContinuityWindow {
                    federation_connection_id: federation_connection_id.to_string(),
                    predecessor_session_id: predecessor_session_id.to_string(),
                    deadline: now + FEDERATED_AUTHORITY_CONTINUITY_WINDOW,
                },
            );
    }

    /// Decide whether a `resume` re-request from
    /// `(federation_connection_id, requesting_session_id)` may re-grant
    /// `display_id`, consuming the record on success. Returns the
    /// predecessor session id when allowed, `None` when refused.
    ///
    /// Refusals:
    /// - no record, or a record owned by a different federation transport
    ///   (left in place — it isn't this requester's to spend);
    /// - record expired (dropped);
    /// - a live holder other than the requester itself (record dropped:
    ///   a real arbitration superseded the interrupted hold — see
    ///   [`Self::note_interrupted_hold`]'s minting contract for why the
    ///   holder can never be the predecessor: the record only exists
    ///   after the predecessor's holder entry was removed).
    fn try_resume(
        &self,
        display_id: u32,
        federation_connection_id: &str,
        requesting_session_id: &str,
        current_holder: Option<&DisplayInputHolder>,
        now: Instant,
    ) -> Option<String> {
        let mut windows = self
            .windows
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let window = windows.get(&display_id)?;
        if window.federation_connection_id != federation_connection_id {
            return None;
        }
        if now > window.deadline {
            windows.remove(&display_id);
            return None;
        }
        match current_holder {
            None => {}
            Some(holder)
                if holder.matches_federated(federation_connection_id, requesting_session_id) => {}
            Some(_) => {
                windows.remove(&display_id);
                return None;
            }
        }
        windows
            .remove(&display_id)
            .map(|window| window.predecessor_session_id)
    }

    fn clear_display(&self, display_id: u32) {
        self.windows
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&display_id);
    }

    /// Drop every record owned by a dropping federation transport. A new
    /// transport gets a new connection id, so these records could never
    /// match again — this is hygiene, and it also voids continuity when
    /// the identity anchor (the federation WS) itself is gone.
    fn clear_connection(&self, federation_connection_id: &str) {
        self.windows
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|_, window| window.federation_connection_id != federation_connection_id);
    }

    fn clear_all(&self) {
        self.windows
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    #[cfg(test)]
    fn window_count(&self) -> usize {
        self.windows
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
}

/// Phase 5a.1: dedicated internal broadcast event for display input
/// authority transitions.
///
/// Carries the holder's *server-internal* identity (or `None` for
/// unclaimed) so each WS outbound task can personalize this for its
/// own browser as `you | other | unclaimed` without ever shipping
/// holder IDs to browsers.  Personalization happens in the
/// per-connection outbound select arm where `connection_id_outbound`
/// is in scope.
///
/// Distinct from [`AppEvent`] on purpose: the generic outbound
/// broadcast carries already-serialized JSON strings, which would leak
/// holder IDs if we routed authority through it.  A dedicated typed
/// channel keeps the holder identity inside the gateway and forces
/// every per-connection consumer to compute its own personalized state.
#[derive(Clone, Debug)]
pub(crate) struct DisplayInputAuthorityChange {
    pub(crate) display_id: u32,
    pub(crate) holder: Option<DisplayInputHolder>,
    /// Exact holder-map epoch that produced this event. Broadcast sends happen
    /// after releasing the holder lock, so concurrent mutations may enqueue
    /// events out of order. Consumers must discard an event once a newer
    /// revision is live instead of letting stale UI/queue state win.
    pub(crate) revision: u64,
}

impl DisplayInputAuthorityChange {
    pub(crate) fn is_current(&self, authority: &DisplayInputAuthority) -> bool {
        authority.revision_is_current(self.display_id, self.revision)
    }
}

/// Build the per-peer "may this connection inject input now?" closure
/// for the local `/ws` display-offer path (Phase 5a.1).
///
/// Returns a closure that consults the live authority map every time
/// it's called, so a grant or release elsewhere takes effect on the
/// very next data-channel input event without needing to reconstruct
/// the closure or rebuild the peer connection.
///
/// Semantics:
/// - `auth.get(display_id) == Some(entry)` and
///   `entry.matches_local_ws(this_id)` → `true`
///   (this WS connection holds authority)
/// - `auth.get(display_id) == Some(entry)` and
///   `!entry.matches_local_ws(this_id)` → `false`
///   (someone else — local or, once the variant lands, federated —
///   holds it; silent drop)
/// - `auth.get(display_id) == None`
///   → `true` (unclaimed = pre-phase-5 default; any connection can
///   input)
///
/// The federated path does NOT call this; it has its own deny-by-
/// default authorizer that becomes a `FederatedWebRtc` registry
/// lookup in F-1's later commits.
pub(crate) fn build_local_ws_input_authorizer(
    display_id: u32,
    connection_id: String,
    authority: Arc<DisplayInputAuthority>,
) -> Arc<dyn Fn() -> bool + Send + Sync> {
    Arc::new(move || {
        let auth = authority.read().unwrap_or_else(|e| e.into_inner());
        match auth.get(&display_id) {
            Some(entry) => entry.matches_local_ws(&connection_id),
            None => true,
        }
    })
}

/// Capacity of the [`DisplayInputAuthorityChange`] broadcast channel.
///
/// Sized to comfortably absorb a burst of grants/releases across a few
/// dozen connected browsers — typically 1-3 events per user action,
/// fanned out across all WS connections.  64 is plenty of headroom and
/// cheap; lagged subscribers fall back to a fresh personalized snapshot
/// path (see the `Lagged` arm in the outbound select).
pub(crate) const AUTHORITY_CHANGE_CAPACITY: usize = 64;

/// F-2: federated path's input-authorization closure. Returns `true`
/// iff the transport/session grant is still live AND the current holder
/// for `display_id` is `FederatedWebRtc` matching THIS peer's
/// `(federation_connection_id, session_id)`. Anything else
/// — no holder, a `LocalWs` holder, a `FederatedWebRtc` with a different
/// session id (e.g. another tab from the same primary), or a different
/// connection — returns `false` and the federated input handler drops
/// the event silently.
///
/// Symmetric in shape to [`build_local_ws_input_authorizer`], but with
/// strict deny-by-default for the unclaimed case: local 5c treats `None`
/// as "anyone may input" for pre-phase-5 backwards compatibility, while
/// the federated path has no such legacy and treats `None` as "nobody
/// holds this — drop everything." A federated browser only sends input
/// when its chip is `'you'` (UX-side guard); receiving input here under
/// any other condition is a protocol bug or a stale post-release race
/// and silent drop is correct.
///
/// The closure is the entire boundary: `intendant-display` invokes it when
/// an event arrives and the display input queue retains it for a second check
/// immediately before injection. The caller-supplied `session_authorized`
/// predicate binds the exact peer/IAM grant and federation-WS lifetime that
/// admitted the offer; composing it here with the holder check ensures a
/// buffered event dies on peer revocation, grant mutation, transport teardown,
/// or an input-authority handoff.
pub(crate) fn build_federated_input_authorizer(
    display_id: u32,
    federation_connection_id: String,
    session_id: String,
    authority: Arc<DisplayInputAuthority>,
    session_authorized: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Arc<dyn Fn() -> bool + Send + Sync> {
    Arc::new(move || {
        if !session_authorized() {
            return false;
        }
        let auth = authority.read().unwrap_or_else(|e| e.into_inner());
        match auth.get(&display_id) {
            Some(entry) => entry.matches_federated(&federation_connection_id, &session_id),
            None => false,
        }
    })
}

/// Apply a `RequestDisplayInputAuthority`.  Inserts the new holder,
/// returns the prior holder if any, sends `display_input_authority_revoked`
/// to the prior holder (if displaced), and emits the personalized
/// authority change for fan-out.  Caller is responsible for the
/// `display_input_authority_granted` confirm to `requester_direct_tx`
/// and the bus log message — both stay at the call site to keep the
/// helper's surface narrow (no logging dependency, no second send to
/// the same channel).
///
/// Lock discipline: the `authority` write guard is dropped before any
/// `direct_tx.send` or `authority_change_tx.send` call.
pub(crate) fn apply_grant_input_authority(
    display_id: u32,
    requester_connection_id: String,
    requester_direct_tx: mpsc::UnboundedSender<String>,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> Option<DisplayInputHolder> {
    let new_holder = DisplayInputHolder::LocalWs {
        connection_id: requester_connection_id.clone(),
        direct_tx: requester_direct_tx,
    };
    // Clone for the broadcast — broadcast recipients personalize
    // from holder identity (the channel-clone in LocalWs is unused
    // downstream but cheap because mpsc::UnboundedSender is
    // Arc-backed).
    let broadcast_holder = new_holder.clone();
    let (prior, revision) = authority.install_holder(display_id, new_holder);
    // Only `LocalWs` prior holders get the direct revoke confirmation
    // — `direct_tx` is local-only by design (see `DisplayInputHolder`
    // doc). A `FederatedWebRtc` prior holder learns of the preempt
    // through the personalized authority-state broadcast on its own
    // `display_input_authority` data channel.
    if let Some(DisplayInputHolder::LocalWs {
        connection_id: prior_id,
        direct_tx: prior_tx,
    }) = prior.as_ref()
    {
        if prior_id != &requester_connection_id {
            let notify = serde_json::json!({
                "t": "display_input_authority_revoked",
                "display_id": display_id,
                "reason": "another connection requested control",
            })
            .to_string();
            let _ = prior_tx.send(notify);
        }
    }
    let _ = authority_change_tx.send(DisplayInputAuthorityChange {
        display_id,
        holder: Some(broadcast_holder),
        revision,
    });
    prior
}

/// Apply a `ReleaseDisplayInputAuthority`.  No-op if the calling
/// connection isn't the holder (prevents A from unclaiming B's slot).
/// Returns `true` iff the slot was actually released.  Emits the
/// personalized authority change with `None` only when the release
/// took effect — a no-op release does not flip anyone's UI state.
///
/// Lock discipline: matches [`apply_grant_input_authority`].
pub(crate) fn apply_release_input_authority(
    display_id: u32,
    releaser_connection_id: &str,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> bool {
    let removed_revision = {
        let mut map = authority.write().unwrap_or_else(|e| e.into_inner());
        match map.get(&display_id) {
            Some(entry) if entry.matches_local_ws(releaser_connection_id) => {
                map.remove(&display_id);
                Some(authority.bump_revision(display_id))
            }
            _ => None,
        }
    };
    if let Some(revision) = removed_revision {
        let _ = authority_change_tx.send(DisplayInputAuthorityChange {
            display_id,
            holder: None,
            revision,
        });
    }
    removed_revision.is_some()
}

/// F-1.3b: federated grant. Constructs a `FederatedWebRtc` holder
/// from `(federation_connection_id, session_id)`, inserts it into
/// the registry, returns the prior holder if any, and emits the
/// personalized authority change for fan-out.
///
/// Mirrors [`apply_grant_input_authority`] for the local path but
/// is provenance-distinct: federated holders carry no `direct_tx`
/// (federated state always flows through the personalized
/// authority-state broadcast on the federated WebRtcPeer's
/// `display_input_authority` data channel — see the F-1 design
/// note in `DisplayInputHolder`).
///
/// Prior holder revocation:
/// - If prior is `LocalWs`, send the existing
///   `display_input_authority_revoked` notification on the prior
///   holder's `direct_tx`. Same protocol as a local→local handover.
/// - If prior is `FederatedWebRtc` with a different identity, no
///   direct revoke — the broadcast-driven personalized state
///   `"other"` reaches that prior federated holder via its own
///   authority data channel and updates its chip.
///
/// Lock discipline: matches [`apply_grant_input_authority`].
pub(crate) fn apply_grant_input_authority_federated(
    display_id: u32,
    federation_connection_id: String,
    session_id: String,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> Option<DisplayInputHolder> {
    let new_holder = DisplayInputHolder::FederatedWebRtc {
        federation_connection_id: federation_connection_id.clone(),
        session_id: session_id.clone(),
    };
    let broadcast_holder = new_holder.clone();
    let (prior, revision) = authority.install_holder(display_id, new_holder);
    // Prior LocalWs holder gets the legacy direct revoke; prior
    // FederatedWebRtc gets nothing here because the personalized
    // broadcast below carries `"other"` to it on its own data channel.
    if let Some(DisplayInputHolder::LocalWs {
        direct_tx: prior_tx,
        ..
    }) = prior.as_ref()
    {
        let notify = serde_json::json!({
            "t": "display_input_authority_revoked",
            "display_id": display_id,
            "reason": "another connection requested control",
        })
        .to_string();
        let _ = prior_tx.send(notify);
    }
    let _ = authority_change_tx.send(DisplayInputAuthorityChange {
        display_id,
        holder: Some(broadcast_holder),
        revision,
    });
    prior
}

/// F-1.3b: federated release. No-op if the calling
/// `(federation_connection_id, session_id)` doesn't match the
/// current holder (prevents one federated session from unclaiming
/// another's slot — even from the same primary, distinct
/// `PeerDisplayConnection` tabs have distinct `session_id`s).
/// Returns `true` iff the slot was actually released.
///
/// Lock discipline: matches [`apply_grant_input_authority_federated`].
pub(crate) fn apply_release_input_authority_federated(
    display_id: u32,
    federation_connection_id: &str,
    session_id: &str,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> bool {
    let removed_revision = {
        let mut map = authority.write().unwrap_or_else(|e| e.into_inner());
        match map.get(&display_id) {
            Some(entry) if entry.matches_federated(federation_connection_id, session_id) => {
                map.remove(&display_id);
                // An explicit user release ends the standing grant — void
                // any continuity record so an automatic resume can't
                // resurrect what the user just gave up.
                authority.federated_continuity.clear_display(display_id);
                Some(authority.bump_revision(display_id))
            }
            _ => None,
        }
    };
    if let Some(revision) = removed_revision {
        let _ = authority_change_tx.send(DisplayInputAuthorityChange {
            display_id,
            holder: None,
            revision,
        });
    }
    removed_revision.is_some()
}

/// Federated release for *lifecycle churn* — WebRTC peer teardown
/// (encoder-slot rebuild reconnects, `WebRtcSignal::Close` from the
/// viewer's retry path, ICE death) rather than an explicit user release.
///
/// Identical to [`apply_release_input_authority_federated`] — the holder
/// is removed, the revision advances, and the `None`-holder broadcast
/// still drives the input-queue reset whose safety releases (synthetic
/// keyups) cover the old subscription — except that a matched removal
/// also mints a [`FederatedAuthorityContinuity`] record *under the same
/// holder write lock*: the user's grant was interrupted, not surrendered,
/// so the same viewer's successor subscription may resume it inside the
/// continuity window via [`apply_resume_input_authority_federated`].
/// Minting atomically with the removal means a successor can never
/// observe "holder gone but not yet resumable".
///
/// A non-matching release stays a strict no-op — a subscriber that never
/// held the grant mints nothing (never auto-grant a never-granted
/// subscriber).
pub(crate) fn apply_lifecycle_release_input_authority_federated(
    display_id: u32,
    federation_connection_id: &str,
    session_id: &str,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
    now: Instant,
) -> bool {
    let removed_revision = {
        let mut map = authority.write().unwrap_or_else(|e| e.into_inner());
        match map.get(&display_id) {
            Some(entry) if entry.matches_federated(federation_connection_id, session_id) => {
                map.remove(&display_id);
                authority.federated_continuity.note_interrupted_hold(
                    display_id,
                    federation_connection_id,
                    session_id,
                    now,
                );
                Some(authority.bump_revision(display_id))
            }
            _ => None,
        }
    };
    if let Some(revision) = removed_revision {
        let _ = authority_change_tx.send(DisplayInputAuthorityChange {
            display_id,
            holder: None,
            revision,
        });
    }
    removed_revision.is_some()
}

/// Apply an automatic federated continuity re-request (`resume: true` on
/// the authority channel). Gate and grant happen under one holder write
/// lock, so a concurrent user grant cannot interleave between the
/// continuity check and the install.
///
/// Grants iff [`FederatedAuthorityContinuity::try_resume`] allows it:
/// same federation transport as the interrupted hold, inside the window,
/// and no live holder other than the requester itself. On success the
/// successor identity is installed exactly like a user grant — the fresh
/// `session_id` is an identity change, so the revision advances and the
/// input queue starts a clean epoch. Returns `false` (a silent no-op —
/// the requester's chip already shows the truthful personalized state,
/// and the viewer-side pending timeout clears its optimistic flag)
/// when refused.
///
/// The prior-holder direct revoke that
/// [`apply_grant_input_authority_federated`] performs has no counterpart
/// here by construction: a resume never displaces a live holder, so the
/// prior entry is either absent or the requester itself.
pub(crate) fn apply_resume_input_authority_federated(
    display_id: u32,
    federation_connection_id: String,
    session_id: String,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
    now: Instant,
) -> bool {
    let installed = {
        let mut map = authority.write().unwrap_or_else(|e| e.into_inner());
        let predecessor = authority.federated_continuity.try_resume(
            display_id,
            &federation_connection_id,
            &session_id,
            map.get(&display_id),
            now,
        );
        predecessor.map(|predecessor_session_id| {
            let new_holder = DisplayInputHolder::FederatedWebRtc {
                federation_connection_id: federation_connection_id.clone(),
                session_id: session_id.clone(),
            };
            let broadcast_holder = new_holder.clone();
            let (_prior, revision) =
                authority.install_holder_locked(&mut map, display_id, new_holder);
            (broadcast_holder, revision, predecessor_session_id)
        })
    };
    let Some((broadcast_holder, revision, predecessor_session_id)) = installed else {
        return false;
    };
    eprintln!(
        "[display/input-authority] resumed interrupted federated hold of display {display_id} \
         (predecessor session {predecessor_session_id} -> successor session {session_id})"
    );
    let _ = authority_change_tx.send(DisplayInputAuthorityChange {
        display_id,
        holder: Some(broadcast_holder),
        revision,
    });
    true
}

pub(crate) fn dashboard_control_authority_state_frame(
    session_id: &str,
    display_id: u32,
    authority: &Arc<DisplayInputAuthority>,
) -> serde_json::Value {
    let state = {
        let auth = authority.read().unwrap_or_else(|e| e.into_inner());
        match auth.get(&display_id) {
            Some(entry) if entry.matches_dashboard_control(session_id) => "you",
            Some(_) => "other",
            None => "unclaimed",
        }
    };
    serde_json::json!({
        "t": "display_input_authority_state",
        "display_id": display_id,
        "state": state,
    })
}

pub(crate) fn dashboard_control_authority_snapshot_frames(
    session_id: &str,
    display_ids: &[u32],
    authority: &Arc<DisplayInputAuthority>,
) -> Vec<serde_json::Value> {
    display_ids
        .iter()
        .map(|display_id| {
            dashboard_control_authority_state_frame(session_id, *display_id, authority)
        })
        .collect()
}

pub(crate) fn apply_grant_input_authority_dashboard_control(
    display_id: u32,
    session_id: String,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> Option<DisplayInputHolder> {
    let new_holder = DisplayInputHolder::DashboardControl {
        session_id: session_id.clone(),
    };
    let broadcast_holder = new_holder.clone();
    let (prior, revision) = authority.install_holder(display_id, new_holder);
    if let Some(DisplayInputHolder::LocalWs {
        direct_tx: prior_tx,
        ..
    }) = prior.as_ref()
    {
        let notify = serde_json::json!({
            "t": "display_input_authority_revoked",
            "display_id": display_id,
            "reason": "another connection requested control",
        })
        .to_string();
        let _ = prior_tx.send(notify);
    }
    let _ = authority_change_tx.send(DisplayInputAuthorityChange {
        display_id,
        holder: Some(broadcast_holder),
        revision,
    });
    prior
}

pub(crate) fn apply_release_input_authority_dashboard_control(
    display_id: u32,
    session_id: &str,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> bool {
    let removed_revision = {
        let mut map = authority.write().unwrap_or_else(|e| e.into_inner());
        match map.get(&display_id) {
            Some(entry) if entry.matches_dashboard_control(session_id) => {
                map.remove(&display_id);
                Some(authority.bump_revision(display_id))
            }
            _ => None,
        }
    };
    if let Some(revision) = removed_revision {
        let _ = authority_change_tx.send(DisplayInputAuthorityChange {
            display_id,
            holder: None,
            revision,
        });
    }
    removed_revision.is_some()
}

pub(crate) fn apply_dashboard_control_close_input_authority(
    session_id: &str,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> Vec<u32> {
    let released: Vec<(u32, u64)> = {
        let mut map = authority.write().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        map.retain(|did, entry| {
            if entry.matches_dashboard_control(session_id) {
                out.push(*did);
                false
            } else {
                true
            }
        });
        out.into_iter()
            .map(|display_id| (display_id, authority.bump_revision(display_id)))
            .collect()
    };
    for (display_id, revision) in &released {
        let _ = authority_change_tx.send(DisplayInputAuthorityChange {
            display_id: *display_id,
            holder: None,
            revision: *revision,
        });
    }
    released
        .into_iter()
        .map(|(display_id, _)| display_id)
        .collect()
}

pub(crate) fn dashboard_control_input_authorized(
    session_id: &str,
    display_id: u32,
    authority: &Arc<DisplayInputAuthority>,
) -> bool {
    let auth = authority.read().unwrap_or_else(|e| e.into_inner());
    match auth.get(&display_id) {
        Some(entry) => entry.matches_dashboard_control(session_id),
        None => true,
    }
}

/// F-1.3b: federated WS-close cleanup. Releases every
/// `FederatedWebRtc` entry whose `federation_connection_id` matches
/// the dropping federation transport, regardless of `session_id`
/// (the WS drop kills every `PeerDisplayConnection` session multiplexed
/// over that primary's federation transport). Emits one `None`-holder
/// authority change per affected display so other viewers' chips
/// flip back to `unclaimed`.
///
/// Distinct from [`apply_ws_close_input_authority`] which targets
/// `LocalWs` entries: a single `connection_id` is either acting as
/// a local browser or a federation transport but not both, so the
/// two cleanup paths address disjoint registry entries. Both fire
/// from the same WS-close hook (the gateway calls them in sequence).
///
/// Lock discipline: matches [`apply_grant_input_authority_federated`].
pub(crate) fn apply_federated_ws_close_input_authority(
    federation_connection_id: &str,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> Vec<u32> {
    let released: Vec<(u32, u64)> = {
        let mut map = authority.write().unwrap_or_else(|e| e.into_inner());
        // The federation transport is the identity anchor for continuity
        // records; with it gone they could never match again (a new WS
        // gets a new connection id). Void them rather than letting them
        // linger to expiry.
        authority
            .federated_continuity
            .clear_connection(federation_connection_id);
        let mut out = Vec::new();
        map.retain(|did, entry| match entry {
            DisplayInputHolder::FederatedWebRtc {
                federation_connection_id: c,
                ..
            } if c == federation_connection_id => {
                out.push(*did);
                false
            }
            _ => true,
        });
        out.into_iter()
            .map(|display_id| (display_id, authority.bump_revision(display_id)))
            .collect()
    };
    for (display_id, revision) in &released {
        let _ = authority_change_tx.send(DisplayInputAuthorityChange {
            display_id: *display_id,
            holder: None,
            revision: *revision,
        });
    }
    released
        .into_iter()
        .map(|(display_id, _)| display_id)
        .collect()
}

// ---------------------------------------------------------------------------
// F-1.3b3: federated authority subscriber registry + helpers
//
// The federated counterpart to local 5c's per-WS subscriber model.
// Local 5c has no shared subscriber registry — each WS outbound task
// subscribes to `authority_change_tx` directly and personalizes for
// its own `connection_id`. Federated needs a registry because the
// send target is `WebRtcPeer::send_authority_state`, not a WS
// `direct_tx`: the gateway must hold an `Arc<WebRtcPeer>` to push to,
// and that handle isn't available until `handle_offer` returns and
// the peer is stored in the session.
//
// One entry per `(federation_connection_id, session_id, display_id)` —
// uniquely identifies one federated `PeerDisplayConnection`'s
// subscription to one display's authority state. Each entry owns a
// fanout task + a `CancellationToken` for clean teardown on the two
// distinct cleanup edges:
//
// 1. `WebRtcSignal::Close` / `DisplaySession::remove_peer(peer_id)`:
//    unregister this exact `(federation_connection_id, session_id,
//    display_id)` entry. Identity-matched authority release runs
//    alongside via `apply_release_input_authority_federated`.
// 2. Federation WS close: unregister all entries for that
//    `federation_connection_id`. Bulk authority release runs
//    alongside via `apply_federated_ws_close_input_authority`.
// ---------------------------------------------------------------------------

/// One federated authority subscriber. Holds the cancellation token
/// that terminates the per-subscriber fanout task on cleanup.
///
/// The `Arc<WebRtcPeer>` push target lives entirely inside the
/// fanout task spawned by [`register_federated_authority_subscriber`];
/// the registry doesn't carry a second copy because nothing reads
/// it back. The Drop chain is: cleanup edge calls `shutdown.cancel()`
/// → fanout task exits → its captured peer Arc drops → reference
/// count to the `WebRtcPeer` decrements. Any peer-teardown work that
/// the registry needs (e.g. tearing down WebRtcPeers on federation
/// WS-close) lives separately at the gateway level via
/// [`crate::display_peer_ids::peer_id_for_federated_session`] +
/// `DisplaySession::remove_peer`,
/// not by holding a duplicate Arc here.
pub(crate) struct FederatedAuthoritySubscriber {
    shutdown: tokio_util::sync::CancellationToken,
    identity: Arc<()>,
}

/// Gateway-side registry of federated authority subscribers, keyed by
/// `(federation_connection_id, session_id, display_id)`. Owned by the
/// gateway listener task; cloned per-WS for the inbound handler so
/// every per-connection branch can register/unregister without
/// passing the registry through every helper signature.
pub(crate) type FederatedAuthoritySubscribers =
    Arc<StdRwLock<HashMap<(String, String, u32), FederatedAuthoritySubscriber>>>;

/// Compute the personalized authority state for one federated
/// subscriber from a `Option<&DisplayInputHolder>`. Returns `You` if
/// the holder is a `FederatedWebRtc` matching this subscriber's
/// `(federation_connection_id, session_id)`, `Other` if any other
/// holder exists, `Unclaimed` if no one holds. Mirrors the local 5c
/// outbound personalization logic at the per-WS subscriber loop.
pub(crate) fn personalize_authority_for_federated(
    holder: Option<&DisplayInputHolder>,
    federation_connection_id: &str,
    session_id: &str,
) -> crate::display::webrtc::DisplayInputAuthorityState {
    use crate::display::webrtc::DisplayInputAuthorityState;
    match holder {
        Some(h) if h.matches_federated(federation_connection_id, session_id) => {
            DisplayInputAuthorityState::You
        }
        Some(_) => DisplayInputAuthorityState::Other,
        None => DisplayInputAuthorityState::Unclaimed,
    }
}

/// Build the federated authority data-channel handler closure.
///
/// The handler is invoked by the WebRTC driver on every parsed
/// [`crate::display::webrtc::AuthorityChannelMessage`] received on the
/// `display_input_authority` channel. Identity is captured at
/// construction time, so messages from this peer always apply
/// authority changes against this peer's
/// `(federation_connection_id, session_id)` — there's no way for one
/// federated session to act on behalf of another, even from the same
/// primary.
///
/// Display-ID mismatches are silently dropped: the federated peer's
/// `PeerDisplayConnection` is bound to one display, so a request for
/// any other display is a protocol bug on the browser side rather
/// than a recoverable condition. Authority gating still applies on
/// the input-injection path (F-2's job), so a misdirected message
/// here can't bypass anything.
pub(crate) fn build_federated_authority_handler(
    display_id: u32,
    federation_connection_id: String,
    session_id: String,
    authority: Arc<DisplayInputAuthority>,
    authority_change_tx: broadcast::Sender<DisplayInputAuthorityChange>,
    session_authorized: Arc<dyn Fn() -> bool + Send + Sync>,
) -> crate::display::webrtc::AuthorityChannelHandler {
    use crate::display::webrtc::AuthorityChannelMessage;
    Arc::new(move |msg| match msg {
        AuthorityChannelMessage::Request {
            display_id: req_did,
            resume,
        } if req_did == display_id && session_authorized() => {
            if resume {
                // Automatic continuity re-request: the viewer's pane held
                // the grant when its subscription was torn down by
                // transport churn and is re-asserting the user's
                // still-standing intent from the successor subscription.
                // Strictly narrower than a plain request — only honored
                // inside the continuity window minted by the lifecycle
                // release, and never displacing a live holder. Refusal is
                // a silent no-op: the personalized authority state the
                // subscriber already received is the truth, and the
                // viewer's pending timeout clears its optimistic flag.
                apply_resume_input_authority_federated(
                    display_id,
                    federation_connection_id.clone(),
                    session_id.clone(),
                    &authority,
                    &authority_change_tx,
                    Instant::now(),
                );
            } else {
                apply_grant_input_authority_federated(
                    display_id,
                    federation_connection_id.clone(),
                    session_id.clone(),
                    &authority,
                    &authority_change_tx,
                );
            }
        }
        AuthorityChannelMessage::Request { .. } => {
            // Read-only, revoked, or disconnected peer: ignore authority requests.
            // The input-injection authorizer composes the same live predicate with
            // the holder check, so a stale holder cannot keep injecting either.
        }
        AuthorityChannelMessage::Release {
            display_id: req_did,
        } if req_did == display_id => {
            apply_release_input_authority_federated(
                display_id,
                &federation_connection_id,
                &session_id,
                &authority,
                &authority_change_tx,
            );
        }
        AuthorityChannelMessage::Release { .. } => {
            // Display-ID mismatch — drop silently. See doc comment.
        }
    })
}

/// Register a federated authority subscriber and start its fanout
/// task. Called from the federated `Offer` arm after a successful
/// `DisplaySession::handle_offer` and `get_peer` lookup.
///
/// Behavior, in order:
/// 1. Subscribe to `authority_change_tx` FIRST. Doing this before
///    the snapshot read closes the race where a holder change
///    arrives between the registry read and the subscribe — without
///    this ordering, that change would land on neither the snapshot
///    nor the fanout, and the chip would end up stale until the
///    next change.
/// 2. Compute the initial personalized snapshot from the current
///    registry state.
///    F-1.2's pending-authority queue absorbs the case where the
///    `display_input_authority` data channel hasn't opened yet on
///    the federated browser side — the queued state flushes on
///    `OnDataChannel(OnOpen)` so the chip cannot start stuck on
///    `unknown`.
/// 3. Spawn one fanout task with the snapshot and rx from steps 1-2. It
///    sends the snapshot first, then personalizes each inbound change for
///    this subscriber's identity and pushes via
///    `peer.send_authority_state`. Lagged
///    subscribers re-snapshot from the registry — same recovery
///    pattern as the local 5c lagged path so a momentary catch-up
///    cannot leave the chip on stale state.
/// 4. Insert the entry into `subscribers` keyed by
///    `(federation_connection_id, session_id, display_id)` so
///    cleanup edges can reach it.
///
/// Snapshot-vs-change ordering is owned by that one task: it awaits the
/// snapshot's enqueue before it starts receiving changes. Independent spawned
/// senders are deliberately forbidden here because the newer change could
/// otherwise enter `WebRtcPeer`'s command channel before the stale snapshot.
pub(crate) fn register_federated_authority_subscriber(
    federation_connection_id: String,
    session_id: String,
    display_id: u32,
    peer: Arc<crate::display::webrtc::WebRtcPeer>,
    authority: Arc<DisplayInputAuthority>,
    authority_change_tx: broadcast::Sender<DisplayInputAuthorityChange>,
    subscribers: FederatedAuthoritySubscribers,
) {
    // 1. Subscribe BEFORE snapshot — closes the race window where a
    //    change between snapshot read and subscribe lands on neither
    //    path.
    let auth_rx = authority_change_tx.subscribe();

    // 2. Initial snapshot. F-1.2's queue handles "channel not open yet."
    let initial_state = {
        let map = authority.read().unwrap_or_else(|e| e.into_inner());
        personalize_authority_for_federated(
            map.get(&display_id),
            &federation_connection_id,
            &session_id,
        )
    };
    // 3. One snapshot-then-fanout task.
    let shutdown = tokio_util::sync::CancellationToken::new();
    let registration_identity = Arc::new(());
    let task_shutdown = shutdown.clone();
    let task_authority = Arc::clone(&authority);
    let task_fcid = federation_connection_id.clone();
    let task_sid = session_id.clone();
    let task_did = display_id;
    let peer_closed = peer.closed();
    let peer_for_cleanup = Arc::clone(&peer);
    let task_peer = peer; // moved — registry doesn't keep a copy.
    tokio::spawn(run_federated_authority_fanout(
        initial_state,
        auth_rx,
        task_shutdown,
        task_authority,
        task_fcid,
        task_sid,
        task_did,
        move |display_id, state| {
            let peer = Arc::clone(&task_peer);
            async move {
                let _ = peer.send_authority_state(display_id, state).await;
            }
        },
    ));

    // 4. Insert into the registry. Replace-on-collision: a duplicate
    //    `(fcid, sid, did)` would mean a renegotiated peer for the
    //    same identity; cancel the prior shutdown to terminate its
    //    fanout task before the new entry takes over.
    if let Some(prior) = subscribers
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            (
                federation_connection_id.clone(),
                session_id.clone(),
                display_id,
            ),
            FederatedAuthoritySubscriber {
                shutdown: shutdown.clone(),
                identity: Arc::clone(&registration_identity),
            },
        )
    {
        prior.shutdown.cancel();
    }

    // Driver/ICE teardown can happen without an explicit signaling Close.
    // Remove and release only if this exact registration still owns the key;
    // a renegotiated replacement with the same public identity must survive
    // the old peer's late close notification.
    tokio::spawn(async move {
        peer_closed.await;
        // A spontaneous driver/pool shutdown can cancel the peer token before
        // the driver's RAII invalidator runs. Close explicitly first so the
        // lifecycle write gate orders all in-flight authority requests before
        // holder release; none can re-grant after cleanup.
        peer_for_cleanup.close().await;
        let key = (
            federation_connection_id.clone(),
            session_id.clone(),
            display_id,
        );
        let removed = {
            let mut registry = subscribers.write().unwrap_or_else(|e| e.into_inner());
            let matches = registry
                .get(&key)
                .is_some_and(|entry| Arc::ptr_eq(&entry.identity, &registration_identity));
            if matches {
                registry.remove(&key)
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            entry.shutdown.cancel();
            // Lifecycle churn, not a user release: a held grant leaves a
            // continuity window behind so the same viewer's successor
            // subscription (fresh session id after the reconnect) can
            // resume the user's still-standing grant. The `None`-holder
            // broadcast below still resets the input queue, so safety
            // releases for anything the old subscription held run first.
            apply_lifecycle_release_input_authority_federated(
                display_id,
                &federation_connection_id,
                &session_id,
                &authority,
                &authority_change_tx,
                Instant::now(),
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_federated_authority_fanout<SendState, SendFuture>(
    initial_state: crate::display::webrtc::DisplayInputAuthorityState,
    mut auth_rx: broadcast::Receiver<DisplayInputAuthorityChange>,
    shutdown: tokio_util::sync::CancellationToken,
    authority: Arc<DisplayInputAuthority>,
    federation_connection_id: String,
    session_id: String,
    display_id: u32,
    mut send_state: SendState,
) where
    SendState: FnMut(u32, crate::display::webrtc::DisplayInputAuthorityState) -> SendFuture,
    SendFuture: std::future::Future<Output = ()>,
{
    // The subscribed receiver is already collecting concurrent changes. Send
    // the snapshot first in this same task so none of those newer changes can
    // be overtaken by a late-polled bootstrap sender.
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => return,
        _ = send_state(display_id, initial_state) => {}
    }

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            msg = auth_rx.recv() => match msg {
                Ok(change) if change.display_id == display_id => {
                    if !change.is_current(&authority) {
                        continue;
                    }
                    let state = personalize_authority_for_federated(
                        change.holder.as_ref(),
                        &federation_connection_id,
                        &session_id,
                    );
                    send_state(display_id, state).await;
                }
                Ok(_) => {} // change for a different display
                Err(broadcast::error::RecvError::Closed) => break,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Re-snapshot from registry — same recovery pattern as the
                    // local subscriber so the chip never stays stale.
                    let state = {
                        let map = authority.read().unwrap_or_else(|e| e.into_inner());
                        personalize_authority_for_federated(
                            map.get(&display_id),
                            &federation_connection_id,
                            &session_id,
                        )
                    };
                    send_state(display_id, state).await;
                }
            }
        }
    }
}

/// Unregister one federated authority subscriber by exact identity.
/// Called from the federated `Close` arm. Cancels the fanout task
/// and removes the entry. Returns `true` if an entry was removed.
///
/// Does NOT release authority — that's
/// `apply_release_input_authority_federated`'s responsibility, called
/// alongside this function. Splitting the two keeps each helper
/// single-purpose: this one manages subscriber lifecycle, the other
/// manages the holder map.
pub(crate) fn unregister_federated_authority_subscriber(
    federation_connection_id: &str,
    session_id: &str,
    display_id: u32,
    subscribers: &FederatedAuthoritySubscribers,
) -> bool {
    if let Some(sub) = subscribers
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(
            federation_connection_id.to_string(),
            session_id.to_string(),
            display_id,
        ))
    {
        sub.shutdown.cancel();
        true
    } else {
        false
    }
}

/// Tear down every federated `WebRtcPeer` listed in `released`.
/// Called from the federation WS-close cleanup hook AFTER
/// [`unregister_all_federated_subscribers_for_connection`] returns
/// the surviving entries' `(session_id, display_id)` pairs. Without
/// this, the WebRTC data channels on those peers would stay alive
/// past the federation WS drop and could keep dispatching
/// `display_input_authority_request` frames against the registry —
/// the authority handler closure captures the
/// `federation_connection_id` at construction time, so a request
/// arriving after the WS-close would re-grant the (already-released)
/// authority under a now-defunct identity.
///
/// Tearing the peers down here is the structural fix: the federation
/// WS identity is the only thing tying these peers to a real user;
/// once it's gone the peers must go too. `DisplaySession::remove_peer`
/// closes the underlying WebRTC peer connection cleanly, which causes
/// every data channel on it to close and the driver task to exit —
/// no further authority frames can be processed.
///
/// Returns the count of peers actually removed. Missing displays
/// (display session torn down between Offer and WS-close) and
/// missing peers (already removed by an earlier `WebRtcSignal::Close`
/// for the same session) both fall through silently as no-ops on
/// `remove_peer`.
pub(crate) async fn close_federated_peers_for_sessions(
    federation_connection_id: &str,
    released: &[(String, u32)],
    session_registry: Option<&Arc<tokio::sync::RwLock<crate::display::SessionRegistry>>>,
) -> usize {
    if released.is_empty() {
        return 0;
    }
    let Some(sr) = session_registry else {
        return 0;
    };
    // Snapshot Arcs out of the read guard first so per-peer awaits
    // (remove_peer's `peer.close()` chain) don't hold the registry
    // lock — same lock-discipline rationale as the local
    // `display_ice` handler that fixed the original 5-20s mDNS
    // starvation. The registry's RwLock is read-only here so a
    // concurrent display deactivate isn't blocked by us either way,
    // but keeping the pattern consistent prevents future regressions
    // if the lock semantics change.
    let mut targets: Vec<(Arc<crate::display::DisplaySession>, crate::display::PeerId)> =
        Vec::with_capacity(released.len());
    {
        let reg = sr.read().await;
        for (sid, did) in released {
            // `get_any`: teardown must reach every session that could
            // have accepted this connection's peers.
            if let Some(session) = reg.get_any(*did) {
                targets.push((
                    session,
                    crate::display_peer_ids::peer_id_for_federated_session(
                        federation_connection_id,
                        sid,
                    ),
                ));
            }
        }
    }
    let count = targets.len();
    for (session, pid) in targets {
        session.remove_peer(pid).await;
    }
    count
}

/// Unregister every federated authority subscriber for a dropping
/// federation transport. Called from the WS-close cleanup hook
/// alongside [`apply_federated_ws_close_input_authority`]. Returns
/// the `(session_id, display_id)` pairs that were unregistered, for
/// caller logging and for the post-step
/// [`close_federated_peers_for_sessions`] which actually tears down
/// the WebRtcPeers.
pub(crate) fn unregister_all_federated_subscribers_for_connection(
    federation_connection_id: &str,
    subscribers: &FederatedAuthoritySubscribers,
) -> Vec<(String, u32)> {
    let mut released = Vec::new();
    let mut map = subscribers.write().unwrap_or_else(|e| e.into_inner());
    map.retain(|(fcid, sid, did), sub| {
        if fcid == federation_connection_id {
            released.push((sid.clone(), *did));
            sub.shutdown.cancel();
            false
        } else {
            true
        }
    });
    released
}

/// Apply WS-close cleanup for a dropping connection.  Removes every
/// authority entry held by `connection_id` and emits one `None`-holder
/// authority change per affected display so observers move from
/// `you/other` back to `unclaimed`.  Returns the list of released
/// display ids for caller logging / tests.
///
/// Lock discipline: matches [`apply_grant_input_authority`].
pub(crate) fn apply_ws_close_input_authority(
    connection_id: &str,
    authority: &Arc<DisplayInputAuthority>,
    authority_change_tx: &broadcast::Sender<DisplayInputAuthorityChange>,
) -> Vec<u32> {
    let released: Vec<(u32, u64)> = {
        let mut map = authority.write().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        map.retain(|did, entry| {
            if entry.matches_local_ws(connection_id) {
                out.push(*did);
                false
            } else {
                true
            }
        });
        out.into_iter()
            .map(|display_id| (display_id, authority.bump_revision(display_id)))
            .collect()
    };
    for (display_id, revision) in &released {
        let _ = authority_change_tx.send(DisplayInputAuthorityChange {
            display_id: *display_id,
            holder: None,
            revision: *revision,
        });
    }
    released
        .into_iter()
        .map(|(display_id, _)| display_id)
        .collect()
}

/// Phase 5a.1 / 5c.2: build the personalized
/// `display_input_authority_state` snapshot a freshly-connecting browser
/// needs to bootstrap its chip from `unknown` to the authoritative state.
///
/// One entry per active display id, with `state` resolved against this
/// connection's id:
/// - `"you"` if `connection_id` currently holds the slot;
/// - `"other"` if some other connection holds it;
/// - `"unclaimed"` if no one holds it.
///
/// Holder connection ids never leave the daemon — the caller serializes
/// only the resolved `&'static str` into the `display_input_authority_state`
/// frame.
///
/// The frames built from this snapshot must be sent to `direct_tx`
/// **after** the `log_replay` block: replayed historical `display_ready` /
/// `user_display_revoked` events re-trigger `addDisplaySlot` /
/// `removeDisplaySlot` on the browser, which destroys the bootstrap slot
/// and creates a fresh one whose chip starts at `unknown`. Sending the
/// authority snapshot after replay guarantees it lands on the *final*
/// slot, so a late-connecting browser never gets stranded at `unknown`
/// for a display that already exists. See the
/// `bootstrap_authority_snapshots_*` tests for the regression coverage.
pub(crate) fn compute_bootstrap_authority_snapshots(
    active_display_ids: impl IntoIterator<Item = u32>,
    authority: &HashMap<u32, DisplayInputHolder>,
    connection_id: &str,
) -> Vec<(u32, &'static str)> {
    active_display_ids
        .into_iter()
        .map(|did| {
            let state = match authority.get(&did) {
                Some(entry) if entry.matches_local_ws(connection_id) => "you",
                Some(_) => "other",
                None => "unclaimed",
            };
            (did, state)
        })
        .collect()
}
