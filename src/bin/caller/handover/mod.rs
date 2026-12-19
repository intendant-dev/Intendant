//! Graceful daemon handover (Track HS). Co-homed daemons are the normal
//! dev topology on this codebase (worktree agent instances boot
//! constantly against one `~/.intendant`), and binary updates want a
//! successor daemon to take over standing automations without
//! kill-and-relaunch. The machinery, per the sealed design intake
//! (`daemon-handover-intake.md`, ruled 2026-07-26):
//!
//! - [`lease`] — the **active-scheduler lease**: an advisory flock
//!   (`scheduler-lease/holder.lock`) whose holder is the one daemon that
//!   runs standing automations, plus an observability sidecar
//!   (`lease.json`). Crash release is free; authority is the flock,
//!   never the JSON.
//! - [`presence`] — **per-boot presence files** (`daemons/<boot_id>.*`):
//!   liveness of any boot is "can I take its lock?", the substrate for
//!   scoped boot recovery (HS2) and the handover UI (HS3/HS5).
//! - [`HandoverRuntime`] — the process-wide view: this boot's identity,
//!   whether it holds the lease, and the status JSON `ctl status` and
//!   the dashboard serve.
//!
//! Slice map: HS1 (this module + journal generation stamping; behavior-
//! neutral), HS2 (firing gated on the lease + scoped boot recovery +
//! secondary poll-acquire), HS3 (drain + takeover), HS4 (memory-plane
//! transfer), HS5 (discovery handoff), HS6 (update surface).

mod lease;
mod presence;
mod sibling_wait_set;
mod successor_exec;
mod update_lane;
mod update_watch;

pub(crate) use lease::{read_lease_sidecar, BuildVersion, LeaseAttempt, SchedulerLease};
#[cfg(test)]
pub(crate) use presence::PRESENCE_HOLDOUT_ROWS_CAP;
pub(crate) use presence::{
    boot_id_is_live, read_presence_records, sort_drain_holdout_rows, DaemonPresence, DrainHoldout,
};
#[cfg(test)]
pub(crate) use sibling_wait_set::seed_for_tests as seed_sibling_wait_set_for_tests;
pub(crate) use sibling_wait_set::{resolve_sibling_wait_set, sibling_record_truncated};
pub(crate) use successor_exec::spawn_successor_exec_lane;
pub(crate) use update_lane::{parse_channel_arg, spawn_update_lane, update_rendezvous_url};
pub(crate) use update_watch::spawn_update_watch;

use std::path::{Path, PathBuf};

/// The process-wide handover state: one per gateway-shaped boot, shared
/// (via `Arc`) by the scheduler, the MCP status surface, and — in later
/// slices — the drain/takeover lanes.
pub(crate) struct HandoverRuntime {
    state_root: PathBuf,
    boot_id: String,
    port: u16,
    /// The held lease. `None` = secondary (another daemon holds it) or
    /// lease infrastructure failure (`lease_error` says which). Std
    /// mutex — never held across an await; the poll-acquire lane and
    /// the drain release mutate the slot.
    lease: std::sync::Mutex<Option<SchedulerLease>>,
    /// The most recent real I/O or lock-infrastructure failure ("held
    /// elsewhere" is NOT an error) — from the boot attempt or a later
    /// poll. Status surfaces carry it so a lockless filesystem degrades
    /// loudly, not silently; poll failures log only on message change so
    /// a broken filesystem cannot spam one line per poll.
    lease_error: std::sync::Mutex<Option<String>>,
    /// This boot's presence registration. Mutated through the drain
    /// lifecycle (`draining`/`exited` states, session counts); `None`
    /// when registration failed — which also DECLINES the lease (see
    /// [`Self::initialize`]: recovery authority depends on peers being
    /// able to probe the holder's liveness).
    presence: std::sync::Mutex<Option<DaemonPresence>>,
    presence_error: Option<String>,
    /// Drain is a one-way street (Q4: no draining→active edge, ever).
    /// The atomic is the hot-path answer every intent gate reads; the
    /// [`DrainState`] mutex carries the bookkeeping.
    draining: std::sync::atomic::AtomicBool,
    drain: std::sync::Mutex<DrainState>,
    /// The drain wait set as last reported by the supervisor's exit
    /// check — each holding session with its phase and durable
    /// limit-park marker. The status surface serves it (`holdouts`) and
    /// the presence record mirrors a capped copy for co-homed
    /// successors. `None` until the first report; only reported while
    /// draining.
    drain_holdouts: std::sync::Mutex<Option<Vec<DrainHoldout>>>,
    terminal_registry: std::sync::OnceLock<std::sync::Weak<crate::terminal::TerminalRegistry>>,
    terminal_holdouts: std::sync::Mutex<Vec<crate::terminal::TerminalHoldout>>,
    /// Wakes the scheduler the instant a drain is requested, so
    /// drain-entry (which the scheduler performs BETWEEN passes — the
    /// structural "stop firing before the flock frees") does not wait
    /// out a sleep. Also the takeover lane's fast-poll wake on the
    /// successor side.
    drain_notify: tokio::sync::Notify,
    /// True once a scheduler attached ([`Self::attach_scheduler`]): drain
    /// entry is then the scheduler's duty (performed between passes so a
    /// firing pass can never straddle the release). Without a scheduler
    /// (agenda store failed — nothing fires), `request_drain` performs
    /// the entry inline.
    scheduler_attached: std::sync::atomic::AtomicBool,
    /// Drain-entry hooks (§3.2 step 3), run BETWEEN the sidecar's
    /// `draining` flip and the flock release — HS4's memory-plane
    /// release installs here. Hooks must be quick, idempotent, and
    /// infallible (failures are their own to log).
    drain_hooks: std::sync::Mutex<Vec<Box<dyn Fn() + Send + Sync>>>,
    /// The daemon event bus, installed at wiring (`set_bus`) once it
    /// exists: drain-entry and update notifications ride it, on EVERY
    /// entry path (HS3-N4 — the storeless inline entry was
    /// eprintln-only). Unset in bare test constructions: emissions then
    /// degrade to the log line.
    bus: std::sync::OnceLock<crate::event::EventBus>,
    /// The rendered update-surface block (HS6), owned by the update
    /// watch task; `status_json` serves it. `None` = the on-disk image
    /// is the running one (no chip).
    update_status: std::sync::Mutex<Option<serde_json::Value>>,
    /// The self-update lane (the PRODUCE half of the update surface),
    /// installed at wiring beside the watch. Route handlers reach the
    /// check/produce actions through it; `status_json` serves its
    /// `update_lane` block. Unset in bare test constructions.
    update_lane: std::sync::OnceLock<std::sync::Arc<update_lane::UpdateLane>>,
    /// The successor-exec lane (the ruled unsupervised one-click:
    /// spawn-secondary → readiness → drain on the owner's explicit
    /// panel click), installed at wiring beside the update lane.
    /// `status_json` serves its `successor_exec` block. Unset in bare
    /// test constructions.
    successor_exec: std::sync::OnceLock<std::sync::Arc<successor_exec::SuccessorExecLane>>,
    /// This boot's registration instant, for the young-secondary
    /// convergence window ([`Self::secondary_poll_interval`]).
    booted_at_ms: u64,
    /// The pid the spawning app supervisor claimed at boot
    /// (`INTENDANT_APP_SUPERVISOR_PID`). The claim alone proves nothing —
    /// [`Self::app_supervised`] re-checks it against the LIVE parent pid,
    /// so a dead wrapper (child reparented to init) and an inherited env
    /// var in some grandchild daemon both read false.
    app_supervisor_pid: Option<u32>,
    /// A dashboard surface asked the app supervisor for the one-click
    /// update swap and the supervisor has not yet claimed it (its health
    /// tick polls the claim route). Unclaimed requests expire at
    /// [`SWAP_REQUEST_TTL_MS`] so a wedged wrapper cannot pin the chip
    /// in "Updating…" forever.
    swap_request: std::sync::Mutex<Option<SwapRequest>>,
    /// The supervisor's report on its last relay-requested swap attempt
    /// (failure-only in practice: a successful swap drains this daemon,
    /// and the chip yields to the drain banner). Cleared when a new
    /// request arms.
    swap_result: std::sync::Mutex<Option<SwapResult>>,
}

/// A pending one-click swap request, parked until the app supervisor's
/// claim poll picks it up.
#[derive(Debug, Clone)]
pub(crate) struct SwapRequest {
    /// Display currency for logs/status, never authority.
    pub(crate) requested_by: Option<String>,
    pub(crate) requested_ms: u64,
}

/// The app supervisor's report on a relay-requested swap attempt.
#[derive(Debug, Clone)]
struct SwapResult {
    ok: bool,
    detail: String,
    at_ms: u64,
}

/// Unclaimed swap requests expire after this long: the supervisor claim
/// poll runs on a 5 s cadence, so anything unclaimed for 90 s means the
/// wrapper is gone or wedged — the chip re-enables instead of spinning.
const SWAP_REQUEST_TTL_MS: u64 = 90_000;

/// The drain-entry notification's two layers (update-abstraction §4,
/// Q8 ruling): OS notification surfaces have no Advanced fold, so the
/// one body carries the grade-1 product event first and the mechanics
/// sentence after a line break. The grade-1 half is held to the
/// negative vocabulary law (no ports, boot ids, lease/drain words —
/// see `grade_one_vocabulary_is_pinned_and_never_names_the_mechanics`);
/// the mechanics half deliberately is not.
const DRAIN_NOTIFICATION_GRADE1: &str =
    "Updating Intendant — sessions are finishing on the previous version";
const DRAIN_NOTIFICATION_MECHANICS: &str =
    "standing automations handed off; in-flight sessions finish here, then this daemon exits";

/// Refusals for [`HandoverRuntime::request_update_swap`], each an honest
/// sentence for the requesting surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapRefusal {
    /// No live app supervisor is attached to this daemon.
    NoSupervisor,
    /// This daemon is already draining — a swap is already in motion or
    /// moot.
    Draining,
}

impl SwapRefusal {
    pub(crate) fn detail(self) -> &'static str {
        match self {
            SwapRefusal::NoSupervisor => {
                "no app supervisor is attached to this daemon — the relay has \
                 nobody to hand the swap to; on a CLI-launched daemon the \
                 successor-exec lane (the panel's hand-off click) performs the \
                 update instead"
            }
            SwapRefusal::Draining => {
                "this daemon is already draining — the update is already in motion"
            }
        }
    }
}

/// The spawning supervisor's boot-time claim, read once at initialize
/// (the transport edge for this fact).
fn claimed_app_supervisor_pid() -> Option<u32> {
    std::env::var("INTENDANT_APP_SUPERVISOR_PID")
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
}

/// The live parent pid, where the platform can answer. No app wrapper
/// ships on non-Unix platforms today, so `None` (never supervised) is
/// the honest degrade there rather than a panic or a stale claim.
fn current_parent_pid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(std::os::unix::process::parent_id())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The supervisor fact, pure: a boot-time claim counts only while the
/// claimed pid IS the live parent. A dead wrapper reparents the daemon
/// (parent becomes init), and an env var inherited down a process tree
/// lands in a process whose parent is a shell — both mismatch.
fn app_supervised_for(claimed: Option<u32>, live_parent: Option<u32>) -> bool {
    match (claimed, live_parent) {
        (Some(claimed), Some(parent)) => claimed == parent,
        _ => false,
    }
}

#[derive(Default)]
struct DrainState {
    /// Set by [`HandoverRuntime::request_drain`]; consumed into `entered`
    /// by the entry steps.
    requested: bool,
    /// When the ordered entry (§3.2 steps: stop firing → sidecar
    /// `draining` → flock release) completed.
    entered_ms: Option<u64>,
    /// Who asked (display currency for status/log lines).
    requested_by: Option<String>,
    /// The Q4 successor-gone alarm fired for this drain (ONE loud
    /// notification per episode).
    successor_gone_alerted: bool,
}

/// Outcome of a takeover/drain request, for the requesting surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrainRequest {
    /// Drain begun (or the entry was already pending) on this call.
    Entered,
    /// Already draining before this call — idempotent success.
    AlreadyDraining,
    /// This daemon does not hold the lease; there is nothing to hand
    /// over. The sidecar (status surfaces) names the actual holder.
    NotHolder,
}

impl HandoverRuntime {
    /// Mint this boot's identity, register presence, and try the lease
    /// once. Infallible by design: every failure degrades to a named
    /// field on the status surface and a log line, never a refused boot
    /// (HS1 is behavior-neutral — the daemon must run exactly as before).
    pub(crate) fn initialize(state_root: &Path, port: u16, journal_generation_floor: u64) -> Self {
        let boot_id = ulid::Ulid::new().to_string().to_lowercase();
        let (presence, presence_error) = match DaemonPresence::register(state_root, &boot_id, port)
        {
            Ok(presence) => (Some(presence), None),
            Err(err) => {
                eprintln!("[handover] presence registration failed: {err}");
                (None, Some(err.to_string()))
            }
        };
        // Presence-less daemons DECLINE the lease (HS2 ruling notable N1):
        // recovery scoping and the drain protocol both probe the holder's
        // per-boot lock for liveness — a holder nobody can probe reads as
        // dead, and peers would fail-close its in-flight rows while it
        // lives. No presence, no standing-automation authority; the
        // status surface says exactly why.
        let (held, lease_error) = if presence.is_none() {
            (
                None,
                Some(
                    "declined: presence registration failed — peers could not \
                     probe holder liveness"
                        .to_string(),
                ),
            )
        } else {
            match SchedulerLease::try_acquire(state_root, &boot_id, port, journal_generation_floor)
            {
                Ok(LeaseAttempt::Held(lease)) => {
                    println!(
                        "[handover] holding the scheduler lease (generation {})",
                        lease.generation()
                    );
                    write_holder_descriptor(state_root, port);
                    (Some(lease), None)
                }
                Ok(LeaseAttempt::HeldElsewhere(sidecar)) => {
                    match &sidecar {
                        Some(holder) => eprintln!(
                            "[handover] scheduler lease held by boot {} (pid {}, :{}) — \
                             running as secondary",
                            holder.boot_id, holder.pid, holder.port
                        ),
                        None => eprintln!(
                            "[handover] scheduler lease held by another daemon — \
                             running as secondary"
                        ),
                    }
                    (None, None)
                }
                Err(err) => {
                    eprintln!(
                        "[handover] scheduler lease unavailable ({err}) — \
                         running without the lease"
                    );
                    (None, Some(err.to_string()))
                }
            }
        };
        HandoverRuntime {
            state_root: state_root.to_path_buf(),
            boot_id,
            port,
            lease: std::sync::Mutex::new(held),
            lease_error: std::sync::Mutex::new(lease_error),
            presence: std::sync::Mutex::new(presence),
            presence_error,
            draining: std::sync::atomic::AtomicBool::new(false),
            drain: std::sync::Mutex::new(DrainState::default()),
            drain_holdouts: std::sync::Mutex::new(None),
            terminal_registry: std::sync::OnceLock::new(),
            terminal_holdouts: std::sync::Mutex::new(Vec::new()),
            drain_notify: tokio::sync::Notify::new(),
            scheduler_attached: std::sync::atomic::AtomicBool::new(false),
            drain_hooks: std::sync::Mutex::new(Vec::new()),
            bus: std::sync::OnceLock::new(),
            update_status: std::sync::Mutex::new(None),
            update_lane: std::sync::OnceLock::new(),
            successor_exec: std::sync::OnceLock::new(),
            booted_at_ms: now_ms(),
            app_supervisor_pid: claimed_app_supervisor_pid(),
            swap_request: std::sync::Mutex::new(None),
            swap_result: std::sync::Mutex::new(None),
        }
    }

    /// Is a live app supervisor attached to this daemon? True only while
    /// the boot-time pid claim matches the LIVE parent pid — evaluated
    /// per call so the fact degrades the moment the wrapper dies.
    pub(crate) fn app_supervised(&self) -> bool {
        app_supervised_for(self.app_supervisor_pid, current_parent_pid())
    }

    /// Test-only override for the supervisor claim (production reads the
    /// env once at [`Self::initialize`]).
    #[cfg(test)]
    pub(crate) fn set_app_supervisor_pid_for_test(&mut self, pid: Option<u32>) {
        self.app_supervisor_pid = pid;
    }

    /// A dashboard surface asked for the one-click update swap. Arms the
    /// pending request for the supervisor's claim poll (idempotent while
    /// one is already pending — the earlier `requested_ms` answers), and
    /// clears any stale result note: a new attempt supersedes the old
    /// story. Refuses without a live supervisor or while draining.
    pub(crate) fn request_update_swap(
        &self,
        requested_by: Option<String>,
        now_ms: u64,
    ) -> Result<u64, SwapRefusal> {
        if !self.app_supervised() {
            return Err(SwapRefusal::NoSupervisor);
        }
        if self.is_draining() {
            return Err(SwapRefusal::Draining);
        }
        let mut slot = match self.swap_request.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(pending) = slot
            .as_ref()
            .filter(|pending| now_ms.saturating_sub(pending.requested_ms) < SWAP_REQUEST_TTL_MS)
        {
            return Ok(pending.requested_ms);
        }
        *slot = Some(SwapRequest {
            requested_by,
            requested_ms: now_ms,
        });
        if let Ok(mut result) = self.swap_result.lock() {
            *result = None;
        }
        Ok(now_ms)
    }

    /// The supervisor's claim poll: take the pending request (expired
    /// ones evaporate unclaimed). Consuming is the contract — exactly one
    /// claimer acts on any request.
    pub(crate) fn claim_update_swap(&self, now_ms: u64) -> Option<SwapRequest> {
        let mut slot = match self.swap_request.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        let live = slot.as_ref().is_some_and(|pending| {
            now_ms.saturating_sub(pending.requested_ms) < SWAP_REQUEST_TTL_MS
        });
        if !live {
            *slot = None;
            return None;
        }
        slot.take()
    }

    /// The supervisor's report on a relay-requested swap attempt. A
    /// failure also rides the notification lane — the surface that asked
    /// may be a browser tab that is long gone.
    pub(crate) fn record_swap_result(&self, ok: bool, detail: String, now_ms: u64) {
        if let Ok(mut slot) = self.swap_result.lock() {
            *slot = Some(SwapResult {
                ok,
                detail: detail.clone(),
                at_ms: now_ms,
            });
        }
        if !ok {
            self.notify_user(
                "update-swap-failed",
                Some("Update swap failed"),
                &format!("{detail} The running daemon is untouched."),
                crate::types::NotificationUrgency::Attention,
            );
        }
    }

    /// Install the daemon event bus (wiring, once it exists). A second
    /// call is a no-op — the first bus wins.
    pub(crate) fn set_bus(&self, bus: crate::event::EventBus) {
        let _ = self.bus.set(bus);
    }

    /// Owner-visible notification through the daemon bus, when one is
    /// installed (bare test constructions degrade to nothing — callers
    /// carry their own log lines).
    pub(crate) fn notify_user(
        &self,
        id: &str,
        title: Option<&str>,
        text: &str,
        urgency: crate::types::NotificationUrgency,
    ) {
        if let Some(bus) = self.bus.get() {
            bus.send(crate::event::AppEvent::UserNotification {
                session_id: None,
                id: id.to_string(),
                title: title.map(str::to_string),
                text: text.to_string(),
                urgency,
                ts: now_ms(),
            });
        }
    }

    /// The update watch's rendered block (HS6); `None` clears the chip.
    pub(crate) fn set_update_status(&self, block: Option<serde_json::Value>) {
        if let Ok(mut slot) = self.update_status.lock() {
            *slot = block;
        }
    }

    /// Install the self-update lane (wiring, once). First lane wins.
    pub(crate) fn set_update_lane(&self, lane: std::sync::Arc<update_lane::UpdateLane>) {
        let _ = self.update_lane.set(lane);
    }

    /// The self-update lane, when this boot wired one (route handlers'
    /// entry point for the check/produce actions).
    pub(crate) fn update_lane(&self) -> Option<std::sync::Arc<update_lane::UpdateLane>> {
        self.update_lane.get().cloned()
    }

    /// Install the successor-exec lane (wiring, once). First lane wins.
    pub(crate) fn set_successor_exec(
        &self,
        lane: std::sync::Arc<successor_exec::SuccessorExecLane>,
    ) {
        let _ = self.successor_exec.set(lane);
    }

    /// The successor-exec lane, when this boot wired one (the route
    /// handler's entry point for the ruled unsupervised one-click).
    pub(crate) fn successor_exec_lane(
        &self,
    ) -> Option<std::sync::Arc<successor_exec::SuccessorExecLane>> {
        self.successor_exec.get().cloned()
    }

    /// The scheduler's secondary-idle wake bound. Normally the lease
    /// poll interval; while this boot is YOUNG it is ~1 s, so a freshly
    /// spawned successor (the app supervisor's swap, the successor-exec
    /// lane) converges on the drainer's released flock in about a
    /// second instead of a full poll interval — which also keeps the Q4
    /// successor watch's 30 s grace honest (a fresh spawn that idled a
    /// full 60 s interval would trip a false "successor gone" alarm).
    /// Polling a HELD flock never wins it, so a young secondary still
    /// cannot race a live incumbent (the binding-3 posture).
    pub(crate) fn secondary_poll_interval(&self) -> std::time::Duration {
        secondary_poll_interval_for(
            now_ms().saturating_sub(self.booted_at_ms),
            lease_poll_interval(),
        )
    }

    pub(crate) fn set_terminal_registry(
        &self,
        registry: &std::sync::Arc<crate::terminal::TerminalRegistry>,
    ) {
        let _ = self
            .terminal_registry
            .set(std::sync::Arc::downgrade(registry));
    }

    /// Freeze shell creation and report PTY holdouts independently of agent
    /// sessions. Both live and exited terminals retain their state until close.
    pub(crate) async fn terminals_drain_ready(&self) -> bool {
        let rows = match self
            .terminal_registry
            .get()
            .and_then(std::sync::Weak::upgrade)
        {
            Some(registry) => registry.freeze_for_drain().await,
            None => Vec::new(),
        };
        let ready = rows.is_empty();
        if let Ok(mut presence) = self.presence.lock() {
            if let Some(presence) = presence.as_mut() {
                if let Err(error) = presence.update_terminal_wait_set(&rows) {
                    eprintln!("[handover] terminal wait-set update failed: {error}");
                }
            }
        }
        *self
            .terminal_holdouts
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = rows;
        ready
    }

    pub(crate) fn boot_id(&self) -> &str {
        &self.boot_id
    }

    pub(crate) fn state_root(&self) -> &Path {
        &self.state_root
    }

    /// Does this daemon hold the active-scheduler lease right now?
    /// Standing automations (the scheduler firing pass, reminder
    /// delivery, the PR scanner) run iff this is true.
    pub(crate) fn is_holder(&self) -> bool {
        self.held_generation().is_some()
    }

    /// The held lease's generation; `None` while running as secondary.
    pub(crate) fn held_generation(&self) -> Option<u64> {
        self.lease
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(SchedulerLease::generation))
    }

    /// Secondary lane: one non-blocking attempt on the (possibly freed)
    /// lease. `true` = acquired on THIS call — the caller refreshes its
    /// journal stamp and turns standing automations on. Already-holding
    /// and still-held-elsewhere both return `false` without noise; real
    /// lock-infrastructure errors record on the status surface and log
    /// once per distinct message. A DRAINING daemon never acquires (Q4:
    /// drain is one-way), and a presence-less daemon never acquires
    /// (N1: peers must be able to probe the holder's liveness).
    pub(crate) fn poll_acquire(&self, journal_generation_floor: u64) -> bool {
        if self.is_draining() {
            return false;
        }
        if self
            .presence
            .lock()
            .map(|slot| slot.is_none())
            .unwrap_or(true)
        {
            return false;
        }
        {
            let Ok(slot) = self.lease.lock() else {
                return false;
            };
            if slot.is_some() {
                return false;
            }
        }
        // The attempt runs without the slot lock held (file I/O); the
        // scheduler is the only poll caller, so the slot cannot race.
        match SchedulerLease::try_acquire(
            &self.state_root,
            &self.boot_id,
            self.port,
            journal_generation_floor,
        ) {
            Ok(LeaseAttempt::Held(lease)) => {
                println!(
                    "[handover] scheduler lease acquired (generation {}) — \
                     standing automations on",
                    lease.generation()
                );
                write_holder_descriptor(&self.state_root, self.port);
                if let Ok(mut slot) = self.lease.lock() {
                    *slot = Some(lease);
                }
                if let Ok(mut last) = self.lease_error.lock() {
                    *last = None;
                }
                // Successor-exec's durable post-takeover verification:
                // when this boot was spawned as an update's successor,
                // the first acquisition states whether the swap landed
                // the offered build — the drainer's own report may have
                // died with the drainer (prompt zero-session exit).
                if let Some(offered) = successor_exec::take_acquisition_verdict() {
                    let running = crate::build_info::git_sha();
                    if running == offered {
                        let text = format!(
                            "this daemon (:{}) now holds the scheduler lease and runs the \
                             offered build (commit {running})",
                            self.port
                        );
                        eprintln!("[successor-exec] {text}");
                        self.notify_user(
                            "successor-exec-verified",
                            Some("Update handed off"),
                            &text,
                            crate::types::NotificationUrgency::Info,
                        );
                    } else {
                        let text = format!(
                            "the swap did NOT land the offered build: this daemon (:{}) holds \
                             the scheduler lease running commit {running}, offered was \
                             {offered} — treat the update as not applied",
                            self.port
                        );
                        eprintln!("[successor-exec] {text}");
                        self.notify_user(
                            "successor-exec-build-mismatch",
                            Some("Update landed the wrong build"),
                            &text,
                            crate::types::NotificationUrgency::Attention,
                        );
                    }
                }
                true
            }
            Ok(LeaseAttempt::HeldElsewhere(_)) => false,
            Err(err) => {
                let message = err.to_string();
                if let Ok(mut last) = self.lease_error.lock() {
                    if last.as_deref() != Some(message.as_str()) {
                        eprintln!("[handover] scheduler lease poll failed: {message}");
                        *last = Some(message);
                    }
                }
                false
            }
        }
    }

    /// Register a drain-entry hook (HS4+: the memory-plane release).
    /// Runs between the sidecar's `draining` flip and the flock release,
    /// in registration order. Late registration during an active drain
    /// runs the hook immediately — the entry already happened.
    pub(crate) fn on_drain_entry(&self, hook: Box<dyn Fn() + Send + Sync>) {
        let already_entered = self
            .drain
            .lock()
            .map(|drain| drain.entered_ms.is_some())
            .unwrap_or(false);
        if already_entered {
            hook();
            return;
        }
        if let Ok(mut hooks) = self.drain_hooks.lock() {
            hooks.push(hook);
        }
    }

    /// A scheduler attached: drain entry becomes its between-passes duty
    /// (a firing pass can then never straddle the flock release).
    pub(crate) fn attach_scheduler(&self) {
        self.scheduler_attached
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Track HS3: the structured refusal session-creating intents
    /// (`ControlMsg::creates_session`) receive while this daemon drains —
    /// `None` otherwise. The ONE builder every surface derives from: the
    /// supervisor funnel's loop error and the MCP layer's synchronous
    /// gate-before-ack refusals must name the drain identically. Surfaces
    /// and tests key on the stable `daemon_draining` prefix; the text
    /// carries the successor pointer once the sidecar names one.
    pub(crate) fn drain_refusal_message(&self) -> Option<String> {
        if !self.is_draining() {
            return None;
        }
        Some(match self.successor_port() {
            Some(port) => format!(
                "daemon_draining: this daemon is draining — in-flight sessions \
                 finish here; start new work on the successor daemon (:{port})"
            ),
            None => "daemon_draining: this daemon is draining — in-flight sessions \
                     finish here; the successor has not acquired yet (retry \
                     shortly, or start another daemon with --takeover)"
                .to_string(),
        })
    }

    /// Resolves when a drain (or takeover fast-poll) wake is requested —
    /// the scheduler selects on this beside its sleep so entry never
    /// waits out a tick.
    pub(crate) async fn drain_wake(&self) {
        self.drain_notify.notified().await;
    }

    /// Wake the scheduler's select immediately (drain entry, the
    /// takeover fast-poll). Multi-purpose — the woken pass re-derives
    /// what to do from state.
    pub(crate) fn notify_wake(&self) {
        self.drain_notify.notify_one();
    }

    /// Request drain (the takeover lane's server side, and `ctl daemon
    /// takeover`). Idempotent; drain is one-way. With a scheduler
    /// attached the ordered entry runs on its next wake (notified here —
    /// milliseconds); without one (agenda store failed: nothing fires)
    /// the entry runs inline.
    pub(crate) fn request_drain(&self, requested_by: Option<String>) -> DrainRequest {
        if self.is_draining() {
            return DrainRequest::AlreadyDraining;
        }
        if !self.is_holder() {
            return DrainRequest::NotHolder;
        }
        if let Ok(mut drain) = self.drain.lock() {
            drain.requested = true;
            drain.requested_by = requested_by;
        }
        self.draining
            .store(true, std::sync::atomic::Ordering::Release);
        if self
            .scheduler_attached
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.drain_notify.notify_one();
        } else {
            self.perform_drain_entry();
        }
        DrainRequest::Entered
    }

    /// Scheduler side: claim the pending entry duty exactly once.
    pub(crate) fn take_drain_entry_duty(&self) -> bool {
        let Ok(mut drain) = self.drain.lock() else {
            return false;
        };
        if drain.requested && drain.entered_ms.is_none() {
            // Claimed; `perform_drain_entry` records `entered_ms`.
            drain.requested = false;
            true
        } else {
            false
        }
    }

    /// The ordered drain entry (§3.2): the caller has already stopped
    /// firing (scheduler: between passes; no scheduler: nothing fires).
    /// Steps here: sidecar → `draining` (still holding the flock, which
    /// serializes the write) → [HS4 hook: durable memory-plane release
    /// lands between these two steps] → flock release (the successor's
    /// acquire succeeds from this instant) → presence → `draining`.
    pub(crate) fn perform_drain_entry(&self) {
        let requested_by = self
            .drain
            .lock()
            .ok()
            .and_then(|drain| drain.requested_by.clone());
        if let Ok(mut slot) = self.lease.lock() {
            if let Some(mut lease) = slot.take() {
                if let Err(err) = lease.mark_draining(&self.state_root) {
                    eprintln!("[handover] drain sidecar write failed ({err}) — releasing anyway");
                }
                // §3.2 step 3 (HS4): the drain hooks run while the flock
                // is still ours — the memory hook drops the durable store
                // (freeing plane.lock) BEFORE the successor can acquire
                // the lease, so its bounded plane retry always races an
                // already-freed lock.
                if let Ok(hooks) = self.drain_hooks.lock() {
                    for hook in hooks.iter() {
                        hook();
                    }
                }
                drop(lease); // the flock frees HERE
            }
        }
        if let Ok(mut presence) = self.presence.lock() {
            if let Some(presence) = presence.as_mut() {
                let _ = presence.update_state("draining");
            }
        }
        if let Ok(mut drain) = self.drain.lock() {
            drain.requested = false;
            drain.entered_ms = Some(now_ms());
        }
        eprintln!(
            "[handover] draining: standing automations stopped, lease released{} — \
             serving in-flight sessions until the last ends",
            requested_by
                .map(|who| format!(" (requested by {who})"))
                .unwrap_or_default()
        );
        // Owner-visible on EVERY entry path (HS3-N4: the storeless
        // inline entry was eprintln-only — notification-invisible, and
        // its zero-session exit waited on the next unrelated bus
        // event). The event also lands on the supervisor's observation
        // lane, which re-evaluates the drain exit condition — covering
        // zero-sessions-at-entry on both paths. Copy is the Q8 layered
        // one-body shape (update-abstraction §4): OS notification
        // surfaces have no Advanced fold, so the grade-1 product event
        // leads and the mechanics sentence follows after a line break.
        self.notify_user(
            "handover-draining",
            Some("Updating Intendant"),
            &format!("{DRAIN_NOTIFICATION_GRADE1}\n{DRAIN_NOTIFICATION_MECHANICS}"),
            crate::types::NotificationUrgency::Attention,
        );
    }

    /// The Q4 successor watch, polled from the drainer's scheduler lane:
    /// once draining, if the lease sidecar names a successor whose boot
    /// is provably dead — or still names US past a grace window (the
    /// requester never acquired) — surface ONE loud alert: standing
    /// automations are paused machine-wide until someone relaunches or
    /// takes over. Returns the alert message exactly once per drain.
    pub(crate) fn drain_watch(&self) -> Option<String> {
        const SUCCESSOR_WAIT_GRACE_MS: u64 = 30_000;
        let entered_ms = {
            let drain = self.drain.lock().ok()?;
            if drain.successor_gone_alerted {
                return None;
            }
            drain.entered_ms?
        };
        let successor_gone = match read_lease_sidecar(&self.state_root) {
            Some(sidecar) if sidecar.boot_id != self.boot_id => {
                !boot_id_is_live(&self.state_root, &sidecar.boot_id)
            }
            // Still our own sidecar (or none): nobody acquired. Grace
            // covers the normal request→acquire hop.
            _ => now_ms().saturating_sub(entered_ms) > SUCCESSOR_WAIT_GRACE_MS,
        };
        if !successor_gone {
            return None;
        }
        if let Ok(mut drain) = self.drain.lock() {
            drain.successor_gone_alerted = true;
        }
        Some(
            "handover successor is gone — standing automations (schedules, \
             reminders, scans) are paused machine-wide; relaunch a daemon or \
             run a takeover"
                .to_string(),
        )
    }

    /// The successor's port for `daemon_draining` refusal pointers — the
    /// server-side mirror of the dashboard's `resolveLiveHolder` rule
    /// (update-abstraction §5.1, refinement R-D1). The sidecar names the
    /// most recent acquirer OR the most recent drainer during the
    /// entry→acquisition window (6c), so its target counts only while
    /// its presence is live and neither draining nor exited; otherwise a
    /// live non-draining sibling is named (a spare accepts new work
    /// immediately, and the freed lease lands on it within a poll).
    /// None while nobody eligible exists — the refusal then says
    /// "successor pending" rather than pointing callers into a drain.
    pub(crate) fn successor_port(&self) -> Option<u16> {
        let records = read_presence_records(&self.state_root);
        let eligible = |record: &presence::PresenceRecord| {
            record.boot_id != self.boot_id
                && record.state != "draining"
                && record.state != "exited"
                && boot_id_is_live(&self.state_root, &record.boot_id)
        };
        if let Some(sidecar) = read_lease_sidecar(&self.state_root) {
            if sidecar.boot_id != self.boot_id
                && records
                    .iter()
                    .find(|record| record.boot_id == sidecar.boot_id)
                    .is_some_and(&eligible)
            {
                return Some(sidecar.port);
            }
        }
        records
            .iter()
            .find(|record| eligible(record))
            .map(|record| record.port)
    }

    /// The supervisor's drain wait set: served on the status surface
    /// (`holdouts` — the banner's honest "waiting on WHOM"), and
    /// mirrored onto the presence record (the "draining · N sessions"
    /// count plus a capped row copy — the only channel a co-homed
    /// successor has to name the spared set).
    pub(crate) fn set_drain_wait_set(&self, holdouts: Vec<DrainHoldout>) {
        let count = holdouts.len() as u64;
        if let Ok(mut presence) = self.presence.lock() {
            if let Some(presence) = presence.as_mut() {
                let _ = presence.update_drain_wait_set(count, &holdouts);
            }
        }
        if let Ok(mut slot) = self.drain_holdouts.lock() {
            *slot = Some(holdouts);
        }
    }

    /// §3.2 step 6: the drainer's last session ended — record the
    /// terminal presence state; the process exits right after.
    pub(crate) fn mark_exited(&self) {
        if let Ok(mut presence) = self.presence.lock() {
            if let Some(presence) = presence.as_mut() {
                let _ = presence.update_state("exited");
            }
        }
        eprintln!("[handover] drained: last supervised session ended — exiting");
    }

    /// The `scheduler_lease` status block (`ctl status` / dashboard):
    /// this daemon's own view, the sidecar as it sits on disk
    /// (observability of whoever holds, honest `null` when nobody does),
    /// and every registered co-homed boot with its probed liveness — the
    /// dual-run topology made visible.
    pub(crate) fn status_json(&self) -> serde_json::Value {
        let (held, generation, acquired_at_ms) = match self.lease.lock() {
            Ok(slot) => match slot.as_ref() {
                Some(lease) => (
                    true,
                    Some(lease.generation()),
                    Some(lease.sidecar().acquired_at_ms),
                ),
                None => (false, None, None),
            },
            Err(_) => (false, None, None),
        };
        let own_pid = std::process::id();
        let daemons: Vec<serde_json::Value> = read_presence_records(&self.state_root)
            .into_iter()
            .map(|record| {
                let live = boot_id_is_live(&self.state_root, &record.boot_id);
                // A live draining SIBLING's capped presence rows widen
                // from its own uncapped wait set through the sibling
                // doorway (card 01KZD84XEC): the successor-side banner
                // names EVERY holdout, not the first 16 — display
                // currency only, gated on the same provable liveness as
                // the rows themselves; the on-disk record never grows.
                let widened = (live && record.pid != own_pid && record.state == "draining")
                    .then(|| sibling_wait_set::resolve_sibling_wait_set(&self.state_root, &record))
                    .flatten()
                    .map(|fetched| {
                        sibling_wait_set::widen_holdout_rows(
                            record.holdouts.as_deref().unwrap_or(&[]),
                            &fetched,
                        )
                    });
                let mut value =
                    serde_json::to_value(&record).unwrap_or_else(|_| serde_json::json!({}));
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("live".into(), live.into());
                    if let Some(rows) = widened {
                        if let Ok(rows) = serde_json::to_value(&rows) {
                            obj.insert("holdouts".into(), rows);
                        }
                    }
                }
                value
            })
            .collect();
        let mut block = serde_json::json!({
            "boot_id": self.boot_id,
            "held": held,
            "draining": self.is_draining(),
            "sidecar": read_lease_sidecar(&self.state_root),
            "daemons": daemons,
        });
        let obj = block.as_object_mut().expect("literal object");
        if let Ok(drain) = self.drain.lock() {
            if let Some(entered_ms) = drain.entered_ms {
                obj.insert("drain_entered_ms".into(), entered_ms.into());
            }
            if drain.successor_gone_alerted {
                obj.insert("successor_gone".into(), true.into());
            }
        }
        // The drain wait set, uncapped: the drainer's own surface names
        // every holdout (the presence mirror is the capped copy).
        if let Ok(slot) = self.drain_holdouts.lock() {
            if let Some(rows) = slot.as_ref() {
                if let Ok(value) = serde_json::to_value(rows) {
                    obj.insert("holdouts".into(), value);
                }
            }
        }
        if let Ok(rows) = self.terminal_holdouts.lock() {
            obj.insert("terminal_count".into(), serde_json::json!(rows.len()));
            obj.insert("terminal_holdouts".into(), serde_json::json!(*rows));
        }
        if let Some(generation) = generation {
            obj.insert("generation".into(), generation.into());
        }
        if let Some(acquired_at_ms) = acquired_at_ms {
            obj.insert("acquired_at_ms".into(), acquired_at_ms.into());
        }
        if let Ok(last) = self.lease_error.lock() {
            if let Some(err) = last.as_ref() {
                obj.insert("error".into(), err.clone().into());
            }
        }
        if let Some(err) = &self.presence_error {
            obj.insert("presence_error".into(), err.clone().into());
        }
        if let Ok(update) = self.update_status.lock() {
            if let Some(update) = update.as_ref() {
                obj.insert("update".into(), update.clone());
            }
        }
        if let Some(lane) = self.update_lane.get() {
            obj.insert("update_lane".into(), lane.status_block());
            // The release-availability fact (docked chip lane): a
            // DISTINCT block beside the on-disk `update` chip's — "a
            // newer release is logged" and "a newer build sits on disk"
            // may both be true, and each renders as itself.
            if let Some(release) = lane.release_update_status() {
                obj.insert("release_update".into(), release);
            }
        }
        if let Some(lane) = self.successor_exec.get() {
            obj.insert("successor_exec".into(), lane.status_block());
        }
        // The supervisor fact + relay state ride TOP-LEVEL, never inside
        // `update`: the watch task replaces that block wholesale every
        // tick and would clobber them.
        obj.insert("app_supervised".into(), self.app_supervised().into());
        let now = now_ms();
        if let Ok(slot) = self.swap_request.lock() {
            if let Some(pending) = slot
                .as_ref()
                .filter(|pending| now.saturating_sub(pending.requested_ms) < SWAP_REQUEST_TTL_MS)
            {
                obj.insert("swap_pending_ms".into(), pending.requested_ms.into());
            }
        }
        if let Ok(slot) = self.swap_result.lock() {
            if let Some(result) = slot.as_ref() {
                obj.insert(
                    "swap_result".into(),
                    serde_json::json!({
                        "ok": result.ok,
                        "detail": result.detail,
                        "at_ms": result.at_ms,
                    }),
                );
            }
        }
        block
    }
}

/// The young-secondary convergence fold, pure: within the first ~90 s
/// of a boot's life a secondary polls the lease at ~1 s instead of the
/// full interval. Freshly
/// spawned successors (the app supervisor's swap, the successor-exec
/// lane) acquire the drained flock in about a second — inside the Q4
/// successor watch's 30 s grace, where a full 60 s interval used to
/// trip a false "successor gone" alarm. A rig interval shorter than
/// the fast poll stays authoritative.
fn secondary_poll_interval_for(
    boot_age_ms: u64,
    interval: std::time::Duration,
) -> std::time::Duration {
    const BOOT_CONVERGENCE_WINDOW_MS: u64 = 90_000;
    const BOOT_CONVERGENCE_POLL: std::time::Duration = std::time::Duration::from_secs(1);
    if boot_age_ms < BOOT_CONVERGENCE_WINDOW_MS {
        interval.min(BOOT_CONVERGENCE_POLL)
    } else {
        interval
    }
}

/// Secondary poll cadence for a freed lease (crash convergence: when the
/// holder dies, the longest-standing daemon population converges on a new
/// holder within one interval, no owner action). The scheduler bounds its
/// idle sleep with this. `INTENDANT_LEASE_POLL_MS` overrides for rigs —
/// a two-daemon e2e cannot wait a minute per takeover; read once at
/// first use (a process-edge config read, like the memory kill switch).
pub(crate) fn lease_poll_interval() -> std::time::Duration {
    static INTERVAL: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        std::env::var("INTENDANT_LEASE_POLL_MS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(60))
    })
}

/// The successor side of `--takeover` (intake §3.1, acquisition rule 3):
/// POST the holder's takeover route — the holder's port from the lease
/// sidecar, its per-port admission token from the loopback files, the
/// same-user trust class ctl rides — then fast-wake our own scheduler so
/// poll-acquire converges in milliseconds instead of a poll interval.
/// Bounded and infallible: on any failure this daemon simply remains an
/// ordinary polling secondary, and says so.
pub(crate) async fn run_takeover_request(
    runtime: std::sync::Arc<HandoverRuntime>,
    state_root: PathBuf,
) {
    if runtime.is_holder() {
        return; // boot already acquired a free lease — nothing to take over
    }
    let Some(sidecar) = read_lease_sidecar(&state_root) else {
        eprintln!("[handover] --takeover: no lease sidecar on this home — nothing to take over");
        return;
    };
    if sidecar.boot_id == runtime.boot_id() {
        return;
    }
    let port = sidecar.port;
    let scheme = std::fs::read_to_string(crate::loopback_token::loopback_sidecar_path(
        &state_root,
        port,
    ))
    .ok()
    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    .and_then(|meta| meta.get("scheme")?.as_str().map(str::to_string))
    .unwrap_or_else(|| "http".to_string());
    let token = std::fs::read_to_string(crate::loopback_token::loopback_token_path(
        &state_root,
        port,
    ))
    .map(|raw| raw.trim().to_string())
    .unwrap_or_default();
    // Loopback may serve the daemon's self-signed TLS cert: the per-port
    // admission token is the authority on this same-user lane, not WebPKI.
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build();
    let posted = match client {
        Ok(client) => {
            client
                .post(format!("{scheme}://127.0.0.1:{port}/api/daemon/takeover"))
                .header(crate::loopback_token::LOOPBACK_TOKEN_HEADER, token)
                .json(&serde_json::json!({
                    "requested_by": format!("--takeover boot {}", runtime.boot_id()),
                }))
                .send()
                .await
        }
        Err(err) => {
            eprintln!("[handover] --takeover: http client unavailable: {err}");
            return;
        }
    };
    match posted {
        Ok(response) if response.status().is_success() => {
            eprintln!("[handover] --takeover: holder on :{port} is draining");
        }
        Ok(response) => {
            eprintln!(
                "[handover] --takeover: holder on :{port} refused (HTTP {}) — \
                 continuing as polling secondary",
                response.status()
            );
            return;
        }
        Err(err) => {
            eprintln!(
                "[handover] --takeover: request to :{port} failed ({err}) — \
                 continuing as polling secondary"
            );
            return;
        }
    }
    // Fast convergence: wake the scheduler until the freed flock lands
    // (bounded — past this the ordinary poll cadence carries it).
    for _ in 0..40 {
        if runtime.is_holder() {
            eprintln!("[handover] --takeover: scheduler lease acquired");
            return;
        }
        runtime.notify_wake();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    eprintln!(
        "[handover] --takeover: lease not acquired within the fast window — \
         continuing as polling secondary"
    );
}

/// Track HS5 (Q7): the CLI discovery descriptor follows the LEASE, not
/// the boot — the holder (re)writes it at every acquisition (boot
/// try-acquire, poll-acquire, takeover), so `cli-path.meta.json`'s port
/// always names the daemon running standing automations and secondaries
/// stop clobbering it. Failure only degrades discovery.
fn write_holder_descriptor(state_root: &Path, port: u16) {
    if let Err(err) = crate::cli_descriptor::write_boot_descriptor(state_root, port) {
        eprintln!("[cli-descriptor] not written at lease acquisition: {err}");
    }
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Atomic replace, the `cli_descriptor` shape: readers never see a
/// partial file. Same-directory rename; the temp name is deterministic
/// per target, which is safe everywhere it is used (lease.json writes
/// are serialized by the flock; presence targets are per-boot).
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}
