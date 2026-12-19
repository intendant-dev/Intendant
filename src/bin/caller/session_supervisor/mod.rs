//! Daemon-side session lifecycle supervisor.
//!
//! The supervisor is the long-lived owner for sessions launched from the
//! control plane. It accepts `StartTask`, `ResumeSession`, and targeted
//! follow-up commands from the shared `EventBus`, creates per-session runtime
//! resources, and tracks the follow-up channel for each managed session.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use super::*;

mod capacity_gate;
mod exec;
mod launch;
pub(crate) use launch::*;
mod routing;
mod sub_agents;
pub(crate) use routing::*;
mod agent_config;
pub(crate) use agent_config::*;
mod claude_edit;
pub(crate) use claude_edit::{CLAUDE_EDIT_INPLACE_STOP_REASON, CLAUDE_EDIT_SUPERSEDED_STOP_REASON};
mod dispatch;
mod fork;
mod registry;
pub(crate) mod resume_lineage;

#[derive(Clone)]
pub struct SessionSupervisorConfig {
    pub bus: EventBus,
    /// The daemon's default project for sessions that don't carry their
    /// own. `None` = projectless daemon (launch dir had no project
    /// marker): creating or resuming a session then *requires* an
    /// explicit project root, and a CreateSession without one fails
    /// with the structured `no_project` error kind instead of silently
    /// adopting the launch cwd.
    pub project_root: Option<PathBuf>,
    pub autonomy: SharedAutonomy,
    pub shared_external_agent: Arc<tokio::sync::RwLock<Option<external_agent::AgentBackend>>>,
    pub shared_codex_config: control_plane::SharedCodexConfig,
    pub shared_claude_config: control_plane::SharedClaudeConfig,
    pub shared_kimi_config: control_plane::SharedKimiConfig,
    pub frame_registry: Arc<tokio::sync::RwLock<frames::FrameRegistry>>,
    /// Live display sessions, when the daemon runs a display pipeline. CU
    /// screenshots prefer their in-memory frames over subprocess capture.
    pub session_registry: Option<display::SharedSessionRegistry>,
    /// Federated peer registry, when the daemon runs the web gateway.
    /// Backs the native `peer` tool in supervised sessions; None makes
    /// the tool answer with a federation-inactive note.
    pub peer_registry: Option<peer::PeerRegistry>,
    pub web_port: Option<u16>,
    pub flags_direct: bool,
    pub shared_session: Option<web_gateway::SharedActiveSession>,
    /// Injection point for native-session providers: when set, in-process
    /// sessions construct their ChatProvider from this factory instead of
    /// `provider::select_provider()` (which needs API keys). None in
    /// production; tests use it to run the loop against a mock provider.
    pub provider_factory: Option<Arc<dyn Fn() -> Box<dyn provider::ChatProvider> + Send + Sync>>,
    /// Injection point for the persisted-session home: resume/attach
    /// resolution (wrapper logs, the wrapper index, persisted launch
    /// configs) reads from here. None in production (the real home); tests
    /// pin it so a machine's live `~/.intendant` session history cannot
    /// change what they observe — a hardcoded wrapper id in a test can
    /// otherwise resolve against a real session log and flip the flow
    /// from follow-up routing to a fresh resume dispatch.
    pub logs_home_override: Option<PathBuf>,
    /// Git-vitals target registry: the supervisor registers each managed
    /// session's effective project root (the worktree checkout for
    /// worktree sessions) at launch, which is what puts the dirty /
    /// merge-parity / unpushed rows on dashboard-spawned sessions.
    /// `SessionEnded` prunes on the producer side. None when the daemon
    /// runs without the vitals producer (no web frontends).
    pub git_vitals_targets: Option<crate::session_vitals::GitVitalsTargets>,
    /// Daemon-owned IAM directory used to revalidate internal hosted lease
    /// provenance before a hosted-created session becomes an eligible target.
    /// None in hermetic tests and non-hosted execution shapes.
    pub hosted_control_cert_dir: Option<PathBuf>,
    /// Test seam for the off-intake launch executor: when set, the slow
    /// launch bodies (session create / resume) await this gate flipping
    /// true before doing any work — a deterministic stand-in for a
    /// multi-second worktree checkout, so tests can hold a launch provably
    /// in-flight while asserting what the intake still serves. None in
    /// production (zero cost).
    pub launch_gate_for_tests: Option<tokio::sync::watch::Receiver<bool>>,
    /// Test seam for the claude edit ladder's CLI capability probe: when
    /// set, the ladder uses this verdict instead of scanning the
    /// project-configured executable — the real probe reads a
    /// quarter-gigabyte binary off the machine, which hermetic tests
    /// must never touch. None in production.
    pub claude_rewind_capability_for_tests:
        Option<external_agent::claude_code::ClaudeRewindWireCapability>,
    /// The daemon's agenda authority, when this process runs one (the
    /// gateway shapes wire it through). The ask-delivery arm records
    /// whether a recorded answer reached a live asking session
    /// (`record_ask_delivery` — the "answered · awaiting pickup" marker).
    /// `None` (hermetic tests, shapes without an agenda) skips the marker
    /// write-back, never the delivery itself.
    pub agenda: Option<Arc<crate::agenda::AgendaHandle>>,
    /// The daemon-handover runtime (Track HS3): the drain refusal gate
    /// (`ControlMsg::creates_session` intents refuse while draining) and
    /// the exit-at-last-session condition read it. `None` (hermetic
    /// tests, shapes without a gateway) disables both — today's
    /// semantics.
    pub handover: Option<Arc<crate::handover::HandoverRuntime>>,
    /// The capacity controller (memory-headroom stages + the resident
    /// bound): the admission gate, the deferred-admission queue, the park
    /// census, and the capacity monitor all read it. `None` (hermetic
    /// tests, `[capacity] enabled = false`) disables all of them —
    /// pre-slice behavior, the fail-open shape.
    pub capacity: Option<Arc<crate::capacity::CapacityController>>,
}

#[derive(Clone)]
pub struct SessionSupervisor {
    config: Arc<SessionSupervisorConfig>,
    state: Arc<AsyncMutex<SupervisorState>>,
    /// Off-intake executor: per-session ordered queues for slow launch
    /// bodies and the commands deferred behind them (see exec.rs and
    /// `dispatch_control_msg`).
    exec: Arc<exec::IntakeExecutor>,
    /// Drain wait-set memo (see [`DrainWaitMemo`]): the exit check runs
    /// on every bus event while draining, and the named holdout rows it
    /// reports read durable meta — this gates the rebuild to real
    /// changes plus a slow refresh beat.
    drain_wait_memo: Arc<std::sync::Mutex<DrainWaitMemo>>,
}

/// Last reported drain wait set: its (session id, phase) fingerprint and
/// when the rows were last rebuilt. Limit-park marker edges ride phase
/// edges (parking and releasing both emit a status update), so the
/// fingerprint catches every ordinary change; [`DRAIN_WAIT_REFRESH`]
/// catches a marker whose durable write landed just after its phase
/// event was observed.
#[derive(Default)]
struct DrainWaitMemo {
    fingerprint: Vec<(String, String)>,
    reported_at: Option<std::time::Instant>,
}

/// Refresh beat for the drain wait-set rows when nothing else changed.
const DRAIN_WAIT_REFRESH: std::time::Duration = std::time::Duration::from_secs(5);

/// The foreground web shape needs session supervision before its primary
/// task ends (for parallel create/resume/fork requests), but must leave
/// untargeted primary-session controls to the foreground dispatcher. Once
/// both ordered intent streams reach the primary session's `SessionEnded`
/// marker, the dispatcher exits and this same receiver promotes in place to
/// the daemon's full supervisor. Reusing one lossless intent subscription
/// avoids both a handoff gap and duplicate launches.
pub(crate) struct ForegroundSupervisorHandle {
    handle: JoinHandle<()>,
}

impl ForegroundSupervisorHandle {
    pub(crate) async fn wait(self) {
        let _ = self.handle.await;
    }
}

const EXTERNAL_ATTACH_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const SESSION_STOP_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Bound on the peer-delegation dedup ledger (`delegation_receipts`).
/// Entries only need to outlive the delegating side's bounded re-send
/// window (~30 s), so a FIFO of this size is generous; the bound keeps
/// a peer that mints endless delegation ids from growing the map.
const MAX_DELEGATION_RECEIPTS: usize = 128;
const EXTERNAL_ATTACH_DEDUPE_WINDOW: std::time::Duration = EXTERNAL_ATTACH_READY_TIMEOUT;
/// Freshness window for [`SupervisorState::unmanaged_user_halts`]. Wide
/// enough to outlive a slow event lane's round trip (the observed live
/// escalation arrived 13s after the prompt; polling fallback lanes are
/// slower), narrow enough that a stale mark cannot block work minutes
/// later — and any newer prompt or deliberate resume clears it early.
const UNMANAGED_USER_HALT_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
#[cfg(not(test))]
const EDIT_ATTACH_ROUTE_TIMEOUT: std::time::Duration = EXTERNAL_ATTACH_READY_TIMEOUT;
#[cfg(test)]
const EDIT_ATTACH_ROUTE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
const EDIT_ATTACH_ROUTE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);
#[cfg(not(test))]
const TEXT_STEER_FALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const TEXT_STEER_FALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(20);

#[derive(Default)]
pub(crate) struct SupervisorState {
    sessions: HashMap<String, ManagedSession>,
    session_aliases: HashMap<String, String>,
    related_sessions: HashMap<String, RelatedSession>,
    active_session_id: Option<String>,
    next_session_instance: u64,
    external_attach_dedupe: HashMap<String, std::time::Instant>,
    /// Ids (wrapper AND native) of every external session that announced a
    /// SessionIdentity on this bus — including sessions the supervisor does
    /// NOT manage, like the CLI main loop's own agent. The thread-action
    /// fallback responder stays silent for these: their owning drain
    /// answers, and a false "not attached" here would race a real result.
    known_external_sessions: std::collections::HashSet<String>,
    /// Thread-action ops each session's live loop advertised via
    /// `SessionCapabilities` (native sessions advertise the goal* family).
    /// The fallback responder defers to the advertising loop for exactly
    /// these ops instead of false-rejecting non-external sessions.
    advertised_thread_actions: HashMap<String, std::collections::HashSet<String>>,
    /// Sessions whose background-task park DIED with a backend restart
    /// (`SessionActivity` publishes with non-empty died fields) — the
    /// honest attention state. An idle member no longer holds the drain:
    /// its wait is on nobody (the tasks are dead, re-running is an owner
    /// decision the successor daemon serves just as well), so counting it
    /// as held work would strand the drain behind a wait that can never
    /// end. Membership clears when the session demonstrably works again
    /// (any activity publish without died fields).
    died_park_sessions: std::collections::HashSet<String>,
    /// Peer-delegation dedup ledger: delegation id → the session the
    /// task was dispatched as. A `StartTask` re-sent with an
    /// already-recorded `delegation_id` (the delegating daemon's
    /// at-least-once retry after a connection drop) re-acks with the
    /// original session instead of starting a duplicate task. Bounded
    /// by [`MAX_DELEGATION_RECEIPTS`], oldest-accepted evicted
    /// (tracked in `delegation_receipt_order`).
    delegation_receipts: HashMap<String, String>,
    delegation_receipt_order: std::collections::VecDeque<String>,
    /// Session ids the user explicitly halted (interrupt / stop) while no
    /// session here answered to them, with the halt time. A frontend
    /// auto-attach escalation (`ResumeSession { auto_attach: true, task:
    /// Some(..) }`) arriving inside [`UNMANAGED_USER_HALT_WINDOW`] is
    /// cancelled instead of launching the very work the user tried to halt;
    /// any newer follow-up or deliberate resume for the id clears the mark
    /// (latest intent wins).
    unmanaged_user_halts: HashMap<String, std::time::Instant>,
    /// Deferred admissions (capacity gate): create intents held FIFO with
    /// their minted reservations until headroom returns. See
    /// `capacity_gate.rs`.
    capacity_queue: std::collections::VecDeque<capacity_gate::QueuedAdmission>,
    /// Sessions carrying the honest capacity-park mark (park stage's
    /// longest-idle census). A mark blocks nothing user-initiated; it
    /// clears on activity, on session end, or when pressure eases.
    capacity_parked: std::collections::HashSet<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RelatedSession {
    parent_session_id: String,
    relationship: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RelatedSessionRecord {
    parent_session_id: String,
    child_session_id: String,
    relationship: String,
}

/// Default cap on concurrently running sub-agent children per parent
/// session when `[orchestrator] max_parallel_agents` is not set.
const DEFAULT_MAX_PARALLEL_SUB_AGENTS: usize = 4;

/// Maximum delegation depth below a root session: a root (depth 0) can
/// spawn workers (depth 1), which may themselves delegate once more
/// (depth 2); deeper spawns are refused. Uncapped depth let confused
/// children re-delegate their own task in an unbounded chain (observed
/// live before the cap).
const MAX_SUB_AGENT_DEPTH: usize = 2;

/// Launch parameters for a supervised sub-agent session (the
/// `spawn_sub_agent` tool).
pub struct SubAgentSpawnParams {
    pub task: String,
    /// Resolves the child's system prompt (SysPrompt role files); custom
    /// strings fall back to the base prompt.
    pub role: sub_agent::SubAgentRole,
    /// Replaces the role's file-resolved system prompt wholesale.
    pub system_prompt: Option<String>,
    /// `None` runs the native in-process loop; `Some` supervises an
    /// external coding agent as the worker.
    pub backend: Option<external_agent::AgentBackend>,
    /// Isolate the child in a fresh git worktree branched off the parent
    /// project's HEAD.
    pub worktree: bool,
    /// Optional caller-selected name for the child session.
    pub name: Option<String>,
}

/// What `start_sub_agent_session` hands back to the spawning loop.
pub struct SubAgentSpawnStarted {
    pub child_session_id: String,
    pub child_name: String,
    pub worktree_path: Option<PathBuf>,
    pub completion_rx: oneshot::Receiver<SubAgentCompletion>,
}

/// Terminal report for a sub-agent child, resolved when the child session
/// finishes (submitted via the submit_result tool, or synthesized from the
/// child's final state).
#[derive(Debug)]
pub struct SubAgentCompletion {
    pub child_session_id: String,
    pub name: String,
    pub result: sub_agent::SubAgentResult,
}

/// A child spawned by a session, tracked on the parent side by the
/// spawn_sub_agent / wait_sub_agents tool handlers.
pub struct SubAgentChild {
    pub name: String,
    /// Pending completion; present until the child finishes.
    pub rx: Option<oneshot::Receiver<SubAgentCompletion>>,
    /// Resolved completion not yet returned through a wait call.
    pub completed: Option<SubAgentCompletion>,
    /// The completion was already returned by a wait call.
    pub delivered: bool,
}

/// Per-session registry of spawned sub-agent children, keyed by child
/// session id. One instance is shared between the session's in-loop
/// orchestration handle (the spawn/wait tool handlers) and the
/// supervisor's `ManagedSession` entry, so dashboard-delegated children
/// land in the same registry the model's wait_sub_agents reads.
pub type SubAgentChildrenMap = Arc<std::sync::Mutex<HashMap<String, SubAgentChild>>>;

/// Orchestration handle carried by every supervised native session. Grants
/// the in-process loop the spawn capability — any supervised internal
/// session may delegate; orchestration is a capability, not a role — and,
/// for sessions that are themselves sub-agents, the submit_result slot.
#[derive(Clone)]
pub struct SessionOrchestration {
    pub supervisor: SessionSupervisor,
    pub session_id: String,
    /// How many spawn generations below a root session this session sits
    /// (0 = root). Spawns beyond `MAX_SUB_AGENT_DEPTH` are refused.
    pub depth: usize,
    /// `Some` when this session was spawned as a sub-agent: the structured
    /// result the child submits via the submit_result tool.
    pub submitted_result: Option<Arc<std::sync::Mutex<Option<sub_agent::SubAgentResult>>>>,
    /// Children this session has spawned, keyed by child session id.
    /// Shared with the supervisor's `ManagedSession` entry (dashboard
    /// delegation inserts here too).
    pub children: SubAgentChildrenMap,
}

/// Internal wiring `spawn_agent_session` needs to run a session as a
/// sub-agent child: launch config for the native loop plus the result slot
/// and completion channel back to the parent.
pub(crate) struct SubAgentWiring {
    completion_tx: oneshot::Sender<SubAgentCompletion>,
    submitted_result: Arc<std::sync::Mutex<Option<sub_agent::SubAgentResult>>>,
    child_name: String,
    role: sub_agent::SubAgentRole,
    system_prompt: Option<String>,
    /// The child's delegation depth (parent depth + 1).
    depth: usize,
}

struct ManagedSession {
    session_id: String,
    source: String,
    name: Option<String>,
    phase: String,
    /// Credential-reload lifecycle, `None` until a reload is first
    /// requested; overwritten whole on each `requested` stamp (latest
    /// request wins) and by each loop progress event.
    reload: Option<ReloadLifecycle>,
    project_root: PathBuf,
    session_dir: PathBuf,
    follow_up_tx: mpsc::Sender<FollowUpMessage>,
    approval_registry: event::ApprovalRegistry,
    instance_id: u64,
    finished_rx: Option<oneshot::Receiver<()>>,
    /// How many delegation levels below a root session this session runs
    /// (0 = root); dashboard delegation enforces the same depth cap the
    /// spawn_sub_agent tool does.
    depth: usize,
    /// Native sessions: the same children registry the session's in-loop
    /// wait_sub_agents reads (dashboard delegation inserts into it).
    /// `None` for external-agent sessions — they manage their own
    /// sub-agents through their injected start_task tool.
    sub_agent_children: Option<SubAgentChildrenMap>,
}

pub(crate) struct StoppedManagedSession {
    session_id: String,
    source: String,
    finished_rx: Option<oneshot::Receiver<()>>,
}

/// One row of the Vault sign-in cards' "live sessions to reload" list: a
/// LIVE registry entry (`SupervisorState::sessions`) of the provider's
/// backend — the exact candidate set
/// [`SessionSupervisor::route_reload_credentials`] accepts. The list is
/// served from the live registry, never the disk catalog: registry
/// membership is liveness (the Stop-button doctrine at the source), so a
/// parked or rate-limit-parked session stays listed and a session gone
/// from the registry never does. Phase rides along as a chip, not a
/// filter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ReloadCandidate {
    pub(crate) session_id: String,
    pub(crate) source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    pub(crate) phase: String,
    /// The daemon-owned reload lifecycle for this row, when a reload was
    /// ever requested this registry lifetime — the ONLY reload state the
    /// Vault card renders (reload_lifecycle_is_daemon_owned_and_served).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reload: Option<ReloadLifecycle>,
}

/// Daemon-owned per-session credential-reload lifecycle: stamped
/// `requested` by [`SessionSupervisor::route_reload_credentials`] (and
/// the reload-all fan-out), then advanced by the loop's typed
/// [`event::CredentialReloadProgress`] events to `respawning` →
/// `done`/`failed`, and served verbatim on [`ReloadCandidate::reload`].
/// It lives on the registry row and dies with the session, so terminal
/// states linger only as history beside an always-available Reload
/// button — never as a gate on re-requesting
/// (terminal_states_always_restore_the_button).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ReloadLifecycle {
    pub(crate) state: ReloadLifecycleState,
    pub(crate) at_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

impl ReloadLifecycle {
    pub(crate) fn stamped_now(state: ReloadLifecycleState, error: Option<String>) -> Self {
        let at_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            state,
            at_unix_ms,
            error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReloadLifecycleState {
    Requested,
    Respawning,
    Done,
    Failed,
}

/// Read-side view of the live managed-session registry for lanes outside
/// the supervisor (the sign-in ceremony status payloads). Holds a `Weak`
/// so the read side never extends the state's lifetime: a handle whose
/// supervisor is gone truthfully reports no live sessions.
#[derive(Clone)]
pub(crate) struct LiveSessionRegistry {
    state: std::sync::Weak<AsyncMutex<SupervisorState>>,
}

impl LiveSessionRegistry {
    /// Exact registered running instance, alias-resolved without active-session
    /// fallback. Idle/waiting turns remain live; a closed channel does not.
    pub(crate) async fn live_incarnation(&self, session_id: &str) -> Option<u64> {
        let state = self.state.upgrade()?;
        let state = state.lock().await;
        let id = state.resolve_session_id(session_id)?;
        let session = state.sessions.get(&id)?;
        (!session.follow_up_tx.is_closed()).then_some(session.instance_id)
    }
    /// Live sessions whose backend is `source`
    /// (`AgentBackend::as_short_str` vocabulary), sorted by session id for
    /// stable rendering. Every registry entry of the source is a candidate
    /// — parked, rate-limit-parked, and mid-turn alike — with no row cap:
    /// the disk catalog's truncation and status heuristics never apply
    /// here.
    pub(crate) async fn reload_candidates_for_source(&self, source: &str) -> Vec<ReloadCandidate> {
        let Some(state) = self.state.upgrade() else {
            return Vec::new();
        };
        let state = state.lock().await;
        let mut rows: Vec<ReloadCandidate> = state
            .sessions
            .values()
            .filter(|session| session.source == source)
            .map(|session| ReloadCandidate {
                session_id: session.session_id.clone(),
                source: session.source.clone(),
                name: session.name.clone(),
                phase: session.phase.clone(),
                reload: session.reload.clone(),
            })
            .collect();
        rows.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        rows
    }

    /// Wrapper-liveness snapshot for the session catalog's boot-era
    /// join: session ids whose registry entry still holds an open
    /// follow-up channel — the `live_external_wrapper_for` doctrine
    /// (`launch.rs`): membership plus the open channel is "this daemon
    /// still drives it", never phase. Non-blocking because the catalog
    /// build runs on blocking-pool threads and inside async handlers
    /// alike: lock contention yields `None` and the caller omits the
    /// join rather than serve a wrong liveness bit; a gone supervisor
    /// truthfully reports no live sessions.
    ///
    /// Alias-closed: `apply_session_identity` re-keys an external entry
    /// to its backend id once the backend announces, leaving the wrapper
    /// log-dir id behind as an alias — but catalog rows are keyed by the
    /// log-dir id, so an entry-keys-only set read every post-identity
    /// live session as dead and its row served `ghost:true` (the
    /// readopt-successor false-ghost class, five specimens 2026-07-29).
    /// Every alias that resolves to a live entry is therefore a live id
    /// too; dangling aliases resolve to nothing and drop out on their
    /// own.
    pub(crate) fn live_wrapper_ids(&self) -> Option<std::collections::HashSet<String>> {
        let Some(state) = self.state.upgrade() else {
            return Some(std::collections::HashSet::new());
        };
        let guard = state.try_lock().ok()?;
        let mut live: std::collections::HashSet<String> = guard
            .sessions
            .values()
            .filter(|session| !session.follow_up_tx.is_closed())
            .map(|session| session.session_id.clone())
            .collect();
        for alias in guard.session_aliases.keys() {
            if live.contains(alias) {
                continue;
            }
            let alias_is_live = guard.resolve_session_id(alias).is_some_and(|key| {
                guard
                    .sessions
                    .get(&key)
                    .is_some_and(|session| !session.follow_up_tx.is_closed())
            });
            if alias_is_live {
                live.insert(alias.clone());
            }
        }
        Some(live)
    }
}

static PUBLISHED_LIVE_SESSION_REGISTRY: std::sync::OnceLock<LiveSessionRegistry> =
    std::sync::OnceLock::new();

/// Publish the daemon's live-session registry for read-side lanes,
/// mirroring `session_vitals::publish_git_vitals_targets`: called from
/// the startup paths that construct a supervisor, never from tests
/// (which read their own instance's [`SessionSupervisor::live_session_registry`]
/// directly).
pub(crate) fn publish_live_session_registry(registry: LiveSessionRegistry) {
    let _ = PUBLISHED_LIVE_SESSION_REGISTRY.set(registry);
}

/// The published live registry, when a startup path wired one.
pub(crate) fn published_live_session_registry() -> Option<&'static LiveSessionRegistry> {
    PUBLISHED_LIVE_SESSION_REGISTRY.get()
}

#[derive(Clone)]
pub(crate) struct EditRouteTarget {
    managed_id: String,
    source: String,
    project_root: PathBuf,
    session_dir: PathBuf,
    follow_up_tx: mpsc::Sender<FollowUpMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditAttachRequest {
    source: String,
    resume_id: Option<String>,
    project_root: Option<String>,
    direct: Option<bool>,
}

#[derive(Debug, Clone)]
pub(crate) struct EditUserMessageRequest {
    requested_id: String,
    user_turn_index: u32,
    user_turn_revision: Option<u32>,
    original_text: Option<String>,
    text: String,
    attachments: Vec<String>,
}

impl SupervisorState {
    fn resolve_session_id(&self, session_id: &str) -> Option<String> {
        if self.sessions.contains_key(session_id) {
            return Some(session_id.to_string());
        }

        let mut current = session_id;
        for _ in 0..8 {
            let next = self.session_aliases.get(current)?;
            if self.sessions.contains_key(next) {
                return Some(next.clone());
            }
            if next == current {
                return None;
            }
            current = next;
        }
        None
    }

    fn session_is_managed(&self, session_id: &str) -> bool {
        self.resolve_session_id(session_id).is_some()
    }

    fn apply_related_session(
        &mut self,
        parent_session_id: &str,
        child_session_id: &str,
        relationship: &str,
    ) -> bool {
        let relationship = relationship.trim().to_ascii_lowercase();
        if !matches!(relationship.as_str(), "side" | "subagent") {
            return false;
        }
        let parent = parent_session_id.trim();
        let child = child_session_id.trim();
        if parent.is_empty() || child.is_empty() || parent == child {
            return false;
        }
        let Some(parent_key) = self.resolve_session_id(parent) else {
            return false;
        };
        self.session_aliases
            .insert(child.to_string(), parent_key.clone());
        self.related_sessions.insert(
            child.to_string(),
            RelatedSession {
                parent_session_id: parent_key,
                relationship,
            },
        );
        true
    }

    fn remove_session(&mut self, session_id: &str) -> Option<(String, ManagedSession)> {
        let canonical = self.resolve_session_id(session_id)?;
        let removed = self.sessions.remove(&canonical)?;
        self.died_park_sessions.remove(&canonical);
        self.session_aliases
            .retain(|alias, target| alias != &canonical && target != &canonical);
        self.related_sessions
            .retain(|child, rel| child != &canonical && rel.parent_session_id != canonical);
        if self.active_session_id.as_deref() == Some(&canonical)
            || self.active_session_id.as_deref() == Some(session_id)
        {
            self.active_session_id = self.sessions.keys().next().cloned();
        }
        Some((canonical, removed))
    }

    fn remove_session_instance(
        &mut self,
        session_id: &str,
        instance_id: u64,
    ) -> Option<(String, ManagedSession)> {
        let canonical = self.resolve_session_id(session_id)?;
        if self
            .sessions
            .get(&canonical)
            .map(|session| session.instance_id != instance_id)
            .unwrap_or(true)
        {
            return None;
        }
        self.remove_session(&canonical)
    }

    fn mark_external_attach_requested(&mut self, keys: &[String]) -> bool {
        if keys.is_empty() {
            return false;
        }
        let now = std::time::Instant::now();
        self.external_attach_dedupe
            .retain(|_, expires_at| *expires_at > now);
        if keys
            .iter()
            .any(|key| self.external_attach_dedupe.contains_key(key))
        {
            return false;
        }
        let expires_at = now + EXTERNAL_ATTACH_DEDUPE_WINDOW;
        for key in keys {
            self.external_attach_dedupe
                .insert(key.to_string(), expires_at);
        }
        true
    }

    fn clear_external_attach_requested(&mut self, keys: &[String]) {
        for key in keys {
            self.external_attach_dedupe.remove(key);
        }
    }

    /// Record a user stop/interrupt aimed at ids no session here answers
    /// to (see the field docs on `unmanaged_user_halts`). Prunes expired
    /// marks as a side effect so the map cannot grow unbounded.
    fn mark_unmanaged_user_halts<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        let now = std::time::Instant::now();
        self.unmanaged_user_halts
            .retain(|_, at| now.duration_since(*at) < UNMANAGED_USER_HALT_WINDOW);
        for id in ids {
            let id = id.trim();
            if id.is_empty() {
                continue;
            }
            self.unmanaged_user_halts.insert(id.to_string(), now);
        }
    }

    /// Drop any user-halt marks for `ids`: a newer prompt or a deliberate
    /// resume supersedes an earlier halt (latest intent wins).
    fn clear_unmanaged_user_halts<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        for id in ids {
            self.unmanaged_user_halts.remove(id.trim());
        }
    }

    /// True when any of `ids` was user-halted within
    /// [`UNMANAGED_USER_HALT_WINDOW`]. Prunes expired marks as a side effect.
    fn unmanaged_user_halt_active<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) -> bool {
        let now = std::time::Instant::now();
        self.unmanaged_user_halts
            .retain(|_, at| now.duration_since(*at) < UNMANAGED_USER_HALT_WINDOW);
        ids.into_iter()
            .any(|id| self.unmanaged_user_halts.contains_key(id.trim()))
    }

    /// The session a delegation id was already dispatched as, if any.
    fn recorded_delegation_session(&self, delegation_id: &str) -> Option<String> {
        self.delegation_receipts.get(delegation_id).cloned()
    }

    /// Record an accepted delegation for dedup, evicting the oldest
    /// entry beyond [`MAX_DELEGATION_RECEIPTS`]. First writer wins —
    /// a delegation id is never re-pointed at a different session.
    fn record_delegation(&mut self, delegation_id: &str, session_id: &str) {
        if self.delegation_receipts.contains_key(delegation_id) {
            return;
        }
        while self.delegation_receipt_order.len() >= MAX_DELEGATION_RECEIPTS {
            match self.delegation_receipt_order.pop_front() {
                Some(evicted) => {
                    self.delegation_receipts.remove(&evicted);
                }
                None => break,
            }
        }
        self.delegation_receipt_order
            .push_back(delegation_id.to_string());
        self.delegation_receipts
            .insert(delegation_id.to_string(), session_id.to_string());
    }
}

impl SessionSupervisor {
    pub fn new(config: SessionSupervisorConfig) -> Self {
        Self {
            config: Arc::new(config),
            state: Arc::new(AsyncMutex::new(SupervisorState::default())),
            exec: exec::IntakeExecutor::new(),
            drain_wait_memo: Arc::new(std::sync::Mutex::new(DrainWaitMemo::default())),
        }
    }

    /// Read-side handle over this supervisor's live registry (see
    /// [`LiveSessionRegistry`]); startup publishes it via
    /// [`publish_live_session_registry`].
    pub(crate) fn live_session_registry(&self) -> LiveSessionRegistry {
        LiveSessionRegistry {
            state: Arc::downgrade(&self.state),
        }
    }

    /// Test seam (`SessionSupervisorConfig::launch_gate_for_tests`): hold
    /// a slow launch body deterministically in-flight. No-op in
    /// production.
    async fn wait_for_launch_gate_in_tests(&self) {
        if let Some(gate) = self.config.launch_gate_for_tests.as_ref() {
            let mut gate = gate.clone();
            let _ = gate.wait_for(|open| *open).await;
        }
    }

    /// Home used for persisted-session resolution (wrapper logs, wrapper
    /// index, launch configs). The real home in production; tests inject
    /// `logs_home_override` for hermetic resolution.
    fn logs_home(&self) -> PathBuf {
        self.config
            .logs_home_override
            .clone()
            .unwrap_or_else(crate::platform::home_dir)
    }

    /// Act on one intent-lane event. Split from the receive loops so the
    /// primary supervisor and the foreground listener share exactly one
    /// action path; `filter_session_control` is the foreground listener's
    /// `should_handle_session_control` gate.
    async fn handle_intent_lane_event(&self, event: AppEvent, filter_session_control: bool) {
        match event {
            AppEvent::ControlCommand(msg) => {
                if !filter_session_control || self.should_handle_session_control(&msg).await {
                    self.dispatch_control_msg(msg).await;
                }
            }
            AppEvent::SessionIdentity {
                session_id,
                source,
                backend_session_id,
            } => {
                self.apply_session_identity(session_id, source, backend_session_id)
                    .await;
            }
            AppEvent::SessionRelationship {
                parent_session_id,
                child_session_id,
                relationship,
                ..
            } => {
                self.apply_session_relationship(parent_session_id, child_session_id, relationship)
                    .await;
            }
            AppEvent::SessionEnded { session_id, .. } => {
                self.remove_session_alias(&session_id).await;
            }
            // A recorded outcome on an agenda-backed ask: deliver it into
            // the still-live asking session as ordinary follow-up input
            // (queued mid-turn, injected at the boundary). Rides the
            // lossless lane — losing one silently drops the owner's reply.
            AppEvent::AgendaAskOutcome {
                item,
                action,
                inline_waiter,
            } => {
                self.deliver_agenda_ask_outcome(item, &action, inline_waiter)
                    .await;
            }
            _ => {}
        }
    }

    /// The supervisor's receive loop, shared by [`Self::spawn`] and
    /// [`Self::spawn_foreground_listener`].
    ///
    /// Two lanes, one loop:
    /// - the lossless intent lane ([`EventBus::subscribe_intents`]) carries
    ///   everything the supervisor ACTS on — `ControlCommand` dispatch plus
    ///   the identity/relationship/end bookkeeping that routes future
    ///   commands. Losing one of these corrupts routing state, so they must
    ///   never drop to `RecvError::Lagged`.
    /// - the broadcast ring still feeds `observe_lifecycle_event` (phase
    ///   chips): best-effort by design — a lagged phase update is cosmetic
    ///   and the next status event heals it.
    ///
    /// `biased` drains intents first so a user command is never queued
    /// behind an observation backlog. Cross-lane skew is tolerable because
    /// the observation side is display-only; intent-lane events are NOT
    /// re-observed here (they'd double-apply phase updates when the
    /// broadcast copy arrives).
    ///
    /// The lane is drained strictly in order, but a command's BODY no
    /// longer necessarily runs inline: `dispatch_control_msg` does the
    /// fast, ordering-critical work here (validate, reserve/mint identity,
    /// dedup) and hands slow launch bodies — session create with a
    /// worktree checkout, resume, restart, fork, delegation spawns — to
    /// the per-session ordered executor (exec.rs), so one session's
    /// multi-second checkout no longer head-of-line-blocks every other
    /// session's approvals/steers/interrupts. Commands for one session
    /// still execute in arrival order (a busy session's commands defer
    /// onto its queue); the identity/relationship/end bookkeeping stays
    /// inline, so routing state is always applied in lane order.
    ///
    /// Receivers are subscribed by the caller BEFORE the task is spawned:
    /// daemon startup sends `ResumeSession` immediately after `spawn()`
    /// returns and relies on the subscription already existing.
    async fn run_event_loop(
        self,
        mut intent_rx: tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
        mut rx: tokio::sync::broadcast::Receiver<AppEvent>,
        foreground_primary_session_id: Option<String>,
    ) {
        let mut full_session_control = foreground_primary_session_id.is_none();
        loop {
            tokio::select! {
                biased;
                intent = intent_rx.recv() => match intent {
                    Some(event) => {
                        let promote_after_event = foreground_primary_session_id
                            .as_ref()
                            .is_some_and(|primary| {
                                matches!(
                                    &event,
                                    AppEvent::SessionEnded { session_id, .. }
                                        if session_id == primary
                                )
                            });
                        self.handle_intent_lane_event(event, !full_session_control)
                            .await;
                        if promote_after_event {
                            full_session_control = true;
                        }
                    }
                    None => break,
                },
                event = rx.recv() => match event {
                    Ok(event) => self.observe_lifecycle_event(&event).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
            }
            // Track HS3 (§3.2 step 6): a DRAINING daemon whose last
            // supervised session ended exits gracefully — this loop is
            // the daemon's lifetime (`run_daemon` awaits it). Checked on
            // every event; one atomic read when not draining. The settle
            // beat lets concurrently-subscribed tasks (the scheduler's
            // terminal write-backs for the very session that just ended)
            // drain their queued events before the process goes away —
            // a bounded courtesy, not a synchronization (v1; a handshake
            // is a named follow-up if the window ever bites).
            if self.drain_exit_ready().await {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if self.drain_exit_ready().await {
                    break;
                }
            }
        }
    }

    /// The drain exit condition: draining, no supervised session still
    /// HOLDING WORK, and no launch body executing (a create accepted
    /// before drain-entry registers its session moments later — exiting
    /// under it would orphan the launch). "Holding work" is any phase but
    /// `done`: draining exists to protect in-flight work, and a session
    /// parked after its DoneSignal has none — scheduled sessions park
    /// after done as a matter of course, and a strict count would strand
    /// every drain behind them forever. An `idle` session still holds
    /// (it may be pre-first-turn, or mid-conversation awaiting the
    /// owner — the intake's "steer or stop stragglers" lane); parked
    /// conversations stay resumable on the successor. A LIMIT-PARKED
    /// wrapper also holds — for as long as its in-memory park runs
    /// (potentially hours) — which is exactly why the wait set is
    /// NAMED: the holdout rows (with each session's durable
    /// `limit_park` marker) reach the status surface and the presence
    /// record via [`HandoverRuntime::set_drain_wait_set`], so every
    /// drain surface can say WHO holds and until WHEN instead of
    /// rendering a silent banner. Records the terminal `exited`
    /// presence state when satisfied.
    async fn drain_exit_ready(&self) -> bool {
        let Some(runtime) = self.config.handover.as_ref() else {
            return false;
        };
        if !runtime.is_draining() {
            return false;
        }
        // Freeze terminal admission under its reservation lock before checking
        // emptiness. A shell accepted before the drain is real in-flight work.
        let terminals_ready = runtime.terminals_drain_ready().await;
        let holding: Vec<(String, String, Option<String>, String, PathBuf)> = {
            let state = self.state.lock().await;
            state
                .sessions
                .values()
                .filter(|session| {
                    session_holds_drain(
                        &session.phase,
                        state.died_park_sessions.contains(&session.session_id),
                    )
                })
                .map(|session| {
                    (
                        session.session_id.clone(),
                        session.source.clone(),
                        session.name.clone(),
                        session.phase.clone(),
                        session.session_dir.clone(),
                    )
                })
                .collect()
        };
        // Rebuild + report the named rows only when the set moved or the
        // refresh beat elapsed: this check runs per bus event, and the
        // marker resolution reads each holding session's durable meta.
        let rebuild = {
            let mut memo = match self.drain_wait_memo.lock() {
                Ok(memo) => memo,
                Err(poisoned) => poisoned.into_inner(),
            };
            let mut fingerprint: Vec<(String, String)> = holding
                .iter()
                .map(|(id, _, _, phase, _)| (id.clone(), phase.clone()))
                .collect();
            fingerprint.sort();
            if memo.fingerprint != fingerprint
                || memo
                    .reported_at
                    .is_none_or(|at| at.elapsed() >= DRAIN_WAIT_REFRESH)
            {
                memo.fingerprint = fingerprint;
                memo.reported_at = Some(std::time::Instant::now());
                true
            } else {
                false
            }
        };
        if rebuild {
            runtime.set_drain_wait_set(drain_holdout_rows(&holding));
        }
        if !terminals_ready || !holding.is_empty() || self.exec.latest_pending_heavy_key().is_some()
        {
            return false;
        }
        // Intake §3.3's exit parenthetical (the HS3 ruling's N5): a
        // transfer append mid-copy holds the daemon open — cutting a
        // multi-GB spool at exit wastes it entirely. (Mid-stream HTTP
        // uploads are the priced residual: request-scoped, usually
        // session-accompanied, and re-uploadable against the successor.)
        if crate::transfer_store::any_transfer_appending() {
            return false;
        }
        runtime.mark_exited();
        true
    }

    pub fn spawn(self) -> JoinHandle<()> {
        let intent_rx = self.config.bus.subscribe_intents();
        let rx = self.config.bus.subscribe();
        tokio::spawn(self.run_event_loop(intent_rx, rx, None))
    }

    pub(crate) fn spawn_foreground_listener(
        self,
        primary_session_id: String,
    ) -> ForegroundSupervisorHandle {
        let intent_rx = self.config.bus.subscribe_intents();
        let rx = self.config.bus.subscribe();
        let handle = tokio::spawn(self.run_event_loop(intent_rx, rx, Some(primary_session_id)));
        ForegroundSupervisorHandle { handle }
    }

    fn attachment_store_scopes(&self, primary: &Path) -> Vec<crate::global_store::StoreScope> {
        let mut scopes = vec![crate::global_store::StoreScope::Project(
            primary.to_path_buf(),
        )];
        match self.config.project_root.as_deref() {
            Some(default_root) => {
                if default_root != primary {
                    scopes.push(crate::global_store::StoreScope::Project(
                        default_root.to_path_buf(),
                    ));
                }
            }
            // Projectless daemon: dashboard-staged uploads live in the
            // daemon-global store, not under any project root.
            None => scopes.push(crate::global_store::StoreScope::resolve(None)),
        }
        scopes
    }

    async fn resolve_session_attachments(
        &self,
        attachments: &[String],
        session_dir: &Path,
        primary_project_root: &Path,
    ) -> UserAttachments {
        if attachments.is_empty() {
            return UserAttachments::default();
        }
        let scopes = self.attachment_store_scopes(primary_project_root);
        resolve_attachments_with_scopes(
            attachments,
            &self.config.frame_registry,
            session_dir,
            &scopes,
        )
        .await
    }
}

/// The one drain-hold rule ([`SessionSupervisor::drain_exit_ready`]'s
/// filter): holding work is any phase but `done` — EXCEPT an idle
/// session whose background-task park DIED with a backend restart
/// (`died_park`). Its wait is on tasks that no longer exist; re-running
/// them is an owner decision the successor daemon serves just as well
/// (the durable `bg_park` marker survives the exit), so counting it as
/// held work would strand the drain behind a wait that can never end.
/// Any other phase — an approval, a live turn, an interrupt — holds
/// regardless of the died mark.
pub(crate) fn session_holds_drain(phase: &str, died_park: bool) -> bool {
    phase != "done" && !(phase == "idle" && died_park)
}

/// The named drain wait set: one row per holding session, with the
/// durable limit-park marker resolved from its `session_meta.json` —
/// "parked until T" is decisive information (an in-memory park can hold
/// the drain for hours), so the reset instant must reach every surface
/// that renders the drain. Ordered by the ONE shared holdout rule
/// ([`crate::handover::sort_drain_holdout_rows`]): parked rows first
/// (earliest reset leading) so capped renders keep the decisive ones,
/// then id order for stable rendering.
fn drain_holdout_rows(
    holding: &[(String, String, Option<String>, String, PathBuf)],
) -> Vec<crate::handover::DrainHoldout> {
    let mut rows: Vec<crate::handover::DrainHoldout> = holding
        .iter()
        .map(|(session_id, source, name, phase, session_dir)| {
            let meta = session_log::read_session_meta(session_dir);
            let (limit_park, bg_park) = meta
                .map(|meta| (meta.limit_park, meta.bg_park))
                .unwrap_or((None, None));
            crate::handover::DrainHoldout {
                session_id: session_id.clone(),
                source: source.clone(),
                name: name.clone(),
                phase: normalize_supervisor_phase(phase),
                limit_park,
                bg_park,
            }
        })
        .collect();
    crate::handover::sort_drain_holdout_rows(&mut rows);
    rows
}

fn normalize_supervisor_phase(phase: &str) -> String {
    match phase.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "" => "idle".to_string(),
        "running_agent" => "running".to_string(),
        "waiting_follow_up" | "waiting_followup" => "idle".to_string(),
        other => other.to_string(),
    }
}

fn managed_session_accepts_external_input(session: &ManagedSession) -> bool {
    !matches!(
        normalize_supervisor_phase(&session.phase).as_str(),
        "done" | "interrupted"
    )
}

fn path_file_name(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown")
        .to_string()
}

fn write_session_meta(
    session_log: &Arc<std::sync::Mutex<session_log::SessionLog>>,
    project_root: &Path,
    task: Option<&str>,
    name: Option<&str>,
) {
    if let Ok(log) = session_log.lock() {
        log.write_meta_with_name(Some(project_root), task, name);
    }
}

pub(crate) fn short_session(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}
