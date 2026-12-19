//! Boot auto-readopt: crash recovery resumes what died mid-work.
//!
//! Supervision is process plumbing and dies with the daemon; the designed
//! recovery medium is RESUME from durable state. Every piece exists —
//! durable transcripts, exactly-once wrapper admission
//! (`external_wrapper_index::admit`), lineage-following occurrences (the
//! scheduler's shared successor resolver), the mid-turn continuation
//! nudge, boot/presence stamping and scoped boot recovery (Track HS) —
//! and this module is the loop that was missing: at boot, after the
//! agenda scheduler's scoped recovery classifies the dead boot's rows,
//! enumerate the sessions that were MID-WORK and resume-attach each
//! under a fresh wrapper with a synthesized continuation nudge, exactly
//! as the owner does by hand.
//!
//! Mid-work is three durable shapes, and nothing else:
//! - **agenda**: a `started`-without-terminal occurrence the boot
//!   recovery pass just fail-closed (the classification output is
//!   handed here — the journal side stays fail-closed per RFC §7.5, and
//!   the scheduler separately re-keys the occurrence onto the readopted
//!   successor when one appears);
//! - **mid-turn**: `session_meta.json` status `running` (the daemon died
//!   with a turn in flight — nothing survived to rewrite it) or
//!   `interrupted` (a signal shutdown marked in-flight sessions on the
//!   way down);
//! - **limit-park**: the durable `limit_park` meta marker — the wrapper
//!   was parked on a provider limit with its re-send still owed.
//!
//! Sessions that were idle or done are NOT resumed (idle in, idle out).
//! The pass runs only on the scheduler-lease holder (secondaries never
//! readopt), never while draining, and rides the AUTOMATIC resume lane
//! (`ResumeSession { auto_attach: true }` → `WrapperLineageIntent::
//! Resume`), so owner-stop tombstones and retired lineages refuse and a
//! live successor routes instead of double-spawning.
//!
//! Dispatches are not outcomes (the 2026-07-29 two-boot specimen): an
//! admitted successor is a marker to EVALUATE, never a terminal verdict.
//! A lineage whose tip is alive is left dead here (someone — an earlier
//! boot, the owner, a co-homed daemon — is running it); a lineage whose
//! tip concluded is done; but a tip that itself died mid-work (a swap or
//! crash killed the dispatched continuation) leaves the lineage exactly
//! as stranded as the original was, and the pass resumes the tip's own
//! newest conversation. Each dispatched resume is then VERIFIED after a
//! short window — a continuation that died on arrival is reclassified,
//! never counted as readopted — and the agenda streak brake (suspension)
//! propagates across the whole lineage so re-eligibility can never stand
//! a suspended series back up through its continuation's candidacy.
//!
//! The pass is visible: one summary notification when there was anything
//! to consider — confirmed-alive, died-after-dispatch, and left-dead
//! reported apart — and silence on clean boots. `[readopt] enabled =
//! false` in intendant.toml (or `INTENDANT_BOOT_READOPT=0`) disables it.

use crate::event::{AppEvent, ControlMsg, EventBus};
use crate::handover::HandoverRuntime;
use crate::session_log::SessionMeta;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The synthesized continuation nudge — the same shape as the
/// credential-reload and rate-limit mid-turn continuations
/// (`external_mode::RELOAD_MIDTURN_CONTINUATION_TEXT`): resume-attach
/// keeps the conversation context, so a nudge — never a re-send of the
/// original goal, which would double-execute — is the safe first
/// message.
pub(crate) const READOPT_CONTINUATION_TEXT: &str =
    "The daemon restarted mid-task — continue where you left off.";

/// The commission sweep's variant of the same nudge: identical
/// instruction tail (the seat resumes with full context either way),
/// different lead — the woken seat should know it was idle-parked with
/// an open commission, not interrupted mid-turn.
pub(crate) const COMMISSION_CONTINUATION_TEXT: &str =
    "The daemon restarted while this commissioned session was parked — \
     continue where you left off.";

/// Which lens judges a dead lineage tip in [`decide_candidate_with_lens`].
/// The mid-work lens is the boot readopt's law (idle in, idle out: a
/// concluded tip stays down); the open-commission lens is the boot
/// sweep's (`commission_sweep`): the commission — started, unattested,
/// un-terminal — is the question, so a concluded/idle tip is exactly
/// the stranded shape and resumes. Every other rung is identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeLens {
    MidWork,
    OpenCommission,
}

impl ResumeLens {
    /// The synthesized continuation nudge for this lens — never the
    /// original goal, which would double-execute.
    fn continuation_text(self) -> &'static str {
        match self {
            ResumeLens::MidWork => READOPT_CONTINUATION_TEXT,
            ResumeLens::OpenCommission => COMMISSION_CONTINUATION_TEXT,
        }
    }
}

/// Resume-attaches per boot. A crash rarely strands more than a handful
/// of genuinely mid-work sessions (idle-in/idle-out keeps the set
/// small); the cap bounds the model-spend of a pathological boot, and
/// overflow is reported as left-dead rather than silently dropped.
const READOPT_MAX_PER_BOOT: usize = 16;

/// Sessions whose last activity is older than this are archaeology, not
/// crash recovery: the readopt pass resumes the DEAD BOOT's mid-work,
/// and anything this stale was left dead by earlier boots (or predates
/// the marker vocabulary) — surface it as left-dead, don't resurrect
/// it.
const READOPT_MAX_AGE_SECS: u64 = 7 * 24 * 3600;

/// How long the readopt pass waits for the agenda scheduler's boot
/// recovery to publish its classification before proceeding with the
/// store-scan classes alone (the scheduler may be disabled or its
/// journal unavailable).
const AGENDA_SEED_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Spacing between continuation dispatches. Each resume cold-starts a
/// backend child (process spawn, runtime boot, first API call) on a box
/// that typically just finished the rebuild that restarted the daemon —
/// the 2026-07-30 restart dispatched six back-to-back right as the
/// gateway's first connects arrived, and the stacked cold-starts helped
/// starve the accept lane. The sessions were dead for hours; twenty more
/// seconds each is free. The daemon branch passes this; tests pass zero.
pub(crate) const READOPT_DISPATCH_SPACING: std::time::Duration = std::time::Duration::from_secs(20);

/// The post-dispatch verification window: dispatches are not outcomes,
/// so the pass holds its summary until the resumes have had this long to
/// spawn, register, and stay up — a healthy continuation admits itself
/// and registers within seconds, while the first production run's zombie
/// died in ~1 s and was still counted as "readopted" by the dispatch-time
/// bookkeeping this window replaces.
const READOPT_VERIFY_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// One dead-boot `started`-without-terminal occurrence, as classified by
/// the agenda scheduler's boot recovery pass (`resolve_lost_sessions`,
/// `RecoveryScope::Boot`). The journal side has already fail-closed the
/// occurrence to `Unknown`; this seed is the classification OUTPUT — the
/// session that was mid-work — handed to the readopt pass. The
/// scheduler separately parks a lineage watch so the occurrence re-keys
/// onto the readopted successor.
#[derive(Debug, Clone)]
pub(crate) struct AgendaReadoptSeed {
    pub(crate) occurrence_id: String,
    pub(crate) session_id: String,
    /// The owning effect was suspended (consecutive-failure streak) at
    /// classification time: the owner has been told the series is off,
    /// so the readopt pass must not stand its session back up.
    pub(crate) suspended: bool,
}

/// The boot classification handoff slot: the scheduler's boot slot
/// publishes exactly once per process; the readopt pass consumes it.
/// (A channel in disguise — the scheduler task is spawned long before
/// the readopt task exists, so a published slot plus a wake is the
/// simplest safe handoff, mirroring `publish_agenda_handle`.)
static AGENDA_SEEDS: OnceLock<Mutex<Option<Vec<AgendaReadoptSeed>>>> = OnceLock::new();
static AGENDA_SEEDS_READY: OnceLock<tokio::sync::Notify> = OnceLock::new();

fn agenda_seed_slot() -> &'static Mutex<Option<Vec<AgendaReadoptSeed>>> {
    AGENDA_SEEDS.get_or_init(|| Mutex::new(None))
}

fn agenda_seeds_ready() -> &'static tokio::sync::Notify {
    AGENDA_SEEDS_READY.get_or_init(tokio::sync::Notify::new)
}

/// Publish the boot recovery classification (agenda scheduler boot slot
/// only). Later publishes win — only the daemon's single boot slot
/// calls this in production.
pub(crate) fn publish_agenda_readopt_seeds(seeds: Vec<AgendaReadoptSeed>) {
    *agenda_seed_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(seeds);
    agenda_seeds_ready().notify_waiters();
}

async fn await_agenda_readopt_seeds(timeout: std::time::Duration) -> Vec<AgendaReadoptSeed> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // Register the waiter BEFORE checking the slot: a publish landing
        // between the check and the await still wakes us.
        let notified = agenda_seeds_ready().notified();
        if let Some(seeds) = agenda_seed_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            return seeds;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return Vec::new();
        }
    }
}

/// Which durable mid-work shape flagged a candidate (the summary
/// notification reports counts per class).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MidWorkClass {
    Agenda,
    MidTurn,
    LimitPark,
}

impl MidWorkClass {
    fn label(self) -> &'static str {
        match self {
            MidWorkClass::Agenda => "agenda occurrence",
            MidWorkClass::MidTurn => "mid-turn",
            MidWorkClass::LimitPark => "limit-parked",
        }
    }
}

/// A dead-boot session the enumeration flagged as mid-work, before the
/// per-candidate guards run.
#[derive(Debug, Clone)]
pub(crate) struct ReadoptCandidate {
    /// The dead wrapper session id (the session-store dir name).
    pub(crate) session_id: String,
    pub(crate) class: MidWorkClass,
    /// Suspension flag carried from the agenda classification (store
    /// classes are never suspended — the law protects standing series).
    pub(crate) suspended: bool,
    /// Last durable activity (session.jsonl mtime), for the staleness
    /// guard. `0` = unknown (guarded as stale only if genuinely absent).
    pub(crate) activity_secs: u64,
}

/// The per-candidate verdict.
#[derive(Debug)]
pub(crate) enum ReadoptDecision {
    /// Send this resume — the exact control message, so tests pin the
    /// wire shape (automatic lane, nudge, no fork/force).
    Readopt(Box<ControlMsg>),
    /// Leave dead, with the owner-facing reason.
    LeftDead(String),
}

/// One dispatched resume, held for outcome verification: the summary
/// records what happened to it, never the dispatch itself.
#[derive(Debug, Clone)]
pub(crate) struct ReadoptDispatch {
    pub(crate) session_id: String,
    pub(crate) class: MidWorkClass,
}

/// The ONE durable mid-work classification, shared by the store scan and
/// the lineage-tip evaluation (two readers of the same vocabulary WILL
/// drift): `running` (the daemon died with the turn in flight) and
/// `interrupted` (a signal shutdown marked it on the way down) are
/// mid-turn; a pending limit park is parked work; everything else is
/// idle-in-idle-out. The `completed` exclusion on the park class is
/// backed by session_end's park-then-die backstop: a session can no
/// longer END as "completed" while its park marker owes pending work
/// (session_end stamps "interrupted" over a stranded marker instead),
/// so "completed" genuinely means no owed park — the exclusion guards
/// against pre-backstop metas, not live strands.
pub(crate) fn midwork_class(meta: &SessionMeta) -> Option<MidWorkClass> {
    let status = meta.status.as_deref().unwrap_or("");
    if matches!(status, "running" | "interrupted") {
        return Some(MidWorkClass::MidTurn);
    }
    if meta
        .limit_park
        .as_ref()
        .is_some_and(|park| park.has_pending)
        && status != "completed"
    {
        return Some(MidWorkClass::LimitPark);
    }
    None
}

/// The durable meta of a session dir, when one is readable. Shared with
/// the commission sweep's interrupted-mid-arc consult.
pub(crate) fn session_meta_for(home: &Path, session_id: &str) -> Option<SessionMeta> {
    let dir = crate::session_log::SessionLog::find_session_by_id_in_home(home, session_id)?;
    let raw = std::fs::read_to_string(dir.join("session_meta.json")).ok()?;
    serde_json::from_str::<SessionMeta>(&raw).ok()
}

/// The `outcome` string from a session dir's `summary.json`, if any.
fn session_summary_outcome(home: &Path, session_id: &str) -> Option<String> {
    let dir = crate::session_log::SessionLog::find_session_by_id_in_home(home, session_id)?;
    let raw = std::fs::read_to_string(dir.join("summary.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(value.get("outcome")?.as_str()?.to_string())
}

/// Whether a session is a safeguards TERMINAL — its conversation ended
/// on a provider safeguards flag. The durable meta marker covers
/// terminals recorded since the classifier landed; the summary-outcome
/// prose match ([`crate::safeguards_flag_condition`]) covers rows
/// flagged before it existed. A flagged conversation is terminal for
/// its bytes: the guard ladder lists it as needs-recast and never
/// nudges it (a lineage whose CONTINUATION proceeded past an upstream
/// flag is not a safeguards terminal — only the resume target itself is
/// judged).
pub(crate) fn session_safeguards_terminal(home: &Path, session_id: &str) -> bool {
    if session_meta_for(home, session_id).is_some_and(|meta| meta.safeguards_flag.is_some()) {
        return true;
    }
    session_summary_outcome(home, session_id)
        .is_some_and(|outcome| crate::safeguards_flag_condition(&outcome))
}

/// The boot watershed: this boot's presence-registration instant, in
/// epoch seconds. Sessions whose durable activity predates it belong to
/// dead boots. `None` when presence is unreadable — the pass then
/// refuses to enumerate (fail closed: without an era line, "dead
/// boot's" cannot be told from "live").
fn boot_watershed_secs(state_root: &Path, own_boot_id: &str) -> Option<u64> {
    crate::handover::read_presence_records(state_root)
        .into_iter()
        .filter(|record| record.boot_id == own_boot_id)
        .map(|record| record.updated_ms / 1000)
        .next()
}

/// Last durable activity of a session dir, epoch seconds (the same
/// probe the session catalog's era classification uses:
/// `session.jsonl` mtime, dir mtime as fallback).
pub(crate) fn activity_mtime_secs(dir: &Path) -> u64 {
    let mtime = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_secs())
    };
    mtime(&dir.join("session.jsonl"))
        .or_else(|| mtime(dir))
        .unwrap_or(0)
}

/// Enumerate the store's dead-boot mid-work sessions (the mid-turn and
/// limit-park classes; the agenda class arrives pre-classified from the
/// scheduler). Idle in, idle out: `idle`/`completed` metas — and
/// anything at-or-after the watershed, or with a live wrapper — never
/// become candidates.
pub(crate) fn scan_store_candidates(
    home: &Path,
    watershed_secs: u64,
    live_wrapper_ids: &HashSet<String>,
) -> Vec<ReadoptCandidate> {
    scan_midwork_candidates(home, live_wrapper_ids, |activity_secs| {
        activity_secs < watershed_secs // current boot's era is not the dead boot's
    })
}

/// Enumerate the mid-work sessions a dead DRAINING predecessor released
/// (the predecessor-exit watch's scan). The era line inverts the boot
/// pass's: candidacy requires the session's story to have FROZEN
/// at-or-before the exit instant. A session a live co-homed daemon is
/// driving keeps advancing its transcript, so after the settle window it
/// sits past the bound and never becomes a candidate — the same
/// anti-theft role the boot watershed plays at boot. (On the takeover
/// topology the successor's boot pass never enumerated at all — it was
/// a secondary at spawn instant — so this scan carries no lower era
/// bound: the staleness guard in the ladder draws the archaeology line.)
pub(crate) fn scan_released_candidates(
    home: &Path,
    released_before_secs: u64,
    live_wrapper_ids: &HashSet<String>,
) -> Vec<ReadoptCandidate> {
    scan_midwork_candidates(home, live_wrapper_ids, |activity_secs| {
        activity_secs <= released_before_secs
    })
}

/// The shared store walk behind [`scan_store_candidates`] and
/// [`scan_released_candidates`] — ONE reader of the mid-work vocabulary,
/// two era lines.
fn scan_midwork_candidates(
    home: &Path,
    live_wrapper_ids: &HashSet<String>,
    era_keeps: impl Fn(u64) -> bool,
) -> Vec<ReadoptCandidate> {
    let logs_dir = crate::platform::intendant_home_in(home).join("logs");
    let Ok(entries) = std::fs::read_dir(&logs_dir) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(dir.join("session_meta.json")) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<SessionMeta>(&raw) else {
            continue;
        };
        let session_id = meta.session_id.trim().to_string();
        if session_id.is_empty() || live_wrapper_ids.contains(&session_id) {
            continue;
        }
        let activity_secs = activity_mtime_secs(&dir);
        if !era_keeps(activity_secs) {
            continue;
        }
        let Some(class) = midwork_class(&meta) else {
            continue; // idle in, idle out
        };
        candidates.push(ReadoptCandidate {
            session_id,
            class,
            suspended: false,
            activity_secs,
        });
    }
    // Newest first, so the per-boot cap spends its slots on the most
    // recently active work.
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.activity_secs));
    candidates
}

/// Daemon-restart honesty for a dead session's wake sources (the fourth
/// respawn class): background tasks are OS children of the dead boot's
/// backend processes and the harness `ScheduleWakeup` timer lived inside
/// them, so every wake source a dead session was waiting on died with
/// that daemon — while the durable markers (`SessionMeta::bg_park`,
/// `SessionMeta::native_wakeup`) survived, still claiming a live wait.
/// Flip each live marker to its died form under the named cause and
/// publish the task attention snapshot into THIS boot's vitals hub, so no
/// surface (grid chip, drain banner, session card) keeps waiting on a
/// wake that no longer exists. Same walk discipline as
/// [`scan_midwork_candidates`]: one era predicate parameter, live
/// wrappers own their own state, unreadable metas skip. Nothing here
/// re-runs a command or re-delivers a wake — re-running is an owner
/// decision, and the lost-timer note rides the continuation nudge
/// readopted candidates already receive
/// ([`readopt_continuation_with_died_wake_sources`]). Returns the count
/// of sessions whose markers flipped.
fn mark_dead_wake_sources(
    home: &Path,
    live_wrapper_ids: &HashSet<String>,
    era_keeps: impl Fn(u64) -> bool,
    bus: &EventBus,
) -> usize {
    let logs_dir = crate::platform::intendant_home_in(home).join("logs");
    let Ok(entries) = std::fs::read_dir(&logs_dir) else {
        return 0;
    };
    let mut marked = 0usize;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(dir.join("session_meta.json")) else {
            continue;
        };
        let Ok(mut meta) = serde_json::from_str::<SessionMeta>(&raw) else {
            continue;
        };
        let session_id = meta.session_id.trim().to_string();
        if session_id.is_empty() || live_wrapper_ids.contains(&session_id) {
            continue;
        }
        if !era_keeps(activity_mtime_secs(&dir)) {
            continue;
        }
        let now_epoch = crate::session_activity::epoch_seconds();
        // Both wake sources flip in the one walk; an already-stamped
        // marker (an earlier boot's pass, or the wrapper's own respawn
        // seam) keeps its first, most specific cause.
        let mut died_tasks: Option<Vec<String>> = None;
        if let Some(park) = meta.bg_park.as_mut() {
            if park.died_cause.is_none() {
                park.died_cause =
                    Some(crate::external_supervision::DAEMON_RESTART_CAUSE.to_string());
                park.died_at_epoch = Some(now_epoch);
                died_tasks = Some(park.tasks.clone());
            }
        }
        let mut died_wakeup_fire_at: Option<u64> = None;
        if let Some(wakeup) = meta.native_wakeup.as_mut() {
            if wakeup.died_cause.is_none() {
                wakeup.died_cause =
                    Some(crate::external_supervision::DAEMON_RESTART_CAUSE.to_string());
                wakeup.died_at_epoch = Some(now_epoch);
                died_wakeup_fire_at = Some(wakeup.fire_at_epoch);
            }
        }
        if died_tasks.is_none() && died_wakeup_fire_at.is_none() {
            continue;
        }
        let Ok(json) = serde_json::to_string_pretty(&meta) else {
            continue;
        };
        if crate::session_log::write_session_meta_atomic(&dir, &json).is_err() {
            continue;
        }
        if let Some(fire_at) = died_wakeup_fire_at {
            eprintln!(
                "[readopt] {}: the session's native scheduled wakeup ({}) died with the \
                 daemon restart — marked; the readopt continuation carries the lost-timer \
                 note",
                short_id(&session_id),
                crate::native_wakeup::due_phrase(fire_at, now_epoch),
            );
        }
        if let Some(tasks) = died_tasks {
            eprintln!(
                "[readopt] {}: {} background task(s) the session was parked on died with the daemon \
                 restart — marked died-with-restart; nothing is re-run automatically",
                short_id(&session_id),
                tasks.len(),
            );
            bus.send(AppEvent::SessionActivity {
                session_id: Some(session_id),
                activity: crate::external_supervision::died_tasks_attention_activity(
                    tasks,
                    crate::external_supervision::DAEMON_RESTART_CAUSE,
                    now_epoch,
                ),
            });
        }
        marked += 1;
    }
    marked
}

/// Merge the agenda seeds into the store scan, deduplicating by session
/// id (a scheduled session that was also mid-turn or parked is ONE
/// candidate; the agenda class wins the label and carries suspension).
pub(crate) fn merge_candidates(
    seeds: &[AgendaReadoptSeed],
    mut store: Vec<ReadoptCandidate>,
) -> Vec<ReadoptCandidate> {
    for seed in seeds {
        let session_id = seed.session_id.trim();
        if session_id.is_empty() {
            continue;
        }
        if let Some(existing) = store
            .iter_mut()
            .find(|candidate| candidate.session_id == session_id)
        {
            existing.class = MidWorkClass::Agenda;
            existing.suspended = seed.suspended;
        } else {
            store.push(ReadoptCandidate {
                session_id: session_id.to_string(),
                class: MidWorkClass::Agenda,
                suspended: seed.suspended,
                // Unknown to the store scan (no meta found there):
                // resolve the dir directly so the staleness guard still
                // has a line; 0 (missing) reads as stale.
                activity_secs: 0,
            });
        }
    }
    store
}

/// The streak brake reaches the whole lineage: an agenda seed carries
/// suspension for ONE session id, but the suspended series' dead
/// continuation can surface as its own (store-class) candidate — standing
/// it back up would bypass the brake the owner was told suspended the
/// series. Spread suspension across every wrapper the suspended
/// candidates' lineages record before deciding.
pub(crate) fn propagate_suspension(home: &Path, candidates: &mut [ReadoptCandidate]) {
    let suspended_seeds: Vec<String> = candidates
        .iter()
        .filter(|candidate| candidate.suspended)
        .map(|candidate| candidate.session_id.clone())
        .collect();
    if suspended_seeds.is_empty() {
        return;
    }
    let mut members: HashSet<String> = HashSet::new();
    for seed in &suspended_seeds {
        let lineage =
            crate::session_supervisor::resume_lineage::resolve_resume_lineage(home, &[seed]);
        for record in &lineage.wrapper_records {
            members.insert(record.intendant_session_id.clone());
        }
    }
    for candidate in candidates.iter_mut() {
        if members.contains(&candidate.session_id) {
            candidate.suspended = true;
        }
    }
}

/// The per-candidate guard ladder. Everything here reads durable state
/// only, plus the live-wrapper snapshot for the one question durable
/// state cannot answer — whether an admitted successor is alive NOW; the
/// resume lane's own admission (`admit`, intent `Resume`) stays the
/// authoritative CAS gate — this ladder exists so refusals we can see
/// coming are counted as honest left-dead reasons instead of spawn-time
/// warnings.
pub(crate) fn decide_candidate(
    home: &Path,
    candidate: &ReadoptCandidate,
    now_secs: u64,
    live: &HashSet<String>,
) -> ReadoptDecision {
    decide_candidate_with_lens(home, candidate, now_secs, live, ResumeLens::MidWork)
}

/// [`decide_candidate`] with the tip-judgment lens explicit — the
/// commission sweep's entry ([`ResumeLens::OpenCommission`]); every
/// rung except the concluded-tip arm and the nudge text is shared.
pub(crate) fn decide_candidate_with_lens(
    home: &Path,
    candidate: &ReadoptCandidate,
    now_secs: u64,
    live: &HashSet<String>,
    lens: ResumeLens,
) -> ReadoptDecision {
    if candidate.suspended {
        return ReadoptDecision::LeftDead(
            "standing series suspended after repeated failures".to_string(),
        );
    }
    let Some((source, backend_session_id)) =
        crate::external_wrapper_index::conversation_for_wrapper(home, &candidate.session_id)
    else {
        // No recorded backend conversation: a native session (no
        // external resume lane exists yet) or a wrapper that died
        // before its identity landed — either way there is nothing to
        // resume-attach.
        return ReadoptDecision::LeftDead("no external resume lineage recorded".to_string());
    };
    if candidate.activity_secs == 0
        || now_secs.saturating_sub(candidate.activity_secs) > READOPT_MAX_AGE_SECS
    {
        return ReadoptDecision::LeftDead(
            "stale — last activity predates the readopt window".to_string(),
        );
    }
    let lineage = crate::session_supervisor::resume_lineage::resolve_resume_lineage(
        home,
        &[&candidate.session_id],
    );
    if lineage.stopped_by_user {
        return ReadoptDecision::LeftDead("owner stopped this lineage".to_string());
    }
    // The lineage tip is the newest ACTIVE wrapper — possibly the
    // candidate itself (its own newest conversation generation), possibly
    // an admitted continuation. "Already continued" is a marker to
    // EVALUATE, never a terminal verdict: a dispatched continuation that
    // the next shutdown killed mid-work leaves the lineage exactly as
    // stranded as the original was (the 2026-07-29 two-boot specimen), so
    // a dead tip is judged by its own durable state, and a still-mid-work
    // tip is resumed in the candidate's stead.
    let (resume_source, resume_conversation, resume_root_key) = match lineage.successor_tip(&[]) {
        Some(tip) if tip.intendant_session_id != candidate.session_id => {
            let tip_id = tip.intendant_session_id.clone();
            if live.contains(&tip_id) {
                return ReadoptDecision::LeftDead(format!(
                    "already continued under session {} (live)",
                    short_id(&tip_id)
                ));
            }
            match session_meta_for(home, &tip_id) {
                Some(meta) if midwork_class(&meta).is_some() => {
                    // Dead mid-work continuation: the work is still
                    // stranded — resume the tip's own conversation (the
                    // newest generation carries every turn the
                    // continuation added).
                    (tip.source.clone(), tip.backend_session_id.clone(), tip_id)
                }
                Some(meta) => match lens {
                    ResumeLens::MidWork => {
                        return ReadoptDecision::LeftDead(format!(
                            "already continued under session {} — that continuation concluded ({})",
                            short_id(&tip_id),
                            meta.status.as_deref().unwrap_or("no status")
                        ));
                    }
                    // The open-commission lens: the tip concluded but
                    // the COMMISSION did not (started, unattested,
                    // un-terminal) — a paused/idle tip is exactly the
                    // stranded shape the sweep exists to wake. Resume
                    // the tip's own newest conversation, same as the
                    // dead-mid-work arm.
                    ResumeLens::OpenCommission => {
                        (tip.source.clone(), tip.backend_session_id.clone(), tip_id)
                    }
                },
                // No durable state to judge the tip by: fail toward
                // leaving it down (idle in, idle out).
                None => {
                    return ReadoptDecision::LeftDead(format!(
                        "already continued under session {}",
                        short_id(&tip_id)
                    ));
                }
            }
        }
        // The candidate is its own tip: resume its newest recorded
        // conversation — the ACTIVE row. (A resumed wrapper's eager row
        // on its predecessor's conversation is superseded once its own
        // identity lands; resuming that superseded generation would drop
        // the newest turns.)
        Some(tip) => (
            tip.source.clone(),
            tip.backend_session_id.clone(),
            candidate.session_id.clone(),
        ),
        // No active row anywhere in the lineage (demotions, pruned dirs):
        // fall back to the candidate's first recorded conversation, as
        // the manual lane would.
        None => (source, backend_session_id, candidate.session_id.clone()),
    };
    // The safeguards rung: a resume target that ended on a provider
    // safeguards flag is terminal for its bytes — a nudge into that
    // context re-flags (proven live 2026-07-31: the resumed seat
    // re-flagged immediately, three times in one arc). Both lenses hit
    // this rung, so the commission sweep can never wake a flagged
    // conversation either. Listed as needs-recast by the pass, never
    // nudged; the owner's fresh recast is the only lane out.
    if session_safeguards_terminal(home, &resume_root_key) {
        return ReadoptDecision::LeftDead(
            crate::safeguards_recast::SAFEGUARDS_LEFT_DEAD_REASON.to_string(),
        );
    }
    let project_root =
        crate::external_wrapper_index::recorded_project_root_for_wrapper(home, &resume_root_key)
            .map(PathBuf::from);
    if let Some(root) = &project_root {
        if !root.is_dir() {
            return ReadoptDecision::LeftDead(format!(
                "recorded project root no longer exists ({})",
                root.display()
            ));
        }
    }
    // The manual dashboard resume's exact wire shape: backend id as the
    // display id, fresh wrapper minted by the spawn lane, nudge as the
    // first message. `auto_attach` marks the AUTOMATIC lane — intent
    // `Resume`, which refuses stopped and retired lineages and routes
    // to a live wrapper instead of double-spawning; it must never be
    // the tombstone-clearing `Revive`/`Restart`.
    ReadoptDecision::Readopt(Box::new(ControlMsg::ResumeSession {
        source: resume_source,
        session_id: resume_conversation,
        resume_id: None,
        project_root: project_root.map(|root| root.to_string_lossy().to_string()),
        task: Some(readopt_continuation_with_died_wake_sources(
            home,
            &candidate.session_id,
            lens,
        )),
        direct: None,
        attachments: Vec::new(),
        fork: false,
        relationship_kind: None,
        auto_attach: true,
        agent_command: None,
        codex_sandbox: None,
        codex_approval_policy: None,
        codex_managed_context: None,
        codex_context_archive: None,
    }))
}

/// The lens's continuation nudge, extended with the died-task re-run
/// OFFER and/or the lost-wakeup note when the restart killed wake
/// sources the candidate was waiting on ([`mark_dead_wake_sources`]
/// stamped the durable markers before dispatch). The #644 composition
/// law: the notes only ever ride a nudge the lane already sends — never
/// a minted message — and nothing here re-executes a command or
/// re-delivers a wake.
fn readopt_continuation_with_died_wake_sources(
    home: &Path,
    candidate_id: &str,
    lens: ResumeLens,
) -> String {
    let mut text = lens.continuation_text().to_string();
    let Some(meta) = session_meta_for(home, candidate_id) else {
        return text;
    };
    if let Some(park) = meta.bg_park {
        if let Some(cause) = park.died_cause.as_deref() {
            if let Some(addendum) =
                crate::external_supervision::died_tasks_nudge_addendum(&park.tasks, cause)
            {
                text.push_str(&addendum);
            }
        }
    }
    if let Some(wakeup) = meta.native_wakeup.as_ref() {
        if let Some(addendum) = crate::external_supervision::died_wakeup_nudge_addendum(
            wakeup,
            crate::session_activity::epoch_seconds(),
        ) {
            text.push_str(&addendum);
        }
    }
    text
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// What the verification pass recorded for the boot summary: only
/// `confirmed` counts as readopted; `died` names each dispatch whose
/// continuation did not survive, with its reason.
#[derive(Debug, Default)]
pub(crate) struct VerifiedOutcomes {
    pub(crate) confirmed: Vec<(String, MidWorkClass)>,
    pub(crate) died: Vec<(String, String)>,
}

/// Outcome verification for the dispatched resumes: a dispatch is
/// CONFIRMED once any wrapper in the candidate's lineage is live at
/// verification time — the fresh continuation admits itself onto the
/// resumed conversation via the eager identity, and a resume the
/// admission routed to an existing live wrapper counts the same way.
/// Everything else is reclassified honestly (`None` for `live` means the
/// registry could not be read: never confirm on a guess). The bookkeeping
/// records outcomes, not dispatches.
pub(crate) fn verify_dispatches(
    home: &Path,
    dispatched: &[ReadoptDispatch],
    live: Option<&HashSet<String>>,
) -> VerifiedOutcomes {
    let mut outcomes = VerifiedOutcomes::default();
    for dispatch in dispatched {
        let Some(live) = live else {
            outcomes.died.push((
                dispatch.session_id.clone(),
                "resume dispatched, but liveness could not be verified (registry unavailable)"
                    .to_string(),
            ));
            continue;
        };
        let lineage = crate::session_supervisor::resume_lineage::resolve_resume_lineage(
            home,
            &[&dispatch.session_id],
        );
        if lineage
            .wrapper_records
            .iter()
            .any(|record| live.contains(&record.intendant_session_id))
        {
            outcomes
                .confirmed
                .push((dispatch.session_id.clone(), dispatch.class));
        } else {
            outcomes.died.push((
                dispatch.session_id.clone(),
                format!(
                    "resume dispatched, but no live continuation within {}s",
                    READOPT_VERIFY_WINDOW.as_secs()
                ),
            ));
        }
    }
    outcomes
}

/// The visible summary: one notification per boot with candidates, id
/// keyed by boot so repeats never stack, silence when nothing was
/// mid-work. Only VERIFIED continuations count as readopted — a resume
/// that died after dispatch is named separately, with its reason.
pub(crate) fn summary_notification(
    boot_id: &str,
    confirmed: &[(String, MidWorkClass)],
    died: &[(String, String)],
    left_dead: &[(String, String)],
) -> Option<AppEvent> {
    if confirmed.is_empty() && died.is_empty() && left_dead.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    if !confirmed.is_empty() {
        lines.push(format!(
            "Readopted (confirmed alive): {}.",
            confirmed
                .iter()
                .map(|(id, class)| format!("{} ({})", short_id(id), class.label()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !died.is_empty() {
        lines.push(format!(
            "Resumed but died: {}.",
            died.iter()
                .map(|(id, reason)| format!("{} — {}", short_id(id), reason))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if !left_dead.is_empty() {
        const DETAIL_CAP: usize = 8;
        let mut detail = left_dead
            .iter()
            .take(DETAIL_CAP)
            .map(|(id, reason)| format!("{} — {}", short_id(id), reason))
            .collect::<Vec<_>>()
            .join("; ");
        if left_dead.len() > DETAIL_CAP {
            detail.push_str(&format!(" (and {} more)", left_dead.len() - DETAIL_CAP));
        }
        lines.push(format!("Left as they were: {detail}."));
    }
    let mut title = format!("Crash recovery: {} session(s) readopted", confirmed.len());
    if !died.is_empty() {
        title.push_str(&format!(", {} resume(s) died", died.len()));
    }
    title.push_str(&format!(", {} left dead", left_dead.len()));
    Some(AppEvent::UserNotification {
        session_id: None,
        id: format!("boot-readopt-{boot_id}"),
        title: Some(title),
        text: lines.join(" "),
        urgency: crate::types::NotificationUrgency::Attention,
        ts: now_ms(),
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether the pass is enabled: the intendant.toml knob, overridable by
/// `INTENDANT_BOOT_READOPT` (`0`/`false`/`off` disable, anything else
/// enables). The env read happens once here at the transport edge —
/// everything below takes the resolved bool.
pub(crate) fn readopt_enabled(config_enabled: bool) -> bool {
    match std::env::var("INTENDANT_BOOT_READOPT") {
        Ok(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => config_enabled,
    }
}

/// The boot pass. Spawned by the daemon branch after the session
/// supervisor is subscribed (sends land in the intent lane, never the
/// void). Holder-gated: secondaries never readopt; a draining daemon
/// never spawns work. `dispatch_spacing` staggers the continuation
/// dispatches ([`READOPT_DISPATCH_SPACING`] in production, zero in
/// tests); a drain that begins mid-stagger cuts the pass honestly —
/// the remainder is recorded left-dead, never spawned into a draining
/// daemon.
pub(crate) async fn run_boot_readopt_pass(
    home: PathBuf,
    bus: EventBus,
    handover: std::sync::Arc<HandoverRuntime>,
    enabled: bool,
    dispatch_spacing: std::time::Duration,
    agenda: Option<std::sync::Arc<crate::agenda::AgendaHandle>>,
) {
    if !enabled {
        eprintln!("[readopt] disabled by configuration — dead-boot sessions stay down");
        return;
    }
    if handover.is_draining() {
        return;
    }
    if !handover.is_holder() {
        eprintln!(
            "[readopt] not the scheduler-lease holder — secondaries never readopt; \
             dead-boot sessions stay down"
        );
        return;
    }
    // Ordering: the agenda scheduler's boot recovery classifies the dead
    // boot's rows first; its classification output is this pass's agenda
    // class. A quiet scheduler (disabled, journal unavailable) times out
    // into the store classes alone.
    let seeds = await_agenda_readopt_seeds(AGENDA_SEED_WAIT).await;
    for seed in &seeds {
        eprintln!(
            "[readopt] agenda occurrence {} was mid-work in session {}{}",
            seed.occurrence_id,
            short_id(&seed.session_id),
            if seed.suspended {
                " (series suspended)"
            } else {
                ""
            }
        );
    }
    let Some(watershed) = boot_watershed_secs(handover.state_root(), handover.boot_id()) else {
        eprintln!(
            "[readopt] no presence record for this boot — cannot draw the era line; skipping"
        );
        return;
    };
    let live: HashSet<String> = crate::session_supervisor::published_live_session_registry()
        .and_then(|registry| registry.live_wrapper_ids())
        .unwrap_or_default();
    // Honesty precedes recovery: dead sessions parked on background
    // tasks get their died-with-restart marking whether or not they
    // become candidates below (a parked-only session never does — its
    // meta reads idle — and exactly that shape was the forever-park).
    mark_dead_wake_sources(
        &home,
        &live,
        |activity_secs| activity_secs < watershed,
        &bus,
    );
    let store = scan_store_candidates(&home, watershed, &live);
    let mut candidates = merge_candidates(&seeds, store);
    // Merged agenda-only seeds carry no activity line yet — resolve it
    // from the store so the staleness guard judges them fairly.
    for candidate in &mut candidates {
        if candidate.activity_secs == 0 {
            if let Some(dir) = crate::session_log::SessionLog::find_session_by_id_in_home(
                &home,
                &candidate.session_id,
            ) {
                candidate.activity_secs = activity_mtime_secs(&dir);
            }
        }
    }
    // The streak brake reaches the whole lineage before anything decides.
    // (An empty candidate set still proceeds: the commission sweep below
    // enumerates from the item store, not from these candidates.)
    propagate_suspension(&home, &mut candidates);
    let now_secs = crate::session_activity::epoch_seconds();
    let mut dispatched: Vec<ReadoptDispatch> = Vec::new();
    let mut dispatched_conversations: HashSet<(String, String)> = HashSet::new();
    let mut left_dead: Vec<(String, String)> = Vec::new();
    let mut draining_cut = false;
    for candidate in candidates {
        if draining_cut {
            left_dead.push((
                candidate.session_id,
                "daemon began draining mid-pass".to_string(),
            ));
            continue;
        }
        if dispatched.len() >= READOPT_MAX_PER_BOOT {
            left_dead.push((
                candidate.session_id,
                format!("per-boot readopt cap ({READOPT_MAX_PER_BOOT}) reached"),
            ));
            continue;
        }
        match decide_candidate(&home, &candidate, now_secs, &live) {
            ReadoptDecision::Readopt(resume) => {
                // One resume per lineage per boot: a stranded original and
                // its dead mid-work continuation both resolve to the tip's
                // conversation (candidates run newest-first, so the tip
                // decides first), and the second dispatch would only race
                // the admission CAS.
                if let ControlMsg::ResumeSession {
                    source, session_id, ..
                } = resume.as_ref()
                {
                    if !dispatched_conversations.insert((source.clone(), session_id.clone())) {
                        let reason =
                            "already continued — its lineage's resume was dispatched this boot"
                                .to_string();
                        eprintln!(
                            "[readopt] leaving {} dead: {reason}",
                            short_id(&candidate.session_id)
                        );
                        left_dead.push((candidate.session_id, reason));
                        continue;
                    }
                }
                // Stagger: every dispatch after the first waits out the
                // spacing, so continuation cold-starts land one at a time
                // on a box that is already hot from the rebuild+boot. A
                // drain that began during the wait cuts the pass — this
                // candidate and the rest are honest left-dead outcomes,
                // never spawns into a draining daemon.
                if !dispatched.is_empty() && !dispatch_spacing.is_zero() {
                    tokio::time::sleep(dispatch_spacing).await;
                    if handover.is_draining() {
                        draining_cut = true;
                        left_dead.push((
                            candidate.session_id,
                            "daemon began draining mid-pass".to_string(),
                        ));
                        continue;
                    }
                }
                eprintln!(
                    "[readopt] resuming {} ({}) after the daemon restart",
                    short_id(&candidate.session_id),
                    candidate.class.label()
                );
                bus.send(AppEvent::ControlCommand(*resume));
                dispatched.push(ReadoptDispatch {
                    session_id: candidate.session_id,
                    class: candidate.class,
                });
            }
            ReadoptDecision::LeftDead(reason) => {
                eprintln!(
                    "[readopt] leaving {} dead: {reason}",
                    short_id(&candidate.session_id)
                );
                left_dead.push((candidate.session_id, reason));
            }
        }
    }
    // The unfinished-commission sweep (one per boot): after the mid-work
    // loop, the commission lens — stranded unfinished commissions
    // (started, unattested, un-terminal, no live process) that
    // idle-in-idle-out cannot see. Enumeration derives entirely from the
    // item store + occurrence journal + shared lineage walker (the
    // `commission_sweep` module doc states the law); the wakes ride the
    // same automatic resume lane, per-boot cap, and one-resume-per-
    // conversation dedupe as the loop above.
    let sweep_plan = match agenda.as_deref() {
        Some(handle) => {
            let fresh: std::collections::HashSet<String> = seeds
                .iter()
                .map(|seed| seed.occurrence_id.clone())
                .collect();
            let standings =
                crate::commission_sweep::classify_commissions(&handle.snapshot(), &fresh);
            let mut history: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            for standing in &standings {
                // Wake candidates AND completed-unattested consults both
                // need the lineage closure — the latter so a live or
                // already-resumed successor settles them silently.
                if let crate::commission_sweep::CommissionStanding::Wake(cref)
                | crate::commission_sweep::CommissionStanding::CompletedUnattested(cref) =
                    standing
                {
                    if let Some(sessions) = handle.occurrence_started_history(&cref.occurrence_id) {
                        history.insert(cref.occurrence_id.clone(), sessions);
                    }
                }
            }
            let dispatched_sessions: HashSet<String> = dispatched
                .iter()
                .map(|dispatch| dispatch.session_id.clone())
                .collect();
            crate::commission_sweep::plan_sweep(
                &home,
                standings,
                &history,
                now_secs,
                &live,
                &dispatched_sessions,
            )
        }
        None => crate::commission_sweep::SweepPlan::default(),
    };
    let mut sweep_listed = sweep_plan.listed;
    let mut sweep_dispatched: Vec<(crate::commission_sweep::CommissionRef, ReadoptDispatch)> =
        Vec::new();
    for (cref, candidate_session, resume) in sweep_plan.wakes {
        if draining_cut {
            sweep_listed.push((cref, "daemon began draining mid-pass".to_string()));
            continue;
        }
        if dispatched.len() + sweep_dispatched.len() >= READOPT_MAX_PER_BOOT {
            sweep_listed.push((
                cref,
                format!("per-boot readopt cap ({READOPT_MAX_PER_BOOT}) reached"),
            ));
            continue;
        }
        if let ControlMsg::ResumeSession {
            source, session_id, ..
        } = resume.as_ref()
        {
            if !dispatched_conversations.insert((source.clone(), session_id.clone())) {
                // An earlier dispatch this boot already resumes this
                // conversation — the commission rides that seat.
                eprintln!(
                    "[commission-sweep] {} covered by an earlier resume this boot",
                    short_id(&candidate_session)
                );
                continue;
            }
        }
        // Same stagger discipline as the mid-work loop above: sweep
        // wakes are the same continuation cold-start class, and a drain
        // that begins during the wait sends the remainder to the owner
        // lane — never spawned into a draining daemon.
        if (!dispatched.is_empty() || !sweep_dispatched.is_empty()) && !dispatch_spacing.is_zero() {
            tokio::time::sleep(dispatch_spacing).await;
            if handover.is_draining() {
                draining_cut = true;
                sweep_listed.push((cref, "daemon began draining mid-pass".to_string()));
                continue;
            }
        }
        eprintln!(
            "[commission-sweep] waking {} — open commission \u{201c}{}\u{201d} (occurrence {})",
            short_id(&candidate_session),
            cref.item_title,
            short_id(&cref.occurrence_id)
        );
        bus.send(AppEvent::ControlCommand(*resume));
        sweep_dispatched.push((
            cref,
            ReadoptDispatch {
                session_id: candidate_session,
                class: MidWorkClass::Agenda,
            },
        ));
    }
    // Dispatches are not outcomes: hold the summary until the resumes have
    // had the verify window to spawn, register, and stay up, then record
    // what actually happened to each. The sweep's wakes share the one
    // window — the pass sleeps once.
    let live_after = if dispatched.is_empty() && sweep_dispatched.is_empty() {
        None
    } else {
        tokio::time::sleep(READOPT_VERIFY_WINDOW).await;
        fetch_live_wrapper_ids_with_retry().await
    };
    let outcomes = if dispatched.is_empty() {
        VerifiedOutcomes::default()
    } else {
        let outcomes = verify_dispatches(&home, &dispatched, live_after.as_ref());
        for (id, _) in &outcomes.confirmed {
            eprintln!(
                "[readopt] confirmed {} alive after the verify window",
                short_id(id)
            );
        }
        for (id, reason) in &outcomes.died {
            eprintln!("[readopt] reclassifying {}: {reason}", short_id(id));
        }
        outcomes
    };
    // The sweep's dispatches verify through the same lineage walk; a
    // wake that died inside the window is reclassified into the owner
    // lane — never counted as woken.
    let mut sweep_woken: Vec<(crate::commission_sweep::CommissionRef, String)> = Vec::new();
    if !sweep_dispatched.is_empty() {
        let records: Vec<ReadoptDispatch> = sweep_dispatched
            .iter()
            .map(|(_, record)| record.clone())
            .collect();
        let sweep_outcomes = verify_dispatches(&home, &records, live_after.as_ref());
        let died: std::collections::HashMap<String, String> =
            sweep_outcomes.died.into_iter().collect();
        for (cref, record) in sweep_dispatched {
            match died.get(&record.session_id) {
                Some(reason) => {
                    eprintln!(
                        "[commission-sweep] reclassifying {}: {reason}",
                        short_id(&record.session_id)
                    );
                    sweep_listed.push((cref, reason.clone()));
                }
                None => sweep_woken.push((cref, record.session_id)),
            }
        }
    }
    // A session the sweep verified alive was not left dead after all —
    // the mid-work summary must not contradict the sweep's (the
    // concluded-tip refusal the commission lens then overrode).
    {
        let woken_sessions: std::collections::HashSet<&str> = sweep_woken
            .iter()
            .map(|(_, session)| session.as_str())
            .collect();
        left_dead.retain(|(session, _)| !woken_sessions.contains(session.as_str()));
    }
    // Safeguards terminals the ladder left down are LISTED durably as
    // needs-recast: the flag-time lane already parks live flags, so this
    // covers flags a dead daemon never surfaced and re-states the boot
    // fact that flagged mid-work sessions were deliberately not resumed.
    {
        let recast_entries: Vec<crate::safeguards_recast::RecastRef> = left_dead
            .iter()
            .filter(|(_, reason)| {
                reason.as_str() == crate::safeguards_recast::SAFEGUARDS_LEFT_DEAD_REASON
            })
            .map(|(session_id, _)| {
                let source =
                    crate::external_wrapper_index::conversation_for_wrapper(&home, session_id)
                        .map(|(source, _)| source)
                        .unwrap_or_else(|| "external".to_string());
                let reason = session_meta_for(&home, session_id)
                    .and_then(|meta| meta.safeguards_flag)
                    .map(|flag| flag.reason_preview)
                    .or_else(|| session_summary_outcome(&home, session_id))
                    .unwrap_or_else(|| "provider safeguards flagged the conversation".to_string());
                crate::safeguards_recast::RecastRef {
                    session_id: session_id.clone(),
                    source,
                    reason,
                    disposition: crate::safeguards_recast::RecastDisposition::SessionEnded,
                }
            })
            .collect();
        crate::safeguards_recast::report_boot_needs_recast(agenda.as_deref(), &recast_entries);
    }
    if let Some(notification) = summary_notification(
        handover.boot_id(),
        &outcomes.confirmed,
        &outcomes.died,
        &left_dead,
    ) {
        bus.send(notification);
    }
    crate::commission_sweep::report_sweep(
        &bus,
        agenda.as_deref(),
        handover.boot_id(),
        &sweep_woken,
        &sweep_listed,
    );
}

/// The live-wrapper snapshot, retried briefly: `live_wrapper_ids` is a
/// try-lock read (contention yields `None`), and the verify pass must not
/// reclassify every dispatch as dead because the registry was busy for
/// one probe. A persistent `None` stays `None` — the caller never
/// confirms on a guess.
async fn fetch_live_wrapper_ids_with_retry() -> Option<HashSet<String>> {
    for _ in 0..5 {
        if let Some(live) = crate::session_supervisor::published_live_session_registry()
            .and_then(|registry| registry.live_wrapper_ids())
        {
            return Some(live);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    None
}

/// Settle window between a predecessor-exit edge and the scoped scan:
/// [`scan_released_candidates`] keeps only sessions whose story froze
/// at-or-before the exit instant, and the settle lets any session a
/// live co-homed daemon is actively driving advance past that bound
/// first (activity granularity is seconds). The daemon branch passes
/// this; tests pass zero.
pub(crate) const RELEASED_SETTLE: std::time::Duration = std::time::Duration::from_secs(5);

/// The successor's half of spare-under-takeover (the drain-holdout
/// commission's post-drain readopt gap): sessions a draining
/// predecessor still holds are spared at this daemon's boot — on the
/// takeover topology the boot pass doesn't even enumerate, because the
/// successor is still a secondary at spawn instant — and RELEASED only
/// when the drainer's process exits, possibly hours later. Nothing
/// re-scanned at that moment, so released mid-work sessions sat
/// unadopted until the next daemon restart (the 2026-07-31 specimen).
///
/// The trigger is edge-INDEPENDENT by design: each probe (lease-poll
/// cadence) adjudicates, once per boot id, every co-homed presence
/// record whose boot is provably dead (`boot_id_is_live` false — the
/// per-boot lock is the liveness truth; the state JSON is display) and
/// whose last recorded state carries the drain lineage (`draining` — a
/// drainer killed mid-drain — or `exited`, the graceful drain
/// terminal). The frozen-story bound is the record file's mtime:
/// `mark_exited` rewrites the record at the exit instant, and a killed
/// drainer's last wait-set write approximates its death. (Requiring a
/// live-draining observation before the exit edge was the earlier
/// shape; it structurally missed drains shorter than a poll, crashed
/// drainers, and drainers that exited while this daemon was down or
/// still arming — the exact gap class this watch exists to close.)
///
/// An exit found while this daemon is not the holder stays pending —
/// adopting as a secondary would race the real holder's own pass — and
/// is consumed on the first probe where holdership holds. A draining
/// self ends the watch: drain is one-way, and a drainer never spawns
/// work.
pub(crate) async fn run_predecessor_exit_watch(
    home: PathBuf,
    bus: EventBus,
    handover: std::sync::Arc<HandoverRuntime>,
    enabled: bool,
    dispatch_spacing: std::time::Duration,
    settle: std::time::Duration,
) {
    if !enabled {
        // The boot pass already logged the disable — one line per boot.
        return;
    }
    let interval = crate::handover::lease_poll_interval();
    eprintln!(
        "[readopt] predecessor-exit watch armed (poll {}ms)",
        interval.as_millis()
    );
    let mut pending_exits: Vec<(String, u64)> = Vec::new();
    let mut adjudicated: HashSet<String> = HashSet::new();
    loop {
        tokio::time::sleep(interval).await;
        if handover.is_draining() {
            return;
        }
        let state_root = handover.state_root();
        for record in crate::handover::read_presence_records(state_root) {
            if record.boot_id == handover.boot_id()
                || adjudicated.contains(&record.boot_id)
                || pending_exits
                    .iter()
                    .any(|(boot, _)| *boot == record.boot_id)
                || !matches!(record.state.as_str(), "draining" | "exited")
                || crate::handover::boot_id_is_live(state_root, &record.boot_id)
            {
                continue;
            }
            // Dead, with drain lineage: the released set froze no later
            // than the record's last rewrite (the exit stamp).
            let record_path = state_root
                .join("daemons")
                .join(format!("{}.json", record.boot_id));
            let exit_secs = std::fs::metadata(&record_path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|age| age.as_secs())
                .unwrap_or_else(crate::session_activity::epoch_seconds);
            eprintln!(
                "[readopt] drained co-homed daemon {} is gone (last state {}) — \
                 adjudicating its released set",
                short_id(&record.boot_id),
                record.state
            );
            pending_exits.push((record.boot_id, exit_secs));
        }
        if pending_exits.is_empty() || !handover.is_holder() {
            continue;
        }
        for (boot_id, exit_secs) in std::mem::take(&mut pending_exits) {
            adjudicated.insert(boot_id.clone());
            if !settle.is_zero() {
                tokio::time::sleep(settle).await;
            }
            if handover.is_draining() {
                return;
            }
            let live: HashSet<String> =
                crate::session_supervisor::published_live_session_registry()
                    .and_then(|registry| registry.live_wrapper_ids())
                    .unwrap_or_default();
            run_released_readopt_pass(
                &home,
                &bus,
                &handover,
                dispatch_spacing,
                &boot_id,
                exit_secs,
                &live,
            )
            .await;
        }
    }
}

/// One scoped readopt pass over the set a dead draining predecessor
/// released: the store's mid-work sessions whose story froze
/// at-or-before the exit instant, minus everything live on THIS daemon.
/// The rails are the boot pass's, through the same shared functions —
/// `midwork_class` (the one durable vocabulary), `decide_candidate`
/// (Resume-not-Revive, owner-stop tombstones, staleness, live-tip
/// refusals), the per-pass cap, one-resume-per-conversation dedupe, the
/// dispatch stagger with the drain-mid-pass cut, and
/// dispatches-are-not-outcomes verification. The summary names the
/// predecessor so the owner can tell a handover pickup from crash
/// recovery.
async fn run_released_readopt_pass(
    home: &Path,
    bus: &EventBus,
    handover: &HandoverRuntime,
    dispatch_spacing: std::time::Duration,
    predecessor_boot_id: &str,
    released_before_secs: u64,
    live: &HashSet<String>,
) {
    // Honesty precedes recovery, same as the boot pass: the exited
    // predecessor's backend processes took their background children
    // with them, and a released parked-only session never becomes a
    // candidate below.
    mark_dead_wake_sources(
        home,
        live,
        |activity_secs| activity_secs <= released_before_secs,
        bus,
    );
    let candidates = scan_released_candidates(home, released_before_secs, live);
    if candidates.is_empty() {
        eprintln!(
            "[readopt] draining daemon {} exited — nothing released mid-work",
            short_id(predecessor_boot_id)
        );
        return;
    }
    let now_secs = crate::session_activity::epoch_seconds();
    let mut dispatched: Vec<ReadoptDispatch> = Vec::new();
    let mut dispatched_conversations: HashSet<(String, String)> = HashSet::new();
    let mut left_dead: Vec<(String, String)> = Vec::new();
    let mut draining_cut = false;
    for candidate in candidates {
        if draining_cut {
            left_dead.push((
                candidate.session_id,
                "daemon began draining mid-pass".to_string(),
            ));
            continue;
        }
        if dispatched.len() >= READOPT_MAX_PER_BOOT {
            left_dead.push((
                candidate.session_id,
                format!("per-pass readopt cap ({READOPT_MAX_PER_BOOT}) reached"),
            ));
            continue;
        }
        match decide_candidate(home, &candidate, now_secs, live) {
            ReadoptDecision::Readopt(resume) => {
                if let ControlMsg::ResumeSession {
                    source, session_id, ..
                } = resume.as_ref()
                {
                    if !dispatched_conversations.insert((source.clone(), session_id.clone())) {
                        let reason =
                            "already continued — its lineage's resume was dispatched this pass"
                                .to_string();
                        eprintln!(
                            "[readopt] leaving {} dead: {reason}",
                            short_id(&candidate.session_id)
                        );
                        left_dead.push((candidate.session_id, reason));
                        continue;
                    }
                }
                // Same stagger discipline as the boot pass: continuation
                // cold-starts land one at a time, and a drain that began
                // during the wait cuts the pass honestly.
                if !dispatched.is_empty() && !dispatch_spacing.is_zero() {
                    tokio::time::sleep(dispatch_spacing).await;
                    if handover.is_draining() {
                        draining_cut = true;
                        left_dead.push((
                            candidate.session_id,
                            "daemon began draining mid-pass".to_string(),
                        ));
                        continue;
                    }
                }
                eprintln!(
                    "[readopt] resuming {} ({}) — released when draining daemon {} exited",
                    short_id(&candidate.session_id),
                    candidate.class.label(),
                    short_id(predecessor_boot_id)
                );
                bus.send(AppEvent::ControlCommand(*resume));
                dispatched.push(ReadoptDispatch {
                    session_id: candidate.session_id,
                    class: candidate.class,
                });
            }
            ReadoptDecision::LeftDead(reason) => {
                eprintln!(
                    "[readopt] leaving {} dead: {reason}",
                    short_id(&candidate.session_id)
                );
                left_dead.push((candidate.session_id, reason));
            }
        }
    }
    // Dispatches are not outcomes — the same verify window and honest
    // reclassification as the boot pass.
    let live_after = if dispatched.is_empty() {
        None
    } else {
        tokio::time::sleep(READOPT_VERIFY_WINDOW).await;
        fetch_live_wrapper_ids_with_retry().await
    };
    let outcomes = if dispatched.is_empty() {
        VerifiedOutcomes::default()
    } else {
        let outcomes = verify_dispatches(home, &dispatched, live_after.as_ref());
        for (id, _) in &outcomes.confirmed {
            eprintln!(
                "[readopt] confirmed {} alive after the verify window",
                short_id(id)
            );
        }
        for (id, reason) in &outcomes.died {
            eprintln!("[readopt] reclassifying {}: {reason}", short_id(id));
        }
        outcomes
    };
    if let Some(notification) = released_summary_notification(
        predecessor_boot_id,
        &outcomes.confirmed,
        &outcomes.died,
        &left_dead,
    ) {
        bus.send(notification);
    }
}

/// The released-set summary: [`summary_notification`]'s body with the
/// handover provenance — keyed per predecessor boot so repeats never
/// stack, titled as a pickup after a predecessor's exit rather than
/// crash recovery (the owner should know which story happened).
pub(crate) fn released_summary_notification(
    predecessor_boot_id: &str,
    confirmed: &[(String, MidWorkClass)],
    died: &[(String, String)],
    left_dead: &[(String, String)],
) -> Option<AppEvent> {
    let base = summary_notification(predecessor_boot_id, confirmed, died, left_dead)?;
    let AppEvent::UserNotification {
        text, urgency, ts, ..
    } = base
    else {
        return None;
    };
    let mut title = format!(
        "Draining daemon exited: {} released session(s) readopted",
        confirmed.len()
    );
    if !died.is_empty() {
        title.push_str(&format!(", {} resume(s) died", died.len()));
    }
    title.push_str(&format!(", {} left dead", left_dead.len()));
    Some(AppEvent::UserNotification {
        session_id: None,
        id: format!("released-readopt-{predecessor_boot_id}"),
        title: Some(title),
        text,
        urgency,
        ts,
    })
}
