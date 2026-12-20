//! Shared event infrastructure used across all frontends
//! (MCP, control socket, web gateway, presence, dashboard control).

use crate::autonomy::ActionCategory;
use crate::types::{LogLevel, SessionCapabilities, SessionGoal};
use intendant_core::usage::TokenUsage;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static NEXT_AGENT_OUTPUT_ID: AtomicU64 = AtomicU64::new(1);
/// Process-wide allocator for every approval and structured-question rail.
///
/// Approval registries are session-scoped, but events and frontend state are
/// daemon-wide. A single allocator keeps their numeric wire ids unambiguous
/// even when several sessions block concurrently. The base leaves all legacy
/// turn/range ids below it and remains exactly representable by JavaScript.
static NEXT_APPROVAL_ID: AtomicU64 = AtomicU64::new(1 << 44);
const MAX_SAFE_WIRE_ID: u64 = (1 << 53) - 1;
const OUTBOUND_CONTEXT_SNAPSHOT_RAW_INLINE_LIMIT: usize = 128 * 1024;

pub fn next_agent_output_id() -> String {
    let seq = NEXT_AGENT_OUTPUT_ID.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    format!("ao-{millis:x}-{seq:x}")
}

pub fn next_approval_id() -> u64 {
    let id = NEXT_APPROVAL_ID.fetch_add(1, Ordering::Relaxed);
    assert!(
        id <= MAX_SAFE_WIRE_ID,
        "process exhausted the JavaScript-safe approval id space"
    );
    id
}

/// Raise the allocator's floor above `persisted`, so ids minted after this
/// call sort strictly above it. Stores that persist approval-space ids
/// across restarts (the agenda's parked asks) call this at fold time — a
/// fresh process's counter restarts at the base and could otherwise
/// re-mint a persisted rail id for an unrelated approval. Values at or
/// beyond the JavaScript-safe ceiling are ignored (a tampered log must
/// not brick the allocator).
pub fn ensure_approval_id_floor(persisted: u64) {
    if persisted >= MAX_SAFE_WIRE_ID {
        return;
    }
    NEXT_APPROVAL_ID.fetch_max(persisted + 1, Ordering::Relaxed);
}

/// Bounded memory of recently consumed approval-rail ids.
///
/// One `ControlMsg` approval decision has several concurrent consumers: the
/// gate that armed the id (a session's approval registry, or a daemon-scoped
/// bus waiter — install gate, live-audio consent, MCP ask, agenda ask)
/// resolves it, while the session supervisor's `resolve_approval` observes
/// the same broadcast and consults the pending sets. Once the id is
/// consumed, a *second* response for it (a dashboard double-send, a re-click,
/// or the supervisor simply losing the broadcast race to the waiter) matches
/// no pending set anywhere — and used to be misreported in session
/// vocabulary ("no active managed session") to owners performing
/// daemon-scoped acts. This register lets the fallthrough tell the benign
/// case ("already resolved") from the genuinely stale one.
///
/// Ids are minted once per process ([`next_approval_id`]) and resolved at
/// most once, so membership here is definitive consumption — never a live
/// pending id. Injectable so bound/edge tests never churn the process-wide
/// instance other tests read.
#[derive(Default)]
pub struct ApprovalResolutionMemory {
    ids: Mutex<std::collections::VecDeque<u64>>,
}

/// Enough to outlast any realistic duplicate/race window (entries are only
/// ever queried moments after resolution) while staying trivially bounded.
const APPROVAL_RESOLUTION_MEMORY_CAP: usize = 128;

impl ApprovalResolutionMemory {
    pub fn record(&self, id: u64) {
        if let Ok(mut ids) = self.ids.lock() {
            if ids.contains(&id) {
                return;
            }
            ids.push_back(id);
            while ids.len() > APPROVAL_RESOLUTION_MEMORY_CAP {
                ids.pop_front();
            }
        }
    }

    pub fn contains(&self, id: u64) -> bool {
        self.ids
            .lock()
            .map(|ids| ids.contains(&id))
            .unwrap_or(false)
    }
}

fn approval_resolution_memory() -> &'static ApprovalResolutionMemory {
    static MEMORY: std::sync::OnceLock<ApprovalResolutionMemory> = std::sync::OnceLock::new();
    MEMORY.get_or_init(ApprovalResolutionMemory::default)
}

/// Record `id` as consumed. Called by the bus on every `ApprovalResolved`
/// send (the single choke point every resolver already passes through), and
/// directly by daemon-scoped gate waiters *before* they drop the id from
/// their pending set — closing the window where a concurrent supervisor
/// check would find the id in neither the pending set nor this register.
pub fn record_approval_resolved(id: u64) {
    approval_resolution_memory().record(id);
}

/// Whether `id` is an approval-rail id this process already resolved.
pub fn approval_recently_resolved(id: u64) -> bool {
    approval_resolution_memory().contains(id)
}

/// Source of a context injection item.
///
/// Used by the agent loop to decide which queued injections to discard between
/// tasks.  System injections (display take/release notifications, etc.) are
/// purged when a new task starts so they don't pollute the next task's context.
/// User injections (annotations sent from the web dashboard) are preserved so
/// the agent always sees them, even if they were queued while idle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InjectionSource {
    /// Originated from a human action (annotation Send button, etc.).
    User,
    /// Generated automatically by the runtime (display grants, etc.).
    System,
}

/// A context injection item: text with optional images.
#[derive(Clone)]
pub struct ContextInjection {
    pub text: String,
    pub images: Vec<crate::conversation::ImageData>,
    pub source: InjectionSource,
    /// Optional session/thread that a queued steer is meant for.
    ///
    /// `None` preserves legacy/global behavior for non-steer injections and
    /// for any older queued steer entries that predate targeted routing.
    pub target_session_id: Option<String>,
    /// When this injection was queued by a steer, this carries the steer id so a
    /// `SteerDelivered` event can be emitted with the right correlation id
    /// when the item is eventually drained into the agent's conversation.
    ///
    /// `None` for non-steer injections (display take/release, presence
    /// annotations, etc.) — those don't participate in the steer protocol.
    pub steer_id: Option<String>,
}

impl ContextInjection {
    /// Create a text-only system injection (no images).
    pub fn text(msg: String) -> Self {
        Self {
            text: msg,
            images: vec![],
            source: InjectionSource::System,
            target_session_id: None,
            steer_id: None,
        }
    }

    /// Create a text-only user injection (no images).
    #[allow(dead_code)]
    pub fn user_text(msg: String) -> Self {
        Self {
            text: msg,
            images: vec![],
            source: InjectionSource::User,
            target_session_id: None,
            steer_id: None,
        }
    }

    /// Create a user injection that originated from a queued steer. The id
    /// round-trips back out via `AppEvent::SteerDelivered` when the item is
    /// drained so frontends can correlate their pending-steer UI.
    #[allow(dead_code)]
    pub fn text_with_steer_id(msg: String, steer_id: String) -> Self {
        Self::text_with_steer_id_for_target(msg, steer_id, None)
    }

    /// Create a queued steer injection scoped to a specific session/thread.
    pub fn text_with_steer_id_for_target(
        msg: String,
        steer_id: String,
        target_session_id: Option<String>,
    ) -> Self {
        Self {
            text: msg,
            images: vec![],
            source: InjectionSource::User,
            target_session_id,
            steer_id: Some(steer_id),
        }
    }
}

/// Shared queue for context messages to inject into the agent conversation.
/// Used by display takeover/release to notify the agent between turns,
/// and by presence to inject mid-task interjections.
pub type ContextInjectionQueue = Arc<Mutex<Vec<ContextInjection>>>;

/// Shared registry for pending approval responders.
///
/// When the agent loop needs approval, it inserts a `oneshot::Sender` here
/// keyed by approval ID, then sends an `ApprovalRequired` event (without the
/// responder). Whichever frontend resolves the approval (TUI key press, web
/// button, control socket command) removes the sender and calls `.send()`.
pub type ApprovalRegistry =
    Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<ApprovalResponse>>>>;

/// The emitter-declared class of a `TaskComplete` terminal. `Completed`
/// covers every shipped emission (including the native policy exits —
/// budget/safety-cap/denied — that the Track A occurrence ruling treats
/// as completion shapes); `Failed` is the error class an occurrence
/// journal records as `failed` (external wrapper death, exhausted
/// recovery). Typed so downstream mapping never matches reason prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskOutcome {
    #[default]
    Completed,
    Failed,
}

/// The three observable outcomes of a credential-reload respawn
/// (`BackendCredentialsReloadProgress`). `Failed` carries the respawn
/// error verbatim: the loop is about to exit on it, so this event is the
/// last honest state the session's registry row will ever serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialReloadProgress {
    Respawning,
    Done,
    Failed { error: String },
}

/// Request-scoped terminal result for one daemon-owned virtual-display
/// creation. This stays on the internal event bus: public display lifecycle
/// remains `DisplayReady` / `VirtualDisplayCreateFailed`, while synchronous
/// callers use this value to avoid consuming another concurrent request's
/// outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtualDisplayCreateOutcome {
    Created {
        display_id: u32,
        width: u32,
        height: u32,
        capture_generation: String,
    },
    Failed {
        reason: String,
    },
}

/// Request-scoped terminal result for destroying one exact daemon-owned
/// virtual-display generation. A refused result is deliberately distinct
/// from a successful no-op: callers must not treat an absent or stale
/// generation as proof that the display they created was torn down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtualDisplayDestroyOutcome {
    Destroyed {
        display_id: u32,
        capture_generation: String,
        closed_browser_workspace_ids: Vec<String>,
    },
    Refused {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualDisplayCreateWaitError {
    TimedOut,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualDisplayDestroyWaitError {
    TimedOut,
    Closed,
}

type VirtualDisplayCreateWaiters =
    Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<VirtualDisplayCreateOutcome>>>>;
type VirtualDisplayDestroyWaiters =
    Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<VirtualDisplayDestroyOutcome>>>>;

/// RAII owner for one request-scoped terminal result. Dropping a cancelled or
/// timed-out call removes its sender so abandoned MCP calls cannot accumulate
/// in the daemon.
pub struct VirtualDisplayCreateWaiter {
    request_id: String,
    waiters: VirtualDisplayCreateWaiters,
    receiver: tokio::sync::oneshot::Receiver<VirtualDisplayCreateOutcome>,
}

impl VirtualDisplayCreateWaiter {
    pub async fn wait(
        mut self,
        timeout_after: Duration,
    ) -> Result<VirtualDisplayCreateOutcome, VirtualDisplayCreateWaitError> {
        match tokio::time::timeout(timeout_after, &mut self.receiver).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(_closed)) => Err(VirtualDisplayCreateWaitError::Closed),
            Err(_elapsed) => Err(VirtualDisplayCreateWaitError::TimedOut),
        }
    }
}

impl Drop for VirtualDisplayCreateWaiter {
    fn drop(&mut self) {
        if let Ok(mut waiters) = self.waiters.lock() {
            waiters.remove(&self.request_id);
        }
    }
}

/// RAII owner for one generation-bound destroy result. Cancellation removes
/// the sender, and the serial display owner checks that liveness before it
/// performs any destructive work.
pub struct VirtualDisplayDestroyWaiter {
    request_id: String,
    waiters: VirtualDisplayDestroyWaiters,
    receiver: tokio::sync::oneshot::Receiver<VirtualDisplayDestroyOutcome>,
}

impl VirtualDisplayDestroyWaiter {
    pub async fn wait(
        mut self,
        timeout_after: Duration,
    ) -> Result<VirtualDisplayDestroyOutcome, VirtualDisplayDestroyWaitError> {
        match tokio::time::timeout(timeout_after, &mut self.receiver).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(_closed)) => Err(VirtualDisplayDestroyWaitError::Closed),
            Err(_elapsed) => Err(VirtualDisplayDestroyWaitError::TimedOut),
        }
    }
}

impl Drop for VirtualDisplayDestroyWaiter {
    fn drop(&mut self) {
        if let Ok(mut waiters) = self.waiters.lock() {
            waiters.remove(&self.request_id);
        }
    }
}

/// All events flowing through the system.
#[derive(Debug, Clone)]
pub enum AppEvent {
    // Agent loop lifecycle
    TurnStarted {
        session_id: Option<String>,
        turn: usize,
        budget_pct: f64,
        #[allow(dead_code)]
        remaining: u64,
    },
    ModelResponse {
        session_id: Option<String>,
        turn: usize,
        content: String,
        usage: TokenUsage,
        reasoning: Option<String>,
        /// Override source label in Activity tab (e.g. "Codex").
        #[allow(dead_code)]
        source: Option<String>,
    },
    /// Incremental text delta from streaming model response.
    ///
    /// `text` is `Arc<str>`: this is the highest-rate bus event (one per
    /// streamed token) and the broadcast ring clones the whole event once
    /// per subscriber, so a shared payload makes each per-subscriber clone
    /// a refcount bump instead of a heap copy of the delta text.
    ModelResponseDelta {
        session_id: Option<String>,
        text: Arc<str>,
    },
    JsonExtracted {
        preview: String,
    },
    DoneSignal {
        session_id: Option<String>,
        message: Option<String>,
    },
    AgentStarted {
        session_id: Option<String>,
        turn: usize,
        commands_preview: String,
        item_id: Option<String>,
        source: Option<String>,
        /// The backend transcript line the tool call rides on (Claude
        /// Code's envelope `uuid`) — the address the anchor-chip fork
        /// affordance cuts at. `None` for backends without per-line
        /// transcript uuids.
        message_uuid: Option<String>,
    },
    AgentOutput {
        session_id: Option<String>,
        /// Full stream content as `Arc<str>` (same rationale as
        /// `ModelResponseDelta.text`): a tool batch's stdout/stderr can run
        /// to tens of MiB, and the broadcast ring clones the whole event
        /// once per subscriber — a shared payload makes each of those
        /// clones a refcount bump instead of a heap copy. Internal
        /// consumers see the full content; the outbound wire edge
        /// (`app_event_to_outbound`) forwards a bounded preview.
        stdout: Arc<str>,
        stderr: Arc<str>,
        source: Option<String>,
        output_id: Option<String>,
        /// The originating tool call (`AgentStarted.item_id`) when the
        /// backend correlates output to calls — frontends group output
        /// under its command instead of coalescing consecutive tools.
        item_id: Option<String>,
        /// The result's own transcript line uuid (`AgentStarted.message_uuid`'s
        /// twin for the tool_result envelope).
        message_uuid: Option<String>,
    },
    SubAgentResult {
        formatted: String,
    },
    ContextManagement {
        turn: usize,
    },
    TaskComplete {
        session_id: Option<String>,
        reason: String,
        summary: Option<String>,
        /// The emitter's typed classification of the terminal: `Completed`
        /// is the shipped meaning (clean ends and the native policy exits
        /// Track A ruled as completion shapes); `Failed` marks the
        /// error-class externals (wrapper process death, exhausted
        /// recovery) so consumers that must distinguish — the agenda's
        /// occurrence journal — map a typed field instead of matching
        /// reason prose. Every emitter states its class explicitly.
        outcome: TaskOutcome,
    },
    /// User requested interruption; broadcast to agent loops so they can cancel.
    InterruptRequested {
        session_id: Option<String>,
    },
    /// User asked a supervised external session to reload its backend
    /// credentials: the supervision loop respawns the backend process
    /// in place (resume-attach on the same backend session id) so it
    /// re-reads the credential store. Mid-turn, the drain interrupts the
    /// backend first (stop semantics) and the loop applies the respawn
    /// once the turn drain returns; a live rate-limit park is cancelled
    /// with its pending re-send preserved, so queued/pending messages
    /// re-deliver after the respawn.
    ReloadBackendCredentials {
        session_id: Option<String>,
    },
    /// Typed progress of an in-place credential-reload respawn, reported
    /// by the supervised loop's apply lane at the same points as its
    /// LogEntry narration. The supervisor consumes it exactly like the
    /// phase events (`observe_lifecycle_event`) to stamp the per-session
    /// reload lifecycle it serves on `ReloadCandidate` rows — the Vault
    /// card renders THAT, never client-side request memory
    /// (reload_lifecycle_is_daemon_owned_and_served).
    BackendCredentialsReloadProgress {
        session_id: Option<String>,
        progress: CredentialReloadProgress,
    },
    /// A dashboard sign-in ceremony for an external backend completed:
    /// the credential store now holds `account`'s credentials (`None`
    /// when the provider's status probe stated no label). `source` is the
    /// backend-kind vocabulary (`AgentBackend::as_short_str`). The vitals
    /// hub consumes this to open a new credential era for the backend —
    /// sessions spawned or credential-reloaded from here on report their
    /// rate-limit windows under the new account instead of overwriting
    /// the old one's. Two producers, one meaning: the sign-in ceremonies
    /// (`auth_ceremony::announce_ceremony_success`) and the out-of-band
    /// credential watch (`credential_watch`), which announces the same
    /// era boundary for changes made directly at the backend CLI.
    BackendCredentialAccount {
        source: String,
        account: Option<String>,
    },
    /// User requested that a managed session stop completely. External-agent
    /// loops listen for this and shut down their backend process.
    SessionStopRequested {
        session_id: Option<String>,
        reason: String,
    },
    /// The agent turn was interrupted. Emitted by the loop once cancellation completes.
    Interrupted {
        session_id: Option<String>,
        reason: String,
    },

    // ---- Mid-turn steering (interjection) ----
    /// User requested mid-turn steering. Re-emitted by the task dispatcher
    /// from `ControlMsg::Steer`. Agent loops subscribe to this and either
    /// call `ExternalAgent::steer_turn()` (for backends that support it) or
    /// fall back to queuing onto `context_injection`.
    ///
    /// `id` is always a String (empty = no correlation). This keeps
    /// downstream consumers simple — they never need to deal with a
    /// missing id, and comparing `id.is_empty()` is cheap.
    SteerRequested {
        session_id: Option<String>,
        text: String,
        id: String,
    },
    /// Native steering was accepted by the active backend/runtime. This only
    /// means the backend accepted responsibility for applying it at a runtime
    /// checkpoint; it does not prove the model has seen it yet.
    SteerAccepted {
        session_id: Option<String>,
        id: String,
        /// Short human-readable detail for UI display, e.g. "Codex injected
        /// the message into the running turn — awaiting the model's next
        /// activity".
        reason: String,
    },
    /// Mid-turn steering could not be delivered natively by the current
    /// backend and fell back to non-native follow-up delivery. For native
    /// Intendant sessions this means `context_injection`; for external
    /// backends it may be an immediate follow-up turn. Paired with a later
    /// `SteerDelivered { mid_turn: false }` when the follow-up is sent.
    SteerQueued {
        session_id: Option<String>,
        id: String,
        /// Short human-readable explanation of why the queue fallback was
        /// used (e.g. "native mid-turn steering failed; queued as follow-up").
        reason: String,
    },
    /// Steering was observed in the agent conversation. `mid_turn = true`
    /// means a native backend reported the steered user message in the active
    /// conversation; `mid_turn = false` means a queued item was drained at
    /// turn boundary and delivered as part of the next user message.
    SteerDelivered {
        session_id: Option<String>,
        id: String,
        mid_turn: bool,
    },
    /// User/admin requested that queued steer state be cleared. Agent loops
    /// consume this to remove matching in-memory queue entries and retire the
    /// pending dashboard row with `SteerCancelled`.
    SteerCancelRequested {
        session_id: Option<String>,
        id: Option<String>,
        reason: String,
    },
    /// A queued or pending steer was explicitly cancelled/cleared. This is a
    /// terminal UI state distinct from delivery: the prompt should no longer be
    /// shown as waiting, but Intendant is not claiming the agent saw it.
    SteerCancelled {
        session_id: Option<String>,
        id: String,
        reason: String,
    },
    /// A cancel arrived but nothing was left to cancel — the steer already
    /// delivered, drained into a follow-up, or was handed to the runtime.
    /// Distinct from `SteerCancelled` so the dashboard never reports a
    /// clear that did not happen (the old handler fabricated a
    /// `SteerCancelled` here and the text still reached the model).
    SteerCancelFailed {
        session_id: Option<String>,
        id: String,
        reason: String,
    },
    /// Ordinary follow-up lifecycle for targets that cannot be steered
    /// mid-turn. Frontends use this to show "queued for next turn" rather
    /// than making a subagent appear unresponsive while the parent loop is
    /// still draining the current child turn.
    FollowUpStatus {
        session_id: Option<String>,
        id: String,
        text: Option<String>,
        status: String,
        reason: Option<String>,
    },
    /// User-message edit lifecycle for external sessions. This is separate
    /// from ordinary follow-up status because edits target a specific active
    /// user turn and may first need to attach an external backend.
    UserMessageEditStatus {
        session_id: Option<String>,
        user_turn_index: u32,
        status: String,
        message: String,
    },
    /// User/admin requested that a queued ordinary follow-up be cleared before
    /// the target session consumes it for the next turn.
    FollowUpCancelRequested {
        session_id: Option<String>,
        id: Option<String>,
        reason: String,
    },
    /// Internal request to send a follow-up to a backend-native child thread
    /// without waiting for the parent session's next turn. The active external
    /// agent drain consumes this directly; browsers only see FollowUpStatus.
    ExternalFollowUpRequested {
        session_id: String,
        text: String,
        attachments: crate::dto::UserAttachments,
        follow_up_id: Option<String>,
    },
    SessionStarted {
        session_id: String,
        task: Option<String>,
    },
    /// Peer-delegation delivery receipt: the session supervisor accepted a
    /// `StartTask` that carried a `delegation_id` and dispatched it as
    /// `session_id`. Broadcast to every connected client as
    /// `OutboundEvent::TaskReceived`; the delegating daemon's federation
    /// transport correlates it back to the in-flight
    /// `PeerOp::DelegateTask` (see `peer::transport::intendant`).
    /// Re-emitted verbatim (same `session_id`) when a duplicate
    /// `delegation_id` is deduped instead of dispatched.
    TaskReceived {
        delegation_id: String,
        session_id: String,
    },
    /// Links an Intendant wrapper/log session to a backend-native
    /// session/thread id. Frontends use this to route backend-specific actions
    /// without confusing the wrapper UUID with the provider's own id.
    SessionIdentity {
        session_id: String,
        source: String,
        backend_session_id: String,
    },
    /// Links two visible sessions so frontends can draw parent/child
    /// relationship affordances. `relationship` is intentionally stringly
    /// typed for cross-backend reuse: known values include "side", "fork",
    /// and "subagent".
    SessionRelationship {
        parent_session_id: String,
        child_session_id: String,
        relationship: String,
        ephemeral: bool,
    },
    /// Outcome of a `ForkSessionAtAnchor` request: the child session id on
    /// success, or the error. `request_id` echoes the request's
    /// correlation id so frontends can pair the result to their action.
    SessionForkResult {
        request_id: Option<String>,
        parent_session_id: String,
        child_session_id: Option<String>,
        source: String,
        relationship: String,
        anchor_summary: String,
        error: Option<String>,
    },
    /// Describes which frontend actions are supported for a visible session.
    /// Synthetic child sessions can use this to expose follow-ups while
    /// disabling controls the underlying backend cannot honor for that target.
    SessionCapabilities {
        session_id: String,
        capabilities: SessionCapabilities,
    },
    SessionGoal {
        session_id: String,
        goal: Option<SessionGoal>,
    },
    /// A session's backend published a pull request (Claude Code
    /// `system:code_change_published`). Sticky per-session display state
    /// like `SessionGoal`: broadcast, log-persisted, replayed. `pr.url`
    /// is already validated (or stripped) by the emitting drain.
    SessionPrPublished {
        session_id: String,
        pr: crate::types::SessionPublishedPr,
    },
    /// Per-session vitals (git / prompt-cache / rate limits) from the
    /// daemon-side producers; frontends render chips from the latest value.
    SessionVitals {
        session_id: String,
        vitals: crate::types::SessionVitals,
    },
    /// One backend's honest activity snapshot (wire-fact state machine in
    /// `session_activity.rs`), keyed like `UsageSnapshot` by whatever id
    /// the producer runs under. Hub-internal: the vitals hub folds it into
    /// the session's `SessionVitals.activity` section, which is what
    /// reaches frontends and the session log — this event itself has no
    /// outbound twin and is never persisted.
    SessionActivity {
        session_id: Option<String>,
        activity: crate::types::SessionActivityVitals,
    },
    /// A backend reported its provider rate-limit windows (Claude Code
    /// `rate_limit_event`, Codex `account/rateLimits/updated`), delivered
    /// at the report itself instead of riding the next usage snapshot — a
    /// rejected turn produces no usage, and a between-turns warning would
    /// otherwise wait for the next call. Keyed like `UsageSnapshot`.
    /// Hub-internal like `SessionActivity`: the vitals hub folds it into
    /// `SessionVitals.limits` (and its per-backend account view), which is
    /// what reaches frontends — no outbound twin, never persisted.
    SessionRateLimits {
        session_id: Option<String>,
        windows: Vec<crate::types::SessionLimitWindow>,
    },
    /// Billing authority of a successfully created Claude Code process.
    /// Hub-internal: saved-but-unapplied settings cannot change a running
    /// session's quota scope. Only the resulting SessionVitals is published.
    SessionClaudeAuthMode {
        session_id: String,
        backend_session_id: Option<String>,
        auth_mode: crate::project::ClaudeAuthMode,
    },
    /// Partial session-config facts (model / effort / permission mode)
    /// from a backend's protocol seams — launch config, init echoes,
    /// mid-session switches. Hub-internal like `SessionActivity`: the
    /// vitals hub folds fields sticky into `SessionVitals.config`, which
    /// is the outbound and session-logged carrier.
    SessionConfigFacts {
        session_id: Option<String>,
        facts: crate::types::SessionConfigVitals,
    },
    /// Disk-recovered session facts from the boot/resume vitals hydrator
    /// (`session_vitals_restore`): recorded launch config + backend
    /// transcript tail, provenance-stamped. Hub-internal like
    /// `SessionConfigFacts` — the hub folds it fill-if-absent (live
    /// producers always win) into `SessionVitals`, the outbound and
    /// session-logged carrier; this event itself has no outbound twin
    /// and is never persisted. Boxed: the payload carries several vitals
    /// sections and rides a clone-per-subscriber broadcast.
    SessionRecoveredFacts {
        session_id: Option<String>,
        facts: Box<crate::dto::RecoveredSessionFacts>,
    },
    SessionAttached {
        session_id: String,
        source: String,
    },
    SessionEnded {
        session_id: String,
        reason: String,
        /// Structured failure class the UI can act on without parsing
        /// prose (e.g. "unfueled" → an Add-API-keys action; "no_project"
        /// → the project picker). None for normal ends and unclassified
        /// errors.
        error_kind: Option<String>,
    },
    DebugScreenReady {
        display_id: u32,
    },
    DebugScreenTornDown {
        display_id: u32,
    },
    BudgetWarning {
        pct: f64,
        remaining: u64,
    },
    BudgetExhausted {
        remaining: u64,
    },
    SafetyCapReached,
    LoopError(String),

    // askHuman
    HumanQuestionDetected {
        question: String,
    },
    HumanResponseSent,

    // Autonomy / approval
    ApprovalRequired {
        session_id: Option<String>,
        id: u64,
        command_preview: String,
        category: ActionCategory,
    },
    /// The agent asks the human structured question(s). Shares the approval
    /// id space and registry, but is a request for *input*, not permission:
    /// autonomy policy never auto-resolves it. Resolved by
    /// `ControlMsg::AnswerQuestion` (or deny/skip to dismiss), reported back
    /// as `ApprovalResolved`. Re-emitted with the same `id` when the hold
    /// state flips (`ControlMsg::HoldQuestion`) — same-id re-emissions are
    /// refreshes, not new questions (frontends update in place, the
    /// attention nudge dedups by id).
    UserQuestionRequired {
        session_id: Option<String>,
        id: u64,
        questions: Vec<crate::types::UserQuestion>,
        /// Wall-clock instant the asking waiter gives up (unix ms). `None`
        /// when no daemon-side deadline exists (external backends wait on
        /// their own) or while the question is held open.
        expires_at_ms: Option<u64>,
        /// User held the question open: the waiter's deadline is suspended
        /// until a `HoldQuestion { held: false }` resumes it.
        held: bool,
    },
    ApprovalResolved {
        session_id: Option<String>,
        id: u64,
        action: String,
    },
    /// Fire-and-forget agent→user notification (`notify_user`). Display
    /// only: rendered by dashboards (toast + transcript row), persisted to
    /// the session log for replay, never injected into any model context,
    /// and never blocking. `urgency` escalates delivery (attention center,
    /// Connect nudge) — see [`crate::types::NotificationUrgency`].
    /// Collision-radar flag transition for a supervised session (Track C
    /// §2.8, R8), emitted by the daemon radar task when the session's
    /// ALERT overlap set first appears (`raised`) and when it clears or
    /// the session goes away (`resolved`). `id` is the flag's stable
    /// identity — the session's coordination space key — so a resolve
    /// always retracts the raise it pairs with. Display-only: frontends
    /// map it to the retractable `radar` attention kind; the external
    /// ALERT steer lane polls radar state on its own cooldown-gated
    /// cadence and never keys deliveries off this event.
    CoordinationRadar {
        session_id: String,
        id: String,
        state: crate::types::CoordinationRadarState,
    },
    UserNotification {
        session_id: Option<String>,
        id: String,
        title: Option<String>,
        text: String,
        urgency: crate::types::NotificationUrgency,
        ts: u64,
    },

    // Vision display ready
    DisplayReady {
        display_id: u32,
        width: u32,
        height: u32,
        /// Whether agents may see this display (mirrors
        /// [`crate::display::DisplaySession::agent_visible`]). `false`
        /// marks a private user view: consumers that surface displays to
        /// agents or peers (presence display list, peer upcasters,
        /// recording auto-start) must skip it; only authority-checked
        /// owner/root dashboards use it to render the "private view" chip.
        agent_visible: bool,
    },

    /// Resolution changed on a live display (e.g. monitor mode switch, scale
    /// factor change).  Emitted by the capture bridge when incoming frame
    /// dimensions diverge from the current encoder dimensions.
    DisplayResize {
        display_id: u32,
        width: u32,
        height: u32,
    },

    // Display takeover
    DisplayTaken {
        display_id: u32,
    },
    DisplayReleased {
        display_id: u32,
        note: Option<String>,
    },

    // Display capture lost (backend crashed or portal session ended)
    DisplayCaptureLost {
        display_id: u32,
        /// Generation of a daemon-owned virtual display when this public
        /// retirement was validated against one. `None` for ordinary user or
        /// agent-owned display sessions. Internal lifecycle consumers use it
        /// to ignore a delayed retirement after an id has been reused.
        capture_generation: Option<String>,
        reason: String,
    },

    /// Capture loss raised by a generation-bound daemon-owned virtual display.
    /// This is internal lifecycle input: the serial display owner validates
    /// the generation before emitting the public `DisplayCaptureLost` event.
    VirtualDisplayCaptureLost {
        display_id: u32,
        capture_generation: String,
        reason: String,
    },

    /// Asynchronous first-frame readiness result for one daemon-owned virtual
    /// display. The slow wait never runs on the serial display-intent owner.
    VirtualDisplayCaptureReadiness {
        display_id: u32,
        capture_generation: String,
        ready: bool,
        reason: Option<String>,
    },

    /// A virtual-display create request failed before any display lifecycle
    /// existed. Deliberately carries no display id: consumers must never
    /// interpret this as capture loss or tear down a registered session.
    VirtualDisplayCreateFailed {
        reason: String,
    },

    /// The OS screen-share approval dialog has been raised on the guest
    /// desktop and we're waiting for the user to approve. The dashboard
    /// surfaces this as a banner so a remote user (e.g. via the web UI)
    /// knows to look at the physical display, not just sit on a blank
    /// video tab.  Cleared by `DisplayReady` (success) or
    /// `DisplayCaptureLost` (timeout / denial).
    DisplayApprovalPending {
        display_id: u32,
        backend: &'static str,
    },
    /// One successfully executed computer-use action on a display —
    /// emitted by [`crate::computer_use::CuActionObserver`] for the
    /// dashboard's live action overlays and per-display feed. EPHEMERAL by
    /// design: broadcast-lane only, never session-logged, never replayed
    /// (the Activity log carries the durable CU trace).
    CuActionExecuted {
        /// Unique id (`cu-<ts>-<seq>`) — the browser's dual-lane dedupe key.
        event_id: String,
        session_id: Option<String>,
        display_id: u32,
        /// Action vocabulary: `left_click`, `type`, `screenshot`, … — see
        /// `computer_use::cu_action_kind`.
        kind: String,
        /// Action point in display pixel space, when the action has one.
        x: Option<i32>,
        y: Option<i32>,
        /// Resolution the coordinates are relative to (0 = unknown; viewers
        /// fall back to the stream's intrinsic dimensions).
        ref_w: u32,
        ref_h: u32,
        /// Short raw call string for the feed (`left_click(612, 233)`).
        raw: String,
        /// Unix milliseconds at execution.
        ts: u64,
    },
    /// Agent-requested visual collaboration state for the dashboard.
    ///
    /// This is intentionally presentation-level: it does not grant input
    /// authority or mutate display sessions. Browsers use it to foreground a
    /// display, render a focus box, and expose a user-clickable input button
    /// when an agent asks for cooperation.
    SharedView {
        session_id: Option<String>,
        action: String,
        display_target: Option<String>,
        display_id: Option<u32>,
        reason: Option<String>,
        region: Option<crate::types::SharedViewRegion>,
        note: Option<String>,
    },

    // User session display grant/revoke
    UserDisplayGranted {
        /// The display ID that was granted.  0 = primary (default).
        display_id: u32,
        /// `true` = the classic grant: the display is shared with agents
        /// for computer use (and the autonomy user-display grant is set
        /// by the emitter). `false` = a private user view ("View this
        /// machine"): the capture session streams to the owner's
        /// dashboards only and stays out of every agent-facing lookup.
        /// A `true` grant upgrades an existing private view in place.
        agent_visible: bool,
    },
    UserDisplayRevoked {
        /// The display ID being revoked.  0 = primary (default).
        display_id: u32,
        note: Option<String>,
    },

    /// A scoped agent rang the user-display doorbell
    /// (`request_user_display`): dashboards raise the dedicated popup.
    /// Deliberately NOT `ApprovalRequired` — display requests never share
    /// the approval id space, so `approve`/`approve_all`/autonomy rules
    /// cannot reach them; the only resolution is
    /// `ControlMsg::ResolveDisplayRequest` from an owner surface.
    DisplayRequestRaised {
        session_id: Option<String>,
        /// Request id in the display-request registry's own id space.
        id: u64,
        /// "view" | "view_and_control" (crate::display_requests vocabulary).
        access: String,
        /// Short agent-provided justification shown verbatim to the user.
        reason: String,
        /// When the requesting tool call stops waiting (unix ms) — the
        /// popup auto-expires then.
        expires_unix_ms: u64,
    },
    /// A display request left the pending set: the user decided
    /// ("approved" / "denied" / "denied_for_session"), the wait window
    /// elapsed ("timeout"), or the requesting session ended ("cancelled").
    /// Dashboards drop the popup and the attention chain clears the item.
    DisplayRequestResolved {
        session_id: Option<String>,
        id: u64,
        outcome: String,
        /// Granted access level, present on "approved".
        access: Option<String>,
        /// Granted duration ("this_session" | "15m" | "until_revoked"),
        /// present on "approved".
        duration: Option<String>,
    },

    /// Browser workspace lifecycle/lease update. Browser workspaces are
    /// addressable browser-control surfaces (CDP/Playwright/Agent Browser now,
    /// federated peers later) and are intentionally separate from global
    /// desktop display input.
    BrowserWorkspaceChanged {
        kind: String,
        #[allow(dead_code)]
        workspace: Option<crate::dto::BrowserWorkspace>,
        #[allow(dead_code)]
        workspace_id: Option<String>,
        #[allow(dead_code)]
        message: Option<String>,
    },

    // Recording lifecycle
    RecordingStarted {
        stream_name: String,
    },
    RecordingStopped {
        stream_name: String,
    },
    RecordingError {
        stream_name: String,
        message: String,
    },
    RecordingDeleted {
        stream_name: String,
    },

    // Session directory changed (MCP per-task isolation)
    SessionDirChanged {
        path: std::path::PathBuf,
    },

    // Control socket
    ControlCommand(ControlMsg),

    // Auto-approved command visibility
    AutoApproved {
        preview: String,
    },

    // Presence layer token usage update
    PresenceUsageUpdate {
        total_tokens: u64,
        context_window: u64,
        usage_pct: f64,
        provider: String,
        model: String,
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
        cache_creation_tokens: u64,
    },

    // Live model (Gemini Live / OpenAI Realtime) usage update from browser
    LiveUsageUpdate {
        provider: String,
        model: String,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
        total_tokens: u64,
        thinking_tokens: u64,
        input_text_tokens: u64,
        input_audio_tokens: u64,
        input_image_tokens: u64,
        cached_text_tokens: u64,
        cached_audio_tokens: u64,
        cached_image_tokens: u64,
        output_text_tokens: u64,
        output_audio_tokens: u64,
    },

    /// Presence layer log message (shown in TUI log panel).
    /// `level` controls visibility: None defaults to Info.
    PresenceLog {
        message: String,
        #[allow(dead_code)]
        level: Option<LogLevel>,
        /// Presence interaction turn (for log grouping/collapse).
        turn: Option<usize>,
    },

    // Round lifecycle
    RoundComplete {
        session_id: Option<String>,
        round: usize,
        turns_in_round: usize,
        /// Length of the native `Conversation.messages` at the end of this
        /// round. Populated only when emitted from the native agent loop;
        /// the external-agent paths emit `None` because their conversation
        /// state lives inside the backend process (Codex thread, CC/Gemini
        /// session) rather than in a `Conversation` struct.
        ///
        /// The file watcher stores this on `HistoryRound.native_message_count`
        /// so a conversation-rollback request can truncate back to that
        /// length when rolling back to this round.
        native_message_count: Option<u32>,
        /// Effective project root of the session that completed the round
        /// (the emitter's `Project.root` / working root). The file
        /// watcher's round listener routes on it: a round for a DIFFERENT
        /// root (a worktree sub-agent, an external session elsewhere)
        /// skips that watcher's stat walk + round persist entirely, while
        /// `None` — an emitter that cannot resolve a root, or a replayed
        /// log — fails open and records as before. In-process routing
        /// metadata only: deliberately not mirrored to `OutboundEvent`.
        project_root: Option<std::path::PathBuf>,
    },

    /// Presence layer responded — switch to follow-up mode without logging
    /// a fake round completion. Emitted by the response forwarder after each
    /// presence narration so the user can type a follow-up.
    PresenceReady,

    /// Browser-side presence connected — server-side presence should pause.
    PresenceConnected {
        server_session_id: Option<String>,
        last_event_seq: u64,
        /// Live model provider name (e.g. "gemini", "openai").
        live_provider: Option<String>,
        /// Live model name (e.g. "gemini-2.5-flash-native-audio-preview-12-2025").
        live_model: Option<String>,
    },
    /// Browser-side presence disconnected — server-side presence should resume.
    PresenceDisconnected,
    /// Voice transcript log from browser presence model.
    VoiceLog {
        text: String,
        seq: u64,
        tool_context: Option<String>,
    },
    /// Context checkpoint received from browser presence model.
    PresenceCheckpointReceived {
        summary: String,
        last_event_seq: u64,
    },
    /// Diagnostic from browser voice/presence layer (errors, silence, disconnects).
    VoiceDiagnostic {
        kind: String,
        detail: String,
    },
    /// The ChatGPT voice lane's backing model was rerouted mid-call by
    /// the provider (`model/rerouted`). Feeds the named
    /// `PresenceEvent::VoiceModelRerouted` through the presence pump
    /// (N5: mid-call reroutes stay visible; per-start resolved
    /// surfacing rides `voice_status`).
    VoiceModelRerouted {
        from_model: String,
        to_model: String,
        reason: Option<String>,
    },

    // Live audio sub-agent lifecycle
    LiveAudioStarted {
        id: String,
        provider: String,
    },
    LiveAudioProgress {
        id: String,
        state: String,
        elapsed_secs: f64,
        transcript_preview: String,
    },
    LiveAudioCompleted {
        id: String,
        status: String,
        quarantine_count: usize,
    },

    /// Server-side transcription of user speech (from Whisper API).
    UserTranscript {
        text: String,
        seq: u64,
    },

    /// Computed usage snapshot (emitted by TUI after accumulating tokens).
    UsageSnapshot {
        session_id: Option<String>,
        main: crate::frontend::ModelUsageSnapshot,
        presence: Option<crate::frontend::ModelUsageSnapshot>,
    },
    /// Parsed, otherwise raw model-context snapshot for dashboard inspection.
    ContextSnapshot {
        session_id: Option<String>,
        source: String,
        label: String,
        request_id: Option<String>,
        request_index: Option<u64>,
        turn: Option<usize>,
        format: String,
        token_count: Option<u64>,
        token_count_kind: Option<String>,
        context_window: Option<u64>,
        hard_context_window: Option<u64>,
        item_count: Option<usize>,
        /// The whole serialized provider request context — multi-MB for a
        /// long session. `Arc`'d so the broadcast ring slot and every
        /// subscriber's `AppEvent::clone` share one allocation instead of
        /// deep-copying the payload per subscriber.
        raw: Arc<serde_json::Value>,
    },

    /// Proactive status broadcast (emitted on turn start, phase change, etc.)
    StatusUpdate {
        turn: usize,
        phase: String,
        autonomy: String,
        session_id: String,
        task: String,
    },

    /// Emitted when the external agent backend changes (via Settings dropdown).
    /// Broadcasted by the ControlPlane after updating shared state.
    ExternalAgentChanged {
        agent: Option<String>,
    },

    /// Emitted when the daemon-level autonomy switch changes.
    AutonomyChanged {
        autonomy: String,
    },

    /// Emitted by the capacity monitor whenever the daemon-wide capacity
    /// view changes (memory-pressure stage, probe health, or the
    /// resident/queue/park census). Cached for late joiners: an idle
    /// pressured daemon must still show its state to a fresh browser.
    CapacityState {
        view: crate::capacity::CapacityView,
    },

    /// Emitted by the control plane when a `ControlMsg::CodexThreadAction`
    /// arrives, so the daemon-side action watcher (which owns the
    /// persistent agent) can pick it up. Carries the dispatched action and
    /// its params — one-way, no ack on this variant. The watcher emits a
    /// `CodexThreadActionResult` after the agent call returns.
    CodexThreadActionRequested {
        request_id: String,
        session_id: Option<String>,
        action: String,
        params: serde_json::Value,
        origin: Option<String>,
    },

    /// Emitted by the daemon-side action watcher after a CodexThreadAction
    /// has been executed (or failed). `success=true` → message is an
    /// informational status line; `success=false` → message is the error
    /// surfaced to the caller. Dashboard consumes to flash a toast.
    ///
    /// `record_id` carries the durable context-rewind record id for a
    /// successful `rewind_context` (and is `None` for failures and every
    /// other action), so consumers like the MCP pressure tracker don't have
    /// to parse it back out of the human-readable `message`.
    CodexThreadActionResult {
        session_id: Option<String>,
        action: String,
        success: bool,
        message: String,
        record_id: Option<String>,
    },

    /// Emitted after a generic session rename is persisted or rejected.
    SessionRenameResult {
        session_id: String,
        source: Option<String>,
        name: Option<String>,
        success: bool,
        message: String,
    },

    /// Emitted after a per-session external-agent launch config save is
    /// persisted or rejected. The dashboard waits for this before closing the
    /// launch-config modal so a failed/partial write cannot look successful.
    SessionAgentConfigResult {
        session_id: String,
        /// Echo the exact save request so delayed or other-client results
        /// cannot acknowledge a different billing selection.
        request_id: Option<String>,
        source: String,
        backend_session_id: Option<String>,
        intendant_session_id: Option<String>,
        persisted_session_ids: Vec<String>,
        success: bool,
        message: String,
    },

    /// Emitted when one or more fields of the Codex runtime configuration
    /// change. Fields not included in the event are unchanged from the
    /// previous state. Broadcast by the control plane; consumed by the
    /// dashboard's Control sub-tab to refresh its displayed values.
    ///
    /// The `_cleared` booleans distinguish "unchanged" (field None, bool
    /// false) from "explicitly set to empty / use Codex default" (field
    /// None, bool true). `Option<Option<_>>` would be cleaner in Rust
    /// but doesn't round-trip through our JSON as obviously.
    CodexConfigChanged {
        command: Option<String>,
        managed_command: Option<String>,
        managed_command_cleared: bool,
        sandbox: Option<String>,
        approval_policy: Option<String>,
        model: Option<String>,
        model_cleared: bool,
        reasoning_effort: Option<String>,
        reasoning_effort_cleared: bool,
        service_tier: Option<String>,
        service_tier_cleared: bool,
        web_search: Option<bool>,
        network_access: Option<bool>,
        writable_roots: Option<Vec<String>>,
        managed_context: Option<String>,
        context_archive: Option<String>,
    },

    /// Emitted when one or more Claude Code runtime fields change. Mirror of
    /// `GeminiConfigChanged` — fields omitted were not touched,
    /// `model_cleared`/`effort_cleared` distinguish "no change" from
    /// "override removed".
    ClaudeConfigChanged {
        model: Option<String>,
        model_cleared: bool,
        effort: Option<String>,
        effort_cleared: bool,
        permission_mode: Option<String>,
        allowed_tools: Option<Vec<String>>,
    },

    /// Emitted when one or more Kimi runtime fields change.
    KimiConfigChanged {
        command: Option<String>,
        model: Option<String>,
        model_cleared: bool,
        thinking: Option<String>,
        thinking_cleared: bool,
        permission_mode: Option<String>,
        plan_mode: Option<bool>,
        swarm_mode: Option<bool>,
        /// Exact active-tool set. `Some([])` intentionally disables every
        /// optional tool; `None` is unchanged unless
        /// `allowed_tools_cleared` is true.
        allowed_tools: Option<Vec<String>>,
        /// True only when the override was explicitly removed so Kimi should
        /// use its native profile defaults.
        allowed_tools_cleared: bool,
    },

    /// Log entry broadcast to external consumers (web UI, control socket).
    /// Emitted by the TUI's `log_sourced` for events without their own
    /// `OutboundEvent` variant, and by backend code (e.g.
    /// `emit_task_dispatched_log`) so dispatch-style messages reach external
    /// consumers in headless mode where no TUI is running.
    LogEntry {
        session_id: Option<String>,
        level: String,
        source: String,
        content: String,
        turn: Option<usize>,
    },
    /// Display-only session note posted by an agent (`post_session_note`
    /// MCP tool / `intendant ctl session note`). Presentation rail only:
    /// broadcast to frontends and persisted to the session log, never
    /// injected into any model conversation (that path is
    /// [`ContextInjection`]). Attachments reference blobs already
    /// committed to the session upload store.
    SessionNote {
        session_id: Option<String>,
        note_id: String,
        text: String,
        attachments: Vec<crate::types::SessionNoteAttachment>,
        source: Option<String>,
        /// Unix epoch milliseconds when the note was posted.
        ts: u64,
    },
    /// Active user-message edit rewound already-rendered session context.
    UserMessageRewind {
        session_id: Option<String>,
        user_turn_index: u32,
        turns_removed: u32,
    },

    /// Editable user-message log entry for managed external sessions.
    ///
    /// This keeps the ordinary log surface generic while carrying the session
    /// and user-turn metadata the dashboard needs to request a Codex-style
    /// rewind and replacement.
    UserMessageLog {
        session_id: Option<String>,
        content: String,
        user_turn_index: Option<u32>,
        user_turn_revision: Option<u32>,
        replacement_for_user_turn_index: Option<u32>,
        /// Renderable upload refs for attachments delivered with this
        /// message (upload-backed only; frame grabs mint no ref). Display
        /// metadata: the dashboard shows a thumbnail strip on the row.
        attachments: Vec<crate::types::SessionNoteAttachment>,
    },

    /// Display transport pipeline metrics snapshot.
    DisplayMetrics {
        snapshot: crate::display::DisplayMetricsSnapshot,
    },

    /// A file in the project directory was created, modified, or deleted.
    FileChanged {
        path: String,
        kind: crate::file_watcher::FileChangeKind,
        lines_added: u32,
        lines_removed: u32,
    },

    /// Structured write-activity signal: the file paths a session's tool
    /// call is about to mutate (Write/Edit/file-op shapes), verbatim as the
    /// tool input stated them. Emitted only where the pipeline knows the
    /// paths structurally — the native loop's parsed command batch, the
    /// external drain's file-change items — never recovered from rendered
    /// previews or log text. Feeds the git-vitals activity-locus tracker
    /// (`session_vitals`): when a session's recent writes resolve inside a
    /// different git checkout than its registered project root, the git
    /// chip's probe target follows the activity. The tracker ignores
    /// relative entries (they resolve against the registered root anyway).
    /// Internal event: not broadcast to frontends, not persisted.
    SessionFileActivity {
        session_id: Option<String>,
        paths: Vec<String>,
    },

    /// The session's backend stated its effective working directory
    /// first-hand (Claude Code's `system:init` `cwd` echo, Codex's
    /// applied thread settings). Seeds the git-vitals activity locus
    /// authoritatively — unlike `SessionFileActivity`'s write-path
    /// heuristic, the probe target switches immediately, so the git chip
    /// measures the checkout the backend says it works in from the next
    /// tick. Internal event: not broadcast to frontends, not persisted.
    SessionCwdAnnounced {
        session_id: Option<String>,
        cwd: String,
    },

    /// The session's backend reported performing a version-control
    /// operation — Claude Code's `system:vcs_state_changed` (2.1.216+):
    /// `kind` is the backend's verb (commit / push / merge / rebase, open
    /// vocabulary), `cwd` its own statement of the checkout involved. A
    /// freshness hint with two consumers: the git-vitals maintainer seeds
    /// the probe locus from `cwd` (first-hand, like `SessionCwdAnnounced`)
    /// and wakes the prober so the git chip updates ahead of the poll
    /// tick, and the broadcast twin (`OutboundEvent::SessionVcsChanged`)
    /// lets an open Changes tab refetch — the only push invalidation an
    /// external session working outside the daemon's watched project root
    /// gets. Git itself remains the source of truth; the payload is never
    /// folded into state.
    SessionVcsActivity {
        session_id: Option<String>,
        kind: String,
        cwd: Option<String>,
    },

    /// A user-uploaded file was committed to the upload store. Emitted by
    /// the `POST /api/upload` handler after the bytes land on disk. The
    /// dashboard keeps a list of these to let the user attach one or more
    /// to the next task (as `"upload:<id>"` strings in
    /// `ControlMsg::StartTask.attachments`).
    UploadReady {
        descriptor: crate::upload_store::UploadDescriptor,
    },
    /// A previously-uploaded file was deleted from the store. Mirror of
    /// `UploadReady`.
    UploadDeleted {
        /// Descriptor id (stable across browsers).
        id: String,
    },

    // ---- File snapshot history (per-round) ----
    /// A new per-round snapshot was recorded.
    SnapshotCreated {
        round_id: u64,
    },
    /// The project tree was rolled back to a prior round.
    RolledBack {
        from_id: u64,
        to_id: u64,
        files_reverted: u32,
    },
    /// `current_head_id` advanced forward along the linear history.
    Redone {
        to_id: u64,
    },
    /// Abandoned branches were pruned and orphaned blobs GC'd.
    HistoryPruned {
        branches_removed: u32,
        bytes_freed: u64,
    },

    // ---- Conversation rollback ----
    /// Emitted by the web gateway's rollback handler when the user
    /// requested `revert_conversation: true`. The active agent loop
    /// (native via `run_agent_loop` / `run_with_presence`, or the
    /// external-agent drain) subscribes to the bus and handles this by
    /// truncating / session-resetting its conversation state, then
    /// emits `ConversationRolledBack` with the result.
    ///
    /// The handler looks up the round's stored `native_message_count`
    /// (from `HistoryRound`) and `turn_count`; both are passed through
    /// here so the consumer doesn't have to look them up again.
    ConversationRollbackRequested {
        /// Target session. `None` preserves the legacy shape: the
        /// daemon's current/boot session (the headless outer loop).
        /// `Some(id)` targets a supervised session's parked drain, which
        /// resolves the round from its own ledger — delivery is
        /// drain-time (a mid-round session is not listening; the
        /// dashboard observes `ConversationRolledBack` for completion,
        /// as it already does on the legacy path).
        session_id: Option<String>,
        /// The round we are rolling back to. Echoed through to the
        /// completion event for UI correlation.
        round_id: u64,
        /// For the native agent: truncate `Conversation.messages` to
        /// this length. `None` for rollbacks targeting external-agent
        /// rounds (those fall back to backend rollback or session reset).
        target_native_message_count: Option<u32>,
        /// Number of turns that occurred between the current head and
        /// the target round. Passed through to external-agent backends
        /// that accept a `numTurns` parameter (Codex).
        turns_to_drop: u32,
    },

    /// Conversation was rolled back to a specific round.
    ConversationRolledBack {
        /// The session that rolled back; `None` = the legacy
        /// current-session shape.
        session_id: Option<String>,
        round_id: u64,
        /// Number of messages/turns removed from the conversation.
        /// Semantics are backend-dependent:
        ///   - native/Codex: turns dropped from the conversation tail.
        ///   - session-reset backends: best-effort estimate (the count
        ///     passed in `turns_to_drop`).
        turns_removed: u32,
        /// Which backend performed the rollback: `"native"`, `"codex"`,
        /// `"claude-code"`, `"kimi"`, or retired-history `"gemini"`.
        backend: String,
        /// How the rollback was performed: `"truncated"` for the native
        /// agent, Codex's `thread/rollback`, and Kimi's native `undo`, or
        /// `"session-reset"` for backends (CC, retired Gemini) that don't
        /// expose a protocol-level rollback and re-initialize the session
        /// from scratch.
        method: String,
    },

    /// The agenda ledger changed (item added, patched, or transitioned).
    /// Carries the item as it now stands plus fresh counts so frontends
    /// update live without refetching, and the op-log seq of the op that
    /// produced it — the same cursor space list responses report — so a
    /// client can advance its resume cursor (`max(cursor, seq + 1)`)
    /// instead of guessing (Track AS).
    AgendaChanged {
        item: crate::dto::AgendaItem,
        counts: crate::dto::AgendaCounts,
        seq: u64,
    },

    /// An external-agent availability re-probe observed an `installed`
    /// flip (a backend CLI appeared or vanished mid-run — the owner
    /// brew-installing codex without restarting the daemon). Carries the
    /// fresh `/api/external-agents` rows so every open dashboard repaints
    /// its new-session picker and Vault sign-in cards without refetching
    /// or user action. Emitted only on change by the availability
    /// serving cache (`web_gateway::settings`), never per request.
    ExternalAgentsChanged {
        agents: serde_json::Value,
    },

    /// A recorded outcome on an agenda-backed rich ask: an answer resolved
    /// the item, or a dismissal/administrative close marked it. Emitted
    /// exactly once per accepted op by the agenda handle (the item's single
    /// writer) — command intake refuses re-answers and repeat transitions,
    /// so consumers may treat each event as a fresh outcome. The session
    /// supervisor consumes it on the lossless intent lane to deliver the
    /// outcome into the still-live asking session as ordinary follow-up
    /// input at a turn boundary.
    AgendaAskOutcome {
        /// The item as it stands after the op (carries the ask payload,
        /// the asking session in `provenance`, and the answer when
        /// `action` is `"answer"`).
        item: crate::dto::AgendaItem,
        /// `"answer"`, a rail dismissal verb (`"skip"`, `"deny"`,
        /// `"approve"`, `"approve_all"`), or an administrative close
        /// (`"complete"`, `"retire"`).
        action: String,
        /// A live blocking `ask_user` waiter held the ask when the outcome
        /// was recorded: that waiter returns the outcome inline as its tool
        /// result, so session delivery must not duplicate it. Stamped by
        /// the handle at emission time — the waiter deregisters only after
        /// observing the outcome, so the stamp cannot race the waiter's
        /// return.
        inline_waiter: bool,
    },

    /// The Memory plane admitted a write (a claim was proposed). Carries
    /// the provenance-labeled view so frontends update live without
    /// refetching. The view is quoted DATA for rendering (§6.5), never
    /// instructions.
    MemoryChanged {
        claim: crate::dto::ClaimView,
    },

    /// 1 Hz heartbeat from [`spawn_tick_timer`]. Only the stdio MCP event
    /// listener consumes it (stuck-phase detection), and only MCP mode
    /// spawns the timer.
    Tick,
}

fn context_snapshot_raw_is_compact(raw: &serde_json::Value) -> bool {
    raw.pointer("/_intendant_context/archive_mode")
        .and_then(|v| v.as_str())
        == Some("summary")
        || raw.pointer("/summary/kind").and_then(|v| v.as_str()) == Some("compact_context_snapshot")
        || raw.get("summary_parts").is_some()
}

fn mark_context_snapshot_exact_available(raw: &mut serde_json::Value) {
    if let Some(context) = raw
        .get_mut("_intendant_context")
        .and_then(|value| value.as_object_mut())
    {
        context.insert("raw_archived".to_string(), serde_json::Value::Bool(true));
        context.insert("raw_omitted".to_string(), serde_json::Value::Bool(true));
        context.insert(
            "exact_replay_available".to_string(),
            serde_json::Value::Bool(true),
        );
    }
    if let Some(summary) = raw
        .get_mut("summary")
        .and_then(|value| value.as_object_mut())
    {
        summary.insert("raw_omitted".to_string(), serde_json::Value::Bool(true));
        summary.insert(
            "exact_replay_available".to_string(),
            serde_json::Value::Bool(true),
        );
    }
}

fn compact_context_snapshot_raw_for_outbound(
    raw: &serde_json::Value,
    request_id: Option<&str>,
    request_index: Option<u64>,
    format: &str,
) -> serde_json::Value {
    if context_snapshot_raw_is_compact(raw) {
        return raw.clone();
    }
    // Serialize exactly once: the same bytes decide the inline limit AND
    // feed the summary's len/hash fields. This used to serialize the
    // multi-MB tree once just for `.len()`, deep-clone it for a by-value
    // summary call that only borrowed it, and re-serialize it a second
    // time inside for the same len/hash.
    let raw_bytes = match serde_json::to_vec(raw) {
        Ok(bytes) => bytes,
        Err(_) => raw.to_string().into_bytes(),
    };
    if raw_bytes.len() <= OUTBOUND_CONTEXT_SNAPSHOT_RAW_INLINE_LIMIT {
        return raw.clone();
    }

    let request_id = request_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("live");
    let request_index = request_index.unwrap_or(0);
    let mut compact = serde_json::json!({
        "_intendant_context": {
            "archive_mode": "summary",
            "raw_archived": false,
            "raw_bytes": raw_bytes.len(),
            "request_id": request_id,
            "request_index": request_index,
            "format": format,
        },
        "summary": {
            "kind": "compact_context_snapshot",
            "raw_bytes": raw_bytes.len(),
            "part_count": 0,
            "exact_replay_available": false,
        },
        "summary_parts": [],
    });
    mark_context_snapshot_exact_available(&mut compact);
    compact
}

/// Response from the approval system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalResponse {
    Approve,
    Skip,
    Deny,
    ApproveAll,
    /// Structured reply to a `UserQuestionRequired` prompt: question text →
    /// chosen option label(s) (multi-select joined with ", ") or free text.
    /// Only meaningful for question ids; a command approval receiving this
    /// fails closed (denied).
    Answer {
        answers: std::collections::HashMap<String, String>,
    },
}

/// The optional agent-launch configuration vocabulary shared by every
/// session-creating lane: `CreateSession`'s one-shot config fields,
/// `StartTask`'s additive twin (flattened, so the wire fields read exactly
/// like `CreateSession`'s), and the agenda manifest's `agent_config` block.
/// Field names, types, and inherit-vs-pin semantics are exactly
/// `CreateSession`'s — `None` inherits the daemon default at launch
/// (explicit per-create value → daemon default setting → backend default).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentLaunchConfig {
    /// Backend selection: "internal", "codex", "claude-code", "kimi", or "pi".
    /// Omitted means the configured default backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Executable path or command name for the selected external agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_command: Option<String>,
    /// Claude Code launch pins (claude-code sessions only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_permission_mode: Option<String>,
    /// Reasoning-effort level (`crate::project::CLAUDE_EFFORTS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_effort: Option<String>,
    /// Claude Code billing authority: subscription or api-key.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::project::deserialize_optional_claude_auth_mode"
    )]
    #[schemars(with = "Option<crate::project::ClaudeAuthMode>")]
    pub claude_auth_mode: Option<String>,
    /// Kimi launch pins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kimi_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kimi_thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kimi_permission_mode: Option<String>,
    /// Same sentinel vocabulary as `CreateSession.kimi_allowed_tools`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kimi_allowed_tools: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kimi_plan_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kimi_swarm_mode: Option<bool>,
    /// Antigravity ACP model for this launch. Omission inherits [agent.agy].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_model: Option<String>,
    /// Pi launch pins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_thinking: Option<String>,
    /// Same sentinel vocabulary as `CreateSession.pi_allowed_tools`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_allowed_tools: Option<String>,
    /// Codex launch pins (codex sessions only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_sandbox: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_approval_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_managed_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_context_archive: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_service_tier: Option<String>,
    /// Session-dial override layer (Track AD S1): typed, owner-signed,
    /// sticky for the session's life. Backend-neutral — it governs the
    /// daemon-side decision points (autonomy level, per-category approval
    /// rules under the live global deny floor, notify ceiling, ask grade),
    /// so it applies to internal and external sessions alike. `None`
    /// inherits the live global layer per knob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dial: Option<crate::autonomy::DialConfig>,
}

impl AgentLaunchConfig {
    /// True when no field carries a value — the legacy wire shape. The
    /// hosted-control action wall pins StartTask on this, so the
    /// exhaustive destructuring is deliberate: a new field extends the
    /// fail-closed pin at compile time instead of shipping unexamined.
    pub fn is_empty(&self) -> bool {
        let Self {
            agent,
            agent_command,
            claude_model,
            claude_permission_mode,
            claude_effort,
            claude_auth_mode,
            kimi_model,
            kimi_thinking,
            kimi_permission_mode,
            kimi_allowed_tools,
            kimi_plan_mode,
            kimi_swarm_mode,
            agy_model,
            pi_model,
            pi_thinking,
            pi_allowed_tools,
            codex_model,
            codex_reasoning_effort,
            codex_sandbox,
            codex_approval_policy,
            codex_managed_context,
            codex_context_archive,
            codex_service_tier,
            dial,
        } = self;
        agent.is_none()
            && agent_command.is_none()
            && claude_model.is_none()
            && claude_permission_mode.is_none()
            && claude_effort.is_none()
            && claude_auth_mode.is_none()
            && kimi_model.is_none()
            && kimi_thinking.is_none()
            && kimi_permission_mode.is_none()
            && kimi_allowed_tools.is_none()
            && kimi_plan_mode.is_none()
            && kimi_swarm_mode.is_none()
            && agy_model.is_none()
            && pi_model.is_none()
            && pi_thinking.is_none()
            && pi_allowed_tools.is_none()
            && codex_model.is_none()
            && codex_reasoning_effort.is_none()
            && codex_sandbox.is_none()
            && codex_approval_policy.is_none()
            && codex_managed_context.is_none()
            && codex_context_archive.is_none()
            && codex_service_tier.is_none()
            // A dial-bearing config is NON-empty even when the dial itself
            // is all-None: the hosted-control action wall keys on this, and
            // an unexpected `dial` key must fail closed, not slip through.
            && dial.is_none()
    }
}

/// Commands received from the Unix control socket, MCP, and web gateway.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ControlMsg {
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    Usage,
    Approve {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        id: u64,
    },
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        id: u64,
    },
    Skip {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        id: u64,
    },
    ApproveAll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        id: u64,
    },
    /// Answer a pending `user_question` prompt: question text → chosen
    /// option label(s) (multi-select joined with ", ") or free text.
    /// Routes through the approval registry under the same `id`.
    AnswerQuestion {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        id: u64,
        #[serde(default)]
        answers: std::collections::HashMap<String, String>,
        /// Structured per-question selections (question text → chosen
        /// option labels, unjoined). Additive: `answers` remains the
        /// authoritative legacy form; this preserves labels that contain
        /// the ", " join sequence and feeds the per-question result.
        #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
        selections: std::collections::HashMap<String, Vec<String>>,
        /// Per-question follow-up text (question text → what the user
        /// wrote back). A follow-up may accompany an answer or stand in
        /// for one — a question submitted with only a follow-up waives
        /// its pick minimum, and the agent addresses it in chat or with a
        /// narrowed re-ask.
        #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
        followups: std::collections::HashMap<String, String>,
        /// Per-question preview annotations (question text → notes
        /// anchored to that question's preview cards by label).
        #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
        annotations: std::collections::HashMap<String, Vec<crate::types::QuestionAnnotation>>,
    },
    /// Hold a pending `user_question` open (suspend its expiry) or resume
    /// its countdown. Strictly weaker than `AnswerQuestion` — it changes
    /// when a question may time out, never what it answers — and rides the
    /// same authority class. The asking waiter re-emits the question with
    /// the updated hold state.
    HoldQuestion {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        id: u64,
        #[serde(default)]
        held: bool,
    },
    Input {
        text: String,
    },
    SetAutonomy {
        level: String,
    },
    /// Set a per-category approval rule. Applies LIVE to the shared autonomy
    /// state and is persisted to `intendant.toml [approval]`. `category` is an
    /// `ApprovalConfig` field name (`file_read`, `file_write`, `file_delete`,
    /// `command_exec`, `network`, `destructive`, `display_control`,
    /// `tool_call`); `rule` is `auto`, `ask`, or `deny`.
    SetApprovalRule {
        category: String,
        rule: String,
    },
    SetExternalAgent {
        #[serde(default)]
        agent: Option<String>,
    },
    /// Set the Codex executable path or command name. `None`, missing, or
    /// an empty string falls back to `codex` on PATH. Applies to the NEXT
    /// task because changing this requires respawning the Codex process.
    SetCodexCommand {
        #[serde(default)]
        command: Option<String>,
    },
    /// Set the managed-capable Codex executable (the Intendant-aware
    /// fork). Managed-context sessions spawn this instead of the vanilla
    /// `command`; `None`/empty clears it (managed sessions then fall back
    /// to `command`). Applies to the NEXT task.
    SetCodexManagedCommand {
        #[serde(default)]
        command: Option<String>,
    },
    /// Set the Codex sandbox mode. Applies to the NEXT task because Codex
    /// locks the sandbox at `thread/start`. Valid values match
    /// `codex --sandbox <MODE>`: `"read-only"`, `"workspace-write"`,
    /// `"danger-full-access"`.
    SetCodexSandbox {
        mode: String,
    },
    /// Set the Codex approval policy. Applies to the NEXT task. Valid
    /// values match `codex --ask-for-approval <POLICY>`: `"untrusted"`,
    /// `"on-request"`, `"never"`.
    SetCodexApprovalPolicy {
        policy: String,
    },
    /// Set the Codex model override. `None` (or a JSON null / missing) lets
    /// Codex pick its default; otherwise the string is passed as `-m <MODEL>`
    /// equivalent via `thread/start` params. Applies to the NEXT task.
    SetCodexModel {
        #[serde(default)]
        model: Option<String>,
    },
    /// Set Codex reasoning effort. `None` or missing = use the model's
    /// default. Values match `-c model_reasoning_effort=...`. Applies to
    /// the NEXT task.
    SetCodexReasoningEffort {
        #[serde(default)]
        effort: Option<String>,
    },
    /// Set the Codex service-tier default for Intendant-managed Codex
    /// sessions. `None` / missing inherits Codex's own config. `"priority"`
    /// forces Fast, `"flex"` requests Flex, and `"standard"` sends an
    /// explicit `serviceTier: null` at thread start to force normal.
    SetCodexServiceTier {
        #[serde(default)]
        service_tier: Option<String>,
    },
    /// Toggle the Responses API `web_search` tool for Codex.
    /// Maps to `codex --search`. Applies to the NEXT task.
    SetCodexWebSearch {
        enabled: bool,
    },
    /// Toggle outbound network access inside the `workspace-write` sandbox.
    /// Maps to `-c sandbox_workspace_write.network_access=true|false`.
    /// Ignored by `read-only` and `danger-full-access`. Applies to the
    /// NEXT task.
    SetCodexNetworkAccess {
        enabled: bool,
    },
    /// Replace the list of extra writable roots (paths beyond the project
    /// root that Codex's sandbox may also write to). Maps to `--add-dir`.
    /// Applies to the NEXT task.
    SetCodexWritableRoots {
        #[serde(default)]
        roots: Vec<String>,
    },
    /// Set Codex's managed-context mode. `vanilla` is upstream/original-fork
    /// safe; `managed` enables Intendant's proactive rewind/fission tooling
    /// and disables Codex auto-compaction for the managed thread. Applies to
    /// the NEXT task.
    #[serde(alias = "set_codex_context_recovery")]
    SetCodexManagedContext {
        mode: String,
    },
    /// Set Codex context snapshot archive mode. `summary` keeps compact
    /// per-request visualization data, `exact` persists full provider
    /// payloads for raw replay, and `off` disables context capture. Applies
    /// to the NEXT task.
    SetCodexContextArchive {
        mode: String,
    },
    /// Invoke one of Codex's thread-level actions against the persistent
    /// agent. Mirrors the raw-codex slash-command surface: `/new`, `/compact`,
    /// `/fast`, `/fork`, `/side`, `/undo`, `/review`, `/rename`, `/goal`, `/init`,
    /// `/memory-reset`. Applies immediately (not "next task") because Codex's
    /// app-server accepts these as mid-session RPCs.
    ///
    /// `params` is a free-form JSON object whose shape depends on `op`:
    /// `/fork` accepts `{"name": "..."}`, `/side` accepts `{"prompt": "..."}`,
    /// `/side-close` accepts `{"threadId": "...", "parentThreadId": "..."}`,
    /// `/undo` accepts `{"turns": N}`, `/review` accepts `{"prompt": "..."}`, `/rename` accepts
    /// `{"name": "..."}`, `/goal` accepts `{"objective": "...",
    /// "tokenBudget": N, "status": "active|paused|budgetLimited|complete"}`,
    /// and the rest ignore params. Callers that don't need params may omit the
    /// field entirely.
    ///
    /// The variant's field is named `op` (not `action`) because ControlMsg's
    /// serde tag is already `action`, and nested fields can't share the tag.
    ///
    /// Despite the legacy Codex-flavored name, this is the backend-neutral
    /// per-session thread-action channel: the wire accepts the universal
    /// `thread_action` tag (canonical for new frontends) as well as the
    /// legacy `codex_thread_action`, and the owning drain dispatches through
    /// `ExternalAgent::thread_action` / `ForkHandling` for whatever backend
    /// runs the session. Claude Code advertises and accepts `compact` and
    /// `fork`. Frontends should gate ops on
    /// `SessionCapabilities.thread_actions` (with `codex_thread_actions` as
    /// the legacy fallback), never on backend identity.
    #[serde(alias = "thread_action")]
    CodexThreadAction {
        /// Target Codex thread/session. Kept optional on the wire for
        /// compatibility, but the control plane rejects missing values so an
        /// action cannot fan out to every live Codex loop.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        op: String,
        #[serde(default)]
        params: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
    },
    /// Rename a session through Intendant's generic session-name abstraction.
    /// Backends with native rename support may map this to their own protocol;
    /// otherwise Intendant persists a local overlay keyed by source/session id.
    RenameSession {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        name: String,
    },
    /// Persist per-session external-agent launch settings. These override the
    /// global Settings pane when a historical session is resumed or reattached.
    ConfigureSessionAgent {
        session_id: String,
        /// Optional client-generated save receipt; echoed on every result.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intendant_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_command: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_sandbox: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_approval_policy: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_managed_context: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_context_archive: Option<String>,
        /// Claude Code launch pins. "inherit"/"global" (or empty) clears a
        /// pin; the tools list is comma-separated with "all"/"*" pinning the
        /// explicitly-unrestricted empty list. For the permission mode,
        /// "default" is a real mode and pins (only inherit/global clear).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_permission_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_allowed_tools: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_effort: Option<String>,
        /// Explicit Claude Code billing authority; applies at process spawn.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::project::deserialize_optional_claude_auth_mode"
        )]
        claude_auth_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_permission_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_plan_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_swarm_mode: Option<String>,
        /// "inherit"/"default"/"global" clears the pin, "none" pins an
        /// empty active set, otherwise comma/newline-separated exact names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_allowed_tools: Option<String>,
        /// Pi launch pins. Model/thinking inherit when omitted; tools use the
        /// same `inherit` / `none` / exact-list vocabulary as Kimi.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_allowed_tools: Option<String>,
    },
    /// Stop a live managed session. Unlike hiding a dashboard card, this
    /// removes the live session from daemon state and asks the backend process
    /// to shut down.
    StopSession {
        session_id: String,
    },
    /// Ask a live supervised external session to reload its backend
    /// credentials: graceful in-place respawn with `--resume` on the same
    /// backend session id, so the new process reads the fresh credential
    /// store (e.g. after a dashboard Claude sign-in). Interrupts a
    /// mid-turn backend first; cancels a rate-limit park and re-delivers
    /// its queued/pending messages after the respawn.
    ReloadCredentials {
        session_id: String,
    },
    /// Ask EVERY live supervised session of one external backend to
    /// reload its credentials — the Vault card's "Reload all". The
    /// supervisor fans out over its own live registry (the exact set it
    /// serves as `reload_candidates`), stamping each row `requested`
    /// atomically with membership before emitting the per-session reload
    /// event each loop already consumes — so a stale client list can
    /// neither miss a fresh session nor target a dead one
    /// (reload_all_rides_the_served_candidate_set). `source` is the
    /// `AgentBackend::as_short_str` vocabulary.
    ReloadCredentialsAll {
        source: String,
    },
    /// Stop a live external-agent session and immediately resume it using the
    /// persisted launch config for that session.
    RestartSession {
        source: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direct: Option<bool>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_command: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_sandbox: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_approval_policy: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_managed_context: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_context_archive: Option<String>,
        /// Claude Code one-shot launch pins for the restarted process (same
        /// sentinel semantics as `ConfigureSessionAgent`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_permission_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_allowed_tools: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_effort: Option<String>,
        /// Explicit Claude Code billing authority; applies at process spawn.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::project::deserialize_optional_claude_auth_mode"
        )]
        claude_auth_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_permission_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_plan_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_swarm_mode: Option<String>,
        /// Same sentinel vocabulary as `ConfigureSessionAgent`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_allowed_tools: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_allowed_tools: Option<String>,
    },
    /// Set the Claude Code model override (`--model`). `None`/missing lets
    /// the claude CLI pick its configured default. Applies to the NEXT task
    /// because the model is latched at process spawn.
    SetClaudeModel {
        #[serde(default)]
        model: Option<String>,
    },
    /// Set the Claude Code daemon-default reasoning effort (`--effort`).
    /// `None`/missing/empty clears the default (the CLI picks per model).
    /// Values are `crate::project::CLAUDE_EFFORTS`. Applies to the NEXT
    /// task because the effort is latched at process spawn; per-create
    /// `claude_effort` pins override this default.
    SetClaudeEffort {
        #[serde(default)]
        effort: Option<String>,
    },
    /// Set the Claude Code permission mode (`--permission-mode`):
    /// `"default" | "acceptEdits" | "plan" | "auto" | "dontAsk" |
    /// "bypassPermissions"` (`"manual"` and empty normalize to `"default"`;
    /// see `project::normalize_claude_permission_mode`). Applies to the
    /// NEXT task.
    SetClaudePermissionMode {
        mode: String,
    },
    /// Replace the Claude Code allowed-tools list (`--allowedTools`).
    /// Empty list = all tools available, gated by the permission flow.
    /// Applies to the NEXT task.
    SetClaudeAllowedTools {
        #[serde(default)]
        tools: Vec<String>,
    },
    SetKimiCommand {
        command: String,
    },
    SetKimiModel {
        #[serde(default)]
        model: Option<String>,
    },
    SetKimiThinking {
        #[serde(default)]
        thinking: Option<String>,
    },
    SetKimiPermissionMode {
        mode: String,
    },
    SetKimiPlanMode {
        enabled: bool,
    },
    SetKimiSwarmMode {
        enabled: bool,
    },
    /// Replace Kimi's global active-tool override. `None` clears the override
    /// and restores native profile defaults; `Some([])` disables all optional
    /// tools; a non-empty list is exact.
    SetKimiAllowedTools {
        #[serde(default)]
        tools: Option<Vec<String>>,
    },
    SetVerbosity {
        level: String,
    },
    ScheduleControllerRestart {
        controller_id: String,
        north_star_goal: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        restart_after: Option<String>,
        #[serde(default)]
        restart_command: Option<String>,
        #[serde(default)]
        auto_start_task: Option<bool>,
        #[serde(default)]
        max_attempts: Option<u32>,
        #[serde(default)]
        cooldown_sec: Option<u64>,
    },
    ControllerTurnComplete {
        restart_id: String,
        turn_complete_token: String,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        handoff_summary: Option<String>,
    },
    GetRestartStatus,
    CancelControllerRestart {
        #[serde(default)]
        restart_id: Option<String>,
    },
    RequestControllerLoopHalt {
        #[serde(default)]
        persistent: Option<bool>,
    },
    ClearControllerLoopHalt,
    InterveneControllerLoop {
        mode: String,
    },
    GetControllerLoopStatus,
    /// Explicitly create a new managed session and submit its first task.
    ///
    /// This is the forward-compatible dashboard/control-plane primitive for
    /// parallel local or external-agent sessions. `StartTask { session_id:
    /// None }` remains accepted for older clients, but new clients should use
    /// this variant when they intend to create a distinct session rather than
    /// continue whichever session a legacy frontend considers active.
    CreateSession {
        task: String,
        /// Optional display name for the session. The session id remains the
        /// stable identity; this is only persisted metadata used by
        /// dashboards/session listings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Directory to use as the new session's project root. When omitted,
        /// the session supervisor uses the project root of this Intendant
        /// instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        /// Optional one-shot agent override for this session. Omitted means
        /// use the configured default. Accepted values are "internal",
        /// "codex", "claude-code", "kimi", or "pi".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        /// Optional one-shot executable path or command name for the selected
        /// external agent. Empty/missing falls back to the configured command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_command: Option<String>,
        /// Optional one-shot Claude Code model override for this session.
        /// Only applies when the resolved agent is Claude Code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_model: Option<String>,
        /// Optional one-shot Claude Code permission mode for this session.
        /// Only applies when the resolved agent is Claude Code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_permission_mode: Option<String>,
        /// Optional one-shot Claude Code reasoning-effort level
        /// (low/medium/high/xhigh/max/ultracode) for this session. Only
        /// applies when the resolved agent is Claude Code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude_effort: Option<String>,
        /// Explicit Claude Code billing authority; applies at process spawn.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::project::deserialize_optional_claude_auth_mode"
        )]
        claude_auth_mode: Option<String>,
        /// Optional one-shot Kimi launch settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_permission_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_plan_mode: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_swarm_mode: Option<bool>,
        /// One-shot Kimi active-tool pin. Uses the same sentinels as
        /// `ConfigureSessionAgent` so explicit empty and inherit survive JSON.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kimi_allowed_tools: Option<String>,
        /// Optional Antigravity model ID from agy models, scoped to this session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agy_model: Option<String>,
        /// Optional one-shot Pi launch settings. `pi_allowed_tools` accepts
        /// `inherit`, `none`, or a comma/newline-separated exact tool list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pi_allowed_tools: Option<String>,
        /// Optional one-shot Codex model override for this session (e.g.
        /// "gpt-5.3-codex"). Launch-time only — Codex sessions cannot switch
        /// models mid-session, so unlike `claude_model` there is no matching
        /// per-session update path. Only applies when the resolved agent is
        /// Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_model: Option<String>,
        /// Optional one-shot Codex reasoning-effort override for this
        /// session. Accepted values match `model_reasoning_effort`; omitted
        /// inherits the global/Codex model default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_reasoning_effort: Option<String>,
        /// Optional one-shot Codex sandbox mode for this session. Only applies
        /// when the resolved agent is Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_sandbox: Option<String>,
        /// Optional one-shot Codex approval policy for this session. Only
        /// applies when the resolved agent is Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_approval_policy: Option<String>,
        /// Optional one-shot Codex managed-context mode for this session.
        /// Accepted values normalize to "vanilla" or "managed". Only applies
        /// when the resolved agent is Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_managed_context: Option<String>,
        /// Optional one-shot Codex context replay/archive mode for this
        /// session. Accepted values normalize to "summary", "exact", or
        /// "off". Only applies when the resolved agent is Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_context_archive: Option<String>,
        /// Optional one-shot Codex service tier for this session. "priority"
        /// enables Codex Fast; "standard" explicitly clears Fast and forces
        /// normal. Only applies when the resolved agent is Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_service_tier: Option<String>,
        /// Optional session-dial override layer (`AgentLaunchConfig::dial`):
        /// typed autonomy/ask/approvals/notify knobs, owner-signed and
        /// sticky for this session's life. Backend-neutral.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dial: Option<crate::autonomy::DialConfig>,
        #[serde(default)]
        orchestrate: Option<bool>,
        /// Bypass presence/orchestration, matching StartTask.direct.
        #[serde(default)]
        direct: Option<bool>,
        /// When present, routes to the ephemeral CU task runner instead of the
        /// regular agent loop.
        #[serde(default)]
        reference_frame_ids: Vec<String>,
        /// Explicit display target for CU actions (e.g. "user_session", "display_99").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_target: Option<String>,
        /// Frame/upload IDs attached via the dashboard.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// Launch the session in a fresh git worktree branched off the
        /// resolved project root's HEAD; the worktree checkout becomes the
        /// session's effective project root. Requires the project root to
        /// be a git repository with at least one commit.
        #[serde(default)]
        worktree: Option<bool>,
        /// Branch name for the worktree (validated against a conservative
        /// git-ref subset). Omitted: derived from the session name, else
        /// `session-<short-id>`; collisions get a numeric suffix.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_branch: Option<String>,
        /// Internal provenance set only by an authenticated hosted-control
        /// transport. This is never accepted from or emitted onto the wire;
        /// the session supervisor revalidates the named lease before marking
        /// the newly allocated session hosted-eligible.
        #[serde(skip)]
        hosted_lease_id: Option<String>,
    },
    /// Delegate a task to a new supervised sub-agent under an existing
    /// internal session (the dashboard "delegate" action). The child is
    /// tracked in the same registry the parent's wait_sub_agents tool
    /// reads, and the parent is woken with a notification follow-up so the
    /// model knows the delegation happened. External-agent parents are
    /// refused — they spawn managed sessions through their own start_task
    /// tool.
    SpawnSubAgent {
        /// Parent session the child runs under.
        session_id: String,
        task: String,
        /// Optional display name for the child session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Role guidance prompt for the child (research / implementation /
        /// testing / …); unknown values fall back to the base prompt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        /// Child backend: "internal" (default), "codex", "claude-code",
        /// "kimi", or "pi".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        /// Isolate the child in a fresh git worktree off the parent
        /// project's HEAD.
        #[serde(default)]
        worktree: Option<bool>,
    },
    StartTask {
        /// Optional target session. When omitted, daemon supervisors start a
        /// new managed session; when present, they route the text as a new
        /// turn in that session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        task: String,
        #[serde(default)]
        orchestrate: Option<bool>,
        /// When true, run in direct mode (no presence layer). Use for
        /// programmatic clients that submit tasks via WebSocket/control
        /// socket without a human on the other end.
        #[serde(default)]
        direct: Option<bool>,
        /// Project root for the new session when this StartTask creates
        /// one (additive; the agenda's scheduled-session lane resolves and
        /// passes it explicitly so a projectless daemon never spawns a
        /// dead session). Omitted: the daemon's default project, exactly
        /// as before. Ignored when `session_id` targets an existing
        /// session (the text routes as a follow-up).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        /// When present, routes to the ephemeral CU task runner instead of the
        /// regular agent loop.
        #[serde(default)]
        reference_frame_ids: Vec<String>,
        /// Explicit display target for CU actions (e.g. "user_session", "display_99").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_target: Option<String>,
        /// Frame IDs that the user attached to this task via the dashboard's
        /// "Attach" buttons (annotation toolbar, Video tab, clip toolbar).
        ///
        /// Resolved against the frame registry and prepended as image content
        /// to the first user message of the agent conversation. Works for both
        /// the internal agent (`add_user_with_images`) and external agents
        /// (Codex `LocalImage`, Gemini ACP `ContentBlock::Image`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// Optional client-generated id for a targeted follow-up. Frontends
        /// use it to correlate queued/delivered/failed status updates.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_up_id: Option<String>,
        /// Peer-delegation delivery-receipt correlation id. Set by a
        /// federating daemon's `PeerOp::DelegateTask` (see
        /// `peer::transport::intendant`): when a daemon supervisor
        /// dispatches a new-session StartTask carrying this id, it
        /// acknowledges acceptance by emitting
        /// `OutboundEvent::TaskReceived { delegation_id, session_id }`
        /// on its broadcast, and it dedups repeats of the same id
        /// (an already-accepted id re-acks with the original session
        /// identity instead of starting a duplicate task — the sender
        /// re-sends the same id after a reconnect). Absent on frames
        /// from browsers, ctl, and pre-receipt peer builds; receivers
        /// older than this field ignore it (serde default) and never
        /// ack. Carries no authority — IAM evaluation on the receiving
        /// gateway is unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delegation_id: Option<String>,
        /// Optional display name for the session this StartTask creates —
        /// `CreateSession.name`'s twin, applied through the session naming
        /// system at spawn (persisted meta/overlay + registry, exactly like
        /// a composer-named create). The agenda's scheduled-session lane
        /// derives it deterministically from the firing's source (item
        /// title, or "<workflow title> - <node title>"). Create-time only:
        /// ignored when `session_id` targets an existing session, and it
        /// only ever seeds a fresh session's name — nothing re-applies it
        /// later, so an owner rename always wins. Additive: absent frames
        /// are byte-identical to pre-field builds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_name: Option<String>,
        /// Optional agent-launch configuration for the session this
        /// StartTask creates — the same one-shot vocabulary `CreateSession`
        /// carries, flattened so the wire fields read identically
        /// (`claude_effort`, `codex_model`, …). Additive: every field
        /// defaults to inherit, and an all-inherit config serializes to
        /// nothing, so legacy frames are byte-identical. Ignored when
        /// `session_id` targets an existing session (the text routes as a
        /// follow-up; launch config is create-time only). Every inner field
        /// is skip-serialized when unset, so an all-inherit config flattens
        /// to zero keys.
        #[serde(flatten)]
        launch_config: AgentLaunchConfig,
    },
    ResumeSession {
        /// Session source: "intendant", "codex", "claude-code", "kimi", "pi", or
        /// retired-history "gemini".
        source: String,
        /// Display id from the Sessions tab. For Intendant this is the
        /// session log id; for external backends it is the native session id.
        session_id: String,
        /// Backend-specific resume token. Defaults to `session_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_id: Option<String>,
        /// Directory to use when launching the resumed session. External CLIs
        /// resolve session history relative to their project roots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        /// Optional prompt to send after the session is attached. When omitted,
        /// the session is only opened/attached and no agent turn is started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
        /// Bypass presence/orchestration, matching StartTask.direct.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direct: Option<bool>,
        /// Frame/upload IDs attached to the first turn sent after resume.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// Fork the resumed backend thread into a NEW session instead of
        /// attaching to it: the supervisor always creates a fresh wrapper
        /// session (attach dedupe is skipped) and the backend is spawned
        /// with its fork flag (Claude Code `--fork-session`), so the parent
        /// thread is left untouched and the child announces its own native
        /// id on the first turn.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fork: bool,
        /// Lineage kind recorded for a `fork` resume and emitted as the
        /// parent→child relationship once the child announces its native id.
        /// `None` means a plain `fork`; `side` marks an ephemeral side
        /// conversation (`/btw`) on backends whose side conversations are
        /// respawned forks rather than in-process threads.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relationship_kind: Option<String>,
        /// Marks a frontend-initiated automatic escalation: a follow-up that
        /// failed "not managed by this daemon" being retried by the
        /// dashboard as a resume-with-task. The supervisor cancels an
        /// auto-attach resume when the user interrupted/stopped the target
        /// session after the prompt was sent — the resume would relaunch
        /// the very work the user tried to halt (observed live 2026-07-15).
        /// Deliberate resumes leave this false/absent and are never subject
        /// to that gate.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_attach: bool,
        /// Per-session executable override. When omitted, the supervisor
        /// rehydrates the persisted session value before falling back to the
        /// global Settings value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_command: Option<String>,
        /// Per-session Codex sandbox override. Only applies when `source`
        /// resolves to Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_sandbox: Option<String>,
        /// Per-session Codex approval-policy override. Only applies when
        /// `source` resolves to Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_approval_policy: Option<String>,
        /// Per-session Codex managed-context override. Only applies when
        /// `source` resolves to Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_managed_context: Option<String>,
        /// Per-session Codex context replay/archive override. Only applies
        /// when `source` resolves to Codex.
        /// (Claude Code carries no resume-time one-shots: a resumed claude
        /// session rehydrates its pins from the persisted launch overlay —
        /// use `ConfigureSessionAgent`/`RestartSession` to change them.)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_context_archive: Option<String>,
    },
    /// Fork a session into a NEW session cut at a chosen fork point (from
    /// `GET /api/session/{id}/fork-points`). The fork engines only ever
    /// copy parent artifacts — the parent session/transcript is never
    /// mutated — and fork lineage/config ride internal launch overrides
    /// the wire cannot set. The child is spawned/attached immediately and
    /// announced via a `session_fork_result` event carrying `request_id`.
    ForkSessionAtAnchor {
        /// Session source: "intendant", "codex", "claude-code", "kimi", or "pi".
        source: String,
        /// Display id from the Sessions tab. For Intendant this is the
        /// session log id; for external backends the native session id.
        session_id: String,
        /// Backend-specific resume token. Defaults to `session_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_id: Option<String>,
        /// The chosen fork point.
        anchor: crate::dto::ForkAnchorSpec,
        /// Optional display name for the child session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Optional prompt sent as the child's first turn once attached.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        /// Client correlation id echoed on the result event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    FollowUp {
        /// Optional target session. Omitted means "current active session"
        /// for legacy single-session frontends.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        text: String,
        /// When true, bypass the presence layer for this follow-up and
        /// dispatch it directly to the agent — mirrors `direct: true`
        /// on `StartTask`. Frontends set this when the user has the
        /// Direct toggle checked at the time of the follow-up. Absent
        /// (or `Some(false)`) means route through presence as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direct: Option<bool>,
        /// Optional client-generated id for queued-follow-up status updates.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_up_id: Option<String>,
    },
    /// Clear one queued ordinary follow-up by correlation id. This cannot
    /// unsend text already delivered to a backend runtime.
    CancelFollowUp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Replace a previous user message by rewinding the target session to the
    /// selected user turn and submitting replacement text.
    ///
    /// Only backends that expose precise conversation rollback support this.
    EditUserMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Optional source/resume context for a replayed external-agent
        /// session that may not be attached to this daemon yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direct: Option<bool>,
        user_turn_index: u32,
        /// Revision of the active user turn the frontend rendered. This lets
        /// the backend reject stale edit requests after a message has already
        /// been overwritten and replaced.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_turn_revision: Option<u32>,
        /// Original displayed text for the clicked user message. Managed
        /// context uses this to avoid branching from the wrong archived turn
        /// when an old turn number has been overwritten by later rewinds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        original_text: Option<String>,
        text: String,
        /// Frame/upload IDs attached via the dashboard. These are resolved
        /// just like StartTask.attachments before the replacement turn is sent.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
    },
    TakeDisplay {
        display_id: u32,
    },
    ReleaseDisplay {
        display_id: u32,
        #[serde(default)]
        note: Option<String>,
    },
    GrantUserDisplay {
        /// Optional display ID to grant.  When `None`, grants the primary
        /// display (id 0) -- backwards-compatible with single-monitor setups.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_id: Option<u32>,
        /// Whether the created display session is visible to agents.
        /// `None` (absent on the wire) means `true` — the pre-split
        /// message always meant "share with the agent for computer
        /// use", and old frontends keep that meaning. `Some(false)` is
        /// the dashboard's "View this machine": a private remote view
        /// streamed to authority-checked owner/root dashboards only,
        /// invisible to scoped dashboards and agent display
        /// enumeration/screenshot/CU paths, and never touching the autonomy
        /// user-display grant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_visible: Option<bool>,
    },
    RevokeUserDisplay {
        /// Optional display ID to revoke.  When `None`, revokes the primary
        /// display (id 0) -- backwards-compatible with single-monitor setups.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_id: Option<u32>,
        #[serde(default)]
        note: Option<String>,
    },
    /// Resolve a pending user-display request (the doorbell popup's Allow
    /// / Deny / Deny-for-this-session buttons). Owner-surface intent only:
    /// classified `PeerOperation::DisplayInput` like `GrantUserDisplay` —
    /// resolving a request is exactly as powerful as granting directly.
    /// On approve, the control plane mints the grant through the same
    /// state flip + events `grant_user_display` performs; deny arms the
    /// per-session cooldown; deny_session suppresses the session. NEVER
    /// reachable through the approval registry: `approve`/`approve_all`
    /// target command approvals and cannot touch display requests.
    ResolveDisplayRequest {
        /// The requesting session (the popup echoes it back verbatim).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Display-request registry id from `DisplayRequestRaised`.
        id: u64,
        /// "approve" | "deny" | "deny_session".
        decision: String,
        /// Grant duration on approve: "this_session" | "15m" |
        /// "until_revoked" (absent = until_revoked).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration: Option<String>,
    },
    /// Create a virtual (Xvfb) display from a frontend — the keyless path
    /// that gives a claimed headless box a working display without any
    /// agent tool call. The daemon allocates the display number, launches
    /// Xvfb through the same machinery agent sessions use, registers a
    /// capture session, and announces it with `DisplayReady`; pre-lifecycle
    /// failures surface as `VirtualDisplayCreateFailed` with an actionable
    /// reason. The
    /// created display is daemon-owned: closing its tile
    /// (`RevokeUserDisplay` on its id) destroys it, a graceful daemon exit
    /// drops its guard, and a hard kill leaves fail-closed residue that later
    /// allocations skip (signal shutdown is `process::exit` — no `Drop`).
    /// Linux-only mechanism — other
    /// platforms report a clear error.
    CreateVirtualDisplay {
        /// Opaque per-call correlation id. Older/dashboard callers may omit
        /// it and continue to observe only the public display lifecycle.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        /// Optional resolution; defaults to 1920x1080. Values are clamped
        /// to sane bounds and rounded down to even (VP8 requirement).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        /// Optional inclusive allocation pool; both bounds must be present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum_display_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        maximum_display_id: Option<u32>,
    },
    /// Destroy one exact daemon-owned virtual-display generation. Numeric
    /// X11 display ids can be reused, so both the id and the opaque
    /// generation returned by `create_virtual_display` are mandatory. The
    /// request id belongs to an in-process waiter; unregistered/cancelled
    /// requests are ignored before any teardown begins.
    DestroyVirtualDisplay {
        request_id: String,
        display_id: u32,
        capture_generation: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// **Phase 0 visual-freshness diagnostic** (task #83). Toggle the
    /// per-display marker overlay that the pool-feed bridge stamps into
    /// the I420 Y plane. Off by default; operator flips it on for a
    /// smoke run, off when the NDJSON transcript is collected. The
    /// browser-side `PeerDisplayConnection` sampler reads the marker
    /// per video frame to measure visual freshness without depending on
    /// getStats counters that proved misleading on task #81.
    ///
    /// Visible to ALL viewers of the named display when on, since the
    /// marker is stamped pre-encoder and lands in every encoded layer.
    /// Acceptable for an opt-in diagnostic flag — see DisplaySession's
    /// `diagnostics_visual_marker` field for the rationale.
    SetDiagnosticsVisualMarker {
        /// Optional display ID to toggle. When `None`, toggles the
        /// primary display (id 0) — same convention as the other
        /// display-scoped ControlMsg variants.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_id: Option<u32>,
        enabled: bool,
    },
    /// Claim input authority for one display (phase 5 of the multi-viewer
    /// redesign).  When granted, this WebSocket connection becomes the
    /// sole source of `display_input` events for `display_id`; other
    /// connections' input messages are silently dropped on the gate.
    /// If another connection currently holds the authority, it is force-
    /// released and this connection takes over — matches Zoom's
    /// "granting remote control auto-revokes prior" UX.
    ///
    /// Unclaimed state (no connection has requested authority) is the
    /// backwards-compatible default: every connection's input flows
    /// through unchanged, same as pre-phase-5 behavior.  The authority
    /// gate only activates on the first claim.
    RequestDisplayInputAuthority {
        display_id: u32,
    },
    /// Release input authority for one display.  No-op if the calling
    /// connection doesn't currently hold the authority (prevents one
    /// browser from unclaiming another's control).  Releases the slot,
    /// returning input to the unclaimed-any-connection-can-input state.
    ReleaseDisplayInputAuthority {
        display_id: u32,
    },
    /// One leg of a direct browser-to-peer file-transfer WebRTC signaling
    /// exchange. The primary daemon forwards browser offers/ICE to the peer;
    /// the peer emits answers/ICE back as OutboundEvent::PeerFileTransferSignal.
    PeerFileTransferSignal {
        session_id: String,
        signal: crate::dto::WebRtcSignal,
    },
    /// One leg of a direct browser-to-peer dashboard-control WebRTC signaling
    /// exchange. The primary daemon forwards browser offers/ICE to the peer;
    /// the peer emits answers/ICE back as OutboundEvent::PeerDashboardControlSignal.
    PeerDashboardControlSignal {
        session_id: String,
        signal: crate::dto::WebRtcSignal,
    },
    /// An authenticated peer's certificate observation for this daemon's
    /// hosted fleet name. The gateway consumes this at the peer transport
    /// edge; it is never forwarded into the general control plane.
    HostedCertificateWitness {
        report: crate::access::hosted_control::HostedCertificateWitnessReport,
    },
    CreateBrowserWorkspace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extension_archive_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extension_archive_sha256: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extension_archive_byte_length: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extension_manifest_version: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extension_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewport: Option<String>,
    },
    CloseBrowserWorkspace {
        workspace_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    AcquireBrowserWorkspace {
        workspace_id: String,
        holder_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default)]
        force: bool,
    },
    ReleaseBrowserWorkspace {
        workspace_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    ListDisplays,
    QueryDetail {
        scope: String,
        #[serde(default)]
        target: Option<String>,
    },
    InvokeSkill {
        skill_name: String,
        #[serde(default)]
        arguments: Option<String>,
    },
    Quit,
    SetupDebugScreen,
    TeardownDebugScreen,
    StartDebugRecording,
    StopDebugRecording,
    StartRecording {
        stream_name: String,
    },
    StopRecording {
        stream_name: String,
    },
    DeleteRecording {
        stream_name: String,
    },
    /// Request interruption of the current agent turn.
    Interrupt {
        /// Optional target session. Daemon supervisors use this to interrupt
        /// one managed session instead of broadcasting to every session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Optional precondition: only interrupt if this turn id is active.
        /// When None, interrupts whatever is currently running.
        #[serde(default)]
        expected_turn: Option<u64>,
    },
    /// Mid-turn steering: nudge the currently running agent turn with new
    /// user text without interrupting it. Backends that support native
    /// mid-turn steering (Codex `turn/steer`) accept the text for the active
    /// turn and may apply it at their next runtime checkpoint; backends that
    /// don't queue the text onto the shared `context_injection` queue so it's
    /// delivered at the start of the next turn.
    Steer {
        /// Optional target session. Daemon supervisors use this to deliver
        /// the steer to one managed session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        text: String,
        /// Optional attachment ids queued from the dashboard. These mirror
        /// `StartTask.attachments`: live frame ids or `upload:<id>` handles.
        /// Native mid-turn steer protocols are text-only today, so managed
        /// sessions queue steers with attachments as the next follow-up turn
        /// rather than silently dropping the attachments.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// Optional correlation id supplied by the frontend. Frontends use
        /// it to track the lifecycle of one steer request across the
        /// `SteerRequested` → `SteerAccepted`/`SteerQueued` →
        /// `SteerDelivered` events. An
        /// empty string or missing id is treated as "no correlation" —
        /// the backend still honors the request, but frontends that didn't
        /// tag it can't match the delivery event back to a pending UI row.
        #[serde(default)]
        id: Option<String>,
    },
    /// Clear one queued steer, or all queued steers for the target session
    /// when `id` is omitted. This only controls Intendant's pending queue/UI
    /// state; it cannot unsend text already accepted by a backend runtime.
    CancelSteer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Federation-driven WebRTC signaling toward this daemon. Carries the
    /// browser's offer / trickled ICE candidates / close-request, routed
    /// through the connecting peer's primary daemon over the federation
    /// transport. The daemon's WS handler dispatches to its
    /// `DisplaySession::handle_offer` (for `Offer`) or
    /// `add_ice_candidate` (for `IceCandidate`), keying the per-session
    /// `WebRtcPeer` by `(display_id, session_id)`.
    ///
    /// Distinct from the local `display_offer` / `display_ice` raw-JSON
    /// frames the dashboard sends directly: this typed variant scopes
    /// the federation path so peer-side dispatch can apply different
    /// auth/lifecycle rules without reading the raw `t` discriminator.
    /// The matching peer→connector direction comes back as
    /// [`crate::types::OutboundEvent::WebRtcSignal`] over the same WS.
    ///
    /// Explicit `rename` because serde's default `rename_all = "snake_case"`
    /// mangles the "Rtc" acronym into `web_rtc_signal` — same class of
    /// bug as `PeerKind::A2A → a2_a`. Canonical wire name is
    /// `webrtc_signal` (no underscore in the acronym).
    #[serde(rename = "webrtc_signal")]
    WebRtcSignal {
        display_id: u32,
        session_id: String,
        signal: crate::dto::WebRtcSignal,
    },
}

impl ControlMsg {
    /// Track HS3: THE single classification of session-CREATING intents —
    /// what a draining daemon refuses with `daemon_draining` (intake §3.3,
    /// Q5 derive pin). Every surface (the supervisor funnel, HTTP
    /// dispatch, tunnel twins, MCP tools, peer delegation) consults this
    /// function, never a per-surface list; the drain matrix test walks it.
    ///
    /// The line it draws (ratified): an intent that MINTS a new supervised
    /// session — create, untargeted start, and the whole resume family
    /// (resume, restart-with-config, fork-at-anchor: each spawns a fresh
    /// supervised process for otherwise-parked work) — is refused while
    /// draining. Intents that continue IN-FLIGHT work serve: a targeted
    /// `StartTask` routes into a live session, and `SpawnSubAgent` is a
    /// running orchestrator's own tool call — refusing it would strand the
    /// parent mid-task, the exact thing draining exists to protect.
    ///
    /// When adding a session-creating variant, classify it here — a new
    /// creator left on the wildcard arm silently leaks past drain.
    pub fn creates_session(&self) -> bool {
        matches!(
            self,
            ControlMsg::CreateSession { .. }
                | ControlMsg::StartTask {
                    session_id: None,
                    ..
                }
                | ControlMsg::ResumeSession { .. }
                | ControlMsg::RestartSession { .. }
                | ControlMsg::ForkSessionAtAnchor { .. }
        )
    }

    /// What the capacity admission gate governs: the strict subset of
    /// [`ControlMsg::creates_session`] that mints an ADDITIONAL resident
    /// session (create, untargeted start, fork). The resume family
    /// (resume, restart) revives the owner's existing work and is
    /// deliberately exempt in this slice — it still counts toward
    /// residency once live, and refusing an owner's attach to their own
    /// session is a hostility the bound does not need. The capacity
    /// matrix test walks the pair of classifiers; a creator classified
    /// here must also be in `creates_session`.
    pub fn creates_additional_session(&self) -> bool {
        matches!(
            self,
            ControlMsg::CreateSession { .. }
                | ControlMsg::StartTask {
                    session_id: None,
                    ..
                }
                | ControlMsg::ForkSessionAtAnchor { .. }
        )
    }
}

/// The event bus sender. Cloneable for use in multiple tasks.
///
/// Backed by a bounded `broadcast::channel` so multiple consumers can
/// subscribe independently. Normal subscribers receive best-effort future
/// events and must tolerate `RecvError::Lagged`;
/// [`EventBus::subscribe_session_log`] is the lossless path for the
/// low-volume event subset persisted to `session.jsonl`, and
/// [`EventBus::subscribe_intents`] is the lossless path for user intents
/// (`ControlCommand`) and the session-bookkeeping events that route them.
/// Emitters choose the persistence disposition per event: [`EventBus::send`]
/// routes session-log-subset events onto the lossless lane for the
/// session-log writer, while [`EventBus::send_already_persisted`] is for
/// events the emitter has already written to the owning session's log — it
/// skips the lane so the writer cannot persist a second copy.
/// One item on the lossless session-log lane: the event plus the instant it
/// entered the lane at [`EventBus::send`], so the writer can measure
/// enqueue→consume latency (see [`warn_writer_lane_slow`]).
pub type SessionLogLaneItem = (AppEvent, Instant);

#[derive(Clone)]
pub struct EventBus {
    pub macos_monitors: Arc<crate::macos_monitor::Broker>,
    task_browsers_slot: Arc<std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>>,
    tx: tokio::sync::broadcast::Sender<AppEvent>,
    session_log_sinks: Arc<Mutex<Vec<tokio::sync::mpsc::UnboundedSender<SessionLogLaneItem>>>>,
    intent_sinks: Arc<Mutex<Vec<tokio::sync::mpsc::UnboundedSender<AppEvent>>>>,
    virtual_display_create_waiters: VirtualDisplayCreateWaiters,
    virtual_display_destroy_waiters: VirtualDisplayDestroyWaiters,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(4096);
        Self {
            macos_monitors: Arc::new(crate::macos_monitor::Broker::default()),
            task_browsers_slot: Arc::new(std::sync::OnceLock::new()),
            tx,
            session_log_sinks: Arc::new(Mutex::new(Vec::new())),
            intent_sinks: Arc::new(Mutex::new(Vec::new())),
            virtual_display_create_waiters: Arc::new(Mutex::new(HashMap::new())),
            virtual_display_destroy_waiters: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn task_browsers_or_init<T: 'static + Send + Sync>(&self, init: impl FnOnce() -> T) -> &T {
        let any = self.task_browsers_slot.get_or_init(|| Arc::new(init()));
        any.downcast_ref::<T>()
            .expect("EventBus task_browsers type mismatch")
    }

    pub fn cu_action_observer(
        &self,
        session_id: Option<String>,
    ) -> crate::computer_use::CuActionObserver {
        let bus = self.clone();
        crate::computer_use::CuActionObserver::with_sink(
            session_id,
            Arc::new(move |ev| {
                bus.send(AppEvent::CuActionExecuted {
                    event_id: ev.event_id,
                    session_id: ev.session_id,
                    display_id: ev.display_id,
                    kind: ev.kind,
                    x: ev.x,
                    y: ev.y,
                    ref_w: ev.ref_w,
                    ref_h: ev.ref_h,
                    raw: ev.raw,
                    ts: ev.ts,
                });
            }),
        )
    }

    /// Register one lossless terminal-result channel before emitting its
    /// corresponding create intent. Generated MCP request ids are unique; an
    /// occupied id is rejected instead of replacing another caller's sender.
    pub fn register_virtual_display_create_waiter(
        &self,
        request_id: String,
    ) -> Result<VirtualDisplayCreateWaiter, String> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut waiters = self
            .virtual_display_create_waiters
            .lock()
            .map_err(|_| "virtual display result registry is unavailable".to_string())?;
        if waiters.contains_key(&request_id) {
            return Err("virtual display request id is already pending".to_string());
        }
        waiters.insert(request_id.clone(), sender);
        drop(waiters);
        Ok(VirtualDisplayCreateWaiter {
            request_id,
            waiters: Arc::clone(&self.virtual_display_create_waiters),
            receiver,
        })
    }

    /// Complete one registered request over its request-scoped lossless
    /// channel. Returns false when the caller already timed out or cancelled.
    pub fn complete_virtual_display_create(
        &self,
        request_id: &str,
        outcome: VirtualDisplayCreateOutcome,
    ) -> bool {
        let sender = self
            .virtual_display_create_waiters
            .lock()
            .ok()
            .and_then(|mut waiters| waiters.remove(request_id));
        sender.is_some_and(|sender| sender.send(outcome).is_ok())
    }

    /// Whether an exact correlated virtual-display caller is still waiting.
    /// A poisoned registry fails closed so queued work cannot launch an
    /// unowned display when cancellation state is ambiguous.
    pub fn virtual_display_create_is_pending(&self, request_id: &str) -> bool {
        self.virtual_display_create_waiters
            .lock()
            .is_ok_and(|waiters| waiters.contains_key(request_id))
    }

    /// Register a generation-bound destroy result before publishing its
    /// intent. Occupied ids are refused instead of replacing another caller.
    pub fn register_virtual_display_destroy_waiter(
        &self,
        request_id: String,
    ) -> Result<VirtualDisplayDestroyWaiter, String> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut waiters = self
            .virtual_display_destroy_waiters
            .lock()
            .map_err(|_| "virtual display destroy result registry is unavailable".to_string())?;
        if waiters.contains_key(&request_id) {
            return Err("virtual display destroy request id is already pending".to_string());
        }
        waiters.insert(request_id.clone(), sender);
        drop(waiters);
        Ok(VirtualDisplayDestroyWaiter {
            request_id,
            waiters: Arc::clone(&self.virtual_display_destroy_waiters),
            receiver,
        })
    }

    pub fn complete_virtual_display_destroy(
        &self,
        request_id: &str,
        outcome: VirtualDisplayDestroyOutcome,
    ) -> bool {
        let sender = self
            .virtual_display_destroy_waiters
            .lock()
            .ok()
            .and_then(|mut waiters| waiters.remove(request_id));
        sender.is_some_and(|sender| sender.send(outcome).is_ok())
    }

    /// Whether the exact destroy caller is still waiting. Poisoning fails
    /// closed, as does cancellation: neither may initiate teardown.
    pub fn virtual_display_destroy_is_pending(&self, request_id: &str) -> bool {
        self.virtual_display_destroy_waiters
            .lock()
            .is_ok_and(|waiters| waiters.contains_key(request_id))
    }

    pub fn send(&self, event: AppEvent) {
        // Every approval resolution — session registries, daemon-scoped gate
        // waiters, MCP/agenda resolvers — announces through this event, so
        // recording here keeps the recently-resolved register complete
        // without each resolver knowing about it (see
        // `record_approval_resolved`).
        if let AppEvent::ApprovalResolved { id, .. } = &event {
            record_approval_resolved(*id);
        }
        if app_event_writes_to_session_log(&event) {
            // Stamped at the emit point so the session-log writer can
            // measure how long the item sat in the lane before it was
            // consumed (see `warn_writer_lane_slow`).
            let enqueued_at = Instant::now();
            if let Ok(mut sinks) = self.session_log_sinks.lock() {
                sinks.retain(|sink| sink.send((event.clone(), enqueued_at)).is_ok());
            }
        }
        if app_event_rides_intent_lane(&event) {
            if let Ok(mut sinks) = self.intent_sinks.lock() {
                sinks.retain(|sink| sink.send(event.clone()).is_ok());
            }
        }
        let _ = self.tx.send(event);
    }

    /// Send an event the emitter has ALREADY persisted to its owning
    /// session's log. Identical to [`Self::send`] except the lossless
    /// session-log lane is skipped: the session-log writer (and every other
    /// lane subscriber) never sees the event, so it cannot be persisted a
    /// second time — and in daemon mode the head-session log stops
    /// aggregating a copy of a child-owned row. Broadcast and intent lanes
    /// are unchanged, so live frontends and intent consumers observe the
    /// event exactly as with [`Self::send`].
    ///
    /// Intended for `AppEvent::ModelResponse` from paths that inline-log the
    /// response at the point of origin (the native agent loop; external
    /// drains with `persist_model_responses_inline`). Events the
    /// fission-lifecycle watcher folds (DoneSignal/TaskComplete/Interrupted/
    /// SessionEnded/FileChanged) must keep using [`Self::send`] — that
    /// watcher consumes the same lane.
    pub fn send_already_persisted(&self, event: AppEvent) {
        // Same recording as `send` — the register must see every
        // resolution regardless of which send lane carried it.
        if let AppEvent::ApprovalResolved { id, .. } = &event {
            record_approval_resolved(*id);
        }
        if app_event_rides_intent_lane(&event) {
            if let Ok(mut sinks) = self.intent_sinks.lock() {
                sinks.retain(|sink| sink.send(event.clone()).is_ok());
            }
        }
        let _ = self.tx.send(event);
    }

    /// Create a new best-effort subscriber for future events.
    ///
    /// This receiver is backed by the bounded broadcast channel. Slow
    /// consumers can observe `RecvError::Lagged` and skip dropped events.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<AppEvent> {
        self.tx.subscribe()
    }

    /// Create a lossless session-log subscriber for durable event capture.
    ///
    /// The normal broadcast channel is intentionally bounded for UI/control
    /// consumers. Session logging must not lose low-volume lifecycle events
    /// such as `SteerRequested` / `SteerQueued` during high-volume model
    /// streaming, so the bus keeps a separate unbounded fan-out for just the
    /// event kinds that the session log writer persists.
    ///
    /// Each item carries the [`Instant`] it was pushed into the lane, so a
    /// consumer can measure enqueue→consume latency (the session-log writer
    /// reports pathological lags — see [`warn_writer_lane_slow`]).
    pub fn subscribe_session_log(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<SessionLogLaneItem> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        if let Ok(mut sinks) = self.session_log_sinks.lock() {
            sinks.push(tx);
        }
        rx
    }

    /// Create a lossless intent subscriber.
    ///
    /// User intents (`AppEvent::ControlCommand`) share the bounded broadcast
    /// ring with per-token `ModelResponseDelta`s and multi-MB
    /// `ContextSnapshot`s, so a flooded ring could silently drop a user's
    /// click (approve, interrupt, start task) — consumers that ACT on
    /// intents must never lose one. This lane mirrors the session-log
    /// fan-out: an unbounded mpsc fed at the emit point, carrying only the
    /// low-volume [`app_event_rides_intent_lane`] subset, delivered in
    /// emission order. Human actions and the lifecycle events ordered with
    /// them are low-volume, so the unbounded queue is bounded in practice;
    /// the failure mode of a wedged consumer is memory growth, never a
    /// silently dropped action.
    ///
    /// The broadcast copy of every intent still exists for display-only
    /// consumers (waiters, UIs) that tolerate loss.
    pub fn subscribe_intents(&self) -> tokio::sync::mpsc::UnboundedReceiver<AppEvent> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        if let Ok(mut sinks) = self.intent_sinks.lock() {
            sinks.push(tx);
        }
        rx
    }
}

/// The event subset carried by the lossless intent lane
/// ([`EventBus::subscribe_intents`]): the user intents themselves plus the
/// low-volume lifecycle/bookkeeping events the intent-acting consumers
/// (control plane, task dispatcher, session supervisor, recording listener)
/// fold into the same ordered stream — alias/relationship mapping that routes
/// FUTURE intents, the end-of-session / display-revoke hygiene the control
/// plane owns, and display/task boundaries that start or stop recording.
/// `SharedView` rides along for the same hygiene: the control plane's
/// focus-annotation tracker (`shared_view_lifecycle`) must fold the
/// human-scale shared-view verbs in emission order to know what a later
/// revoke or session end has to clear. Everything here is rare; nothing
/// high-frequency may join this list.
pub fn app_event_rides_intent_lane(event: &AppEvent) -> bool {
    matches!(
        event,
        AppEvent::ControlCommand(_)
            | AppEvent::SessionIdentity { .. }
            | AppEvent::SessionRelationship { .. }
            | AppEvent::SessionEnded { .. }
            | AppEvent::UserDisplayGranted { .. }
            | AppEvent::UserDisplayRevoked { .. }
            | AppEvent::DisplayCaptureLost { .. }
            | AppEvent::VirtualDisplayCaptureLost { .. }
            | AppEvent::VirtualDisplayCaptureReadiness { .. }
            | AppEvent::SharedView { .. }
            | AppEvent::DisplayReady { .. }
            | AppEvent::TaskComplete { .. }
            // A recorded answer to a parked ask is a user action: losing it
            // silently drops the owner's reply to the asking session. Rare
            // by nature (one per resolved ask).
            | AppEvent::AgendaAskOutcome { .. }
    )
}

/// Convert an AppEvent to an OutboundEvent for external consumers.
/// Returns `None` for terminal-only events (Key, Resize, Tick, Quit, etc.)
/// that external consumers don't need.
pub fn app_event_to_outbound(event: &AppEvent) -> Option<crate::types::OutboundEvent> {
    use crate::types::OutboundEvent;

    match event {
        AppEvent::TurnStarted {
            session_id,
            turn,
            budget_pct,
            ..
        } => Some(OutboundEvent::TurnStarted {
            session_id: session_id.clone(),
            turn: *turn,
            budget_pct: *budget_pct,
        }),
        AppEvent::ModelResponse {
            session_id,
            turn,
            content,
            reasoning,
            source,
            ..
        } => {
            let summary = crate::types::format_model_summary(content);
            Some(OutboundEvent::ModelResponse {
                session_id: session_id.clone(),
                turn: *turn,
                summary,
                reasoning_summary: reasoning.clone(),
                source: source.clone(),
            })
        }
        AppEvent::ModelResponseDelta { session_id, text } => {
            Some(OutboundEvent::ModelResponseDelta {
                session_id: session_id.clone(),
                text: text.clone(),
            })
        }
        AppEvent::AgentStarted {
            session_id,
            turn,
            commands_preview,
            item_id,
            source,
            message_uuid,
        } => Some(OutboundEvent::AgentStarted {
            session_id: session_id.clone(),
            turn: *turn,
            commands_preview: commands_preview.clone(),
            item_id: item_id.clone(),
            source: source.clone(),
            message_uuid: message_uuid.clone(),
        }),
        AppEvent::AgentOutput {
            session_id,
            stdout,
            stderr,
            source,
            output_id,
            item_id,
            message_uuid,
        } => {
            // Wire edge: every WS connection JSON-escapes and sends this
            // payload, so it carries a bounded per-stream preview. The full
            // output is already persisted inline by the session log at the
            // emit site; frontends fetch it by `output_id` on demand.
            let (stdout, stdout_truncated) = crate::types::agent_output_wire_preview(stdout);
            let (stderr, stderr_truncated) = crate::types::agent_output_wire_preview(stderr);
            Some(OutboundEvent::AgentOutput {
                session_id: session_id.clone(),
                stdout,
                stderr,
                stdout_truncated,
                stderr_truncated,
                source: source.clone(),
                output_id: output_id.clone(),
                item_id: item_id.clone(),
                message_uuid: message_uuid.clone(),
            })
        }
        AppEvent::DoneSignal {
            session_id,
            message,
        } => Some(OutboundEvent::DoneSignal {
            session_id: session_id.clone(),
            message: message.clone(),
        }),
        AppEvent::TaskComplete {
            session_id,
            reason,
            summary,
            outcome: _,
        } => Some(OutboundEvent::TaskComplete {
            session_id: session_id.clone(),
            reason: reason.clone(),
            summary: summary.clone(),
        }),
        AppEvent::InterruptRequested { session_id } => Some(OutboundEvent::InterruptRequested {
            session_id: session_id.clone(),
        }),
        AppEvent::SessionStopRequested { .. } => None,
        // Hub-internal era signal; frontends see the outcome through the
        // ordinary SessionVitals emissions the fold re-mirrors.
        AppEvent::BackendCredentialAccount { .. } => None,
        // Loop-internal respawn signal; frontends follow the reload through
        // LogEntry lines and session lifecycle events.
        AppEvent::ReloadBackendCredentials { .. } => None,
        // Supervisor-internal lifecycle stamp; the Vault card polls it off
        // the served ReloadCandidate rows rather than a push event.
        AppEvent::BackendCredentialsReloadProgress { .. } => None,
        AppEvent::Interrupted { session_id, reason } => Some(OutboundEvent::Interrupted {
            session_id: session_id.clone(),
            reason: reason.clone(),
        }),
        AppEvent::SteerRequested {
            session_id,
            text,
            id,
        } => Some(OutboundEvent::SteerRequested {
            session_id: session_id.clone(),
            text: text.clone(),
            id: id.clone(),
        }),
        AppEvent::SteerQueued {
            session_id,
            id,
            reason,
        } => Some(OutboundEvent::SteerQueued {
            session_id: session_id.clone(),
            id: id.clone(),
            reason: reason.clone(),
        }),
        AppEvent::SteerAccepted {
            session_id,
            id,
            reason,
        } => Some(OutboundEvent::SteerAccepted {
            session_id: session_id.clone(),
            id: id.clone(),
            reason: reason.clone(),
        }),
        AppEvent::SteerDelivered {
            session_id,
            id,
            mid_turn,
        } => Some(OutboundEvent::SteerDelivered {
            session_id: session_id.clone(),
            id: id.clone(),
            mid_turn: *mid_turn,
        }),
        AppEvent::SteerCancelRequested { .. } => None,
        AppEvent::SteerCancelled {
            session_id,
            id,
            reason,
        } => Some(OutboundEvent::SteerCancelled {
            session_id: session_id.clone(),
            id: id.clone(),
            reason: reason.clone(),
        }),
        AppEvent::SteerCancelFailed {
            session_id,
            id,
            reason,
        } => Some(OutboundEvent::SteerCancelFailed {
            session_id: session_id.clone(),
            id: id.clone(),
            reason: reason.clone(),
        }),
        AppEvent::FollowUpStatus {
            session_id,
            id,
            text,
            status,
            reason,
        } => Some(OutboundEvent::FollowUpStatus {
            session_id: session_id.clone(),
            id: id.clone(),
            text: text.clone(),
            status: status.clone(),
            reason: reason.clone(),
        }),
        AppEvent::UserMessageEditStatus {
            session_id,
            user_turn_index,
            status,
            message,
        } => Some(OutboundEvent::UserMessageEditStatus {
            session_id: session_id.clone(),
            user_turn_index: *user_turn_index,
            status: status.clone(),
            message: message.clone(),
        }),
        AppEvent::FollowUpCancelRequested { .. } => None,
        AppEvent::SessionStarted { session_id, task } => Some(OutboundEvent::SessionStarted {
            session_id: session_id.clone(),
            task: task.clone(),
        }),
        AppEvent::TaskReceived {
            delegation_id,
            session_id,
        } => Some(OutboundEvent::TaskReceived {
            delegation_id: delegation_id.clone(),
            session_id: session_id.clone(),
        }),
        AppEvent::SessionIdentity {
            session_id,
            source,
            backend_session_id,
        } => Some(OutboundEvent::SessionIdentity {
            session_id: session_id.clone(),
            source: source.clone(),
            backend_session_id: backend_session_id.clone(),
        }),
        AppEvent::SessionRelationship {
            parent_session_id,
            child_session_id,
            relationship,
            ephemeral,
        } => Some(OutboundEvent::SessionRelationship {
            parent_session_id: parent_session_id.clone(),
            child_session_id: child_session_id.clone(),
            relationship: relationship.clone(),
            ephemeral: *ephemeral,
        }),
        AppEvent::SessionForkResult {
            request_id,
            parent_session_id,
            child_session_id,
            source,
            relationship,
            anchor_summary,
            error,
        } => Some(OutboundEvent::SessionForkResult {
            request_id: request_id.clone(),
            parent_session_id: parent_session_id.clone(),
            child_session_id: child_session_id.clone(),
            source: source.clone(),
            relationship: relationship.clone(),
            anchor_summary: anchor_summary.clone(),
            error: error.clone(),
        }),
        AppEvent::SessionCapabilities {
            session_id,
            capabilities,
        } => Some(OutboundEvent::SessionCapabilities {
            session_id: session_id.clone(),
            capabilities: capabilities.clone(),
        }),
        AppEvent::SessionGoal { session_id, goal } => Some(OutboundEvent::SessionGoal {
            session_id: session_id.clone(),
            goal: goal.clone(),
        }),
        AppEvent::SessionPrPublished { session_id, pr } => {
            Some(OutboundEvent::SessionPrPublished {
                session_id: session_id.clone(),
                pr: pr.clone(),
            })
        }
        AppEvent::SessionVitals { session_id, vitals } => Some(OutboundEvent::SessionVitals {
            session_id: session_id.clone(),
            vitals: vitals.clone(),
        }),
        // Hub-internal: the vitals hub folds these into SessionVitals,
        // which is the outbound (and session-logged) carrier.
        AppEvent::SessionActivity { .. } => None,
        AppEvent::SessionRateLimits { .. } => None,
        AppEvent::SessionClaudeAuthMode { .. } => None,
        AppEvent::SessionConfigFacts { .. } => None,
        AppEvent::SessionRecoveredFacts { .. } => None,
        AppEvent::SessionAttached { session_id, source } => Some(OutboundEvent::SessionAttached {
            session_id: session_id.clone(),
            source: source.clone(),
        }),
        AppEvent::SessionEnded {
            session_id,
            reason,
            error_kind,
        } => Some(OutboundEvent::SessionEnded {
            session_id: session_id.clone(),
            reason: reason.clone(),
            error_kind: error_kind.clone(),
        }),
        AppEvent::DebugScreenReady { display_id } => Some(OutboundEvent::DebugScreenReady {
            display_id: *display_id,
        }),
        AppEvent::DebugScreenTornDown { display_id } => Some(OutboundEvent::DebugScreenTornDown {
            display_id: *display_id,
        }),
        AppEvent::ApprovalRequired {
            session_id,
            id,
            command_preview,
            category,
        } => Some(OutboundEvent::ApprovalRequired {
            session_id: session_id.clone(),
            id: *id,
            command: command_preview.clone(),
            category: Some(category.to_string()),
        }),
        AppEvent::UserQuestionRequired {
            session_id,
            id,
            questions,
            expires_at_ms,
            held,
        } => Some(OutboundEvent::UserQuestion {
            session_id: session_id.clone(),
            id: *id,
            questions: questions.clone(),
            expires_at_ms: *expires_at_ms,
            held: *held,
        }),
        AppEvent::UserNotification {
            session_id,
            id,
            title,
            text,
            urgency,
            ts,
        } => Some(OutboundEvent::UserNotification {
            session_id: session_id.clone(),
            id: id.clone(),
            title: title.clone(),
            text: text.clone(),
            urgency: *urgency,
            ts: *ts,
        }),
        AppEvent::CoordinationRadar {
            session_id,
            id,
            state,
        } => Some(OutboundEvent::CoordinationRadar {
            session_id: session_id.clone(),
            id: id.clone(),
            state: *state,
        }),
        AppEvent::AutoApproved { preview } => Some(OutboundEvent::AutoApproved {
            preview: preview.clone(),
        }),
        AppEvent::ApprovalResolved {
            session_id,
            id,
            action,
        } => Some(OutboundEvent::ApprovalResolved {
            session_id: session_id.clone(),
            id: *id,
            action: action.clone(),
        }),
        AppEvent::HumanQuestionDetected { question } => Some(OutboundEvent::AskHuman {
            question: question.clone(),
        }),
        AppEvent::HumanResponseSent => Some(OutboundEvent::HumanResponseSent),
        AppEvent::RoundComplete {
            session_id,
            round,
            turns_in_round,
            ..
        } => Some(OutboundEvent::RoundComplete {
            session_id: session_id.clone(),
            round: *round,
            turns_in_round: *turns_in_round,
        }),
        AppEvent::DisplayReady {
            display_id,
            width,
            height,
            agent_visible,
        } => Some(OutboundEvent::DisplayReady {
            display_id: *display_id,
            width: *width,
            height: *height,
            agent_visible: *agent_visible,
        }),
        AppEvent::DisplayResize {
            display_id,
            width,
            height,
        } => Some(OutboundEvent::DisplayResize {
            display_id: *display_id,
            width: *width,
            height: *height,
        }),
        AppEvent::CuActionExecuted {
            event_id,
            session_id,
            display_id,
            kind,
            x,
            y,
            ref_w,
            ref_h,
            raw,
            ts,
        } => Some(OutboundEvent::CuAction {
            event_id: event_id.clone(),
            session_id: session_id.clone(),
            display_id: *display_id,
            kind: kind.clone(),
            x: *x,
            y: *y,
            ref_w: *ref_w,
            ref_h: *ref_h,
            raw: raw.clone(),
            ts: *ts,
        }),
        AppEvent::DisplayTaken { display_id } => Some(OutboundEvent::DisplayTaken {
            display_id: *display_id,
        }),
        AppEvent::DisplayReleased { display_id, note } => Some(OutboundEvent::DisplayReleased {
            display_id: *display_id,
            note: note.clone(),
        }),
        AppEvent::UserDisplayGranted {
            display_id,
            agent_visible,
        } => Some(OutboundEvent::UserDisplayGranted {
            display_id: *display_id,
            agent_visible: *agent_visible,
        }),
        AppEvent::UserDisplayRevoked { display_id, note } => {
            Some(OutboundEvent::UserDisplayRevoked {
                display_id: *display_id,
                note: note.clone(),
            })
        }
        AppEvent::DisplayRequestRaised {
            session_id,
            id,
            access,
            reason,
            expires_unix_ms,
        } => Some(OutboundEvent::DisplayRequestRaised {
            session_id: session_id.clone(),
            id: *id,
            access: access.clone(),
            reason: reason.clone(),
            expires_unix_ms: *expires_unix_ms,
        }),
        AppEvent::DisplayRequestResolved {
            session_id,
            id,
            outcome,
            access,
            duration,
        } => Some(OutboundEvent::DisplayRequestResolved {
            session_id: session_id.clone(),
            id: *id,
            outcome: outcome.clone(),
            access: access.clone(),
            duration: duration.clone(),
        }),
        AppEvent::ContextManagement { turn } => {
            Some(OutboundEvent::ContextManagement { turn: *turn })
        }
        AppEvent::BudgetWarning { pct, remaining } => Some(OutboundEvent::BudgetWarning {
            pct: *pct,
            remaining: *remaining,
        }),
        AppEvent::BudgetExhausted { remaining } => Some(OutboundEvent::BudgetExhausted {
            remaining: *remaining,
        }),
        AppEvent::SafetyCapReached => Some(OutboundEvent::SafetyCapReached),
        AppEvent::LoopError(msg) => Some(OutboundEvent::LoopError {
            message: msg.clone(),
        }),
        AppEvent::SubAgentResult { formatted } => Some(OutboundEvent::SubAgentResult {
            summary: formatted.clone(),
        }),
        AppEvent::UserTranscript { text, seq } => Some(OutboundEvent::UserTranscript {
            text: text.clone(),
            seq: *seq,
        }),
        AppEvent::PresenceLog { message, level, .. } => Some(OutboundEvent::PresenceLog {
            message: message.clone(),
            level: level
                .as_ref()
                .map(|l| crate::frontend::log_level_to_str(l).to_string()),
        }),
        AppEvent::PresenceUsageUpdate {
            total_tokens,
            context_window,
            usage_pct,
            provider,
            model,
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            cache_creation_tokens,
        } => Some(OutboundEvent::PresenceUsageUpdate {
            total_tokens: *total_tokens,
            context_window: *context_window,
            usage_pct: *usage_pct,
            provider: provider.clone(),
            model: model.clone(),
            prompt_tokens: *prompt_tokens,
            completion_tokens: *completion_tokens,
            cached_tokens: *cached_tokens,
            cache_creation_tokens: *cache_creation_tokens,
        }),
        AppEvent::LiveUsageUpdate {
            provider,
            model,
            input_tokens,
            output_tokens,
            cached_tokens,
            total_tokens,
            thinking_tokens,
            input_text_tokens,
            input_audio_tokens,
            input_image_tokens,
            cached_text_tokens,
            cached_audio_tokens,
            cached_image_tokens,
            output_text_tokens,
            output_audio_tokens,
        } => Some(OutboundEvent::LiveUsageUpdate {
            provider: provider.clone(),
            model: model.clone(),
            input_tokens: *input_tokens,
            output_tokens: *output_tokens,
            cached_tokens: *cached_tokens,
            total_tokens: *total_tokens,
            thinking_tokens: *thinking_tokens,
            input_text_tokens: *input_text_tokens,
            input_audio_tokens: *input_audio_tokens,
            input_image_tokens: *input_image_tokens,
            cached_text_tokens: *cached_text_tokens,
            cached_audio_tokens: *cached_audio_tokens,
            cached_image_tokens: *cached_image_tokens,
            output_text_tokens: *output_text_tokens,
            output_audio_tokens: *output_audio_tokens,
        }),
        AppEvent::UsageSnapshot {
            session_id,
            main,
            presence,
        } => Some(OutboundEvent::UsageUpdate {
            session_id: session_id.clone(),
            main: main.clone(),
            presence: presence.clone(),
        }),
        AppEvent::ContextSnapshot {
            session_id,
            source,
            label,
            request_id,
            request_index,
            turn,
            format,
            token_count,
            token_count_kind,
            context_window,
            hard_context_window,
            item_count,
            raw,
        } => Some(OutboundEvent::ContextSnapshot {
            session_id: session_id.clone(),
            source: source.clone(),
            label: label.clone(),
            request_id: request_id.clone(),
            request_index: *request_index,
            turn: *turn,
            format: format.clone(),
            token_count: *token_count,
            token_count_kind: token_count_kind.clone(),
            context_window: *context_window,
            hard_context_window: *hard_context_window,
            item_count: *item_count,
            raw: compact_context_snapshot_raw_for_outbound(
                raw,
                request_id.as_deref(),
                *request_index,
                format,
            ),
        }),
        AppEvent::StatusUpdate {
            turn,
            phase,
            autonomy,
            session_id,
            task,
        } => Some(OutboundEvent::Status {
            turn: *turn,
            phase: phase.clone(),
            autonomy: autonomy.clone(),
            session_id: session_id.clone(),
            task: task.clone(),
            external_agent: None,
        }),
        AppEvent::ExternalAgentChanged { agent } => Some(OutboundEvent::ExternalAgentChanged {
            agent: agent.clone(),
        }),
        AppEvent::AutonomyChanged { autonomy } => Some(OutboundEvent::AutonomyChanged {
            autonomy: autonomy.clone(),
        }),
        AppEvent::CapacityState { view } => {
            Some(OutboundEvent::CapacityState { view: view.clone() })
        }
        AppEvent::CodexThreadActionRequested {
            request_id,
            session_id,
            action,
            ..
        } => Some(OutboundEvent::CodexThreadActionRequested {
            request_id: request_id.clone(),
            session_id: session_id.clone(),
            action: action.clone(),
        }),
        AppEvent::CodexThreadActionResult {
            session_id,
            action,
            success,
            message,
            record_id,
        } => Some(OutboundEvent::CodexThreadActionResult {
            session_id: session_id.clone(),
            action: action.clone(),
            success: *success,
            message: message.clone(),
            record_id: record_id.clone(),
        }),
        AppEvent::SessionRenameResult {
            session_id,
            source,
            name,
            success,
            message,
        } => Some(OutboundEvent::SessionRenameResult {
            session_id: session_id.clone(),
            source: source.clone(),
            name: name.clone(),
            success: *success,
            message: message.clone(),
        }),
        AppEvent::SessionAgentConfigResult {
            session_id,
            request_id,
            source,
            backend_session_id,
            intendant_session_id,
            persisted_session_ids,
            success,
            message,
        } => Some(OutboundEvent::SessionAgentConfigResult {
            session_id: session_id.clone(),
            request_id: request_id.clone(),
            source: source.clone(),
            backend_session_id: backend_session_id.clone(),
            intendant_session_id: intendant_session_id.clone(),
            persisted_session_ids: persisted_session_ids.clone(),
            success: *success,
            message: message.clone(),
        }),
        AppEvent::ExternalFollowUpRequested { .. } => None,
        AppEvent::CodexConfigChanged {
            command,
            managed_command,
            managed_command_cleared,
            sandbox,
            approval_policy,
            model,
            model_cleared,
            reasoning_effort,
            reasoning_effort_cleared,
            service_tier,
            service_tier_cleared,
            web_search,
            network_access,
            writable_roots,
            managed_context,
            context_archive,
        } => Some(OutboundEvent::CodexConfigChanged {
            command: command.clone(),
            managed_command: managed_command.clone(),
            managed_command_cleared: *managed_command_cleared,
            sandbox: sandbox.clone(),
            approval_policy: approval_policy.clone(),
            model: model.clone(),
            model_cleared: *model_cleared,
            reasoning_effort: reasoning_effort.clone(),
            reasoning_effort_cleared: *reasoning_effort_cleared,
            service_tier: service_tier.clone(),
            service_tier_cleared: *service_tier_cleared,
            web_search: *web_search,
            network_access: *network_access,
            writable_roots: writable_roots.clone(),
            managed_context: managed_context.clone(),
            context_archive: context_archive.clone(),
        }),
        AppEvent::ClaudeConfigChanged {
            model,
            model_cleared,
            effort,
            effort_cleared,
            permission_mode,
            allowed_tools,
        } => Some(OutboundEvent::ClaudeConfigChanged {
            model: model.clone(),
            model_cleared: *model_cleared,
            effort: effort.clone(),
            effort_cleared: *effort_cleared,
            permission_mode: permission_mode.clone(),
            allowed_tools: allowed_tools.clone(),
        }),
        AppEvent::KimiConfigChanged {
            command,
            model,
            model_cleared,
            thinking,
            thinking_cleared,
            permission_mode,
            plan_mode,
            swarm_mode,
            allowed_tools,
            allowed_tools_cleared,
        } => Some(OutboundEvent::KimiConfigChanged {
            command: command.clone(),
            model: model.clone(),
            model_cleared: *model_cleared,
            thinking: thinking.clone(),
            thinking_cleared: *thinking_cleared,
            permission_mode: permission_mode.clone(),
            plan_mode: *plan_mode,
            swarm_mode: *swarm_mode,
            allowed_tools: allowed_tools.clone(),
            allowed_tools_cleared: *allowed_tools_cleared,
        }),
        AppEvent::LogEntry {
            session_id,
            level,
            source,
            content,
            turn,
        } => Some(OutboundEvent::LogEntry {
            level: level.clone(),
            source: source.clone(),
            content: content.clone(),
            turn: *turn,
            session_id: session_id.clone(),
            user_turn_index: None,
            user_turn_revision: None,
            replacement_for_user_turn_index: None,
            attachments: Vec::new(),
        }),
        AppEvent::SessionNote {
            session_id,
            note_id,
            text,
            attachments,
            source,
            ts,
        } => Some(OutboundEvent::SessionNote {
            session_id: session_id.clone(),
            note_id: note_id.clone(),
            text: text.clone(),
            attachments: attachments.clone(),
            source: source.clone(),
            ts: *ts,
        }),
        AppEvent::UserMessageRewind {
            session_id,
            user_turn_index,
            turns_removed,
        } => Some(OutboundEvent::UserMessageRewind {
            session_id: session_id.clone(),
            user_turn_index: *user_turn_index,
            turns_removed: *turns_removed,
        }),
        AppEvent::UserMessageLog {
            session_id,
            content,
            user_turn_index,
            user_turn_revision,
            replacement_for_user_turn_index,
            attachments,
        } => Some(OutboundEvent::LogEntry {
            level: "info".to_string(),
            source: "User".to_string(),
            content: content.clone(),
            turn: None,
            session_id: session_id.clone(),
            user_turn_index: *user_turn_index,
            user_turn_revision: *user_turn_revision,
            replacement_for_user_turn_index: *replacement_for_user_turn_index,
            attachments: attachments.clone(),
        }),
        AppEvent::RecordingStarted { stream_name } => Some(OutboundEvent::RecordingStarted {
            stream_name: stream_name.clone(),
        }),
        AppEvent::RecordingStopped { stream_name } => Some(OutboundEvent::RecordingStopped {
            stream_name: stream_name.clone(),
        }),
        AppEvent::RecordingDeleted { stream_name } => Some(OutboundEvent::RecordingDeleted {
            stream_name: stream_name.clone(),
        }),
        AppEvent::RecordingError {
            stream_name,
            message,
        } => Some(OutboundEvent::RecordingError {
            stream_name: stream_name.clone(),
            message: message.clone(),
        }),
        AppEvent::DisplayMetrics { snapshot } => Some(OutboundEvent::DisplayMetrics {
            display_id: snapshot.display_id,
            capture_fps: snapshot.capture_fps,
            capture_drops: snapshot.capture_drops,
            encode_fps: snapshot.encode_fps,
            encode_freshness_avg_ms: snapshot.encode_freshness_avg_ms,
            encode_drops: snapshot.encode_drops,
            peer_count: snapshot.peer_count,
            peer_drops: snapshot.peer_drops,
            resolution_width: snapshot.resolution.0,
            resolution_height: snapshot.resolution.1,
            tile_damage_samples: snapshot.tile_damage_samples,
            tile_dirty_rects: snapshot.tile_dirty_rects,
            tile_dirty_tiles: snapshot.tile_dirty_tiles,
            tile_dirty_fraction_avg: snapshot.tile_dirty_fraction_avg,
            tile_delta_cadence_skips: snapshot.tile_delta_cadence_skips,
            tile_delta_records: snapshot.tile_delta_records,
            tile_delta_fps: snapshot.tile_delta_fps,
            tile_delta_kbps: snapshot.tile_delta_kbps,
            tile_snapshot_records: snapshot.tile_snapshot_records,
            tile_snapshot_frames: snapshot.tile_snapshot_frames,
            tile_snapshot_kbps: snapshot.tile_snapshot_kbps,
        }),
        AppEvent::DisplayCaptureLost {
            display_id, reason, ..
        } => Some(OutboundEvent::DisplayCaptureLost {
            display_id: *display_id,
            reason: reason.clone(),
        }),
        AppEvent::VirtualDisplayCreateFailed { reason } => Some(OutboundEvent::LogEntry {
            level: "error".to_string(),
            source: "display".to_string(),
            content: reason.clone(),
            turn: None,
            session_id: None,
            user_turn_index: None,
            user_turn_revision: None,
            replacement_for_user_turn_index: None,
            attachments: Vec::new(),
        }),
        AppEvent::DisplayApprovalPending {
            display_id,
            backend,
        } => Some(OutboundEvent::DisplayApprovalPending {
            display_id: *display_id,
            backend: backend.to_string(),
        }),
        AppEvent::SharedView {
            session_id,
            action,
            display_target,
            display_id,
            reason,
            region,
            note,
        } => Some(OutboundEvent::SharedView {
            session_id: session_id.clone(),
            action: action.clone(),
            display_target: display_target.clone(),
            display_id: *display_id,
            reason: reason.clone(),
            region: region.clone(),
            note: note.clone(),
        }),
        AppEvent::BrowserWorkspaceChanged {
            kind,
            workspace,
            workspace_id,
            message,
        } => Some(OutboundEvent::BrowserWorkspaceChanged {
            kind: kind.clone(),
            workspace: workspace.clone(),
            workspace_id: workspace_id.clone(),
            message: message.clone(),
        }),
        AppEvent::UploadReady { descriptor } => Some(OutboundEvent::UploadReady {
            descriptor: descriptor.clone(),
        }),
        AppEvent::UploadDeleted { id } => Some(OutboundEvent::UploadDeleted { id: id.clone() }),
        AppEvent::FileChanged {
            path,
            kind,
            lines_added,
            lines_removed,
        } => {
            let kind_str = serde_json::to_value(kind)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| "modified".to_string());
            Some(OutboundEvent::FileChanged {
                path: path.clone(),
                kind: kind_str,
                lines_added: *lines_added,
                lines_removed: *lines_removed,
            })
        }
        // The daemon-side consumer (git-vitals wakeup) subscribes to the
        // bus directly; the broadcast twin only tells an open Changes tab
        // to refetch. `cwd` stays daemon-side — the frontend re-asks the
        // API for its current target rather than trusting a backend path.
        AppEvent::SessionVcsActivity {
            session_id, kind, ..
        } => Some(OutboundEvent::SessionVcsChanged {
            session_id: session_id.clone(),
            kind: kind.clone(),
        }),
        AppEvent::SnapshotCreated { round_id } => Some(OutboundEvent::SnapshotCreated {
            round_id: *round_id,
        }),
        AppEvent::RolledBack {
            from_id,
            to_id,
            files_reverted,
        } => Some(OutboundEvent::RolledBack {
            from_id: *from_id,
            to_id: *to_id,
            files_reverted: *files_reverted,
        }),
        AppEvent::Redone { to_id } => Some(OutboundEvent::Redone { to_id: *to_id }),
        AppEvent::HistoryPruned {
            branches_removed,
            bytes_freed,
        } => Some(OutboundEvent::HistoryPruned {
            branches_removed: *branches_removed,
            bytes_freed: *bytes_freed,
        }),
        AppEvent::ConversationRolledBack {
            session_id,
            round_id,
            turns_removed,
            backend,
            method,
        } => Some(OutboundEvent::ConversationRolledBack {
            session_id: session_id.clone(),
            round_id: *round_id,
            turns_removed: *turns_removed,
            backend: backend.clone(),
            method: method.clone(),
        }),
        AppEvent::AgendaChanged { item, counts, seq } => Some(OutboundEvent::AgendaChanged {
            item: Box::new(item.clone()),
            counts: *counts,
            seq: *seq,
        }),
        AppEvent::ExternalAgentsChanged { agents } => Some(OutboundEvent::ExternalAgentsChanged {
            agents: agents.clone(),
        }),
        // Supervisor-internal delivery signal: browsers already see the
        // resolution via AgendaChanged + ApprovalResolved.
        AppEvent::AgendaAskOutcome { .. } => None,
        AppEvent::MemoryChanged { claim } => Some(OutboundEvent::MemoryChanged {
            claim: claim.clone(),
        }),
        // Input event for the agent loop — not broadcast to browsers.
        AppEvent::ConversationRollbackRequested { .. } => None,
        // Internal events — not broadcast to external consumers
        AppEvent::Tick
        | AppEvent::JsonExtracted { .. }
        | AppEvent::SessionFileActivity { .. }
        | AppEvent::SessionCwdAnnounced { .. }
        | AppEvent::SessionDirChanged { .. }
        | AppEvent::ControlCommand(_)
        | AppEvent::PresenceReady
        | AppEvent::PresenceConnected { .. }
        | AppEvent::PresenceDisconnected
        | AppEvent::VoiceLog { .. }
        | AppEvent::PresenceCheckpointReceived { .. }
        | AppEvent::VoiceDiagnostic { .. }
        | AppEvent::VoiceModelRerouted { .. }
        | AppEvent::LiveAudioStarted { .. }
        | AppEvent::LiveAudioProgress { .. }
        | AppEvent::LiveAudioCompleted { .. }
        | AppEvent::VirtualDisplayCaptureLost { .. }
        | AppEvent::VirtualDisplayCaptureReadiness { .. } => None,
    }
}

/// How long buffered `ModelResponseDelta` text may wait before the outbound
/// broadcaster flushes it (see [`spawn_outbound_broadcaster`]).
const DELTA_COALESCE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(40);

/// Safety flush: once this much delta text is buffered across sessions,
/// flush immediately instead of waiting for the tick — bounds worst-case
/// buffering (and the size of a single outbound line) under a sustained
/// flood that keeps the event receiver permanently ready.
const DELTA_COALESCE_MAX_BUFFERED_BYTES: usize = 64 * 1024;

/// Per-session buffered delta text, insertion-ordered so a flush emits
/// sessions in first-arrival order (per-session text order is exact).
#[derive(Default)]
struct DeltaCoalesceBuffer {
    pending: Vec<(Option<String>, String)>,
    buffered_bytes: usize,
}

impl DeltaCoalesceBuffer {
    fn push(&mut self, session_id: &Option<String>, text: &str) {
        self.buffered_bytes += text.len();
        if let Some((_, buffered)) = self
            .pending
            .iter_mut()
            .find(|(pending_session, _)| pending_session == session_id)
        {
            buffered.push_str(text);
            return;
        }
        self.pending.push((session_id.clone(), text.to_string()));
    }

    fn should_flush_early(&self) -> bool {
        self.buffered_bytes >= DELTA_COALESCE_MAX_BUFFERED_BYTES
    }

    /// Emit one merged `model_response_delta` line per buffered session.
    /// Payload shape is identical to an uncoalesced delta — only the text
    /// spans are concatenated — so consumers that append deltas observe
    /// the same byte stream.
    fn flush(&mut self, outbound_tx: &tokio::sync::broadcast::Sender<String>) {
        for (session_id, text) in self.pending.drain(..) {
            let outbound = crate::types::OutboundEvent::ModelResponseDelta {
                session_id,
                text: text.into(),
            };
            if let Ok(json) = serde_json::to_string(&outbound) {
                let _ = outbound_tx.send(json);
            }
        }
        self.buffered_bytes = 0;
    }
}

/// Spawn a task that converts AppEvents to OutboundEvents and broadcasts them.
///
/// This is the single point where AppEvents are converted to the external
/// format used by the control socket, web gateway, and JSON stdout.
///
/// Per-token `ModelResponseDelta` events are coalesced here — the single
/// outbound choke point — instead of fanning one wire line (and one WS
/// message per connection) out per token: delta text buffers per session
/// and flushes via an on-demand ~40ms timer (armed only while deltas are
/// buffered so idle daemons incur zero timer wakes), when the buffer crosses
/// a size cap, or IMMEDIATELY before any non-delta event is forwarded, so
/// deltas never reorder against other events and per-session text order is
/// preserved.
pub fn spawn_outbound_broadcaster(
    mut event_rx: tokio::sync::broadcast::Receiver<AppEvent>,
    outbound_tx: tokio::sync::broadcast::Sender<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut deltas = DeltaCoalesceBuffer::default();
        let mut flush_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        loop {
            let has_pending_flush = flush_sleep.is_some();
            tokio::select! {
                recv = event_rx.recv() => match recv {
                    Ok(AppEvent::ModelResponseDelta { session_id, text }) => {
                        deltas.push(&session_id, &text);
                        if deltas.should_flush_early() {
                            deltas.flush(&outbound_tx);
                            flush_sleep = None;
                        } else if flush_sleep.is_none() {
                            flush_sleep =
                                Some(Box::pin(tokio::time::sleep(DELTA_COALESCE_INTERVAL)));
                        }
                    }
                    Ok(event) => {
                        // Ordering barrier: buffered deltas were emitted
                        // before this event — flush them first.
                        if !deltas.pending.is_empty() {
                            deltas.flush(&outbound_tx);
                            flush_sleep = None;
                        }
                        if let Some(outbound) = app_event_to_outbound(&event) {
                            if let Ok(json) = serde_json::to_string(&outbound) {
                                let _ = outbound_tx.send(json);
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        deltas.flush(&outbound_tx);
                        break;
                    }
                },
                _ = async {
                    match flush_sleep.as_mut() {
                        Some(sleep) => sleep.as_mut().await,
                        None => std::future::pending().await,
                    }
                }, if has_pending_flush => {
                    deltas.flush(&outbound_tx);
                    flush_sleep = None;
                }
            }
        }
    })
}

/// Spawn a task that persists AppEvents to the session log on disk.
///
/// This is the single point where events flowing through the bus are written
/// to `session.jsonl`. Which events arrive here is a two-part contract:
///
/// - the emitter's disposition: an event already written to its owning
///   session's log at the point of origin is emitted with
///   [`EventBus::send_already_persisted`] and never enters the lane (the
///   native loop's `ModelResponse`; external drains persisting inline),
///   while [`EventBus::send`] routes an event here when this writer is its
///   only path to disk (e.g. an external-agent `ModelResponse` with no
///   inline copy);
/// - the lane filter ([`app_event_writes_to_session_log`]): the low-volume
///   subset this writer persists at all. Events inline-logged at their
///   origin and never lane-routed (turn_start, agent_input/output, approval
///   decisions, etc.) are simply not handled in
///   [`write_event_to_session_log`].
///
/// Per item the task measures enqueue→consume (how long the event sat in the
/// lossless lane) and consume→durable (how long the locked append+flush took)
/// and reports pathological stalls on stderr via [`warn_writer_lane_slow`] —
/// forensics for the observed "broadcast seen, session-log row absent for
/// minutes" class, which this loop's silence made undecidable between a
/// never-polled task and a consumed-then-stuck write.
///
/// Counterpart to `spawn_outbound_broadcaster` which handles the WebSocket/
/// control-socket broadcast path.
pub fn spawn_session_log_writer(
    mut event_rx: tokio::sync::mpsc::UnboundedReceiver<SessionLogLaneItem>,
    session_log: crate::SharedSessionLog,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_slow_warn: Option<Instant> = None;
        while let Some((event, enqueued_at)) = event_rx.recv().await {
            let consumed_at = Instant::now();
            write_event_to_session_log(&session_log, &event);
            warn_writer_lane_slow(
                "session-log-writer",
                || debug_variant_name(&event),
                consumed_at.saturating_duration_since(enqueued_at),
                consumed_at.elapsed(),
                &mut last_slow_warn,
            );
        }
    })
}

/// A writer-lane stage (enqueue→consume or consume→durable) longer than this
/// is reported as pathological.
pub const WRITER_LANE_SLOW_THRESHOLD: Duration = Duration::from_secs(5);

/// Minimum spacing between SLOW reports from one writer task, so a clearing
/// stall (a backlog of delayed items all draining at once) cannot storm the
/// daemon log.
pub const WRITER_LANE_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Report a pathologically slow durable-writer event on stderr.
///
/// The durable writer tasks (session-log above, `peer::log_writer`) call this
/// once per item with the item's measured stages:
///
/// - `enqueue_to_consume`: producer `send` → writer task `recv` return. Large
///   values mean the item sat in the channel — an unpolled/wedged writer task
///   (or, for the bounded peer channel, upstream backpressure).
/// - `consume_to_durable`: `recv` return → append+flush returned. Large
///   values mean the write path itself blocked (lock contention or a stuck
///   filesystem syscall).
///
/// Emits at most one line per [`WRITER_LANE_WARN_INTERVAL`] per task
/// (`last_warned` is task-local state) and nothing below
/// [`WRITER_LANE_SLOW_THRESHOLD`], so the happy path stays silent. The line
/// lands on stderr, which the daemon-log tees already capture in tests and CI
/// dumps. Returns whether a line was emitted (observable for tests).
pub fn warn_writer_lane_slow(
    task: &str,
    event_kind: impl FnOnce() -> String,
    enqueue_to_consume: Duration,
    consume_to_durable: Duration,
    last_warned: &mut Option<Instant>,
) -> bool {
    if enqueue_to_consume < WRITER_LANE_SLOW_THRESHOLD
        && consume_to_durable < WRITER_LANE_SLOW_THRESHOLD
    {
        return false;
    }
    let now = Instant::now();
    if let Some(previous) = *last_warned {
        if now.saturating_duration_since(previous) < WRITER_LANE_WARN_INTERVAL {
            return false;
        }
    }
    *last_warned = Some(now);
    eprintln!(
        "[{task}] SLOW event={} enqueue_to_consume={:.1}s consume_to_durable={:.1}s",
        event_kind(),
        enqueue_to_consume.as_secs_f64(),
        consume_to_durable.as_secs_f64(),
    );
    true
}

/// Variant name of a `Debug`-rendered enum value (`SessionNote`,
/// `StatusChanged`, …): the token before the first space, brace, or paren.
/// Diagnostics-only — evaluated on the rate-limited pathological path, never
/// per event.
pub fn debug_variant_name(value: &impl std::fmt::Debug) -> String {
    let rendered = format!("{value:?}");
    rendered
        .split([' ', '{', '('])
        .next()
        .unwrap_or("unknown")
        .to_string()
}

fn app_event_writes_to_session_log(event: &AppEvent) -> bool {
    matches!(
        event,
        AppEvent::AgentStarted { .. }
            | AppEvent::DoneSignal { .. }
            | AppEvent::TaskComplete { .. }
            | AppEvent::SteerRequested { .. }
            | AppEvent::SteerQueued { .. }
            | AppEvent::SteerAccepted { .. }
            | AppEvent::SteerDelivered { .. }
            | AppEvent::SteerCancelled { .. }
            | AppEvent::SteerCancelFailed { .. }
            | AppEvent::InterruptRequested { .. }
            | AppEvent::Interrupted { .. }
            | AppEvent::SessionStarted { .. }
            | AppEvent::SessionIdentity { .. }
            | AppEvent::SessionRelationship { .. }
            | AppEvent::SessionCapabilities { .. }
            | AppEvent::SessionGoal { .. }
            | AppEvent::SessionVitals { .. }
            | AppEvent::SessionAttached { .. }
            | AppEvent::SessionEnded { .. }
            | AppEvent::SafetyCapReached
            | AppEvent::SubAgentResult { .. }
            | AppEvent::RoundComplete { .. }
            | AppEvent::AutoApproved { .. }
            | AppEvent::ApprovalResolved { .. }
            | AppEvent::HumanQuestionDetected { .. }
            | AppEvent::HumanResponseSent
            | AppEvent::SessionNote { .. }
            | AppEvent::UserNotification { .. }
            | AppEvent::DisplayReady { .. }
            | AppEvent::DisplayResize { .. }
            | AppEvent::DisplayTaken { .. }
            | AppEvent::DisplayReleased { .. }
            | AppEvent::DisplayCaptureLost { .. }
            | AppEvent::VirtualDisplayCaptureLost { .. }
            | AppEvent::VirtualDisplayCaptureReadiness { .. }
            | AppEvent::VirtualDisplayCreateFailed { .. }
            | AppEvent::DisplayApprovalPending { .. }
            | AppEvent::SharedView { .. }
            | AppEvent::UserDisplayGranted { .. }
            | AppEvent::UserDisplayRevoked { .. }
            | AppEvent::DebugScreenReady { .. }
            | AppEvent::DebugScreenTornDown { .. }
            | AppEvent::RecordingStarted { .. }
            | AppEvent::RecordingStopped { .. }
            | AppEvent::RecordingError { .. }
            | AppEvent::RecordingDeleted { .. }
            | AppEvent::PresenceLog { .. }
            | AppEvent::PresenceUsageUpdate { .. }
            | AppEvent::LiveUsageUpdate { .. }
            | AppEvent::ContextSnapshot { .. }
            | AppEvent::LiveAudioStarted { .. }
            | AppEvent::LiveAudioProgress { .. }
            | AppEvent::LiveAudioCompleted { .. }
            | AppEvent::ModelResponse { .. }
            | AppEvent::FileChanged { .. }
            | AppEvent::SnapshotCreated { .. }
            | AppEvent::RolledBack { .. }
            | AppEvent::Redone { .. }
            | AppEvent::HistoryPruned { .. }
            | AppEvent::ConversationRolledBack { .. }
    )
}

/// Write a single AppEvent to the session log if it isn't already logged
/// inline by the agent loop (see [`spawn_session_log_writer`] for the full
/// emit-site disposition contract).
fn write_event_to_session_log(session_log: &crate::SharedSessionLog, event: &AppEvent) {
    let Ok(mut log) = session_log.lock() else {
        return;
    };

    match event {
        // ---- Events NOT logged inline — this writer is their only path to disk ----

        // Agent lifecycle
        AppEvent::AgentStarted {
            session_id,
            turn,
            commands_preview,
            item_id,
            source,
            message_uuid,
        } => {
            log.agent_started_with_session_id(
                session_id.as_deref(),
                *turn,
                commands_preview,
                item_id.as_deref(),
                source.as_deref(),
                message_uuid.as_deref(),
            );
        }
        AppEvent::DoneSignal {
            session_id,
            message,
        } => {
            log.done_signal_for_session(session_id.as_deref(), message.as_deref());
        }
        AppEvent::TaskComplete {
            session_id,
            reason,
            summary,
            outcome: _,
        } => {
            log.task_complete_for_session(session_id.as_deref(), reason, summary.as_deref());
        }
        AppEvent::SteerRequested {
            session_id,
            text,
            id,
        } => {
            log.steer_requested(session_id.as_deref(), id, text);
        }
        AppEvent::SteerQueued {
            session_id,
            id,
            reason,
        } => {
            log.steer_queued(session_id.as_deref(), id, reason);
        }
        AppEvent::SteerAccepted {
            session_id,
            id,
            reason,
        } => {
            log.steer_accepted(session_id.as_deref(), id, reason);
        }
        AppEvent::SteerDelivered {
            session_id,
            id,
            mid_turn,
        } => {
            log.steer_delivered(session_id.as_deref(), id, *mid_turn);
        }
        AppEvent::SteerCancelled {
            session_id,
            id,
            reason,
        } => {
            log.steer_cancelled(session_id.as_deref(), id, reason);
        }
        AppEvent::SteerCancelFailed {
            session_id,
            id,
            reason,
        } => {
            log.steer_cancel_failed(session_id.as_deref(), id, reason);
        }
        AppEvent::InterruptRequested { .. } => {
            log.info("Interrupt requested");
        }
        AppEvent::Interrupted { reason, .. } => {
            log.info(&format!("Interrupted: {}", reason));
        }
        AppEvent::SessionStarted { session_id, task } => {
            log.session_started(session_id, task.as_deref());
        }
        AppEvent::SessionIdentity {
            session_id,
            source,
            backend_session_id,
        } => {
            log.session_identity(session_id, source, backend_session_id);
        }
        AppEvent::SessionRelationship {
            parent_session_id,
            child_session_id,
            relationship,
            ephemeral,
        } => {
            log.session_relationship(
                parent_session_id,
                child_session_id,
                relationship,
                *ephemeral,
            );
        }
        AppEvent::SessionCapabilities {
            session_id,
            capabilities,
        } => {
            log.session_capabilities(session_id, capabilities);
        }
        AppEvent::SessionGoal { session_id, goal } => {
            log.session_goal(session_id, goal.as_ref());
        }
        AppEvent::SessionPrPublished { session_id, pr } => {
            log.session_pr_published(session_id, pr);
        }
        AppEvent::SessionVitals { session_id, vitals } => {
            log.session_vitals(session_id, vitals);
        }
        AppEvent::SessionAttached { session_id, source } => {
            log.session_attached(session_id, source);
        }
        AppEvent::SessionEnded {
            session_id, reason, ..
        } => {
            log.session_ended(session_id, reason);
        }
        AppEvent::SafetyCapReached => {
            log.safety_cap_reached();
        }
        AppEvent::SubAgentResult { formatted } => {
            log.sub_agent_result(formatted);
        }
        AppEvent::SessionNote {
            session_id,
            note_id,
            text,
            attachments,
            source,
            ts,
        } => {
            log.session_note(
                session_id.as_deref(),
                note_id,
                text,
                attachments,
                source.as_deref(),
                *ts,
            );
        }
        AppEvent::UserNotification {
            session_id,
            id,
            title,
            text,
            urgency,
            ts,
        } => {
            log.user_notification(
                session_id.as_deref(),
                id,
                title.as_deref(),
                text,
                *urgency,
                *ts,
            );
        }
        AppEvent::RoundComplete {
            round,
            turns_in_round,
            ..
        } => {
            log.round_complete(*round, *turns_in_round);
        }

        // Approval / human interaction
        AppEvent::AutoApproved { preview } => {
            log.auto_approved(preview);
        }
        AppEvent::ApprovalResolved { id, action, .. } => {
            log.approval_resolved(*id, action);
        }
        AppEvent::HumanQuestionDetected { question } => {
            log.human_question(question);
        }
        AppEvent::HumanResponseSent => {
            log.human_response_sent();
        }

        // Display / vision
        AppEvent::DisplayReady {
            display_id,
            width,
            height,
            agent_visible,
        } => {
            log.display_ready(*display_id, *width, *height, *agent_visible);
        }
        AppEvent::DisplayResize {
            display_id,
            width,
            height,
        } => {
            log.display_resize(*display_id, *width, *height);
        }
        AppEvent::DisplayTaken { display_id } => {
            log.display_taken(*display_id);
        }
        AppEvent::DisplayReleased { display_id, note } => {
            log.display_released(*display_id, note.as_deref());
        }
        AppEvent::DisplayCaptureLost {
            display_id, reason, ..
        } => {
            log.warn(&format!("Display :{} capture lost: {}", display_id, reason));
        }
        AppEvent::VirtualDisplayCreateFailed { reason } => {
            log.warn(reason);
        }
        AppEvent::DisplayApprovalPending {
            display_id,
            backend,
        } => {
            log.info(&format!(
                "Display :{} waiting for OS approval ({backend} portal)",
                display_id
            ));
        }
        AppEvent::SharedView {
            action,
            display_id,
            display_target,
            reason,
            note,
            ..
        } => {
            let target = display_id
                .map(|id| format!(":{}", id))
                .or_else(|| display_target.clone())
                .unwrap_or_else(|| "default display".to_string());
            let detail = reason
                .as_deref()
                .or(note.as_deref())
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(": {}", s))
                .unwrap_or_default();
            log.info(&format!("Shared view {} on {}{}", action, target, detail));
        }
        AppEvent::UserDisplayGranted {
            display_id,
            agent_visible,
        } => {
            log.info(&format!(
                "User display {} recorded (display_id: {})",
                if *agent_visible {
                    "access grant"
                } else {
                    "private view"
                },
                display_id
            ));
        }
        AppEvent::UserDisplayRevoked { display_id, note } => {
            let msg = if let Some(n) = note {
                format!(
                    "User display access revoked (display_id: {}): {}",
                    display_id, n
                )
            } else {
                format!("User display access revoked (display_id: {})", display_id)
            };
            log.info(&msg);
        }
        AppEvent::DebugScreenReady { display_id } => {
            log.debug_screen_ready(*display_id);
        }
        AppEvent::DebugScreenTornDown { display_id } => {
            log.debug_screen_torn_down(*display_id);
        }

        // Recording
        AppEvent::RecordingStarted { stream_name } => {
            log.recording_started(stream_name);
        }
        AppEvent::RecordingStopped { stream_name } => {
            log.recording_stopped(stream_name);
        }
        AppEvent::RecordingError {
            stream_name,
            message,
        } => {
            log.recording_error(stream_name, message);
        }
        AppEvent::RecordingDeleted { stream_name } => {
            log.recording_deleted(stream_name);
        }

        // Presence / voice
        AppEvent::PresenceLog { message, level, .. } => {
            let level_str = level.as_ref().map(|l| crate::frontend::log_level_to_str(l));
            log.presence_log(message, level_str);
        }
        AppEvent::PresenceUsageUpdate {
            provider,
            model,
            total_tokens,
            context_window,
            usage_pct,
            ..
        } => {
            log.presence_usage_update(provider, model, *total_tokens, *context_window, *usage_pct);
        }
        AppEvent::LiveUsageUpdate {
            provider,
            model,
            total_tokens,
            ..
        } => {
            log.live_usage_update(provider, model, *total_tokens);
        }
        AppEvent::ContextSnapshot {
            session_id,
            source,
            label,
            request_id,
            request_index,
            turn,
            format,
            token_count,
            token_count_kind,
            context_window,
            hard_context_window,
            item_count,
            raw,
        } => {
            log.context_snapshot_for_session(
                session_id.as_deref(),
                source,
                label,
                request_id.as_deref(),
                *request_index,
                *turn,
                format,
                *token_count,
                token_count_kind.as_deref(),
                *context_window,
                *hard_context_window,
                *item_count,
                raw,
            );
        }

        // Live audio sub-agent lifecycle
        AppEvent::LiveAudioStarted { id, provider } => {
            log.live_audio_started(id, provider);
        }
        AppEvent::LiveAudioProgress {
            id,
            state,
            elapsed_secs,
            transcript_preview,
        } => {
            log.live_audio_progress(id, state, *elapsed_secs, transcript_preview);
        }
        AppEvent::LiveAudioCompleted {
            id,
            status,
            quarantine_count,
            ..
        } => {
            log.live_audio_completed(id, status, *quarantine_count);
        }

        // Disposition-routed (see `EventBus::send_already_persisted`): only
        // `ModelResponse` events whose emitter did NOT persist them inline
        // reach this lane — external-agent responses with no inline copy
        // (added in 5f940065 when they were falling through to the wildcard
        // and never persisting), for which this writer is the only path to
        // disk. Inline-persisting emitters (the native loop, supervised
        // external drains) skip the lane at the emit site, so this arm
        // cannot double-count their tokens or re-append their `model.txt`.
        AppEvent::ModelResponse {
            session_id,
            content,
            usage,
            reasoning,
            source,
            ..
        } => {
            if !content.is_empty() {
                log.model_response_for_session(
                    session_id.as_deref(),
                    content,
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.total_tokens,
                    usage.cached_tokens,
                    usage.cache_creation_tokens,
                    source.as_deref(),
                );
            }
            if let Some(ref r) = reasoning {
                log.reasoning_content_for_session(
                    session_id.as_deref(),
                    source.as_deref(),
                    Some(r.as_str()),
                    None,
                );
            }
        }

        // File watcher
        AppEvent::FileChanged {
            path,
            kind,
            lines_added,
            lines_removed,
        } => {
            let kind_str = serde_json::to_value(kind)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| "modified".to_string());
            log.info(&format!(
                "file_{}: {} (+{}/-{})",
                kind_str, path, lines_added, lines_removed
            ));
        }
        AppEvent::SnapshotCreated { round_id } => {
            log.snapshot_created(*round_id);
        }
        AppEvent::RolledBack {
            from_id,
            to_id,
            files_reverted,
        } => {
            log.rolled_back(*from_id, *to_id, *files_reverted);
        }
        AppEvent::Redone { to_id } => {
            log.redone(*to_id);
        }
        AppEvent::HistoryPruned {
            branches_removed,
            bytes_freed,
        } => {
            log.history_pruned(*branches_removed, *bytes_freed);
        }
        AppEvent::ConversationRolledBack {
            session_id: _,
            round_id,
            turns_removed,
            backend,
            method,
        } => {
            log.conversation_rolled_back(*round_id, *turns_removed, backend, method);
        }
        AppEvent::ConversationRollbackRequested { .. } => {
            // Input event — the agent loop logs the completion
            // (ConversationRolledBack). No point logging the request.
        }

        // ---- Events already logged inline by the agent loop or web_gateway ----
        // turn_start, agent_input/output, approval decisions,
        // json_extracted, reasoning, budget warnings, loop errors, context
        // management, voice_log, voice_diagnostic, presence_connected/disconnected,
        // presence_checkpoint, user_transcript — all have slog() calls at their
        // point of origin. (model_response is disposition-routed at the emit
        // site instead: inline-persisting emitters bypass this writer via
        // `send_already_persisted`, so the arm above only ever sees copies
        // it must persist.)
        //
        // ---- Terminal-only / internal / high-frequency events ----
        // Tick, ControlCommand, SessionDirChanged,
        // ModelResponseDelta (too chatty), StatusUpdate (every tick),
        // UsageSnapshot (periodic, mainly for UI), LogEntry (meta/circular).
        _ => {}
    }
}

/// Spawns a tick timer that sends Tick events at a regular interval.
pub fn spawn_tick_timer(bus: EventBus, interval_ms: u64) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(interval_ms));
        loop {
            interval.tick().await;
            bus.send(AppEvent::Tick);
        }
    })
}

/// Spawns a file monitor for askHuman question files.
/// The `question_path` is the session-scoped path to the human_question file.
/// Shared path that can be updated when MCP tasks change session directories.
pub type SharedQuestionPath = std::sync::Arc<tokio::sync::RwLock<std::path::PathBuf>>;

pub fn shared_question_path(path: std::path::PathBuf) -> SharedQuestionPath {
    std::sync::Arc::new(tokio::sync::RwLock::new(path))
}

pub fn spawn_human_question_monitor(
    bus: EventBus,
    question_path: SharedQuestionPath,
) -> tokio::task::JoinHandle<()> {
    use tokio::time::{interval, Duration};

    tokio::spawn(async move {
        let mut interval = interval(Duration::from_millis(250));
        let mut last_seen = false;

        loop {
            interval.tick().await;

            let path = question_path.read().await.clone();
            if path.exists() {
                if !last_seen {
                    if let Ok(question) = tokio::fs::read_to_string(&path).await {
                        let question = question.trim().to_string();
                        if !question.is_empty() {
                            bus.send(AppEvent::HumanQuestionDetected { question });
                        }
                    }
                    last_seen = true;
                }
            } else {
                if last_seen {
                    bus.send(AppEvent::HumanResponseSent);
                    last_seen = false;
                }
            }
        }
    })
}
