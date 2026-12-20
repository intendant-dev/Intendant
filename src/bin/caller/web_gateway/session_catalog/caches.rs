//! Filesystem fingerprints and the session-list cache tier: row/codex/
//! baseline/intendant caches, the persisted session index, and its preload.

use super::*;

pub(crate) fn collect_files(root: &Path, suffix: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // `DirEntry::file_type` rides the readdir data on the major
        // platforms — the old `path.is_dir()` re-stat'd every entry of
        // every scan. Symlinks keep the historical follow semantics
        // through the (rare) explicit stat.
        let is_dir = match entry.file_type() {
            Ok(file_type) if file_type.is_symlink() => path.is_dir(),
            Ok(file_type) => file_type.is_dir(),
            Err(_) => continue,
        };
        if is_dir {
            collect_files(&path, suffix, out);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.ends_with(suffix))
            .unwrap_or(false)
        {
            out.push(path);
        }
    }
}

/// [`collect_files`] carrying each match's metadata out of the walk, so
/// recency sorts and identity dedups don't re-stat (or canonicalize)
/// every file per rebuild.
fn collect_files_with_metadata(
    root: &Path,
    suffix: &str,
    out: &mut Vec<(PathBuf, std::fs::Metadata)>,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        let is_dir = if file_type.is_symlink() {
            path.is_dir()
        } else {
            file_type.is_dir()
        };
        if is_dir {
            collect_files_with_metadata(&path, suffix, out);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.ends_with(suffix))
            .unwrap_or(false)
        {
            // Follow symlinked files (the historical `fs::metadata`
            // semantics); direct entries reuse the readdir-adjacent stat.
            let metadata = if file_type.is_symlink() {
                std::fs::metadata(&path).ok()
            } else {
                entry.metadata().ok()
            };
            if let Some(metadata) = metadata {
                out.push((path, metadata));
            }
        }
    }
}

pub(crate) fn file_mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|m| metadata_mtime_secs(&m))
        .unwrap_or(0)
}

/// Last-ACTIVITY mtime for an intendant session log dir: the transcript
/// (`session.jsonl`) when present, else the dir itself. Daemon bookkeeping
/// (fission-ledger and meta rewrites land via `atomic_write`'s rename into
/// the dir) bumps the DIR mtime, which made month-old sessions sort — and
/// read — as "changed today" after every boot sweep. The transcript only
/// moves on real appends.
pub(crate) fn session_activity_mtime_secs(dir: &Path) -> u64 {
    match file_mtime_secs(&dir.join("session.jsonl")) {
        0 => file_mtime_secs(dir),
        secs => secs,
    }
}

pub(crate) fn metadata_mtime_secs(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn metadata_mtime_nanos(metadata: &std::fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub(crate) fn metadata_ctime_nanos(metadata: &std::fs::Metadata) -> i128 {
    crate::platform::metadata_ctime_nanos(metadata)
}

pub(crate) fn session_list_path_key(path: &Path) -> String {
    let normalized = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalized.to_string_lossy().to_string()
}

pub(crate) fn file_dependency_fingerprint(path: &Path) -> String {
    let path_key = session_list_path_key(path);
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let (dev, ino) = crate::platform::metadata_dev_ino(&metadata);
            format!(
                "{path_key}\0{}\0{}\0{}\0{}\0{}",
                metadata.len(),
                metadata_mtime_nanos(&metadata),
                metadata_ctime_nanos(&metadata),
                dev,
                ino
            )
        }
        Err(_) => format!("{path_key}\0missing"),
    }
}

/// Stable, bounded cache dependency for a logical record spread across
/// several files (Kimi's state + per-agent wires). Paths are normalized and
/// sorted before hashing, so directory enumeration order cannot churn keys.
pub(crate) fn files_dependency_fingerprint<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
) -> String {
    let mut dependencies = paths
        .into_iter()
        .map(file_dependency_fingerprint)
        .collect::<Vec<_>>();
    dependencies.sort();
    let digest = ring::digest::digest(&ring::digest::SHA256, dependencies.join("\n").as_bytes());
    let mut encoded = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        encoded.push_str(&format!("{byte:02x}"));
    }
    encoded
}

pub(crate) fn session_list_cache_key(
    namespace: &'static str,
    path: &Path,
    extra: impl Into<String>,
) -> Option<SessionListCacheKey> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let (dev, ino) = crate::platform::metadata_dev_ino(&metadata);
    Some(SessionListCacheKey {
        namespace,
        path: session_list_path_key(path),
        len: metadata.len(),
        mtime_nanos: metadata_mtime_nanos(&metadata),
        ctime_nanos: metadata_ctime_nanos(&metadata),
        dev,
        ino,
        extra: extra.into(),
    })
}

pub(crate) fn session_list_cache_slot(key: &SessionListCacheKey) -> String {
    format!("{}\0{}\0{}", key.namespace, key.path, key.extra)
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PersistedSessionCacheKey {
    namespace: String,
    path: String,
    len: u64,
    #[serde(with = "string_u128")]
    mtime_nanos: u128,
    #[serde(with = "string_i128")]
    ctime_nanos: i128,
    dev: u64,
    ino: u64,
    extra: String,
}

impl PersistedSessionCacheKey {
    pub(crate) fn of(key: &SessionListCacheKey) -> Self {
        Self {
            namespace: key.namespace.to_string(),
            path: key.path.clone(),
            len: key.len,
            mtime_nanos: key.mtime_nanos,
            ctime_nanos: key.ctime_nanos,
            dev: key.dev,
            ino: key.ino,
            extra: key.extra.clone(),
        }
    }

    pub(crate) fn matches(&self, key: &SessionListCacheKey) -> bool {
        self.namespace == key.namespace
            && self.path == key.path
            && self.len == key.len
            && self.mtime_nanos == key.mtime_nanos
            && self.ctime_nanos == key.ctime_nanos
            && self.dev == key.dev
            && self.ino == key.ino
            && self.extra == key.extra
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PersistedSessionCacheEntry<T> {
    #[serde(default)]
    schema: u32,
    key: PersistedSessionCacheKey,
    value: T,
}

/// Schema stamp for a namespace's persisted entries. Old entries (schema 0
/// predates the field) mismatch after a bump and read as cache misses.
pub(crate) fn persisted_namespace_schema(namespace: &str) -> u32 {
    match namespace {
        // v1: summaries persist `first_usage_event` instead of the full
        // `usage_events` history; pre-v1 entries would deserialize with a
        // defaulted first event and mis-baseline forked sessions.
        // v2: usage includes GPT-5.6 cache writes; v1 would deserialize the
        // new bucket as zero and preserve an understated historical cost.
        "codex" => 2,
        // v1: directory-spanning dependency key (state + selected wire).
        "kimi" => 1,
        _ => 0,
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PersistedIntendantSessionEntry {
    fingerprint: SessionDirFingerprint,
    row: serde_json::Value,
}

pub(crate) fn session_index_dir() -> PathBuf {
    crate::platform::intendant_home()
        .join("cache")
        .join("session_index")
}

pub(crate) fn session_index_entry_path_in(base: &Path, namespace: &str, slot: &str) -> PathBuf {
    let digest = ring::digest::digest(&ring::digest::SHA256, slot.as_bytes());
    let mut name = String::with_capacity(digest.as_ref().len() * 2 + 5);
    for byte in digest.as_ref() {
        name.push_str(&format!("{byte:02x}"));
    }
    name.push_str(".json");
    base.join(namespace).join(name)
}

pub(crate) fn session_index_entry_path(namespace: &str, slot: &str) -> PathBuf {
    session_index_entry_path_in(&session_index_dir(), namespace, slot)
}

pub(crate) fn write_session_index_entry(path: &Path, body: &[u8]) {
    use std::io::Write;
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let pid = std::process::id();
    let (mut file, temp_path) = loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".tmp.{pid}-{n:x}"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => break (file, candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return,
        }
    };
    let written = file.write_all(body);
    drop(file);
    if written.is_err() {
        let _ = std::fs::remove_file(&temp_path);
        return;
    }
    // Disposable derived cache: write temp file + atomic rename without
    // `sync_all()` (`F_FULLFSYNC` on macOS APFS) to avoid hundreds of
    // sequential disk barriers during bulk session-index population.
    if std::fs::rename(&temp_path, path).is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
}

pub(crate) fn load_persisted_session_entry_in<T: serde::de::DeserializeOwned>(
    base: &Path,
    key: &SessionListCacheKey,
) -> Option<T> {
    let path = session_index_entry_path_in(base, key.namespace, &session_list_cache_slot(key));
    let bytes = std::fs::read(path).ok()?;
    let entry: PersistedSessionCacheEntry<T> = serde_json::from_slice(&bytes).ok()?;
    if entry.schema != persisted_namespace_schema(key.namespace) {
        return None;
    }
    entry.key.matches(key).then_some(entry.value)
}

/// The persisted (on-disk) tier of the session index is DISABLED in
/// unit-test builds, at these ambient wrappers: the index is the daemon's
/// own derived cache under its state root, so every row a test's catalog
/// scan parses would otherwise write a JSON blob into the machine's real
/// `~/.intendant/cache/session_index` — the write-through leak the
/// empty-HOME acceptance run catches (tests-are-hermetic). Same shape as
/// listener.rs's `#[cfg(not(test))]` warm-scan gate; the in-memory tiers
/// stay fully exercised and the `_in`-suffixed fns remain the persisted
/// tier's testable seam (see this file's round-trip tests).
pub(crate) fn load_persisted_session_entry<T: serde::de::DeserializeOwned>(
    key: &SessionListCacheKey,
) -> Option<T> {
    if cfg!(test) {
        return None;
    }
    load_persisted_session_entry_in(&session_index_dir(), key)
}

pub(crate) fn store_persisted_session_entry_in<T: Serialize>(
    base: &Path,
    key: &SessionListCacheKey,
    value: &T,
) {
    let entry = PersistedSessionCacheEntry {
        schema: persisted_namespace_schema(key.namespace),
        key: PersistedSessionCacheKey::of(key),
        value,
    };
    let Ok(body) = serde_json::to_vec(&entry) else {
        return;
    };
    let path = session_index_entry_path_in(base, key.namespace, &session_list_cache_slot(key));
    write_session_index_entry(&path, &body);
}

pub(crate) fn store_persisted_session_entry<T: Serialize>(key: &SessionListCacheKey, value: &T) {
    // Disk tier off under test — see load_persisted_session_entry.
    if cfg!(test) {
        return;
    }
    store_persisted_session_entry_in(&session_index_dir(), key, value);
}

pub(crate) fn load_persisted_intendant_row(
    fingerprint: &SessionDirFingerprint,
) -> Option<serde_json::Value> {
    // Disk tier off under test — see load_persisted_session_entry.
    if cfg!(test) {
        return None;
    }
    let path = session_index_entry_path("intendant-row", &fingerprint.path);
    let bytes = std::fs::read(path).ok()?;
    let entry: PersistedIntendantSessionEntry = serde_json::from_slice(&bytes).ok()?;
    (&entry.fingerprint == fingerprint).then_some(entry.row)
}

pub(crate) fn store_persisted_intendant_row(
    fingerprint: &SessionDirFingerprint,
    row: &serde_json::Value,
) {
    // Disk tier off under test — see load_persisted_session_entry.
    if cfg!(test) {
        return;
    }
    let entry = PersistedIntendantSessionEntry {
        fingerprint: fingerprint.clone(),
        row: row.clone(),
    };
    let Ok(body) = serde_json::to_vec(&entry) else {
        return;
    };
    let path = session_index_entry_path("intendant-row", &fingerprint.path);
    write_session_index_entry(&path, &body);
}

pub(crate) fn remove_persisted_intendant_row(dir: &Path) {
    // Disk tier off under test — see load_persisted_session_entry.
    if cfg!(test) {
        return;
    }
    let path = session_index_entry_path("intendant-row", &session_list_path_key(dir));
    let _ = std::fs::remove_file(path);
}

/// Bulk-load the on-disk session index into the in-memory caches once per
/// process. Thousands of lazy per-entry reads during the first list scan
/// cost seconds sequentially; one parallel sweep up front costs a fraction
/// of that. Entries land exactly as `store_*` would have put them — the
/// normal lookup path still validates every fingerprint against the live
/// filesystem, so a stale preloaded entry can never be served.
pub(crate) type PreloadApply = fn(&'static str, &[u8]) -> PreloadOutcome;

pub(crate) fn preload_session_index() {
    static PRELOADED: std::sync::Once = std::sync::Once::new();
    PRELOADED.call_once(|| {
        let base = session_index_dir();
        let codex_dir = base.join("codex");
        let row_sources = [
            (
                base.join("claude-code"),
                "claude-code",
                preload_row_entry as PreloadApply,
            ),
            (
                base.join("gemini"),
                "gemini",
                preload_row_entry as PreloadApply,
            ),
            (base.join("kimi"), "kimi", preload_row_entry as PreloadApply),
        ];
        let baseline_dir = base.join("codex-parent-baseline");
        let intendant_dir = base.join("intendant-row");
        std::thread::scope(|scope| {
            scope.spawn(move || preload_namespace_dir(&codex_dir, "codex", preload_codex_entry));
            // `claude-code`, `gemini`, and `kimi` share `session_list_row_cache`,
            // so merge and cap them together against `SESSION_LIST_ROW_CACHE_LIMIT`
            // (newest first) rather than letting their sum overflow the limit.
            scope.spawn(move || preload_namespace_dirs(&row_sources, SESSION_LIST_ROW_CACHE_LIMIT));
            scope.spawn(move || {
                preload_namespace_dir(
                    &baseline_dir,
                    "codex-parent-baseline",
                    preload_baseline_entry,
                )
            });
            scope.spawn(move || {
                preload_namespace_dir(&intendant_dir, "intendant-row", preload_intendant_entry)
            });
        });
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PreloadOutcome {
    /// Entry landed in the in-memory cache.
    Loaded,
    /// The session file/dir the entry indexes is gone — the entry is dead
    /// weight and its index file should be deleted.
    TargetMissing,
    /// Not loadable by this build (schema mismatch, unreadable JSON). Keep
    /// the file: an older or newer daemon sharing this HOME may still own
    /// it, and refreshes overwrite the same slot anyway.
    Skipped,
}

pub(crate) fn preload_namespace_dir(dir: &Path, namespace: &'static str, apply: PreloadApply) {
    let sources = [(dir.to_path_buf(), namespace, apply)];
    preload_namespace_dirs(&sources, SESSION_LIST_ROW_CACHE_LIMIT);
}

fn preload_namespace_dirs(sources: &[(PathBuf, &'static str, PreloadApply)], limit: usize) {
    let mut candidates: Vec<(u128, PathBuf, &'static str, PreloadApply)> = Vec::new();
    for (dir, namespace, apply) in sources {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".tmp.")
                || (name.starts_with(".iw-") && name.ends_with(".tmp"))
                || (name.starts_with(".intendant-write-") && name.ends_with(".tmp"))
            {
                // Writers rename these away within the same call; anything
                // older than a minute is litter from a crashed daemon.
                let aged = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .map(|age| age > std::time::Duration::from_secs(60))
                    .unwrap_or(false);
                if aged {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                let mtime_nanos = entry
                    .metadata()
                    .ok()
                    .map(|m| metadata_mtime_nanos(&m))
                    .unwrap_or(0);
                candidates.push((mtime_nanos, path, *namespace, *apply));
            }
        }
    }
    if candidates.is_empty() || limit == 0 {
        return;
    }
    if candidates.len() > limit {
        // Keep the newest entries up to `limit` so exceeding the cache cap
        // on disk never overflows the in-memory table on boot.
        candidates.sort_by_key(|(mtime_nanos, _, _, _)| std::cmp::Reverse(*mtime_nanos));
        candidates.truncate(limit);
    }
    // The largest namespace holds thousands of entries; a few reader
    // threads keep the preload in the hundreds of milliseconds.
    let chunk = candidates.len().div_ceil(4).max(1);
    std::thread::scope(|scope| {
        for slice in candidates.chunks(chunk) {
            scope.spawn(move || {
                for (_, path, namespace, apply) in slice {
                    if let Ok(bytes) = std::fs::read(path) {
                        if apply(namespace, &bytes) == PreloadOutcome::TargetMissing {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
            });
        }
    });
}

/// Evict the oldest ~12.5% of entries when a cache hits `limit` so a single
/// miss past the ceiling never clears the entire warm cache.
fn evict_oldest_entries<V, K: Ord>(
    cache: &mut HashMap<String, V>,
    limit: usize,
    incoming_slot: &str,
    age_key: impl Fn(&V) -> K,
) {
    if cache.len() < limit || cache.contains_key(incoming_slot) {
        return;
    }
    if limit == 0 {
        cache.clear();
        return;
    }
    let evict_count = (cache.len().saturating_sub(limit) + (limit / 8).max(1)).min(cache.len());
    let mut ranked: Vec<(K, String)> = cache
        .iter()
        .map(|(slot, entry)| (age_key(entry), slot.clone()))
        .collect();
    ranked.select_nth_unstable_by(evict_count.saturating_sub(1), |a, b| a.0.cmp(&b.0));
    for (_, slot) in ranked.into_iter().take(evict_count) {
        cache.remove(&slot);
    }
}

pub(crate) fn runtime_session_cache_key(
    namespace: &'static str,
    key: PersistedSessionCacheKey,
) -> Option<SessionListCacheKey> {
    if key.namespace != namespace {
        return None;
    }
    Some(SessionListCacheKey {
        namespace,
        path: key.path,
        len: key.len,
        mtime_nanos: key.mtime_nanos,
        ctime_nanos: key.ctime_nanos,
        dev: key.dev,
        ino: key.ino,
        extra: key.extra,
    })
}

/// Lenient fallback for entries this build cannot parse (legacy or future
/// shapes): both formats keep the indexed session's path under `key.path`
/// (generic namespaces) or `fingerprint.path` (intendant rows), so a dead
/// target is still detectable — and prunable — without understanding the
/// rest of the entry. Anything else unreadable is left alone.
pub(crate) fn preload_unparsed_entry_outcome(bytes: &[u8]) -> PreloadOutcome {
    #[derive(Deserialize)]
    struct ProbePath {
        path: Option<String>,
    }
    #[derive(Deserialize)]
    struct Probe {
        key: Option<ProbePath>,
        fingerprint: Option<ProbePath>,
    }
    let Ok(probe) = serde_json::from_slice::<Probe>(bytes) else {
        return PreloadOutcome::Skipped;
    };
    let path = probe
        .key
        .and_then(|key| key.path)
        .or_else(|| probe.fingerprint.and_then(|fingerprint| fingerprint.path));
    match path {
        Some(path) if !path.is_empty() && !Path::new(&path).exists() => {
            PreloadOutcome::TargetMissing
        }
        _ => PreloadOutcome::Skipped,
    }
}

pub(crate) fn preload_row_entry(namespace: &'static str, bytes: &[u8]) -> PreloadOutcome {
    let Ok(entry) = serde_json::from_slice::<PersistedSessionCacheEntry<serde_json::Value>>(bytes)
    else {
        return preload_unparsed_entry_outcome(bytes);
    };
    let schema_matches = entry.schema == persisted_namespace_schema(namespace);
    let Some(key) = runtime_session_cache_key(namespace, entry.key) else {
        return PreloadOutcome::Skipped;
    };
    if !Path::new(&key.path).exists() {
        return PreloadOutcome::TargetMissing;
    }
    if !schema_matches {
        return PreloadOutcome::Skipped;
    }
    let slot = session_list_cache_slot(&key);
    let mut cache = session_list_row_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= SESSION_LIST_ROW_CACHE_LIMIT && !cache.contains_key(&slot) {
        return PreloadOutcome::Skipped;
    }
    cache.entry(slot).or_insert(SessionListRowCacheEntry {
        key,
        row: entry.value,
    });
    PreloadOutcome::Loaded
}

pub(crate) fn preload_codex_entry(namespace: &'static str, bytes: &[u8]) -> PreloadOutcome {
    let Ok(entry) =
        serde_json::from_slice::<PersistedSessionCacheEntry<CodexSessionListSummary>>(bytes)
    else {
        return preload_unparsed_entry_outcome(bytes);
    };
    let schema_matches = entry.schema == persisted_namespace_schema(namespace);
    let Some(key) = runtime_session_cache_key(namespace, entry.key) else {
        return PreloadOutcome::Skipped;
    };
    if !Path::new(&key.path).exists() {
        return PreloadOutcome::TargetMissing;
    }
    if !schema_matches {
        return PreloadOutcome::Skipped;
    }
    let slot = session_list_cache_slot(&key);
    let mut cache = codex_session_list_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= SESSION_LIST_ROW_CACHE_LIMIT && !cache.contains_key(&slot) {
        return PreloadOutcome::Skipped;
    }
    cache.entry(slot).or_insert(CodexSessionListCacheEntry {
        key,
        summary: entry.value,
    });
    PreloadOutcome::Loaded
}

pub(crate) fn preload_baseline_entry(namespace: &'static str, bytes: &[u8]) -> PreloadOutcome {
    let Ok(entry) =
        serde_json::from_slice::<PersistedSessionCacheEntry<Option<SessionUsage>>>(bytes)
    else {
        return preload_unparsed_entry_outcome(bytes);
    };
    let schema_matches = entry.schema == persisted_namespace_schema(namespace);
    let Some(key) = runtime_session_cache_key(namespace, entry.key) else {
        return PreloadOutcome::Skipped;
    };
    if !Path::new(&key.path).exists() {
        return PreloadOutcome::TargetMissing;
    }
    if !schema_matches {
        return PreloadOutcome::Skipped;
    }
    let slot = session_list_cache_slot(&key);
    let mut cache = codex_parent_usage_baseline_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= SESSION_LIST_ROW_CACHE_LIMIT && !cache.contains_key(&slot) {
        return PreloadOutcome::Skipped;
    }
    cache
        .entry(slot)
        .or_insert(CodexParentUsageBaselineCacheEntry {
            key,
            usage: entry.value,
        });
    PreloadOutcome::Loaded
}

pub(crate) fn preload_intendant_entry(_namespace: &'static str, bytes: &[u8]) -> PreloadOutcome {
    let Ok(entry) = serde_json::from_slice::<PersistedIntendantSessionEntry>(bytes) else {
        return preload_unparsed_entry_outcome(bytes);
    };
    if !Path::new(&entry.fingerprint.path).exists() {
        return PreloadOutcome::TargetMissing;
    }
    let slot = entry.fingerprint.path.clone();
    let mut cache = intendant_session_list_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= SESSION_LIST_ROW_CACHE_LIMIT && !cache.contains_key(&slot) {
        return PreloadOutcome::Skipped;
    }
    cache.entry(slot).or_insert(IntendantSessionListCacheEntry {
        fingerprint: entry.fingerprint,
        row: entry.row,
    });
    PreloadOutcome::Loaded
}

pub(crate) fn session_list_row_cache() -> &'static Mutex<HashMap<String, SessionListRowCacheEntry>>
{
    SESSION_LIST_ROW_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn cached_session_list_row(key: &SessionListCacheKey) -> Option<serde_json::Value> {
    let slot = session_list_cache_slot(key);
    {
        let cache = session_list_row_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&slot).filter(|entry| &entry.key == key) {
            return Some(entry.row.clone());
        }
    }
    // Miss in memory (fresh process): try the on-disk index before paying
    // a full re-parse. A hit re-seeds the in-memory tier.
    let row = load_persisted_session_entry::<serde_json::Value>(key)?;
    let mut cache = session_list_row_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    evict_oldest_entries(&mut cache, SESSION_LIST_ROW_CACHE_LIMIT, &slot, |entry| {
        entry.key.mtime_nanos
    });
    cache.insert(
        slot,
        SessionListRowCacheEntry {
            key: key.clone(),
            row: row.clone(),
        },
    );
    Some(row)
}

pub(crate) fn store_session_list_row(key: SessionListCacheKey, row: &serde_json::Value) {
    store_persisted_session_entry(&key, row);
    let slot = session_list_cache_slot(&key);
    let mut cache = session_list_row_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    evict_oldest_entries(&mut cache, SESSION_LIST_ROW_CACHE_LIMIT, &slot, |entry| {
        entry.key.mtime_nanos
    });
    cache.insert(
        slot,
        SessionListRowCacheEntry {
            key,
            row: row.clone(),
        },
    );
}

pub(crate) fn codex_session_list_cache(
) -> &'static Mutex<HashMap<String, CodexSessionListCacheEntry>> {
    CODEX_SESSION_LIST_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn cached_codex_session_list_entry(
    key: &SessionListCacheKey,
) -> Option<CodexSessionListCacheEntry> {
    let slot = session_list_cache_slot(key);
    {
        let cache = codex_session_list_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&slot).filter(|entry| &entry.key == key) {
            return Some(entry.clone());
        }
    }
    let summary = load_persisted_session_entry::<CodexSessionListSummary>(key)?;
    let entry = CodexSessionListCacheEntry {
        key: key.clone(),
        summary,
    };
    let mut cache = codex_session_list_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    evict_oldest_entries(&mut cache, SESSION_LIST_ROW_CACHE_LIMIT, &slot, |entry| {
        entry.key.mtime_nanos
    });
    cache.insert(slot, entry.clone());
    Some(entry)
}

pub(crate) fn store_codex_session_list_entry(
    key: SessionListCacheKey,
    summary: CodexSessionListSummary,
) {
    store_persisted_session_entry(&key, &summary);
    let slot = session_list_cache_slot(&key);
    let mut cache = codex_session_list_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    evict_oldest_entries(&mut cache, SESSION_LIST_ROW_CACHE_LIMIT, &slot, |entry| {
        entry.key.mtime_nanos
    });
    cache.insert(slot, CodexSessionListCacheEntry { key, summary });
}

pub(crate) fn codex_parent_usage_baseline_cache(
) -> &'static Mutex<HashMap<String, CodexParentUsageBaselineCacheEntry>> {
    CODEX_PARENT_USAGE_BASELINE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn cached_codex_parent_usage_baseline(
    key: &SessionListCacheKey,
) -> Option<Option<SessionUsage>> {
    let slot = session_list_cache_slot(key);
    {
        let cache = codex_parent_usage_baseline_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&slot).filter(|entry| &entry.key == key) {
            return Some(entry.usage);
        }
    }
    let usage = load_persisted_session_entry::<Option<SessionUsage>>(key)?;
    let mut cache = codex_parent_usage_baseline_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    evict_oldest_entries(&mut cache, SESSION_LIST_ROW_CACHE_LIMIT, &slot, |entry| {
        entry.key.mtime_nanos
    });
    cache.insert(
        slot,
        CodexParentUsageBaselineCacheEntry {
            key: key.clone(),
            usage,
        },
    );
    Some(usage)
}

pub(crate) fn store_codex_parent_usage_baseline(
    key: SessionListCacheKey,
    usage: Option<SessionUsage>,
) {
    store_persisted_session_entry(&key, &usage);
    let slot = session_list_cache_slot(&key);
    let mut cache = codex_parent_usage_baseline_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    evict_oldest_entries(&mut cache, SESSION_LIST_ROW_CACHE_LIMIT, &slot, |entry| {
        entry.key.mtime_nanos
    });
    cache.insert(slot, CodexParentUsageBaselineCacheEntry { key, usage });
}

pub(crate) fn intendant_session_list_cache(
) -> &'static Mutex<HashMap<String, IntendantSessionListCacheEntry>> {
    INTENDANT_SESSION_LIST_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn cached_intendant_session_list_row(
    fingerprint: &SessionDirFingerprint,
) -> Option<serde_json::Value> {
    {
        let cache = intendant_session_list_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache
            .get(&fingerprint.path)
            .filter(|entry| &entry.fingerprint == fingerprint)
        {
            return Some(entry.row.clone());
        }
    }
    let row = load_persisted_intendant_row(fingerprint)?;
    let slot = fingerprint.path.clone();
    let mut cache = intendant_session_list_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    evict_oldest_entries(&mut cache, SESSION_LIST_ROW_CACHE_LIMIT, &slot, |entry| {
        entry
            .row
            .get("updated_at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    });
    cache.insert(
        slot,
        IntendantSessionListCacheEntry {
            fingerprint: fingerprint.clone(),
            row: row.clone(),
        },
    );
    Some(row)
}

pub(crate) fn store_intendant_session_list_row(
    fingerprint: SessionDirFingerprint,
    row: &serde_json::Value,
) {
    store_persisted_intendant_row(&fingerprint, row);
    let slot = fingerprint.path.clone();
    let mut cache = intendant_session_list_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    evict_oldest_entries(&mut cache, SESSION_LIST_ROW_CACHE_LIMIT, &slot, |entry| {
        entry
            .row
            .get("updated_at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    });
    cache.insert(
        slot,
        IntendantSessionListCacheEntry {
            fingerprint,
            row: row.clone(),
        },
    );
}

pub(crate) fn collect_recent_files(root: &Path, suffix: &str, limit: usize) -> Vec<PathBuf> {
    collect_recent_files_keyed(root, suffix, limit)
        .into_iter()
        .map(|(_, path)| path)
        .collect()
}

/// [`collect_recent_files`] keeping each survivor's mtime key, so callers
/// merging several roots can re-sort without re-stat'ing every path.
pub(crate) fn collect_recent_files_keyed(
    root: &Path,
    suffix: &str,
    limit: usize,
) -> Vec<(u64, PathBuf)> {
    let mut files: Vec<(PathBuf, std::fs::Metadata)> = Vec::new();
    collect_files_with_metadata(root, suffix, &mut files);
    // Dedup path aliases to one file. On Unix, `(dev, ino)` from the
    // already-held metadata replaces the old canonicalize-per-file storm
    // (and additionally collapses hardlinked twins, exactly like the
    // message-search identity dedup); elsewhere `(dev, ino)` is a
    // constant (0, 0), so the historical realpath dedup stays.
    let mut seen_identities: HashSet<(u64, u64)> = HashSet::new();
    let mut seen_canonical: HashSet<PathBuf> = HashSet::new();
    files.retain(|(path, metadata)| {
        let identity = crate::platform::metadata_dev_ino(metadata);
        if identity == (0, 0) {
            std::fs::canonicalize(path)
                .map(|canonical| seen_canonical.insert(canonical))
                .unwrap_or(true)
        } else {
            seen_identities.insert(identity)
        }
    });
    // Decorate-sort-strip: the old `sort_by_key(file_mtime_secs)`
    // re-stat'd per comparison — O(n log n) metadata syscalls per rebuild.
    let mut files: Vec<(u64, PathBuf)> = files
        .into_iter()
        .map(|(path, metadata)| (metadata_mtime_secs(&metadata), path))
        .collect();
    files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    files.truncate(limit);
    files
}

pub(crate) fn derive_project_root_from_cwd(cwd: Option<&str>) -> Option<String> {
    let cwd = cwd?.trim();
    if cwd.is_empty() {
        return None;
    }

    let mut current = PathBuf::from(cwd);
    if !current.is_absolute() {
        return Some(cwd.to_string());
    }
    if current.is_file() {
        current.pop();
    }

    loop {
        if current.join(".git").exists() {
            return Some(current.to_string_lossy().to_string());
        }
        if !current.pop() {
            break;
        }
    }

    Some(cwd.to_string())
}

pub(crate) fn read_text_head_tail(path: &Path, head_bytes: u64, tail_bytes: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok().map(|m| m.len()).unwrap_or(0);
    if len <= head_bytes.saturating_add(tail_bytes) {
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).ok()?;
        return Some(String::from_utf8_lossy(&buf).to_string());
    }

    let mut head = vec![0; head_bytes as usize];
    let head_len = file.read(&mut head).ok()?;
    head.truncate(head_len);

    file.seek(SeekFrom::End(-(tail_bytes as i64))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;

    let mut out = String::from_utf8_lossy(&head).to_string();
    out.push('\n');
    out.push_str(&String::from_utf8_lossy(&tail));
    Some(out)
}

pub(crate) fn read_text_tail(path: &Path, tail_bytes: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok().map(|m| m.len()).unwrap_or(0);
    if len <= tail_bytes {
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).ok()?;
        return Some(String::from_utf8_lossy(&buf).to_string());
    }

    file.seek(SeekFrom::End(-(tail_bytes as i64))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    Some(String::from_utf8_lossy(&tail).to_string())
}

pub(crate) fn file_mtime_string(path: &Path) -> Option<String> {
    mtime_secs_to_string(file_mtime_secs(path))
}

pub(crate) fn mtime_secs_to_string(secs: u64) -> Option<String> {
    if secs == 0 {
        return None;
    }
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    let dt: chrono::DateTime<chrono::Local> = t.into();
    Some(dt.format("%Y-%m-%d %H:%M:%S").to_string())
}

pub(crate) fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}
