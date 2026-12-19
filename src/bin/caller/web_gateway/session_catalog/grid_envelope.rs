//! The grid session window's operational-envelope extension: derived
//! agenda linkage (source item / occurrence / sealed inputs), boot era,
//! and — for dead rows — lineage truth (terminal facts + the successor
//! pointer), attached to intendant catalog rows at serve time.
//!
//! Derive-don't-mirror: nothing here is persisted or event-plumbed — the
//! agenda block is [`crate::agenda::AgendaHandle::session_agenda_envelopes`]
//! (journal reverse fold joined with the item store at read time), and
//! the boot block joins HS1's presence substrate (`crate::handover`)
//! with live wrapper registry membership
//! ([`crate::session_supervisor::LiveSessionRegistry::live_wrapper_ids`]).
//! Both blocks attach POST row-cache: `intendant_session_list_row_from_dir`
//! is fingerprint-cached on session-dir state, and every input here moves
//! without touching session dirs (a daemon restart, a wrapper's death, a
//! journal terminal), so the two list entry paths attach per build
//! instead of baking the blocks into cached rows. The one exception rides
//! the other way: the row's `terminal` block IS dir-local (summary.json +
//! the transcript's last error), so it bakes into the cached row and this
//! join merely lifts it into the boot block — one writer-stamped unit for
//! the SPA's alias-fold resolver to arbitrate.
//!
//! The successor pointer derives from the ONE shared lineage walker,
//! [`crate::session_supervisor::resume_lineage::resolve_resume_lineage`]
//! (never a private re-implementation), memoized on the seed dir's
//! transcript fingerprint plus the wrapper index's LINEAGE EPOCH
//! ([`crate::external_wrapper_index::lineage_epoch`]) — every new
//! wrapper generation writes an index row, so a memo cannot outlive the
//! chain it summarizes. The epoch, not the raw file fingerprint: the
//! list pass's own backfill restamps live rows' recency on every serve,
//! and keying on the file fingerprint invalidated every memo per serve —
//! each poll re-walked every ghost row's lineage over the whole store
//! (the 2026-07-30 boot-storm hot-spin, 871% CPU starving the accept
//! lane). The epoch moves only when walk-relevant content moves.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// This process's boot, per its own HS1 presence record.
pub(crate) struct CurrentBoot {
    /// Presence-registration instant — the era watershed.
    pub(crate) start_secs: u64,
}

/// Our own presence record → boot start. `None` when this daemon runs
/// without presence (registration failed, exotic shapes, pre-HS1 state
/// roots) — the boot block is then omitted rather than guessed. Own =
/// the record naming this pid; freshest wins if debris left more.
pub(crate) fn resolve_current_boot(state_root: &Path) -> Option<CurrentBoot> {
    let pid = std::process::id();
    crate::handover::read_presence_records(state_root)
        .into_iter()
        .filter(|record| record.pid == pid)
        .max_by_key(|record| record.updated_ms)
        .map(|record| CurrentBoot {
            start_secs: record.updated_ms / 1000,
        })
}

/// The serve-time join set for one catalog build, resolved once at the
/// listing edge and applied per intendant row.
pub(crate) struct GridEnvelopeJoins {
    boot: Option<CurrentBoot>,
    /// `None` = unknown (registry unpublished, or its lock was
    /// contended this instant) — the boot block is omitted rather than
    /// computed from a guess.
    live_wrappers: Option<HashSet<String>>,
    agenda: Option<HashMap<String, crate::agenda::SessionAgendaEnvelope>>,
    /// Home for the resume-lineage walk behind dead rows' successor
    /// pointers; `None` skips the lineage join (tests that exercise only
    /// the boot matrix).
    home: Option<PathBuf>,
    /// Wrapper-index lineage epoch, resolved ONCE per build (one stat on
    /// an unchanged index) and handed to every row's tip memo check —
    /// never re-derived per row.
    lineage_epoch: Option<u64>,
    /// Update-abstraction §3 (residual R4): session id → the draining
    /// co-homed sibling still RUNNING it, resolved once per build from
    /// presence, widened past the presence cap through the sibling
    /// doorway (see [`resolve_drain_map`]). Empty when no live sibling
    /// drains — the common case costs one directory read. Feeds both
    /// the `boot.held_by` wire block and — the 01KZ8X8DWK amendment —
    /// the era computation: a held row is never a ghost.
    drain_map: HashMap<String, DrainHold>,
}

/// One draining LIVE co-homed sibling's holdout claim on a session row —
/// the `boot.held_by` wire block's source and, per the 01KZ8X8DWK
/// amendment, a current-era input in [`GridEnvelopeJoins::attach`].
/// Presence-derived and read-only (the F1 watershed law: this join
/// never writes presence).
pub(crate) struct DrainHold {
    boot_id: String,
    port: u16,
    /// The sibling's build stamps, served for the mechanics reveal.
    version: crate::handover::BuildVersion,
    /// R-A1 build-stamp compare against THIS daemon's build (the whole
    /// stamp — a rebuild of the same commit still reads different):
    /// `false` = the sibling runs another build ("finishing on the
    /// previous version"); `true` = same build, restart without update.
    same_build: bool,
    phase: String,
    limit_park: Option<crate::session_log::SessionLimitParkMeta>,
}

/// The co-homed drain map: presence records that are DRAINING and
/// provably live (the boot-lock probe — the same liveness truth
/// `status_json` serves), excluding this process's own record, with
/// their named holdout rows indexed by session id. The capped presence
/// rows are the FLOOR (instant, disk-read, first insert wins); when the
/// cap truncated them (`session_count` keeps the full truth), the
/// drainer's OWN uncapped wait set — fetched through the sibling
/// doorway and cached ([`crate::handover::resolve_sibling_wait_set`],
/// card 01KZD84XEC) — widens the map so no held session is invisible
/// regardless of count. Until that fetch lands, or if it fails, the map
/// serves exactly the floor — never less than the presence lane alone.
/// Both lanes ride the SAME serve-time liveness gate, so a cached claim
/// from a dead drainer is inert. The join self-clears: a drainer's exit
/// frees its boot lock, `live` reads false, and the map stops carrying
/// it — floor and fetched rows alike.
fn resolve_drain_map(state_root: &Path) -> HashMap<String, DrainHold> {
    let own_pid = std::process::id();
    let current_build = crate::handover::BuildVersion::current();
    let mut map = HashMap::new();
    for record in crate::handover::read_presence_records(state_root) {
        if record.pid == own_pid || record.state != "draining" {
            continue;
        }
        let floor = record.holdouts.clone().unwrap_or_default();
        let truncated = crate::handover::sibling_record_truncated(&record);
        if floor.is_empty() && !truncated {
            continue;
        }
        if !crate::handover::boot_id_is_live(state_root, &record.boot_id) {
            continue;
        }
        let same_build = record.version == current_build;
        let fetched = truncated
            .then(|| crate::handover::resolve_sibling_wait_set(state_root, &record))
            .flatten()
            .unwrap_or_default();
        for holdout in floor.iter().chain(fetched.iter()) {
            map.entry(holdout.session_id.clone())
                .or_insert_with(|| DrainHold {
                    boot_id: record.boot_id.clone(),
                    port: record.port,
                    version: record.version.clone(),
                    same_build,
                    phase: holdout.phase.clone(),
                    limit_park: holdout.limit_park.clone(),
                });
        }
    }
    map
}

impl GridEnvelopeJoins {
    /// Resolve from the process-global seams + disk. The published
    /// agenda handle joins only when it serves the same state root this
    /// listing reads (exotic homes join nothing).
    pub(crate) fn resolve(home_path: &Path) -> Self {
        let state_root = crate::platform::intendant_home_in(home_path);
        let boot = resolve_current_boot(&state_root);
        let live_wrappers = crate::session_supervisor::published_live_session_registry()
            .and_then(|registry| registry.live_wrapper_ids());
        let agenda = crate::agenda::published_agenda_handle()
            .filter(|handle| handle.dir() == crate::agenda::agenda_dir_in(&state_root))
            .and_then(|handle| handle.session_agenda_envelopes());
        Self {
            boot,
            live_wrappers,
            agenda,
            lineage_epoch: Some(crate::external_wrapper_index::lineage_epoch(home_path)),
            home: Some(home_path.to_path_buf()),
            drain_map: resolve_drain_map(&state_root),
        }
    }

    /// A joins set that attaches nothing (non-daemon shapes and tests).
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self {
            boot: None,
            live_wrappers: None,
            agenda: None,
            home: None,
            lineage_epoch: None,
            drain_map: HashMap::new(),
        }
    }

    /// Test constructor with every join explicit, shared with the
    /// session-supervisor tests that pin the registry→envelope chain
    /// (the readopt-successor false-ghost class).
    #[cfg(test)]
    pub(crate) fn for_tests(
        boot_start_secs: Option<u64>,
        live_wrappers: Option<HashSet<String>>,
        agenda: Option<HashMap<String, crate::agenda::SessionAgendaEnvelope>>,
        home: Option<PathBuf>,
    ) -> Self {
        Self {
            boot: boot_start_secs.map(|start_secs| CurrentBoot { start_secs }),
            live_wrappers,
            agenda,
            lineage_epoch: home
                .as_deref()
                .map(crate::external_wrapper_index::lineage_epoch),
            home,
            drain_map: HashMap::new(),
        }
    }

    /// Test builder: resolve the co-homed drain map from a fixture state
    /// root through the REAL resolver, so the unit matrix exercises its
    /// filters (draining/live/own-pid) rather than a hand-built map.
    #[cfg(test)]
    pub(crate) fn with_drain_map_from(mut self, state_root: &Path) -> Self {
        self.drain_map = resolve_drain_map(state_root);
        self
    }

    /// Attach the envelope blocks to one intendant wrapper row.
    pub(crate) fn attach(&self, row: &mut serde_json::Value, session_id: &str, dir: &Path) {
        if let Some(envelope) = self
            .agenda
            .as_ref()
            .and_then(|envelopes| envelopes.get(session_id))
        {
            // Safe-to-stop, the ruled Track AO conjunction, fail-closed
            // from the durable journal facts alone (process state can
            // never talk the debt away): the lineage TIP of a
            // started-without-terminal occurrence is a live firing —
            // stopping it kills the run (the owner-stop decree records
            // it failed); a superseded member of one is still owed
            // work; a terminaled occurrence is settled — and "settled"
            // is a claim about AGENDA debt only, displayed beside the
            // attestation so "safe" and "done well" never merge.
            let stop = match (envelope.occurrence_state, envelope.lineage_role) {
                (
                    crate::agenda::OccurrenceState::Started,
                    crate::agenda::SessionLineageRole::Tip,
                ) => "kills_live_run",
                (
                    crate::agenda::OccurrenceState::Started,
                    crate::agenda::SessionLineageRole::Superseded,
                ) => "owed_work",
                _ => "settled",
            };
            let mut block = serde_json::json!({
                "item_id": envelope.item_id,
                // The occurrence rides as an object so Track AO's
                // attestation lands beside `state` without reshaping
                // the wire.
                "occurrence": {
                    "id": envelope.occurrence_id,
                    "state": serde_json::to_value(envelope.occurrence_state)
                        .unwrap_or(serde_json::Value::Null),
                    "lineage_role": envelope.lineage_role.as_str(),
                    "stop": stop,
                },
            });
            if let Some(attempt) = envelope.attempt {
                block["occurrence"]["attempt"] = serde_json::json!(attempt);
            }
            if let Some(attestation) = envelope.attestation.as_ref() {
                // SELF-REPORT (the Q8 labeling law rides the SPA copy):
                // outcome + note + when — refs stay on the agenda
                // surfaces; the chip is a pointer to them.
                let mut att = serde_json::json!({
                    "outcome": serde_json::to_value(attestation.outcome)
                        .unwrap_or(serde_json::Value::Null),
                    "at_ms": attestation.at_ms,
                });
                if let Some(note) = attestation.note.as_ref() {
                    att["note"] = serde_json::Value::String(note.clone());
                }
                block["occurrence"]["attestation"] = att;
            }
            if let Some(title) = envelope.item_title.as_ref() {
                block["item_title"] = serde_json::Value::String(title.clone());
            }
            if !envelope.sealed_inputs.is_empty() {
                block["sealed_inputs"] = envelope
                    .sealed_inputs
                    .iter()
                    .map(|binding_ref| {
                        serde_json::json!({
                            "locator": binding_ref.locator,
                            "sha256": binding_ref.sha256,
                        })
                    })
                    .collect();
            }
            row["agenda"] = block;
        }

        // Worktree state — the stranded-work axis (dirty / unpushed /
        // ahead), probed from the daemon's worktree knowledge
        // (worktree_inventory's serve-time memo). Attached post
        // row-cache like the other blocks: tree state moves without
        // touching the session dir. The path comes from the row's own
        // recorded linkage; without linkage, a cwd or project root
        // under a `.worktrees` directory (the external-seat convention)
        // qualifies — never a main checkout, whose dirtiness says
        // nothing about THIS session's arc. Missing/unknown serve
        // state-only: honest ignorance, never a guessed clean.
        if let Some(path) = row_worktree_path(row) {
            let state = crate::worktree_inventory::cached_worktree_git_state(&path);
            row["worktree_state"] = worktree_state_json(&state);
        }

        let (Some(boot), Some(live)) = (self.boot.as_ref(), self.live_wrappers.as_ref()) else {
            return;
        };
        let live_wrapper = live.contains(session_id);
        // A locally live wrapper outranks any sibling claim: double
        // supervision never happens by design, so the local wrapper is
        // the stronger truth and a sibling row is debris — only
        // non-live rows consult the drain map.
        let drain_hold = if live_wrapper {
            None
        } else {
            self.drain_map.get(session_id)
        };
        // Era: a live wrapper IS current-boot (a resumed pre-outage
        // session belongs to the daemon driving it now) — and a session
        // held by a provably live draining sibling counts the same way
        // (card 01KZ8X8DWKS5EX69X3DZ585VWC, its gate-endorsed
        // amendment of the slice-3 "join never touches era" doctrine):
        // the drainer is the daemon driving it now, so the row is never
        // a ghost however far its transcript predates this boot — the
        // common takeover shape otherwise read a LIVE held session as
        // preboot+ghost by arithmetic, and every ghost consumer folded
        // it away as safe to close. The widening rides the SAME
        // provable-liveness gate as the join itself (draining state,
        // boot lock HELD — [`resolve_drain_map`]), so a stale sibling
        // claim never suppresses ghost. Otherwise the transcript
        // decides. `session.jsonl` mtime is rename-immune (meta
        // rewrites don't touch it); the dir-mtime fallback for
        // transcript-less dirs can over-claim currency after any file
        // lands in the dir — the fail direction that never wrongly
        // claims safe-to-close.
        let current = live_wrapper
            || drain_hold.is_some()
            || super::caches::session_activity_mtime_secs(dir) >= boot.start_secs;
        let ghost = !current && !live_wrapper;
        let mut boot_block = serde_json::json!({
            "era": if current { "current" } else { "preboot" },
            "live_wrapper": live_wrapper,
            // Served, not SPA-derived: pre-boot with no live wrapper is
            // the safe-to-close state.
            "ghost": ghost,
        });
        // Lift the row's dir-local terminal facts into the boot block so
        // terminal + era + lineage reach the SPA as ONE writer-stamped
        // unit — the alias-fold resolver then arbitrates whole claims and
        // the winning row's terminal is the one the card states.
        if let Some(terminal) = row.get("terminal").filter(|value| value.is_object()) {
            boot_block["terminal"] = terminal.clone();
        }
        // Update-abstraction §3 (residual R4): a session still RUNNING on
        // a draining live sibling carries `held_by` BESIDE the era
        // vocabulary (old SPAs ignore the field; `normalizeSessionBootEra`
        // stays two-value strict) — and since the 01KZ8X8DWK amendment
        // the same provably live hold also feeds the era computation
        // above (held ⇒ current/never-ghost), so the ghost-keyed
        // dashboard folds and the "safe to close" copy can never hit a
        // session a live drainer still runs.
        if let Some(hold) = drain_hold {
            let mut held_by = serde_json::json!({
                "boot_id": hold.boot_id,
                "port": hold.port,
                "version": serde_json::to_value(&hold.version)
                    .unwrap_or(serde_json::Value::Null),
                "same_build": hold.same_build,
                "phase": hold.phase,
            });
            if let Some(park) = hold.limit_park.as_ref() {
                if let Ok(park) = serde_json::to_value(park) {
                    held_by["limit_park"] = park;
                }
            }
            boot_block["held_by"] = held_by;
        }
        if ghost {
            match dead_row_lineage_tip(self.home.as_deref(), session_id, dir, self.lineage_epoch) {
                LineageTip::NoWrapperHistory => {}
                LineageTip::SelfTip => {
                    boot_block["lineage_tip"] = serde_json::Value::Bool(true);
                }
                LineageTip::ContinuedAs {
                    source,
                    wrapper_session_id,
                    backend_session_id,
                } => {
                    boot_block["lineage_tip"] = serde_json::Value::Bool(false);
                    // Live bit resolved per build, never memoized: the
                    // registry keys post-identity entries by backend id
                    // and aliases the wrapper dir id, so check both.
                    let successor_live =
                        live.contains(&wrapper_session_id) || live.contains(&backend_session_id);
                    boot_block["continued_as"] = serde_json::json!({
                        "source": source,
                        "session_id": wrapper_session_id,
                        "backend_session_id": backend_session_id,
                        "live": successor_live,
                    });
                }
            }
        }
        row["boot"] = boot_block;
    }
}

/// The checkout path whose git state speaks for this row's arc:
/// recorded worktree linkage first (session_meta.json, native worktree
/// launches), else a cwd/project-root under a `.worktrees` directory —
/// the convention external seats create their own checkouts under. A
/// main checkout never qualifies: its dirtiness is the merge target's,
/// not this session's.
fn row_worktree_path(row: &serde_json::Value) -> Option<PathBuf> {
    if let Some(path) = row["worktree"]["path"].as_str().filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(path));
    }
    for key in ["cwd", "project_root"] {
        if let Some(path) = row[key].as_str().filter(|s| !s.is_empty()) {
            let path = Path::new(path);
            if path
                .components()
                .any(|component| component.as_os_str() == ".worktrees")
            {
                return Some(path.to_path_buf());
            }
        }
    }
    None
}

/// The `worktree_state` wire block: `state` always; the probed facts
/// (`dirty`/`unpushed`/`ahead`, `branch`) only when the probe answered
/// (`clean`/`dirty`) — `missing`/`unknown` carry no fact fields.
fn worktree_state_json(state: &crate::worktree_inventory::WorktreeGitState) -> serde_json::Value {
    use crate::worktree_inventory::WorktreeStateKind;
    let mut block = serde_json::json!({
        "state": state.kind.as_str(),
        "checked_ms": state.checked_ms,
    });
    if matches!(
        state.kind,
        WorktreeStateKind::Clean | WorktreeStateKind::Dirty
    ) {
        block["dirty"] = serde_json::Value::Bool(state.dirty);
        block["unpushed"] = serde_json::Value::Bool(state.unpushed);
        block["ahead"] = serde_json::json!(state.ahead);
        if let Some(branch) = state.branch.as_ref() {
            block["branch"] = serde_json::Value::String(branch.clone());
        }
    }
    block
}

/// Where a dead row's lineage stands: no recorded wrapper history (native
/// sessions), this row IS the chain's current incarnation, or the chain
/// continued in another wrapper.
#[derive(Clone)]
enum LineageTip {
    NoWrapperHistory,
    SelfTip,
    ContinuedAs {
        source: String,
        wrapper_session_id: String,
        backend_session_id: String,
    },
}

struct LineageTipMemoEntry {
    transcript_fingerprint: (u64, u128),
    lineage_epoch: u64,
    tip: LineageTip,
}

/// Comfortably above the session-store dir count (~4k on the machine the
/// hot-spin hit), so clear-on-full stays a corruption backstop instead of
/// wiping the memo mid-pass right at today's scale.
const LINEAGE_TIP_MEMO_LIMIT: usize = 16_384;

fn lineage_tip_memo() -> &'static Mutex<HashMap<String, LineageTipMemoEntry>> {
    static MEMO: OnceLock<Mutex<HashMap<String, LineageTipMemoEntry>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

fn transcript_fingerprint(dir: &Path) -> (u64, u128) {
    match std::fs::metadata(dir.join("session.jsonl")) {
        Ok(meta) => (
            meta.len(),
            meta.modified()
                .ok()
                .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        ),
        Err(_) => (0, 0),
    }
}

/// The lineage tip behind one dead row, via the shared resume-lineage
/// walker AND its own tip reduction (`successor_tip` past this row —
/// only `Active` records qualify; `Superseded` rows are dead
/// incarnations, never what a card should point at). Memoized on (own
/// transcript fingerprint, wrapper-index lineage epoch): a dead dir
/// never changes and every new wrapper generation writes an index row,
/// so hits are exact and misses are one bounded walk — seeded with the
/// row's own dir so the walk never pays the id→dir directory probe for
/// its seed. The epoch (not the raw index fingerprint — see the module
/// header) is resolved once per build by the caller.
fn dead_row_lineage_tip(
    home: Option<&Path>,
    session_id: &str,
    dir: &Path,
    lineage_epoch: Option<u64>,
) -> LineageTip {
    let Some(home) = home else {
        return LineageTip::NoWrapperHistory;
    };
    let transcript = transcript_fingerprint(dir);
    let epoch = lineage_epoch.unwrap_or_else(|| crate::external_wrapper_index::lineage_epoch(home));
    if let Ok(memo) = lineage_tip_memo().lock() {
        if let Some(entry) = memo.get(session_id) {
            if entry.transcript_fingerprint == transcript && entry.lineage_epoch == epoch {
                return entry.tip.clone();
            }
        }
    }
    let lineage = crate::session_supervisor::resume_lineage::resolve_resume_lineage_with_dir_hints(
        home,
        &[session_id],
        &[(session_id, dir)],
    );
    let tip = if let Some(record) = lineage.successor_tip(&[session_id]) {
        LineageTip::ContinuedAs {
            source: record.source.clone(),
            wrapper_session_id: record.intendant_session_id.clone(),
            backend_session_id: record.backend_session_id.clone(),
        }
    } else if lineage.has_wrapper_history() {
        LineageTip::SelfTip
    } else {
        LineageTip::NoWrapperHistory
    };
    if let Ok(mut memo) = lineage_tip_memo().lock() {
        if memo.len() >= LINEAGE_TIP_MEMO_LIMIT && !memo.contains_key(session_id) {
            memo.clear();
        }
        memo.insert(
            session_id.to_string(),
            LineageTipMemoEntry {
                transcript_fingerprint: transcript,
                lineage_epoch: epoch,
                tip: tip.clone(),
            },
        );
    }
    tip
}
