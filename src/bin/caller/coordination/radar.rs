//! Collision radar — the detection half (Track C, C2; ruled §2.1/§2.7).
//!
//! A periodic daemon task maintains per-space radar state from three
//! zero-LLM inputs — detection is deterministic and never waits on a
//! model (§2.1, binding):
//!
//! - **declared working sets**: the bus `sessions/` scan (rule-5
//!   liveness posture, under the §1.6 whole-space read budget). A
//!   stale declaration (mtime > 45 min) is *marked* in presence and no
//!   longer trusted as proof of a live session, but its dirty set
//!   still participates in overlap as `declared` evidence — a claimed
//!   working set outlives a missed heartbeat (C2 brief, pinned);
//! - **observed dirty sets**: `git status` over the sessions the
//!   daemon actually supervises — the published `GitVitalsTargets`
//!   registry — reusing the vitals prober machinery verbatim
//!   ([`GIT_STATUS_ARGS`], [`parse_status_v2`], the 10 s [`run_git`]
//!   anti-wedge ceiling, per-toplevel caching). Sessions are seen by
//!   git-scan detection whether or not they declared (§2.8);
//! - **open-PR file sets**: `gh pr list --json number,files`, cached
//!   at least [`PR_CACHE_MIN_MS`] per space and degraded silently when
//!   `gh` is absent or fails (§2.1). Never invoked by unit tests —
//!   the pure computation takes injected sets.
//!
//! Severity per §2.7: **ALERT** is a path dirty in two working sets
//! (declared∪observed × declared∪observed, cross-session) or in one
//! live set ∩ an open PR's files; everything else — presence, stale
//! peers, unread messages, invalid counts — is ambient. Snapshots are
//! plain serializable values computed by a pure function over injected
//! inputs (hermetic tests) and published per space like the
//! `publish_git_vitals_targets` precedent; `render.rs` turns one
//! snapshot into one session's §2.2 block, and the daemon writes
//! deduplicated radar notes to flagged parties (§2.8, `messages.rs`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use super::declarations::{self, SessionDeclaration};
use super::lifecycle::writer_id_for_session;
use super::messages::{self, MessageMeta, MessageSpace, RadarNoteInput};
use super::scan::{self, ReadBudget};
use super::{sanitize_key, CoordinationError, MAX_SCAN_ENTRIES};
use crate::session_vitals::{
    parse_status_v2, run_git, GitStatusLedger, GitVitalsTargets, GIT_PROBE_TIMEOUT, GIT_STATUS_ARGS,
};

/// Detection cadence. The protocol names no radar cadence, so the task
/// rides the same tick as the vitals producer whose git machinery it
/// reuses (`session_vitals::PROBE_INTERVAL`) — a local ref read per
/// distinct checkout plus two bounded directory scans per space.
pub(crate) const RADAR_TICK: std::time::Duration = std::time::Duration::from_secs(5);
/// Backed-off fallback tick when no live supervised sessions are active:
/// disk spaces and messages still refresh periodically, while any new
/// session wakes the radar immediately via `status_feed.changed()`.
pub(crate) const RADAR_IDLE_TICK: std::time::Duration = std::time::Duration::from_secs(30);
/// Minimum age before a directory/file mtime is treated as settled for
/// cache hits (protects coarse 1-second timestamp filesystems against
/// same-tick writes).
const DIR_STAMP_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);
/// §1.6: whole-space read budget per radar pass — 512 files / 8 MiB,
/// shared across both liveness kinds of one space.
pub(crate) const RADAR_PASS_FILE_BUDGET: usize = 512;
pub(crate) const RADAR_PASS_BYTE_BUDGET: u64 = 8 * 1024 * 1024;
/// §2.1: open-PR file sets are cached at least this long (failures
/// included, so a broken `gh` is retried at the same gentle pace).
pub(crate) const PR_CACHE_MIN_MS: u64 = 5 * 60 * 1000;
/// Open PRs / files-per-PR accepted from `gh` (defensive parse bound).
const MAX_PRS: usize = 64;
const MAX_PR_FILES: usize = 1024;

/// One session's presence in a space, from its declaration.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RadarSessionPresence {
    pub writer_id: String,
    pub backend: Option<String>,
    pub stale: bool,
}

/// ALERT: `path` is in both `a`'s and `b`'s working set (`a < b`,
/// cross-session). `declared`/`git` say which evidence kinds back the
/// overlap across the two sides.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RadarPairOverlap {
    pub path: String,
    pub a: String,
    pub b: String,
    pub declared: bool,
    pub git: bool,
}

/// ALERT: `path` is in `writer`'s working set and in open PR `pr`'s
/// file set.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RadarPrOverlap {
    pub path: String,
    pub writer: String,
    pub pr: u32,
}

/// Existence-only message metadata (writer + id + recipient — NEVER
/// body text; §9 verbatim).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RadarMessageMeta {
    pub writer: String,
    pub id: String,
    pub to: Option<String>,
}

/// One space's radar state: a plain value the renderer and the
/// delivery lanes read. Every collection is sorted — identical inputs
/// produce an identical (byte-identical once rendered) snapshot.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub(crate) struct SpaceRadarSnapshot {
    pub space_key: String,
    /// When the radar computed this snapshot. Never rendered (the
    /// block must hash identically across quiet ticks) — freshness
    /// metadata for diagnostics/dashboard lanes.
    pub computed_ms: u64,
    pub sessions: Vec<RadarSessionPresence>,
    pub pair_overlaps: Vec<RadarPairOverlap>,
    pub pr_overlaps: Vec<RadarPrOverlap>,
    pub messages: Vec<RadarMessageMeta>,
    /// Entries ignored loudly across the pass: scan rejections (§1.7
    /// rule-5 counts, read-budget drops) plus every token that failed
    /// its §2.3 grammar during computation.
    pub invalid: u64,
}

impl SpaceRadarSnapshot {
    /// Content equality ignoring `computed_ms`, so quiet ticks don't
    /// replace unchanged snapshots under the state write lock.
    fn state_eq(&self, other: &Self) -> bool {
        self.space_key == other.space_key
            && self.sessions == other.sessions
            && self.pair_overlaps == other.pair_overlaps
            && self.pr_overlaps == other.pr_overlaps
            && self.messages == other.messages
            && self.invalid == other.invalid
    }
}

/// One supervised session's observed git-dirty set (toplevel-relative
/// paths, raw — the computation validates the grammar).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedSet {
    pub writer_id: String,
    pub paths: BTreeSet<String>,
}

/// One open PR's changed-file set (raw paths from `gh`; validated at
/// computation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrFileSet {
    pub number: u32,
    pub paths: BTreeSet<String>,
}

/// Injected inputs for one space's computation — everything the pure
/// function needs, nothing read from the environment.
pub(crate) struct RadarSpaceInputs<'a> {
    pub space_key: &'a str,
    pub declarations: &'a [SessionDeclaration],
    pub observed: &'a [ObservedSet],
    pub messages: &'a [MessageMeta],
    pub pr_files: &'a [PrFileSet],
    /// Named rejections the scans already counted (rule-5 liveness
    /// amendment) — folded into the snapshot's `invalid` total.
    pub scan_invalid: usize,
}

/// The §2.7 overlap computation, pure and deterministic: working set =
/// declared ∪ observed per writer; a path in two writers' sets is a
/// pair ALERT; a path in one writer's set ∩ an open PR's files is a PR
/// ALERT. Tokens outside their §2.3 grammar never enter a set — they
/// are counted into `invalid` (loud, never silent).
pub(crate) fn compute_space_snapshot(
    inputs: &RadarSpaceInputs<'_>,
    now_ms: u64,
) -> SpaceRadarSnapshot {
    let mut invalid = inputs.scan_invalid as u64;

    // Presence: declarations only (a registry-only session has no bus
    // presence to describe; its overlaps still name it below).
    let mut sessions: Vec<RadarSessionPresence> = inputs
        .declarations
        .iter()
        .map(|d| RadarSessionPresence {
            writer_id: d.id.clone(),
            backend: d.backend.clone(),
            stale: d.stale,
        })
        .collect();
    sessions.sort_by(|x, y| x.writer_id.cmp(&y.writer_id));
    invalid += inputs
        .declarations
        .iter()
        .map(|d| d.dirty_dropped as u64)
        .sum::<u64>();

    // Working sets: declared ∪ observed per writer, grammar-gated.
    #[derive(Default)]
    struct Sets {
        declared: BTreeSet<String>,
        git: BTreeSet<String>,
    }
    let mut sets: BTreeMap<String, Sets> = BTreeMap::new();
    for d in inputs.declarations {
        let entry = sets.entry(d.id.clone()).or_default();
        for p in &d.dirty {
            if scan::valid_rel_path(p) {
                entry.declared.insert(p.clone());
            } else {
                invalid += 1;
            }
        }
    }
    for o in inputs.observed {
        if o.writer_id.is_empty() || sanitize_key(&o.writer_id) != o.writer_id {
            invalid += 1;
            continue;
        }
        let entry = sets.entry(o.writer_id.clone()).or_default();
        for raw in &o.paths {
            // git spends one line on a whole untracked directory
            // (`dir/`); normalize the trailing slash before the
            // grammar gate.
            let p = raw.trim_end_matches('/');
            if scan::valid_rel_path(p) {
                entry.git.insert(p.to_string());
            } else {
                invalid += 1;
            }
        }
    }
    let alls: BTreeMap<&str, BTreeSet<&str>> = sets
        .iter()
        .map(|(w, s)| {
            let all: BTreeSet<&str> = s
                .declared
                .iter()
                .map(String::as_str)
                .chain(s.git.iter().map(String::as_str))
                .collect();
            (w.as_str(), all)
        })
        .collect();
    let writers: Vec<&str> = alls.keys().copied().collect();

    // Pair overlaps (cross-session — a session is never in conflict
    // with itself).
    let mut pair_overlaps = Vec::new();
    for i in 0..writers.len() {
        for j in i + 1..writers.len() {
            let (wa, wb) = (writers[i], writers[j]);
            for path in alls[wa].intersection(&alls[wb]) {
                let declared =
                    sets[wa].declared.contains(*path) || sets[wb].declared.contains(*path);
                let git = sets[wa].git.contains(*path) || sets[wb].git.contains(*path);
                pair_overlaps.push(RadarPairOverlap {
                    path: (*path).to_string(),
                    a: wa.to_string(),
                    b: wb.to_string(),
                    declared,
                    git,
                });
            }
        }
    }
    pair_overlaps.sort_by(|x, y| (&x.path, &x.a, &x.b).cmp(&(&y.path, &y.a, &y.b)));

    // PR overlaps: one live set ∩ an open PR's files.
    let mut pr_sets: Vec<(u32, BTreeSet<&str>)> = Vec::new();
    for pr in inputs.pr_files {
        let mut valid_paths = BTreeSet::new();
        for p in &pr.paths {
            if scan::valid_rel_path(p) {
                valid_paths.insert(p.as_str());
            } else {
                invalid += 1;
            }
        }
        pr_sets.push((pr.number, valid_paths));
    }
    pr_sets.sort_by_key(|(n, _)| *n);
    let mut pr_overlaps = Vec::new();
    for (writer, all) in &alls {
        for (number, paths) in &pr_sets {
            for path in all.intersection(paths) {
                pr_overlaps.push(RadarPrOverlap {
                    path: (*path).to_string(),
                    writer: writer.to_string(),
                    pr: *number,
                });
            }
        }
    }
    pr_overlaps.sort_by(|x, y| (&x.path, &x.writer, x.pr).cmp(&(&y.path, &y.writer, y.pr)));

    // Messages: existence-only, live entries only (expiry is advisory
    // until GC, but the radar stops surfacing an expired note).
    let mut messages: Vec<RadarMessageMeta> = inputs
        .messages
        .iter()
        .filter(|m| !m.expired)
        .map(|m| RadarMessageMeta {
            writer: m.writer.clone(),
            id: m.id.clone(),
            to: m.to.clone(),
        })
        .collect();
    messages.sort_by(|x, y| (&x.writer, &x.id).cmp(&(&y.writer, &y.id)));

    SpaceRadarSnapshot {
        space_key: inputs.space_key.to_string(),
        computed_ms: now_ms,
        sessions,
        pair_overlaps,
        pr_overlaps,
        messages,
        invalid,
    }
}

/// One space's bus read for a radar pass: both liveness kinds under
/// one §1.6 whole-space budget, rejections counted (rule 5). Missing
/// kind directories are an empty space, never an error; scan-bound
/// overflow and real I/O trouble stay errors the caller surfaces.
#[derive(Clone)]
pub(crate) struct SpaceBusRead {
    pub declarations: Vec<SessionDeclaration>,
    pub messages: Vec<MessageMeta>,
    pub scan_invalid: usize,
}

pub(crate) fn read_space_bus(
    space_dir: &Path,
    now_ms: u64,
) -> Result<SpaceBusRead, CoordinationError> {
    let mut budget = ReadBudget::new(RADAR_PASS_FILE_BUDGET, RADAR_PASS_BYTE_BUDGET);
    let decls = declarations::scan_dir_budgeted(&space_dir.join("sessions"), now_ms, &mut budget)?;
    let msgs = messages::scan_meta_dir_budgeted(&space_dir.join("messages"), now_ms, &mut budget)?;
    Ok(SpaceBusRead {
        scan_invalid: decls.rejected.len() + msgs.rejected.len(),
        declarations: decls.entries,
        messages: msgs.entries,
    })
}

/// Write the deduplicated radar notes for a snapshot's ALERT overlaps
/// (§2.8): one note per distinct overlap set per flagged pair, to each
/// flagged party, under the reserved daemon writer dir. Dedup and the
/// per-recipient cooldown live in [`MessageSpace::write_radar_note`];
/// this groups overlaps into per-pair path sets. Returns the trouble
/// (if any) for the caller's throttled log — a full bus is loud, not
/// fatal.
pub(crate) fn write_space_radar_notes(
    space_dir: &Path,
    space_key: &str,
    snapshot: &SpaceRadarSnapshot,
) -> Vec<String> {
    if snapshot.pair_overlaps.is_empty() && snapshot.pr_overlaps.is_empty() {
        return Vec::new();
    }
    let mut errors = Vec::new();
    let space = match MessageSpace::open(space_dir, space_key) {
        Ok(space) => space,
        Err(e) => return vec![e.to_string()],
    };

    // Pair notes: group per (a, b) into one path set + source union.
    let mut pairs: BTreeMap<(&str, &str), (BTreeSet<&str>, bool, bool)> = BTreeMap::new();
    for o in &snapshot.pair_overlaps {
        let entry = pairs.entry((o.a.as_str(), o.b.as_str())).or_default();
        entry.0.insert(o.path.as_str());
        entry.1 |= o.declared;
        entry.2 |= o.git;
    }
    for ((a, b), (paths, declared, git)) in &pairs {
        let paths: Vec<String> = paths.iter().map(|p| (*p).to_string()).collect();
        for recipient in [a, b] {
            let result = space.write_radar_note(&RadarNoteInput {
                to: recipient,
                parties: &[a, b],
                declared: *declared,
                git: *git,
                pr: None,
                paths: &paths,
                ttl_s: None,
            });
            if let Err(e) = result {
                let at_capacity = matches!(e, CoordinationError::CapacityReached(_));
                errors.push(e.to_string());
                if at_capacity {
                    return errors;
                }
            }
        }
    }

    // PR notes: group per (writer, pr).
    let mut prs: BTreeMap<(&str, u32), BTreeSet<&str>> = BTreeMap::new();
    for o in &snapshot.pr_overlaps {
        prs.entry((o.writer.as_str(), o.pr))
            .or_default()
            .insert(o.path.as_str());
    }
    for ((writer, pr), paths) in &prs {
        let paths: Vec<String> = paths.iter().map(|p| (*p).to_string()).collect();
        let result = space.write_radar_note(&RadarNoteInput {
            to: writer,
            parties: &[writer],
            declared: false,
            git: false,
            pr: Some(*pr),
            paths: &paths,
            ttl_s: None,
        });
        if let Err(e) = result {
            let at_capacity = matches!(e, CoordinationError::CapacityReached(_));
            errors.push(e.to_string());
            if at_capacity {
                return errors;
            }
        }
    }
    errors
}

/// The published per-space radar state (`publish_git_vitals_targets`
/// precedent): the daemon task is the single writer; the injection
/// seam and delivery lanes read.
#[derive(Clone, Default)]
pub(crate) struct RadarState {
    spaces: Arc<RwLock<HashMap<String, Arc<SpaceRadarSnapshot>>>>,
}

impl RadarState {
    /// Publish `snapshot` when the space is new or its radar state
    /// actually changed (ignoring `computed_ms`), avoiding pointless
    /// write-lock churn and `Arc` allocations on quiet ticks.
    pub(crate) fn publish_space(&self, snapshot: SpaceRadarSnapshot) {
        {
            let spaces = self.spaces.read().expect("radar state lock");
            if let Some(existing) = spaces.get(&snapshot.space_key) {
                if existing.state_eq(&snapshot) {
                    return;
                }
            }
        }
        self.spaces
            .write()
            .expect("radar state lock")
            .insert(snapshot.space_key.clone(), Arc::new(snapshot));
    }

    /// Drop spaces that stopped existing (dir GC'd, no supervised
    /// members left) so stale overlap state cannot outlive its space.
    pub(crate) fn retain_spaces(&self, live: &HashSet<String>) {
        let needs_prune = {
            let spaces = self.spaces.read().expect("radar state lock");
            spaces.keys().any(|key| !live.contains(key))
        };
        if needs_prune {
            self.spaces
                .write()
                .expect("radar state lock")
                .retain(|key, _| live.contains(key));
        }
    }

    /// One space's latest snapshot — the injection seam's read
    /// (`render::render_block` consumes it per session).
    pub(crate) fn space(&self, space_key: &str) -> Option<Arc<SpaceRadarSnapshot>> {
        self.spaces
            .read()
            .expect("radar state lock")
            .get(space_key)
            .cloned()
    }

    /// Delivery-lane read (§2.8): the snapshot of the space whose ALERT
    /// overlaps name this writer. A session lives in exactly one space,
    /// so the first hit wins (iteration over the handful of live
    /// spaces); `None` means nothing is alerting on this writer
    /// anywhere — the external steer lane's cheap no-op.
    pub(crate) fn space_with_alerts_for(&self, writer_id: &str) -> Option<Arc<SpaceRadarSnapshot>> {
        self.spaces
            .read()
            .expect("radar state lock")
            .values()
            .find(|snapshot| session_has_alerts(snapshot, writer_id))
            .cloned()
    }
}

/// Whether any ALERT overlap in the snapshot names this writer — the
/// raise/resolve predicate for the §2.8 rail-badge flag and the
/// external lane's "anything to say at all" gate. Ambient content
/// (presence, messages, invalid counts) is invisible here by
/// construction.
pub(crate) fn session_has_alerts(snapshot: &SpaceRadarSnapshot, writer_id: &str) -> bool {
    snapshot
        .pair_overlaps
        .iter()
        .any(|o| o.a == writer_id || o.b == writer_id)
        || snapshot.pr_overlaps.iter().any(|o| o.writer == writer_id)
}

/// One §2.8 rail-badge transition to broadcast as
/// [`crate::event::AppEvent::CoordinationRadar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RadarFlagTransition {
    pub session_id: String,
    /// The flag's stable identity: the session's space key at raise
    /// time, so a resolve always retracts the raise it pairs with.
    pub id: String,
    pub state: crate::types::CoordinationRadarState,
}

/// Raise/resolve bookkeeping for the §2.8 rail badge: one retractable
/// flag per supervised session, raised while any ALERT overlap names
/// the session, resolved when none does — including when the session
/// disappears from the tick (ended, registry pruned, space GC'd), so a
/// gone session can never hold a raised flag. A pure state machine the
/// task feeds full-tick observations; it returns the transitions to
/// broadcast (raise once, resolve once — no re-raise chatter while a
/// flag stays up).
#[derive(Default)]
pub(crate) struct RadarFlagTracker {
    /// session id → flag id of the outstanding raise.
    raised: HashMap<String, String>,
}

impl RadarFlagTracker {
    /// Fold one tick's complete observation set — every supervised
    /// session the radar saw, with its space key and whether that
    /// space's snapshot names it in an ALERT — and return the
    /// transitions. A session moving spaces mid-raise resolves the old
    /// flag before raising the new one (ids must pair exactly).
    pub(crate) fn observe_tick(
        &mut self,
        observed: &[(String, String, bool)],
    ) -> Vec<RadarFlagTransition> {
        use crate::types::CoordinationRadarState as State;
        let mut transitions = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for (session_id, space_key, alerted) in observed {
            seen.insert(session_id.as_str());
            let outstanding = self.raised.get(session_id).cloned();
            match (outstanding, alerted) {
                (None, true) => {
                    self.raised.insert(session_id.clone(), space_key.clone());
                    transitions.push(RadarFlagTransition {
                        session_id: session_id.clone(),
                        id: space_key.clone(),
                        state: State::Raised,
                    });
                }
                (Some(id), false) => {
                    self.raised.remove(session_id);
                    transitions.push(RadarFlagTransition {
                        session_id: session_id.clone(),
                        id,
                        state: State::Resolved,
                    });
                }
                (Some(id), true) if id != *space_key => {
                    self.raised.insert(session_id.clone(), space_key.clone());
                    transitions.push(RadarFlagTransition {
                        session_id: session_id.clone(),
                        id,
                        state: State::Resolved,
                    });
                    transitions.push(RadarFlagTransition {
                        session_id: session_id.clone(),
                        id: space_key.clone(),
                        state: State::Raised,
                    });
                }
                _ => {}
            }
        }
        // Sessions that vanished from the tick resolve, in stable order.
        let mut gone: Vec<(String, String)> = self
            .raised
            .iter()
            .filter(|(session_id, _)| !seen.contains(session_id.as_str()))
            .map(|(session_id, id)| (session_id.clone(), id.clone()))
            .collect();
        gone.sort();
        for (session_id, id) in gone {
            self.raised.remove(&session_id);
            transitions.push(RadarFlagTransition {
                session_id,
                id,
                state: State::Resolved,
            });
        }
        transitions
    }
}

/// §2.8: the external ALERT steer lane's cooldown window — at most one
/// steer per recipient session per window, regardless of overlap set.
pub(crate) const EXTERNAL_STEER_COOLDOWN_MS: u64 = 10 * 60 * 1000;
/// Delivered-set entries kept per session / sessions kept in the ledger
/// before the cheap clear (the radar task's own cache-cap shape). A
/// clear's worst case is one repeat steer per pair, still cooldown-paced.
const STEER_LEDGER_MAX_SETS: usize = 256;
const STEER_LEDGER_MAX_SESSIONS: usize = 512;

#[derive(Default)]
struct SessionSteerLedger {
    last_steer_ms: u64,
    delivered_sets: HashSet<u64>,
}

/// Spam discipline for the external ALERT steer lane (§2.8), mirroring
/// the radar-note lane's two layers (`messages::write_radar_note`):
/// one steer per **distinct overlap set** per session pair —
/// `set_hash` is the steer's canonical set identity from
/// [`super::render::render_alert_steers`] — plus at most one steer per
/// recipient session per [`EXTERNAL_STEER_COOLDOWN_MS`] regardless of
/// set. A cooldown-suppressed set stays unrecorded, so the periodic
/// consult retries it once the window clears (the note lane's
/// tick-retry shape — deferred, not dropped). Daemon-side state beside
/// the radar task's published snapshots (the ruled altitude); ambient
/// content never reaches this ledger because only ALERT steers carry a
/// set hash at all.
#[derive(Default)]
pub(crate) struct ExternalSteerLedger {
    sessions: std::sync::Mutex<HashMap<String, SessionSteerLedger>>,
}

impl ExternalSteerLedger {
    /// True ADMITS the steer now and records it (set marked delivered,
    /// cooldown restarted) — the caller must then deliver it, mid-turn
    /// via `steer_turn` or queued as the between-turns
    /// `ContextInjection` fallback. False: this exact set was already
    /// delivered, or the session's cooldown is still running.
    pub(crate) fn admit(&self, session_id: &str, set_hash: u64, now_ms: u64) -> bool {
        let mut sessions = self.sessions.lock().expect("steer ledger lock");
        if sessions.len() >= STEER_LEDGER_MAX_SESSIONS && !sessions.contains_key(session_id) {
            sessions.clear();
        }
        let entry = sessions.entry(session_id.to_string()).or_default();
        if entry.delivered_sets.contains(&set_hash) {
            return false;
        }
        if entry.last_steer_ms != 0
            && now_ms.saturating_sub(entry.last_steer_ms) < EXTERNAL_STEER_COOLDOWN_MS
        {
            return false; // cooling down; the set stays unrecorded and retries later
        }
        if entry.delivered_sets.len() >= STEER_LEDGER_MAX_SETS {
            entry.delivered_sets.clear();
        }
        entry.delivered_sets.insert(set_hash);
        entry.last_steer_ms = now_ms;
        true
    }
}

/// The daemon's steer-cooldown ledger (process-wide like the published
/// radar state: both external drain halves — mid-turn and idle — must
/// share one view of what was already delivered).
static EXTERNAL_STEER_LEDGER: OnceLock<ExternalSteerLedger> = OnceLock::new();

pub(crate) fn external_steer_ledger() -> &'static ExternalSteerLedger {
    EXTERNAL_STEER_LEDGER.get_or_init(ExternalSteerLedger::default)
}

/// The daemon's live radar state, published once at startup. Tests
/// never publish — seams take a [`RadarState`] or a snapshot directly.
static PUBLISHED_RADAR_STATE: OnceLock<RadarState> = OnceLock::new();

pub(crate) fn publish_radar_state(state: &RadarState) {
    let _ = PUBLISHED_RADAR_STATE.set(state.clone());
}

/// The published state, when a daemon startup path wired one — where
/// the native injection seam reads each session's space snapshot from
/// (`agent_loop`), and the external ALERT steer lane its alert view
/// (`external_supervision`). `None` in every non-daemon shape, which is
/// exactly the ruled degrade-to-no-op.
pub(crate) fn published_radar_state() -> Option<&'static RadarState> {
    PUBLISHED_RADAR_STATE.get()
}

/// Parse `gh pr list --json number,files` output into file sets. Pure
/// (unit-tested on fixtures); bounds are defensive parse caps, and the
/// path grammar is enforced later at computation.
pub(crate) fn parse_pr_list_json(bytes: &[u8]) -> Option<Vec<PrFileSet>> {
    #[derive(serde::Deserialize)]
    struct GhFile {
        path: String,
    }
    #[derive(serde::Deserialize)]
    struct GhPr {
        number: u32,
        #[serde(default)]
        files: Vec<GhFile>,
    }
    let prs: Vec<GhPr> = serde_json::from_slice(bytes).ok()?;
    let mut sets: Vec<PrFileSet> = prs
        .into_iter()
        .take(MAX_PRS)
        .map(|pr| PrFileSet {
            number: pr.number,
            paths: pr
                .files
                .into_iter()
                .take(MAX_PR_FILES)
                .map(|f| f.path)
                .collect(),
        })
        .collect();
    sets.sort_by_key(|s| s.number);
    Some(sets)
}

/// Observed dirty sets for one space's supervised members, one
/// `git status` per distinct checkout toplevel (the vitals prober's
/// dedup shape). The producer's per-tick [`GitStatusLedger`] is
/// consulted first — a checkout the vitals prober already statused
/// this tick costs no second spawn (and a ledger-recorded status
/// FAILURE contributes no observed set, exactly like a failed own
/// spawn); only members the ledger doesn't cover fall back to this
/// function's own subprocesses. A member outside any checkout, or a
/// wedged/failed git, simply contributes no observed set —
/// declarations still cover it.
async fn collect_observed(
    git_program: &std::ffi::OsStr,
    members: &[(String, PathBuf)],
    toplevel_cache: &mut HashMap<PathBuf, PathBuf>,
    ledger: &GitStatusLedger,
) -> Vec<ObservedSet> {
    let mut status_by_toplevel: HashMap<PathBuf, Option<BTreeSet<String>>> = HashMap::new();
    let mut merged: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (writer_id, root) in members {
        let toplevel = match ledger.toplevel_by_cwd.get(root).or_else(|| {
            // Fall back to our own cache only past the ledger — the
            // producer's resolution is this tick's truth.
            toplevel_cache.get(root)
        }) {
            Some(cached) => {
                let top = cached.clone();
                if toplevel_cache.len() > 256 {
                    toplevel_cache.clear(); // vitals prober's cheap cap
                }
                toplevel_cache.insert(root.clone(), top.clone());
                top
            }
            None => {
                let out = run_git(
                    git_program,
                    GIT_PROBE_TIMEOUT,
                    root,
                    &["rev-parse", "--show-toplevel"],
                )
                .await;
                let Some(out) = out.filter(|o| o.status.success()) else {
                    continue; // not a checkout (or git trouble): no observed set
                };
                let top = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim().to_string());
                if top.as_os_str().is_empty() {
                    continue;
                }
                if toplevel_cache.len() > 256 {
                    toplevel_cache.clear(); // vitals prober's cheap cap
                }
                toplevel_cache.insert(root.clone(), top.clone());
                top
            }
        };
        let dirty = match ledger.dirty_by_toplevel.get(&toplevel) {
            // The producer already statused this checkout this tick —
            // same arguments, same parser; no second spawn.
            Some(from_ledger) => from_ledger.clone(),
            None => match status_by_toplevel.get(&toplevel) {
                Some(cached) => cached.clone(),
                None => {
                    let out =
                        run_git(git_program, GIT_PROBE_TIMEOUT, &toplevel, &GIT_STATUS_ARGS).await;
                    let dirty = out.filter(|o| o.status.success()).map(|o| {
                        parse_status_v2(&String::from_utf8_lossy(&o.stdout))
                            .entries
                            .into_iter()
                            .map(|e| e.path)
                            .collect::<BTreeSet<String>>()
                    });
                    if dirty.is_none() {
                        // The cached toplevel may be stale (checkout gone):
                        // drop it so the next tick re-resolves.
                        toplevel_cache.remove(root);
                    }
                    status_by_toplevel.insert(toplevel.clone(), dirty.clone());
                    dirty
                }
            },
        };
        if let Some(paths) = dirty {
            merged.entry(writer_id.clone()).or_default().extend(paths);
        }
    }
    merged
        .into_iter()
        .map(|(writer_id, paths)| ObservedSet { writer_id, paths })
        .collect()
}

/// `gh` under the same anti-wedge guards as [`run_git`] (kill_on_drop
/// + timeout); `None` on any trouble — the caller degrades silently.
async fn run_gh(cwd: &Path, args: &[&str]) -> Option<std::process::Output> {
    let output = tokio::process::Command::new("gh")
        .current_dir(cwd)
        .args(args)
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(GIT_PROBE_TIMEOUT, output)
        .await
        .ok()?
        .ok()
}

struct PrCacheEntry {
    fetched_ms: u64,
    sets: Arc<Vec<PrFileSet>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    is_file: bool,
    mtime: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                len: meta.len(),
                is_file: meta.is_file(),
                mtime: meta.modified().ok(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                is_file: meta.is_file(),
                mtime: meta.modified().ok(),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    exists: bool,
    mtime: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

impl DirStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                exists: true,
                mtime: meta.modified().ok(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                exists: true,
                mtime: meta.modified().ok(),
            }
        }
    }

    fn absent() -> Self {
        Self {
            exists: false,
            mtime: None,
            #[cfg(unix)]
            ino: 0,
        }
    }
}

fn dir_stamp(path: &Path) -> Option<DirStamp> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Some(DirStamp::from_meta(&meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(DirStamp::absent()),
        // Non-dir or real I/O trouble: leave uncached so the real scan surfaces it.
        _ => None,
    }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| FileStamp::from_meta(&meta))
}

fn mtime_is_settled(
    mtime: Option<std::time::SystemTime>,
    scanned_at: std::time::SystemTime,
) -> bool {
    match mtime {
        Some(mtime) => scanned_at
            .duration_since(mtime)
            .is_ok_and(|age| age >= DIR_STAMP_SETTLE),
        None => false,
    }
}

fn dir_stamp_is_settled(stamp: &DirStamp, scanned_at: std::time::SystemTime) -> bool {
    !stamp.exists || mtime_is_settled(stamp.mtime, scanned_at)
}

struct SpaceStamps {
    sessions_dir: DirStamp,
    messages_dir: DirStamp,
    writer_dirs: Vec<(PathBuf, DirStamp)>,
    file_stamps: Vec<(PathBuf, FileStamp)>,
}

/// Snapshot directory mtimes + per-file `(path, len, mtime)` metadata for a
/// space before calling [`read_space_bus`]. Returns `None` on scan overflow,
/// non-directory kind roots, or transient races so the pass stays uncached and
/// the real scan remains authoritative.
fn collect_space_stamps(space_dir: &Path) -> Option<SpaceStamps> {
    let sessions_dir_path = space_dir.join("sessions");
    let sessions_dir = dir_stamp(&sessions_dir_path)?;
    let mut file_stamps = Vec::new();
    if sessions_dir.exists {
        let entries = std::fs::read_dir(&sessions_dir_path).ok()?;
        for (n, entry) in entries.enumerate() {
            if n >= MAX_SCAN_ENTRIES {
                return None;
            }
            let entry = entry.ok()?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            file_stamps.push((path.clone(), file_stamp(&path)?));
        }
    }

    let messages_dir_path = space_dir.join("messages");
    let messages_dir = dir_stamp(&messages_dir_path)?;
    let mut writer_dirs = Vec::new();
    if messages_dir.exists {
        let entries = std::fs::read_dir(&messages_dir_path).ok()?;
        for (n, entry) in entries.enumerate() {
            if n >= messages::MAX_WRITER_DIRS * 2 {
                return None;
            }
            let entry = entry.ok()?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.is_dir() {
                writer_dirs.push((path.clone(), DirStamp::from_meta(&meta)));
                let sub_entries = std::fs::read_dir(&path).ok()?;
                for (m, sub) in sub_entries.enumerate() {
                    if m >= MAX_SCAN_ENTRIES {
                        return None;
                    }
                    let sub = sub.ok()?;
                    if sub.file_name().to_string_lossy().starts_with('.') {
                        continue;
                    }
                    let sub_path = sub.path();
                    file_stamps.push((sub_path.clone(), file_stamp(&sub_path)?));
                }
            } else {
                file_stamps.push((path, FileStamp::from_meta(&meta)));
            }
        }
    }

    Some(SpaceStamps {
        sessions_dir,
        messages_dir,
        writer_dirs,
        file_stamps,
    })
}

struct CachedSpaceBus {
    stamps: SpaceStamps,
    scanned_at: std::time::SystemTime,
    bus: SpaceBusRead,
}

fn is_cached_space_fresh(space_dir: &Path, cached: &CachedSpaceBus) -> bool {
    let Some(sessions_stamp) = dir_stamp(&space_dir.join("sessions")) else {
        return false;
    };
    if sessions_stamp != cached.stamps.sessions_dir
        || !dir_stamp_is_settled(&sessions_stamp, cached.scanned_at)
    {
        return false;
    }
    let Some(messages_stamp) = dir_stamp(&space_dir.join("messages")) else {
        return false;
    };
    if messages_stamp != cached.stamps.messages_dir
        || !dir_stamp_is_settled(&messages_stamp, cached.scanned_at)
    {
        return false;
    }
    for (writer_path, expected) in &cached.stamps.writer_dirs {
        let Some(current) = dir_stamp(writer_path) else {
            return false;
        };
        if current != *expected || !dir_stamp_is_settled(&current, cached.scanned_at) {
            return false;
        }
    }
    for (file_path, expected) in &cached.stamps.file_stamps {
        let Some(current) = file_stamp(file_path) else {
            return false;
        };
        if current != *expected || !mtime_is_settled(current.mtime, cached.scanned_at) {
            return false;
        }
    }
    true
}

/// Blocking-thread cache for radar filesystem scans: space-key resolution,
/// `coordination_root` enumeration, and per-space parsed bus snapshots keyed
/// by directory mtimes + file `(path, len, mtime)` metadata.
#[derive(Default)]
struct RadarDiskCache {
    space_key_cache: HashMap<PathBuf, String>,
    disk_spaces_dir: Option<(DirStamp, std::time::SystemTime)>,
    disk_spaces: BTreeSet<String>,
    space_bus: HashMap<String, CachedSpaceBus>,
}

impl RadarDiskCache {
    fn space_key_for(&mut self, root: &Path) -> String {
        if let Some(cached) = self.space_key_cache.get(root) {
            return cached.clone();
        }
        let key = super::space_key(root);
        if self.space_key_cache.len() > 256 {
            self.space_key_cache.clear();
        }
        self.space_key_cache.insert(root.to_path_buf(), key.clone());
        key
    }

    /// Space dirs present on disk (the GC walk's shape: bounded, dirs
    /// only, dot entries skipped; names outside the space-key grammar
    /// are foreign and inert). Reuses the cached set when
    /// `coordination_root`'s directory stamp is unchanged and settled.
    fn disk_spaces(&mut self, coordination_root: &Path) -> BTreeSet<String> {
        let cur_stamp = dir_stamp(coordination_root);
        if let (Some(stamp), Some((prev_stamp, scanned_at))) = (cur_stamp, self.disk_spaces_dir) {
            if stamp == prev_stamp && dir_stamp_is_settled(&prev_stamp, scanned_at) {
                return self.disk_spaces.clone();
            }
        }
        let scanned_at = std::time::SystemTime::now();
        let mut keys = BTreeSet::new();
        if let Ok(entries) = std::fs::read_dir(coordination_root) {
            for entry in entries.take(MAX_SCAN_ENTRIES).flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.')
                    || name.is_empty()
                    || name.len() > 96
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    continue;
                }
                let is_dir = std::fs::symlink_metadata(entry.path())
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
                if is_dir {
                    keys.insert(name);
                }
            }
        }
        self.disk_spaces_dir = cur_stamp.map(|stamp| (stamp, scanned_at));
        self.disk_spaces = keys.clone();
        keys
    }

    fn retain_spaces(&mut self, live: &BTreeSet<String>) {
        self.space_bus.retain(|key, _| live.contains(key));
    }

    fn read_space_bus_cached(
        &mut self,
        space_dir: &Path,
        space_key: &str,
        now_ms: u64,
    ) -> Result<SpaceBusRead, CoordinationError> {
        if let Some(cached) = self.space_bus.get(space_key) {
            if is_cached_space_fresh(space_dir, cached) {
                let mut bus = cached.bus.clone();
                // Time-dependent flags can advance even while files on disk
                // are untouched — refresh them in-memory in O(entries).
                for decl in &mut bus.declarations {
                    decl.stale = now_ms.saturating_sub(decl.effective_mtime_ms)
                        > declarations::DECLARATION_STALE_MS;
                }
                for msg in &mut bus.messages {
                    msg.expired =
                        now_ms.saturating_sub(msg.created_ms) > u64::from(msg.ttl_s) * 1000;
                }
                return Ok(bus);
            }
        }

        // Snapshot metadata BEFORE parsing so any concurrent write during the
        // scan invalidates the cache on the next tick instead of sticking stale.
        let stamps = collect_space_stamps(space_dir);
        let scanned_at = std::time::SystemTime::now();
        let bus = read_space_bus(space_dir, now_ms)?;
        match stamps {
            Some(stamps) => {
                self.space_bus.insert(
                    space_key.to_string(),
                    CachedSpaceBus {
                        stamps,
                        scanned_at,
                        bus: bus.clone(),
                    },
                );
            }
            None => {
                self.space_bus.remove(space_key);
            }
        }
        Ok(bus)
    }
}

type MembersBySpace = BTreeMap<String, Vec<(String, String, PathBuf)>>;

struct RadarDiskScanResult {
    members_by_space: MembersBySpace,
    keys: BTreeSet<String>,
    bus_by_space: BTreeMap<String, Result<SpaceBusRead, CoordinationError>>,
}

/// The periodic detection task's state. Constructed once at spawn with
/// real paths; every tick reads the bus + registry and publishes.
struct RadarTask {
    coordination_root: PathBuf,
    state: RadarState,
    targets: GitVitalsTargets,
    /// The daemon event bus, for the §2.8 rail-badge transitions
    /// ([`RadarFlagTracker`] → `AppEvent::CoordinationRadar`).
    bus: crate::event::EventBus,
    flags: RadarFlagTracker,
    git_program: std::ffi::OsString,
    /// `gh` participation — disabled only in tests via [`RadarTask`]
    /// construction (unit tests never spawn the task at all).
    gh_enabled: bool,
    /// The vitals producer's per-tick status harvest (see
    /// [`GitStatusLedger`]): detection consumes the producer's status
    /// runs instead of spawning its own per checkout.
    status_feed: tokio::sync::watch::Receiver<GitStatusLedger>,
    /// Last consumed ledger seq — a ledger that hasn't advanced since
    /// our previous look (fallback-timer wake, producer stalled) reads
    /// as absent rather than as fresh truth.
    last_ledger_seq: u64,
    /// Blocking-thread disk scan cache (space keys, disk space dirs, and
    /// per-space mtime-keyed bus reads), owned exclusively by this task.
    disk_cache: Arc<std::sync::Mutex<RadarDiskCache>>,
    toplevel_cache: HashMap<PathBuf, PathBuf>,
    pr_cache: HashMap<String, PrCacheEntry>,
    /// Last logged trouble per space — the tick logs on CHANGE, never
    /// per tick (a broken space must be loud once, not a 5 s drumbeat).
    last_trouble: HashMap<String, String>,
}

impl RadarTask {
    async fn pr_sets(
        &mut self,
        space_key: &str,
        roots: &[PathBuf],
        now_ms: u64,
    ) -> Arc<Vec<PrFileSet>> {
        if !self.gh_enabled {
            return Arc::new(Vec::new());
        }
        if let Some(cached) = self.pr_cache.get(space_key) {
            if now_ms.saturating_sub(cached.fetched_ms) < PR_CACHE_MIN_MS {
                return cached.sets.clone();
            }
        }
        let mut sets = Vec::new();
        if let Some(cwd) = roots.first() {
            let fetched = run_gh(
                cwd,
                &["pr", "list", "--json", "number,files", "--limit", "50"],
            )
            .await
            .filter(|out| out.status.success())
            .and_then(|out| parse_pr_list_json(&out.stdout));
            sets = fetched.unwrap_or_default(); // silent degrade (§2.1)
        }
        let sets = Arc::new(sets);
        self.pr_cache.insert(
            space_key.to_string(),
            PrCacheEntry {
                fetched_ms: now_ms,
                sets: sets.clone(),
            },
        );
        sets
    }

    fn note_trouble(&mut self, key: String, trouble: Option<String>) {
        match trouble {
            Some(msg) => {
                if self.last_trouble.get(&key) != Some(&msg) {
                    eprintln!("[coordination] radar {key}: {msg}");
                    self.last_trouble.insert(key, msg);
                }
            }
            None => {
                self.last_trouble.remove(&key);
            }
        }
    }

    /// The freshest producer ledger, when it carries a NEW tick since
    /// our last look. A ledger that hasn't advanced (we woke on the
    /// fallback timer while the producer stalled) reads as an empty
    /// ledger, steering [`collect_observed`] back to its own spawns —
    /// detection never consumes staler data than it would have
    /// gathered itself.
    fn consume_ledger(&mut self) -> GitStatusLedger {
        let ledger = self.status_feed.borrow().clone();
        if ledger.seq != 0 && ledger.seq != self.last_ledger_seq {
            self.last_ledger_seq = ledger.seq;
            ledger
        } else {
            GitStatusLedger::default()
        }
    }

    /// Run one radar detection pass. Returns `true` when at least one live
    /// supervised session is tracked (used to pace the idle fallback tick).
    async fn tick(&mut self) -> bool {
        let now_ms = super::now_ms();
        let ledger = self.consume_ledger();
        // Registry members grouped by space: every supervised session
        // participates in git-scan detection, declared or not (§2.8).
        // Session ids ride along for the rail-badge flags — the bus
        // works in writer ids, the dashboard in session ids. LIVE
        // targets only: boot-restored ghosts are not being worked, so
        // they contribute no observed working set (and no git spawns)
        // until live evidence upgrades them.
        //
        // Offload all synchronous `std::fs` work (`space_key`, `disk_spaces`,
        // mtime-cached `read_space_bus`) onto the blocking pool so Tokio
        // worker threads never stall on filesystem I/O.
        let live_targets = self.targets.snapshot_live();
        let coordination_root = self.coordination_root.clone();
        let disk_cache = Arc::clone(&self.disk_cache);
        let Ok(RadarDiskScanResult {
            mut members_by_space,
            keys,
            mut bus_by_space,
        }) = tokio::task::spawn_blocking(move || {
            let mut cache = disk_cache.lock().expect("radar disk cache lock");
            let mut members_by_space: MembersBySpace = BTreeMap::new();
            for (session_id, root) in live_targets {
                let key = cache.space_key_for(&root);
                let writer_id = writer_id_for_session(&session_id);
                members_by_space
                    .entry(key)
                    .or_default()
                    .push((session_id, writer_id, root));
            }
            for members in members_by_space.values_mut() {
                members.sort();
                members.dedup();
            }
            let mut keys: BTreeSet<String> = members_by_space.keys().cloned().collect();
            keys.extend(cache.disk_spaces(&coordination_root));
            cache.retain_spaces(&keys);
            let mut bus_by_space = BTreeMap::new();
            for key in &keys {
                let space_dir = coordination_root.join(key);
                let bus = cache.read_space_bus_cached(&space_dir, key, now_ms);
                bus_by_space.insert(key.clone(), bus);
            }
            RadarDiskScanResult {
                members_by_space,
                keys,
                bus_by_space,
            }
        })
        .await
        else {
            return false;
        };
        let has_live_members = !members_by_space.is_empty();

        let mut live: HashSet<String> = HashSet::new();
        // (session id, space key, alerted) per supervised session — the
        // full-tick observation set the flag tracker folds at the end.
        let mut flag_observations: Vec<(String, String, bool)> = Vec::new();
        for key in keys {
            let space_dir = self.coordination_root.join(&key);
            let members = members_by_space.remove(&key).unwrap_or_default();
            let bus = match bus_by_space.remove(&key) {
                Some(Ok(bus)) => bus,
                Some(Err(e)) => {
                    // Corruption-grade trouble: keep the last snapshot
                    // (don't blind consumers on a transient) and log on
                    // change. Flags follow the retained view for the
                    // same reason — a transient must not flap them.
                    self.note_trouble(format!("{key}/bus"), Some(e.to_string()));
                    let retained = self.state.space(&key);
                    for (session_id, writer_id, _) in &members {
                        let alerted = retained
                            .as_deref()
                            .is_some_and(|s| session_has_alerts(s, writer_id));
                        flag_observations.push((session_id.clone(), key.clone(), alerted));
                    }
                    live.insert(key);
                    continue;
                }
                None => continue,
            };
            self.note_trouble(format!("{key}/bus"), None);
            let roots: Vec<PathBuf> = members.iter().map(|(_, _, root)| root.clone()).collect();
            let writer_members: Vec<(String, PathBuf)> = members
                .iter()
                .map(|(_, writer_id, root)| (writer_id.clone(), root.clone()))
                .collect();
            let observed = collect_observed(
                &self.git_program,
                &writer_members,
                &mut self.toplevel_cache,
                &ledger,
            )
            .await;
            let pr_sets = self.pr_sets(&key, &roots, now_ms).await;
            let snapshot = compute_space_snapshot(
                &RadarSpaceInputs {
                    space_key: &key,
                    declarations: &bus.declarations,
                    observed: &observed,
                    messages: &bus.messages,
                    pr_files: &pr_sets,
                    scan_invalid: bus.scan_invalid,
                },
                now_ms,
            );
            let note_errors =
                if snapshot.pair_overlaps.is_empty() && snapshot.pr_overlaps.is_empty() {
                    Vec::new()
                } else {
                    let space_dir = space_dir.clone();
                    let key_for_notes = key.clone();
                    let snapshot_for_notes = snapshot.clone();
                    tokio::task::spawn_blocking(move || {
                        write_space_radar_notes(&space_dir, &key_for_notes, &snapshot_for_notes)
                    })
                    .await
                    .unwrap_or_default()
                };
            self.note_trouble(
                format!("{key}/notes"),
                (!note_errors.is_empty()).then(|| note_errors.join("; ")),
            );
            for (session_id, writer_id, _) in &members {
                flag_observations.push((
                    session_id.clone(),
                    key.clone(),
                    session_has_alerts(&snapshot, writer_id),
                ));
            }
            self.state.publish_space(snapshot);
            live.insert(key);
        }
        self.state.retain_spaces(&live);
        // Rail-badge transitions (§2.8, R8) — after the publishes, so a
        // consumer woken by a raise reads the fresh snapshots.
        for transition in self.flags.observe_tick(&flag_observations) {
            self.bus.send(crate::event::AppEvent::CoordinationRadar {
                session_id: transition.session_id,
                id: transition.id,
                state: transition.state,
            });
        }
        has_live_members
    }
}

/// Spawn the periodic radar task (daemon startup). Resolves the real
/// coordination root at this edge — everything below takes explicit
/// paths — publishes the state handle for the read side, and ticks in
/// step with the vitals producer's published [`GitStatusLedger`]
/// (same rhythm as [`RADAR_TICK`], plus the producer's VCS-notice
/// wakes), so detection consumes the tick's status runs instead of
/// spawning its own. A quiet or dead producer degrades to the old
/// self-paced timer — backed off to [`RADAR_IDLE_TICK`] when zero live
/// supervised sessions exist — with the ledger seq-guard steering the
/// tick back to its own subprocesses. `bus` carries the §2.8 rail-badge
/// transitions to the normal outbound broadcaster path.
pub(crate) fn spawn_radar_task(
    targets: GitVitalsTargets,
    bus: crate::event::EventBus,
    status_feed: tokio::sync::watch::Receiver<GitStatusLedger>,
) -> tokio::task::JoinHandle<()> {
    let state = RadarState::default();
    publish_radar_state(&state);
    let mut task = RadarTask {
        coordination_root: super::paths::coordination_root(&crate::platform::intendant_home()),
        state,
        targets,
        bus,
        flags: RadarFlagTracker::default(),
        git_program: "git".into(),
        gh_enabled: true,
        status_feed,
        last_ledger_seq: 0,
        disk_cache: Arc::new(std::sync::Mutex::new(RadarDiskCache::default())),
        toplevel_cache: HashMap::new(),
        pr_cache: HashMap::new(),
        last_trouble: HashMap::new(),
    };
    tokio::spawn(async move {
        loop {
            let has_live_members = task.tick().await;
            let wait_dur = if has_live_members {
                RADAR_TICK
            } else {
                RADAR_IDLE_TICK
            };
            match tokio::time::timeout(wait_dur, task.status_feed.changed()).await {
                // A new ledger landed: tick with it.
                Ok(Ok(())) => {}
                // Producer gone (no daemon runs without one today, but
                // fail safe): pure timer cadence.
                Ok(Err(_)) => tokio::time::sleep(wait_dur).await,
                // Producer quiet past the cadence (wedged git, empty
                // registry): tick anyway — disk spaces and messages
                // still need scanning.
                Err(_elapsed) => {}
            }
        }
    })
}
