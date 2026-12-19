use crate::types::truncate_str;
use chrono::{Local, Utc};
use intendant_core::state_paths::{
    create_private_dir_all, private_file_options, write_private_file,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex as StdMutex, MutexGuard as StdMutexGuard, OnceLock};
use uuid::Uuid;

mod replay;
pub(crate) use replay::*;
mod history;
pub(crate) use history::*;
// bus_events carries only `impl SessionLog` methods — nothing importable,
// so no glob re-export.
mod bus_events;

/// Structured event written as one JSON line in session.jsonl.
#[derive(Serialize)]
struct LogEvent {
    ts: String,
    /// Epoch milliseconds (UTC) captured alongside `ts`. `ts` is local
    /// time-of-day only — without this field an event's calendar date must
    /// be reconstructed from `session_meta.json` plus midnight-wrap
    /// inference, which breaks across DST folds and multi-day sessions.
    ts_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn: Option<usize>,
    event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
    /// Path to a file with full content (relative to log dir).
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    /// Second file reference (e.g., stderr).
    #[serde(skip_serializing_if = "Option::is_none")]
    file2: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct TurnFileSpan {
    relative: String,
    offset: u64,
    len: u64,
}

/// First 16 hex chars of the SHA-256 of `text` — the content fingerprint the
/// `conversation_message_epoch` mapping carries so historical extractors can
/// correlate legacy-extracted messages with resume-time seq assignments.
pub(crate) fn content_hash_hex16(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentOutputChunk {
    pub output_id: String,
    pub stdout: String,
    pub stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Metadata persisted in `session_meta.json` inside each session directory.
#[derive(Serialize, Deserialize, Debug)]
pub struct SessionMeta {
    pub session_id: String,
    pub created_at: String,
    /// Epoch milliseconds (UTC) captured with `created_at` — the
    /// machine-readable timestamp (`created_at` is local and offset-less).
    /// Additive: metas written before 2026-07 lack it. Mirrors
    /// `created_at`'s existing rewrite semantics (re-stamped on every meta
    /// write).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<usize>,
    /// Git-worktree linkage for sessions launched into a fresh worktree
    /// (`CreateSession { worktree: true }`): the branch, its checkout path
    /// (the session's effective project root), and where it branched from.
    /// The single source of truth the dashboard's worktree badge, the
    /// session-end finish card, and the merge endpoint all derive from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<SessionWorktreeMeta>,
    /// Durable trace of a live rate-limit park: written when the wrapper
    /// parks on a provider limit, cleared when the park releases or is
    /// cancelled. The in-memory park state dies with the daemon, so a
    /// session still wearing this marker after a boot was limit-parked
    /// with work owed when its daemon died — the boot auto-readopt
    /// pass's "limit-parked mid-work" class. Additive: metas written
    /// before 2026-07 lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_park: Option<SessionLimitParkMeta>,
    /// Durable mark that the provider's safeguards flagged this session's
    /// conversation and the run ended on it. Terminal for these bytes:
    /// retrying, parking, or resuming the flagged context re-flags
    /// forever, so every recovery lane (boot auto-readopt, the
    /// commission sweep) must LIST a session wearing this marker as
    /// needs-recast and never nudge it, and no auto-retry lane may ever
    /// exist for the class. Never cleared automatically — the remedy is
    /// the owner's fresh-session recast, not a state transition here.
    /// Additive: metas written before 2026-08 lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safeguards_flag: Option<SessionSafeguardsFlagMeta>,
    /// Durable trace of a park on backend-announced background tasks:
    /// written while the session waits between turns on running tasks,
    /// flipped to its died form when a backend restart kills them, and
    /// cleared when the session works again (tasks drained or a new turn
    /// ran). The tasks are OS children of the backend process, so they
    /// die with EVERY respawn while this session-state marker survives —
    /// this marker is how the boot pass and the drain wait set tell a
    /// live wait from a dead one. Additive: metas written before 2026-08
    /// lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_park: Option<SessionBgParkMeta>,
    /// Durable trace of a pending backend-native scheduled wakeup (the
    /// Claude Code harness `ScheduleWakeup` timer): stamped while the
    /// model's self-scheduled wake is pending, updated to its re-armed
    /// form when a respawn seam hands delivery to the supervising
    /// wrapper, flipped to its died form when nothing can deliver it
    /// (session end, daemon restart), and cleared when it fires or the
    /// model stops its loop. The timer lives inside the backend process
    /// and dies with EVERY respawn while this marker survives — it is
    /// how the boot pass tells a wakeup the daemon restart killed from
    /// plain idleness. Additive: metas written before 2026-08 lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_wakeup: Option<SessionNativeWakeupMeta>,
}

/// A provider-safeguards flag recorded durably (see
/// [`SessionMeta::safeguards_flag`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionSafeguardsFlagMeta {
    /// Epoch seconds when the flag ended the run.
    pub flagged_at_epoch: u64,
    /// First line of the formatted cause, truncated for one-row surfaces
    /// (the full text is in the session log's error row).
    pub reason_preview: String,
}

/// A park on running background tasks recorded durably (see
/// [`SessionMeta::bg_park`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionBgParkMeta {
    /// Short descriptions of the tasks the park waits on (bounded by the
    /// producer; display data, never commands).
    pub tasks: Vec<String>,
    /// The named restart that killed the tasks — `Some` flips the marker
    /// from "waiting on live work" to the died-with-restart attention
    /// state (nothing is re-run automatically; re-running is an owner
    /// decision). `None` = the park is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub died_cause: Option<String>,
    /// Epoch seconds the tasks died, present with `died_cause`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub died_at_epoch: Option<u64>,
}

/// A pending backend-native scheduled wakeup recorded durably (see
/// [`SessionMeta::native_wakeup`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionNativeWakeupMeta {
    /// Epoch seconds the arm was observed on the wire.
    pub armed_at_epoch: u64,
    /// Epoch seconds the wake is due.
    pub fire_at_epoch: u64,
    /// The wake prompt the model asked to receive (bounded by the
    /// producer — display and re-delivery data, never a command).
    pub prompt: String,
    /// The model's stated reason for the chosen delay, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The named restart the timer did not survive in its harness form —
    /// `Some` means the supervising wrapper re-armed it and owns
    /// delivery at the due time. `None` = the backend harness still owns
    /// the fire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rearmed_cause: Option<String>,
    /// The named end that killed the wakeup with no re-arm possible —
    /// `Some` flips the marker from "pending" to the honest lost-timer
    /// statement (nothing will deliver it; re-arming is the model's or
    /// owner's decision on resume). `None` = the wake is still owed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub died_cause: Option<String>,
    /// Epoch seconds the timer was declared lost, present with
    /// `died_cause`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub died_at_epoch: Option<u64>,
}

/// A parked rate-limit wait recorded durably (see
/// [`SessionMeta::limit_park`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionLimitParkMeta {
    /// The provider-stated reset instant the park targets, when the
    /// rejection carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_epoch: Option<u64>,
    /// Whether the park holds a pending re-send/nudge — work still owed
    /// at the reset. `false` on a pending-less park (a backend-started
    /// round whose rejection arrived before any observed work): the
    /// timer still wakes the lane and queued messages flush at reset,
    /// but no work is owed, so boot auto-readopt's "limit-parked
    /// mid-work" class rightly skips it.
    #[serde(default)]
    pub has_pending: bool,
}

/// Worktree linkage recorded on a session (see [`SessionMeta::worktree`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionWorktreeMeta {
    /// Branch checked out in the worktree.
    pub branch: String,
    /// Absolute worktree checkout path (the session's project root).
    pub path: String,
    /// Project root the worktree was created from (where merges run).
    pub base_root: String,
    /// Branch the base checkout was on at creation, if not detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    /// Commit `HEAD` resolved to when the worktree branched off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
}

static OPEN_SESSION_LOG_DIRS: OnceLock<StdMutex<HashSet<PathBuf>>> = OnceLock::new();

fn open_session_log_dirs() -> &'static StdMutex<HashSet<PathBuf>> {
    OPEN_SESSION_LOG_DIRS.get_or_init(|| StdMutex::new(HashSet::new()))
}

/// How a memoized id→dir resolution is re-validated on a cache hit.
#[derive(Clone, Debug)]
enum SessionDirLookupValidation {
    /// The dir name itself answered to the id — revalidation is a free
    /// string check plus one `is_dir` stat.
    NamePrefix,
    /// The id came from `session_meta.json` — revalidate by the meta
    /// file's (len, mtime): unchanged meta means unchanged session_id.
    MetaFingerprint((u64, u128)),
}

#[derive(Clone, Debug)]
struct SessionDirLookupEntry {
    dir: PathBuf,
    validation: SessionDirLookupValidation,
}

fn session_dir_lookup_cache(
) -> &'static StdMutex<std::collections::HashMap<(PathBuf, String), SessionDirLookupEntry>> {
    static CACHE: OnceLock<
        StdMutex<std::collections::HashMap<(PathBuf, String), SessionDirLookupEntry>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

const SESSION_DIR_LOOKUP_CACHE_LIMIT: usize = 4096;

fn meta_fingerprint(meta_path: &Path) -> Option<(u64, u128)> {
    let metadata = fs::metadata(meta_path).ok()?;
    let mtime_nanos = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((metadata.len(), mtime_nanos))
}

/// Memo hit for `find_session_by_id_in_home`, validated against the live
/// filesystem before being trusted (a deleted dir or rewritten meta drops
/// the entry and the caller re-scans).
fn cached_session_dir_for_id(home: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() {
        return None;
    }
    let key = (home.to_path_buf(), session_id.to_string());
    let entry = {
        let cache = session_dir_lookup_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.get(&key).cloned()
    }?;
    let valid = entry.dir.is_dir()
        && match &entry.validation {
            SessionDirLookupValidation::NamePrefix => entry
                .dir
                .file_name()
                .map(|name| name.to_string_lossy().starts_with(session_id))
                .unwrap_or(false),
            SessionDirLookupValidation::MetaFingerprint(fingerprint) => {
                meta_fingerprint(&entry.dir.join("session_meta.json")).as_ref() == Some(fingerprint)
            }
        };
    if valid {
        return Some(entry.dir);
    }
    let mut cache = session_dir_lookup_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.remove(&key);
    None
}

fn store_cached_session_dir_for_id(
    home: &Path,
    session_id: &str,
    dir: &Path,
    validation: SessionDirLookupValidation,
) {
    if session_id.is_empty() {
        return;
    }
    let mut cache = session_dir_lookup_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let key = (home.to_path_buf(), session_id.to_string());
    if cache.len() >= SESSION_DIR_LOOKUP_CACHE_LIMIT && !cache.contains_key(&key) {
        cache.clear();
    }
    cache.insert(
        key,
        SessionDirLookupEntry {
            dir: dir.to_path_buf(),
            validation,
        },
    );
}

fn lock_open_session_log_dirs() -> StdMutexGuard<'static, HashSet<PathBuf>> {
    match open_session_log_dirs().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn register_open_session_log_dir(dir: &Path) {
    lock_open_session_log_dirs().insert(dir.to_path_buf());
}

fn unregister_open_session_log_dir(dir: &Path) {
    lock_open_session_log_dirs().remove(dir);
}

/// Atomically replace `session_meta.json` in `dir`: write a uniquely named
/// temp file in the same directory, then rename it over the destination.
///
/// Every production writer of `session_meta.json` must route through here.
/// A plain `fs::write` truncates the file before filling it, so a
/// concurrent reader — the session catalog scan, `intendant ctl`, the e2e
/// suite — can observe a torn half-write and fail to parse it (a diagnosed
/// CI flake). A same-directory rename replaces the file atomically on both
/// Unix and Windows, so readers see the old meta or the new meta, never a
/// mix. Concurrent writers (e.g. session launch racing a rename) each get
/// their own temp file and the last rename wins — the same last-write-wins
/// outcome plain `fs::write` had.
pub(crate) fn write_session_meta_atomic(dir: &Path, json: &str) -> std::io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(json.as_bytes())?;
    crate::file_watcher::persist_tempfile(tmp, &dir.join("session_meta.json"))
}

/// Read `session_meta.json` from a session directory. Missing or
/// unreadable meta is `None` — the same quiet degradation every marker
/// writer above applies. The read is safe against writers because every
/// production write goes through [`write_session_meta_atomic`].
pub(crate) fn read_session_meta(dir: &Path) -> Option<SessionMeta> {
    fs::read_to_string(dir.join("session_meta.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<SessionMeta>(&raw).ok())
}

fn mark_session_meta_interrupted(dir: &Path, last_turn: Option<usize>) -> bool {
    let meta_path = dir.join("session_meta.json");
    if let Ok(meta_str) = fs::read_to_string(&meta_path) {
        if let Ok(mut meta) = serde_json::from_str::<SessionMeta>(&meta_str) {
            if meta.status.as_deref() == Some("running") {
                meta.status = Some("interrupted".to_string());
                meta.last_turn = Some(last_turn.or(meta.last_turn).unwrap_or(0));
                if let Ok(json) = serde_json::to_string_pretty(&meta) {
                    let _ = write_session_meta_atomic(dir, &json);
                    return true;
                }
            }
        }
    }
    false
}

fn update_session_meta_after_round_complete(
    dir: &Path,
    last_turn: Option<usize>,
    rounds: Option<usize>,
) {
    let meta_path = dir.join("session_meta.json");
    let Ok(meta_str) = fs::read_to_string(&meta_path) else {
        return;
    };
    let Ok(mut meta) = serde_json::from_str::<SessionMeta>(&meta_str) else {
        return;
    };
    if let Some("completed" | "interrupted") = meta.status.as_deref() {
        return;
    }
    meta.status = Some("idle".to_string());
    if let Some(turn) = last_turn {
        meta.last_turn = Some(meta.last_turn.unwrap_or(0).max(turn));
    }
    if let Some(rounds) = rounds {
        meta.rounds = Some(meta.rounds.unwrap_or(0).max(rounds));
    }
    if let Ok(json) = serde_json::to_string_pretty(&meta) {
        if let Err(e) = write_session_meta_atomic(dir, &json) {
            eprintln!("session_log: failed to update session_meta.json: {}", e);
        }
    }
}

fn log_preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

pub fn mark_registered_session_logs_interrupted_now() -> Vec<PathBuf> {
    let dirs: Vec<PathBuf> = lock_open_session_log_dirs().iter().cloned().collect();
    let mut updated = Vec::new();
    for dir in dirs {
        if mark_session_meta_interrupted(&dir, None) {
            updated.push(dir);
        }
    }
    updated
}

/// Comprehensive structured session logger.
///
/// Writes to a directory containing:
/// - `session.jsonl`    — one JSON object per line, every event with metadata
/// - `session_meta.json` — session metadata (id, created_at, project_root, task)
/// - `turns/turn_NNN_model.txt`     — full model response for turn N
/// - `turns/turn_NNN_agent_in.json` — JSON commands sent to agent for turn N
/// - `turns/turn_NNN_stdout.txt`    — agent stdout for turn N
/// - `turns/turn_NNN_stderr.txt`    — agent stderr for turn N (if non-empty)
/// - `summary.json`                 — task/outcome/turn summary at session end
/// - `session_summary.json`         — rich usage/voice/CU statistics
///
/// AI agents can: read session.jsonl for an overview, grep by event/turn/level,
/// then drill into specific turn files for full content.
pub struct SessionLog {
    writer: BufWriter<File>,
    transcript_writer: Option<BufWriter<File>>,
    dir: PathBuf,
    session_id: String,
    current_turn: usize,
    summary_builder: SessionSummaryBuilder,
    /// Buffer for accumulating voice_log tokens into full utterances.
    /// Flushed to transcript on turnComplete or user_transcript.
    voice_utterance_buf: String,
    last_approval_resolved: Option<(u64, String)>,
    /// Latest context-snapshot sidecar per (source, session id) stream,
    /// for the rotate-on-write policy in
    /// [`Self::context_snapshot_for_session`]: writing a new snapshot
    /// deletes the previous file of the same stream, keeping per-session
    /// context disk O(1) instead of O(turns × context). Seeded at open
    /// from the rows an earlier process persisted, so a resumed session
    /// keeps rotating instead of stranding its predecessor's sidecar.
    last_context_snapshots: std::collections::HashMap<String, String>,
    /// Snapshot retention policy, resolved from the environment once at
    /// open (`INTENDANT_CONTEXT_SNAPSHOT_KEEP_ALL=1` keeps every sidecar).
    /// Injected as state — not read ambiently per call — so tests pin the
    /// policy they exercise instead of inheriting the shell's.
    keep_all_context_snapshots: bool,
}

/// The rotation-map key for one context-snapshot stream. One derivation
/// shared by the write path and the open-time reseed, so the two can
/// never drift.
pub(super) fn context_snapshot_stream_key(source: &str, session_id: Option<&str>) -> String {
    format!("{}\u{1f}{}", source, session_id.unwrap_or_default())
}

/// Rebuild the latest-sidecar-per-stream rotation state from the rows an
/// earlier process persisted. Without this, every restart/`--continue`
/// strands the previous process's latest sidecar forever — retention
/// would grow O(session reopenings). Streams session.jsonl line by line
/// (a resident session's log can be tens of MB — never buffered whole)
/// with a substring prefilter so only `context_snapshot` rows are parsed;
/// a damaged line or torn/invalid-UTF-8 tail is skipped per line (lossy)
/// without aborting the rows already folded. Run once per session open,
/// and only when rotation is active.
fn seed_context_snapshot_rotation(dir: &Path) -> std::collections::HashMap<String, String> {
    let mut latest = std::collections::HashMap::new();
    let Ok(file) = File::open(dir.join("session.jsonl")) else {
        return latest;
    };
    let mut reader = std::io::BufReader::new(file);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            // Keep whatever was folded so far; a damaged region ends the
            // seed, not the session open.
            Err(_) => break,
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if !line.contains("\"context_snapshot\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if row.get("event").and_then(|v| v.as_str()) != Some("context_snapshot") {
            continue;
        }
        let Some(file) = row.get("file").and_then(|v| v.as_str()) else {
            continue;
        };
        let data = row.get("data");
        let source = data
            .and_then(|d| d.get("source"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let session_id = data
            .and_then(|d| d.get("session_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty());
        latest.insert(
            context_snapshot_stream_key(source, session_id),
            file.to_string(),
        );
    }
    latest
}

/// Accumulates session statistics as events are logged.
/// Written to `session_summary.json` at session end.
#[derive(Default)]
struct SessionSummaryBuilder {
    start_time: Option<chrono::DateTime<chrono::Local>>,
    voice_provider: Option<String>,
    voice_model: Option<String>,
    voice_connections: usize,
    frames_sent: usize,
    cu_tasks: Vec<CuTaskSummary>,
    /// CU task currently in progress (captured on cu_task_start, moved to cu_tasks on complete).
    current_cu_task: Option<String>,
    current_cu_turns: usize,
    errors: Vec<ErrorSummary>,
    user_transcripts: Vec<String>,
    total_tokens: u64,
}

/// Summary of the entire session, written as `session_summary.json`.
#[derive(Serialize, Deserialize, Debug)]
pub struct SessionSummary {
    pub duration_secs: f64,
    pub voice_provider: Option<String>,
    pub voice_model: Option<String>,
    pub voice_connections: usize,
    pub voice_reconnects: usize,
    pub model_turns: usize,
    pub cu_tasks: Vec<CuTaskSummary>,
    pub frames_sent: usize,
    pub errors: Vec<ErrorSummary>,
    pub user_transcripts: Vec<String>,
    pub total_tokens: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CuTaskSummary {
    pub task: String,
    pub turns: usize,
    pub success: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ErrorSummary {
    pub category: String,
    pub reason: String,
    pub ts: String,
}

/// Entry in transcript.jsonl — simplified conversation log.
#[derive(Serialize)]
struct TranscriptEntry {
    ts: String,
    role: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools_called: Option<Vec<String>>,
}

impl SessionLog {
    /// Open (or create) a session log directory.
    /// The `path` argument is the directory (not a file).
    /// If resuming an existing session, reads the session_id from session_meta.json.
    pub fn open(dir: PathBuf) -> std::io::Result<Self> {
        Self::open_with_retention(dir, bus_events::context_snapshot_keep_all())
    }

    /// [`Self::open`] with the snapshot-retention policy injected instead
    /// of resolved from the environment. Production goes through `open`
    /// (env resolved once per process); tests construct through this seam
    /// so an ambient `INTENDANT_CONTEXT_SNAPSHOT_KEEP_ALL` can neither
    /// skip the rotation-state seeding nor mask rotation itself.
    pub(crate) fn open_with_retention(
        dir: PathBuf,
        keep_all_context_snapshots: bool,
    ) -> std::io::Result<Self> {
        // Session logs hold conversation content (transcripts, tool I/O,
        // context snapshots) — owner-only from creation: 0700 dirs, 0600
        // files on Unix (Windows relies on the profile ACL).
        create_private_dir_all(&dir)?;
        create_private_dir_all(&dir.join("turns"))?;
        let log_dir = dir.clone();

        // Try to read existing session_id from meta, or derive from directory name
        let session_id = if let Ok(meta_str) = fs::read_to_string(dir.join("session_meta.json")) {
            if let Ok(meta) = serde_json::from_str::<SessionMeta>(&meta_str) {
                meta.session_id
            } else {
                dir.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| Uuid::new_v4().to_string())
            }
        } else {
            dir.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| Uuid::new_v4().to_string())
        };

        let file = private_file_options()
            .append(true)
            .open(dir.join("session.jsonl"))?;
        let transcript_file = private_file_options()
            .append(true)
            .open(dir.join("transcript.jsonl"))
            .ok()
            .map(BufWriter::new);
        let mut log = Self {
            writer: BufWriter::new(file),
            transcript_writer: transcript_file,
            dir,
            session_id,
            current_turn: 0,
            summary_builder: SessionSummaryBuilder {
                start_time: Some(Local::now()),
                ..Default::default()
            },
            voice_utterance_buf: String::new(),
            last_approval_resolved: None,
            // Seeding only matters when rotation is active — under
            // keep-all nothing is ever deleted, so skip the log pass.
            last_context_snapshots: if keep_all_context_snapshots {
                std::collections::HashMap::new()
            } else {
                seed_context_snapshot_rotation(&log_dir)
            },
            keep_all_context_snapshots,
        };
        log.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "session_start".to_string(),
            level: Some("info".to_string()),
            message: Some(format!(
                "Session started at {}",
                Local::now().format("%Y-%m-%d %H:%M:%S")
            )),
            data: None,
            file: None,
            file2: None,
        });
        register_open_session_log_dir(&log_dir);
        Ok(log)
    }

    /// Write session metadata to `session_meta.json`.
    /// Call after open() to persist session identity and context.
    pub fn write_meta(&self, project_root: Option<&Path>, task: Option<&str>) {
        self.write_meta_with_name_and_role(project_root, task, None, None);
    }

    /// Write session metadata with an optional user-facing session name.
    pub fn write_meta_with_name(
        &self,
        project_root: Option<&Path>,
        task: Option<&str>,
        name: Option<&str>,
    ) {
        self.write_meta_with_name_and_role(project_root, task, name, None);
    }

    /// Write session metadata with an explicit role marker (e.g. `resident`
    /// for the daemon's own base session). The role survives in
    /// `session_meta.json` so the session catalog can tell the daemon's
    /// resident session apart from an abandoned user task after this
    /// process exits.
    pub fn write_meta_with_role(
        &self,
        project_root: Option<&Path>,
        task: Option<&str>,
        role: Option<&str>,
    ) {
        self.write_meta_with_name_and_role(project_root, task, None, role);
    }

    fn write_meta_with_name_and_role(
        &self,
        project_root: Option<&Path>,
        task: Option<&str>,
        name: Option<&str>,
        role: Option<&str>,
    ) {
        let existing = fs::read_to_string(self.dir.join("session_meta.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<SessionMeta>(&raw).ok());
        let (
            existing_name,
            existing_worktree,
            existing_limit_park,
            existing_safeguards_flag,
            existing_bg_park,
            existing_native_wakeup,
        ) = existing
            .map(|meta| {
                (
                    meta.name,
                    meta.worktree,
                    meta.limit_park,
                    meta.safeguards_flag,
                    meta.bg_park,
                    meta.native_wakeup,
                )
            })
            .unwrap_or((None, None, None, None, None, None));
        let meta = SessionMeta {
            session_id: self.session_id.clone(),
            created_at: Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            created_at_ms: Some(Self::ts_ms()),
            project_root: project_root.map(|p| p.to_string_lossy().to_string()),
            name: name.map(|n| n.to_string()).or(existing_name),
            task: task.map(|t| t.to_string()),
            status: Some("running".to_string()),
            last_turn: None,
            role: role.map(|r| r.to_string()),
            rounds: None,
            // Worktree linkage is written once at launch and survives every
            // later meta rewrite (resume, rename), like the session name.
            worktree: existing_worktree,
            // Park transitions alone touch the marker; a meta rewrite
            // mid-park (a credential-reload respawn's write_meta) must
            // not silently release it.
            limit_park: existing_limit_park,
            // The safeguards flag is terminal for the conversation — no
            // meta rewrite may ever drop it.
            safeguards_flag: existing_safeguards_flag,
            // Park transitions alone touch the marker (same law as
            // limit_park): a respawn's meta rewrite must not silently
            // release a wait — or erase a died-with-restart statement.
            bg_park: existing_bg_park,
            // Same law: only the wakeup lanes (arm/stop/deliver/retire,
            // the respawn takeover, the exit backstop, the boot pass)
            // touch the marker — a meta rewrite must not drop a pending
            // wake or erase a lost-timer statement.
            native_wakeup: existing_native_wakeup,
        };
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            if let Err(e) = write_session_meta_atomic(&self.dir, &json) {
                eprintln!("session_log: failed to write session_meta.json: {}", e);
            }
        }
    }

    /// Record (or update) the session's git-worktree linkage in
    /// `session_meta.json`. Call after `write_meta*` has created the file;
    /// the linkage then survives later meta rewrites.
    pub fn write_meta_worktree(&self, worktree: &SessionWorktreeMeta) {
        let meta_path = self.dir.join("session_meta.json");
        let Some(mut meta) = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SessionMeta>(&raw).ok())
        else {
            eprintln!(
                "session_log: cannot record worktree linkage before session_meta.json exists"
            );
            return;
        };
        meta.worktree = Some(worktree.clone());
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            if let Err(e) = write_session_meta_atomic(&self.dir, &json) {
                eprintln!("session_log: failed to write session_meta.json: {}", e);
            }
        }
    }

    /// Record (or clear) the durable rate-limit-park marker in
    /// `session_meta.json` (see [`SessionMeta::limit_park`]). Missing or
    /// unreadable meta is a quiet no-op: the marker is best-effort
    /// recovery evidence, never worth failing a park transition over.
    pub fn set_limit_park(&self, park: Option<SessionLimitParkMeta>) {
        let meta_path = self.dir.join("session_meta.json");
        let Some(mut meta) = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SessionMeta>(&raw).ok())
        else {
            return;
        };
        if meta.limit_park == park {
            return;
        }
        meta.limit_park = park;
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            if let Err(e) = write_session_meta_atomic(&self.dir, &json) {
                eprintln!("session_log: failed to write session_meta.json: {}", e);
            }
        }
    }

    /// Record (or clear) the durable background-task-park marker in
    /// `session_meta.json` (see [`SessionMeta::bg_park`]). Missing or
    /// unreadable meta is a quiet no-op, like [`Self::set_limit_park`].
    pub fn set_bg_park(&self, park: Option<SessionBgParkMeta>) {
        let meta_path = self.dir.join("session_meta.json");
        let Some(mut meta) = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SessionMeta>(&raw).ok())
        else {
            return;
        };
        if meta.bg_park == park {
            return;
        }
        meta.bg_park = park;
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            if let Err(e) = write_session_meta_atomic(&self.dir, &json) {
                eprintln!("session_log: failed to write session_meta.json: {}", e);
            }
        }
    }

    /// Clear the bg-park marker unless it records a died-with-restart
    /// statement: activity settling quietly to idle (a respawned
    /// backend's empty round) must not erase the attention state — only
    /// real work does, via `set_bg_park(None)` on a turn-state publish.
    pub fn clear_bg_park_if_live(&self) {
        let meta_path = self.dir.join("session_meta.json");
        let Some(mut meta) = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SessionMeta>(&raw).ok())
        else {
            return;
        };
        if meta
            .bg_park
            .as_ref()
            .is_none_or(|park| park.died_cause.is_some())
        {
            return;
        }
        meta.bg_park = None;
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            if let Err(e) = write_session_meta_atomic(&self.dir, &json) {
                eprintln!("session_log: failed to write session_meta.json: {}", e);
            }
        }
    }

    /// Record (or clear) the durable native-wakeup marker in
    /// `session_meta.json` (see [`SessionMeta::native_wakeup`]). Missing
    /// or unreadable meta is a quiet no-op, like [`Self::set_limit_park`].
    pub fn set_native_wakeup(&self, wakeup: Option<SessionNativeWakeupMeta>) {
        let meta_path = self.dir.join("session_meta.json");
        let Some(mut meta) = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SessionMeta>(&raw).ok())
        else {
            return;
        };
        if meta.native_wakeup == wakeup {
            return;
        }
        meta.native_wakeup = wakeup;
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            if let Err(e) = write_session_meta_atomic(&self.dir, &json) {
                eprintln!("session_log: failed to write session_meta.json: {}", e);
            }
        }
    }

    /// Record the durable provider-safeguards flag in `session_meta.json`
    /// (see [`SessionMeta::safeguards_flag`]). Set-only — the flag is
    /// terminal for the conversation and no lane clears it. Missing or
    /// unreadable meta is a quiet no-op, like [`Self::set_limit_park`].
    pub fn set_safeguards_flag(&self, flag: SessionSafeguardsFlagMeta) {
        let meta_path = self.dir.join("session_meta.json");
        let Some(mut meta) = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SessionMeta>(&raw).ok())
        else {
            return;
        };
        if meta.safeguards_flag.as_ref() == Some(&flag) {
            return;
        }
        meta.safeguards_flag = Some(flag);
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            if let Err(e) = write_session_meta_atomic(&self.dir, &json) {
                eprintln!("session_log: failed to write session_meta.json: {}", e);
            }
        }
    }

    /// Resolve the session log directory.
    /// If `override_path` is set (via --log-file), use that as the directory.
    /// Otherwise, pick a fresh UUID-named directory under
    /// `<INTENDANT_HOME or ~/.intendant>/logs`.
    ///
    /// Pure path computation — nothing is created on disk until `open()`,
    /// so a caller that bails before opening can't strand an empty session
    /// directory in the logs tree.
    pub fn resolve_path(override_path: Option<&str>) -> PathBuf {
        if let Some(path) = override_path {
            return PathBuf::from(path);
        }

        // A fresh UUID-named directory for each top-level caller invocation.
        let session_id = Uuid::new_v4().to_string();
        crate::platform::intendant_home()
            .join("logs")
            .join(&session_id)
    }

    /// [`SessionLog::resolve_path`] against an explicit home: mints the
    /// fresh UUID dir under `<home>/.intendant/logs`. The supervisor mints
    /// through its `logs_home()` so tests' spawned sessions land in the
    /// injected scratch home instead of the machine's real store; the
    /// ambient variant stays the CLI/startup edge.
    pub fn resolve_path_in_home(home: &Path, override_path: Option<&str>) -> PathBuf {
        if let Some(path) = override_path {
            return PathBuf::from(path);
        }
        let session_id = Uuid::new_v4().to_string();
        crate::platform::intendant_home_in(home)
            .join("logs")
            .join(&session_id)
    }

    /// Find the most recent session for a given project root.
    /// Scans the ambient state root's `logs/*/session_meta.json`, filters by
    /// project_root, and returns the most recently created session.
    pub fn find_latest_session(project_root: &Path) -> Option<(String, PathBuf)> {
        let logs_dir = crate::platform::intendant_home().join("logs");
        if !logs_dir.is_dir() {
            return None;
        }

        let project_root_str = project_root.to_string_lossy().to_string();
        let mut best: Option<(String, PathBuf, String)> = None; // (session_id, dir, created_at)

        if let Ok(entries) = fs::read_dir(&logs_dir) {
            for entry in entries.flatten() {
                let meta_path = entry.path().join("session_meta.json");
                if !meta_path.exists() {
                    continue;
                }
                if let Ok(meta_str) = fs::read_to_string(&meta_path) {
                    if let Ok(meta) = serde_json::from_str::<SessionMeta>(&meta_str) {
                        // Skip sub-agent sessions (they shouldn't be resumed as top-level)
                        if let Some(ref role) = meta.role {
                            match role.as_str() {
                                "orchestrator" | "research" | "implementation" | "testing" => {
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        if meta.project_root.as_deref() == Some(&project_root_str) {
                            let dominated = match &best {
                                Some((_, _, best_created)) => meta.created_at > *best_created,
                                None => true,
                            };
                            if dominated {
                                best = Some((meta.session_id, entry.path(), meta.created_at));
                            }
                        }
                    }
                }
            }
        }

        best.map(|(id, dir, _)| (id, dir))
    }

    /// Find a session by its ID (UUID prefix or full UUID).
    /// Checks the ambient state root's `logs/{id}/` directly, then scans for
    /// prefix matches.
    pub fn find_session_by_id(session_id: &str) -> Option<PathBuf> {
        Self::find_session_by_id_in_home(&crate::platform::home_dir(), session_id)
    }

    pub fn find_session_by_id_in_home(home: &Path, session_id: &str) -> Option<PathBuf> {
        // Path-form ids ("resume by path": absolute, or containing a
        // separator) resolve through the anchored helper — the path must
        // land inside the logs root, so a pasted log-dir path keeps
        // working without turning session lookup into an
        // arbitrary-directory read. This runs FIRST because
        // `logs_dir.join(absolute_path)` would silently replace the base.
        if crate::session_names::session_id_looks_like_path(session_id) {
            return crate::session_names::intendant_session_dir_from_slash_path(home, session_id);
        }

        let logs_dir = crate::platform::intendant_home_in(home).join("logs");

        // Direct match (dir name == session_id)
        let direct = logs_dir.join(session_id);
        if direct.is_dir() && direct.join("session_meta.json").exists() {
            return Some(direct);
        }

        if !logs_dir.is_dir() {
            return None;
        }

        // Memoized resolution: this lookup used to scan every session dir
        // AND read every session_meta.json per call — repeated resolutions
        // of the same id (MCP event routing, launch paths) paid a full
        // store scan each time. A hit is re-validated against the live
        // filesystem before it is trusted; misses fall through to the
        // scan. Negative results are never cached (the session may be
        // created a moment later).
        if let Some(dir) = cached_session_dir_for_id(home, session_id) {
            return Some(dir);
        }

        // Pass 1 — directory names only (no file reads): prefix match.
        // The legacy single pass interleaved meta reads with the name
        // scan, so an id resolvable by name could still pay meta reads
        // for every dir readdir happened to yield first.
        let mut entries: Vec<PathBuf> = Vec::new();
        if let Ok(dir_entries) = fs::read_dir(&logs_dir) {
            for entry in dir_entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with(session_id) && path.is_dir() {
                    store_cached_session_dir_for_id(
                        home,
                        session_id,
                        &path,
                        SessionDirLookupValidation::NamePrefix,
                    );
                    return Some(path);
                }
                entries.push(path);
            }
        }

        // Pass 2 — the expensive primitive: read each session_meta.json
        // for an exact or prefix session_id match.
        for path in entries {
            let meta_path = path.join("session_meta.json");
            if let Ok(meta_str) = fs::read_to_string(&meta_path) {
                if let Ok(meta) = serde_json::from_str::<SessionMeta>(&meta_str) {
                    if meta.session_id == session_id || meta.session_id.starts_with(session_id) {
                        store_cached_session_dir_for_id(
                            home,
                            session_id,
                            &path,
                            meta_fingerprint(&meta_path)
                                .map(SessionDirLookupValidation::MetaFingerprint)
                                .unwrap_or(SessionDirLookupValidation::NamePrefix),
                        );
                        return Some(path);
                    }
                }
            }
        }

        None
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn ts() -> String {
        Local::now().format("%H:%M:%S%.3f").to_string()
    }

    fn ts_ms() -> i64 {
        Utc::now().timestamp_millis()
    }

    fn emit(&mut self, event: LogEvent) {
        if let Err(e) = self.emit_checked(event) {
            eprintln!("session_log: failed to write log event: {}", e);
        }
    }

    /// Fallible emit: serialize straight into the writer (the intermediate
    /// String per event bought nothing on this universal append path) and
    /// flush — the flush per record is the durability contract for tail
    /// readers. Callers whose follow-up is only safe once the row is
    /// durably queued (context-snapshot rotation deletes its predecessor)
    /// branch on the result; everything else uses the fire-and-forget
    /// [`Self::emit`].
    fn emit_checked(&mut self, event: LogEvent) -> std::io::Result<()> {
        serde_json::to_writer(&mut self.writer, &event).map_err(std::io::Error::other)?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }

    /// Test seam: swap the session.jsonl writer for a read-only handle so
    /// the next emit fails at flush — exercises contracts that must hold
    /// when a row cannot be made durable (disk full, revoked handle).
    #[cfg(test)]
    pub(crate) fn sabotage_writer_for_tests(&mut self) {
        if let Ok(file) = File::open(self.dir.join("session.jsonl")) {
            self.writer = BufWriter::new(file);
        }
    }

    fn emit_transcript(&mut self, entry: TranscriptEntry) {
        if let Some(ref mut w) = self.transcript_writer {
            let _ = serde_json::to_writer(&mut *w, &entry)
                .map_err(std::io::Error::other)
                .and_then(|()| w.write_all(b"\n"));
            let _ = w.flush();
        }
    }

    // ---- CU (Computer Use) structured events ----

    /// Log the start of a CU task.
    pub fn cu_task_start(
        &mut self,
        task: &str,
        provider: &str,
        model: &str,
        cu_enabled: bool,
        cu_display: Option<(u32, u32)>,
        ref_images: usize,
    ) {
        self.summary_builder.current_cu_task = Some(task.to_string());
        self.summary_builder.current_cu_turns = 0;
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "cu_task_start".to_string(),
            level: Some("info".to_string()),
            message: Some(format!("CU task: {} ({}:{})", task, provider, model)),
            data: Some(serde_json::json!({
                "task": task,
                "provider": provider,
                "model": model,
                "cu_enabled": cu_enabled,
                "cu_display": cu_display,
                "ref_images": ref_images,
            })),
            file: None,
            file2: None,
        });
    }

    /// Log a CU turn with structured data.
    #[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
    pub fn cu_turn(
        &mut self,
        turn: usize,
        content_len: usize,
        cu_calls: usize,
        tool_calls: usize,
        prompt_tokens: u64,
        completion_tokens: u64,
        actions: &[String],
    ) {
        self.summary_builder.current_cu_turns = turn;
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "cu_turn".to_string(),
            level: Some("info".to_string()),
            message: Some(format!(
                "CU turn {}: cu_calls={}, tool_calls={}, actions={:?}",
                turn, cu_calls, tool_calls, actions
            )),
            data: Some(serde_json::json!({
                "turn": turn,
                "content_len": content_len,
                "cu_calls": cu_calls,
                "tool_calls": tool_calls,
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "actions": actions,
            })),
            file: None,
            file2: None,
        });
    }

    /// Log CU task completion.
    pub fn cu_task_complete(&mut self, turns: usize, success: bool, summary: &str) {
        self.summary_builder.cu_tasks.push(CuTaskSummary {
            task: self
                .summary_builder
                .current_cu_task
                .take()
                .unwrap_or_else(|| summary.to_string()),
            turns,
            success,
        });
        self.summary_builder.current_cu_turns = 0;
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "cu_task_complete".to_string(),
            level: Some("info".to_string()),
            message: Some(format!("CU complete: {} ({} turns)", summary, turns)),
            data: Some(serde_json::json!({
                "turns": turns,
                "success": success,
                "summary": summary,
            })),
            file: None,
            file2: None,
        });
    }

    /// Log CU task error or escalation.
    pub fn cu_task_error(&mut self, error: &str, escalated_to: Option<&str>) {
        self.summary_builder.errors.push(ErrorSummary {
            category: "cu_error".to_string(),
            reason: error.to_string(),
            ts: Self::ts(),
        });
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "cu_task_error".to_string(),
            level: Some("warn".to_string()),
            message: Some(format!("CU error: {}", error)),
            data: Some(serde_json::json!({
                "error": error,
                "escalated_to": escalated_to,
            })),
            file: None,
            file2: None,
        });
    }

    // ---- Error categorization ----

    /// Log a categorized error with structured metadata.
    #[allow(dead_code)]
    pub fn categorized_error(
        &mut self,
        category: &str,
        reason: &str,
        code: Option<&str>,
        provider: Option<&str>,
    ) {
        self.summary_builder.errors.push(ErrorSummary {
            category: category.to_string(),
            reason: reason.to_string(),
            ts: Self::ts(),
        });
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: if self.current_turn > 0 {
                Some(self.current_turn)
            } else {
                None
            },
            event: "error".to_string(),
            level: Some("error".to_string()),
            message: Some(reason.to_string()),
            data: Some(serde_json::json!({
                "category": category,
                "code": code,
                "reason": reason,
                "provider": provider,
            })),
            file: None,
            file2: None,
        });
    }

    // ---- Session summary ----

    /// Write `session_summary.json` with accumulated statistics.
    pub fn write_session_summary(&mut self) {
        self.flush_voice_utterance();
        // Rebuild transcript.jsonl from session.jsonl to ensure completeness.
        // The real-time buffering may have missed events due to race conditions.
        self.rebuild_transcript();

        // Fallback: scan session.jsonl for data the builder might have missed
        // due to race conditions (event bus hasn't flushed when summary writes).
        let _ = self.writer.flush();
        if let Ok(content) = fs::read_to_string(self.dir.join("session.jsonl")) {
            for line in content.lines() {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                match val["event"].as_str().unwrap_or("") {
                    "live_usage_update" | "presence_usage_update" => {
                        if let Some(t) = val["data"]["total_tokens"].as_u64() {
                            if t > self.summary_builder.total_tokens {
                                self.summary_builder.total_tokens = t;
                            }
                        }
                    }
                    "voice_usage" => {
                        // Parse from detail string "tokens: total=28000 ..."
                        if let Some(detail) = val["data"]["detail"].as_str() {
                            if let Some(ts) = detail.split("total=").nth(1) {
                                if let Some(n) = ts.split_whitespace().next() {
                                    if let Ok(t) = n.parse::<u64>() {
                                        if t > self.summary_builder.total_tokens {
                                            self.summary_builder.total_tokens = t;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let duration = self
            .summary_builder
            .start_time
            .map(|s| (Local::now() - s).num_milliseconds() as f64 / 1000.0)
            .unwrap_or(0.0);
        // Include in-progress CU task if session ended mid-task
        let mut cu_tasks = self.summary_builder.cu_tasks.clone();
        if let Some(ref task) = self.summary_builder.current_cu_task {
            let already_recorded = cu_tasks.iter().any(|t| t.task == *task);
            if !already_recorded && self.summary_builder.current_cu_turns > 0 {
                cu_tasks.push(CuTaskSummary {
                    task: task.clone(),
                    turns: self.summary_builder.current_cu_turns,
                    success: false,
                });
            }
        }
        // Count model turns from the rebuilt transcript
        let model_turns = if self.dir.join("transcript.jsonl").exists() {
            fs::read_to_string(self.dir.join("transcript.jsonl"))
                .ok()
                .map(|c| {
                    c.lines()
                        .filter(|l| {
                            serde_json::from_str::<serde_json::Value>(l)
                                .ok()
                                .and_then(|v| v["role"].as_str().map(|r| r == "model"))
                                .unwrap_or(false)
                        })
                        .count()
                })
                .unwrap_or(0)
        } else {
            0
        };

        let summary = SessionSummary {
            duration_secs: duration,
            voice_provider: self.summary_builder.voice_provider.clone(),
            voice_model: self.summary_builder.voice_model.clone(),
            voice_connections: self.summary_builder.voice_connections,
            voice_reconnects: self.summary_builder.voice_connections.saturating_sub(1),
            model_turns,
            cu_tasks,
            frames_sent: self.summary_builder.frames_sent,
            errors: self.summary_builder.errors.clone(),
            user_transcripts: self.summary_builder.user_transcripts.clone(),
            total_tokens: self.summary_builder.total_tokens,
        };
        let path = self.dir.join("session_summary.json");
        if let Ok(json) = serde_json::to_string_pretty(&summary) {
            if let Err(e) = write_private_file(&path, &json) {
                eprintln!("session_log: failed to write session_summary.json: {}", e);
            }
        }
    }

    /// Write content to a turn-specific file and return its relative path.
    ///
    /// Overwrites existing content. Use [`append_turn_file`] for streams
    /// like stdout/stderr that accumulate multiple writes within one turn.
    ///
    /// [`append_turn_file`]: Self::append_turn_file
    fn write_turn_file(&self, suffix: &str, content: &str) -> Option<String> {
        let relative = format!("turns/turn_{:03}_{}", self.current_turn, suffix);
        let path = self.dir.join(&relative);
        if write_private_file(&path, content).is_ok() {
            Some(relative)
        } else {
            None
        }
    }

    /// Append content to a turn-specific file and return its relative path.
    ///
    /// If the file already has content, writes a blank-line separator first
    /// so successive entries remain visually distinct when read back. Returns
    /// `None` if the OS write fails — the caller should then drop the `file`
    /// reference from the session-log event so downstream readers don't chase
    /// a phantom path.
    fn append_turn_file(&self, suffix: &str, content: &str) -> Option<String> {
        self.append_turn_file_span(suffix, content)
            .map(|span| span.relative)
    }

    fn append_turn_file_span(&self, suffix: &str, content: &str) -> Option<TurnFileSpan> {
        let relative = format!("turns/turn_{:03}_{}", self.current_turn, suffix);
        let path = self.dir.join(&relative);
        let mut file = private_file_options().append(true).open(&path).ok()?;
        // One post-open fstat serves both the has-content test and the
        // span offset (the pre-open stat was a wasted syscall on this
        // per-output-chunk path).
        let mut offset = file.metadata().ok()?.len();
        if offset > 0 && file.write_all(b"\n").is_ok() {
            offset += 1;
        }
        if file.write_all(content.as_bytes()).is_ok() {
            Some(TurnFileSpan {
                relative,
                offset,
                len: content.len() as u64,
            })
        } else {
            None
        }
    }

    // ---- Public logging methods ----

    pub fn info(&mut self, msg: &str) {
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: if self.current_turn > 0 {
                Some(self.current_turn)
            } else {
                None
            },
            event: "info".to_string(),
            level: Some("info".to_string()),
            message: Some(msg.to_string()),
            data: None,
            file: None,
            file2: None,
        });
    }

    pub fn warn(&mut self, msg: &str) {
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: if self.current_turn > 0 {
                Some(self.current_turn)
            } else {
                None
            },
            event: "warn".to_string(),
            level: Some("warn".to_string()),
            message: Some(msg.to_string()),
            data: None,
            file: None,
            file2: None,
        });
    }

    /// Log a user message row (`[user] …`) with the live lane's turn
    /// metadata and renderable attachment refs in `data`, so replay can
    /// serve the row tagged exactly like the live `UserMessageLog` wire
    /// row (the cross-lane dedupe key). Stays an ordinary `info` event —
    /// old readers that ignore `data` render it exactly as before — and
    /// when there is no metadata at all the emitted line is byte-shaped
    /// like a plain `info(&format!("[user] {msg}"))`.
    pub fn user_message(
        &mut self,
        msg: &str,
        user_turn_index: Option<u32>,
        user_turn_revision: Option<u32>,
        replacement_for_user_turn_index: Option<u32>,
        attachments: &[crate::types::SessionNoteAttachment],
    ) {
        let mut data = serde_json::Map::new();
        if let Some(index) = user_turn_index {
            data.insert("user_turn_index".to_string(), index.into());
        }
        if let Some(revision) = user_turn_revision {
            data.insert("user_turn_revision".to_string(), revision.into());
        }
        if let Some(replaced) = replacement_for_user_turn_index {
            data.insert(
                "replacement_for_user_turn_index".to_string(),
                replaced.into(),
            );
        }
        if !attachments.is_empty() {
            if let Ok(refs) = serde_json::to_value(attachments) {
                data.insert("attachments".to_string(), refs);
            }
        }
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: if self.current_turn > 0 {
                Some(self.current_turn)
            } else {
                None
            },
            event: "info".to_string(),
            level: Some("info".to_string()),
            message: Some(format!("[user] {}", msg)),
            data: (!data.is_empty()).then_some(serde_json::Value::Object(data)),
            file: None,
            file2: None,
        });
    }

    /// Log a voice transcript from the browser presence model.
    pub fn voice_log(&mut self, text: &str, seq: u64, tool_context: Option<&str>) {
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "voice_log".to_string(),
            level: Some("info".to_string()),
            message: Some(text.to_string()),
            data: Some(serde_json::json!({
                "seq": seq,
                "tool_context": tool_context,
            })),
            file: None,
            file2: None,
        });
        // Buffer voice tokens into full utterances (flushed on turnComplete
        // via voice_protocol). Writing per-token produces unreadable transcripts.
        if tool_context.is_none() || tool_context == Some("transcript") {
            self.voice_utterance_buf.push_str(text);
        }
    }

    /// Log a server-side user speech transcript (from Whisper API).
    pub fn user_transcript(&mut self, text: &str, seq: u64) {
        // Flush any buffered model speech before the user turn
        self.flush_voice_utterance();
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "user_transcript".to_string(),
            level: Some("info".to_string()),
            message: Some(text.to_string()),
            data: Some(serde_json::json!({ "seq": seq })),
            file: None,
            file2: None,
        });
        self.summary_builder.user_transcripts.push(text.to_string());
        self.emit_transcript(TranscriptEntry {
            ts: Self::ts(),
            role: "user".to_string(),
            text: text.to_string(),
            tools_called: None,
        });
    }

    /// Log a presence checkpoint (context summary from browser model).
    pub fn presence_checkpoint(&mut self, summary: &str, last_event_seq: u64) {
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "presence_checkpoint".to_string(),
            level: Some("info".to_string()),
            message: Some(summary.to_string()),
            data: Some(serde_json::json!({
                "last_event_seq": last_event_seq,
            })),
            file: None,
            file2: None,
        });
    }

    /// Log a browser presence connect event.
    pub fn presence_connected(&mut self, provider: Option<&str>, model: Option<&str>) {
        self.summary_builder.voice_connections += 1;
        if let Some(p) = provider {
            self.summary_builder.voice_provider = Some(p.to_string());
        }
        if let Some(m) = model {
            self.summary_builder.voice_model = Some(m.to_string());
        }
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "presence_connected".to_string(),
            level: Some("info".to_string()),
            message: Some(format!(
                "Browser presence connected ({}:{})",
                provider.unwrap_or("unknown"),
                model.unwrap_or("unknown"),
            )),
            data: Some(serde_json::json!({
                "provider": provider,
                "model": model,
            })),
            file: None,
            file2: None,
        });
    }

    /// Log a browser presence disconnect event.
    pub fn presence_disconnected(&mut self) {
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: "presence_disconnected".to_string(),
            level: Some("info".to_string()),
            message: Some("Browser presence disconnected".to_string()),
            data: None,
            file: None,
            file2: None,
        });
    }

    /// Log a voice/presence diagnostic — delegates to typed event methods.
    /// Kept as the public API so callers don't need to change.
    pub fn voice_diagnostic(&mut self, kind: &str, detail: &str) {
        match kind {
            "audio_send" => self.voice_audio(kind, detail),
            "video_send" | "frame_skip" => self.voice_frame(kind, detail),
            "gemini_usage" => self.voice_usage(kind, detail),
            "error" | "gemini_close" | "action_drop" => self.voice_error(kind, detail),
            _ => self.voice_protocol(kind, detail),
        }
    }

    /// Audio chunk telemetry (high-frequency, skip in most views).
    pub fn voice_audio(&mut self, kind: &str, detail: &str) {
        self.emit_voice("voice_audio", "debug", kind, detail);
    }

    /// Protocol lifecycle: setupComplete, turnComplete, connected, interrupted, etc.
    pub fn voice_protocol(&mut self, kind: &str, detail: &str) {
        // Flush buffered voice tokens to transcript on turnComplete
        if detail.starts_with("turnComplete")
            || kind == "gemini_msg" && detail.contains("turnComplete")
        {
            self.flush_voice_utterance();
        }
        self.emit_voice("voice_protocol", "debug", kind, detail);
    }

    /// Rebuild transcript.jsonl from session.jsonl at session end.
    /// Aggregates per-token voice_log events into full utterances per turn,
    /// using voice_protocol/turnComplete as turn boundaries.
    fn rebuild_transcript(&mut self) {
        let _ = self.writer.flush();
        let session_path = self.dir.join("session.jsonl");
        let content = match fs::read_to_string(&session_path) {
            Ok(c) => c,
            Err(_) => return,
        };

        let mut entries: Vec<TranscriptEntry> = Vec::new();
        let mut model_buf = String::new();
        let mut model_ts = String::new();

        for line in content.lines() {
            let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let event = val["event"].as_str().unwrap_or("");
            let ts = val["ts"].as_str().unwrap_or("").to_string();

            match event {
                "user_transcript" => {
                    // Flush any buffered model speech first
                    let trimmed = model_buf.trim().to_string();
                    if !trimmed.is_empty() {
                        entries.push(TranscriptEntry {
                            ts: model_ts.clone(),
                            role: "model".to_string(),
                            text: trimmed,
                            tools_called: None,
                        });
                        model_buf.clear();
                    }
                    let text = val["message"].as_str().unwrap_or("").to_string();
                    if !text.is_empty() {
                        entries.push(TranscriptEntry {
                            ts,
                            role: "user".to_string(),
                            text,
                            tools_called: None,
                        });
                    }
                }
                "voice_log" => {
                    let ctx = val["data"]["tool_context"].as_str().unwrap_or("");
                    if ctx.is_empty() || ctx == "transcript" {
                        let text = val["message"].as_str().unwrap_or("");
                        if model_buf.is_empty() {
                            model_ts = ts;
                        }
                        model_buf.push_str(text);
                    }
                }
                "tool_request" => {
                    let tool = val["data"]["tool"].as_str().unwrap_or("unknown");
                    let args = val["data"]["args"]
                        .as_object()
                        .map(|o| serde_json::to_string(o).unwrap_or_default())
                        .unwrap_or_default();
                    entries.push(TranscriptEntry {
                        ts,
                        role: "model".to_string(),
                        text: format!("[tool:{}] {}", tool, args),
                        tools_called: Some(vec![tool.to_string()]),
                    });
                }
                "voice_protocol" => {
                    let detail = val["data"]["detail"].as_str().unwrap_or("");
                    // Flush on turnComplete or interrupted
                    if detail.contains("turnComplete") || detail.contains("interrupted") {
                        let trimmed = model_buf.trim().to_string();
                        if !trimmed.is_empty() {
                            entries.push(TranscriptEntry {
                                ts: model_ts.clone(),
                                role: "model".to_string(),
                                text: trimmed,
                                tools_called: None,
                            });
                            model_buf.clear();
                        }
                    }
                }
                // Also handle legacy voice_diagnostic for older session.jsonl
                "voice_diagnostic" => {
                    let kind = val["data"]["kind"].as_str().unwrap_or("");
                    let detail = val["data"]["detail"].as_str().unwrap_or("");
                    if kind == "gemini_msg"
                        && (detail.contains("turnComplete") || detail.contains("interrupted"))
                    {
                        let trimmed = model_buf.trim().to_string();
                        if !trimmed.is_empty() {
                            entries.push(TranscriptEntry {
                                ts: model_ts.clone(),
                                role: "model".to_string(),
                                text: trimmed,
                                tools_called: None,
                            });
                            model_buf.clear();
                        }
                    }
                }
                _ => {}
            }
        }
        // Flush remaining
        let trimmed = model_buf.trim().to_string();
        if !trimmed.is_empty() {
            entries.push(TranscriptEntry {
                ts: model_ts,
                role: "model".to_string(),
                text: trimmed,
                tools_called: None,
            });
        }

        // Overwrite transcript.jsonl with clean aggregated version
        if !entries.is_empty() {
            let transcript_path = self.dir.join("transcript.jsonl");
            if let Ok(f) = private_file_options().truncate(true).open(&transcript_path) {
                let mut w = BufWriter::new(f);
                for entry in &entries {
                    if let Ok(json) = serde_json::to_string(entry) {
                        let _ = writeln!(w, "{}", json);
                    }
                }
                let _ = w.flush();
            }
        }
    }

    /// Flush the buffered voice utterance to transcript.jsonl.
    fn flush_voice_utterance(&mut self) {
        let text = self.voice_utterance_buf.trim().to_string();
        if !text.is_empty() {
            self.emit_transcript(TranscriptEntry {
                ts: Self::ts(),
                role: "model".to_string(),
                text,
                tools_called: None,
            });
        }
        self.voice_utterance_buf.clear();
    }

    /// Video frame send telemetry.
    pub fn voice_frame(&mut self, kind: &str, detail: &str) {
        self.summary_builder.frames_sent += 1;
        self.emit_voice("voice_frame", "debug", kind, detail);
    }

    /// Live model token usage.
    pub fn voice_usage(&mut self, kind: &str, detail: &str) {
        // Extract total tokens from detail string like "tokens: total=3099 prompt=..."
        if let Some(total_str) = detail.split("total=").nth(1) {
            if let Some(num_str) = total_str.split_whitespace().next() {
                if let Ok(total) = num_str.parse::<u64>() {
                    // Use the max seen (cumulative) rather than adding (already cumulative)
                    if total > self.summary_builder.total_tokens {
                        self.summary_builder.total_tokens = total;
                    }
                }
            }
        }
        self.emit_voice("voice_usage", "debug", kind, detail);
    }

    /// Voice/presence errors (disconnects, failures).
    pub fn voice_error(&mut self, kind: &str, detail: &str) {
        self.summary_builder.errors.push(ErrorSummary {
            category: format!("voice_{}", kind),
            reason: detail.to_string(),
            ts: Self::ts(),
        });
        self.emit_voice("voice_error", "warn", kind, detail);
    }

    fn emit_voice(&mut self, event: &str, level: &str, kind: &str, detail: &str) {
        self.emit(LogEvent {
            ts: Self::ts(),
            ts_ms: Self::ts_ms(),
            turn: None,
            event: event.to_string(),
            level: Some(level.to_string()),
            message: Some(format!("[voice:{}] {}", kind, detail)),
            data: Some(serde_json::json!({
                "kind": kind,
                "detail": detail,
            })),
            file: None,
            file2: None,
        });
    }
}

impl Drop for SessionLog {
    fn drop(&mut self) {
        // Flush any buffered log data
        let _ = self.writer.flush();

        // If the session is still "running", mark it as "interrupted"
        mark_session_meta_interrupted(&self.dir, Some(self.current_turn));
        unregister_open_session_log_dir(&self.dir);
    }
}
