//! Display-level layer-pool orchestration.
//!
//! ## Architecture
//!
//! One coordinator task per display owns
//! [`crate::encode::pool::EncoderPool::pause_layer`] /
//! [`crate::encode::pool::EncoderPool::resume_layer`]
//! decisions. Three policies vote — presence, aggregate-TWCC, and
//! per-RID RR — and the coordinator composes by intersection: a
//! layer is wanted iff every active policy agrees. **Pause wins;
//! resume requires consensus.** This replaces the previous
//! one-task-per-policy design that produced opposite actions when
//! one policy had signal and another defaulted to "Wanted."
//!
//! ## Why display-level, not encode-level
//!
//! This module ties **peer presence**
//! ([`crate::webrtc::WebRtcPeer`]) to **encoder pool
//! lifecycle** ([`crate::encode::pool::EncoderPool`]).
//! Putting it under `encode/` would force `encode/` to depend
//! upward on `webrtc` (a module that's `encode/`'s consumer, not
//! its peer), inverting the dependency graph. Living at the
//! display level lets the coordinator consume both cleanly
//! without pushing webrtc-awareness down into the encoder
//! primitive layer.
//!
//! ## Policies
//!
//! - **Presence policy**: zero-peer pause-after-debounce + resume-
//!   on-first-peer. State machine in [`transition`]; the
//!   coordinator votes empty wanted set when in `Idle`, full set
//!   otherwise. Same `IdlePending` debounce semantics as the
//!   previous standalone zero-peer aggregator (5 s by default,
//!   protects against browser-refresh / network-blip /
//!   federation-rehandshake thrashing).
//! - **Aggregate-TWCC policy**: per-peer cascaded loss-driven
//!   pause via [`AggregateLayerCapacity`] + [`step_aggregate_layer_capacity`]
//!   reading from [`crate::twcc_tap`]. Cascade pauses
//!   top first, then mid, on sustained loss; reverse on
//!   recovery. The actionable signal source on the rtc 0.20 +
//!   WKWebView stack.
//! - **Per-RID RR policy**: per-(peer, RID)
//!   [`LayerCapacityState`] off `RTCRemoteInboundRtpStreamStats`
//!   `fraction_lost`. Currently inert (rtc 0.20 doesn't populate
//!   the stats accumulator) but stays warm for future stacks.
//!
//! Each policy votes the full current rid set when it has no
//! useful signal — "no signal" means "no restriction," not "no
//! recovery." Only sustained, real signals narrow the wanted set.
//!
//! ## State pruning on zero peers
//!
//! When `peers.is_empty()` the coordinator clears all per-peer
//! subscriptions and policy state before the presence policy
//! fires its zero-peer pause. Reconnects (same `PeerId`) start
//! fresh: TWCC cascade at `AllUpperWanted`, per-RID at `Wanted`,
//! RTT-measurement counts at zero. No stale signal can re-trigger
//! a pause on a freshly-arrived peer.
//!
//! ## Action handling is injected (testability)
//!
//! [`spawn_layer_policy_coordinator`] takes
//! `Box<dyn Fn(CapacityAction)>` instead of a direct
//! [`crate::encode::pool::EncoderPool`] reference. The
//! closure pattern keeps the per-policy state machines pure
//! (testable without spawning a real pool, capturing rids, or
//! constructing fake encoder backends) and lets the production
//! wiring at [`crate::DisplaySession::start`] capture the
//! pool in one place.

use crate::encode::pool::{CodecKind, EncoderId, SimulcastRid};
use crate::webrtc::{PeerLayerHealth, WebRtcPeer};
use crate::PeerId;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

/// How long we wait at zero peers before pausing all simulcast layers.
///
/// 5s avoids thrashing on browser-refresh, brief-disconnect blips,
/// and federation reconnect cycles (the actor's reconnect backoff
/// starts at 500ms and rarely exceeds a few seconds for transient
/// drops). A peer that genuinely went away stays away beyond this
/// window; a peer that was momentarily disconnected reconnects
/// before the timer fires and we never pause.
const PAUSE_DEBOUNCE: Duration = Duration::from_secs(5);

/// How often the aggregator polls the peers map.
///
/// 1s gives sub-debounce-window resolution on the pause edge and
/// effectively-immediate response on the resume edge. Polling cost
/// is one `RwLock<HashMap>::read().await + .len()` per tick — sub-
/// microsecond and never contended.
const TICK: Duration = Duration::from_secs(1);

/// Presence state for the layer-policy coordinator's presence
/// policy: `Active` while peers are connected, `IdlePending`
/// during the [`PAUSE_DEBOUNCE`] window after peers drop to zero,
/// `Idle` after the debounce window has elapsed without peers
/// returning. The coordinator votes "all current rids" in
/// `Active` / `IdlePending` and "no rids" in `Idle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AggregatorState {
    Active,
    IdlePending { since: Instant },
    Idle,
}

/// Pure transition function for the presence state machine — no
/// side effects, no async, no I/O.
///
/// Returns the next state given the current peer count and clock.
/// The previous design also returned an `Option<AggregatorAction>`
/// for direct pause/resume callbacks; with the layer-policy
/// coordinator owning all pool actions, that information is
/// derived from the state itself (Idle → empty wanted set, others
/// → full wanted set) and the action enum has been removed.
fn transition(prev: AggregatorState, peer_count: usize, now: Instant) -> AggregatorState {
    match prev {
        AggregatorState::Active if peer_count == 0 => AggregatorState::IdlePending { since: now },
        AggregatorState::Active => AggregatorState::Active,

        AggregatorState::IdlePending { .. } if peer_count >= 1 => AggregatorState::Active,
        AggregatorState::IdlePending { since } if now >= since + PAUSE_DEBOUNCE => {
            AggregatorState::Idle
        }
        AggregatorState::IdlePending { since } => AggregatorState::IdlePending { since },

        AggregatorState::Idle if peer_count >= 1 => AggregatorState::Active,
        AggregatorState::Idle => AggregatorState::Idle,
    }
}

// ===========================================================================
// Phase 4d.3b: per-(peer, RID) capacity-decision policy
// ===========================================================================
//
// Pure data → data. Decides which simulcast layers a single peer wants
// based on that peer's per-RID receiver-feedback health (4d.3a's
// `RTCRemoteInboundRtpStreamStats`-derived signal). 4d.3c will own the
// per-(peer, RID) state map and the aggregation across peers + the
// pool actions; this layer just defines the state machine.
//
// **Why not egress-as-capacity** (rejected on 4d.2 review): the
// `observed_send_bitrate` watch is local egress; pausing a layer drops
// observed egress below its threshold and ratchets the layer paused
// permanently. RR-derived `fraction_lost` is a remote signal — it
// reports what the receiver actually saw. A paused layer doesn't
// influence its own RR (no traffic, no loss reports), so the ratchet
// trap doesn't apply.
//
// **Floor protection lives at the caller**, not in this module. The
// 4d.3c aggregator iterates policy over non-floor RIDs only; the
// floor (q for VP8 simulcast) is unconditionally wanted whenever any
// peer is connected (4d.2's zero-peer aggregator handles its
// pause-on-zero / resume-on-first-peer lifecycle). Keeping the
// `step_layer_capacity_state` function general lets it apply to any
// non-floor layer cleanly without special-casing.
//
// **No-signal handling**: `health: None` (no RR has arrived for this
// RID yet) preserves the current state. New peers / new RIDs stay
// `Wanted` rather than getting drop-considered on absence; existing
// `Dropped` layers don't accidentally restore on RR loss.

/// Thresholds + debounces for per-layer capacity decisions.
///
/// Two-threshold hysteresis: `fraction_lost_threshold` (over →
/// consider drop) and `fraction_lost_recovery` (under → consider
/// restore). The recovery band is wider than the drop band to avoid
/// oscillation on values hovering near the threshold — once a layer
/// is `Dropped`, the signal must improve clearly past the recovery
/// threshold to trigger restore.
///
/// Asymmetric debounces: drop slow, restore fast. Same rationale as
/// 4d.2's zero-peer gating — pausing on a transient loss spike is a
/// user-visible quality regression; restoring on a brief recovery
/// burst is a no-op if it flips back. Drop is the costly direction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapacityPolicyConfig {
    /// `fraction_lost` strictly greater than this triggers a drop
    /// candidate evaluation. 0.05 (5%) is a conservative default —
    /// loss above this is "hurting decode" by typical WebRTC
    /// telemetry conventions.
    pub fraction_lost_threshold: f64,
    /// `fraction_lost` less than or equal to this triggers a restore
    /// candidate evaluation. Wider than the drop threshold (0.02 vs
    /// 0.05) so a layer hovering near the drop threshold doesn't
    /// oscillate Dropped ↔ PendingRestore on every tick.
    pub fraction_lost_recovery: f64,
    /// How long the over-budget signal must persist before a
    /// `PendingDrop` becomes `Dropped` (and the layer is paused).
    /// 5s tolerates transient packet-loss spikes (Wi-Fi interference,
    /// brief congestion bursts) without dropping the layer.
    pub drop_debounce: Duration,
    /// How long the healthy signal must persist before a
    /// `PendingRestore` becomes `Wanted` (and the layer is resumed).
    /// 1s — capacity recovery is good news, react fast; the
    /// asymmetric debounce vs `drop_debounce` reflects that a
    /// premature restore self-corrects (signal flips → back to
    /// Dropped) much more cheaply than a premature drop.
    pub restore_debounce: Duration,
}

impl Default for CapacityPolicyConfig {
    fn default() -> Self {
        Self {
            fraction_lost_threshold: 0.05,
            fraction_lost_recovery: 0.02,
            drop_debounce: Duration::from_secs(5),
            restore_debounce: Duration::from_secs(1),
        }
    }
}

/// Per-(peer, RID) hysteresis state for a non-floor simulcast layer.
///
/// Four states form a four-arm cycle. `Wanted` and `Dropped` are
/// terminal-until-signal-flips; `PendingDrop` and `PendingRestore`
/// are timer states.
///
/// "Wanted" semantics for the per-peer wanted set: `Wanted` and
/// `PendingDrop` both contribute (the layer is still being produced
/// while drop is pending). `Dropped` and `PendingRestore` both
/// don't (the layer is paused while restore is pending). See
/// [`layer_state_is_wanted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerCapacityState {
    /// Layer is fully wanted; no drop pending.
    Wanted,
    /// Over-budget signal persisted; if it stays past `drop_debounce`
    /// from `since`, transition to `Dropped`. Brief recovery during
    /// this window cancels back to `Wanted`.
    PendingDrop { since: Instant },
    /// Layer is paused; not contributing to any peer's wanted set.
    Dropped,
    /// Healthy signal persisted; if it stays past `restore_debounce`
    /// from `since`, transition to `Wanted`. Over-budget during this
    /// window cancels back to `Dropped`.
    PendingRestore { since: Instant },
}

/// Pure transition for one (peer, RID) pair given the current health
/// signal and previous state. No side effects; caller owns state map.
///
/// `health: None` (no RR for this RID yet, or RR for this RID
/// dropped from the snapshot) preserves the current state — never
/// triggers a transition on the absence of signal alone. This is
/// load-bearing for new peers (no RR yet → stay `Wanted`) and for
/// RID churn (RR appearing/disappearing during renegotiation
/// shouldn't accidentally drop a layer).
pub fn step_layer_capacity_state(
    prev: LayerCapacityState,
    health: Option<&PeerLayerHealth>,
    config: &CapacityPolicyConfig,
    now: Instant,
) -> LayerCapacityState {
    let Some(h) = health else {
        return prev;
    };
    let over_budget = h.fraction_lost > config.fraction_lost_threshold;
    let healthy = h.fraction_lost <= config.fraction_lost_recovery;

    match prev {
        LayerCapacityState::Wanted if over_budget => LayerCapacityState::PendingDrop { since: now },
        LayerCapacityState::Wanted => LayerCapacityState::Wanted,

        LayerCapacityState::PendingDrop { .. } if !over_budget => {
            // Recovery during pending — cancel the drop. Note the
            // condition is `!over_budget`, not `healthy`: the
            // recovery threshold is for triggering restore *out of*
            // Dropped, not for cancelling a pending drop. Cancelling
            // on any improvement (anything ≤ threshold) avoids
            // dropping on a near-miss above threshold that
            // immediately settles.
            LayerCapacityState::Wanted
        }
        LayerCapacityState::PendingDrop { since } if now >= since + config.drop_debounce => {
            LayerCapacityState::Dropped
        }
        LayerCapacityState::PendingDrop { since } => LayerCapacityState::PendingDrop { since },

        LayerCapacityState::Dropped if healthy => LayerCapacityState::PendingRestore { since: now },
        LayerCapacityState::Dropped => LayerCapacityState::Dropped,

        LayerCapacityState::PendingRestore { .. } if !healthy => {
            // Signal stopped being clearly healthy during pending
            // restore — covers BOTH the gray-band case (above
            // recovery threshold but ≤ drop threshold) AND the
            // over-budget case (above drop threshold). Restore
            // requires the signal to remain `healthy` (≤
            // recovery) for the full debounce; any drift out of
            // healthy cancels back to Dropped without restarting
            // the drop debounce (we're already in the dropped
            // equilibrium and the signal hasn't recovered to the
            // standard the wider-hysteresis-band requires).
            //
            // Symmetric to PendingDrop's cancel-on-recovery: drop
            // cancels on any improvement (`!over_budget`); restore
            // cancels on any regression (`!healthy`).
            LayerCapacityState::Dropped
        }
        LayerCapacityState::PendingRestore { since } if now >= since + config.restore_debounce => {
            LayerCapacityState::Wanted
        }
        LayerCapacityState::PendingRestore { since } => {
            LayerCapacityState::PendingRestore { since }
        }
    }
}

/// True if a layer in this state contributes to the per-peer wanted
/// set. `Wanted` and `PendingDrop` both contribute (layer still being
/// produced); `Dropped` and `PendingRestore` both don't.
pub fn layer_state_is_wanted(state: &LayerCapacityState) -> bool {
    matches!(
        state,
        LayerCapacityState::Wanted | LayerCapacityState::PendingDrop { .. }
    )
}

/// Compute one peer's wanted-layer set from its per-RID capacity-state
/// map. Caller (4d.3c aggregator) maintains the state map across
/// ticks; this is a pure projection.
#[allow(dead_code)]
pub fn per_peer_wanted_layers(
    states: &HashMap<SimulcastRid, LayerCapacityState>,
) -> HashSet<SimulcastRid> {
    states
        .iter()
        .filter(|(_, s)| layer_state_is_wanted(s))
        .map(|(rid, _)| rid.clone())
        .collect()
}

/// Aggregate wanted-layer sets across peers — union semantics. A
/// layer is in the aggregate iff at least one peer wants it.
///
/// The aggregator's pool action set derives from comparing this
/// aggregate to the previously-applied set: layers newly absent get
/// `pause_layer`, layers newly present get `resume_layer`. Idempotent
/// either way (pool methods no-op on redundant calls).
pub fn aggregate_wanted_layers(
    per_peer: impl IntoIterator<Item = HashSet<SimulcastRid>>,
) -> HashSet<SimulcastRid> {
    let mut out = HashSet::new();
    for set in per_peer {
        out.extend(set);
    }
    out
}

// ===========================================================================
// Phase 4d.3b: TWCC aggregate-loss capacity policy
// ===========================================================================
//
// Receivers on this stack (notably WKWebView) report TWCC feedback at
// the **session aggregate** level — one sender-SSRC, one stream of
// `TransportLayerCc` packets covering all simulcast encodings — not
// per-RID. Per-layer adaptation as in [`step_layer_capacity_state`]
// requires per-layer signal, which we don't have here.
//
// The aggregate-loss policy is the cascade for that gap: under
// sustained high TWCC loss, pause the upper simulcast layers in
// order (top, then middle), keeping the floor layer always active.
// Under sustained recovery, resume in reverse order. Asymmetric
// debouncing and hysteresis between [`CapacityPolicyConfig::fraction_lost_threshold`]
// and [`CapacityPolicyConfig::fraction_lost_recovery`] prevent
// flapping at the boundary.
//
// **Why not per-(peer, RID) like the existing 4d.3c policy:** the
// existing policy assumes `PeerLayerHealth` per RID — populated from
// rtc 0.20's `RTCRemoteInboundRtpStreamStats` which doesn't actually
// fire on this stack. The aggregate-loss policy is the practical
// substitute: one signal per peer (not per layer), driving a peer-
// wide cascade rather than per-layer adaptation. Per-RID adaptation
// reactivates as a 4d.3c concern when receivers expose per-layer
// TLC.
//
// **Why not just reuse `step_layer_capacity_state` driven by the
// same aggregate signal across all non-floor RIDs:** the existing
// machine is parallel — every RID's state advances independently
// from the same signal, so they'd all enter `PendingDrop` at the
// same instant and all transition to `Dropped` at the same instant.
// That's a cliff, not a cascade. The directive calls for cascaded
// pause (top first, middle only after top has been paused for an
// additional drop_debounce) so the bandwidth pressure from pausing
// top can be observed before deciding whether middle also needs to
// go. The cascade requires explicit between-RID ordering that a
// parallel per-RID machine can't express.

/// Stable + pending positions in the aggregate-loss cascade.
///
/// Three stable positions (`AllUpperWanted`, `TopPaused`,
/// `OnlyFloor`) bracket four pending positions that drive the
/// transitions between them. The pending positions all carry their
/// `since: Instant` so the state machine can compute "this signal
/// has persisted long enough" without external timer state.
///
/// Layer naming is deliberately abstract — `top`, `mid`, `floor` —
/// so the policy can be exercised in tests without committing to a
/// specific RID identifier ("f", "h", "q" for VP8 simulcast). The
/// production wiring resolves these to concrete `SimulcastRid`s via
/// [`aggregate_state_wanted_layers`].
///
/// Initial state for a freshly-constructed peer is
/// [`AggregateLayerCapacity::AllUpperWanted`] — the encoder pool
/// produces all layers by default; no over-budget signal has been
/// observed yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateLayerCapacity {
    /// All upper layers wanted; no over-budget signal persisted.
    AllUpperWanted,
    /// Over-budget signal arrived; counting down to pause top.
    /// Cancels back to `AllUpperWanted` if the signal recovers
    /// before `drop_debounce` elapses.
    PendingPauseTop { since: Instant },
    /// Top paused; mid and floor still wanted. Equilibrium between
    /// the two cascades: enter `PendingPauseMid` if loss persists,
    /// enter `PendingResumeTop` if loss recovers cleanly. Stays here
    /// in the gray band between recovery and threshold.
    TopPaused,
    /// Top paused, loss still high after `drop_debounce` elapsed in
    /// `TopPaused`. Counting down to also pause mid. Cancels back
    /// to `TopPaused` on any improvement.
    PendingPauseMid { since: Instant },
    /// Both upper layers paused; only floor active. Loss must
    /// recover cleanly to leave this state.
    OnlyFloor,
    /// Recovery from `OnlyFloor` underway; counting down to resume
    /// mid. Cancels back to `OnlyFloor` on regression.
    PendingResumeMid { since: Instant },
    /// Recovery from `TopPaused` underway; counting down to resume
    /// top (i.e. return to `AllUpperWanted`). Cancels back to
    /// `TopPaused` on regression.
    PendingResumeTop { since: Instant },
}

/// Pure transition for one peer's aggregate-loss state given the
/// most recent [`crate::twcc_tap::TwccHealth`] reading.
/// No side effects; caller owns state.
///
/// `health = None` (no snapshot from the aggregator yet, or
/// subscriber hasn't been polled) preserves the current state —
/// never triggers a transition on absence of signal alone. This is
/// load-bearing for new peers (no TWCC yet → stay
/// `AllUpperWanted`) and for transient subscriber lag.
///
/// **Empty-window `Some(_)` readings preserve state too.** Silence
/// is not recovery: a `TwccHealth { batches: 0, ..}` or
/// `reported_packets: 0` reading represents "no TLC arrived during
/// this window," not "the link is healthy." Treating empty-Some
/// as healthy would resume upper layers under sustained feedback
/// silence, which is the opposite of what we want — silence likely
/// means the receiver itself can't get bytes through to us, so the
/// link is in worse shape than the most recent loss reading
/// suggested.
///
/// The aggregator at [`crate::twcc_tap::spawn_twcc_health_aggregator`]
/// publishes `None` for empty windows precisely so the policy
/// short-circuits via the `let Some(h) = health` arm above. The
/// `batches == 0 || reported_packets == 0` guard here is
/// defense-in-depth — even if some future code path constructs a
/// `Some(empty_health)` and feeds it in, the policy must not act
/// on it.
pub fn step_aggregate_layer_capacity(
    prev: AggregateLayerCapacity,
    health: Option<&crate::twcc_tap::TwccHealth>,
    config: &CapacityPolicyConfig,
    now: Instant,
) -> AggregateLayerCapacity {
    let Some(h) = health else {
        return prev;
    };
    if h.batches == 0 || h.reported_packets == 0 {
        return prev;
    }
    let over_budget = h.loss_fraction > config.fraction_lost_threshold;
    let healthy = h.loss_fraction <= config.fraction_lost_recovery;

    match prev {
        // ----- Stable: AllUpperWanted -----
        AggregateLayerCapacity::AllUpperWanted if over_budget => {
            AggregateLayerCapacity::PendingPauseTop { since: now }
        }
        AggregateLayerCapacity::AllUpperWanted => AggregateLayerCapacity::AllUpperWanted,

        // ----- Pending: PendingPauseTop -----
        // Cancel-on-improvement: any drop below threshold cancels.
        // (Same as `step_layer_capacity_state`'s PendingDrop arm —
        // cancelling on `!over_budget` rather than `healthy` keeps
        // a borderline-but-improving signal from triggering a drop.)
        AggregateLayerCapacity::PendingPauseTop { .. } if !over_budget => {
            AggregateLayerCapacity::AllUpperWanted
        }
        AggregateLayerCapacity::PendingPauseTop { since }
            if now >= since + config.drop_debounce =>
        {
            AggregateLayerCapacity::TopPaused
        }
        AggregateLayerCapacity::PendingPauseTop { since } => {
            AggregateLayerCapacity::PendingPauseTop { since }
        }

        // ----- Stable: TopPaused -----
        // Cascade: still over-budget after top is paused → start
        // counting down to pause mid as well.
        AggregateLayerCapacity::TopPaused if over_budget => {
            AggregateLayerCapacity::PendingPauseMid { since: now }
        }
        // Recovery: cleanly healthy → start counting down to resume
        // top. Has to be `healthy` (≤ recovery threshold), not just
        // `!over_budget`, to avoid toggling out of TopPaused on
        // gray-band readings.
        AggregateLayerCapacity::TopPaused if healthy => {
            AggregateLayerCapacity::PendingResumeTop { since: now }
        }
        AggregateLayerCapacity::TopPaused => AggregateLayerCapacity::TopPaused,

        // ----- Pending: PendingPauseMid -----
        AggregateLayerCapacity::PendingPauseMid { .. } if !over_budget => {
            AggregateLayerCapacity::TopPaused
        }
        AggregateLayerCapacity::PendingPauseMid { since }
            if now >= since + config.drop_debounce =>
        {
            AggregateLayerCapacity::OnlyFloor
        }
        AggregateLayerCapacity::PendingPauseMid { since } => {
            AggregateLayerCapacity::PendingPauseMid { since }
        }

        // ----- Pending: PendingResumeTop -----
        // Symmetric to PendingDrop's cancel-on-recovery in the
        // per-RID machine: restore cancels on any regression
        // (`!healthy`), not just `over_budget`. Restoring requires
        // a clean, persisted healthy signal across the entire
        // restore_debounce window.
        AggregateLayerCapacity::PendingResumeTop { .. } if !healthy => {
            AggregateLayerCapacity::TopPaused
        }
        AggregateLayerCapacity::PendingResumeTop { since }
            if now >= since + config.restore_debounce =>
        {
            AggregateLayerCapacity::AllUpperWanted
        }
        AggregateLayerCapacity::PendingResumeTop { since } => {
            AggregateLayerCapacity::PendingResumeTop { since }
        }

        // ----- Stable: OnlyFloor -----
        AggregateLayerCapacity::OnlyFloor if healthy => {
            AggregateLayerCapacity::PendingResumeMid { since: now }
        }
        AggregateLayerCapacity::OnlyFloor => AggregateLayerCapacity::OnlyFloor,

        // ----- Pending: PendingResumeMid -----
        AggregateLayerCapacity::PendingResumeMid { .. } if !healthy => {
            AggregateLayerCapacity::OnlyFloor
        }
        AggregateLayerCapacity::PendingResumeMid { since }
            if now >= since + config.restore_debounce =>
        {
            AggregateLayerCapacity::TopPaused
        }
        AggregateLayerCapacity::PendingResumeMid { since } => {
            AggregateLayerCapacity::PendingResumeMid { since }
        }
    }
}

/// Project an [`AggregateLayerCapacity`] state to the wanted-RID
/// set, given the cascade's upper layers in spec order (top first,
/// then mid if present, etc.).
///
/// Floor RID is always wanted while peers are present (presence
/// policy owns the zero-peer pause); this function returns only
/// the *upper* layers and is meant to be unioned with `{floor}`
/// at the caller.
///
/// "Wanted" semantics: a layer is in the set iff the encoder pool
/// should currently be producing it. Pending-pause states still
/// produce (we haven't decided to pause yet); pending-resume
/// states do not (we paused, and haven't decided to restart yet).
///
/// **Variable-arity cascade**: the state machine has 7 states
/// designed for a top + mid cascade, but `upper_layers` may be
/// shorter (e.g., 2-layer simulcast at very small dims, where
/// `vp8_simulcast` emits only `full + half` with `half` as floor —
/// only `full` remains as the upper layer). The projection
/// handles all cases:
///
/// - `AllUpperWanted` / `PendingPauseTop` → all of `upper_layers`
///   (cascade hasn't started pausing yet).
/// - `TopPaused` / `PendingPauseMid` / `PendingResumeTop` → all
///   of `upper_layers[1..]` (top dropped). For 1-layer cascades
///   this is empty — equivalent to `OnlyFloor`.
/// - `OnlyFloor` / `PendingResumeMid` → empty.
pub fn aggregate_state_wanted_upper_layers(
    state: AggregateLayerCapacity,
    upper_layers: &[SimulcastRid],
) -> HashSet<SimulcastRid> {
    match state {
        AggregateLayerCapacity::AllUpperWanted | AggregateLayerCapacity::PendingPauseTop { .. } => {
            upper_layers.iter().cloned().collect()
        }
        AggregateLayerCapacity::TopPaused
        | AggregateLayerCapacity::PendingPauseMid { .. }
        | AggregateLayerCapacity::PendingResumeTop { .. } => {
            upper_layers.iter().skip(1).cloned().collect()
        }
        AggregateLayerCapacity::OnlyFloor | AggregateLayerCapacity::PendingResumeMid { .. } => {
            HashSet::new()
        }
    }
}

// ===========================================================================
// Shared layer-action vocabulary + helpers
// ===========================================================================
//
// `CapacityAction`, `fresh_health`, and `diff_wanted_aggregate`
// are the cross-policy primitives the layer-policy coordinator
// composes per tick. They were originally introduced for the
// per-RID-RR `spawn_capacity_aggregator` (now subsumed by
// [`spawn_layer_policy_coordinator`]) and remain useful as the
// shared output type and pure diff/freshness helpers.

/// Side-effecting action the layer-policy coordinator emits at the
/// end of each tick. Production wiring at
/// [`crate::DisplaySession::start`] maps each variant to
/// [`crate::encode::pool::EncoderPool::pause_layer`] /
/// [`crate::encode::pool::EncoderPool::resume_layer`]
/// with [`crate::encode::pool::BASELINE_CODEC`] (the always-on bank:
/// VP8 simulcast on macOS/Linux, single-layer H.264 on Windows). The
/// per-RID-RR and aggregate-TWCC policies vote for a wanted set;
/// the coordinator composes via intersection and emits one
/// `CapacityAction` per layer whose actual pool state diverges
/// from the composed set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapacityAction {
    /// Pause one simulcast layer (a non-floor RID the aggregate no
    /// longer wants).
    PauseLayer(SimulcastRid),
    /// Resume one simulcast layer (a non-floor RID newly present in
    /// the aggregate). Pool's `resume_layer` already forces a
    /// keyframe on the paused→active edge per the 4d.0 review fix,
    /// so a peer waiting on this layer gets a decodable frame
    /// within one encode tick.
    ResumeLayer(SimulcastRid),
}

/// **Phase 4d.3c review fix**: returns the health entry only if its
/// RTT-measurement count is strictly greater than the previously-
/// observed count for this peer-RID. `None` from the helper means
/// "no fresh RR since last observation" — pass-through to
/// [`step_layer_capacity_state`] as "no signal," which preserves
/// the layer's current state without advancing the debounce.
///
/// **Why**: rtc 0.20 keeps surfacing the most recent RR-derived
/// values every poll until the next RR arrives. Without this
/// freshness check, a single bad RR from minutes ago would be
/// re-presented every aggregator tick and complete a 5s drop
/// debounce all on its own — even if the link recovered or the
/// peer simply stopped sending RRs. Comparing `round_trip_time_measurements`
/// (monotonically non-decreasing in rtc 0.20's RR processing
/// pipeline) against a per-(peer, RID) prev-count snapshot is the
/// freshness discriminator.
///
/// `None` input passes through as `None` — preserves the no-RR
/// contract from 4d.3a's pre-RR filter.
pub fn fresh_health(raw: Option<&PeerLayerHealth>, prev_count: u64) -> Option<&PeerLayerHealth> {
    raw.filter(|h| h.round_trip_time_measurements > prev_count)
}

/// Pure: compute the action sequence for one tick by diffing the
/// previously-applied wanted set against the current aggregate.
/// Iteration is bounded by `all_non_floor_rids` (not by either
/// HashSet) so the action ordering is stable across runs and tests.
///
/// Layers in `prev_applied` but missing from `current_aggregate` →
/// `PauseLayer`; layers in `current_aggregate` but missing from
/// `prev_applied` → `ResumeLayer`. Layers present in both, or
/// absent from both, produce no action (idempotent at the pool
/// layer either way, but skipping the no-op call keeps the
/// closure-invocation count down — useful in tests with a
/// recording sink).
pub fn diff_wanted_aggregate(
    prev_applied: &HashSet<SimulcastRid>,
    current_aggregate: &HashSet<SimulcastRid>,
    all_non_floor_rids: &[SimulcastRid],
) -> Vec<CapacityAction> {
    let mut out = Vec::new();
    for rid in all_non_floor_rids {
        let was = prev_applied.contains(rid);
        let is = current_aggregate.contains(rid);
        if was && !is {
            out.push(CapacityAction::PauseLayer(rid.clone()));
        } else if !was && is {
            out.push(CapacityAction::ResumeLayer(rid.clone()));
        }
    }
    out
}

// ===========================================================================
// Phase 4d.3b: layer-policy composition
// ===========================================================================
//
// **One coordinator owns pool.pause_layer / resume_layer.** The
// presence policy (zero-peer debounce), aggregate-TWCC policy
// (cascaded loss-driven pause), and per-RID RR policy (per-layer
// fraction-lost) are composed by intersection: a layer is wanted
// iff EVERY policy votes for it. Pause wins; resume requires every
// active policy to agree.
//
// This replaces the previous design that ran each policy as an
// independent task writing to the pool. With independent writers,
// the per-RID policy's "no signal → default Wanted" semantic would
// see a layer paused by the TWCC task and immediately resume it on
// its next tick — idempotent pool methods don't make opposite
// actions benign. The composer eliminates the conflict by
// resolving policy votes before any pool action fires, so each tick
// produces exactly one set of decisions.
//
// **Each policy votes the full current rid set when it has no
// useful signal.** That way "no signal" means "no restriction" and
// the intersection is unaffected. Policies only narrow the wanted
// set when they have a real reason to (sustained loss, sustained
// presence absence, etc.).
//
// **Per-peer state pruning on zero peers.** When `peers.is_empty()`
// the coordinator clears all per-peer subscriptions and state
// before the presence policy fires its zero-peer pause. Reconnects
// (same `PeerId`) start fresh: TWCC state at `AllUpperWanted`,
// per-RID state at `Wanted`, RTT-measurement counts at zero. No
// stale signal can re-trigger a pause on a freshly-arrived peer.

/// Compose the final wanted-layer set from per-policy wanted sets.
///
/// Intersection semantics: a layer is wanted iff EVERY input set
/// contains it. Iterates `current_rids` (not the input sets) so
/// the output is bounded to the current pool layout — a layer
/// removed by `EncoderPool::on_resize` since the policy state was
/// last refreshed never appears in the result.
///
/// `presence_active = false` short-circuits to empty (zero-peer
/// idle pauses everything, regardless of what the per-peer
/// policies might have voted before pruning).
///
/// `twcc_union` and `rr_union` are the union-across-peers wanted
/// sets from the aggregate-TWCC and per-RID-RR policies
/// respectively. Each policy returns the full `current_rids` set
/// when it has no peers to evaluate (no restriction), so the
/// intersection during a no-peers tick reduces to whatever the
/// presence policy decided.
///
/// **#57 — `pinned_layers` overrides intersection narrowing.** Each
/// peer with exactly one negotiated RID
/// ([`crate::webrtc::WebRtcPeer::active_rids`]) contributes
/// that RID to `pinned_layers`. After computing the regular
/// presence × twcc × rr intersection, those pinned RIDs are
/// unconditionally unioned into the effective wanted set (still
/// bounded by `current_rids` — pinning a RID the pool isn't
/// producing right now is silently dropped). Rationale: a peer that
/// negotiated a single RID can't fall back to the floor — its
/// WebRTC track only has one encoding, so pausing that layer
/// starves the peer rather than degrading it.
///
/// **#48 — `demanded_layers` is the hard upper bound.** The union
/// of all live peers' negotiated active RIDs
/// ([`crate::webrtc::WebRtcPeer::active_rids`]) defines
/// the set of RIDs ANY live peer can actually consume. Layers
/// outside this set are wasted CPU — the encoder produces frames
/// that no peer's WebRTC track can decode. The bound is applied
/// LAST: `effective = ((twcc∩rr) ∪ pinned) ∩ demanded`. Local
/// DisplaySlot defaults to `{f}`; opt-in multi-RID offers demand
/// `{f,h,q}`. Federated floor-RID viewers demand `{q}`, so `f`/`h`
/// pause unless another live peer can consume them. Mixed demand is
/// the union of live peers' negotiated RIDs. With zero peers, demanded and
/// effective are empty (encoders pause immediately, no
/// debounce-window-of-wasted-CPU).
///
/// The single-RID peer's pin is by construction ⊆ demanded
/// (their pin is their only negotiated RID, which is in their
/// own contribution to the union), so the demanded bound never
/// strips a pinned RID. Both invariants — pin and demand — hold
/// simultaneously.
pub fn compose_effective_wanted(
    presence_active: bool,
    twcc_union: &HashSet<SimulcastRid>,
    rr_union: &HashSet<SimulcastRid>,
    current_rids: &[SimulcastRid],
    pinned_layers: &HashSet<SimulcastRid>,
    demanded_layers: &HashSet<SimulcastRid>,
) -> HashSet<SimulcastRid> {
    if !presence_active {
        return HashSet::new();
    }
    let mut effective: HashSet<SimulcastRid> = current_rids
        .iter()
        .filter(|rid| twcc_union.contains(*rid) && rr_union.contains(*rid))
        .cloned()
        .collect();
    // #57: union in pinned RIDs (single-negotiated-RID peers must
    // keep their layer active regardless of TWCC/RR loss). Bounded
    // by current_rids so a stale pin from a since-resized pool
    // never resurrects a vanished layer.
    for rid in pinned_layers {
        if current_rids.contains(rid) {
            effective.insert(rid.clone());
        }
    }
    // #48: hard upper bound — keep only layers some live peer
    // actually demands. Applied LAST so it wins over both the
    // policy votes and the pin (though by construction pin ⊆
    // demand, so this is a no-op for pinned layers). Empty
    // demand (zero peers, or all peers somehow without RIDs)
    // collapses to empty effective — encoders pause immediately
    // rather than waiting for the presence-debounce.
    effective.retain(|rid| demanded_layers.contains(rid));
    effective
}

/// Render one policy vote set for the decision log line: members are
/// listed in `current_rids` (spec) order for deterministic output, and
/// members outside the current always-on bank (e.g. the federated RID
/// in a demand set) are summarized as an off-bank count rather than
/// silently dropped — the line must never under-report demand.
fn fmt_rid_set(set: &HashSet<SimulcastRid>, current_rids: &[SimulcastRid]) -> String {
    let mut parts: Vec<String> = current_rids
        .iter()
        .filter(|rid| set.contains(*rid))
        .map(|rid| rid.as_str().to_string())
        .collect();
    let off_bank = set.iter().filter(|rid| !current_rids.contains(rid)).count();
    if off_bank > 0 {
        parts.push(format!("+{off_bank} off-bank"));
    }
    format!("{{{}}}", parts.join(","))
}

/// One-line explanation of a layer-policy tick that produced actions:
/// the composed effective wanted set plus every input that shaped it
/// (presence, the TWCC and RR policy votes, single-RID pins, and the
/// demand bound). Logged by the coordinator alongside its
/// `PauseLayer` / `ResumeLayer` emissions so the log answers *why* a
/// layer paused, not just that it did — the startup-flake class of
/// report ("stream degraded after boot") needs the vote vector to rule
/// layer policy in or out without a reproduction.
#[allow(clippy::too_many_arguments)] // mirror of the coordinator's compose inputs, not a bundle
pub fn describe_layer_policy_decision(
    presence_active: bool,
    twcc_union: &HashSet<SimulcastRid>,
    rr_union: &HashSet<SimulcastRid>,
    pinned_layers: &HashSet<SimulcastRid>,
    demanded_layers: &HashSet<SimulcastRid>,
    effective: &HashSet<SimulcastRid>,
    current_rids: &[SimulcastRid],
) -> String {
    format!(
        "effective={} presence={} twcc={} rr={} pinned={} demanded={}",
        fmt_rid_set(effective, current_rids),
        if presence_active { "up" } else { "idle" },
        fmt_rid_set(twcc_union, current_rids),
        fmt_rid_set(rr_union, current_rids),
        fmt_rid_set(pinned_layers, current_rids),
        fmt_rid_set(demanded_layers, current_rids),
    )
}

/// Probe for a simulcast layer's paused state (`None` = the pool does
/// not know the layer). Shared by the coordinator signature and its
/// callers, which would otherwise each spell the boxed-closure type.
pub type LayerPauseProbe = Box<dyn Fn(&SimulcastRid) -> Option<bool> + Send + Sync>;

/// Injected pool access for the coordinator's **on-demand tile-standby
/// reconcile** (the on-demand sibling of the `on_action` /
/// `is_layer_paused` always-on hooks; same closure-injection rationale —
/// keeps the reconcile pure and testable without a real pool).
///
/// The always-on bank's tile standby already falls out of the #48
/// demanded-layer bound (a standby peer contributes no RIDs). On-demand
/// slots sit outside that bound — they are lease-refcounted per peer,
/// keyed `(codec, rid)` — so the coordinator reconciles them separately:
/// a subscribed slot whose **every** holder is in video standby pauses;
/// any non-standby holder resumes it (the pool forces a keyframe on the
/// paused→active edge). Holders are attributed by the peers' frozen
/// `active_codec` + `active_rids`.
pub struct OnDemandStandbyHooks {
    /// Snapshot of on-demand encoder IDs with at least one subscriber.
    /// Production: [`crate::encode::pool::EncoderPool::subscribed_on_demand_ids`].
    pub subscribed_ids: Box<dyn Fn() -> Vec<EncoderId> + Send + Sync>,
    /// Pause-state probe for one slot (`None` = slot gone — e.g. torn
    /// down between the snapshot and the probe; the reconcile skips it).
    /// Production: [`crate::encode::pool::EncoderPool::is_layer_paused`].
    pub is_paused: OnDemandPauseProbe,
    /// Apply a pause (`true`) / resume (`false`) to one slot.
    /// Production: [`crate::encode::pool::EncoderPool::pause_layer`] /
    /// [`crate::encode::pool::EncoderPool::resume_layer`].
    pub set_paused: OnDemandPauseAction,
}

/// Pause-state probe for one on-demand slot — the `(codec, rid)`-keyed
/// sibling of [`LayerPauseProbe`]. `None` = the pool no longer knows the
/// slot.
pub type OnDemandPauseProbe = Box<dyn Fn(&EncoderId) -> Option<bool> + Send + Sync>;

/// Apply a pause (`true`) / resume (`false`) to one on-demand slot.
pub type OnDemandPauseAction = Box<dyn Fn(&EncoderId, bool) + Send + Sync>;

/// ── Federated H.264 link-aware ladder ─────────────────────────────
///
/// The federated slot spawns at the loss-safe Quarter rung
/// ([`crate::encode::pool::FederatedRung`]); this policy steps it up
/// only after the link has proven healthy for a sustained window, and
/// back down the moment loss pressure appears. Health is read from the
/// same per-peer aggregate-TWCC cascade the pause policies use:
/// a fed-holder peer counts healthy only in
/// [`AggregateLayerCapacity::AllUpperWanted`] — a missing TWCC entry
/// (no feedback yet: video paused for tiles, or a fresh peer) counts
/// UNhealthy, so the ladder can only climb while video actually flows
/// and decays back toward Quarter across idle/tile stretches. With no
/// fed holders at all the rung snaps back to Quarter so the next
/// viewer starts safe.
pub const FEDERATED_UPGRADE_HEALTHY: Duration = Duration::from_secs(10);
/// Fast-start window: while the link has NEVER forced a downgrade,
/// the first sustained-healthy window is this short and jumps straight
/// to Full — an instant quarter-res first paint that sharpens within
/// ~2s on clean links. The slow 10s single-step climb applies only
/// after loss has actually been observed, where caution is earned.
pub const FEDERATED_FAST_START_HEALTHY: Duration = Duration::from_millis(1500);
/// Minimum spacing between rung changes (both directions) — an
/// eviction/rebuild per change is cheap but not free, and flapping
/// resolutions look worse than either shape.
pub const FEDERATED_LADDER_DWELL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct FederatedLadderState {
    pub rung: crate::encode::pool::FederatedRung,
    healthy_since: Option<Instant>,
    last_change: Option<Instant>,
    /// True until a loss signal forces the first downgrade; governs the
    /// fast-start jump. Reset when the last fed holder leaves — a fresh
    /// viewer session starts optimistic.
    never_downgraded: bool,
}

impl Default for FederatedLadderState {
    fn default() -> Self {
        Self {
            rung: crate::encode::pool::FederatedRung::Quarter,
            healthy_since: None,
            last_change: None,
            never_downgraded: true,
        }
    }
}

/// Advance the ladder one tick. Returns `Some(rung)` when the caller
/// should apply a re-spec (the state's rung has already moved).
pub fn advance_federated_ladder(
    state: &mut FederatedLadderState,
    any_fed_holder: bool,
    all_holders_healthy: bool,
    now: Instant,
) -> Option<crate::encode::pool::FederatedRung> {
    use crate::encode::pool::FederatedRung;
    let dwell_ok = state
        .last_change
        .is_none_or(|at| now.duration_since(at) >= FEDERATED_LADDER_DWELL);
    if !any_fed_holder {
        state.healthy_since = None;
        state.never_downgraded = true;
        if state.rung != FederatedRung::Quarter {
            state.rung = FederatedRung::Quarter;
            state.last_change = Some(now);
            return Some(state.rung);
        }
        return None;
    }
    if all_holders_healthy {
        let since = *state.healthy_since.get_or_insert(now);
        if state.rung != FederatedRung::Full {
            if state.never_downgraded && now.duration_since(since) >= FEDERATED_FAST_START_HEALTHY {
                // Fast start: no loss ever observed — jump straight to
                // Full (dwell inapplicable; this is the first change).
                state.rung = FederatedRung::Full;
                state.last_change = Some(now);
                state.healthy_since = Some(now);
                return Some(state.rung);
            }
            if !state.never_downgraded
                && dwell_ok
                && now.duration_since(since) >= FEDERATED_UPGRADE_HEALTHY
            {
                state.rung = state.rung.up();
                state.last_change = Some(now);
                state.healthy_since = Some(now);
                return Some(state.rung);
            }
        }
        None
    } else {
        state.healthy_since = None;
        if state.rung != FederatedRung::Quarter && dwell_ok {
            state.rung = state.rung.down();
            state.last_change = Some(now);
            state.never_downgraded = false;
            return Some(state.rung);
        }
        None
    }
}

/// Per-peer facts the standby reconcile needs, snapshotted while the
/// coordinator holds the peers read guard (so the reconcile itself runs
/// lock-free).
#[derive(Clone, Debug)]
pub struct PeerDemandSnapshot {
    pub video_standby: bool,
    pub active_codec: CodecKind,
    pub active_rids: Vec<SimulcastRid>,
}

/// One reconcile pass over the subscribed on-demand slots (see
/// [`OnDemandStandbyHooks`]). Pure aside from the injected hooks.
///
/// Per slot: holders = peers whose `active_codec` matches the slot's
/// codec and whose `active_rids` contain the slot's RID. A slot with no
/// attributable holder is left alone — its lifecycle belongs to the
/// lease refcount (transient teardown states, or a subscription shape
/// this attribution cannot see), and pausing an encoder some unseen
/// consumer relies on would be the starvation bug. Diffed against
/// actual pool state so an already-converged slot produces no action.
pub fn reconcile_on_demand_standby(hooks: &OnDemandStandbyHooks, peers: &[PeerDemandSnapshot]) {
    for id in (hooks.subscribed_ids)() {
        let mut holders = peers
            .iter()
            .filter(|p| p.active_codec == id.codec && p.active_rids.contains(&id.rid))
            .peekable();
        if holders.peek().is_none() {
            continue;
        }
        let wanted = holders.any(|p| !p.video_standby);
        match ((hooks.is_paused)(&id), wanted) {
            (Some(false), false) => {
                eprintln!("[layer-policy] PauseOnDemand({id})");
                (hooks.set_paused)(&id, true);
            }
            (Some(true), true) => {
                eprintln!("[layer-policy] ResumeOnDemand({id})");
                (hooks.set_paused)(&id, false);
            }
            // Converged, or the slot vanished between snapshot and probe.
            _ => {}
        }
    }
}

/// Spawn the single layer-policy coordinator for one display.
///
/// One task, three policies, one writer. Subscribes to each peer's
/// [`crate::webrtc::WebRtcPeer::subscribe_twcc_health`]
/// and
/// [`crate::webrtc::WebRtcPeer::subscribe_remote_inbound_health`]
/// watches lazily on first observation, advances per-peer state for
/// each policy on every tick, composes via intersection through
/// [`compose_effective_wanted`], diffs once against actual pool
/// state via `is_layer_paused`, and emits exactly one set of
/// pause/resume actions through `on_action`.
///
/// `get_current_rids` returns the pool's current always-on baseline
/// layer set in spec order (descending bitrate; the last entry is
/// the floor). Production wiring captures `Arc<EncoderPool>` and
/// returns `pool.always_on_ids()` filtered to
/// [`crate::encode::pool::BASELINE_CODEC`];
/// the coordinator derives floor + upper-layers from this list on
/// every tick, so a `pool.on_resize` that grows or shrinks the
/// layer set takes effect at most one tick later.
///
/// `is_layer_paused` queries the pool's actual current pause state
/// — `Some(true)` if currently paused, `Some(false)` if active,
/// `None` if no slot exists for that RID. Diffing against actual
/// state (rather than an internal `last_applied`) handles
/// `EncoderPool::on_resize` regenerating layers ACTIVE: the next
/// tick's diff sees them active and re-pauses if the policy still
/// excludes them.
///
/// `on_action` applies the requested side effect, mapping to
/// `pool.pause_layer` / `pool.resume_layer` with
/// [`crate::encode::pool::BASELINE_CODEC`].
///
/// `config` is shared across the aggregate-TWCC and per-RID-RR
/// policies — both use the same threshold/debounce constants
/// (default 0.05 / 0.02 / 5 s drop / 1 s restore).
///
/// Returned `JoinHandle` exits cleanly on `shutdown.cancelled()`.
#[allow(clippy::too_many_arguments)] // injected-dependency seam: each param is a distinct policy input, not a bundle
pub fn spawn_layer_policy_coordinator(
    display_id: u32,
    peers: Arc<RwLock<HashMap<PeerId, Arc<WebRtcPeer>>>>,
    get_current_rids: Box<dyn Fn() -> Vec<SimulcastRid> + Send + Sync>,
    is_layer_paused: LayerPauseProbe,
    on_action: Box<dyn Fn(CapacityAction) + Send + Sync>,
    on_demand: OnDemandStandbyHooks,
    on_federated_respec: Box<dyn Fn(crate::encode::pool::FederatedRung) + Send + Sync>,
    demand_kick: Arc<Notify>,
    config: CapacityPolicyConfig,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // ---- Per-policy state ----

        // Presence: same `transition`-driven debounce machine as the
        // pre-composition zero-peer aggregator. Lives on the
        // coordinator (not per-peer) because presence is a
        // display-level property.
        let mut presence_state = AggregatorState::Active;

        // Federated H.264 link-aware ladder (see advance_federated_ladder).
        let mut federated_ladder = FederatedLadderState::default();

        // Aggregate TWCC: one cascade state per peer.
        let mut twcc_state: HashMap<PeerId, AggregateLayerCapacity> = HashMap::new();
        let mut twcc_subs: HashMap<
            PeerId,
            tokio::sync::watch::Receiver<Option<crate::twcc_tap::TwccHealth>>,
        > = HashMap::new();

        // Per-RID RR: one per-(peer, RID) state, plus the
        // RTT-measurement-count snapshot the freshness filter
        // uses. Layer-set changes (resize) are tolerated by
        // pruning stale RID entries each tick — `current_rids`
        // is the source of truth.
        let mut rr_state: HashMap<(PeerId, SimulcastRid), LayerCapacityState> = HashMap::new();
        let mut rr_subs: HashMap<
            PeerId,
            tokio::sync::watch::Receiver<HashMap<SimulcastRid, PeerLayerHealth>>,
        > = HashMap::new();
        let mut prev_measurement_count: HashMap<(PeerId, SimulcastRid), u64> = HashMap::new();

        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                // Interval tick: the steady-state evaluation cadence.
                _ = tick.tick() => {}
                // Demand-edge kick from the owning display session
                // (tile-standby transitions, notably the
                // `fallback_to_video` edge): run the same evaluation
                // immediately instead of up to one TICK later, so the
                // resume (and its forced keyframe) lands before the
                // browser finishes switching surfaces. Notify has
                // one-permit semantics, so kick storms coalesce.
                _ = demand_kick.notified() => {}
            }
            let now = Instant::now();

            // ---- Snapshot peers + advance presence ----
            let current_peers = peers.read().await;
            let peer_count = current_peers.len();

            presence_state = transition(presence_state, peer_count, now);
            let presence_active = !matches!(presence_state, AggregatorState::Idle);

            // ---- Prune per-peer state on zero peers ----
            // Reconnects (same PeerId) start fresh: no stale
            // TWCC cascade or RR layer state can survive an
            // idle window.
            if peer_count == 0 {
                twcc_subs.clear();
                rr_subs.clear();
                twcc_state.clear();
                rr_state.clear();
                prev_measurement_count.clear();
            } else {
                twcc_subs.retain(|id, _| current_peers.contains_key(id));
                rr_subs.retain(|id, _| current_peers.contains_key(id));
                for (id, peer) in current_peers.iter() {
                    twcc_subs
                        .entry(*id)
                        .or_insert_with(|| peer.subscribe_twcc_health());
                    rr_subs
                        .entry(*id)
                        .or_insert_with(|| peer.subscribe_remote_inbound_health());
                }
                twcc_state.retain(|pid, _| current_peers.contains_key(pid));
                rr_state.retain(|(pid, _), _| current_peers.contains_key(pid));
                prev_measurement_count.retain(|(pid, _), _| current_peers.contains_key(pid));
            }

            // Per-peer demand facts under the read guard: standby
            // flag + frozen codec/RID identity. Pinned, demanded,
            // the on-demand reconcile, and the federated ladder all
            // derive from this one walk — ids and snapshots come from
            // the SAME iteration so zipping them stays sound.
            let (peer_ids, peer_demand): (Vec<PeerId>, Vec<PeerDemandSnapshot>) = current_peers
                .iter()
                .map(|(id, peer)| {
                    (
                        *id,
                        PeerDemandSnapshot {
                            video_standby: peer.video_standby(),
                            active_codec: peer.active_codec(),
                            active_rids: peer.active_rids().to_vec(),
                        },
                    )
                })
                .unzip();
            drop(current_peers);
            // #57: per-tick pinned-layer set. Each peer with
            // exactly one negotiated RID contributes that RID
            // to the pin set, which `compose_effective_wanted`
            // unions into the result regardless of TWCC/RR
            // loss. Multi-RID peers (`len() > 1`) don't pin —
            // they have the floor as fallback.
            //
            // Tile standby (per-peer video release): a peer whose
            // client is painting tiles consumes no video encoder
            // output, so it neither pins nor demands — its layers
            // pause unless another live, non-standby peer can
            // consume them, which is exactly the per-peer
            // isolation the demand bound already provides. It
            // still counts for presence (the peers map), so the
            // zero-peer pause semantics are untouched.
            let pinned_layers: HashSet<SimulcastRid> = peer_demand
                .iter()
                .filter(|peer| !peer.video_standby)
                .filter_map(|peer| {
                    if peer.active_rids.len() == 1 {
                        Some(peer.active_rids[0].clone())
                    } else {
                        None
                    }
                })
                .collect();
            // #48: per-tick demanded-layer set (union of every
            // live non-standby peer's negotiated active_rids).
            // The composer uses this as a hard upper bound on the
            // effective wanted set — layers outside this set
            // produce frames no live peer can decode and are
            // pure CPU waste. Zero peers (or all peers in tile
            // standby) ⇒ empty demand ⇒ effective collapses to
            // empty (encoders pause immediately).
            let demanded_layers: HashSet<SimulcastRid> = peer_demand
                .iter()
                .filter(|peer| !peer.video_standby)
                .flat_map(|peer| peer.active_rids.iter().cloned())
                .collect();

            // On-demand tile-standby reconcile. Runs before the
            // `current_rids` empty-bank early-continue: sessions
            // with an empty always-on bank (synthetic test rigs)
            // still carry on-demand slots that must pause when
            // their only holders are on tiles.
            reconcile_on_demand_standby(&on_demand, &peer_demand);

            // ---- Refresh current_rids; derive floor + upper ----
            let current_rids = get_current_rids();
            if current_rids.is_empty() {
                // No simulcast layers at all — nothing for the
                // pool actions to operate on. Per-peer state
                // would be meaningless without rids; advance
                // presence above and skip the rest.
                continue;
            }
            // Spec order: descending bitrate, last entry is
            // floor. Upper = everything before floor.
            let floor = current_rids.last().unwrap().clone();
            let upper_layers: Vec<SimulcastRid> = current_rids[..current_rids.len() - 1].to_vec();

            // ---- Aggregate-TWCC vote ----
            // No peers → no restriction (full current set).
            // With peers → step each peer's cascade state
            // against its current TWCC health, project to
            // wanted upper layers, add floor, union across
            // peers.
            let twcc_union: HashSet<SimulcastRid> = if peer_ids.is_empty() {
                current_rids.iter().cloned().collect()
            } else {
                let mut per_peer: Vec<HashSet<SimulcastRid>> = Vec::with_capacity(peer_ids.len());
                for peer_id in &peer_ids {
                    let prev = twcc_state
                        .get(peer_id)
                        .copied()
                        .unwrap_or(AggregateLayerCapacity::AllUpperWanted);
                    // SAFE: peer_subs populated from
                    // current_peers above; entry exists.
                    let health = *twcc_subs.get(peer_id).unwrap().borrow();
                    let next = step_aggregate_layer_capacity(prev, health.as_ref(), &config, now);
                    twcc_state.insert(*peer_id, next);
                    let mut wanted = aggregate_state_wanted_upper_layers(next, &upper_layers);
                    wanted.insert(floor.clone());
                    per_peer.push(wanted);
                }
                aggregate_wanted_layers(per_peer)
            };

            // ---- Federated H.264 ladder ----
            // Health = the freshly-advanced aggregate-TWCC cascade:
            // a fed holder counts healthy only at AllUpperWanted, and
            // a missing entry (no feedback yet) counts unhealthy.
            {
                let fed_rid = SimulcastRid::federated();
                let mut any_fed_holder = false;
                let mut all_holders_healthy = true;
                for (pid, demand) in peer_ids.iter().zip(peer_demand.iter()) {
                    if demand.active_codec == crate::encode::pool::CodecKind::H264
                        && demand.active_rids.contains(&fed_rid)
                    {
                        any_fed_holder = true;
                        if !matches!(
                            twcc_state.get(pid),
                            Some(AggregateLayerCapacity::AllUpperWanted)
                        ) {
                            all_holders_healthy = false;
                        }
                    }
                }
                if let Some(rung) = advance_federated_ladder(
                    &mut federated_ladder,
                    any_fed_holder,
                    all_holders_healthy,
                    now,
                ) {
                    (on_federated_respec)(rung);
                }
            }

            // ---- Per-RID RR vote ----
            // Same shape: no peers → no restriction. Per-peer
            // wanted = floor + per-RID Wanted-state-projection
            // for non-floor RIDs. Default per-RID state is
            // Wanted, so a peer with no RR ever yet votes for
            // every layer (no restriction).
            let rr_union: HashSet<SimulcastRid> = if peer_ids.is_empty() {
                current_rids.iter().cloned().collect()
            } else {
                let mut per_peer: Vec<HashSet<SimulcastRid>> = Vec::with_capacity(peer_ids.len());
                for peer_id in &peer_ids {
                    let health_map = rr_subs.get(peer_id).unwrap().borrow().clone();
                    let mut peer_wanted: HashSet<SimulcastRid> = HashSet::new();
                    peer_wanted.insert(floor.clone());
                    for rid in &upper_layers {
                        let key = (*peer_id, rid.clone());
                        let prev = rr_state
                            .get(&key)
                            .copied()
                            .unwrap_or(LayerCapacityState::Wanted);
                        let raw_health = health_map.get(rid);
                        let prev_count = prev_measurement_count.get(&key).copied().unwrap_or(0);
                        let fresh = fresh_health(raw_health, prev_count);
                        let next = step_layer_capacity_state(prev, fresh, &config, now);
                        rr_state.insert(key.clone(), next);
                        if let Some(h) = raw_health {
                            prev_measurement_count.insert(key, h.round_trip_time_measurements);
                        }
                        if layer_state_is_wanted(&next) {
                            peer_wanted.insert(rid.clone());
                        }
                    }
                    per_peer.push(peer_wanted);
                }
                aggregate_wanted_layers(per_peer)
            };

            // ---- Compose + diff + apply ----
            let effective_wanted = compose_effective_wanted(
                presence_active,
                &twcc_union,
                &rr_union,
                &current_rids,
                &pinned_layers,
                &demanded_layers,
            );

            let actual_active: HashSet<SimulcastRid> = current_rids
                .iter()
                .filter(|rid| matches!(is_layer_paused(rid), Some(false)))
                .cloned()
                .collect();

            let actions = diff_wanted_aggregate(&actual_active, &effective_wanted, &current_rids);
            if !actions.is_empty() {
                // Explain WHY alongside the PauseLayer/ResumeLayer lines
                // the actions are about to emit. Logged only on ticks
                // that change pool state, so steady state stays silent.
                eprintln!(
                    "[layer-policy] display {} decision: {}",
                    display_id,
                    describe_layer_policy_decision(
                        presence_active,
                        &twcc_union,
                        &rr_union,
                        &pinned_layers,
                        &demanded_layers,
                        &effective_wanted,
                        &current_rids,
                    ),
                );
            }
            for action in actions {
                on_action(action);
            }
        }
    })
}
