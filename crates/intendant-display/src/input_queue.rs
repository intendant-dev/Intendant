//! Ordered browser-input queue: one bounded queue and one consumer task
//! ("pump") per display session.
//!
//! ## Why this exists (2026-07-13 display review, F1)
//!
//! The browser sends `kd`/`ku`/`md`/`mu` over reliable **ordered** WebRTC
//! data channels (and the ordered `/ws` socket), but two of the three
//! daemon input lanes used to dispatch **one `tokio::spawn` per event**,
//! racing consecutive events across runtime workers. A `kd`/`ku` inversion
//! re-injects the release before the press — a stuck auto-repeating key
//! (the historical X11 class); an `md`/`mu` inversion scrambles clicks.
//! The race window widens under host load, exactly when a user is most
//! likely to be typing "stop".
//!
//! The fix: every browser input lane pushes into this per-session queue
//! (a sync, non-blocking call — both WebRTC lanes enqueue from sans-I/O
//! `rtc` poll loops that must never block), and a single pump task drains
//! it, awaiting each `DisplayBackend::inject_input` to completion before
//! starting the next. Arrival order in = injection order out.
//!
//! ## Coalescing and overflow policy
//!
//! * **Latest-wins coalescing** applies to *absolute* pointer motion only:
//!   a `MouseMove` that lands directly behind a still-pending `MouseMove`
//!   replaces it (both carry absolute coordinates, so the intermediate
//!   position is redundant). Adjacency is required — an `mm` never jumps
//!   over a discrete event, so position-at-click semantics are preserved.
//!   `Scroll` events are **never** coalesced: their `dx`/`dy` are relative
//!   deltas, and merging two would change the total scroll distance.
//! * **Overflow** (queue at [`INPUT_QUEUE_SOFT_CAP`]): the oldest
//!   *continuous* event (`mm`/`sc`) is evicted first — losing stale pointer
//!   motion or some scroll distance is recoverable by the user, while a
//!   dropped discrete event (`kd`/`ku`/`md`/`mu`) wedges a key or button.
//!   If the backlog is entirely discrete, the queue grows past the soft cap
//!   rather than dropping a discrete event. Producers cannot apply awaited
//!   backpressure here — both WebRTC lanes push from inside sans-I/O `rtc`
//!   poll loops whose contract is "never block" (see the `try_send`
//!   commentary in `webrtc/driver.rs::drain_outputs` and
//!   `dashboard_control/wire.rs::drain_control_outputs`), so the pressure
//!   valve is bounded growth instead of an await. [`INPUT_QUEUE_HARD_CAP`]
//!   is the absolute memory bound: reaching it trips the browser-input lane,
//!   clears the pending backlog, and makes the pump synthesize releases for
//!   every possibly-held key/button before exiting. It never drops one edge
//!   and continues, which could strand a key or mouse button down.
//!
//! Authority is checked twice: each lane gates *before* `push`, so a
//! refused event never enters the queue, and the pump checks the same live
//! predicate immediately before backend injection. The second check is what
//! makes revocation discard already-buffered input instead of letting an old
//! authorized backlog execute afterward (see [`crate::gated_input_handler`]
//! and the `/ws` + dashboard-control lanes in the caller).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{input_telemetry, BrowserInputAuthorization, DisplayBackend, InputEvent};

/// Target bound for the queue. Sized for multi-second injection stalls at
/// human input rates (a fast typist plus pointer motion is well under 100
/// events/sec after `mm` coalescing) without buffering an unbounded flood.
pub(crate) const INPUT_QUEUE_SOFT_CAP: usize = 256;

/// Absolute bound. Only reachable when the backlog is entirely discrete
/// events (an all-`kd`/`ku`/`md`/`mu` queue past the soft cap), which
/// requires an injection backend wedged for tens of seconds or a hostile
/// flood on an authorized channel. Reaching this bound trips the lane and
/// requires recreating the display session before browser input resumes.
pub(crate) const INPUT_QUEUE_HARD_CAP: usize = 1024;

/// Minimum interval between overflow log lines (the counters keep exact
/// totals; the log is a heads-up, not a ledger).
const DROP_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Continuous events carry stream-like state (pointer position, scroll
/// deltas) and are the sacrificial class under overflow. Discrete events
/// are edge-triggered pairs whose loss wedges input state.
fn is_continuous(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::MouseMove { .. } | InputEvent::Scroll { .. }
    )
}

#[cfg(test)]
type InputAuthorization = Arc<dyn Fn() -> bool + Send + Sync>;

struct QueuedInput {
    event: InputEvent,
    /// `None` is reserved for the queue's own unit-test producers. Every
    /// production browser lane supplies its live transport/authority guard.
    authorization: Option<BrowserInputAuthorization>,
    admitted_authority_revision: Option<u64>,
    /// Queue epoch at admission. Every authority/transport reset advances the
    /// epoch, so an item already popped by the pump cannot become authorized
    /// again after an A -> B -> A holder transition.
    generation: u64,
}

enum PumpItem {
    Input(QueuedInput),
    Reset,
}

struct Inner {
    queue: VecDeque<QueuedInput>,
    generation: u64,
    authority_revision: Option<u64>,
    closed: bool,
    tripped: bool,
    reset_requested: bool,
    coalesced: u64,
    dropped_continuous: u64,
    dropped_discrete: u64,
    last_drop_log: Option<Instant>,
}

/// Bounded, order-preserving, mm-coalescing input queue. `push` is sync
/// and non-blocking (callable from the `rtc` data-channel receive path);
/// [`InputQueue::recv`] is the single-consumer async side.
pub(crate) struct InputQueue {
    inner: Mutex<Inner>,
    notify: tokio::sync::Notify,
    held_edges: AtomicUsize,
}

impl InputQueue {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                queue: VecDeque::new(),
                generation: 0,
                authority_revision: None,
                closed: false,
                tripped: false,
                reset_requested: false,
                coalesced: 0,
                dropped_continuous: 0,
                dropped_discrete: 0,
                last_drop_log: None,
            }),
            notify: tokio::sync::Notify::new(),
            held_edges: AtomicUsize::new(0),
        }
    }

    /// Enqueue one event, preserving arrival order. Never blocks and never
    /// awaits — safe from sync contexts (the `rtc` poll loops). Events
    /// pushed after [`InputQueue::close`] are discarded (session teardown).
    #[cfg(test)]
    pub(crate) fn push(&self, event: InputEvent) {
        let _ = self.push_guarded(event, None, None);
    }

    /// Enqueue an event together with the live authority predicate that must
    /// still hold when the pump is ready to inject it. The lane must already
    /// have checked the predicate once before calling this method.
    #[cfg(test)]
    pub(crate) fn push_authorized(&self, event: InputEvent, authorization: InputAuthorization) {
        let _ = self.push_guarded(
            event,
            Some(BrowserInputAuthorization::new(authorization)),
            None,
        );
    }

    pub(crate) fn push_browser_authorized(
        &self,
        event: InputEvent,
        authorization: BrowserInputAuthorization,
        admitted_authority_revision: Option<u64>,
    ) -> Option<u64> {
        self.push_guarded(event, Some(authorization), admitted_authority_revision)
    }

    fn push_guarded(
        &self,
        event: InputEvent,
        authorization: Option<BrowserInputAuthorization>,
        admitted_authority_revision: Option<u64>,
    ) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return None;
        }

        if let Some(admitted_revision) = admitted_authority_revision {
            match inner.authority_revision {
                Some(current) if serial_revision_precedes(current, admitted_revision) => {
                    // Couple an authority epoch change to the same ordered
                    // pump before admitting the new holder's event. This
                    // releases native state from the old holder before the
                    // new frame can inject, even if the gateway's async
                    // transition observer has not run yet.
                    Self::reset_locked(
                        &mut inner,
                        "browser input arrived under a new authority revision",
                    );
                    inner.authority_revision = Some(admitted_revision);
                }
                Some(current) if current == admitted_revision => {}
                Some(_) => {
                    // Admission raced a newer transition that already reached
                    // this queue. Reject instead of regressing the queue epoch
                    // and clearing the new holder's backlog.
                    let kind = event.wire_tag();
                    drop(inner);
                    input_telemetry::record_authority_drop(kind);
                    return None;
                }
                None => inner.authority_revision = Some(admitted_revision),
            }
        }

        let generation = inner.generation;
        let queued = QueuedInput {
            event,
            authorization,
            admitted_authority_revision,
            generation,
        };

        // Latest-wins coalescing: an absolute mouse-move directly behind a
        // still-pending mouse-move supersedes it. Tail-adjacency only —
        // never reorders relative to discrete events or scrolls.
        if matches!(&queued.event, InputEvent::MouseMove { .. })
            && matches!(
                inner.queue.back().map(|entry| &entry.event),
                Some(InputEvent::MouseMove { .. })
            )
        {
            *inner
                .queue
                .back_mut()
                .expect("back() was Some under the same lock") = queued;
            inner.coalesced = inner.coalesced.wrapping_add(1);
            drop(inner);
            input_telemetry::record_queue_coalesced();
            self.notify.notify_one();
            return Some(generation);
        }

        if inner.queue.len() >= INPUT_QUEUE_SOFT_CAP {
            if let Some(idx) = inner
                .queue
                .iter()
                .position(|entry| is_continuous(&entry.event))
            {
                // Evict the oldest continuous event to make room.
                inner.queue.remove(idx);
                inner.dropped_continuous += 1;
                Self::log_drop_throttled(&mut inner, "an old continuous event");
                input_telemetry::record_queue_dropped_continuous();
            } else if is_continuous(&queued.event) {
                // All-discrete backlog: a new continuous event is the one
                // thing we may shed while keeping the queue at the soft
                // cap — the next mm will carry a fresher position anyway.
                inner.dropped_continuous += 1;
                Self::log_drop_throttled(&mut inner, "a new continuous event");
                drop(inner);
                input_telemetry::record_queue_dropped_continuous();
                return None;
            } else if inner.queue.len() >= INPUT_QUEUE_HARD_CAP {
                // Never evict one edge and continue: if that edge is a ku/mu,
                // an already-injected kd/md remains latched. Trip the entire
                // browser-input lane; the pump releases every pessimistically
                // tracked key/button before it exits.
                inner.dropped_discrete += 1;
                input_telemetry::record_queue_dropped_discrete();
                Self::trip_locked(&mut inner, "all-discrete backlog reached the hard cap");
                drop(inner);
                self.notify.notify_one();
                return None;
            }
            // else: all-discrete backlog under the hard cap — grow past
            // the soft cap rather than drop a discrete event (the
            // producers cannot await; see module docs).
        }

        inner.queue.push_back(queued);
        drop(inner);
        self.notify.notify_one();
        Some(generation)
    }

    /// Await the next event in arrival order. Returns `None` once the
    /// queue is closed and drained. Single-consumer by design (the pump);
    /// cancel-safe — an event is only popped when the future completes.
    async fn recv(&self) -> Option<PumpItem> {
        loop {
            // Register interest BEFORE checking state so a push that lands
            // between the check and the await still wakes us.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.reset_requested {
                    inner.reset_requested = false;
                    return Some(PumpItem::Reset);
                }
                if let Some(event) = inner.queue.pop_front() {
                    return Some(PumpItem::Input(event));
                }
                if inner.closed {
                    return None;
                }
            }
            notified.as_mut().await;
        }
    }

    /// Close the queue: pending events are discarded, in-flight and future
    /// `push` calls become no-ops, and `recv` returns `None`. Idempotent.
    pub(crate) fn close(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.generation = inner.generation.wrapping_add(1);
        inner.closed = true;
        inner.reset_requested = false;
        inner.queue.clear();
        drop(inner);
        self.notify.notify_one();
    }

    /// Fail the browser-input lane closed. Pending events are discarded as a
    /// unit, future pushes are rejected, and the pump is woken so it can issue
    /// best-effort releases for every key/button it may have injected. This is
    /// intentionally terminal for the display session: without per-source
    /// queue identities, reopening the same queue could let the offending
    /// flood or revoked source resume immediately.
    pub(crate) fn trip(&self, reason: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::trip_locked(&mut inner, reason);
        drop(inner);
        self.notify.notify_one();
    }

    /// Trip only when the pump believes a key or mouse button may currently
    /// be held. Used by peer teardown: a passive viewer disconnecting should
    /// not disable input for the whole display, while a controller vanishing
    /// mid-gesture must release native state.
    pub(crate) fn trip_if_active(&self, reason: &str) {
        if self.held_edges.load(Ordering::SeqCst) > 0 {
            self.trip(reason);
        }
    }

    /// Request a recoverable safety reset when an authority holder or
    /// transport changes. Pending events are cleared, the pump releases held
    /// native edges, then the same display session can accept a newly
    /// authorized source. Unlike [`Self::trip`], this is not an overload
    /// circuit breaker and does not permanently close the queue.
    pub(crate) fn reset_if_active(&self, reason: &str) {
        if self.held_edges.load(Ordering::SeqCst) == 0 {
            return;
        }
        self.reset(reason);
    }

    pub(crate) fn reset(&self, reason: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        Self::reset_locked(&mut inner, reason);
        drop(inner);
        self.notify.notify_one();
    }

    /// Reset only if no other reset/handoff has advanced the queue since the
    /// caller observed `generation`. This makes stale source teardown unable
    /// to clear a newly authorized source's backlog or held native edge.
    pub(crate) fn reset_if_generation(&self, generation: u64, reason: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed || inner.generation != generation {
            return false;
        }
        Self::reset_locked(&mut inner, reason);
        drop(inner);
        self.notify.notify_one();
        true
    }

    /// Reset for an authority transition only when this queue has not already
    /// admitted input from that transition (or a newer one). The comparison
    /// and revision advance share the queue mutex with [`Self::push_guarded`],
    /// so exactly one side of the observer/event race performs the reset:
    ///
    /// - observer first: reset + advance, then the new event enqueues directly;
    /// - event first: its inline reset + advance wins, and the observer skips.
    ///
    /// Advancing here is load-bearing. A reset that left the old revision in
    /// place would make the first new-holder event reset the queue a second
    /// time. Treat revisions as wrapping serial numbers; a difference of less
    /// than half the `u64` range is forward, which also makes a delayed older
    /// observer unable to clear a newer holder's backlog.
    pub(crate) fn reset_before_authority_revision(
        &self,
        authority_revision: u64,
        reason: &str,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed
            || inner
                .authority_revision
                .is_some_and(|current| !serial_revision_precedes(current, authority_revision))
        {
            return false;
        }
        Self::reset_locked(&mut inner, reason);
        inner.authority_revision = Some(authority_revision);
        drop(inner);
        self.notify.notify_one();
        true
    }

    fn reset_locked(inner: &mut Inner, reason: &str) {
        inner.generation = inner.generation.wrapping_add(1);
        Self::discard_pending(inner);
        inner.reset_requested = true;
        eprintln!(
            "[display/input-queue] resetting held browser input: {reason}; \
             pending events were cleared and safety releases will run"
        );
    }

    fn trip_locked(inner: &mut Inner, reason: &str) {
        if inner.closed {
            return;
        }
        inner.generation = inner.generation.wrapping_add(1);
        Self::discard_pending(inner);
        inner.closed = true;
        inner.tripped = true;
        inner.reset_requested = false;
        eprintln!(
            "[display/input-queue] browser input tripped: {reason} \
             (totals: continuous_dropped={} discrete_dropped={} coalesced={}); \
             held keys/buttons will be released and the display session must be recreated",
            inner.dropped_continuous, inner.dropped_discrete, inner.coalesced,
        );
    }

    fn discard_pending(inner: &mut Inner) {
        let pending = std::mem::take(&mut inner.queue);
        for queued in pending {
            if is_continuous(&queued.event) {
                inner.dropped_continuous = inner.dropped_continuous.wrapping_add(1);
                input_telemetry::record_queue_dropped_continuous();
            } else {
                inner.dropped_discrete = inner.dropped_discrete.wrapping_add(1);
                input_telemetry::record_queue_dropped_discrete();
            }
        }
    }

    fn generation_is_current(&self, generation: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !inner.closed && inner.generation == generation
    }

    pub(crate) fn current_generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    fn log_drop_throttled(inner: &mut Inner, what: &str) {
        let now = Instant::now();
        let due = inner
            .last_drop_log
            .is_none_or(|last| now.duration_since(last) >= DROP_LOG_INTERVAL);
        if due {
            inner.last_drop_log = Some(now);
            eprintln!(
                "[display/input-queue] overflow: dropped {what} \
                 (totals: continuous_dropped={} discrete_dropped={} coalesced={}) — \
                 input injection is not keeping up",
                inner.dropped_continuous, inner.dropped_discrete, inner.coalesced,
            );
        }
    }

    /// Test-only snapshot of the queued events' wire tags, in order.
    #[cfg(test)]
    pub(crate) fn queued_tags(&self) -> Vec<&'static str> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue
            .iter()
            .map(|entry| entry.event.wire_tag())
            .collect()
    }

    /// Test-only queue length.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue
            .len()
    }

    #[cfg(test)]
    pub(crate) fn is_tripped(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).tripped
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }
}

/// RFC-1982-style ordering for the practically monotonic `u64` authority
/// revision. The half-range case is deliberately not considered forward:
/// reaching it would require 2^63 unseen transitions, and skipping is safer
/// than letting an ancient observer clear current input.
fn serial_revision_precedes(current: u64, candidate: u64) -> bool {
    let distance = candidate.wrapping_sub(current);
    distance != 0 && distance < (1_u64 << 63)
}

#[derive(Clone)]
struct HeldKey {
    key: String,
}

#[derive(Default)]
struct PressedState {
    keys: BTreeMap<String, HeldKey>,
    buttons: BTreeMap<u8, (f64, f64)>,
    pointer: Option<(f64, f64)>,
}

impl PressedState {
    fn len(&self) -> usize {
        self.keys.len() + self.buttons.len()
    }

    /// Record downs before awaiting the platform backend. A backend error may
    /// happen after a native event was partially posted, so pessimistically
    /// treating the edge as held is the only safe recovery posture.
    fn before_inject(&mut self, event: &InputEvent) {
        match event {
            InputEvent::KeyDown { code, key, .. } => {
                self.keys.insert(code.clone(), HeldKey { key: key.clone() });
            }
            InputEvent::MouseDown { x, y, b } => {
                self.pointer = Some((*x, *y));
                self.buttons.insert(*b, (*x, *y));
            }
            _ => {}
        }
    }

    /// Remove a held edge only after its matching release completed. Successful
    /// pointer motion updates the coordinates used by synthesized mouse-ups.
    fn after_success(&mut self, event: &InputEvent) {
        match event {
            InputEvent::KeyUp { code, .. } => {
                self.keys.remove(code);
            }
            InputEvent::MouseUp { x, y, b } => {
                self.pointer = Some((*x, *y));
                self.buttons.remove(b);
            }
            InputEvent::MouseMove { x, y, .. } | InputEvent::Scroll { x, y, .. } => {
                self.pointer = Some((*x, *y));
                for coords in self.buttons.values_mut() {
                    *coords = (*x, *y);
                }
            }
            InputEvent::MouseDown { x, y, b } => {
                self.pointer = Some((*x, *y));
                self.buttons.insert(*b, (*x, *y));
            }
            InputEvent::KeyDown { .. } => {}
        }
    }

    fn take_releases(&mut self) -> Vec<InputEvent> {
        let mut releases = Vec::with_capacity(self.keys.len() + self.buttons.len());
        for (code, held) in std::mem::take(&mut self.keys) {
            releases.push(InputEvent::KeyUp {
                code,
                key: held.key,
                // Safety release-all is an escape hatch, not a replay of the
                // key-down snapshot. In particular macOS applies these flags
                // to key-up CGEvents; stale true modifier bits can make the
                // release itself assert modifiers in the target app.
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
            });
        }
        let fallback = self.pointer.unwrap_or((0.5, 0.5));
        for (b, (x, y)) in std::mem::take(&mut self.buttons) {
            let (x, y) = if x.is_finite() && y.is_finite() {
                (x, y)
            } else {
                fallback
            };
            releases.push(InputEvent::MouseUp { x, y, b });
        }
        releases
    }

    /// Preserve only releases the backend explicitly failed. Retrying a
    /// successful key-up could interfere with a local user's later physical
    /// press; retrying the failed subset is the pessimistic safe posture.
    fn retain_failed_release(&mut self, release: &InputEvent) {
        match release {
            InputEvent::KeyUp { code, key, .. } => {
                self.keys.insert(code.clone(), HeldKey { key: key.clone() });
            }
            InputEvent::MouseUp { x, y, b } => {
                self.pointer = Some((*x, *y));
                self.buttons.insert(*b, (*x, *y));
            }
            _ => {}
        }
    }
}

async fn release_pressed(backend: &Arc<dyn DisplayBackend>, pressed: &mut PressedState) -> bool {
    let mut all_released = true;
    for release in pressed.take_releases() {
        let kind = release.wire_tag();
        input_telemetry::record_inject_started(kind);
        let started = Instant::now();
        match backend.inject_input(release.clone()).await {
            Ok(()) => input_telemetry::record_inject_completed(started.elapsed()),
            Err(error) => {
                input_telemetry::record_inject_failed(started.elapsed());
                eprintln!("[display/input] best-effort safety release failed ({kind}): {error}");
                pressed.retain_failed_release(&release);
                all_released = false;
            }
        }
    }
    all_released
}

/// Spawn the per-session input pump: the single consumer that drains an
/// [`InputQueue`] and injects each event into `backend`, sequentially, so
/// injection order equals arrival order. Exits when `shutdown` fires or
/// the queue closes. Injection failures are logged and do not stop the
/// pump. A failure advances the queue epoch, clears stale backlog, and
/// immediately attempts safety releases before accepting new input: a
/// backend can fail after partially posting an edge, including a key-up or
/// mouse-up whose source-side bookkeeping already looks balanced.
pub(crate) fn spawn_input_pump(
    queue: Arc<InputQueue>,
    backend: Arc<dyn DisplayBackend>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut pressed = PressedState::default();
        loop {
            let item = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                event = queue.recv() => match event {
                    Some(event) => event,
                    None => break,
                },
            };
            let queued = match item {
                PumpItem::Input(queued) => queued,
                PumpItem::Reset => {
                    let all_released = release_pressed(&backend, &mut pressed).await;
                    queue.held_edges.store(pressed.len(), Ordering::SeqCst);
                    if !all_released {
                        queue.trip("the platform backend failed a safety release");
                        break;
                    }
                    continue;
                }
            };
            let kind = queued.event.wire_tag();
            // Perform every rejection check before pessimistically recording
            // a down edge. Synthesizing a release for an edge that was never
            // injected could release another controller's or a local user's
            // physical key/button state.
            if !queue.generation_is_current(queued.generation)
                || queued.authorization.as_ref().is_some_and(|authorization| {
                    !authorization.remains_current(queued.admitted_authority_revision)
                })
            {
                input_telemetry::record_authority_drop(kind);
                // The event was already popped, so an authority observer may
                // have advanced the queue and admitted the replacement
                // holder's input while this task was descheduled. Only reset
                // the epoch this event came from; an unconditional reset here
                // would erase that newer backlog.
                queue.reset_if_generation(
                    queued.generation,
                    "a buffered event lost its live input epoch or authority",
                );
                continue;
            }
            pressed.before_inject(&queued.event);
            queue.held_edges.store(pressed.len(), Ordering::SeqCst);
            input_telemetry::record_inject_started(kind);
            let started = Instant::now();
            let event = queued.event;
            match backend.inject_input(event.clone()).await {
                Ok(()) => {
                    pressed.after_success(&event);
                    queue.held_edges.store(pressed.len(), Ordering::SeqCst);
                    input_telemetry::record_inject_completed(started.elapsed());
                }
                Err(e) => {
                    input_telemetry::record_inject_failed(started.elapsed());
                    eprintln!("[display/input] input injection failed ({kind}): {e}");
                    queue.reset("the platform input backend reported an injection failure");
                    let all_released = release_pressed(&backend, &mut pressed).await;
                    queue.held_edges.store(pressed.len(), Ordering::SeqCst);
                    if !all_released {
                        queue.trip("the platform backend failed a safety release");
                    }
                }
            }
        }
        // Shutdown, overload, queue closure, and live-authority loss all take
        // this path. Safety releases bypass the stale source authorization:
        // they only reduce host state and must remain possible after revoke.
        let _ = release_pressed(&backend, &mut pressed).await;
        queue.held_edges.store(pressed.len(), Ordering::SeqCst);
    })
}
