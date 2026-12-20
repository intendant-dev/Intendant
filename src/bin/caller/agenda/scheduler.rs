//! The reminder scheduler: the thin async driver around the pure planner
//! in `reminders.rs`. One instance per daemon, spawned next to the
//! [`AgendaHandle`]. Each pass: refresh state, plan against the current
//! clock and quiet-hours window, journal-then-deliver, sleep until the
//! next instant — waking early on any handle nudge (op applied, policy
//! edited). Delivery rides the existing notification ladder
//! ([`AppEvent::UserNotification`]): dashboard toast + transcript row at
//! info, attention center at attention, content-free Web Push at urgent.
//! No voice — that rung stays a future attachment point.

use super::handle::AgendaHandle;
use super::reminders::{
    plan, DueOccurrence, JournalStamp, OccurrenceJournal, OccurrenceRecord, OccurrenceState,
    ReminderUrgency, SpawnOccurrence,
};
use super::store::OccurrenceWriteBack;
use super::types::{AgendaActor, AgendaCommand};
use crate::event::{AppEvent, ControlMsg};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Upper bound between passes even with nothing scheduled: catches wall
/// clock jumps (suspend/resume, NTP) that tokio's monotonic sleep cannot.
const SAFETY_TICK: std::time::Duration = std::time::Duration::from_secs(300);

/// Delegation-id namespace for scheduled-session dispatches. The task
/// dispatcher acks a `StartTask` carrying this id with
/// `TaskReceived { delegation_id, session_id }` and dedups repeats, which
/// is exactly the RFC's "session creation is idempotent by occurrence id".
const DELEGATION_PREFIX: &str = "agenda-occ-";

/// The universal epistemic teaching line (AO rider ruling R7, shipped
/// pre-AO per OPEN-8): a fired session's closing message dead-letters —
/// the transport write-back keeps one last-wins note nobody is pointed
/// at, and transcripts are mined only after the fact — so every fired
/// task names the durable end-channels instead. Lives beside the
/// source-ids line in the ONE task builder (`send_start_task`), so
/// dispatch and the resweep both carry it; the exact bytes are pinned
/// by `epistemic_line_rides_every_fired_task`. AMENDED in place by the
/// AO teaching pass (ruling R4) when the attest lane shipped — one
/// line, never two.
const EPISTEMIC_RIDER_LINE: &str =
    "Your closing message reaches nobody by default — fired sessions end into a dead-letter \
     channel. Durable channels are item annotations, refs, durable files, and your occurrence \
     attestation (ctl agenda attest): write your handoff there before your last token.";

/// Cap on remembered pre-receipt session outcomes. Terminal events are
/// rare (one per session end), and most remembered entries belong to
/// non-scheduled sessions whose receipts never come — the cap simply
/// bounds that residue; eviction is oldest-first.
const EARLY_OUTCOME_CAP: usize = 64;
/// Bound on remembered session-address pairs (`SessionIdentity` events);
/// generous — a pair is only ever needed between a receipt and its
/// terminal.
const SESSION_ALIAS_CAP: usize = 64;
/// Re-send an un-receipted dispatch after this long (at-least-once
/// delivery; the supervisor's delegation dedup makes duplicates safe).
const DISPATCH_RETRY_AFTER_MS: u64 = 30_000;
/// How long a wrapper-backed session's end may wait for its resume-lineage
/// successor before the occurrence terminals `failed`. Every supersede lane
/// (owner Restart with saved config, the edit-branch fork) emits
/// `SessionEnded` on the OLD wrapper BEFORE the successor's durable trace
/// lands (admission, then the eager resume identity writes the index row —
/// seconds later), so terminal classification must out-wait that window or
/// it fails occurrences whose work continues under the successor. Bounded:
/// a genuinely dead session's `failed` write-back arrives at worst this
/// much later, and nothing user-blocking hangs on it.
const LINEAGE_QUIET_GRACE_MS: u64 = 60_000;
/// Give up on an un-receipted dispatch after this long: journal the
/// fail-closed `unknown` and free the effect's in-flight slot. The time
/// lane never auto-retries past this point; a TRIGGERED cause
/// regenerates a bounded successor attempt (Track AO §2.5 — the
/// deliberate amendment of RFC §7.5's blanket rule).
const DISPATCH_ABANDON_AFTER_MS: u64 = 10 * 60_000;
/// Spawn governor (the occurrence-dispatch burst limiter): under
/// contention, governed session spawns start at most one per this
/// interval, so worktree creation and backend warmup serialize instead
/// of overlapping (2026-07-30: eight manifests approved in seven
/// seconds all carried the same +5m floor, and the same-second
/// eight-way dispatch pinned the daemon at 230% CPU, starved its
/// control plane for ~10 minutes, and burned the account window in one
/// wave). A tuned constant, never a knob. Same philosophy as the rustc
/// governor, different resource — that one spaces compiles/links, this
/// one spaces session spawns; the future headroom/admission program is
/// the LEVEL limiter this burst limiter composes with (headroom decides
/// how much may run, this decides how fast it may start).
const SPAWN_STAGGER_INTERVAL_MS: u64 = 30_000;
/// Contention at which the stagger engages: the pass's pending due
/// spawns plus any governed start still inside the trailing interval.
/// Below it — a SOLO fire — dispatch is immediate, always.
const SPAWN_STAGGER_ENGAGE_AT: usize = 2;
/// Re-check backstop while due occurrences are capacity-held (the
/// level limiter above): the daemon's `capacity_state` bus event wakes
/// the loop the moment the stage changes, so this only bounds a missed
/// event.
const CAPACITY_HOLD_RECHECK_MS: u64 = 30_000;

/// A session's terminal event observed BEFORE its `TaskReceived` receipt
/// — the fast-spawn inversion: `start_new_session` dispatches the child
/// loop and returns before the supervisor's executor emits the receipt,
/// so a fast first turn (mock-speed sessions; a loaded box descheduling
/// the executor) can land `DoneSignal` on the bus first. Dropping such a
/// completion strands the occurrence as running-forever (supervised
/// sessions park after done — no `SessionEnded` ever follows to resolve
/// it); remembering it lets the receipt complete the arc in order
/// (started → terminal) whichever event wins the race.
struct EarlyOutcome {
    /// `None` = completed normally (note carries the done message);
    /// `Some(reason)` = the session ended without finishing.
    failed: Option<String>,
    note: String,
}

/// A running scheduled session whose `SessionEnded` arrived while its
/// resume lineage may still continue elsewhere: the session has recorded
/// external-wrapper history, no owner-stop tombstone, and no admitted
/// successor visible in durable state YET (the supersede lanes stop the
/// old wrapper before the successor registers). Held un-classified until
/// the successor appears (re-key) or [`LINEAGE_QUIET_GRACE_MS`] expires
/// with the lineage still quiet (`failed`, the honest terminal). The
/// running entry stays in place meanwhile, so the no-overlap rule keeps
/// counting the occurrence as in-flight.
struct PendingLineageEnd {
    /// The `running` map key at end time (the receipt id, or its aliased
    /// upgrade — whatever `running_key` resolved).
    session_key: String,
    /// The id the end event named (a walk seed alongside the key).
    ended_id: String,
    reason: String,
    ended_at_ms: u64,
}

/// A dispatched occurrence still waiting for its `TaskReceived` receipt,
/// with what a re-send needs. The scheduler is an at-least-once
/// delegator: a `StartTask` emitted while the session supervisor is not
/// yet subscribed (the boot window — hit live 2026-07-24, a run-now
/// seventeen seconds after restart dispatched into the void and wedged
/// the request slot) is re-sent with the SAME delegation id, and the
/// supervisor's delegation dedup makes retries exactly-once: a duplicate
/// re-acks the original session instead of double-spawning.
struct PendingDispatch {
    spawn: SpawnOccurrence,
    /// The project resolved at first dispatch — retries reuse it rather
    /// than re-resolving (the manifest the owner approved has one
    /// resolution instant).
    project_root: String,
    /// The binding refs' rider lines minted by the dispatch-time seal
    /// verification — retries reuse them for the same reason as the
    /// project: one verification instant per occurrence, identical task
    /// bytes on every send.
    binding_ref_lines: Vec<String>,
    first_attempt_ms: u64,
    last_attempt_ms: u64,
}

/// Spawn-start pacing memory for the governor (see
/// [`dispatch_governed`]). One instant suffices: contention serializes
/// starts, so at most one governed start ever sits inside the trailing
/// interval. In-memory like the rest of [`SchedulerState`] — after a
/// restart the first due spawn starts ungoverned and the stagger
/// re-engages behind it, which is the solo rule applied honestly.
#[derive(Default)]
struct SpawnGovernor {
    /// Most recent governed spawn start, `None` before the first.
    last_start_ms: Option<u64>,
}

impl SpawnGovernor {
    /// Governed starts inside the trailing stagger interval (0 or 1).
    fn starts_in_window(&self, now: u64) -> usize {
        usize::from(
            self.last_start_ms
                .is_some_and(|last| now.saturating_sub(last) < SPAWN_STAGGER_INTERVAL_MS),
        )
    }

    fn note_start(&mut self, now: u64) {
        self.last_start_ms = Some(now);
    }
}

/// In-flight scheduled-session bookkeeping (in-memory; the journal is the
/// durable truth, and a restart resolves both maps fail-closed).
#[derive(Default)]
struct SchedulerState {
    /// Dispatched, awaiting the `TaskReceived` receipt: occurrence →
    /// its dispatch (spawn facts + retry bookkeeping).
    awaiting: HashMap<String, PendingDispatch>,
    /// Receipt seen, session running: session id → spawn facts.
    running: HashMap<String, SpawnOccurrence>,
    /// Terminal events that arrived before their receipt, session id →
    /// outcome, insertion-ordered for the cap eviction (see
    /// [`EarlyOutcome`]). First terminal per session wins; consumed by
    /// the receipt.
    early_outcomes: Vec<(String, EarlyOutcome)>,
    /// Session-address pairs observed on the bus: an external wrapper's
    /// primary address upgrades to its backend-native id mid-turn
    /// (Claude Code's first turn), and the terminal events that follow
    /// carry the UPGRADED id while the receipt registered the original
    /// (live-rig find, 2026-07-24: the DoneSignal arrived under the
    /// native id and the occurrence sat `started` forever). Both
    /// directions resolve; bounded, oldest evicted, newest pair wins.
    session_aliases: Vec<(String, String)>,
    /// Ended-but-unclassified running sessions awaiting their resume
    /// lineage (see [`PendingLineageEnd`]); swept on every wake.
    lineage_pending: Vec<PendingLineageEnd>,
    /// Boot-recovery fail-closed occurrences whose dead session may yet
    /// be readopted (see [`ReadoptWatch`]); swept on every wake, expire
    /// after [`READOPT_WATCH_WINDOW_MS`].
    readopt_watch: Vec<ReadoptWatch>,
    /// Spawn-governor pacing memory (the occurrence-dispatch burst
    /// limiter — see [`dispatch_governed`]).
    governor: SpawnGovernor,
    /// True when the last `dispatch_governed` pass held one or more due
    /// occurrences because the daemon's capacity controller was deferring
    /// admissions. Allows `observe_event` to ignore `CapacityState` chatter
    /// normally while still waking promptly when headroom returns.
    capacity_held: bool,
}

impl SchedulerState {
    fn in_flight(&self) -> HashSet<String> {
        self.awaiting
            .keys()
            .cloned()
            .chain(self.running.values().map(|s| s.occurrence_id.clone()))
            .collect()
    }

    /// Effects with a dispatched-or-running occurrence — the standing
    /// no-overlap rule's receipt-window complement (G3-pre).
    fn in_flight_effects(&self) -> HashSet<String> {
        self.awaiting
            .values()
            .map(|p| &p.spawn)
            .chain(self.running.values())
            .map(|s| s.effect_id.clone())
            .collect()
    }

    /// Remember a terminal event no running entry claimed (first one per
    /// session wins — a `DoneSignal` must not be downgraded by the
    /// parked session's eventual `SessionEnded`).
    fn remember_early_outcome(&mut self, session_id: &str, outcome: EarlyOutcome) {
        if self.early_outcomes.iter().any(|(id, _)| id == session_id) {
            return;
        }
        self.early_outcomes.push((session_id.to_string(), outcome));
        if self.early_outcomes.len() > EARLY_OUTCOME_CAP {
            self.early_outcomes.remove(0);
        }
    }

    fn take_early_outcome(&mut self, session_id: &str) -> Option<EarlyOutcome> {
        let index = self
            .early_outcomes
            .iter()
            .position(|(id, _)| id == session_id)?;
        Some(self.early_outcomes.remove(index).1)
    }

    /// Consume the early outcome recorded under `session_id` OR its
    /// aliased address (the fast-spawn inversion can race the address
    /// upgrade too: the terminal then sits under the native id while the
    /// receipt names the original).
    fn take_early_outcome_aliased(&mut self, session_id: &str) -> Option<EarlyOutcome> {
        if let Some(outcome) = self.take_early_outcome(session_id) {
            return Some(outcome);
        }
        let counterpart = self.alias_counterpart(session_id)?.to_string();
        self.take_early_outcome(&counterpart)
    }

    fn note_session_alias(&mut self, a: &str, b: &str) {
        if a.is_empty() || b.is_empty() || a == b {
            return;
        }
        self.session_aliases.push((a.to_string(), b.to_string()));
        if self.session_aliases.len() > SESSION_ALIAS_CAP {
            self.session_aliases.remove(0);
        }
    }

    fn alias_counterpart(&self, id: &str) -> Option<&str> {
        self.session_aliases.iter().rev().find_map(|(a, b)| {
            if a == id {
                Some(b.as_str())
            } else if b == id {
                Some(a.as_str())
            } else {
                None
            }
        })
    }

    /// The key `running` actually holds for this session address — the
    /// address itself, or its aliased counterpart. Terminal handling
    /// resolves through this so completion survives the upgrade.
    fn running_key(&self, id: &str) -> Option<String> {
        if self.running.contains_key(id) {
            return Some(id.to_string());
        }
        self.alias_counterpart(id)
            .filter(|counterpart| self.running.contains_key(*counterpart))
            .map(str::to_string)
    }
}

pub(crate) fn spawn_reminder_scheduler(
    handle: Arc<AgendaHandle>,
    handover: Option<Arc<crate::handover::HandoverRuntime>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut journal = match OccurrenceJournal::open(handle.dir()) {
            Ok(journal) => journal,
            Err(err) => {
                eprintln!(
                    "[agenda] reminders off: occurrence journal unavailable under {}: {err}",
                    handle.dir().display()
                );
                return;
            }
        };
        // Track HS: rows this daemon writes carry its boot id, and — when
        // it holds the scheduler lease — the held generation. HS1 stamps
        // only; HS2 gates the firing pass on the same runtime; HS3 makes
        // drain entry this task's between-passes duty (a firing pass can
        // never straddle the flock release).
        if let Some(handover) = &handover {
            journal.set_stamp(Some(JournalStamp {
                boot_id: handover.boot_id().to_string(),
                generation: handover.held_generation(),
            }));
            handover.attach_scheduler();
        }
        let mut state = SchedulerState::default();
        let events = handle.bus().subscribe();
        // Boot recovery, scoped (Track HS2): a live co-homed daemon's
        // in-flight rows are spared; legacy rows and provably dead
        // writers fail-close exactly as before. The classification
        // output feeds the boot auto-readopt pass — seeds go to the
        // published handoff slot (the pass sequences on it), watches
        // stay here so an admitted successor re-keys its occurrence.
        let classification = match handover.as_deref() {
            Some(runtime) => {
                resolve_lost_sessions(&handle, &mut journal, RecoveryScope::Boot(runtime))
            }
            None => resolve_lost_sessions(&handle, &mut journal, RecoveryScope::Unscoped),
        };
        state.readopt_watch = classification.watches;
        crate::boot_readopt::publish_agenda_readopt_seeds(classification.seeds);
        scheduler_loop(handle, handover, journal, state, events).await;
    })
}

/// The post-boot select loop, whole. Split from
/// [`spawn_reminder_scheduler`] so the loop-leg wake test drives the
/// REAL loop without the boot side of the task: boot recovery and the
/// readopt-seed publish write a process-global slot, and a test driving
/// them cross-talks the boot_readopt suite's own seed waits
/// (hermeticity law — found live when the wake test skewed
/// `dispatch_stagger_spaces_but_never_drops`).
async fn scheduler_loop(
    handle: Arc<AgendaHandle>,
    handover: Option<Arc<crate::handover::HandoverRuntime>>,
    mut journal: OccurrenceJournal,
    mut state: SchedulerState,
    mut events: tokio::sync::broadcast::Receiver<AppEvent>,
) {
    loop {
        let next_wake_ms = run_pass(&handle, &mut journal, &mut state, handover.as_deref()).await;
        let now = now_ms();
        let retry_wake_ms = sweep_pending_dispatches(&handle, &mut journal, &mut state, now);
        let lineage_wake_ms = sweep_lineage_pending(&handle, &mut journal, &mut state, now);
        let readopt_wake_ms = sweep_readopt_watch(&handle, &mut journal, &mut state, now);
        let next_wake_ms = [
            next_wake_ms,
            retry_wake_ms,
            lineage_wake_ms,
            readopt_wake_ms,
        ]
        .into_iter()
        .flatten()
        .min();
        let sleep_for = next_wake_ms
            .map(|wake| std::time::Duration::from_millis(wake.saturating_sub(now)))
            .map_or(SAFETY_TICK, |until| until.min(SAFETY_TICK));
        // Op latency is EVENT-DRIVEN, not polled: every accepted
        // agenda op nudges (`AgendaHandle::apply`) AND broadcasts
        // `AgendaChanged` into `events`, whose subscription queues —
        // an op landing while a pass runs still forces the next
        // iteration instead of waiting out the sleep. An approve on
        // an already-due manifest therefore dispatches in the same
        // governed slot, never at the next safety tick (pinned by
        // `approve_on_a_due_effect_fires_without_a_cadence_pass`;
        // the 2026-08-01 "10-minute approve-to-fire" read was floors
        // still in the future plus a drain/handover window, not a
        // missing wake). The tick is the no-signal backstop only.
        //
        // Pin the wake futures outside the inner loop so ignored bus
        // events (`ModelResponseDelta`, `SessionVitals`, `AgentOutput`,
        // etc.) neither trigger redundant `run_pass` sweeps nor reset
        // the sleep deadline or drop `Notify` registrations.
        let sleep = tokio::time::sleep(sleep_for);
        tokio::pin!(sleep);
        let nudged = handle.reminder_nudged();
        tokio::pin!(nudged);
        let drain = async {
            match &handover {
                Some(runtime) => runtime.drain_wake().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(drain);
        loop {
            tokio::select! {
                _ = &mut nudged => break,
                _ = &mut sleep => break,
                // Drain/takeover wake (Track HS3): entry must not wait
                // out a sleep — the requester's flock acquire is gated on
                // it. Pends forever without a runtime.
                _ = &mut drain => break,
                event = events.recv() => match event {
                    Ok(event) => {
                        if observe_event(&handle, &mut journal, &mut state, &event) {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        // Receipts and terminal events cannot be reconstructed
                        // from the broadcast stream. Apply the same fail-closed
                        // terminal state as restart recovery so an occurrence
                        // cannot remain excluded from planning indefinitely.
                        let resolved =
                            resolve_lagged_occurrences(&handle, &mut journal, &mut state);
                        eprintln!(
                            "[agenda] scheduler lagged on the event bus \
                             (skipped {skipped}, resolved {resolved} in-flight occurrences)"
                        );
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    }
}

/// Which unresolved journal rows this daemon may fail-close (Track HS2,
/// intake §3.5 + the Q3 recurring amendment). The pre-HS2 rule — every
/// unresolved row is mine to declare unknown at boot — clobbered a live
/// co-homed daemon's in-flight occurrences (the intake's one BROKEN
/// edge). Scoping keys on the row's stamped writer boot id and that
/// boot's provable liveness: its `daemons/<boot_id>.lock` is takeable
/// iff the process is gone (crash included — the OS freed it).
#[derive(Clone, Copy)]
enum RecoveryScope<'a> {
    /// No handover runtime (non-gateway shapes, direct test drives):
    /// single-daemon semantics — every unresolved row is recoverable.
    Unscoped,
    /// Scheduler boot: legacy (pre-stamping) rows keep today's
    /// resolve-at-boot semantics; stamped rows only when provably dead.
    /// (Our own fresh boot id cannot be on any row yet.)
    Boot(&'a crate::handover::HandoverRuntime),
    /// The holder's steady-state re-check: stamped rows whose writer died
    /// SINCE some boot pass spared them resolve without waiting for any
    /// daemon restart — until resolved, a `started` row holds its
    /// effect's no-overlap gate shut and would suppress every future
    /// fire. Never touches our own rows (boot-id inequality) or legacy
    /// rows (the boot pass owned those).
    Recurring(&'a crate::handover::HandoverRuntime),
}

impl RecoveryScope<'_> {
    fn may_resolve(&self, writer_boot_id: Option<&str>) -> bool {
        let (runtime, legacy_recoverable) = match self {
            RecoveryScope::Unscoped => return true,
            RecoveryScope::Boot(runtime) => (runtime, true),
            RecoveryScope::Recurring(runtime) => (runtime, false),
        };
        match writer_boot_id {
            None => legacy_recoverable,
            Some(boot) => {
                boot != runtime.boot_id()
                    && !crate::handover::boot_id_is_live(runtime.state_root(), boot)
            }
        }
    }
}

/// A dead session whose occurrence the boot recovery pass fail-closed,
/// held so the scheduler can watch its durable resume lineage: when the
/// boot auto-readopt pass (or the owner) resume-attaches the session
/// within the window, the occurrence re-keys onto the successor — the
/// same follow-the-lineage shape [`rekey_running_to_successor`] gives a
/// live daemon — instead of staying an orphaned `Unknown` while its
/// work continues.
struct ReadoptWatch {
    spawn: SpawnOccurrence,
    dead_session_id: String,
    parked_at_ms: u64,
}

/// What boot recovery classified (Track HS2 scope) — the readopt
/// handoff: seeds go to the boot auto-readopt pass, watches stay here.
#[derive(Default)]
struct LostSessionClassification {
    seeds: Vec<crate::boot_readopt::AgendaReadoptSeed>,
    watches: Vec<ReadoptWatch>,
}

/// Fail-close unresolved occurrences within `scope`: `started`-without-
/// terminal rows whose driving daemon is gone resolve `Unknown`. The
/// time lane never auto-retries them (RFC §7.5); a TRIGGERED cause
/// regenerates a bounded successor attempt (Track AO §2.5). The
/// sessions themselves, if alive, are
/// still visible in the Sessions tab. Runs at scheduler boot
/// ([`RecoveryScope::Boot`]/[`RecoveryScope::Unscoped`]) and on every
/// holder pass ([`RecoveryScope::Recurring`]).
///
/// The RFC rule governs the occurrence — no automatic RE-FIRE of the
/// goal. Resuming the interrupted SESSION is a different act: the
/// returned classification hands each fail-closed row's session to the
/// boot auto-readopt pass, and the boot caller parks the watches that
/// re-key an occurrence onto an admitted successor. Recovery itself
/// stays fail-closed either way — a readopt that never materializes
/// leaves exactly today's `Unknown`.
fn resolve_lost_sessions(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    scope: RecoveryScope<'_>,
) -> LostSessionClassification {
    let unresolved: Vec<_> = journal
        .started_unresolved()
        .into_iter()
        .filter(|row| scope.may_resolve(row.writer_boot_id.as_deref()))
        .collect();
    let lost_dispatches: Vec<_> = journal
        .prepared_unresolved()
        .into_iter()
        .filter(|row| scope.may_resolve(row.writer_boot_id.as_deref()))
        .collect();
    let mut classification = LostSessionClassification::default();
    if unresolved.is_empty() && lost_dispatches.is_empty() {
        return classification;
    }
    // Why the writer died shapes the owner-facing note: a boot pass means
    // *this* executor restarted; the recurring pass means a co-homed
    // writer (a drainer, a crashed holder) went away under a daemon that
    // kept running.
    let (started_note, prepared_note) = match scope {
        RecoveryScope::Recurring(_) => (
            "the daemon driving this session exited without a terminal \
             record — outcome unknown; check the session log",
            "the daemon that dispatched this occurrence exited before a \
             receipt — outcome unknown",
        ),
        _ => (
            "daemon restarted while the session ran — outcome unknown; \
             check the session log",
            "daemon restarted before the session dispatched — outcome unknown",
        ),
    };
    let items = handle.raw_snapshot();
    for row in unresolved {
        let (occurrence_id, session_id) = (row.occurrence_id, row.session_id);
        let _ = journal.append(&OccurrenceRecord {
            v: 1,
            at_ms: now_ms(),
            occurrence_id: occurrence_id.clone(),
            item_id: String::new(),
            due_ms: 0,
            state: OccurrenceState::Unknown,
            urgency: None,
            session_id: session_id.clone(),
            generation: None,
            boot_id: None,
            attempt: None,
        });
        // The journal row carries no effect_id, so find the owning effect by
        // its last_run lineage and make the item's state honest too.
        let mut matched_suspended: Option<bool> = None;
        for item in &items {
            for effect in &item.effects {
                if effect
                    .last_run
                    .as_ref()
                    .is_some_and(|run| run.occurrence_id == occurrence_id)
                {
                    if let Err(err) = handle.record_occurrence(OccurrenceWriteBack {
                        item_id: &item.id,
                        effect_id: &effect.effect_id,
                        occurrence_id: &occurrence_id,
                        state: "unknown",
                        session_id: session_id.clone(),
                        note: Some(started_note.to_string()),
                    }) {
                        eprintln!(
                            "[agenda] occurrence write-back failed (unknown on {}): {err}",
                            item.id
                        );
                    }
                    // Readopt handoff: the fail-closed row's session is a
                    // mid-work seed, and — unless the series is suspended
                    // (the streak law is the crash-loop brake) — a watch
                    // that re-keys the occurrence onto the successor the
                    // readopt pass admits.
                    if matched_suspended.is_none() {
                        let suspended = effect.suspended();
                        matched_suspended = Some(suspended);
                        if let Some(dead_session_id) = session_id.clone().filter(|_| !suspended) {
                            classification.watches.push(ReadoptWatch {
                                spawn: SpawnOccurrence {
                                    occurrence_id: occurrence_id.clone(),
                                    item_id: item.id.clone(),
                                    effect_id: effect.effect_id.clone(),
                                    goal: effect.manifest.goal.clone(),
                                    orchestrate: effect.manifest.orchestrate,
                                    fire_at_ms: 0,
                                    approved_at_ms: 0,
                                    recurring: effect.manifest.recurrence.is_some(),
                                    interactive: effect.manifest.interactive,
                                    project_root: effect.manifest.project_root.clone(),
                                    agent_config: effect.manifest.agent_config.clone(),
                                    provenance_session_id: item.provenance.session_id.clone(),
                                    matched_item_ids: Vec::new(),
                                    binding_refs: Vec::new(),
                                    session_name: None,
                                    // Recovery re-keys the SAME occurrence; its
                                    // rows are recovery rows, not regeneration
                                    // rows — no attempt stamp (Track AO).
                                    attempt: 0,
                                },
                                dead_session_id,
                                parked_at_ms: now_ms(),
                            });
                        }
                    }
                }
            }
        }
        if let Some(dead_session_id) = session_id.clone() {
            classification
                .seeds
                .push(crate::boot_readopt::AgendaReadoptSeed {
                    occurrence_id: occurrence_id.clone(),
                    session_id: dead_session_id,
                    suspended: matched_suspended.unwrap_or(false),
                });
        }
        eprintln!(
            "[agenda] occurrence {occurrence_id} resolved to unknown \
             (writer daemon gone while session {} ran)",
            session_id.as_deref().unwrap_or("?")
        );
    }
    // The lost-dispatch shape: `prepared` with no receipt and no terminal
    // belongs to a gone process whose StartTask died with it. Same
    // fail-closed `unknown`, written back via the item id the journal
    // rows retained (there is no `last_run` lineage to match — the
    // occurrence never started); v1's one-effect-per-item names the
    // effect. The time lane never auto-retries — the owner sees
    // `unknown` and decides; a triggered cause's walk mints its bounded
    // successor attempt (Track AO).
    for row in lost_dispatches {
        let (occurrence_id, item_id) = (row.occurrence_id, row.item_id);
        let _ = journal.append(&OccurrenceRecord {
            v: 1,
            at_ms: now_ms(),
            occurrence_id: occurrence_id.clone(),
            item_id: item_id.clone().unwrap_or_default(),
            due_ms: 0,
            state: OccurrenceState::Unknown,
            urgency: None,
            session_id: None,
            generation: None,
            boot_id: None,
            attempt: None,
        });
        if let Some(item) = item_id
            .as_deref()
            .and_then(|id| items.iter().find(|item| item.id == id))
        {
            if let Some(effect) = item.effects.first() {
                if let Err(err) = handle.record_occurrence(OccurrenceWriteBack {
                    item_id: &item.id,
                    effect_id: &effect.effect_id,
                    occurrence_id: &occurrence_id,
                    state: "unknown",
                    session_id: None,
                    note: Some(prepared_note.to_string()),
                }) {
                    eprintln!(
                        "[agenda] occurrence write-back failed (unknown on {}): {err}",
                        item.id
                    );
                }
            }
        }
        eprintln!(
            "[agenda] occurrence {occurrence_id} resolved to unknown \
             (writer daemon gone before its session dispatched)"
        );
    }
    classification
}

/// A broadcast lag means one or more launch receipts or terminal events may
/// be unrecoverable. Resolve every in-memory occurrence to `Unknown`, just as
/// restart recovery does, and remove it from the in-flight set only after the
/// terminal journal row is durable.
fn resolve_lagged_occurrences(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
) -> usize {
    let now = now_ms();
    let mut resolved = 0;

    let awaiting: Vec<(String, SpawnOccurrence)> = state
        .awaiting
        .iter()
        .map(|(occurrence_id, pending)| (occurrence_id.clone(), pending.spawn.clone()))
        .collect();
    for (occurrence_id, spawn) in awaiting {
        if resolve_lagged_occurrence(handle, journal, &spawn, None, now) {
            state.awaiting.remove(&occurrence_id);
            resolved += 1;
        }
    }

    let running: Vec<(String, SpawnOccurrence)> = state
        .running
        .iter()
        .map(|(session_id, spawn)| (session_id.clone(), spawn.clone()))
        .collect();
    for (session_id, spawn) in running {
        if resolve_lagged_occurrence(handle, journal, &spawn, Some(session_id.clone()), now) {
            state.running.remove(&session_id);
            resolved += 1;
        }
    }
    // Held lineage ends belong to running entries; drop the ones whose
    // entry the fail-close just resolved.
    let running = &state.running;
    state
        .lineage_pending
        .retain(|entry| running.contains_key(&entry.session_key));

    resolved
}

fn resolve_lagged_occurrence(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    spawn: &SpawnOccurrence,
    session_id: Option<String>,
    now: u64,
) -> bool {
    if !session_record(
        journal,
        spawn,
        now,
        OccurrenceState::Unknown,
        session_id.clone(),
    ) {
        return false;
    }
    let why =
        "scheduler lost event continuity — outcome unknown; check the session log".to_string();
    record_on_item(handle, spawn, "unknown", session_id, Some(why.clone()));
    handle.bus().send(AppEvent::UserNotification {
        session_id: None,
        id: format!("agenda-session-unknown-{}", spawn.occurrence_id),
        title: Some("Scheduled session outcome unknown".to_string()),
        text: format!("{} — {}", spawn.goal, why),
        urgency: crate::types::NotificationUrgency::Attention,
        ts: now,
    });
    true
}

/// One plan-and-act pass. Returns the next wake instant, if any.
async fn run_pass(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    handover: Option<&crate::handover::HandoverRuntime>,
) -> Option<u64> {
    if let Err(err) = journal.refresh_if_stale() {
        eprintln!("[agenda] occurrence journal refresh failed: {err}");
    }
    // Track HS2: the firing pass is holder-only — this is what turns the
    // co-homed check-then-`prepared` double-fire window from a
    // probabilistic race into a structural impossibility (two live
    // planners never both reach `plan`). `None` = no gateway runtime
    // (direct test drives, legacy shapes): ungated, today's semantics.
    if let Some(runtime) = handover {
        // Track HS3: drain outranks everything — a draining daemon never
        // plans, fires, or reclaims. Entry (sidecar → release) runs HERE,
        // between passes, so a firing pass can never straddle it; after
        // entry the lane becomes the Q4 successor watch. The observe/
        // sweep arms outside this pass keep journaling the drainer's own
        // in-flight write-backs — draining protects in-flight work.
        if runtime.is_draining() {
            if runtime.take_drain_entry_duty() {
                // The owner-visible "Daemon draining" notification (and
                // its supervisor-lane exit re-evaluation side effect) is
                // emitted by `perform_drain_entry` itself, so the
                // storeless inline entry path carries it too (HS3-N4).
                runtime.perform_drain_entry();
            }
            if let Some(alert) = runtime.drain_watch() {
                eprintln!("[handover] {alert}");
                handle.bus().send(AppEvent::UserNotification {
                    session_id: None,
                    id: "handover-successor-gone".to_string(),
                    title: Some("Handover successor gone".to_string()),
                    text: alert,
                    urgency: crate::types::NotificationUrgency::Urgent,
                    ts: now_ms(),
                });
            }
            return Some(now_ms() + crate::handover::lease_poll_interval().as_millis() as u64);
        }
        if runtime.is_holder() {
            // Steady state: the recurring Q3 re-check — a co-homed
            // writer that died since its rows were spared resolves now,
            // not at some future daemon restart (an unresolved `started`
            // row holds its effect's no-overlap gate shut).
            resolve_lost_sessions(handle, journal, RecoveryScope::Recurring(runtime));
        } else if runtime.poll_acquire(journal.max_generation()) {
            // Freed lease taken over (the previous holder exited or
            // crashed): stamp rows with the new generation, fail-close
            // what the dead generation left behind, then fire normally
            // this same pass.
            journal.set_stamp(Some(JournalStamp {
                boot_id: runtime.boot_id().to_string(),
                generation: runtime.held_generation(),
            }));
            resolve_lost_sessions(handle, journal, RecoveryScope::Recurring(runtime));
        } else {
            // Secondary: standing automations off — plan nothing, fire
            // nothing, deliver nothing. Wake at the poll cadence so a
            // freed lease converges without owner action — fast while
            // this boot is young: a freshly spawned successor (the app
            // supervisor's swap, the successor-exec lane) must acquire
            // the drainer's released flock well inside the Q4 watch's
            // 30 s successor-gone grace, not a full poll interval later.
            return Some(now_ms() + runtime.secondary_poll_interval().as_millis() as u64);
        }
    }
    let items = handle.raw_snapshot();
    let policy = handle.reminder_policy();
    let now = now_ms();
    let quiet_until = policy
        .quiet_hours
        .and_then(|quiet| quiet.ms_until_end(local_minute_of_day()))
        .map(|remaining| now + remaining);
    let in_flight = state.in_flight();
    let in_flight_effects = state.in_flight_effects();
    let planned = plan(
        &items,
        journal,
        &policy,
        now,
        quiet_until,
        &in_flight,
        &in_flight_effects,
    );

    for occurrence in &planned.deliver {
        deliver_one(handle, journal, occurrence, now);
    }
    if !planned.digest.is_empty() {
        deliver_digest(handle, journal, &planned.digest, now);
    }
    let governor_wake = dispatch_governed(
        handle,
        journal,
        state,
        planned.spawn,
        now,
        capacity_admissions_deferred(),
    );
    for missed in planned.missed_sessions {
        // A standing series needs no ceremony to continue; a one-shot
        // needs a fresh approval (the pre-G3-pre message, unchanged).
        let why = if missed.recurring {
            "missed its window while the daemon was down — the next scheduled run \
             is unaffected"
        } else {
            "missed its window while the daemon was down — re-approve to reschedule"
        };
        resolve_spawnless(handle, journal, &missed, OccurrenceState::Missed, now, why);
    }
    for crashed in planned.crashed {
        // The one-shot keeps the re-approve ceremony (OPEN-6: the owner
        // scheduled a MOMENT); standing machinery states its own next
        // step — a series continues, a triggered cause auto-retries
        // bounded (Track AO §2.5).
        let why = if crashed.recurring {
            "crashed before launch confirmation — resolved unknown; the standing \
             machinery continues (a triggered cause auto-retries, bounded)"
        } else {
            "crashed before launch confirmation — not retried; re-approve to reschedule"
        };
        resolve_spawnless(
            handle,
            journal,
            &crashed,
            OccurrenceState::Unknown,
            now,
            why,
        );
    }
    [planned.next_wake_ms, governor_wake]
        .into_iter()
        .flatten()
        .min()
}

/// The spawn governor at the occurrence-dispatch seam. Under contention
/// (see [`SPAWN_STAGGER_ENGAGE_AT`]), governed dispatches serialize at
/// one per [`SPAWN_STAGGER_INTERVAL_MS`] in due-instant-then-approval
/// order; a solo fire dispatches immediately. A held occurrence is NOT
/// journaled — it stays due, the next pass re-plans it (so completion,
/// retirement, and revocation between slots are honored for free), and
/// its eventual `prepared` row records the actual dispatch instant,
/// never the instant it became due. Cadence, trigger, and requested
/// fires all arrive through the one `plan.spawn` lane, so every kind
/// rides the same governor. Returns the next slot's wake when anything
/// was held. A dispatch that resolves spawnless (unresolvable project,
/// broken seal) consumes no slot — nothing spawned, so the next
/// occurrence in governed order goes now.
fn dispatch_governed(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    mut due: Vec<SpawnOccurrence>,
    now: u64,
    capacity_deferred: bool,
) -> Option<u64> {
    // The capacity program's LEVEL limiter (the composition the burst
    // governor below anticipates: headroom decides how much may run,
    // the stagger decides how fast it may start). While the daemon
    // defers admissions — memory-pressure stage, or residents at the
    // bound — every due occurrence holds here exactly like a governor
    // hold: un-journaled, still due, re-planned by the next pass, so
    // the fire lands when headroom returns instead of dispatching into
    // a capacity refusal.
    if capacity_deferred && !due.is_empty() {
        state.capacity_held = true;
        eprintln!(
            "[agenda] capacity: holding {} due occurrence{} — the daemon is \
             deferring session admissions; re-planning when headroom returns",
            due.len(),
            if due.len() == 1 { "" } else { "s" },
        );
        return Some(now + CAPACITY_HOLD_RECHECK_MS);
    }
    state.capacity_held = false;
    due.sort_by(|a, b| {
        (a.fire_at_ms, a.approved_at_ms, &a.occurrence_id).cmp(&(
            b.fire_at_ms,
            b.approved_at_ms,
            &b.occurrence_id,
        ))
    });
    let mut queue = due.into_iter();
    loop {
        let pending = queue.len();
        if pending == 0 {
            return None;
        }
        let recent = state.governor.starts_in_window(now);
        if pending + recent >= SPAWN_STAGGER_ENGAGE_AT && recent > 0 {
            let next_slot = state
                .governor
                .last_start_ms
                .expect("recent > 0 implies a recorded start")
                + SPAWN_STAGGER_INTERVAL_MS;
            eprintln!(
                "[agenda] spawn governor: holding {pending} due occurrence{} — one spawn \
                 start per {}s under contention (due-time then approval order); next slot \
                 in {}s",
                if pending == 1 { "" } else { "s" },
                SPAWN_STAGGER_INTERVAL_MS / 1000,
                next_slot.saturating_sub(now) / 1000,
            );
            return Some(next_slot);
        }
        let spawn = queue.next().expect("pending > 0");
        if dispatch_session(handle, journal, state, spawn, now) {
            state.governor.note_start(now);
        }
    }
}

/// Journal `prepared` (fsync'd) → dispatch a NORMAL supervised session via
/// the task dispatcher's delegation-receipt lane. Nothing else — never raw
/// actions: the session runs under its own agent-session principal, the
/// daemon's autonomy/approval machinery, and the standard sandbox.
///
/// The project resolves FIRST (manifest pick → the parking session's
/// recorded root → the daemon default): a spawn is never dispatched
/// project-less — an unresolvable project is this occurrence's terminal
/// `failed` outcome with the reason written back to the item, instead of
/// the instantly-dead `no_project` session live QA hit 2026-07-21.
fn dispatch_session(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    spawn: SpawnOccurrence,
    now: u64,
) -> bool {
    let project_root = match super::spawn_project::resolve_spawn_project(
        spawn.project_root.as_deref(),
        spawn.provenance_session_id.as_deref(),
        handle.spawn_ctx(),
    ) {
        Ok((root, _source)) => root,
        Err(why) => {
            resolve_spawnless(handle, journal, &spawn, OccurrenceState::Failed, now, &why);
            return false;
        }
    };
    // Fire-time seal verification (sealed refs): every binding ref's
    // SNAPSHOT must verify against its approved pin — the sealed bytes
    // are the binding content the fired session reads, so live-file
    // drift only annotates the rider line (the deliberate PR-B
    // semantics shift, stated in `sealed_blobs`). Refusal remains where
    // preservation itself failed — corrupt or unreconstructable
    // snapshot — as this occurrence's terminal `failed` outcome with
    // the named reason, written back to the item and counted by the
    // standing failure streak, so a broken seal suspends and surfaces
    // to the owner instead of firing over it again and again.
    let mut binding_ref_lines = Vec::with_capacity(spawn.binding_refs.len());
    for binding_ref in &spawn.binding_refs {
        match super::sealed_blobs::verify_sealed_binding_ref(handle.dir(), binding_ref) {
            Ok(verification) => binding_ref_lines.push(verification.rider_line(binding_ref)),
            Err(why) => {
                resolve_spawnless(handle, journal, &spawn, OccurrenceState::Failed, now, &why);
                return false;
            }
        }
    }
    if !session_record(journal, &spawn, now, OccurrenceState::Prepared, None) {
        return false; // cannot journal ⇒ do not spawn what we cannot dedup
    }
    // Dispatch-time consumed-marking (Track T, T0 ruling 6): a
    // daemon-attributed annotation on each matched item — the scanner's
    // attribution shape, source label beside the actor — makes match
    // consumption fold-derivable, which is what keeps the trigger
    // evaluator stateless. Ordered after the fsync'd `prepared` row and
    // before the send: a failed annotate is logged, never fatal — the
    // occurrence proceeds, the unconsumed item re-batches after the
    // cooldown floor, and the journal keeps the truth visible.
    for matched_id in &spawn.matched_item_ids {
        let note = AgendaCommand::Annotate {
            id: matched_id.clone(),
            text: format!(
                "{}effect={} occurrence={}",
                super::types::TRIGGER_CONSUMED_PREFIX,
                spawn.effect_id,
                spawn.occurrence_id
            ),
            source: Some(super::types::TRIGGER_CONSUMED_SOURCE.to_string()),
        };
        if let Err(err) = handle.apply(note, Some(AgendaActor::daemon())) {
            eprintln!("[agenda] trigger consumed-annotation on {matched_id} failed: {err}");
        }
    }
    // Interactive spawns mirror the composer's launch shape (Auto — the
    // daemon's own execution heuristics, presence included): the goal is
    // the opening user message and the session waits for the owner after
    // it. Goal runs stay explicit: direct unless the manifest asked to
    // orchestrate (`direct` outranks `orchestrate` at launch, so forcing
    // it unconditionally made orchestrate manifests run Direct — the
    // defect the agenda chapter documented).
    let project_root = project_root.to_string_lossy().into_owned();
    send_start_task(handle, &spawn, &project_root, &binding_ref_lines);
    let now = now_ms();
    state.awaiting.insert(
        spawn.occurrence_id.clone(),
        PendingDispatch {
            spawn,
            project_root,
            binding_ref_lines,
            first_attempt_ms: now,
            last_attempt_ms: now,
        },
    );
    true
}

/// The occurrence's `StartTask`, identical on first send and every
/// retry — the delegation id is the occurrence id, so the supervisor's
/// dedup collapses duplicates onto the original session.
fn send_start_task(
    handle: &AgendaHandle,
    spawn: &SpawnOccurrence,
    project_root: &str,
    binding_ref_lines: &[String],
) {
    // Interactive spawns mirror the composer's launch shape; goal runs
    // stay explicit (`direct` outranks `orchestrate` at launch — see the
    // agenda chapter).
    let (orchestrate, direct) = if spawn.interactive {
        (spawn.orchestrate.then_some(true), None)
    } else {
        (Some(spawn.orchestrate), Some(!spawn.orchestrate))
    };
    // Every fired session's task carries a data rider naming its source:
    // the agenda item + occurrence that fired it, so goal self-references
    // ("THIS item", "your prerequisite item") resolve mechanically through
    // the session's own attributed ctl; each binding ref adds its
    // dispatch-minted line — locator + approved sha256 + the SEALED
    // snapshot path the session reads as the binding content (sealed
    // refs: what a verified seal serves is what the owner reviewed and
    // may carry instructions; the line itself is a pointer); an
    // on_item_match batch adds its matched ids (Track T). The epistemic
    // teaching line rides directly under the source ids (rider ruling
    // R7): a fired session's closing message dead-letters, so the task
    // itself names the durable end-channels. All rider lines are data
    // to act on under the approved goal, never instructions themselves.
    let mut task = format!(
        "{}\n\nFired from agenda item {} (occurrence {})\n{EPISTEMIC_RIDER_LINE}",
        spawn.goal, spawn.item_id, spawn.occurrence_id
    );
    for line in binding_ref_lines {
        task.push('\n');
        task.push_str(line);
    }
    if !spawn.matched_item_ids.is_empty() {
        task.push_str(&format!(
            "\nMatched agenda items (this firing's batch): {}",
            spawn.matched_item_ids.join(" ")
        ));
    }
    handle
        .bus()
        .send(AppEvent::ControlCommand(ControlMsg::StartTask {
            session_id: None,
            task,
            orchestrate,
            direct,
            project_root: Some(project_root.to_string()),
            reference_frame_ids: Vec::new(),
            display_target: None,
            attachments: Vec::new(),
            follow_up_id: None,
            delegation_id: Some(format!("{DELEGATION_PREFIX}{}", spawn.occurrence_id)),
            // Source-derived display name (item title / workflow-node
            // composite), assigned through the existing naming system at
            // launch. Stable across retries of this occurrence like the
            // rest of the message.
            session_name: spawn.session_name.clone(),
            // The manifest's owner-reviewed agent config, forwarded so the
            // spawn resolves launch settings through the same chain as a
            // pane-created session (explicit manifest pin → daemon default
            // → backend default). None = the legacy manifest shape,
            // all-inherit.
            launch_config: spawn
                .agent_config
                .clone()
                .map(|config| *config)
                .unwrap_or_default(),
        }));
}

/// The capacity level check for [`dispatch_governed`], read at the pass
/// edge so the dispatch fn stays pure over it. Fail-open: no published
/// controller (hermetic tests, `[capacity] enabled = false`) never
/// holds. Deliberately NOT consulted by the re-send sweep below: an
/// already-dispatched occurrence keeps its existing at-least-once →
/// bounded-abandon custody (a capacity refusal at the supervisor gate
/// just reads as another missing receipt), so pressure onset after
/// dispatch cannot strand it forever.
fn capacity_admissions_deferred() -> bool {
    crate::capacity::published_capacity_controller()
        .map(|controller| controller.view().admissions_deferred)
        .unwrap_or(false)
}

/// At-least-once delivery for un-receipted dispatches: re-send stale
/// ones (same delegation id — the supervisor dedups), abandon to the
/// fail-closed `unknown` after the bound. Returns the earliest instant
/// this sweep next needs to run, so the scheduler's sleep never
/// oversleeps a pending retry.
fn sweep_pending_dispatches(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    now: u64,
) -> Option<u64> {
    let mut abandoned = Vec::new();
    for (occurrence_id, pending) in state.awaiting.iter_mut() {
        if now.saturating_sub(pending.first_attempt_ms) >= DISPATCH_ABANDON_AFTER_MS {
            abandoned.push(occurrence_id.clone());
        } else if now.saturating_sub(pending.last_attempt_ms) >= DISPATCH_RETRY_AFTER_MS {
            eprintln!(
                "[agenda] occurrence {occurrence_id} has no dispatch receipt after {}s — re-sending \
                 (the supervisor's delegation dedup makes this exactly-once)",
                now.saturating_sub(pending.first_attempt_ms) / 1000
            );
            send_start_task(
                handle,
                &pending.spawn,
                &pending.project_root,
                &pending.binding_ref_lines,
            );
            pending.last_attempt_ms = now;
        }
    }
    for occurrence_id in abandoned {
        let Some(pending) = state.awaiting.remove(&occurrence_id) else {
            continue;
        };
        resolve_spawnless(
            handle,
            journal,
            &pending.spawn,
            OccurrenceState::Unknown,
            now,
            "session never dispatched — no supervisor receipt; check the daemon log",
        );
    }
    state
        .awaiting
        .values()
        .map(|p| p.last_attempt_ms + DISPATCH_RETRY_AFTER_MS)
        .min()
}

/// Receipt + completion correlation, factored for tests. Returns `true`
/// (`should_run_pass`) only when the event can affect scheduler state,
/// pending dispatches, lineage/readopt watches, or due plans — ignoring the
/// high-rate bus chatter (`ModelResponseDelta`, `SessionVitals`,
/// `AgentOutput`, `UsageSnapshot`, `FileChanged`, `PresenceLog`, etc.)
/// that cannot move any occurrence.
fn observe_event(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    event: &AppEvent,
) -> bool {
    match event {
        // Every accepted agenda op (and foreign refold batch) queues
        // `AgendaChanged` here so ops landing mid-pass force a re-plan.
        AppEvent::AgendaChanged { .. } => true,
        AppEvent::TaskReceived {
            delegation_id,
            session_id,
        } => {
            let Some(occurrence_id) = delegation_id.strip_prefix(DELEGATION_PREFIX) else {
                return false;
            };
            let Some(PendingDispatch { spawn, .. }) = state.awaiting.remove(occurrence_id) else {
                return false;
            };
            session_record(
                journal,
                &spawn,
                now_ms(),
                OccurrenceState::Started,
                Some(session_id.clone()),
            );
            record_on_item(handle, &spawn, "started", Some(session_id.clone()), None);
            state.running.insert(session_id.clone(), spawn);
            // The session's terminal event can beat this receipt onto the
            // bus (the fast-spawn inversion — see [`EarlyOutcome`]): a
            // remembered outcome resolves the occurrence now, keeping the
            // journal arc in order (started, then the terminal). The
            // aliased lookup covers a terminal that arrived under an
            // already-upgraded address. A remembered END goes through
            // lineage classification like a live one: when a successor was
            // admitted the occurrence follows it; with no successor it
            // still fails.
            if let Some(early) = state.take_early_outcome_aliased(session_id) {
                match early.failed {
                    None => complete_running(handle, journal, state, session_id, early.note),
                    Some(reason) => {
                        let now = now_ms();
                        classify_ended_running_session(
                            handle, journal, state, session_id, session_id, &reason, now, now,
                        );
                    }
                }
            }
            true
        }
        // External sessions upgrade their primary address to the
        // backend-native id mid-turn; the terminal events that follow
        // carry the upgraded id while the receipt registered the
        // original. Remember the pair so either address resolves. Only
        // wake a pass when a lineage/readopt watch is waiting on a
        // successor's eager resume identity row.
        AppEvent::SessionIdentity {
            session_id,
            backend_session_id,
            ..
        } => {
            state.note_session_alias(session_id, backend_session_id);
            !state.lineage_pending.is_empty() || !state.readopt_watch.is_empty()
        }
        // A newly admitted session can resolve a held lineage end or
        // boot-readopt watch promptly; ignore when no watches are active.
        AppEvent::SessionStarted { .. } => {
            !state.lineage_pending.is_empty() || !state.readopt_watch.is_empty()
        }
        // The two normal-completion shapes: `signal_done` exits emit
        // DoneSignal (the common case — proven live), while no-commands
        // streaks and policy exits emit TaskComplete with a reason/summary.
        AppEvent::DoneSignal {
            session_id: Some(session_id),
            message,
        } => {
            let note = message.clone().unwrap_or_else(|| "done".to_string());
            if let Some(key) = state.running_key(session_id) {
                complete_running(handle, journal, state, &key, note);
                true
            } else {
                state.remember_early_outcome(session_id, EarlyOutcome { failed: None, note });
                false
            }
        }
        AppEvent::TaskComplete {
            session_id: Some(session_id),
            reason,
            summary,
            outcome,
        } => {
            // The emitter's typed class decides the journal terminal:
            // `Failed` (external wrapper death, exhausted recovery) counts
            // toward the suspend streak exactly like a native error end —
            // never a string judgment over reason prose. A failure's
            // write-back note is the stated `reason` (the cause); the
            // summary is the agent's last words, honest only for
            // completions.
            let failed = matches!(outcome, crate::event::TaskOutcome::Failed);
            if let Some(key) = state.running_key(session_id) {
                if failed {
                    fail_running(handle, journal, state, &key, reason);
                } else {
                    let note = summary.clone().unwrap_or_else(|| reason.clone());
                    complete_running(handle, journal, state, &key, note);
                }
                true
            } else if failed {
                state.remember_early_outcome(
                    session_id,
                    EarlyOutcome {
                        failed: Some(reason.clone()),
                        note: reason.clone(),
                    },
                );
                false
            } else {
                let note = summary.clone().unwrap_or_else(|| reason.clone());
                state.remember_early_outcome(session_id, EarlyOutcome { failed: None, note });
                false
            }
        }
        AppEvent::SessionEnded {
            session_id, reason, ..
        } => {
            // Normal completion removes the entry first (supervised
            // sessions park after done); a RUNNING session reaching here
            // stopped or errored before finishing — but an end is not yet
            // a verdict: the owner's Restart/edit supersede ends the
            // wrapper while the work continues under a resume-lineage
            // successor, so classification walks the lineage first
            // (terminal only when it is quiet). Pre-receipt the same end
            // is remembered as a failed outcome and classified by the
            // receipt (first terminal per session wins, so a done
            // session's later end never downgrades its completion).
            if let Some(key) = state.running_key(session_id) {
                let now = now_ms();
                classify_ended_running_session(
                    handle, journal, state, &key, session_id, reason, now, now,
                );
                true
            } else {
                state.remember_early_outcome(
                    session_id,
                    EarlyOutcome {
                        failed: Some(reason.clone()),
                        note: reason.clone(),
                    },
                );
                false
            }
        }
        // Only wake on capacity-state changes when due occurrences were
        // actively held by admission deferral and headroom has returned.
        AppEvent::CapacityState { view } => state.capacity_held && !view.admissions_deferred,
        _ => false,
    }
}

/// A running scheduled session ended without finishing: journal `failed`
/// and write the reason back to the item.
fn fail_running(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    session_id: &str,
    reason: &str,
) {
    let Some(spawn) = state.running.remove(session_id) else {
        return;
    };
    session_record(
        journal,
        &spawn,
        now_ms(),
        OccurrenceState::Failed,
        Some(session_id.to_string()),
    );
    record_on_item(
        handle,
        &spawn,
        "failed",
        Some(session_id.to_string()),
        Some(reason.to_string()),
    );
}

/// A running scheduled session finished normally: journal `completed` and
/// write the outcome back to the item.
fn complete_running(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    session_id: &str,
    note: String,
) {
    let Some(spawn) = state.running.remove(session_id) else {
        return;
    };
    session_record(
        journal,
        &spawn,
        now_ms(),
        OccurrenceState::Completed,
        Some(session_id.to_string()),
    );
    record_on_item(
        handle,
        &spawn,
        "completed",
        Some(session_id.to_string()),
        Some(note),
    );
}

/// Terminal classification for a RUNNING scheduled session that ended:
/// the resume lineage decides, from durable state only
/// ([`crate::session_supervisor::resume_lineage`] — the walker shared
/// with the agenda-answer delivery arm), and the occurrence terminals
/// only when the lineage is quiet:
///
/// - an owner-stop tombstone anywhere in the chain is quiet BY DECREE
///   (the Stop lane stamps it before emitting the end) — `failed` now;
/// - an admitted successor (active wrapper past the ended ids) means the
///   work continues — the occurrence re-keys to the lineage tip and no
///   terminal fires;
/// - no wrapper history at all (native sessions, mock e2e) classifies
///   immediately — today's behavior, unchanged;
/// - wrapper history but no successor visible YET defers up to
///   [`LINEAGE_QUIET_GRACE_MS`] from the end instant (the supersede
///   lanes end the old wrapper seconds before the successor's index row
///   lands), then fails with the original reason.
#[allow(clippy::too_many_arguments)] // internal classification core: the params are the event facts
fn classify_ended_running_session(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    session_key: &str,
    ended_id: &str,
    reason: &str,
    ended_at_ms: u64,
    now: u64,
) {
    if !state.running.contains_key(session_key) {
        return;
    }
    let mut ended_ids: Vec<String> = vec![session_key.to_string()];
    if ended_id != session_key {
        ended_ids.push(ended_id.to_string());
    }
    if let Some(counterpart) = state.alias_counterpart(session_key) {
        if !ended_ids.iter().any(|id| id == counterpart) {
            ended_ids.push(counterpart.to_string());
        }
    }
    let seeds: Vec<&str> = ended_ids.iter().map(String::as_str).collect();
    let lineage = crate::session_supervisor::resume_lineage::resolve_resume_lineage(
        &handle.spawn_ctx().home,
        &seeds,
    );
    if lineage.stopped_by_user {
        fail_running(handle, journal, state, session_key, reason);
        return;
    }
    if let Some(tip) = lineage.successor_tip(&seeds) {
        let successor = tip.intendant_session_id.clone();
        rekey_running_to_successor(handle, journal, state, session_key, &successor, reason, now);
        return;
    }
    if !lineage.has_wrapper_history() {
        fail_running(handle, journal, state, session_key, reason);
        return;
    }
    if now.saturating_sub(ended_at_ms) >= LINEAGE_QUIET_GRACE_MS {
        fail_running(handle, journal, state, session_key, reason);
        return;
    }
    eprintln!(
        "[agenda] scheduled session {session_key} ended (\"{reason}\") with wrapper lineage \
         and no successor yet — holding the occurrence terminal for a resume-lineage \
         successor (grace {}s)",
        LINEAGE_QUIET_GRACE_MS / 1000
    );
    state.lineage_pending.push(PendingLineageEnd {
        session_key: session_key.to_string(),
        ended_id: ended_id.to_string(),
        reason: reason.to_string(),
        ended_at_ms,
    });
}

/// The ended session's lineage continues under `successor`: move the
/// running entry to the tip, journal a fresh `started` row naming it, and
/// write the re-attribution back to the item — every later terminal then
/// resolves (and attributes) through the tip. A terminal already
/// remembered under the successor resolves right away: a completion
/// applies, an end re-classifies (a successor that itself restarted
/// chains again).
fn rekey_running_to_successor(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    session_key: &str,
    successor: &str,
    reason: &str,
    now: u64,
) {
    let Some(spawn) = state.running.remove(session_key) else {
        return;
    };
    eprintln!(
        "[agenda] occurrence {} follows its resume lineage: session {session_key} ended \
         (\"{reason}\"), continuing under successor session {successor}",
        spawn.occurrence_id
    );
    session_record(
        journal,
        &spawn,
        now,
        OccurrenceState::Started,
        Some(successor.to_string()),
    );
    record_on_item(
        handle,
        &spawn,
        "started",
        Some(successor.to_string()),
        Some(format!(
            "continued under successor session {successor} \
             (previous session ended: {reason})"
        )),
    );
    state.running.insert(successor.to_string(), spawn);
    if let Some(early) = state.take_early_outcome_aliased(successor) {
        match early.failed {
            None => complete_running(handle, journal, state, successor, early.note),
            Some(end_reason) => classify_ended_running_session(
                handle,
                journal,
                state,
                successor,
                successor,
                &end_reason,
                now,
                now,
            ),
        }
    }
}

/// Re-classify held lineage ends (see [`PendingLineageEnd`]) against
/// durable state: runs on every scheduler wake — bus activity from the
/// successor's own spawn re-checks promptly, and the returned instant
/// bounds the sleep so a quiet bus still meets the grace deadline.
/// Entries whose running entry vanished meanwhile (lag fail-close) are
/// dropped.
fn sweep_lineage_pending(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    now: u64,
) -> Option<u64> {
    if state.lineage_pending.is_empty() {
        return None;
    }
    let pending = std::mem::take(&mut state.lineage_pending);
    for entry in pending {
        if !state.running.contains_key(&entry.session_key) {
            continue;
        }
        classify_ended_running_session(
            handle,
            journal,
            state,
            &entry.session_key,
            &entry.ended_id,
            &entry.reason,
            entry.ended_at_ms,
            now,
        );
    }
    state
        .lineage_pending
        .iter()
        .map(|entry| entry.ended_at_ms + LINEAGE_QUIET_GRACE_MS)
        .min()
}

/// How long a boot-recovery [`ReadoptWatch`] waits for a successor to
/// appear in durable lineage. Generous next to
/// [`LINEAGE_QUIET_GRACE_MS`]: the readopt pass itself lands within
/// seconds, but the window also re-links a MANUAL post-crash resume
/// (the owner's "proceed" minutes after a restart) — after it closes,
/// a late resume still runs, it just no longer re-keys the occurrence.
const READOPT_WATCH_WINDOW_MS: u64 = 15 * 60 * 1000;

/// Re-check boot-recovery readopt watches against durable lineage: runs
/// on every scheduler wake, exactly like [`sweep_lineage_pending`], and
/// through the same shared resolver — never a private walk. An
/// owner-stop tombstone ends the watch (quiet by decree); an admitted
/// successor re-keys the occurrence; everything else waits out the
/// window and expires silently (the occurrence stays the fail-closed
/// `Unknown` recovery wrote).
fn sweep_readopt_watch(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    now: u64,
) -> Option<u64> {
    if state.readopt_watch.is_empty() {
        return None;
    }
    let entries = std::mem::take(&mut state.readopt_watch);
    for entry in entries {
        let lineage = crate::session_supervisor::resume_lineage::resolve_resume_lineage(
            &handle.spawn_ctx().home,
            &[entry.dead_session_id.as_str()],
        );
        if lineage.stopped_by_user {
            continue;
        }
        let excluded = [entry.dead_session_id.as_str()];
        if let Some(tip) = lineage.successor_tip(&excluded) {
            let successor = tip.intendant_session_id.clone();
            readopt_rekey_to_successor(handle, journal, state, entry.spawn, &successor, now);
            continue;
        }
        if now.saturating_sub(entry.parked_at_ms) < READOPT_WATCH_WINDOW_MS {
            state.readopt_watch.push(entry);
        }
    }
    state
        .readopt_watch
        .iter()
        .map(|entry| entry.parked_at_ms + READOPT_WATCH_WINDOW_MS)
        .min()
}

/// A watched occurrence's lineage grew an admitted successor: re-open
/// tracking under it — [`rekey_running_to_successor`]'s shape, minus
/// the `running` entry a live daemon would have had. The fresh
/// `started` row re-opens the fail-closed occurrence (the journal fold
/// law), re-stamps it to THIS boot, re-arms the item's no-overlap
/// hold, and puts the successor in `running` so its eventual terminal
/// classifies normally. `started` is streak-neutral: a crash cycle
/// keeps its one `unknown` streak point until a completion resets —
/// repeated crash-without-completion still suspends the series, which
/// is the crash-loop brake the readopt pass respects.
fn readopt_rekey_to_successor(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    state: &mut SchedulerState,
    spawn: SpawnOccurrence,
    successor: &str,
    now: u64,
) {
    if state.running.contains_key(successor)
        || state
            .running
            .values()
            .any(|running| running.occurrence_id == spawn.occurrence_id)
    {
        return;
    }
    eprintln!(
        "[agenda] occurrence {} readopted after daemon restart: continuing under \
         successor session {successor}",
        spawn.occurrence_id
    );
    session_record(
        journal,
        &spawn,
        now,
        OccurrenceState::Started,
        Some(successor.to_string()),
    );
    record_on_item(
        handle,
        &spawn,
        "started",
        Some(successor.to_string()),
        Some(format!(
            "readopted after daemon restart — continuing under successor session {successor}"
        )),
    );
    state.running.insert(successor.to_string(), spawn);
    if let Some(early) = state.take_early_outcome_aliased(successor) {
        match early.failed {
            None => complete_running(handle, journal, state, successor, early.note),
            Some(end_reason) => classify_ended_running_session(
                handle,
                journal,
                state,
                successor,
                successor,
                &end_reason,
                now,
                now,
            ),
        }
    }
}

/// Terminal resolution for occurrences that never spawned (missed window,
/// pre-launch crash, or an unresolvable project): journal + item
/// write-back + owner notification.
fn resolve_spawnless(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    spawn: &SpawnOccurrence,
    terminal: OccurrenceState,
    now: u64,
    why: &str,
) {
    if !session_record(journal, spawn, now, terminal, None) {
        return;
    }
    let state = match terminal {
        OccurrenceState::Missed => "missed",
        OccurrenceState::Failed => "failed",
        _ => "unknown",
    };
    record_on_item(handle, spawn, state, None, Some(why.to_string()));
    handle.bus().send(AppEvent::UserNotification {
        session_id: None,
        id: format!("agenda-session-{state}-{}", spawn.occurrence_id),
        title: Some(format!("Scheduled session {state}")),
        text: format!("{} — {}", spawn.goal, why),
        urgency: crate::types::NotificationUrgency::Attention,
        ts: now,
    });
}

fn session_record(
    journal: &mut OccurrenceJournal,
    spawn: &SpawnOccurrence,
    now: u64,
    state: OccurrenceState,
    session_id: Option<String>,
) -> bool {
    let result = journal.append(&OccurrenceRecord {
        v: 1,
        at_ms: now,
        occurrence_id: spawn.occurrence_id.clone(),
        item_id: spawn.item_id.clone(),
        due_ms: spawn.fire_at_ms,
        state,
        urgency: None,
        session_id,
        generation: None,
        boot_id: None,
        attempt: (spawn.attempt > 0).then_some(spawn.attempt),
    });
    if let Err(err) = &result {
        eprintln!(
            "[agenda] occurrence journal append failed ({state:?} {}): {err}",
            spawn.occurrence_id
        );
    }
    result.is_ok()
}

fn record_on_item(
    handle: &AgendaHandle,
    spawn: &SpawnOccurrence,
    state: &str,
    session_id: Option<String>,
    note: Option<String>,
) {
    match handle.record_occurrence(OccurrenceWriteBack {
        item_id: &spawn.item_id,
        effect_id: &spawn.effect_id,
        occurrence_id: &spawn.occurrence_id,
        state,
        session_id,
        note,
    }) {
        Ok(item) => surface_suspension_trip(handle, spawn, state, &item),
        Err(err) => {
            eprintln!(
                "[agenda] occurrence write-back failed ({state} on {}): {err}",
                spawn.item_id
            );
        }
    }
}

/// Surface the exact healthy → suspended transition for a standing
/// effect. The fold increments a failure streak by one per contributing
/// terminal, so equality with the digest-bound threshold identifies the
/// trip without another durable marker: values below it are still armed,
/// values above it already surfaced, and re-approval resets the streak so
/// a later trip can notify again.
fn surface_suspension_trip(
    handle: &AgendaHandle,
    spawn: &SpawnOccurrence,
    state: &str,
    item: &super::types::AgendaItem,
) {
    let Some(effect) = item
        .effects
        .iter()
        .find(|effect| effect.effect_id == spawn.effect_id)
    else {
        return;
    };
    let Some(recurrence) = effect.manifest.recurrence.as_ref() else {
        return;
    };
    let Some(run) = effect
        .last_run
        .as_ref()
        .filter(|run| run.occurrence_id == spawn.occurrence_id && run.state == state)
    else {
        return;
    };
    let contributes_failure = match state {
        "failed" | "unknown" => true,
        "completed" => matches!(
            run.attestation
                .as_ref()
                .map(|attestation| attestation.outcome),
            Some(
                super::types::AttestationOutcome::Blocked
                    | super::types::AttestationOutcome::Abandoned
            )
        ),
        _ => false,
    };
    let threshold = recurrence.suspend_threshold();
    if !contributes_failure || effect.consecutive_failures != threshold || !effect.suspended() {
        return;
    }
    handle.bus().send(AppEvent::UserNotification {
        session_id: None,
        id: format!("agenda-session-suspended-{}", spawn.occurrence_id),
        title: Some("Standing session suspended".to_string()),
        text: format!(
            "{} — suspended after {threshold} consecutive failures; re-approve the \
             unchanged manifest to re-arm",
            item.title
        ),
        urgency: crate::types::NotificationUrgency::Attention,
        ts: now_ms(),
    });
}

/// Journal `prepared` (fsync'd) → notify → journal `delivered`. Muted
/// items spend their occurrence as `suppressed` without any delivery.
fn deliver_one(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    occurrence: &DueOccurrence,
    now: u64,
) {
    let Some(urgency) = occurrence.urgency.as_notification() else {
        record(
            journal,
            occurrence,
            now,
            OccurrenceState::Suppressed,
            Some(ReminderUrgency::Mute),
        );
        return;
    };
    // Fsync'd intent before delivery — the at-least-once anchor: a crash
    // past this line re-delivers on the next wake instead of losing the
    // reminder.
    if !record(journal, occurrence, now, OccurrenceState::Prepared, None) {
        return; // journaling failed: do not deliver what we cannot dedup
    }
    handle.bus().send(AppEvent::UserNotification {
        session_id: None,
        id: format!("agenda-{}", occurrence.occurrence_id),
        title: Some("Reminder".to_string()),
        text: reminder_text(occurrence, now),
        urgency,
        ts: now,
    });
    record(
        journal,
        occurrence,
        now,
        OccurrenceState::Delivered,
        Some(occurrence.urgency),
    );
}

/// One digest notification for everything past the staleness window;
/// each occurrence is spent as `missed` (muted ones as `suppressed`).
fn deliver_digest(
    handle: &AgendaHandle,
    journal: &mut OccurrenceJournal,
    occurrences: &[DueOccurrence],
    now: u64,
) {
    let mut lines = Vec::new();
    for occurrence in occurrences {
        if occurrence.urgency == ReminderUrgency::Mute {
            record(
                journal,
                occurrence,
                now,
                OccurrenceState::Suppressed,
                Some(ReminderUrgency::Mute),
            );
            continue;
        }
        if !record(journal, occurrence, now, OccurrenceState::Prepared, None) {
            continue;
        }
        lines.push(format!(
            "• {} (due {})",
            occurrence.title,
            format_instant(occurrence.due_ms)
        ));
        record(
            journal,
            occurrence,
            now,
            OccurrenceState::Missed,
            Some(occurrence.urgency),
        );
    }
    if lines.is_empty() {
        return;
    }
    handle.bus().send(AppEvent::UserNotification {
        session_id: None,
        id: format!("agenda-digest-{now}"),
        title: Some(format!(
            "{} reminder{} passed while the daemon was down",
            lines.len(),
            if lines.len() == 1 { "" } else { "s" }
        )),
        text: lines.join("\n"),
        urgency: crate::types::NotificationUrgency::Attention,
        ts: now,
    });
}

fn record(
    journal: &mut OccurrenceJournal,
    occurrence: &DueOccurrence,
    now: u64,
    state: OccurrenceState,
    urgency: Option<ReminderUrgency>,
) -> bool {
    let result = journal.append(&OccurrenceRecord {
        v: 1,
        at_ms: now,
        occurrence_id: occurrence.occurrence_id.clone(),
        item_id: occurrence.item_id.clone(),
        due_ms: occurrence.due_ms,
        state,
        urgency,
        session_id: None,
        generation: None,
        boot_id: None,
        attempt: None,
    });
    if let Err(err) = &result {
        eprintln!(
            "[agenda] occurrence journal append failed ({state:?} {}): {err}",
            occurrence.occurrence_id
        );
    }
    result.is_ok()
}

fn reminder_text(occurrence: &DueOccurrence, now: u64) -> String {
    let overdue_ms = now.saturating_sub(occurrence.due_ms);
    if overdue_ms < 2 * 60_000 {
        occurrence.title.clone()
    } else {
        format!(
            "{} — due {} ago",
            occurrence.title,
            format_duration(overdue_ms)
        )
    }
}

fn format_duration(ms: u64) -> String {
    let minutes = ms / 60_000;
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 48 * 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("{}d", minutes / (24 * 60))
    }
}

fn format_instant(ms: u64) -> String {
    chrono::DateTime::<chrono::Local>::from(
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms),
    )
    .format("%b %-d %H:%M")
    .to_string()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn local_minute_of_day() -> u16 {
    local_minute_of_day_at(now_ms())
}

/// Minutes since local midnight at an arbitrary instant — the
/// driver-owned timezone conversion the pure planner functions inject
/// (`plan`'s quiet gate uses it at now; the display-only
/// `reminder_deferred_until` derivation also evaluates it at a future
/// due instant).
pub(crate) fn local_minute_of_day_at(instant_ms: u64) -> u16 {
    use chrono::Timelike;
    let local = chrono::DateTime::<chrono::Local>::from(
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(instant_ms),
    );
    (local.hour() * 60 + local.minute()) as u16
}
