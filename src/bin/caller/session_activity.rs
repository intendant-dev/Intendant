//! Per-session activity state machine — the honest, first-hand "is the
//! model actually doing something right now" signal behind the vitals
//! `activity` section.
//!
//! Every adapter (Claude Code reader, Codex reader, Kimi server events, the native loop)
//! owns one [`ActivityMachine`] per session and feeds it
//! [`ActivityObservation`]s at the exact wire seams: our own dispatch
//! writes, stream deltas, item/tool transitions, rate-limit events, turn
//! results. The machine holds the raw state + evidence epochs and decides
//! when the *published* snapshot changed enough to re-emit — state flips
//! always, liveness heartbeats only when the epoch advanced by
//! [`HEARTBEAT_QUANTUM_SECS`] — so a minutes-long thinking block costs a
//! handful of vitals emissions, not one per delta.
//!
//! The `stalled` state is *derived*, never stored: a state whose evidence
//! includes a live byte stream carries `stalled_after_seconds`, and both
//! [`ActivityMachine::effective_state`] and the dashboard apply the same
//! rule (quiet past the threshold ⇒ stalled) to the wire epochs. States
//! without a byte-stream promise (tool execution, Codex reasoning items)
//! carry no threshold and never degrade — honest silence over a fake
//! alarm, and no per-second wire traffic either way.
//!
//! Derivation doctrine: state claims come ONLY from wire facts. In
//! particular "thinking" is claimed exactly while thinking deltas arrive
//! (Claude Code) or while the backend reports an open reasoning item
//! (Codex); it is never guessed from elapsed time, output volume, or
//! optimistic client bookkeeping.

use crate::types::{SessionActivityState, SessionActivityVitals};

/// Quiet threshold before a state that promises a live byte stream
/// (reasoning/text deltas, an awaited API response) degrades to
/// `stalled`. Streaming providers emit deltas sub-second; 20s of silence
/// on an armed stream means the call is stalled, retrying, or backing
/// off — while staying comfortably above [`HEARTBEAT_QUANTUM_SECS`] so a
/// quantized heartbeat can never false-trip it.
pub(crate) const STALL_AFTER_SECS: u32 = 20;

/// Liveness re-publish quantum: while bytes flow without a state change,
/// the published `last_stream_byte_epoch` only advances in steps of this
/// many seconds. Bounds vitals emissions to ~1 per quantum per streaming
/// session; must stay well below [`STALL_AFTER_SECS`].
pub(crate) const HEARTBEAT_QUANTUM_SECS: u64 = 5;

/// One wire fact, as observed by an adapter at its protocol seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActivityObservation {
    /// A turn was dispatched: Intendant wrote the user message (Claude
    /// Code), the backend announced `turn/started` (Codex), or the native
    /// loop is about to call the provider. Seeds the liveness epoch —
    /// the stall clock for the awaited first byte starts here.
    TurnDispatched,
    /// Reasoning began on the wire. `delta_heartbeat` says whether this
    /// backend streams reasoning bytes (Claude Code thinking deltas:
    /// yes; Codex reasoning items: no mid-item bytes are promised, so
    /// quiet must not read as stalled).
    ReasoningStarted { delta_heartbeat: bool },
    /// A live reasoning byte (Claude Code `thinking_delta`) — the only
    /// evidence that keeps a heartbeat-armed `Reasoning` claim honest.
    ReasoningDelta,
    /// Response bytes: text deltas, streamed tool-call arguments, or a
    /// response item opening.
    ResponseDelta,
    /// One or more tools are executing (also re-asserted by tool output).
    ToolsRunning,
    /// The turn's open tools (or the current stream segment) settled and
    /// the model has to be called again — back to awaiting the API.
    SegmentSettled,
    /// A liveness-only wire byte that implies no state (message_start,
    /// bookkeeping notifications).
    StreamByte,
    /// The provider reported a non-allowed rate-limit status.
    RateLimited { resets_at_epoch: Option<u64> },
    /// The provider reported the limit window allowed again.
    RateLimitCleared,
    /// The turn ended (result, turn/completed, interrupt settled, process
    /// gone) — back to idle, or to parked-on-tasks while armed background
    /// tasks remain.
    TurnSettled,
    /// The backend's armed background-task set changed (a task launched,
    /// completed, or was killed — first-hand task events only). Carries
    /// the full current set of short descriptions; an empty set drains a
    /// parked claim back to idle. Allowed between turns: a task finishing
    /// while parked is exactly the between-turn fact this tracks.
    BackgroundTasksChanged { tasks: Vec<String> },
    /// A background task's completion notification arrived while no turn
    /// was running and the backend wakes itself with a new round (probed
    /// live: the notification is followed immediately by a self-initiated
    /// API round). Re-opens the turn as awaiting-api. Ignored while a
    /// turn is already active — a mid-turn completion wakes nothing.
    WokenByTask,
}

/// Per-session activity state machine. Pure and clock-injected: every
/// entry point takes `now_epoch` (unix seconds), so tests drive it with
/// synthetic clocks and no timers exist anywhere.
#[derive(Debug, Default)]
pub(crate) struct ActivityMachine {
    state: SessionActivityState,
    since_epoch: u64,
    last_stream_byte_epoch: u64,
    delta_heartbeat: bool,
    resets_at_epoch: Option<u64>,
    turn_active: bool,
    /// Short descriptions of the backend-announced background tasks
    /// currently running (the armed set, insertion-ordered). Carried in
    /// every snapshot; grounds the `ParkedOnTasks` claim at turn end.
    background_tasks: Vec<String>,
    /// The snapshot consumers last saw; `observe` returns the next one
    /// only when it materially differs.
    published: Option<SessionActivityVitals>,
}

impl ActivityMachine {
    /// Feed one wire observation. Returns the snapshot to publish when
    /// the observable section changed (state/reset flips always; pure
    /// liveness only per [`HEARTBEAT_QUANTUM_SECS`]).
    ///
    /// Reasoning effort deliberately does NOT live here: it is a session
    /// configuration fact, carried by the vitals `config` section
    /// (`SessionConfigVitals`) — one canonical carrier on the wire.
    pub(crate) fn observe(
        &mut self,
        obs: ActivityObservation,
        now_epoch: u64,
    ) -> Option<SessionActivityVitals> {
        // Between turns only a dispatch, a wake, or a background-task
        // change means anything: ambient wire traffic (idle rate-limit
        // refreshes, bookkeeping notifications) must not resurrect an
        // activity claim. The two task observations are precisely the
        // between-turn facts the parked state exists for.
        if !self.turn_active
            && !matches!(
                obs,
                ActivityObservation::TurnDispatched
                    | ActivityObservation::BackgroundTasksChanged { .. }
                    | ActivityObservation::WokenByTask
            )
        {
            return self.maybe_publish();
        }
        match obs {
            ActivityObservation::TurnDispatched => {
                self.turn_active = true;
                self.enter(SessionActivityState::AwaitingApi, true, now_epoch);
                self.mark_byte(now_epoch);
            }
            ActivityObservation::ReasoningStarted { delta_heartbeat } => {
                self.enter(SessionActivityState::Reasoning, delta_heartbeat, now_epoch);
                self.mark_byte(now_epoch);
            }
            ActivityObservation::ReasoningDelta => {
                self.enter(SessionActivityState::Reasoning, true, now_epoch);
                self.mark_byte(now_epoch);
            }
            ActivityObservation::ResponseDelta => {
                self.enter(SessionActivityState::Responding, true, now_epoch);
                self.mark_byte(now_epoch);
            }
            ActivityObservation::ToolsRunning => {
                self.enter(SessionActivityState::ToolRunning, false, now_epoch);
                self.mark_byte(now_epoch);
            }
            ActivityObservation::SegmentSettled => {
                self.enter(SessionActivityState::AwaitingApi, true, now_epoch);
                self.mark_byte(now_epoch);
            }
            ActivityObservation::StreamByte => {
                self.mark_byte(now_epoch);
            }
            ActivityObservation::RateLimited { resets_at_epoch } => {
                self.enter(SessionActivityState::RateLimited, false, now_epoch);
                self.resets_at_epoch = resets_at_epoch;
                self.mark_byte(now_epoch);
            }
            ActivityObservation::RateLimitCleared => {
                if self.state == SessionActivityState::RateLimited {
                    // The turn is still active and the stream is not
                    // flowing yet — honestly back to awaiting the API.
                    self.enter(SessionActivityState::AwaitingApi, true, now_epoch);
                    self.mark_byte(now_epoch);
                }
            }
            ActivityObservation::TurnSettled => {
                self.turn_active = false;
                self.enter(self.settled_state(), false, now_epoch);
            }
            ActivityObservation::BackgroundTasksChanged { tasks } => {
                self.background_tasks = tasks;
                if !self.turn_active
                    && matches!(
                        self.state,
                        SessionActivityState::Idle | SessionActivityState::ParkedOnTasks
                    )
                {
                    // Between turns the set decides the claim: drain →
                    // idle, armed → parked. Mid-turn it is carried data
                    // only — the active state stands.
                    self.enter(self.settled_state(), false, now_epoch);
                }
            }
            ActivityObservation::WokenByTask => {
                if !self.turn_active {
                    // The backend opens a self-initiated round; the honest
                    // phase is awaiting the API until its bytes arrive.
                    self.turn_active = true;
                    self.enter(SessionActivityState::AwaitingApi, true, now_epoch);
                    self.mark_byte(now_epoch);
                }
            }
        }
        self.maybe_publish()
    }

    /// The honest between-turn state: parked while armed background tasks
    /// remain, idle otherwise.
    fn settled_state(&self) -> SessionActivityState {
        if self.background_tasks.is_empty() {
            SessionActivityState::Idle
        } else {
            SessionActivityState::ParkedOnTasks
        }
    }

    /// Whether a turn is currently open (dispatch/wake seen, no settle
    /// yet) — the reader's wake discriminator: a task notification with no
    /// open turn is a wake, mid-turn it is plain bookkeeping.
    pub(crate) fn turn_active(&self) -> bool {
        self.turn_active
    }

    fn enter(&mut self, state: SessionActivityState, delta_heartbeat: bool, now_epoch: u64) {
        if self.state != state {
            self.state = state;
            self.since_epoch = now_epoch;
        }
        self.delta_heartbeat = delta_heartbeat;
        if state != SessionActivityState::RateLimited {
            self.resets_at_epoch = None;
        }
    }

    fn mark_byte(&mut self, now_epoch: u64) {
        self.last_stream_byte_epoch = self.last_stream_byte_epoch.max(now_epoch);
    }

    /// The current section value (raw state — `stalled` is derived, see
    /// [`Self::effective_state`]).
    pub(crate) fn snapshot(&self) -> SessionActivityVitals {
        let stall_armed = self.delta_heartbeat
            && matches!(
                self.state,
                SessionActivityState::Reasoning
                    | SessionActivityState::Responding
                    | SessionActivityState::AwaitingApi
            );
        SessionActivityVitals {
            state: self.state,
            since_epoch: self.since_epoch,
            last_stream_byte_epoch: self.last_stream_byte_epoch,
            stalled_after_seconds: stall_armed.then_some(STALL_AFTER_SECS),
            resets_at_epoch: self.resets_at_epoch,
            background_tasks: self.background_tasks.clone(),
            // The machine only ever claims live wire facts; the
            // died-with-restart attention snapshot is published by the
            // supervision seam that observed the process die
            // (`external_supervision::mark_parked_tasks_died_with_restart`),
            // and any later publish from a live machine clears it.
            died_background_tasks: Vec::new(),
            died_tasks_cause: None,
            // Same doctrine for the auth-failure attention: published by
            // the supervision drain that classified the backend's own
            // failure lines (`external_supervision::note_backend_auth_failure`),
            // carried hub-side by `fold_backend_auth_attention`.
            auth_failure: None,
            auth_failure_backend: None,
        }
    }

    /// The state with the time degradation applied — the rule the
    /// dashboard mirrors client-side: a byte-stream-armed state quiet
    /// past its threshold reads as `Stalled` (with the silence duration
    /// derivable from `last_stream_byte_epoch`). States without a
    /// threshold never degrade. Production display derives this
    /// client-side (39-session-windows.js `deriveSessionActivity`); this
    /// twin pins the rule in the test suite.
    #[cfg(test)]
    pub(crate) fn effective_state(&self, now_epoch: u64) -> SessionActivityState {
        effective_activity_state(&self.snapshot(), now_epoch)
    }
}

/// Hub-side sticky fold for the died-with-restart attention fields
/// (`died_background_tasks` / `died_tasks_cause`): the attention snapshot
/// is published machine-externally by the supervision seam that observed
/// the backend die, while every LATER publish comes from the respawned
/// backend's fresh machine, which knows nothing of the deaths. A fresh
/// machine settling quietly to idle (the respawned CLI's empty round)
/// must not erase the attention state — only demonstrable work does: any
/// turn-state publish, or a new parked/tasks claim (arming tasks takes a
/// turn). Mirrors `SessionLog::clear_bg_park_if_live` on the durable
/// side; the two carriers resolve on the same evidence.
pub(crate) fn fold_died_tasks_attention(
    prev: Option<&SessionActivityVitals>,
    mut next: SessionActivityVitals,
) -> SessionActivityVitals {
    if next.died_background_tasks.is_empty()
        && matches!(
            next.state,
            SessionActivityState::Idle | SessionActivityState::Stalled
        )
    {
        if let Some(prev) = prev {
            if !prev.died_background_tasks.is_empty() {
                next.died_background_tasks = prev.died_background_tasks.clone();
                next.died_tasks_cause = prev.died_tasks_cause.clone();
            }
        }
    }
    next
}

/// Hub-side sticky fold for the backend auth-failure attention fields
/// (`auth_failure` / `auth_failure_backend`), the died-tasks fold's auth
/// twin with one deliberate difference: the failing round itself keeps
/// publishing turn states (`awaiting-api` while the CLI retries its 401s,
/// then `idle` when the empty round settles), so quiet turn phases must
/// not erase the claim either — only STREAMED work does. Response or
/// reasoning bytes and running tools are possible only past the
/// provider's auth gate, so those states are the demonstrable-recovery
/// evidence; `awaiting-api`/`rate-limited`/`idle`/`stalled` publishes
/// carry the attention forward. A retried sign-in shows as one honest
/// signed-out chip until the backend actually streams again.
pub(crate) fn fold_backend_auth_attention(
    prev: Option<&SessionActivityVitals>,
    mut next: SessionActivityVitals,
) -> SessionActivityVitals {
    if next.auth_failure.is_none()
        && !matches!(
            next.state,
            SessionActivityState::Reasoning
                | SessionActivityState::Responding
                | SessionActivityState::ToolRunning
                | SessionActivityState::ParkedOnTasks
        )
    {
        if let Some(prev) = prev {
            if prev.auth_failure.is_some() {
                next.auth_failure = prev.auth_failure.clone();
                next.auth_failure_backend = prev.auth_failure_backend.clone();
            }
        }
    }
    next
}

impl ActivityMachine {
    fn maybe_publish(&mut self) -> Option<SessionActivityVitals> {
        let next = self.snapshot();
        let changed = match self.published.as_ref() {
            None => next.state != SessionActivityState::Idle || next.since_epoch != 0,
            Some(prev) => {
                let liveness_moved = next
                    .last_stream_byte_epoch
                    .saturating_sub(prev.last_stream_byte_epoch)
                    >= HEARTBEAT_QUANTUM_SECS;
                let rest_changed = SessionActivityVitals {
                    last_stream_byte_epoch: prev.last_stream_byte_epoch,
                    ..next.clone()
                } != *prev;
                liveness_moved || rest_changed
            }
        };
        if !changed {
            return None;
        }
        self.published = Some(next.clone());
        Some(next)
    }
}

/// The shared stalled-degradation rule (the dashboard implements the same
/// derivation in `static/app/39-session-windows.js`; server-side it is
/// exercised only by tests, which pin it against the wire fields).
#[cfg(test)]
pub(crate) fn effective_activity_state(
    activity: &SessionActivityVitals,
    now_epoch: u64,
) -> SessionActivityState {
    if let Some(threshold) = activity.stalled_after_seconds {
        if !matches!(
            activity.state,
            SessionActivityState::Idle | SessionActivityState::RateLimited
        ) && now_epoch.saturating_sub(activity.last_stream_byte_epoch) > u64::from(threshold)
        {
            return SessionActivityState::Stalled;
        }
    }
    activity.state
}

/// Unix seconds now — the adapters' clock edge (tests inject their own).
pub(crate) fn epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Bus-publishing wrapper for the native loop: one machine per
/// `run_agent_loop` invocation, publishing hub-bound
/// [`crate::event::AppEvent::SessionActivity`] snapshots directly — the
/// native loop has no drain between it and the bus. External adapters
/// instead ride `AgentEvent::ActivityUpdate` through their drains.
pub(crate) struct ActivityPublisher {
    machine: std::sync::Mutex<ActivityMachine>,
    bus: crate::event::EventBus,
    session_id: String,
}

impl ActivityPublisher {
    pub(crate) fn new(bus: crate::event::EventBus, session_id: String) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            machine: std::sync::Mutex::new(ActivityMachine::default()),
            bus,
            session_id,
        })
    }

    pub(crate) fn observe(&self, obs: ActivityObservation) {
        let published = {
            let mut machine = match self.machine.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            machine.observe(obs, epoch_seconds())
        };
        if let Some(activity) = published {
            self.bus.send(crate::event::AppEvent::SessionActivity {
                session_id: Some(self.session_id.clone()),
                activity,
            });
        }
    }
}

/// Settles the turn when dropped, so every native loop exit path — task
/// complete, interrupt, budget stop, provider error — retires the
/// activity claim instead of leaving a phantom "responding".
pub(crate) struct ActivityTurnGuard(pub(crate) std::sync::Arc<ActivityPublisher>);

impl Drop for ActivityTurnGuard {
    fn drop(&mut self) {
        self.0.observe(ActivityObservation::TurnSettled);
    }
}
