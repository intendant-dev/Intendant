use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const INDEX_FILE: &str = "external_wrapper_index.json";
/// Version 2 marks indexes whose active selection was repaired by
/// [`migrate_index`] after the era when the session-catalog list scan
/// shared the ACTIVATING [`upsert`] (it now uses the non-activating
/// [`backfill`]). Older binaries round-trip the version field they parsed,
/// so a migrated file is not downgraded by their rewrites; fresh indexes
/// are born at the current version and never migrate.
const INDEX_VERSION: u32 = 2;

static INDEX_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

// Session-list scans consult this index once per external row; re-reading
// and re-parsing the whole file each time made listing quadratic in the
// session count. The parsed index is cached per path and revalidated by
// file length + mtime, so cross-process writers are still picked up.
// Lock order is always INDEX_LOCK -> INDEX_CACHE.
static INDEX_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedWrapperIndex>>> = OnceLock::new();

struct CachedWrapperIndex {
    len: u64,
    mtime_nanos: u128,
    index: ExternalWrapperIndex,
}

fn index_file_fingerprint(path: &Path) -> (u64, u128) {
    match fs::metadata(path) {
        Ok(meta) => (
            meta.len(),
            meta.modified()
                .ok()
                .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        ),
        Err(_) => (0, 0),
    }
}

fn index_cache() -> &'static Mutex<HashMap<PathBuf, CachedWrapperIndex>> {
    INDEX_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Epoch of the index content the resume-lineage walk consumes: a hash
/// over exactly the fields that can change a walk's outcome — the
/// identity triple, `log_path`, `state`, and the two lineage tombstones —
/// deliberately EXCLUDING `updated_at_secs` (and the cached
/// `rollout_path` / `project_root`). The session-catalog list pass
/// backfill-restamps Active rows' recency from live log-dir mtimes, so
/// while any wrapper session is appending its transcript the raw file
/// fingerprint (length + mtime) moves on every serve; lineage memos
/// keyed on that fingerprint therefore invalidated wholesale per serve
/// and every ghost row re-ran its walk — the 2026-07-30 sessions-list
/// hot-spin. Equal epochs guarantee identical walk-relevant content; the
/// accepted blind spot is recency REORDERING between multiple Active
/// rows of one group (a transient double-active window during resume
/// handoff, display-only, self-healing on the demotion's state change).
/// Cached per index-file fingerprint, so an unchanged file costs one
/// stat and a restamp-only rewrite costs one re-hash, not a re-walk.
pub fn lineage_epoch(home: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    /// (file fingerprint the epoch was computed from, the epoch).
    type CachedEpoch = ((u64, u128), u64);
    static EPOCH_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedEpoch>>> = OnceLock::new();
    let cache = EPOCH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let path = index_path(home);
    let fingerprint = index_file_fingerprint(&path);
    if let Some((cached_fingerprint, epoch)) = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&path)
    {
        if *cached_fingerprint == fingerprint {
            return *epoch;
        }
    }
    let epoch = {
        let _guard = INDEX_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        with_index_unlocked(home, |index| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            index.wrappers.len().hash(&mut hasher);
            for record in &index.wrappers {
                record.source.hash(&mut hasher);
                record.backend_session_id.hash(&mut hasher);
                record.intendant_session_id.hash(&mut hasher);
                record.log_path.hash(&mut hasher);
                record.state.hash(&mut hasher);
                record.stopped_by_user_at_secs.hash(&mut hasher);
                record.retired_successor.hash(&mut hasher);
            }
            hasher.finish()
        })
    };
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(path, (fingerprint, epoch));
    epoch
}

/// Run `f` against the current index without cloning it. Callers must hold
/// INDEX_LOCK.
fn with_index_unlocked<R>(home: &Path, f: impl FnOnce(&ExternalWrapperIndex) -> R) -> R {
    let path = index_path(home);
    let (len, mtime_nanos) = index_file_fingerprint(&path);
    let mut cache = index_cache().lock().unwrap_or_else(|e| e.into_inner());
    let cached_valid = cache
        .get(&path)
        .is_some_and(|entry| entry.len == len && entry.mtime_nanos == mtime_nanos);
    if !cached_valid {
        let index = read_index_from_disk(&path);
        cache.insert(
            path.clone(),
            CachedWrapperIndex {
                len,
                mtime_nanos,
                index,
            },
        );
    }
    f(&cache
        .get(&path)
        .expect("wrapper index cache entry just ensured")
        .index)
}

fn note_index_written(home: &Path, index: &ExternalWrapperIndex) {
    let path = index_path(home);
    let (len, mtime_nanos) = index_file_fingerprint(&path);
    let mut cache = index_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(
        path,
        CachedWrapperIndex {
            len,
            mtime_nanos,
            index: index.clone(),
        },
    );
}

/// Lifecycle state of a wrapper record. `Superseded` rows lost an identity
/// conflict (see the demotion loops in [`upsert`]) and are retained for
/// history; the preference order ([`active_wrapper_in`]) puts `Active` rows
/// first. Index files written before this field existed — and files
/// rewritten by older binaries, which drop fields they don't know — carry
/// no `state`: those rows deserialize as `Active` and their demotions are
/// still expressed by the legacy `updated_at_secs == 0` sentinel, which the
/// preference order's timestamp tie-break honors.
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum WrapperState {
    #[default]
    Active,
    Superseded,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalWrapperRecord {
    pub source: String,
    pub backend_session_id: String,
    pub intendant_session_id: String,
    pub log_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Activity mtime of the wrapper's log dir — EXCEPT that `0` is the
    /// deliberate supersession sentinel: `upsert` demotes rows that lost an
    /// identity conflict by zeroing this field (see the demotion loops
    /// there), which sorts them behind every live row. Never "fix" a zero
    /// by re-stamping it with a fresh mtime — that resurrects a demoted
    /// row. [`WrapperState`] carries the same fact explicitly; the sentinel
    /// stays written for older readers. (The one sanctioned exception is
    /// the versioned [`migrate_index`] repair, which re-derives every
    /// group's whole selection from log-dir activity rather than patching
    /// individual zeros.)
    #[serde(default)]
    pub updated_at_secs: u64,
    /// Explicit lifecycle state (defaults to `Active` so pre-`state` index
    /// files parse unchanged). Kept in lockstep with the `updated_at_secs`
    /// zero-sentinel: demotion sets both, reactivation clears both.
    #[serde(default)]
    pub state: WrapperState,
    /// Resolved native backend log (e.g. the Codex rollout file) for this
    /// record's backend session, cached by [`record_rollout_path`] the
    /// first time a consumer pays for the full scan. Never trust it
    /// blindly: resolve through [`resolved_rollout_path`], which re-checks
    /// existence plus a caller-supplied identity predicate — native files
    /// migrate (Codex `sessions/` → `archived_sessions/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_path: Option<String>,
    /// Durable owner-stop tombstone (unix seconds), written by
    /// [`record_user_stop`] on every row of the lineage's group. While
    /// set, [`admit`] refuses automatic revival lanes (`Resume`); only a
    /// deliberate gesture (`Restart` / `Revive`) clears it. Survives
    /// daemon restarts by construction — it lives in this file. (An
    /// OLDER binary rewriting the index drops unknown fields, which
    /// degrades the tombstone to the pre-PR in-memory behavior; the
    /// newer daemon is the only writer in a normal deployment.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by_user_at_secs: Option<u64>,
    /// The backend session id this lineage was REPLACED by (an
    /// edit-branch child), written by [`record_lineage_retired`] on
    /// every row of the group. While set, [`admit`] refuses
    /// `Resume`/`Restart`/`Revive` with the successor so a retired
    /// parent is never stood back up beside its replacement — the
    /// 2026-07-27 duplicate-orchestrator shape. Explicit anchor forks
    /// (`ForkChild`) stay allowed: branching a retired lineage is
    /// legitimate history use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_successor: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ExternalWrapperIndex {
    version: u32,
    #[serde(default)]
    wrappers: Vec<ExternalWrapperRecord>,
}

impl Default for ExternalWrapperIndex {
    fn default() -> Self {
        Self {
            version: INDEX_VERSION,
            wrappers: Vec::new(),
        }
    }
}

pub fn index_path(home: &Path) -> PathBuf {
    crate::platform::intendant_home_in(home).join(INDEX_FILE)
}

pub fn home_from_log_dir(log_dir: &Path) -> Option<PathBuf> {
    // Process state root first: under `$INTENDANT_HOME` (or the unit-test
    // scratch root) the logs tree need not carry the `<home>/.intendant`
    // shape, but a log dir inside it still belongs to the process home —
    // callers feed the returned home back through `intendant_home_in`-based
    // paths (index_path, wrappers_for), which resolve to the same root.
    // With the default root this matches what the shape walk returns.
    if log_dir.parent() == Some(crate::platform::intendant_home().join("logs").as_path()) {
        return Some(crate::platform::home_dir());
    }
    let logs_dir = log_dir.parent()?;
    if logs_dir.file_name().and_then(|name| name.to_str()) != Some("logs") {
        return None;
    }
    let intendant_dir = logs_dir.parent()?;
    if intendant_dir.file_name().and_then(|name| name.to_str()) != Some(".intendant") {
        return None;
    }
    intendant_dir.parent().map(Path::to_path_buf)
}

pub fn upsert_from_log_dir(
    source: &str,
    backend_session_id: &str,
    intendant_session_id: &str,
    log_dir: &Path,
) -> Result<(), String> {
    let Some(home) = home_from_log_dir(log_dir) else {
        return Ok(());
    };
    upsert(
        &home,
        source,
        backend_session_id,
        intendant_session_id,
        log_dir,
        project_root_from_log_dir(log_dir).as_deref(),
    )
}

/// The normalized identity for a wrapper-index write, shared by the
/// activating [`upsert`] and the non-activating [`backfill`] so their input
/// guards cannot drift.
struct WrapperWriteIdentity {
    source: String,
    backend_session_id: String,
    stored_intendant_session_id: String,
}

/// Normalize and vet a wrapper-index write. `None` means the write must be
/// skipped: non-external or non-canonical identities, and the attribution
/// guard for callers holding someone else's log dir.
fn validated_write_identity(
    source: &str,
    backend_session_id: &str,
    intendant_session_id: &str,
    log_dir: &Path,
) -> Option<WrapperWriteIdentity> {
    let source = crate::session_names::normalize_source(source);
    let backend_session_id = backend_session_id.trim();
    let intendant_session_id = intendant_session_id.trim();
    let log_dir_session_id = log_dir_session_id(log_dir);
    let stored_intendant_session_id = log_dir_session_id
        .as_deref()
        .unwrap_or(intendant_session_id)
        .trim();
    if source.is_empty()
        || source == "intendant"
        || backend_session_id.is_empty()
        || intendant_session_id.is_empty()
        || stored_intendant_session_id.is_empty()
        || backend_session_id == stored_intendant_session_id
        || !crate::external_agent::source_session_id_is_canonical(&source, backend_session_id)
    {
        return None;
    }
    // Attribution guard: the record is stored under the log dir's identity,
    // so the caller's wrapper id must actually name that dir (directly, or
    // via the meta-canonical id of a renamed dir). A mismatch means the
    // caller is holding someone else's log — e.g. an identity event the bus
    // tee copied into the daemon session's log — and indexing it would
    // re-attribute the wrapper binding to that log's session and demote the
    // real wrapper as an identity conflict.
    if intendant_session_id != stored_intendant_session_id
        && crate::session_identity::canonical_session_id_from_meta(log_dir).as_deref()
            != Some(intendant_session_id)
    {
        return None;
    }
    Some(WrapperWriteIdentity {
        source,
        backend_session_id: backend_session_id.to_string(),
        stored_intendant_session_id: stored_intendant_session_id.to_string(),
    })
}

pub fn upsert(
    home: &Path,
    source: &str,
    backend_session_id: &str,
    intendant_session_id: &str,
    log_dir: &Path,
    project_root: Option<&Path>,
) -> Result<(), String> {
    let Some(identity) =
        validated_write_identity(source, backend_session_id, intendant_session_id, log_dir)
    else {
        return Ok(());
    };
    let WrapperWriteIdentity {
        source,
        backend_session_id,
        stored_intendant_session_id,
    } = identity;

    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let log_path = log_dir.to_string_lossy().to_string();
    let updated_at_secs =
        file_mtime_secs(&log_dir.join("session.jsonl")).max(file_mtime_secs(log_dir));
    let project_root = project_root.map(|path| path.to_string_lossy().to_string());

    // The shared predicates between the read-only dirty pass and the
    // mutation pass below — keep them in one place so the two passes cannot
    // drift.
    let conflicts_backend = |record: &ExternalWrapperRecord| {
        record.source == source
            && record.backend_session_id == backend_session_id
            && record.intendant_session_id != stored_intendant_session_id
    };
    let conflicts_wrapper = |record: &ExternalWrapperRecord| {
        record.source == source
            && record.intendant_session_id == stored_intendant_session_id
            && record.backend_session_id != backend_session_id
    };
    let is_exact_identity = |record: &ExternalWrapperRecord| {
        record.source == source
            && record.backend_session_id == backend_session_id
            && record.intendant_session_id == stored_intendant_session_id
    };
    let needs_demotion = |record: &ExternalWrapperRecord| {
        record.updated_at_secs != 0 || record.state != WrapperState::Superseded
    };

    // Session-list scans upsert every external row on every pass; rewriting
    // the whole index per unchanged row made listing quadratic, and cloning
    // it per unchanged row still churned every record's strings. Decide
    // against the cached index in place and clone only when a write will
    // follow.
    let dirty = with_index_unlocked(home, |index| {
        let any_demotion = index.wrappers.iter().any(|record| {
            (conflicts_backend(record) || conflicts_wrapper(record)) && needs_demotion(record)
        });
        let upsert_changes = match index
            .wrappers
            .iter()
            .find(|record| is_exact_identity(record))
        {
            Some(existing) => {
                existing.log_path != log_path
                    || existing.project_root != project_root
                    || existing.updated_at_secs != updated_at_secs
                    || existing.state != WrapperState::Active
            }
            None => true,
        };
        any_demotion || upsert_changes
    });
    if !dirty {
        return Ok(());
    }

    let mut index = with_index_unlocked(home, |index| index.clone());

    // Demotion, not deletion: rows that conflict with the upserted identity
    // (same backend session under another wrapper; same wrapper now bound to
    // another backend session) are kept for history and marked superseded.
    // `updated_at_secs = 0` is the DELIBERATE legacy supersession sentinel —
    // it sorts demoted rows behind every live row for readers that predate
    // the explicit `state` field — so demotion always sets BOTH together.
    // Do not "repair" the zero with a real mtime; only a fresh upsert of the
    // row's exact identity triple (the branch below) may make it current
    // again.
    for record in index
        .wrappers
        .iter_mut()
        .filter(|record| conflicts_backend(record) || conflicts_wrapper(record))
    {
        record.updated_at_secs = 0;
        record.state = WrapperState::Superseded;
    }

    if let Some(existing) = index
        .wrappers
        .iter_mut()
        .find(|record| is_exact_identity(record))
    {
        existing.log_path = log_path;
        existing.project_root = project_root;
        // Reactivation: an upsert of this exact identity triple makes the
        // row current again — the mtime refresh already implied that under
        // the sentinel semantics; `state` follows in lockstep.
        existing.updated_at_secs = updated_at_secs;
        existing.state = WrapperState::Active;
    } else {
        index.wrappers.push(ExternalWrapperRecord {
            source,
            backend_session_id: backend_session_id.to_string(),
            intendant_session_id: stored_intendant_session_id.to_string(),
            log_path,
            project_root,
            updated_at_secs,
            state: WrapperState::Active,
            rollout_path: None,
            stopped_by_user_at_secs: None,
            retired_successor: None,
        });
    }

    write_index_unlocked(home, &index)?;
    note_index_written(home, &index);
    Ok(())
}

/// Non-activating twin of [`upsert`] for scan-shaped writers (the session
/// catalog's list pass, `web_gateway/session_catalog/external_rows.rs`):
/// it may only insert missing history and refresh a row's own fields — it
/// NEVER flips lifecycle state, never runs the demotion loop, and never
/// resurrects a superseded row's recency.
///
/// The activating [`upsert`] is reserved for the single writer at
/// identity-commit (`session_log/bus_events.rs`): activation asserts "this
/// wrapper is the live one", which only the session that just committed
/// the identity can truthfully say. A list scan re-visits every historical
/// wrapper row and makes no such assertion — while it shared `upsert`,
/// each uncapped pass re-activated rows in directory-scan order and the
/// last-visited group member clobbered the real active wrapper (observed
/// live 2026-07-19: 90 of 165 multi-wrapper `(source, backend)` groups
/// inverted), the demotion loop zeroed every other row's recency, and each
/// visited non-active row forced a full index rewrite.
///
/// Semantics:
/// - exact identity triple present: refresh `log_path` / `project_root`;
///   refresh `updated_at_secs` only when the row is already `Active` — a
///   superseded row's zero sentinel stays (re-stamping it would resurrect
///   the row for legacy readers). State is never touched.
/// - triple absent: insert. `Active` only when the `(source, backend)`
///   group has no row at all AND no active row of this source already
///   carries the wrapper id (the at-most-one-active-per-wrapper-id
///   invariant the reverse lookup in `session_supervisor/launch.rs`
///   depends on); otherwise `Superseded` with the legacy zero sentinel.
/// - nothing changed: no write.
pub fn backfill(
    home: &Path,
    source: &str,
    backend_session_id: &str,
    intendant_session_id: &str,
    log_dir: &Path,
    project_root: Option<&Path>,
) -> Result<(), String> {
    let Some(identity) =
        validated_write_identity(source, backend_session_id, intendant_session_id, log_dir)
    else {
        return Ok(());
    };
    let WrapperWriteIdentity {
        source,
        backend_session_id,
        stored_intendant_session_id,
    } = identity;

    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let log_path = log_dir.to_string_lossy().to_string();
    let updated_at_secs =
        file_mtime_secs(&log_dir.join("session.jsonl")).max(file_mtime_secs(log_dir));
    let project_root = project_root.map(|path| path.to_string_lossy().to_string());

    let is_exact_identity = |record: &ExternalWrapperRecord| {
        record.source == source
            && record.backend_session_id == backend_session_id
            && record.intendant_session_id == stored_intendant_session_id
    };

    // Decide against the cached index in place and clone only when a write
    // will follow (mirrors `upsert`). A row that already carries exactly
    // this data — including a superseded row whose stale `log_path` fields
    // match — costs no rewrite, which is what keeps an uncapped list pass
    // from rewriting the whole index once per visited non-active row.
    let dirty = with_index_unlocked(home, |index| {
        match index
            .wrappers
            .iter()
            .find(|record| is_exact_identity(record))
        {
            Some(existing) => {
                existing.log_path != log_path
                    || existing.project_root != project_root
                    || (existing.state == WrapperState::Active
                        && existing.updated_at_secs != updated_at_secs)
            }
            None => true,
        }
    });
    if !dirty {
        return Ok(());
    }

    let mut index = with_index_unlocked(home, |index| index.clone());
    let group_has_rows = index
        .wrappers
        .iter()
        .any(|record| record.source == source && record.backend_session_id == backend_session_id);
    let wrapper_active_elsewhere = index.wrappers.iter().any(|record| {
        record.source == source
            && record.intendant_session_id == stored_intendant_session_id
            && record.state == WrapperState::Active
    });
    if let Some(existing) = index
        .wrappers
        .iter_mut()
        .find(|record| is_exact_identity(record))
    {
        existing.log_path = log_path;
        existing.project_root = project_root;
        if existing.state == WrapperState::Active {
            existing.updated_at_secs = updated_at_secs;
        }
    } else if !group_has_rows && !wrapper_active_elsewhere {
        // First record of its backend session, and its wrapper is not the
        // active wrapper of anything else: safe to register as active —
        // there is no selection to change.
        index.wrappers.push(ExternalWrapperRecord {
            source,
            backend_session_id: backend_session_id.to_string(),
            intendant_session_id: stored_intendant_session_id.to_string(),
            log_path,
            project_root,
            updated_at_secs,
            state: WrapperState::Active,
            rollout_path: None,
            stopped_by_user_at_secs: None,
            retired_successor: None,
        });
    } else {
        // Some row already holds this backend session, or this wrapper is
        // already active for another backend: record the history, but only
        // the activating writer may change what is current.
        index.wrappers.push(ExternalWrapperRecord {
            source,
            backend_session_id: backend_session_id.to_string(),
            intendant_session_id: stored_intendant_session_id.to_string(),
            log_path,
            project_root,
            updated_at_secs: 0,
            state: WrapperState::Superseded,
            rollout_path: None,
            stopped_by_user_at_secs: None,
            retired_successor: None,
        });
    }

    write_index_unlocked(home, &index)?;
    note_index_written(home, &index);
    Ok(())
}

/// One-time repair (index version 1 → 2) for indexes damaged while the
/// session-catalog list scan shared the ACTIVATING [`upsert`] (it now uses
/// [`backfill`]): each list pass re-activated historical rows in
/// directory-scan order, leaving most multi-wrapper groups with "active"
/// pointing at a stale wrapper and the real wrapper's recency zeroed.
///
/// The index is derived data, so the repair recomputes activity from the
/// log dirs themselves: per `(source, backend_session_id)` group the row
/// with the freshest log-dir activity mtime becomes the single `Active`
/// row and has its `updated_at_secs` restamped from that mtime; every
/// other group member becomes `Superseded` with the legacy zero sentinel.
/// A group with no surviving log dir keeps no active row (readers already
/// drop rows whose dir is gone). A second pass enforces AT MOST ONE ACTIVE
/// ROW PER `(source, wrapper id)` — the state-independent reverse lookup
/// (wrapper id → backend session, `session_supervisor/launch.rs`) must not
/// resolve a stale backend binding — keeping the freshest row, with the
/// lexically greatest backend session id as the tie-break (time-ordered
/// for Codex UUIDv7 ids, deterministic for the rest).
///
/// Runs only while the on-disk index version is below [`INDEX_VERSION`]
/// and stamps the new version on completion, so it is idempotent: later
/// startups (and fresh indexes, which are born at the current version)
/// skip without touching the file. Returns `None` when skipped, otherwise
/// the number of groups whose active selection changed.
pub fn migrate_index(home: &Path) -> Result<Option<usize>, String> {
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let needs_migration = with_index_unlocked(home, |index| index.version < INDEX_VERSION);
    if !needs_migration {
        return Ok(None);
    }
    let mut index = with_index_unlocked(home, |index| index.clone());
    let repaired = repair_active_selection(&mut index.wrappers);
    index.version = INDEX_VERSION;
    write_index_unlocked(home, &index)?;
    note_index_written(home, &index);
    Ok(Some(repaired))
}

/// Startup edge for [`migrate_index`]: resolves the daemon's own home and
/// logs what the one-time repair did (mirrors
/// `global_store::prune_at_daemon_startup`).
pub fn migrate_at_daemon_startup() {
    match migrate_index(&crate::platform::home_dir()) {
        Ok(None) => {}
        Ok(Some(repaired)) => eprintln!(
            "[wrapper-index] migrated external wrapper index to v{INDEX_VERSION} \
             (active selection repaired in {repaired} group(s))"
        ),
        Err(err) => eprintln!("[wrapper-index] external wrapper index migration failed: {err}"),
    }
}

/// The [`migrate_index`] repair pass over the raw rows. Returns the number
/// of `(source, backend_session_id)` groups whose set of active wrapper
/// ids changed.
fn repair_active_selection(wrappers: &mut [ExternalWrapperRecord]) -> usize {
    let activity: Vec<u64> = wrappers
        .iter()
        .map(|record| {
            let dir = Path::new(&record.log_path);
            file_mtime_secs(&dir.join("session.jsonl")).max(file_mtime_secs(dir))
        })
        .collect();
    let before = active_wrapper_ids_by_group(wrappers);

    // Pass 1: per (source, backend session) group, the freshest surviving
    // log dir wins; a group whose dirs are all gone keeps no active row.
    let mut groups: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (i, record) in wrappers.iter().enumerate() {
        groups
            .entry((record.source.clone(), record.backend_session_id.clone()))
            .or_default()
            .push(i);
    }
    for indices in groups.values() {
        let winner = indices
            .iter()
            .copied()
            .filter(|&i| activity[i] > 0)
            .max_by(|&a, &b| {
                activity[a].cmp(&activity[b]).then_with(|| {
                    wrappers[a]
                        .intendant_session_id
                        .cmp(&wrappers[b].intendant_session_id)
                })
            });
        for &i in indices {
            if Some(i) == winner {
                wrappers[i].state = WrapperState::Active;
                wrappers[i].updated_at_secs = activity[i];
            } else {
                wrappers[i].state = WrapperState::Superseded;
                wrappers[i].updated_at_secs = 0;
            }
        }
    }

    // Pass 2: at most one active row per (source, wrapper id).
    let mut best_by_wrapper: HashMap<(&str, &str), usize> = HashMap::new();
    for (i, record) in wrappers.iter().enumerate() {
        if record.state != WrapperState::Active {
            continue;
        }
        let key = (record.source.as_str(), record.intendant_session_id.as_str());
        let replace = match best_by_wrapper.get(&key) {
            Some(&current) => {
                (activity[i], record.backend_session_id.as_str())
                    > (
                        activity[current],
                        wrappers[current].backend_session_id.as_str(),
                    )
            }
            None => true,
        };
        if replace {
            best_by_wrapper.insert(key, i);
        }
    }
    let keep: std::collections::HashSet<usize> = best_by_wrapper.into_values().collect();
    for (i, record) in wrappers.iter_mut().enumerate() {
        if record.state == WrapperState::Active && !keep.contains(&i) {
            record.state = WrapperState::Superseded;
            record.updated_at_secs = 0;
        }
    }

    let after = active_wrapper_ids_by_group(wrappers);
    before
        .iter()
        .filter(|(group, active_ids)| after.get(*group) != Some(*active_ids))
        .count()
}

/// The sorted active wrapper ids of every `(source, backend_session_id)`
/// group — the "active selection" [`repair_active_selection`] reports
/// changes against.
fn active_wrapper_ids_by_group(
    wrappers: &[ExternalWrapperRecord],
) -> HashMap<(String, String), Vec<String>> {
    let mut map: HashMap<(String, String), Vec<String>> = HashMap::new();
    for record in wrappers {
        let ids = map
            .entry((record.source.clone(), record.backend_session_id.clone()))
            .or_default();
        if record.state == WrapperState::Active {
            ids.push(record.intendant_session_id.clone());
        }
    }
    for ids in map.values_mut() {
        ids.sort();
    }
    map
}

/// The "active wins" preference order — the single definition every
/// consumer that picks THE wrapper for a backend session relies on:
/// explicit `state == Active` first, then the freshest `updated_at_secs`
/// (which also honors legacy zero-sentinel demotions on rows written
/// before `state` existed), then the lexically-greatest wrapper session id
/// as a deterministic tie-break. [`wrappers_for`] / [`wrappers_for_source`]
/// sort with this, so their first record is the preferred one.
pub(crate) fn wrapper_preference(
    a: &ExternalWrapperRecord,
    b: &ExternalWrapperRecord,
) -> std::cmp::Ordering {
    a.state
        .cmp(&b.state)
        .then_with(|| b.updated_at_secs.cmp(&a.updated_at_secs))
        .then_with(|| b.intendant_session_id.cmp(&a.intendant_session_id))
}

/// The preferred wrapper among `records` under the "active wins" order
/// ([`wrapper_preference`]). Use this instead of `records[0]` /
/// `.into_iter().next()` when selecting the wrapper for a backend session
/// from an already-fetched list, so the selection semantics live here.
pub fn active_wrapper_in(records: &[ExternalWrapperRecord]) -> Option<&ExternalWrapperRecord> {
    records.iter().min_by(|a, b| wrapper_preference(a, b))
}

/// The preferred wrapper record for `(source, backend_session_id)`:
/// `state == Active` preferred, latest `updated_at_secs` tie-break. Falls
/// back to the best superseded record when no active row survives
/// ([`wrappers_for`] drops records whose log dir is gone), so callers keep
/// resolving historical sessions.
pub fn active_wrapper_for(
    home: &Path,
    source: &str,
    backend_session_id: &str,
) -> Option<ExternalWrapperRecord> {
    wrappers_for(home, source, backend_session_id)
        .into_iter()
        .next()
}

pub fn wrappers_for(
    home: &Path,
    source: &str,
    backend_session_id: &str,
) -> Vec<ExternalWrapperRecord> {
    let source = crate::session_names::normalize_source(source);
    let backend_session_id = backend_session_id.trim();
    if source.is_empty() || backend_session_id.is_empty() {
        return Vec::new();
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut records: Vec<_> = with_index_unlocked(home, |index| {
        index
            .wrappers
            .iter()
            .filter_map(|record| {
                (record.source == source
                    && record.backend_session_id == backend_session_id
                    && Path::new(&record.log_path).is_dir())
                .then(|| normalize_log_identity(record.clone()))
                .flatten()
            })
            .collect()
    });
    records.sort_by(wrapper_preference);
    records
}

/// What a caller is trying to do to a backend lineage, for [`admit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapperLineageIntent {
    /// An automatic lane: frontend auto-attach escalations, follow-up
    /// driven attaches. Refused on stopped AND retired lineages.
    Resume,
    /// The owner's Restart gesture: supersedes a live wrapper and
    /// revives a stopped lineage, but never a retired one.
    Restart,
    /// Explicit anchor forks: a NEW backend id is born, so lineage
    /// tombstones on the parent never apply.
    ForkChild,
    /// A deliberate resume (dashboard Attach, `ctl session resume`, the
    /// edit ladder's same-id surgery resume): revives a stopped
    /// lineage, refuses a retired one.
    Revive,
}

/// The admission verdict for spawning a wrapper on a backend lineage.
#[derive(Debug)]
pub enum WrapperAdmission {
    /// Spawn. Hold the reservation (when one is issued) until the new
    /// wrapper is registered; dropping it releases the lineage.
    Admitted(Option<WrapperLaunchReservation>),
    /// A live wrapper already serves this lineage — deliver the intent
    /// (attach ack / task as follow-up) to it instead of spawning.
    RouteToLive { wrapper_session_id: String },
    /// Another launch for this lineage is in flight; spawning a second
    /// wrapper would recreate the duplicate-orchestrator shape.
    AlreadyLaunching,
    /// The owner stopped this lineage; only a deliberate gesture
    /// revives it.
    RefusedStopped { stopped_at_secs: u64 },
    /// The lineage was replaced by an edit-branch child; continue there.
    RefusedRetired { successor: String },
}

/// In-flight launch reservations per `(source, backend_session_id)` —
/// the in-memory half of admission (launches die with the daemon, so
/// this is deliberately not persisted). Guarded by [`INDEX_LOCK`] like
/// every other admission read/write.
static LAUNCH_RESERVATIONS: OnceLock<Mutex<HashMap<(String, String), u64>>> = OnceLock::new();
static RESERVATION_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn launch_reservations() -> &'static Mutex<HashMap<(String, String), u64>> {
    LAUNCH_RESERVATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// RAII hold on a lineage's launch slot. Dropped when the launch body
/// finishes (the new wrapper is registered by then) or fails — either
/// way the lineage becomes admittable again.
#[derive(Debug)]
pub struct WrapperLaunchReservation {
    source: String,
    backend_session_id: String,
    nonce: u64,
}

impl Drop for WrapperLaunchReservation {
    fn drop(&mut self) {
        let mut reservations = launch_reservations()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (self.source.clone(), self.backend_session_id.clone());
        if reservations.get(&key) == Some(&self.nonce) {
            reservations.remove(&key);
        }
    }
}

/// CAS admission for standing up a wrapper on `(source,
/// backend_session_id)` — the single gate every external spawn lane
/// (resume, restart, revive, edit-surgery resume) consults before
/// creating another wrapper, under the same lock the index writes hold.
/// `live_wrapper_session_id` is the caller-resolved live wrapper for
/// the lineage (supervisor entry with an OPEN follow-up channel —
/// liveness, never phase: a "done"-phase wrapper still serving
/// follow-ups is live).
///
/// Ordering: durable refusals (stopped / retired) first, then routing
/// to the live wrapper, then the in-flight-launch reservation. A
/// `Restart` supersedes a live wrapper instead of routing to it — the
/// caller stops it while holding the returned reservation, which is
/// what makes restart-vs-restart (and restart-vs-resume) races
/// single-winner.
pub fn admit(
    home: &Path,
    source: &str,
    backend_session_id: &str,
    intent: WrapperLineageIntent,
    live_wrapper_session_id: Option<&str>,
) -> Result<WrapperAdmission, String> {
    let source = crate::session_names::normalize_source(source);
    let backend_session_id = backend_session_id.trim().to_string();
    if source.is_empty() || backend_session_id.is_empty() {
        return Ok(WrapperAdmission::Admitted(None));
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if intent != WrapperLineageIntent::ForkChild {
        let (stopped_at, successor) = with_index_unlocked(home, |index| {
            let rows = index.wrappers.iter().filter(|record| {
                record.source == source && record.backend_session_id == backend_session_id
            });
            let mut stopped_at: Option<u64> = None;
            let mut successor: Option<String> = None;
            for record in rows {
                stopped_at = stopped_at.max(record.stopped_by_user_at_secs);
                if successor.is_none() {
                    successor = record.retired_successor.clone();
                }
            }
            (stopped_at, successor)
        });
        if let Some(successor) = successor {
            return Ok(WrapperAdmission::RefusedRetired { successor });
        }
        if let Some(stopped_at_secs) = stopped_at {
            match intent {
                WrapperLineageIntent::Resume => {
                    return Ok(WrapperAdmission::RefusedStopped { stopped_at_secs });
                }
                WrapperLineageIntent::Restart | WrapperLineageIntent::Revive => {
                    // The deliberate gesture clears the tombstone.
                    let mut index = with_index_unlocked(home, |index| index.clone());
                    for record in index.wrappers.iter_mut().filter(|record| {
                        record.source == source && record.backend_session_id == backend_session_id
                    }) {
                        record.stopped_by_user_at_secs = None;
                    }
                    write_index_unlocked(home, &index)?;
                    note_index_written(home, &index);
                }
                WrapperLineageIntent::ForkChild => unreachable!("guarded above"),
            }
        }
    }

    if let Some(live) = live_wrapper_session_id
        .map(str::trim)
        .filter(|live| !live.is_empty())
    {
        match intent {
            WrapperLineageIntent::Resume | WrapperLineageIntent::Revive => {
                return Ok(WrapperAdmission::RouteToLive {
                    wrapper_session_id: live.to_string(),
                });
            }
            // Restart supersedes; ForkChild never attaches to its parent.
            WrapperLineageIntent::Restart | WrapperLineageIntent::ForkChild => {}
        }
    }

    if intent == WrapperLineageIntent::ForkChild {
        // The fork's own identity is a fresh backend id announced later;
        // it never contends for the parent lineage's launch slot.
        return Ok(WrapperAdmission::Admitted(None));
    }

    let mut reservations = launch_reservations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (source.clone(), backend_session_id.clone());
    if reservations.contains_key(&key) {
        return Ok(WrapperAdmission::AlreadyLaunching);
    }
    let nonce = RESERVATION_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    reservations.insert(key, nonce);
    Ok(WrapperAdmission::Admitted(Some(WrapperLaunchReservation {
        source,
        backend_session_id,
        nonce,
    })))
}

/// Read-only tombstone probe for a lineage:
/// `(stopped_by_user_at_secs, retired_successor)`. For callers that
/// must decide BEFORE side effects (a restart refuses a retired lineage
/// before stopping anything) — [`admit`] stays the authoritative gate.
pub fn lineage_tombstones(
    home: &Path,
    source: &str,
    backend_session_id: &str,
) -> (Option<u64>, Option<String>) {
    let source = crate::session_names::normalize_source(source);
    let backend_session_id = backend_session_id.trim();
    if source.is_empty() || backend_session_id.is_empty() {
        return (None, None);
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    with_index_unlocked(home, |index| {
        let mut stopped_at: Option<u64> = None;
        let mut successor: Option<String> = None;
        for record in index.wrappers.iter().filter(|record| {
            record.source == source && record.backend_session_id == backend_session_id
        }) {
            stopped_at = stopped_at.max(record.stopped_by_user_at_secs);
            if successor.is_none() {
                successor = record.retired_successor.clone();
            }
        }
        (stopped_at, successor)
    })
}

/// Durable owner-stop tombstone for a lineage: every group row gets the
/// stamp so the fact survives any single row's pruning. No-op for a
/// lineage the index has never seen (a stop before identity commit
/// leaves nothing durable to revive either).
pub fn record_user_stop(home: &Path, source: &str, backend_session_id: &str) -> Result<(), String> {
    stamp_group(home, source, backend_session_id, |record| {
        record.stopped_by_user_at_secs = Some(
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
    })
}

/// Durable retirement of a lineage replaced by an edit-branch child.
pub fn record_lineage_retired(
    home: &Path,
    source: &str,
    backend_session_id: &str,
    successor_backend_session_id: &str,
) -> Result<(), String> {
    let successor = successor_backend_session_id.trim().to_string();
    if successor.is_empty() {
        return Ok(());
    }
    stamp_group(home, source, backend_session_id, move |record| {
        record.retired_successor = Some(successor.clone());
    })
}

fn stamp_group(
    home: &Path,
    source: &str,
    backend_session_id: &str,
    stamp: impl Fn(&mut ExternalWrapperRecord),
) -> Result<(), String> {
    let source = crate::session_names::normalize_source(source);
    let backend_session_id = backend_session_id.trim();
    if source.is_empty() || backend_session_id.is_empty() {
        return Ok(());
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let any = with_index_unlocked(home, |index| {
        index.wrappers.iter().any(|record| {
            record.source == source && record.backend_session_id == backend_session_id
        })
    });
    if !any {
        return Ok(());
    }
    let mut index = with_index_unlocked(home, |index| index.clone());
    for record in index
        .wrappers
        .iter_mut()
        .filter(|record| record.source == source && record.backend_session_id == backend_session_id)
    {
        stamp(record);
    }
    write_index_unlocked(home, &index)?;
    note_index_written(home, &index);
    Ok(())
}

/// Resolve an arbitrary wrapper session id — active OR superseded — to its
/// backend conversation `(source, backend_session_id)`. Deliberately does
/// NOT require the wrapper's log dir to still exist (unlike
/// [`wrappers_for`]): a conversation outlives any one wrapper incarnation,
/// and provenance recorded at park time (agenda items, diary lines) must
/// keep resolving to the conversation after the parking wrapper's dir is
/// pruned. Callers wanting the conversation's *live* row state re-resolve
/// through [`wrappers_for`] with the returned pair.
pub fn conversation_for_wrapper(home: &Path, wrapper_session_id: &str) -> Option<(String, String)> {
    let wrapper_session_id = wrapper_session_id.trim();
    if wrapper_session_id.is_empty() {
        return None;
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    with_index_unlocked(home, |index| {
        index
            .wrappers
            .iter()
            .find(|record| record.intendant_session_id == wrapper_session_id)
            .map(|record| (record.source.clone(), record.backend_session_id.clone()))
    })
}

/// The recorded project root of a wrapper session id, resolved like
/// [`conversation_for_wrapper`] — from the raw index, deliberately NOT
/// requiring any log dir to still exist: provenance recorded at park time
/// must keep resolving after the parking wrapper's dir is pruned. Prefers
/// the named wrapper's own record; falls back to the best sibling record
/// of the same conversation that carries a root.
pub fn recorded_project_root_for_wrapper(home: &Path, wrapper_session_id: &str) -> Option<String> {
    let wrapper_session_id = wrapper_session_id.trim();
    if wrapper_session_id.is_empty() {
        return None;
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    with_index_unlocked(home, |index| {
        let own = index
            .wrappers
            .iter()
            .find(|record| record.intendant_session_id == wrapper_session_id)?;
        if let Some(root) = own
            .project_root
            .as_deref()
            .map(str::trim)
            .filter(|root| !root.is_empty())
        {
            return Some(root.to_string());
        }
        let mut siblings: Vec<&ExternalWrapperRecord> = index
            .wrappers
            .iter()
            .filter(|record| {
                record.source == own.source
                    && record.backend_session_id == own.backend_session_id
                    && record
                        .project_root
                        .as_deref()
                        .is_some_and(|root| !root.trim().is_empty())
            })
            .collect();
        siblings.sort_by(|a, b| wrapper_preference(a, b));
        siblings
            .first()
            .and_then(|record| record.project_root.as_deref())
            .map(|root| root.trim().to_string())
    })
}

pub fn wrappers_for_source(home: &Path, source: &str) -> Vec<ExternalWrapperRecord> {
    let source = crate::session_names::normalize_source(source);
    if source.is_empty() {
        return Vec::new();
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut records: Vec<_> = with_index_unlocked(home, |index| {
        index
            .wrappers
            .iter()
            .filter_map(|record| {
                (record.source == source && Path::new(&record.log_path).is_dir())
                    .then(|| normalize_log_identity(record.clone()))
                    .flatten()
            })
            .collect()
    });
    records.sort_by(wrapper_preference);
    records
}

/// Every index record belonging to ONE wrapper session (the reverse of
/// [`wrappers_for`]'s conversation lookup), matched the way every reader
/// resolves wrapper identity — by the record's log-dir basename
/// ([`normalize_log_identity`]) — and preference-sorted. One pass over
/// the index with existence stats only on the matching rows: the
/// per-session expansion inside `recorded_backend_conversations_in_home`
/// previously swept [`wrappers_for_source`] once per backend, which
/// stat'ed and cloned every source row in the whole index per resolved
/// session — ruinous × every ghost row of a large session store.
pub fn wrapper_records_for_wrapper_id(
    home: &Path,
    wrapper_session_id: &str,
) -> Vec<ExternalWrapperRecord> {
    let wrapper_session_id = wrapper_session_id.trim();
    if wrapper_session_id.is_empty() {
        return Vec::new();
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut records: Vec<_> = with_index_unlocked(home, |index| {
        index
            .wrappers
            .iter()
            .filter_map(|record| {
                (log_dir_session_id(Path::new(&record.log_path)).as_deref()
                    == Some(wrapper_session_id)
                    && Path::new(&record.log_path).is_dir())
                .then(|| normalize_log_identity(record.clone()))
                .flatten()
            })
            .collect()
    });
    records.sort_by(wrapper_preference);
    records
}

/// Remember the resolved native backend log (e.g. a Codex rollout file)
/// for `(source, backend_session_id)`. The path is stamped on EVERY record
/// of that backend session — the native file is a property of the backend
/// session, not of one wrapper — so resolution keeps working after the
/// current wrapper row is later demoted. No-op when the index has no
/// record for the session (the caller's scan fallback simply runs again
/// next time).
pub fn record_rollout_path(
    home: &Path,
    source: &str,
    backend_session_id: &str,
    rollout_path: &Path,
) -> Result<(), String> {
    let source = crate::session_names::normalize_source(source);
    let backend_session_id = backend_session_id.trim();
    let rollout_path = rollout_path.to_string_lossy().to_string();
    if source.is_empty() || backend_session_id.is_empty() || rollout_path.is_empty() {
        return Ok(());
    }
    let _guard = INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Decide against the cached index in place; clone only when a write
    // will follow (mirrors `upsert`).
    let dirty = with_index_unlocked(home, |index| {
        index.wrappers.iter().any(|record| {
            record.source == source
                && record.backend_session_id == backend_session_id
                && record.rollout_path.as_deref() != Some(rollout_path.as_str())
        })
    });
    if !dirty {
        return Ok(());
    }
    let mut index = with_index_unlocked(home, |index| index.clone());
    for record in index
        .wrappers
        .iter_mut()
        .filter(|record| record.source == source && record.backend_session_id == backend_session_id)
    {
        record.rollout_path = Some(rollout_path.clone());
    }
    write_index_unlocked(home, &index)?;
    note_index_written(home, &index);
    Ok(())
}

/// The stored native-log path for `(source, backend_session_id)`, verified
/// before trust: the file must still exist and `verify` (typically "does
/// its session id still match?") must accept it — otherwise `None`, and
/// the caller falls back to its scan (native files migrate, e.g. Codex
/// `sessions/` → `archived_sessions/`) and re-records the fresh location.
/// Stored candidates are tried in the "active wins" preference order;
/// `verify` runs outside the index lock (it may read a large file). Stale
/// paths are not cleared here — the caller's post-scan
/// [`record_rollout_path`] overwrite is the heal.
pub fn resolved_rollout_path(
    home: &Path,
    source: &str,
    backend_session_id: &str,
    verify: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let source = crate::session_names::normalize_source(source);
    let backend_session_id = backend_session_id.trim();
    if source.is_empty() || backend_session_id.is_empty() {
        return None;
    }
    let mut candidates: Vec<String> = {
        let _guard = INDEX_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        with_index_unlocked(home, |index| {
            let mut records: Vec<&ExternalWrapperRecord> = index
                .wrappers
                .iter()
                .filter(|record| {
                    record.source == source
                        && record.backend_session_id == backend_session_id
                        && record.rollout_path.is_some()
                })
                .collect();
            records.sort_by(|a, b| wrapper_preference(a, b));
            records
                .into_iter()
                .filter_map(|record| record.rollout_path.clone())
                .collect()
        })
    };
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.clone()));
    for candidate in candidates {
        let path = PathBuf::from(candidate);
        if path.is_file() && verify(&path) {
            return Some(path);
        }
    }
    None
}

pub fn record_to_json(record: &ExternalWrapperRecord) -> serde_json::Value {
    serde_json::json!({
        "source": record.source,
        "backend_session_id": record.backend_session_id,
        "intendant_session_id": record.intendant_session_id,
        "path": record.log_path,
        "project_root": record.project_root,
        "updated_at_secs": record.updated_at_secs,
        "state": record.state,
    })
}

fn read_index_from_disk(path: &Path) -> ExternalWrapperIndex {
    let Ok(contents) = fs::read_to_string(path) else {
        return ExternalWrapperIndex::default();
    };
    serde_json::from_str::<ExternalWrapperIndex>(&contents).unwrap_or_default()
}

fn write_index_unlocked(home: &Path, index: &ExternalWrapperIndex) -> Result<(), String> {
    let path = index_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create wrapper index dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body =
        serde_json::to_string_pretty(index).map_err(|e| format!("serialize wrapper index: {e}"))?;
    fs::write(&tmp, body).map_err(|e| format!("write wrapper index: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("replace wrapper index: {e}"))
}

fn project_root_from_log_dir(log_dir: &Path) -> Option<PathBuf> {
    let meta = fs::read_to_string(log_dir.join("session_meta.json")).ok()?;
    serde_json::from_str::<crate::session_log::SessionMeta>(&meta)
        .ok()
        .and_then(|meta| meta.project_root)
        .map(PathBuf::from)
}

fn normalize_log_identity(mut record: ExternalWrapperRecord) -> Option<ExternalWrapperRecord> {
    record.intendant_session_id = log_dir_session_id(Path::new(&record.log_path))?;
    Some(record)
}

fn log_dir_session_id(log_dir: &Path) -> Option<String> {
    log_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn file_mtime_secs(path: &Path) -> u64 {
    path.metadata()
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}
