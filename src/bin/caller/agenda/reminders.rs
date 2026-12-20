//! Reminders (slice A3): due instants on open agenda items deliver through
//! the existing notification ladder — attention rail + Web Push at the
//! urgent ceiling, never voice. Three pieces live here, all hermetic:
//!
//! - [`ReminderPolicy`] + [`ReminderPolicyStore`] — the **owner-controlled**
//!   delivery policy (ratified doctrine: authors park items; owners decide
//!   how loudly the daemon speaks): enabled switch, quiet hours, default
//!   urgency, per-item urgency overrides (including mute), staleness
//!   window. Persisted as one JSON file under the agenda dir; mutations
//!   ride a Settings-gated route, not the agenda write op.
//! - [`OccurrenceJournal`] — the append-only JSONL delivery ledger,
//!   **fsync'd before delivery**: `prepared` precedes every delivery
//!   attempt, a terminal record (`delivered`/`suppressed`/`missed`)
//!   follows. Semantics are at-least-once with dedup by occurrence id,
//!   stated honestly: a crash between `prepared` and the terminal record
//!   re-delivers on the next wake; a terminal record never fires again.
//! - [`plan`] — the pure planner: `(items, journal, policy, now) →
//!   actions + next wake`. All clock and timezone inputs are parameters,
//!   so every delivery rule is unit-testable without sleeping.
//!
//! Occurrence identity: `occurrence_id = sha256("reminder\0" item_id "\0"
//! due_ms)` (hex, truncated). This is the lean-v1 projection of the
//! umbrella RFC §7.5 shape — entry id + effect discriminator + due
//! instance. Scheduled-session effects use a separate identity that also
//! binds the effect id and approved manifest digest. Patching an item's
//! due mints a new reminder occurrence (reschedule = supersession);
//! `Complete`/`Retire` cancel pending occurrences because the planner only
//! considers open items; `Reopen` never refires a terminal occurrence
//! (one-shot semantics — only a new due re-arms).
//!
//! Co-homed daemons: like the op log, the journal refolds when its file
//! grows (`refresh_if_stale`) — the read-convergence lane. The
//! check-then-`prepared` double-fire window between two LIVE daemons,
//! which refold could only narrow, is closed structurally by the
//! active-scheduler lease (`crate::handover`, Track HS2): only the lease
//! holder runs the firing pass at all, so two live planners never race
//! one due occurrence. A draining predecessor may still journal its
//! in-flight write-backs after releasing that lease, so occurrence appends
//! carry their own short cross-process lock. At-least-once remains the
//! honest contract for crash windows (a `prepared` row without a terminal
//! re-delivers on the next wake, whichever daemon holds the lease by then).

use super::types::{
    AgendaEffect, AgendaItem, AgendaStatus, AgendaWatchedBy, BindingRef, RecurrenceSpec,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

const POLICY_FILE: &str = "reminder-policy.json";
const JOURNAL_FILE: &str = "occurrences.jsonl";
const JOURNAL_LOCK_FILE: &str = "occurrences.lock";

/// How loudly a reminder may deliver. `Mute` suppresses delivery entirely
/// (journaled as `suppressed`, so the occurrence is spent). The other
/// levels map onto [`crate::types::NotificationUrgency`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderUrgency {
    Mute,
    Info,
    Attention,
    Urgent,
}

impl ReminderUrgency {
    pub(crate) fn as_notification(self) -> Option<crate::types::NotificationUrgency> {
        match self {
            ReminderUrgency::Mute => None,
            ReminderUrgency::Info => Some(crate::types::NotificationUrgency::Info),
            ReminderUrgency::Attention => Some(crate::types::NotificationUrgency::Attention),
            ReminderUrgency::Urgent => Some(crate::types::NotificationUrgency::Urgent),
        }
    }
}

/// Owner-controlled quiet hours, minutes since local midnight. A window
/// may cross midnight (`start > end`, e.g. 22:00–08:00). Within the
/// window nothing delivers — every pending occurrence (urgent included:
/// the push is a phone nudge, and 03:00 is 03:00) defers to the window's
/// end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    pub start_min: u16,
    pub end_min: u16,
}

impl QuietHours {
    pub(crate) fn contains(&self, minute_of_day: u16) -> bool {
        if self.start_min == self.end_min {
            return false; // zero-length window
        }
        if self.start_min < self.end_min {
            (self.start_min..self.end_min).contains(&minute_of_day)
        } else {
            minute_of_day >= self.start_min || minute_of_day < self.end_min
        }
    }

    /// Milliseconds from `now` until the window ends, given the current
    /// local minute-of-day; `None` when `now` is outside the window.
    /// Second-level precision is deliberately ignored (delivery within
    /// the right minute is enough for a reminder).
    pub(crate) fn ms_until_end(&self, now_minute_of_day: u16) -> Option<u64> {
        if !self.contains(now_minute_of_day) {
            return None;
        }
        let minutes_left = if now_minute_of_day < self.end_min {
            self.end_min - now_minute_of_day
        } else {
            (24 * 60 - now_minute_of_day) + self.end_min
        };
        Some(u64::from(minutes_left) * 60_000)
    }
}

fn default_true() -> bool {
    true
}
fn default_urgency() -> ReminderUrgency {
    ReminderUrgency::Attention
}
fn default_staleness_hours() -> u32 {
    12
}

/// The persisted policy. Every field has a serde default so the file can
/// be sparse and older files survive additive evolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderPolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<QuietHours>,
    #[serde(default = "default_urgency")]
    pub default_urgency: ReminderUrgency,
    /// How long past its due instant a missed reminder still fires
    /// individually on wake; older ones degrade into one digest entry.
    #[serde(default = "default_staleness_hours")]
    pub staleness_hours: u32,
    /// Per-item urgency overrides (the owner's per-item ceiling/mute),
    /// keyed by item id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub item_urgency: BTreeMap<String, ReminderUrgency>,
}

impl Default for ReminderPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            quiet_hours: None,
            default_urgency: default_urgency(),
            staleness_hours: default_staleness_hours(),
            item_urgency: BTreeMap::new(),
        }
    }
}

impl ReminderPolicy {
    pub(crate) fn urgency_for(&self, item_id: &str) -> ReminderUrgency {
        self.item_urgency
            .get(item_id)
            .copied()
            .unwrap_or(self.default_urgency)
    }

    pub(crate) fn staleness_ms(&self) -> u64 {
        u64::from(self.staleness_hours) * 3_600_000
    }
}

/// Merge-patch for the policy route: absent = keep; `quiet_hours: null`
/// clears; `item_urgency` entries merge per key with `null` removing.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReminderPolicyPatch {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, with = "super::types::double_option")]
    pub quiet_hours: Option<Option<QuietHours>>,
    #[serde(default)]
    pub default_urgency: Option<ReminderUrgency>,
    #[serde(default)]
    pub staleness_hours: Option<u32>,
    #[serde(default)]
    pub item_urgency: Option<BTreeMap<String, Option<ReminderUrgency>>>,
}

impl ReminderPolicyPatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.quiet_hours.is_none()
            && self.default_urgency.is_none()
            && self.staleness_hours.is_none()
            && self.item_urgency.is_none()
    }

    pub(crate) fn apply(self, policy: &mut ReminderPolicy) {
        if let Some(enabled) = self.enabled {
            policy.enabled = enabled;
        }
        if let Some(quiet) = self.quiet_hours {
            policy.quiet_hours = quiet;
        }
        if let Some(urgency) = self.default_urgency {
            policy.default_urgency = urgency;
        }
        if let Some(hours) = self.staleness_hours {
            policy.staleness_hours = hours.clamp(1, 24 * 14);
        }
        if let Some(entries) = self.item_urgency {
            for (id, level) in entries {
                match level {
                    Some(level) => {
                        policy.item_urgency.insert(id, level);
                    }
                    None => {
                        policy.item_urgency.remove(&id);
                    }
                }
            }
        }
    }
}

/// Load/save seam for the policy file. All paths explicit (tempdirs in
/// tests); a malformed file logs and falls back to defaults rather than
/// killing reminders.
pub(crate) struct ReminderPolicyStore {
    path: PathBuf,
    policy: ReminderPolicy,
}

impl ReminderPolicyStore {
    pub(crate) fn open(dir: &Path) -> Self {
        let path = dir.join(POLICY_FILE);
        let policy = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
                eprintln!("[agenda] reminder policy unreadable ({err}); using defaults");
                ReminderPolicy::default()
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ReminderPolicy::default(),
            Err(err) => {
                eprintln!("[agenda] reminder policy unreadable ({err}); using defaults");
                ReminderPolicy::default()
            }
        };
        Self { path, policy }
    }

    pub(crate) fn policy(&self) -> &ReminderPolicy {
        &self.policy
    }

    /// Apply a patch and persist atomically (write-temp + rename).
    pub(crate) fn update(
        &mut self,
        patch: ReminderPolicyPatch,
    ) -> std::io::Result<&ReminderPolicy> {
        patch.apply(&mut self.policy);
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.policy)
            .map_err(|err| std::io::Error::other(format!("encode reminder policy: {err}")))?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(&self.policy)
    }
}

/// Stable occurrence identity — see the module docs for the RFC mapping.
pub(crate) fn occurrence_id(item_id: &str, due_ms: u64) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"reminder\0");
    hasher.update(item_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(due_ms.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// One journal line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OccurrenceRecord {
    pub(crate) v: u32,
    pub(crate) at_ms: u64,
    pub(crate) occurrence_id: String,
    pub(crate) item_id: String,
    pub(crate) due_ms: u64,
    pub(crate) state: OccurrenceState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) urgency: Option<ReminderUrgency>,
    /// The spawned session, on `started` records (A5 scheduled sessions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_id: Option<String>,
    /// Scheduler-lease generation held by the writing daemon (Track HS
    /// stamping). Absent on legacy rows and rows written without the
    /// lease. Journal-side only — the HS intake's Q3 guardrail keeps the
    /// op-log vocabulary free of this field. The compat rails, stated
    /// truly (AO ruling R3): the durable op enum tolerates unknown
    /// FIELDS additively (the `Add.ask` / `Answer.structured`
    /// precedents) and skips unknown VARIANTS whole-line (`KNOWN_OPS`);
    /// `deny_unknown_fields` guards the wire `AgendaCommand` alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) generation: Option<u64>,
    /// The writing daemon's boot id (Track HS stamping): what boot-
    /// recovery scoping (HS2) probes for liveness before declaring a
    /// foreign `started` row unknown. Absent on legacy rows, which keep
    /// today's recover-at-boot semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_id: Option<String>,
    /// Track AO regeneration ordinal, display-only: k>0 marks a bounded
    /// auto-retry of a triggered cause. Absent on attempt-0 and every
    /// legacy row; identity lives in the occurrence id (the retry
    /// segment), never here — the fold ignores it, the raw pages serve
    /// it verbatim (the additive-field freedom this journal's HS
    /// `generation`/`boot_id` precedent proved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) attempt: Option<u32>,
}

/// Writer identity stamped onto journal rows (Track HS): set once per
/// scheduler boot and refreshed when the lease role changes (HS2's
/// poll-acquire). Additive JSON — older builds' folds ignore the fields
/// by serde default, and the raw occurrences page serves them verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JournalStamp {
    pub(crate) boot_id: String,
    /// The held lease generation; `None` while writing without the lease.
    pub(crate) generation: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OccurrenceState {
    /// Fsync'd intent to act — precedes every delivery/spawn attempt.
    Prepared,
    /// Delivered through the ladder (terminal; reminders).
    Delivered,
    /// Spent without delivery: muted item or reminders disabled (terminal).
    Suppressed,
    /// Missed its window: digest entry (reminders) or never-spawned
    /// scheduled session (terminal).
    Missed,
    /// Scheduled session dispatched; the session id is on the record.
    /// Non-terminal: a completion record follows.
    Started,
    /// The spawned session finished (terminal; RFC §7.5).
    Completed,
    /// The spawn or session failed (terminal).
    Failed,
    /// The executor lost sight of the occurrence — crashed pre-launch
    /// confirmation or restarted mid-run. Fail-closed terminal per RFC
    /// §7.5. The time lane never auto-retries it (the owner re-approves
    /// to reschedule); a TRIGGERED cause regenerates a bounded
    /// successor attempt (Track AO §2.5 — the crashed-cause rider's
    /// deliberate amendment).
    Unknown,
}

impl OccurrenceState {
    fn is_terminal(self) -> bool {
        !matches!(self, OccurrenceState::Prepared | OccurrenceState::Started)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OccurrenceProgress {
    pub(crate) prepared: bool,
    /// Session id from a `started` record, while no terminal followed.
    /// Last wins: a resume-lineage re-key journals a fresh `started` row
    /// naming the successor, so recovery and attribution follow the tip.
    pub(crate) started: Option<String>,
    /// EVERY session id a `started` row ever named, in order — the
    /// loop-exclusion source: a lineage re-key must not drop the
    /// original session from [`OccurrenceJournal::started_sessions_for_item`]
    /// (items it parked before the supersede would otherwise re-fire the
    /// effect that spawned it).
    pub(crate) started_history: Vec<String>,
    pub(crate) terminal: Option<OccurrenceState>,
    /// The owning item, retained from the journal rows so boot recovery
    /// can write a fail-closed outcome back to the item even for
    /// occurrences that never got past `prepared` (a dispatch lost with
    /// the process — no `started` row, no `last_run` lineage to match).
    pub(crate) item_id: Option<String>,
    /// The boot id stamped on the last non-terminal (`prepared`/`started`)
    /// row — whose daemon was driving this occurrence. Recovery scoping
    /// (Track HS2) probes its liveness before fail-closing the occurrence.
    /// Last non-terminal row wins, `None` included: a stampless row from a
    /// pre-stamping build downgrades the occurrence to legacy boot-time
    /// semantics — the fail-closed direction for mixed-version homes.
    pub(crate) writer_boot_id: Option<String>,
    /// Track AO regeneration ordinal, retained from the last row that
    /// carried one — DISPLAY-ONLY (the run-line/grid "attempt N" copy):
    /// identity lives in the occurrence id's retry segment, and no
    /// planner or recovery decision reads this. Recovery rows carry no
    /// stamp and never clear it.
    pub(crate) attempt: Option<u32>,
}

/// One row of [`OccurrenceJournal::started_unresolved`].
pub(crate) struct StartedUnresolved {
    pub(crate) occurrence_id: String,
    /// The started session (the lineage tip under a resume re-key).
    pub(crate) session_id: Option<String>,
    /// See [`OccurrenceProgress::writer_boot_id`].
    pub(crate) writer_boot_id: Option<String>,
}

/// One row of [`OccurrenceJournal::prepared_unresolved`].
pub(crate) struct PreparedUnresolved {
    pub(crate) occurrence_id: String,
    /// The owning item, when the journal rows retained it.
    pub(crate) item_id: Option<String>,
    /// See [`OccurrenceProgress::writer_boot_id`].
    pub(crate) writer_boot_id: Option<String>,
}

/// One session's journal-derived source linkage — the grid envelope's
/// agenda block ([`OccurrenceJournal::session_links`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionOccurrenceLink {
    pub(crate) occurrence_id: String,
    pub(crate) item_id: String,
    /// `Started` until a terminal row lands, then that terminal. The
    /// occurrence's state speaks for every lineage member: a resume
    /// re-key appends the successor's `started` row without
    /// un-attributing the original, and the one terminal that follows
    /// the lineage tip resolves the whole occurrence.
    pub(crate) state: OccurrenceState,
    /// This session's place in the occurrence's resume lineage (Track
    /// AO §2.8): `Tip` = the session the next terminal resolves
    /// through; `Superseded` = an earlier lineage member a re-key
    /// replaced. Derived from the same journal rows the scheduler
    /// trusts — never a second resolver.
    pub(crate) lineage_role: SessionLineageRole,
    /// The occurrence's Track AO regeneration ordinal (display-only
    /// fold retention), when it is a bounded auto-retry.
    pub(crate) attempt: Option<u32>,
}

/// A session's place in its occurrence's resume lineage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionLineageRole {
    Tip,
    Superseded,
}

impl SessionLineageRole {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SessionLineageRole::Tip => "tip",
            SessionLineageRole::Superseded => "superseded",
        }
    }
}

const JOURNAL_PREFIX_CHECK_LEN: usize = 64;

/// File identity for incremental journal convergence: detects atomic
/// replacement (inode change on Unix) and same-length in-place rewrites
/// (mtime change), so `refresh_if_stale` only folds appended tails when
/// the underlying file is provably a pure append.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JournalFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    mtime: Option<std::time::SystemTime>,
}

impl JournalFileIdentity {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                mtime: meta.modified().ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                mtime: meta.modified().ok(),
            }
        }
    }

    fn same_file(self, other: Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == other.dev && self.ino == other.ino
        }
        #[cfg(not(unix))]
        {
            let _ = other;
            true
        }
    }
}

/// The append-only delivery ledger. `prepare` records are fsync'd — the
/// brief's "journal fsync'd before delivery" is load-bearing for the
/// at-least-once contract.
pub(crate) struct OccurrenceJournal {
    path: PathBuf,
    file: std::fs::File,
    /// Cross-process append lock. The active-scheduler lease prevents two
    /// planners, but a draining predecessor and its successor can both
    /// journal in-flight write-backs during handover.
    append_lock: std::fs::File,
    state: BTreeMap<String, OccurrenceProgress>,
    folded_len: u64,
    /// Identity `(dev, ino, mtime)` of the file snapshot reflected in `state`.
    file_id: Option<JournalFileIdentity>,
    /// First up to `JOURNAL_PREFIX_CHECK_LEN` bytes of the folded file,
    /// verified before incremental suffix reads to detect in-place rewrites.
    prefix_buf: [u8; JOURNAL_PREFIX_CHECK_LEN],
    prefix_len: usize,
    /// True when the last folded non-empty file did not end with `\n`
    /// (crash-torn or in-flight tail), forcing a full refold on next growth.
    has_unterminated_tail: bool,
    /// Max lease generation observed across every folded row — the Q1
    /// reseed floor ([`journal_generation_floor`]): lease acquisition
    /// never mints a generation at or below what rows already record,
    /// even with the sidecar deleted or corrupt.
    max_generation: u64,
    /// Writer identity stamped onto appended rows, when set (Track HS).
    stamp: Option<JournalStamp>,
}

impl OccurrenceJournal {
    pub(crate) fn open(dir: &Path) -> std::io::Result<Self> {
        use std::io::Read as _;

        std::fs::create_dir_all(dir)?;
        let path = dir.join(JOURNAL_FILE);
        let append_lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(JOURNAL_LOCK_FILE))?;
        let file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&path)?;
        let mut reader = std::fs::File::open(&path)?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        let file_id = reader
            .metadata()
            .ok()
            .map(|meta| JournalFileIdentity::from_meta(&meta));
        let (state, folded_len, max_generation) = fold_journal(&bytes);
        let mut prefix_buf = [0u8; JOURNAL_PREFIX_CHECK_LEN];
        let prefix_len = bytes.len().min(JOURNAL_PREFIX_CHECK_LEN);
        prefix_buf[..prefix_len].copy_from_slice(&bytes[..prefix_len]);
        let has_unterminated_tail = !bytes.is_empty() && bytes.last() != Some(&b'\n');
        Ok(Self {
            path,
            file,
            append_lock,
            state,
            folded_len,
            file_id,
            prefix_buf,
            prefix_len,
            has_unterminated_tail,
            max_generation,
            stamp: None,
        })
    }

    fn set_prefix_from_full(&mut self, bytes: &[u8]) {
        let n = bytes.len().min(JOURNAL_PREFIX_CHECK_LEN);
        self.prefix_buf[..n].copy_from_slice(&bytes[..n]);
        self.prefix_len = n;
    }

    fn extend_prefix_with_suffix(&mut self, suffix: &[u8]) {
        if self.prefix_len < JOURNAL_PREFIX_CHECK_LEN {
            let need = JOURNAL_PREFIX_CHECK_LEN - self.prefix_len;
            let take = suffix.len().min(need);
            self.prefix_buf[self.prefix_len..self.prefix_len + take]
                .copy_from_slice(&suffix[..take]);
            self.prefix_len += take;
        }
    }

    fn apply_full_fold(&mut self, bytes: &[u8], file_id: Option<JournalFileIdentity>) {
        let (state, folded_len, max_generation) = fold_journal(bytes);
        self.state = state;
        self.folded_len = folded_len;
        self.file_id = file_id;
        self.set_prefix_from_full(bytes);
        self.has_unterminated_tail = !bytes.is_empty() && bytes.last() != Some(&b'\n');
        self.max_generation = max_generation;
    }

    /// Install (or refresh) the writer stamp: appends fill their
    /// `generation`/`boot_id` from it when the record carries none. Set
    /// at scheduler boot; refreshed when the lease role changes (HS2).
    pub(crate) fn set_stamp(&mut self, stamp: Option<JournalStamp>) {
        self.stamp = stamp;
    }

    /// See [`journal_generation_floor`]; the live view of the same floor.
    /// The secondary poll-acquire lane feeds this to lease acquisition
    /// instead of re-folding the file (HS1 ruling note).
    pub(crate) fn max_generation(&self) -> u64 {
        self.max_generation
    }

    pub(crate) fn progress(&self, occurrence_id: &str) -> OccurrenceProgress {
        self.state.get(occurrence_id).cloned().unwrap_or_default()
    }

    /// Session ids this item's occurrences have STARTED with, from the
    /// journal fold — the verified-attribution loop-exclusion key
    /// (Track T, T0 ruling 7 direct branch): an item parked by one of
    /// these sessions never re-fires this item's effect. Every session a
    /// `started` row EVER named counts (a resume-lineage re-key appends
    /// the successor without un-attributing the superseded original).
    /// Durable across restarts because the journal is; keyed on the
    /// gate-resolved session id the write-back recorded, never on
    /// `--source` or any text a mandate controls.
    pub(crate) fn started_sessions_for_item(
        &self,
        item_id: &str,
    ) -> std::collections::BTreeSet<String> {
        self.state
            .values()
            .filter(|progress| progress.item_id.as_deref() == Some(item_id))
            .flat_map(|progress| progress.started_history.iter().cloned())
            .collect()
    }

    /// Reverse fold for the session catalog's grid envelope: every
    /// session id any `started` row ever named → its occurrence, owning
    /// item, and the occurrence's current state. The whole resume
    /// lineage maps to one occurrence (see
    /// [`Self::started_sessions_for_item`] on why history, not tip).
    /// Rows that never retained an item id (boot-recovery unknowns) are
    /// unattributable and skipped.
    pub(crate) fn session_links(&self) -> std::collections::HashMap<String, SessionOccurrenceLink> {
        let mut links = std::collections::HashMap::new();
        for (occurrence_id, progress) in &self.state {
            let Some(item_id) = progress
                .item_id
                .as_deref()
                .filter(|item_id| !item_id.is_empty())
            else {
                continue;
            };
            let state = progress.terminal.unwrap_or(OccurrenceState::Started);
            for session_id in &progress.started_history {
                // The tip is the LAST `started` row's session — exactly
                // what the fold's last-wins `started` field holds,
                // terminal or not (the terminal arm never clears it).
                let lineage_role = if progress.started.as_deref() == Some(session_id.as_str()) {
                    SessionLineageRole::Tip
                } else {
                    SessionLineageRole::Superseded
                };
                links.insert(
                    session_id.clone(),
                    SessionOccurrenceLink {
                        occurrence_id: occurrence_id.clone(),
                        item_id: item_id.to_string(),
                        state,
                        lineage_role,
                        attempt: progress.attempt,
                    },
                );
            }
        }
        links
    }

    /// True while any session occurrence of this item is `started` with no
    /// terminal record — the journal-derived no-overlap hold. The journal
    /// is the one record of a live firing that survives a manifest
    /// re-propose: the fold replaces the effect object, and a re-approval's
    /// fresh digest mints occurrence ids the per-occurrence dedup has never
    /// seen, so effect state alone goes blind mid-swap. Never a wedge:
    /// every `started` row resolves through the write-back's terminal or
    /// the boot/lag passes' fail-closed `unknown`.
    pub(crate) fn started_unresolved_for_item(&self, item_id: &str) -> bool {
        self.state.values().any(|progress| {
            progress.item_id.as_deref() == Some(item_id)
                && progress.started.is_some()
                && progress.terminal.is_none()
        })
    }

    /// Occurrences with a `prepared` record but no terminal one — a crash
    /// interrupted delivery; at-least-once means they retry. (The planner
    /// derives retries from item state; this is the test/diagnostic view.)
    #[cfg(test)]
    pub(crate) fn unresolved(&self) -> Vec<String> {
        self.state
            .iter()
            .filter(|(_, progress)| progress.prepared && progress.terminal.is_none())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// `started` occurrences with no terminal record — sessions some
    /// executor launched and lost sight of. Recovery scoping (Track HS2)
    /// decides per row, on `writer_boot_id` liveness, whether it may
    /// fail-close the occurrence to `Unknown` (RFC §7.5) or must leave it
    /// to the live daemon still driving it.
    pub(crate) fn started_unresolved(&self) -> Vec<StartedUnresolved> {
        self.state
            .iter()
            .filter(|(_, progress)| progress.started.is_some() && progress.terminal.is_none())
            .map(|(id, progress)| StartedUnresolved {
                occurrence_id: id.clone(),
                session_id: progress.started.clone(),
                writer_boot_id: progress.writer_boot_id.clone(),
            })
            .collect()
    }

    /// Occurrences a process dispatched but never got a receipt for:
    /// `prepared`, no `started`, no terminal — the lost-dispatch shape
    /// (the StartTask died with the process, or is still in the writer's
    /// retry window). Paired with the owning item id retained from the
    /// journal rows, and the writer's boot id for recovery scoping.
    pub(crate) fn prepared_unresolved(&self) -> Vec<PreparedUnresolved> {
        self.state
            .iter()
            .filter(|(_, progress)| {
                progress.prepared && progress.started.is_none() && progress.terminal.is_none()
            })
            .map(|(id, progress)| PreparedUnresolved {
                occurrence_id: id.clone(),
                item_id: progress.item_id.clone(),
                writer_boot_id: progress.writer_boot_id.clone(),
            })
            .collect()
    }

    /// Append one record. `prepared` records are fsync'd to disk before
    /// returning; terminal records flush (an unflushed terminal record
    /// costs at worst one duplicate delivery, which at-least-once allows).
    /// A set writer stamp fills `generation`/`boot_id` where the record
    /// carries none — construction sites stay stamp-agnostic.
    pub(crate) fn append(&mut self, record: &OccurrenceRecord) -> std::io::Result<()> {
        // The scheduler lease serializes planning, not write-backs: a
        // draining predecessor continues recording its in-flight sessions
        // after the successor acquires the lease. Serialize the complete
        // refresh/repair/append transaction across those writers so a
        // successor can never mistake a live predecessor's prefix for a
        // crash-torn tail.
        std::fs::File::lock(&self.append_lock)?;
        let result = self.append_locked(record);
        let unlock = std::fs::File::unlock(&self.append_lock);
        match result {
            Err(err) => {
                let _ = unlock;
                Err(err)
            }
            Ok(()) => {
                unlock?;
                Ok(())
            }
        }
    }

    fn append_locked(&mut self, record: &OccurrenceRecord) -> std::io::Result<()> {
        use std::io::Read as _;

        // Readers deliberately withhold an unterminated tail because it
        // may be another thread's in-flight append. Occurrence writes are
        // serialized by `append_lock`, so the next lock holder is the safe
        // place to seal a crash-torn tail before adding a fresh record.
        // Refresh first so our fold absorbs any complete rows a previous
        // writer landed.
        self.refresh_if_stale()?;
        if self.file_id.is_none() {
            self.file = std::fs::File::options()
                .create(true)
                .append(true)
                .open(&self.path)?;
        }
        if self.terminate_torn_tail()? {
            let mut reader = std::fs::File::open(&self.path)?;
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes)?;
            let file_id = reader
                .metadata()
                .ok()
                .map(|meta| JournalFileIdentity::from_meta(&meta));
            self.apply_full_fold(&bytes, file_id);
        }

        let stamped;
        let record = match &self.stamp {
            Some(stamp) if record.generation.is_none() || record.boot_id.is_none() => {
                let mut filled = record.clone();
                if filled.boot_id.is_none() {
                    filled.boot_id = Some(stamp.boot_id.clone());
                }
                if filled.generation.is_none() {
                    filled.generation = stamp.generation;
                }
                stamped = filled;
                &stamped
            }
            _ => record,
        };
        let mut line = serde_json::to_string(record)
            .map_err(|err| std::io::Error::other(format!("encode occurrence: {err}")))?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        if record.state.is_terminal() {
            self.file.flush()?;
        } else {
            self.file.sync_data()?;
        }
        self.extend_prefix_with_suffix(line.as_bytes());
        self.folded_len += line.len() as u64;
        self.has_unterminated_tail = false;
        if let Ok(meta) = self.file.metadata() {
            self.file_id = Some(JournalFileIdentity::from_meta(&meta));
        }
        if let Some(generation) = record.generation {
            self.max_generation = self.max_generation.max(generation);
        }
        fold_record_into(
            self.state.entry(record.occurrence_id.clone()).or_default(),
            record,
        );
        Ok(())
    }

    /// Put the next append on a fresh line after a crash-torn tail. Returns
    /// whether a separator was written so the caller can refold the now
    /// complete final line before folding its new record.
    fn terminate_torn_tail(&mut self) -> std::io::Result<bool> {
        use std::io::{Read as _, Seek as _};

        let len = match std::fs::metadata(&self.path) {
            Ok(meta) => meta.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => return Err(err),
        };
        if len == 0 {
            return Ok(false);
        }
        let mut reader = std::fs::File::open(&self.path)?;
        reader.seek(std::io::SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        reader.read_exact(&mut last)?;
        if last[0] == b'\n' {
            return Ok(false);
        }
        self.file.write_all(b"\n")?;
        self.file.flush()?;
        Ok(true)
    }

    /// Converge with appends made by another co-homed daemon or reader
    /// handle (same pattern as `AgendaStore::refresh_if_stale`). Pure
    /// appends fold incrementally from `self.folded_len`; truncation,
    /// in-place rewrite, inode replacement, or a previously unterminated
    /// tail falls back to a full refold from byte 0.
    pub(crate) fn refresh_if_stale(&mut self) -> std::io::Result<()> {
        use std::io::{Read as _, Seek as _};

        let meta = match std::fs::metadata(&self.path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if self.folded_len != 0 || !self.state.is_empty() || self.file_id.is_some() {
                    self.apply_full_fold(&[], None);
                }
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let disk_len = meta.len();
        let disk_id = JournalFileIdentity::from_meta(&meta);
        if disk_len == self.folded_len && self.file_id == Some(disk_id) {
            return Ok(());
        }

        let same_file = self.file_id.is_some_and(|prev| prev.same_file(disk_id));
        if !same_file {
            self.file = std::fs::File::options()
                .create(true)
                .append(true)
                .open(&self.path)?;
        }

        if same_file
            && disk_len > self.folded_len
            && self.folded_len > 0
            && !self.has_unterminated_tail
        {
            let mut reader = std::fs::File::open(&self.path)?;
            let reader_meta = reader.metadata()?;
            let reader_id = JournalFileIdentity::from_meta(&reader_meta);
            let reader_len = reader_meta.len();
            if self.file_id.is_some_and(|prev| prev.same_file(reader_id))
                && reader_len >= self.folded_len
            {
                let mut check = [0u8; JOURNAL_PREFIX_CHECK_LEN];
                let prefix_matches = reader.read_exact(&mut check[..self.prefix_len]).is_ok()
                    && check[..self.prefix_len] == self.prefix_buf[..self.prefix_len];
                if prefix_matches {
                    reader.seek(std::io::SeekFrom::Start(self.folded_len))?;
                    let mut suffix =
                        Vec::with_capacity(reader_len.saturating_sub(self.folded_len) as usize);
                    reader.read_to_end(&mut suffix)?;
                    if !suffix.is_empty() {
                        let post_id = reader
                            .metadata()
                            .ok()
                            .map(|m| JournalFileIdentity::from_meta(&m))
                            .unwrap_or(reader_id);
                        fold_lines_into(&suffix, &mut self.state, &mut self.max_generation);
                        self.extend_prefix_with_suffix(&suffix);
                        self.folded_len += suffix.len() as u64;
                        self.has_unterminated_tail = suffix.last() != Some(&b'\n');
                        self.file_id = Some(post_id);
                        return Ok(());
                    }
                }
            }
        }

        let mut reader = std::fs::File::open(&self.path)?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        let final_id = reader
            .metadata()
            .ok()
            .map(|m| JournalFileIdentity::from_meta(&m))
            .or(Some(disk_id));
        self.apply_full_fold(&bytes, final_id);
        Ok(())
    }

    /// One page of the raw journal (read-only; `GET /api/agenda/occurrences`).
    ///
    /// `since` is a 0-based line cursor into `occurrences.jsonl`. The
    /// journal is append-only — nothing in the daemon compacts, truncates,
    /// or rewrites it (the writers are [`Self::append`]'s single
    /// whole-line `write_all` and the torn-tail `\n` terminators in
    /// [`Self::open`]/[`Self::refresh_if_stale`], which never add a line)
    /// — so a line index is a stable sequence number, and external
    /// tampering that shrinks the file surfaces as `log_len` dropping
    /// below the cursor.
    ///
    /// The fold's skip-don't-brick rule extends to reads: a line
    /// [`fold_journal`] cannot fold (a newer build's record shape) is
    /// still served VERBATIM with `known:false` — this build never hides
    /// delivery history it cannot parse; a line that is not JSON at all
    /// is served as `{"seq":N,"known":false,"unparseable":true,"raw":…}`.
    /// `item` filters on the raw line's `item_id` field (unknown shapes
    /// included); lines without one are excluded under the filter.
    /// Whitespace-only lines keep their seq slot but are never served.
    ///
    /// Torn reads: the scheduler writes a complete line through an
    /// `O_APPEND` handle, but a concurrent reader may still open the file
    /// between bytes becoming visible and the final newline. Therefore an
    /// unterminated final line is withheld: it may be an in-flight append,
    /// and exposing it would invent transient corrupt history. A
    /// crash-torn tail becomes `unparseable` history after the next writer
    /// safely seals it before appending a new record.
    /// The caller's lock (`AgendaHandle`'s journal mutex) additionally
    /// serializes this read against our own terminator writes.
    pub(crate) fn read_page(
        &mut self,
        since: u64,
        item: Option<&str>,
        limit: usize,
    ) -> std::io::Result<AgendaOccurrencesPage> {
        // Converge first (terminates a foreign torn tail), like every
        // other read through this instance.
        self.refresh_if_stale()?;
        let limit = limit.clamp(1, AGENDA_OCCURRENCES_MAX_LIMIT);
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        let text = String::from_utf8_lossy(complete_journal_prefix(&bytes));
        let mut occurrences: Vec<serde_json::Value> = Vec::new();
        let mut log_len = 0u64;
        // The first seq the scan did not consume; log_len unless the
        // page filled mid-log.
        let mut next_since: Option<u64> = None;
        for (index, raw_line) in text.lines().enumerate() {
            let seq = index as u64;
            log_len = seq + 1;
            if next_since.is_some() || seq < since {
                continue;
            }
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let entry = match serde_json::from_str::<serde_json::Value>(line) {
                Ok(value) => {
                    if let Some(want) = item {
                        let referenced = value.get("item_id").and_then(serde_json::Value::as_str);
                        if referenced != Some(want) {
                            continue;
                        }
                    }
                    // Known = this build's fold parses it — exactly the
                    // predicate `fold_journal` folds with.
                    let known = serde_json::from_str::<OccurrenceRecord>(line).is_ok();
                    serde_json::json!({ "seq": seq, "known": known, "record": value })
                }
                Err(_) => {
                    if item.is_some() {
                        continue; // no item_id — excluded under the filter
                    }
                    serde_json::json!({
                        "seq": seq,
                        "known": false,
                        "unparseable": true,
                        "raw": line,
                    })
                }
            };
            occurrences.push(entry);
            if occurrences.len() >= limit {
                next_since = Some(seq + 1);
            }
        }
        Ok(AgendaOccurrencesPage {
            occurrences,
            next_since: next_since.unwrap_or(log_len),
            log_len,
            filtered: item.is_some(),
        })
    }
}

/// Default page size for [`OccurrenceJournal::read_page`] when the caller
/// names none; the clamp ceiling is [`AGENDA_OCCURRENCES_MAX_LIMIT`].
pub(crate) const AGENDA_OCCURRENCES_DEFAULT_LIMIT: usize = 500;
/// Hard page-size ceiling for [`OccurrenceJournal::read_page`].
pub(crate) const AGENDA_OCCURRENCES_MAX_LIMIT: usize = 2000;

/// One page of the raw occurrence journal, as
/// `GET /api/agenda/occurrences` serves it. Serializes to exactly the
/// response body:
/// `{"occurrences":[…],"next_since":…,"log_len":…,"filtered":…}`.
#[derive(Debug, serde::Serialize)]
pub(crate) struct AgendaOccurrencesPage {
    /// Served entries, in journal order. Each is
    /// `{"seq":N,"known":bool,"record":<the line's JSON, verbatim>}`, or
    /// `{"seq":N,"known":false,"unparseable":true,"raw":"<line>"}` for a
    /// line that is not JSON at all.
    pub(crate) occurrences: Vec<serde_json::Value>,
    /// Resume cursor: the first seq this scan did not consume — last
    /// returned seq + 1 when the page filled, otherwise `log_len`.
    pub(crate) next_since: u64,
    /// Total lines in the journal right now. A value below a client's
    /// cursor means the append-only contract was broken externally.
    pub(crate) log_len: u64,
    /// True when an `item` filter was applied to this page.
    pub(crate) filtered: bool,
}

fn fold_record_into(entry: &mut OccurrenceProgress, record: &OccurrenceRecord) {
    if !record.item_id.is_empty() && entry.item_id.is_none() {
        entry.item_id = Some(record.item_id.clone());
    }
    if record.attempt.is_some() {
        entry.attempt = record.attempt;
    }
    match record.state {
        OccurrenceState::Prepared => {
            entry.prepared = true;
            entry.writer_boot_id = record.boot_id.clone();
        }
        OccurrenceState::Started => {
            entry.prepared = true;
            entry.started = record.session_id.clone();
            entry.writer_boot_id = record.boot_id.clone();
            // A later `started` re-opens the occurrence: the work
            // continues under a successor session (the boot-readopt
            // watch re-keying past recovery's fail-closed `Unknown`),
            // so the newest state wins — the row is unresolved again,
            // holds its item's no-overlap gate, and its successor's
            // terminal will close it. Ordered folds make this safe:
            // every pre-readopt writer only ever appended `started`
            // before a terminal.
            entry.terminal = None;
            if let Some(session_id) = record.session_id.as_ref() {
                if !entry.started_history.contains(session_id) {
                    entry.started_history.push(session_id.clone());
                }
            }
        }
        state => entry.terminal = Some(state),
    }
}

fn fold_lines_into(
    bytes: &[u8],
    state: &mut BTreeMap<String, OccurrenceProgress>,
    max_generation: &mut u64,
) {
    // A fully encoded final record is safe to fold even before its newline
    // becomes visible. A genuinely partial record fails the typed parse and
    // is retried when the file grows; unlike the raw serving lane, the fold
    // has no cursor slot to expose prematurely.
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<OccurrenceRecord>(line) {
            Ok(record) => {
                if let Some(generation) = record.generation {
                    *max_generation = (*max_generation).max(generation);
                }
                fold_record_into(
                    state.entry(record.occurrence_id.clone()).or_default(),
                    &record,
                );
            }
            Err(err) => {
                // Torn tail or foreign vocabulary: skip, never brick.
                eprintln!("[agenda] skipping occurrence line ({err}): {line}");
            }
        }
    }
}

fn fold_journal(bytes: &[u8]) -> (BTreeMap<String, OccurrenceProgress>, u64, u64) {
    let mut state: BTreeMap<String, OccurrenceProgress> = BTreeMap::new();
    let mut max_generation = 0u64;
    fold_lines_into(bytes, &mut state, &mut max_generation);
    (state, bytes.len() as u64, max_generation)
}

fn complete_journal_prefix(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(&[], |last_newline| &bytes[..=last_newline])
}

/// Max lease generation stamped on journal rows under `dir` — the Q1
/// reseed floor for lease acquisition. Static tolerant read: a missing
/// journal (or one with no stamped rows yet) floors at 0.
pub(crate) fn journal_generation_floor(dir: &Path) -> u64 {
    let bytes = match std::fs::read(dir.join(JOURNAL_FILE)) {
        Ok(bytes) => bytes,
        Err(_) => return 0,
    };
    fold_journal(&bytes).2
}

/// One deliverable occurrence, resolved against policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DueOccurrence {
    pub(crate) occurrence_id: String,
    pub(crate) item_id: String,
    pub(crate) title: String,
    pub(crate) due_ms: u64,
    pub(crate) urgency: ReminderUrgency,
}

/// One approved, due scheduled-session occurrence (A5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpawnOccurrence {
    pub(crate) occurrence_id: String,
    pub(crate) item_id: String,
    pub(crate) effect_id: String,
    pub(crate) goal: String,
    pub(crate) orchestrate: bool,
    /// This occurrence's own instant — for a standing series (G3-pre),
    /// the series/requested instant, not the manifest's first fire.
    pub(crate) fire_at_ms: u64,
    /// The manifest approval's instant — the spawn governor's second
    /// ordering key (due instant first, approval order second) when
    /// simultaneous dues stagger.
    pub(crate) approved_at_ms: u64,
    /// Standing-series occurrence (G3-pre): a missed instant resolves
    /// without the one-shot's "re-approve to reschedule" tail — the next
    /// instant needs no ceremony.
    pub(crate) recurring: bool,
    /// Interactive spawn (the manifest's additive flag): the session opens
    /// with the goal as its first user message and waits for the owner —
    /// composer parity — instead of running as an autonomous goal task.
    pub(crate) interactive: bool,
    /// Track AO regeneration ordinal: 0 = the original firing of this
    /// cause, k>0 = a bounded auto-retry (the identity carries the
    /// retry segment). Stamped onto journal rows as the additive
    /// display field — identity lives in the occurrence id alone.
    pub(crate) attempt: u32,
    /// The manifest's explicit project root, if the approval bound one.
    pub(crate) project_root: Option<String>,
    /// The manifest's owner-approved agent-launch pins, forwarded verbatim
    /// onto the spawn's StartTask. `None` = the legacy manifest shape
    /// (every launch field inherits the daemon default). Boxed as on the
    /// manifest (enum/struct-size hygiene only).
    pub(crate) agent_config: Option<Box<crate::event::AgentLaunchConfig>>,
    /// The parking session (item provenance) — the fallback the dispatcher
    /// resolves a project from when the manifest carries none.
    pub(crate) provenance_session_id: Option<String>,
    /// The `on_item_match` batch this firing carries (Track T): the
    /// matched item ids, empty for time-lane and `on_unblock`
    /// occurrences. Rides the fired session's goal prologue and the
    /// dispatch-time consumed-annotations — NEVER journal fields (rows
    /// stay shape-identical to cadence occurrences).
    pub(crate) matched_item_ids: Vec<String>,
    /// The manifest's hash-pinned binding refs (sealed refs), carried to
    /// the dispatcher for the fire-time seal check and the fired task's
    /// per-ref data lines.
    pub(crate) binding_refs: Vec<BindingRef>,
    /// Deterministic display name for the spawned session, derived from
    /// the firing's source ([`derive_spawn_session_name`]) and assigned
    /// through the existing session naming system at launch. `None` when
    /// the source title normalizes to nothing — the spawn stays unnamed
    /// (naming never blocks a firing).
    pub(crate) session_name: Option<String>,
}

/// Deterministic display name for an agenda-fired session, derived from
/// the firing's SOURCE — never model-generated. A workflow-node firing
/// (an `on_unblock`-triggered manifest on an item placed under a parent)
/// reads "<workflow title> - <node title>", the parent hub being the
/// workflow instance (Track T's stamped shape); every other firing takes
/// the item title alone, and an `on_unblock` node without a live parent
/// degrades to the same. Normalized through the naming system's own
/// rules so the launch path accepts the result verbatim; a title that
/// normalizes to nothing yields `None` (an unnamed spawn, never a failed
/// one). Titles are the only input, so the same item fires under the
/// same name every occurrence — window disambiguation stays with the
/// existing timestamps. Track AW seam: stamped definitions derive
/// "<definition name> - <node id>" HERE once they land — this function
/// is the single derivation point.
fn derive_spawn_session_name(
    item: &AgendaItem,
    trigger: Option<&super::types::TriggerSpec>,
    items: &[AgendaItem],
) -> Option<String> {
    let workflow_node = match trigger {
        Some(super::types::TriggerSpec::OnUnblock) => item
            .part_of
            .as_ref()
            .and_then(|placement| items.iter().find(|i| i.id == placement.parent_id))
            .map(|workflow| format!("{} - {}", workflow.title, item.title)),
        _ => None,
    };
    let raw = workflow_node.unwrap_or_else(|| item.title.clone());
    crate::session_names::normalize_session_name(&raw).ok()
}

/// Occurrence identity for a scheduled session: entry + effect + the
/// approved revision digest + identity instant — the RFC §7.5 shape. A
/// re-approved new revision is a new occurrence; a spent one never
/// refires. The identity instant is the series/one-shot/requested due
/// instance for time-lane occurrences and the RAW trigger cause for
/// triggered ones — scheduling floors (arm, cooldown) move when an
/// occurrence fires, never what it is called, so a floor that advances
/// cannot re-mint a spent cause.
///
/// `attempt` is Track AO's regeneration ordinal: attempt 0 hashes
/// EXACTLY the pre-AO bytes (every existing id, journal row, and
/// in-flight occurrence untouched — pinned by
/// `attempt_zero_identity_is_byte_stable`); attempt k>0 appends the
/// retry segment. The #617 law survives verbatim: a spent cause never
/// re-mints ITSELF — regeneration mints a distinct, stable, bounded
/// successor attempt of the same raw cause.
pub(crate) fn session_occurrence_id(
    item_id: &str,
    effect_id: &str,
    digest: &str,
    identity_ms: u64,
    attempt: u32,
) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"session\0");
    hasher.update(item_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(effect_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(digest.as_bytes());
    hasher.update(b"\0");
    hasher.update(identity_ms.to_string().as_bytes());
    if attempt > 0 {
        hasher.update(b"\0retry\0");
        hasher.update(attempt.to_string().as_bytes());
    }
    let out = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in out.iter().take(16) {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Track AO regeneration cap: total attempts a triggered cause gets —
/// the original plus its auto-retries. An integer tunable within single
/// digits at implementation (the ruled law is the WALK SHAPE: transport
/// terminals `failed`/`unknown` re-mint, anything else ends the family;
/// C-floor cooldown spaces attempts; suspension halts the walk; the cap
/// holds across streak resets because the journal rows never reset).
pub(crate) const MAX_CAUSE_REGENERATIONS: u32 = 3;

/// The attempt walk for one triggered cause (Track AO §2.5): find the
/// first unattempted ordinal, stepping past attempts whose TRANSPORT
/// terminal is `failed` or `unknown` — the two machine-verified wedge
/// classes. Attestation is never consulted (it feeds streaks and
/// surfaces, never the retry decision), so an attested-`blocked` run
/// rides its transport `completed` out of the family. Any other
/// terminal, or a live (`started`) attempt, ends the walk with nothing
/// to plan; the caller applies its own residue policy to the returned
/// progress (`prepared` crash residue: the planner's crashed lane, the
/// display twin's no-fire skip).
fn walk_cause_attempts(
    journal: &OccurrenceJournal,
    item_id: &str,
    effect_id: &str,
    digest: &str,
    cause_ms: u64,
) -> Option<(String, u32, OccurrenceProgress)> {
    for attempt in 0..MAX_CAUSE_REGENERATIONS {
        let occurrence_id = session_occurrence_id(item_id, effect_id, digest, cause_ms, attempt);
        let progress = journal.progress(&occurrence_id);
        match progress.terminal {
            Some(OccurrenceState::Failed) | Some(OccurrenceState::Unknown) => continue,
            Some(_) => return None,
            None if progress.started.is_some() => return None,
            None => return Some((occurrence_id, attempt, progress)),
        }
    }
    None
}

/// One trigger-bearing effect's current due state (Track T): when it
/// fires, what names it, and, for `on_item_match`, the batch it would
/// carry. Identity derives from the CAUSE, so the same cause yields the
/// same occurrence id across restarts, re-plans, and floor movement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TriggerDue {
    /// The scheduling instant: the cause, floored by arm + cooldown.
    pub(crate) due_ms: u64,
    /// The identity instant: the RAW cause (dependency completion /
    /// batch latest-arrival), never floored. The cooldown floor advances
    /// past every terminal, so identity keyed on `due_ms` re-minted the
    /// same spent cause once per cooldown, forever (the 2026-07-26 echo
    /// loop); keyed here, a spent cause stays spent and a genuinely new
    /// cause still fires no earlier than `due_ms`.
    pub(crate) cause_ms: u64,
    pub(crate) matched_item_ids: Vec<String>,
}

/// The trigger derivation, pure over the fold + journal-derived
/// exclusion set. ONE implementation shared by [`plan`] and
/// [`effect_planner_view`] (the differential pin covers the trigger
/// cases), mirroring the [`series_instants`] discipline.
///
/// Floors, in force for BOTH kinds: the ARM floor
/// `max(fire_at_ms, approval instant)` (T0 ruling 3 — causes before it
/// never fire, no retro-matching) and the COOLDOWN floor `last terminal
/// outcome + TRIGGER_COOLDOWN_MS` (T0 ruling 4 — the universal
/// per-effect refire rate cap; first fires have no prior terminal and
/// are unaffected). Both floors move `due_ms` only — `cause_ms` stays
/// raw, because occurrence identity derives from the cause and a floor
/// that advances (every terminal moves the cooldown) must never re-mint
/// a spent one.
pub(crate) fn trigger_due(
    items: &[AgendaItem],
    item: &AgendaItem,
    effect: &AgendaEffect,
    trigger: &super::types::TriggerSpec,
    approval_at_ms: u64,
    started_sessions: &std::collections::BTreeSet<String>,
) -> Option<TriggerDue> {
    let arm = effect.manifest.fire_at_ms.max(approval_at_ms);
    let floored = |cause: u64| trigger_floored_due(effect, approval_at_ms, cause);
    match trigger {
        super::types::TriggerSpec::OnUnblock => {
            // Every prerequisite Done. A retired or MISSING target does
            // NOT satisfy — the render rule, applied to firing
            // fail-closed. Empty relies_on is vacuously satisfied (the
            // workflow-start gesture): due = the arm floor.
            let mut cause = 0u64;
            for dep in &item.relies_on {
                let target = items.iter().find(|t| t.id == dep.target_id)?;
                if target.status != AgendaStatus::Done {
                    return None;
                }
                cause = cause.max(target.completed_ms.unwrap_or(target.updated_ms));
            }
            Some(TriggerDue {
                due_ms: floored(cause),
                cause_ms: cause,
                matched_item_ids: Vec::new(),
            })
        }
        super::types::TriggerSpec::OnItemMatch { item_kind, tags } => {
            let mut latest_arrival = 0u64;
            let mut matched: Vec<String> = Vec::new();
            for candidate in items {
                if candidate.id == item.id
                    || candidate.status != AgendaStatus::Open
                    || candidate.kind != *item_kind
                {
                    continue;
                }
                // New = arrival after the arm floor (no retro-matching
                // the backlog, T0 ruling 1).
                if candidate.provenance.created_ms <= arm {
                    continue;
                }
                if !tags.iter().all(|tag| candidate.tags.contains(tag)) {
                    continue;
                }
                // Verified-attribution self-exclusion (T0 ruling 7,
                // direct branch): an item parked by a session this
                // effect's occurrences STARTED never re-fires it. Keyed
                // on the gate-resolved provenance session id against the
                // journal's started set — never on `--source` or text.
                if candidate
                    .provenance
                    .session_id
                    .as_ref()
                    .is_some_and(|sid| started_sessions.contains(sid))
                {
                    continue;
                }
                if trigger_consumed(candidate, &effect.effect_id) {
                    continue;
                }
                latest_arrival = latest_arrival.max(candidate.provenance.created_ms);
                matched.push(candidate.id.clone());
            }
            if matched.is_empty() {
                return None;
            }
            // The batching window (T0 ruling 5): due W after the LATEST
            // unconsumed arrival, so a burst coalesces into one firing
            // carrying the whole batch. Identity keys on the raw arrival
            // itself — same principle, and it holds even when a
            // dispatch-time consumed-annotation failed to land.
            Some(TriggerDue {
                due_ms: floored(
                    latest_arrival.saturating_add(super::types::TRIGGER_BATCH_WINDOW_MS),
                ),
                cause_ms: latest_arrival,
                matched_item_ids: matched,
            })
        }
    }
}

/// The trigger lane's due floors, shared by the live derivation
/// ([`trigger_due`]) and the retry reconstruction
/// ([`on_item_match_retry_due`]): the ARM floor
/// `max(fire_at_ms, approval)` and the COOLDOWN floor
/// `last terminal + TRIGGER_COOLDOWN_MS` — the C-floor that spaces
/// regeneration attempts (Track AO guardrail: floors move `due_ms`
/// only, never identity).
fn trigger_floored_due(effect: &AgendaEffect, approval_at_ms: u64, cause: u64) -> u64 {
    let arm = effect.manifest.fire_at_ms.max(approval_at_ms);
    let cooldown_floor = effect.last_run.as_ref().and_then(|run| {
        matches!(
            run.state.as_str(),
            "completed" | "failed" | "missed" | "unknown"
        )
        .then(|| run.at_ms.saturating_add(super::types::TRIGGER_COOLDOWN_MS))
    });
    cooldown_floor.map_or(cause.max(arm), |cd| cause.max(arm).max(cd))
}

/// Fold-derived match consumption: a dispatch-time consumed-annotation
/// from the daemon marks the item spent for this effect. Attribution-
/// checked — the text prefix alone gates nothing (a non-daemon writer
/// echoing the marker changes nothing, per the unverified-label
/// doctrine). The candidate-walk hot path; the full parse of the same
/// marker format lives in [`trigger_consumed_markers`].
fn trigger_consumed(item: &AgendaItem, effect_id: &str) -> bool {
    let marker = format!(
        "{}effect={effect_id} ",
        super::types::TRIGGER_CONSUMED_PREFIX
    );
    item.annotations.iter().any(|note| {
        note.kind.as_deref() == Some("daemon")
            && note.source.as_deref() == Some(super::types::TRIGGER_CONSUMED_SOURCE)
            && note.text.starts_with(&marker)
    })
}

/// Every attribution-checked consumed-marker on the item, parsed to
/// `(effect_id, occurrence_id)` — the `watched_by` decoration's join key
/// into the occurrence journal (the marker text names the exact firing
/// that took the item, written by the dispatcher). Same attribution and
/// text shape [`trigger_consumed`] gates on; a marker that does not
/// parse claims nothing.
fn trigger_consumed_markers(item: &AgendaItem) -> Vec<(String, String)> {
    item.annotations
        .iter()
        .filter(|note| {
            note.kind.as_deref() == Some("daemon")
                && note.source.as_deref() == Some(super::types::TRIGGER_CONSUMED_SOURCE)
        })
        .filter_map(|note| {
            let rest = note
                .text
                .strip_prefix(super::types::TRIGGER_CONSUMED_PREFIX)?;
            let mut tokens = rest.split_whitespace();
            let effect_id = tokens.next()?.strip_prefix("effect=")?;
            let occurrence_id = tokens.next()?.strip_prefix("occurrence=")?;
            Some((effect_id.to_string(), occurrence_id.to_string()))
        })
        .collect()
}

/// Track AO regeneration, the `on_item_match` retry cause: once
/// dispatch consumed a batch, the live derivation yields nothing for
/// that cause — so when the last run of an `on_item_match` effect
/// terminaled `failed`/`unknown`, the ORIGINAL batch is RE-DERIVED from
/// the dispatch-time consumed markers naming that attempt's occurrence
/// id, and the cause instant is recomputed by the original formula
/// (latest arrival among the recovered batch — deterministic, so the
/// identity family is stable). NOTHING un-consumes, ever: the markers
/// stay, and dispatch of the successor attempt re-annotates
/// append-only. Items whose consumed-annotation never landed are
/// absent here by construction — they re-batch through the live
/// derivation as their own cause, exactly as today.
fn on_item_match_retry_due(
    items: &[AgendaItem],
    effect: &AgendaEffect,
    approval_at_ms: u64,
) -> Option<TriggerDue> {
    if !matches!(
        effect.manifest.trigger,
        Some(super::types::TriggerSpec::OnItemMatch { .. })
    ) {
        return None;
    }
    let last = effect.last_run.as_ref()?;
    if !matches!(last.state.as_str(), "failed" | "unknown") {
        return None;
    }
    let mut latest_arrival = 0u64;
    let mut recovered: Vec<String> = Vec::new();
    for candidate in items {
        let consumed_by_attempt =
            trigger_consumed_markers(candidate)
                .iter()
                .any(|(effect_id, occurrence_id)| {
                    *effect_id == effect.effect_id && *occurrence_id == last.occurrence_id
                });
        if consumed_by_attempt {
            latest_arrival = latest_arrival.max(candidate.provenance.created_ms);
            recovered.push(candidate.id.clone());
        }
    }
    if recovered.is_empty() {
        return None;
    }
    Some(TriggerDue {
        due_ms: trigger_floored_due(
            effect,
            approval_at_ms,
            latest_arrival.saturating_add(super::types::TRIGGER_BATCH_WINDOW_MS),
        ),
        cause_ms: latest_arrival,
        matched_item_ids: recovered,
    })
}

/// A standing series' planner-relevant instants at one moment, from
/// [`series_instants`] — the single implementation of the recurrence
/// k-index math (G3-pre), shared by [`plan`] and the display-only
/// [`effect_planner_view`] derivation so the two can never drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeriesInstants {
    /// The latest due series instant — the one catch-up the planner
    /// fires (a wake after downtime fires one instant, never a burst).
    /// `None` while the series has not started.
    pub(crate) due: Option<u64>,
    /// The next strictly-future series instant, when the series
    /// continues: the first instant before the series starts, else
    /// `due`'s successor while it stays within the series bounds.
    /// `None` when the series is exhausted (`until_ms` /
    /// `max_occurrences`).
    pub(crate) upcoming: Option<u64>,
}

/// The recurrence series math, pure and clock-injected: which instant of
/// the series anchored at `fire` is currently due, and which future
/// instant follows. Instants are time-defined — unspent ones consume
/// their indices — and the series' last index is the tighter of the two
/// bounds (`max_occurrences` in instants, `until_ms` in time).
pub(crate) fn series_instants(fire: u64, rec: &RecurrenceSpec, now_ms: u64) -> SeriesInstants {
    let every = rec.every_ms.max(1);
    // The series' last index, when bounded.
    let k_last: Option<u64> = {
        let by_max = rec.max_occurrences.map(|m| u64::from(m).saturating_sub(1));
        let by_until = rec.until_ms.map(|until| until.saturating_sub(fire) / every);
        match (by_max, by_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    };
    if now_ms < fire {
        return SeriesInstants {
            due: None,
            upcoming: Some(fire),
        };
    }
    let k_now = (now_ms - fire) / every;
    let k_due = k_last.map_or(k_now, |last| k_now.min(last));
    let k_next = k_due + 1;
    let upcoming =
        (k_last.is_none_or(|last| k_next <= last) && k_due == k_now).then(|| fire + k_next * every);
    SeriesInstants {
        due: Some(fire + k_due * every),
        upcoming,
    }
}

/// What the scheduler should do right now, plus when to wake next.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Fire individually (within the staleness window; muted items become
    /// suppress-only entries with `urgency == Mute`).
    pub(crate) deliver: Vec<DueOccurrence>,
    /// Degrade into one digest notification (past the staleness window).
    pub(crate) digest: Vec<DueOccurrence>,
    /// Approved scheduled sessions whose instant arrived (A5). Quiet
    /// hours deliberately do NOT defer these — they are notification
    /// policy, and a 03:00 job was approved to run at 03:00.
    pub(crate) spawn: Vec<SpawnOccurrence>,
    /// Approved sessions whose window passed while the daemon was down:
    /// never spawned, fail-closed (`missed` + a notification).
    pub(crate) missed_sessions: Vec<SpawnOccurrence>,
    /// `prepared`-but-never-`started` session occurrences (crash before
    /// launch confirmation): resolved to `Unknown`. The time lane never
    /// auto-retries them; a triggered cause's walk then mints its
    /// bounded successor attempt (Track AO).
    pub(crate) crashed: Vec<SpawnOccurrence>,
    /// Next instant (epoch ms) the scheduler must re-plan, if any.
    pub(crate) next_wake_ms: Option<u64>,
}

/// One planner candidate instant: what would fire, its identity, and
/// whether the Track AO attempt walk applies — the TRIGGER CAUSE lane
/// only; requested instants and the whole time lane keep attempt-0
/// dedup semantics verbatim (a spent instant stays spent, and the
/// one-shot's re-approve ceremony is untouched — OPEN-6).
struct PlanCandidate {
    fire_ms: u64,
    identity_ms: u64,
    recurring: bool,
    walk: bool,
    batch: Vec<String>,
}

impl PlanCandidate {
    fn attempt_zero(fire_ms: u64, identity_ms: u64, recurring: bool) -> Self {
        Self {
            fire_ms,
            identity_ms,
            recurring,
            walk: false,
            batch: Vec::new(),
        }
    }
}

/// The pure planner. `quiet_until_ms` is the precomputed end of the
/// currently active quiet window (`None` when outside quiet hours) — the
/// driver owns the local-timezone math so this stays clock-free.
/// `in_flight` names session occurrences this process has dispatched but
/// not yet seen acknowledged (they must not be re-planned or declared
/// crashed while the receipt is in transit); `in_flight_effects` names
/// their effects, for the standing no-overlap rule (G3-pre).
pub(crate) fn plan(
    items: &[AgendaItem],
    journal: &OccurrenceJournal,
    policy: &ReminderPolicy,
    now_ms: u64,
    quiet_until_ms: Option<u64>,
    in_flight: &std::collections::HashSet<String>,
    in_flight_effects: &std::collections::HashSet<String>,
) -> Plan {
    let mut plan = Plan::default();
    let staleness_ms = policy.staleness_ms();
    let consider_wake = |instant: u64, plan: &mut Plan| {
        plan.next_wake_ms = Some(plan.next_wake_ms.map_or(instant, |cur| cur.min(instant)));
    };

    // Scheduled sessions (A5 + the G3-pre standing series): independent of
    // the reminder switch and of quiet hours — an approved manifest is its
    // own owner decision.
    for item in items {
        if item.status != AgendaStatus::Open {
            continue;
        }
        for effect in &item.effects {
            let Some(approval) = &effect.approval else {
                continue;
            };
            // Suspended standing effect (failure streak at threshold):
            // plan NOTHING — never silent re-fire; the owner re-arms with
            // one re-approval. Surfacing happened at the trip.
            if effect.suspended() {
                continue;
            }
            // Candidate instants, as (fire, identity, recurring). One-shot:
            // exactly the manifest instant (the pre-G3-pre path,
            // byte-for-byte semantics). Standing: the LATEST due series
            // instant only (a wake after downtime fires one catch-up,
            // never a burst; skipped older instants get no journal rows —
            // downtime stays visible as journal silence) plus any
            // owner-requested instants; the next future series instant
            // registers the wake. The series math lives in
            // [`series_instants`], shared with the display derivation.
            // Triggered manifests (Track T) are the third candidate
            // producer: `fire_at_ms` is the ARM FLOOR, never a fire
            // instant, and the one candidate comes from the shared
            // [`trigger_due`] cause derivation; owner-requested instants
            // (run-now) still compose. Identity equals the fire instant
            // for every candidate except the trigger's, whose identity is
            // the RAW cause — floors delay the fire but never rename the
            // occurrence, so a spent cause stays spent while the cooldown
            // floor advances past each terminal.
            let mut candidates: Vec<PlanCandidate> = Vec::new();
            let triggered = effect.manifest.trigger.is_some();
            if let Some(trig) = &effect.manifest.trigger {
                let started = journal.started_sessions_for_item(&item.id);
                // Track AO regeneration: the TRIGGER CAUSE is the one
                // walk-bearing candidate. When the live derivation has
                // nothing for a failed/unknown `on_item_match` cause
                // (its batch was consumed at dispatch), the retry
                // reconstruction re-derives it from the consumed
                // markers — at most one walk-derived candidate per
                // effect per pass, so a fresh cause and a pending retry
                // never burst together.
                let due = trigger_due(items, item, effect, trig, approval.at_ms, &started)
                    .or_else(|| on_item_match_retry_due(items, effect, approval.at_ms));
                if let Some(due) = due {
                    candidates.push(PlanCandidate {
                        fire_ms: due.due_ms,
                        identity_ms: due.cause_ms,
                        recurring: true,
                        walk: true,
                        batch: due.matched_item_ids,
                    });
                }
                for req in &effect.requested {
                    candidates.push(PlanCandidate::attempt_zero(req.at_ms, req.at_ms, true));
                }
            } else {
                match &effect.manifest.recurrence {
                    None => candidates.push(PlanCandidate::attempt_zero(
                        effect.manifest.fire_at_ms,
                        effect.manifest.fire_at_ms,
                        false,
                    )),
                    Some(rec) => {
                        let instants = series_instants(effect.manifest.fire_at_ms, rec, now_ms);
                        if let Some(due) = instants.due {
                            candidates.push(PlanCandidate::attempt_zero(due, due, true));
                        }
                        if let Some(upcoming) = instants.upcoming {
                            consider_wake(upcoming, &mut plan);
                        }
                        for req in &effect.requested {
                            candidates
                                .push(PlanCandidate::attempt_zero(req.at_ms, req.at_ms, true));
                        }
                    }
                }
            }
            // No-overlap (G3-pre): while any occurrence of this effect is
            // dispatched or running, fire nothing new — the write-back
            // nudge replans when it settles. The hold derives from the
            // JOURNAL, item-wide, not just the effect object: a re-propose
            // replaces the effect (approval void, `last_run` at best
            // carried) while the swapped-out revision's firing may still
            // run, and the re-approved digest mints occurrence ids the
            // per-occurrence dedup below has never seen — the
            // started-without-terminal row is the record of that live
            // firing which survives the swap.
            let overlap = in_flight_effects.contains(&effect.effect_id)
                || effect
                    .last_run
                    .as_ref()
                    .is_some_and(|run| run.state == "started")
                || journal.started_unresolved_for_item(&item.id);
            let session_name =
                derive_spawn_session_name(item, effect.manifest.trigger.as_ref(), items);
            for PlanCandidate {
                fire_ms: instant,
                identity_ms,
                recurring,
                walk,
                batch,
            } in candidates
            {
                // The walk-bearing candidate (the trigger cause) steps
                // past failed/unknown attempts to the first unattempted
                // ordinal; everything else keeps attempt-0 dedup
                // verbatim — a spent time-lane or requested instant
                // stays spent, whatever its terminal.
                let (occurrence_id, attempt, progress) = if walk {
                    match walk_cause_attempts(
                        journal,
                        &item.id,
                        &effect.effect_id,
                        &approval.digest,
                        identity_ms,
                    ) {
                        Some(walked) => walked,
                        None => continue, // settled, live, or exhausted
                    }
                } else {
                    let occurrence_id = session_occurrence_id(
                        &item.id,
                        &effect.effect_id,
                        &approval.digest,
                        identity_ms,
                        0,
                    );
                    let progress = journal.progress(&occurrence_id);
                    if progress.terminal.is_some() || progress.started.is_some() {
                        continue;
                    }
                    (occurrence_id, 0, progress)
                };
                if in_flight.contains(&occurrence_id) {
                    continue;
                }
                let spawn = SpawnOccurrence {
                    occurrence_id,
                    item_id: item.id.clone(),
                    effect_id: effect.effect_id.clone(),
                    goal: effect.manifest.goal.clone(),
                    orchestrate: effect.manifest.orchestrate,
                    fire_at_ms: instant,
                    approved_at_ms: approval.at_ms,
                    recurring,
                    interactive: effect.manifest.interactive,
                    project_root: effect.manifest.project_root.clone(),
                    agent_config: effect.manifest.agent_config.clone(),
                    provenance_session_id: item.provenance.session_id.clone(),
                    matched_item_ids: batch,
                    binding_refs: effect.manifest.binding_refs.clone(),
                    session_name: session_name.clone(),
                    attempt,
                };
                if progress.prepared {
                    // Crash between prepare and launch confirmation: fail
                    // closed — a session is high-impact work (RFC §7.5).
                    plan.crashed.push(spawn);
                    continue;
                }
                if instant > now_ms {
                    consider_wake(instant, &mut plan);
                } else if !triggered && now_ms.saturating_sub(instant) > staleness_ms {
                    // Trigger occurrences never stale-miss: a workflow
                    // chain must survive downtime (a missed node would
                    // wedge every dependent forever — the cause-derived
                    // instant is the occurrence's identity and cannot
                    // advance), and a gate batch parked during downtime
                    // should fire on wake, not apologize.
                    plan.missed_sessions.push(spawn);
                } else if !overlap {
                    plan.spawn.push(spawn);
                }
            }
        }
    }

    if !policy.enabled {
        return plan;
    }
    // Quiet hours defer every due delivery to the window's end.
    let effective_now_gate = quiet_until_ms.filter(|q| *q > now_ms);

    for item in items {
        if item.status != AgendaStatus::Open {
            continue;
        }
        let Some(due_ms) = item.due_ms else { continue };
        let occurrence = occurrence_id(&item.id, due_ms);
        let progress = journal.progress(&occurrence);
        if progress.terminal.is_some() {
            continue; // spent — dedup by occurrence id
        }
        if due_ms > now_ms {
            consider_wake(due_ms, &mut plan);
            continue;
        }
        if let Some(quiet_until) = effective_now_gate {
            consider_wake(quiet_until, &mut plan);
            continue;
        }
        let due = DueOccurrence {
            occurrence_id: occurrence,
            item_id: item.id.clone(),
            title: item.title.clone(),
            due_ms,
            urgency: policy.urgency_for(&item.id),
        };
        // A crash-interrupted (prepared, no terminal) occurrence retries
        // on the deliver lane regardless of age — it was already inside
        // the window when first prepared.
        if !progress.prepared && now_ms.saturating_sub(due_ms) > staleness_ms {
            plan.digest.push(due);
        } else {
            plan.deliver.push(due);
        }
    }
    plan
}

/// One effect's planner-derived display state at one moment: the next
/// fire instant plus, for an armed healthy trigger, the [`TriggerDue`]
/// behind it — kept instead of dropped so the `watched_by` decoration
/// can invert `matched_item_ids` from the SAME call the next-fire
/// derivation already makes.
#[derive(Debug, Default)]
pub(crate) struct EffectPlannerView {
    /// The next instant `effect` would actually fire, by [`plan`]'s own
    /// rules — the dashboard's display-only derivation (decorated onto
    /// the DTO at the serving seam, never stored, never folded from
    /// ops). `None` means nothing will fire: unapproved (an approval
    /// binds the current digest or does not exist), suspended, a spent
    /// or in-flight one-shot, an exhausted series.
    pub(crate) next_fire_ms: Option<u64>,
    /// The trigger derivation's answer, present only while the watcher
    /// can deliver: approval bound, not suspended, a cause exists. The
    /// journal dedup never clears it — a spent cause with the
    /// occurrence still running is covered machinery, not silence.
    pub(crate) trigger: Option<TriggerDue>,
}

/// The planner mirrored for display ([`EffectPlannerView`]), candidate
/// for candidate: the same [`series_instants`] math, the same journal
/// dedup (a `prepared`, `started`, or terminal occurrence never
/// re-fires — `prepared` resolves through the crashed lane,
/// fail-closed), the same staleness classification (a due instant past
/// the window is `missed`, not a fire), and the same requested-instant
/// handling (every pending request is a candidate; spent ones are
/// journal-deduped). The one deliberate difference: transient execution
/// state — the scheduler's private in-flight set, and the no-overlap
/// hold while a run of this effect is still `started` (per the effect
/// object or any started-without-terminal journal row of the item) —
/// only DELAYS a fire, so a due instant held by either keeps showing
/// here (it fires when the run settles; mid-dispatch, the write-back
/// settles the display). The `next_fire_agrees_with_the_planner`
/// differential test pins this mirror to `plan` itself.
pub(crate) fn effect_planner_view(
    items: &[AgendaItem],
    item: &AgendaItem,
    effect: &AgendaEffect,
    journal: &OccurrenceJournal,
    staleness_ms: u64,
    now_ms: u64,
) -> EffectPlannerView {
    let Some(approval) = effect.approval.as_ref() else {
        return EffectPlannerView::default();
    };
    if effect.suspended() {
        return EffectPlannerView::default();
    }
    // Candidate instants as (fire, identity), exactly as `plan` assembles
    // them — including the trigger lane (Track T), which shares
    // [`trigger_due`] with the planner so the two cannot drift, and the
    // trigger candidate's RAW-cause identity, so the journal dedup below
    // skips exactly what the planner skips.
    let mut candidates: Vec<(u64, u64, bool)> = Vec::new();
    let mut upcoming: Option<u64> = None;
    fn consider_upcoming(instant: u64, upcoming: &mut Option<u64>) {
        *upcoming = Some(upcoming.map_or(instant, |cur: u64| cur.min(instant)));
    }
    let triggered = effect.manifest.trigger.is_some();
    let mut trigger: Option<TriggerDue> = None;
    if let Some(trig) = &effect.manifest.trigger {
        let started = journal.started_sessions_for_item(&item.id);
        // The same live-or-retry derivation as `plan` (Track AO): a
        // pending regeneration keeps the recovered batch visibly
        // watched and the next-fire honest about the retry.
        let due = trigger_due(items, item, effect, trig, approval.at_ms, &started)
            .or_else(|| on_item_match_retry_due(items, effect, approval.at_ms));
        if let Some(due) = due {
            candidates.push((due.due_ms, due.cause_ms, true));
            trigger = Some(due);
        }
        for req in &effect.requested {
            candidates.push((req.at_ms, req.at_ms, false));
        }
    } else {
        match &effect.manifest.recurrence {
            None => candidates.push((
                effect.manifest.fire_at_ms,
                effect.manifest.fire_at_ms,
                false,
            )),
            Some(rec) => {
                let instants = series_instants(effect.manifest.fire_at_ms, rec, now_ms);
                if let Some(due) = instants.due {
                    candidates.push((due, due, false));
                }
                if let Some(next) = instants.upcoming {
                    consider_upcoming(next, &mut upcoming);
                }
                for req in &effect.requested {
                    candidates.push((req.at_ms, req.at_ms, false));
                }
            }
        }
    }
    let mut fires_next_pass: Option<u64> = None;
    for (instant, identity_ms, walk) in candidates {
        // Mirror `plan` attempt for attempt (the differential pin): the
        // trigger cause walks past failed/unknown ordinals; everything
        // else keeps attempt-0 dedup.
        let progress = if walk {
            match walk_cause_attempts(
                journal,
                &item.id,
                &effect.effect_id,
                &approval.digest,
                identity_ms,
            ) {
                Some((_, _, progress)) => progress,
                None => continue, // settled, live, or exhausted — no fire
            }
        } else {
            let occurrence_id = session_occurrence_id(
                &item.id,
                &effect.effect_id,
                &approval.digest,
                identity_ms,
                0,
            );
            journal.progress(&occurrence_id)
        };
        // Spent or already executing (`plan` skips these), or crash
        // residue (`plan` resolves it through the crashed lane, never a
        // fire).
        if progress.terminal.is_some() || progress.started.is_some() || progress.prepared {
            continue;
        }
        if instant > now_ms {
            consider_upcoming(instant, &mut upcoming);
        } else if triggered || now_ms.saturating_sub(instant) <= staleness_ms {
            // Fires on the next pass (the missed lane takes the stale
            // ones — a miss is not a fire; trigger occurrences never
            // stale-miss, mirroring `plan`).
            fires_next_pass = Some(fires_next_pass.map_or(instant, |cur| cur.min(instant)));
        }
    }
    EffectPlannerView {
        next_fire_ms: fires_next_pass.or(upcoming),
        trigger,
    }
}

/// When quiet hours would defer this item's pending reminder, the instant
/// delivery would actually happen — the dashboard's display-only
/// derivation (decorated onto the DTO at the serving seam, never stored).
/// `None` when nothing defers: no due instant, item not open, the
/// occurrence already spent, reminders disabled (nothing will deliver at
/// all — absence claims nothing), no quiet hours, or the delivery
/// instant falls outside the window.
///
/// `minute_of_day` is the driver-owned local-time conversion (epoch ms →
/// minutes since local midnight), injected so this stays clock- and
/// timezone-free like the rest of the planner. For a due instant
/// (`due_ms <= now_ms`) this is exactly `plan`'s deferral — the window
/// end measured from now; for a future instant it is the same pure
/// window math evaluated at the due instant (windows spanning midnight
/// included, via [`QuietHours::ms_until_end`]).
pub(crate) fn reminder_deferred_until(
    item: &AgendaItem,
    journal: &OccurrenceJournal,
    policy: &ReminderPolicy,
    now_ms: u64,
    minute_of_day: &dyn Fn(u64) -> u16,
) -> Option<u64> {
    if !policy.enabled || item.status != AgendaStatus::Open {
        return None;
    }
    let due_ms = item.due_ms?;
    let quiet = policy.quiet_hours.as_ref()?;
    let progress = journal.progress(&occurrence_id(&item.id, due_ms));
    if progress.terminal.is_some() {
        return None; // spent — nothing pending to defer
    }
    // The instant delivery would be attempted: now for a due reminder
    // (`plan` defers due deliveries from now), the due instant itself
    // for a future one.
    let deliver_at = due_ms.max(now_ms);
    let remaining = quiet.ms_until_end(minute_of_day(deliver_at))?;
    Some(deliver_at + remaining)
}

/// Stamp the DTO's display-only planner fields onto `items` in place:
/// [`effect_planner_view`]'s next fire on every open item's effects,
/// [`reminder_deferred_until`] and the `watched_by` classification on
/// every item. The serving seam (`AgendaHandle`) calls this on freshly
/// folded clones with the clock of the read — the fold product itself
/// always carries `None`.
///
/// `context` is the full folded set when `items` is only a slice of it
/// (the single-item `agenda_changed` broadcast path): the trigger lane
/// reads ACROSS items — dependency statuses, match candidates, watcher
/// effects — so a lone item decorated against itself starves every
/// cross-item derivation. `None` means `items` IS the full set.
pub(crate) fn decorate_planner_fields(
    context: Option<&[AgendaItem]>,
    items: &mut [AgendaItem],
    journal: &OccurrenceJournal,
    policy: &ReminderPolicy,
    now_ms: u64,
    minute_of_day: &dyn Fn(u64) -> u16,
) {
    let staleness_ms = policy.staleness_ms();
    // The trigger lane (Track T) reads ACROSS items — dependency
    // statuses, match candidates — so planner views are computed in
    // an immutable pass and stamped in a second. Same values, no
    // aliasing; non-open items keep the fold's `None` (the planner
    // considers open items only — nothing fires).
    let universe: &[AgendaItem] = context.unwrap_or(items);
    let views: Vec<Vec<Option<EffectPlannerView>>> = items
        .iter()
        .map(|item| {
            item.effects
                .iter()
                .map(|effect| {
                    (item.status == AgendaStatus::Open).then(|| {
                        effect_planner_view(universe, item, effect, journal, staleness_ms, now_ms)
                    })
                })
                .collect()
        })
        .collect();
    // The watched_by inversion — needs-you is the unwatched complement,
    // so the claim source is the planner's own match derivation: every
    // open watcher whose armed, non-suspended matcher currently covers
    // an item claims it. Watchers in the stamped slice reuse the views
    // computed above (one [`trigger_due`] call per effect per pass);
    // watchers only in the context get their own call.
    let mut watched: BTreeMap<String, AgendaWatchedBy> = BTreeMap::new();
    for (item, item_views) in items.iter().zip(&views) {
        for (effect, view) in item.effects.iter().zip(item_views) {
            if let Some(due) = view.as_ref().and_then(|view| view.trigger.as_ref()) {
                claim_watched(&mut watched, item, effect, due);
            }
        }
    }
    if context.is_some() {
        let stamped: std::collections::BTreeSet<&str> =
            items.iter().map(|item| item.id.as_str()).collect();
        for watcher in universe {
            if watcher.status != AgendaStatus::Open || stamped.contains(watcher.id.as_str()) {
                continue;
            }
            for effect in &watcher.effects {
                let Some(approval) = &effect.approval else {
                    continue;
                };
                if effect.suspended() {
                    continue;
                }
                let Some(trig) = &effect.manifest.trigger else {
                    continue;
                };
                let started = journal.started_sessions_for_item(&watcher.id);
                if let Some(due) =
                    trigger_due(universe, watcher, effect, trig, approval.at_ms, &started)
                {
                    claim_watched(&mut watched, watcher, effect, &due);
                }
            }
        }
    }
    // The consumed lane: an open item a firing already took (the
    // dispatch-time marker names the exact occurrence) stays watched
    // while that occurrence is still running — and re-joins needs-you
    // the moment it settles without closing the item (completed-but-
    // still-open, crashed, retry-walk-abandoned: every terminal that
    // leaves the item open means machinery could not deliver).
    let consumed: Vec<Option<AgendaWatchedBy>> = items
        .iter()
        .map(|item| {
            if item.status != AgendaStatus::Open {
                return None;
            }
            trigger_consumed_markers(item)
                .into_iter()
                .find_map(|(effect_id, occurrence_id)| {
                    let progress = journal.progress(&occurrence_id);
                    let running = progress.terminal.is_none()
                        && (progress.prepared || progress.started.is_some());
                    if !running {
                        return None;
                    }
                    // The claim needs a live name — the watcher item
                    // owning the effect (`effect_id` is stable across
                    // re-proposes). A vanished automation claims
                    // nothing: the item stays needs-you.
                    universe.iter().find_map(|watcher| {
                        watcher
                            .effects
                            .iter()
                            .any(|effect| effect.effect_id == effect_id)
                            .then(|| AgendaWatchedBy {
                                watcher_item_id: watcher.id.clone(),
                                watcher_title: watcher.title.clone(),
                                effect_id: effect_id.clone(),
                                due_ms: None,
                            })
                    })
                })
        })
        .collect();
    for ((item, item_views), consumed) in items.iter_mut().zip(views).zip(consumed) {
        item.deferred_until = reminder_deferred_until(item, journal, policy, now_ms, minute_of_day);
        // A running consuming occurrence outranks a pending matcher
        // claim: it is the more concrete promise of delivery.
        item.watched_by = consumed.or_else(|| watched.remove(&item.id));
        for (effect, view) in item.effects.iter_mut().zip(item_views) {
            effect.next_fire_ms = view.and_then(|view| view.next_fire_ms);
            effect.last_run_attempt = effect
                .last_run
                .as_ref()
                .and_then(|run| journal.progress(&run.occurrence_id).attempt);
        }
    }
}

/// One watcher's claim over each item its trigger derivation matched.
/// Earliest pickup wins when several automations watch the same item;
/// ties keep the first claim (walk order — deterministic because the
/// fold is).
fn claim_watched(
    watched: &mut BTreeMap<String, AgendaWatchedBy>,
    watcher: &AgendaItem,
    effect: &AgendaEffect,
    due: &TriggerDue,
) {
    for matched_id in &due.matched_item_ids {
        let replace = match watched.get(matched_id) {
            None => true,
            Some(cur) => cur.due_ms.is_some_and(|cur_due| due.due_ms < cur_due),
        };
        if replace {
            watched.insert(
                matched_id.clone(),
                AgendaWatchedBy {
                    watcher_item_id: watcher.id.clone(),
                    watcher_title: watcher.title.clone(),
                    effect_id: effect.effect_id.clone(),
                    due_ms: Some(due.due_ms),
                },
            );
        }
    }
}
