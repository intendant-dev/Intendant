//! The rolling shard store (message-search plan §6): per-session
//! generations of [`MessageRecord`]s published through a single manifest,
//! safe for the several daemons that share `~/.intendant` on one box.
//!
//! Coordination model, kept honest per the plan: shards are
//! content-deterministic from their sources, so a lost race self-heals on
//! the next pass — the advisory lock (an `O_EXCL` lockfile with stale
//! takeover) buys query-visible stability and avoids N-daemon duplicate
//! work, NOT loss protection. The correctness gate is the publish path:
//! it re-reads the latest manifest under the lock, merges, and REJECTS
//! any write that would lower a session's source watermark or downgrade
//! `parser_version`. Generation files are immutable and content-named,
//! so an open snapshot keeps reading the files it resolved even while
//! newer manifests land.

use super::cursor::SourceCursor;
use super::record::{MessageRecord, SupersessionMark, PARSER_VERSION};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MANIFEST_NAME: &str = "manifest.json";
const LOCK_NAME: &str = "writer.lock";
const MANIFEST_CACHE_MAX_STORES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManifestFileFingerprint {
    len: u64,
    mtime_nanos: u128,
    ctime_nanos: i128,
    dev: u64,
    ino: u64,
}

impl ManifestFileFingerprint {
    fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        if !meta.is_file() {
            return None;
        }
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let ctime_nanos = crate::platform::metadata_ctime_nanos(meta);
        let (dev, ino) = crate::platform::metadata_dev_ino(meta);
        Some(Self {
            len: meta.len(),
            mtime_nanos,
            ctime_nanos,
            dev,
            ino,
        })
    }
}

struct CachedManifest {
    fingerprint: ManifestFileFingerprint,
    manifest: Manifest,
}

fn manifest_cache() -> &'static Mutex<HashMap<PathBuf, CachedManifest>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedManifest>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}
/// A lockfile older than this is a crashed holder; take it over. The lock
/// guards efficiency, not correctness, so takeover errs brisk.
const LOCK_STALE_MS: i64 = 5 * 60 * 1000;
/// Retention window (plan v1: fixed 14 days on message `ts_ms`).
pub(crate) const RETENTION_MS: i64 = 14 * 24 * 60 * 60 * 1000;

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub schema: u32,
    pub parser_version: u32,
    pub updated_at_ms: i64,
    /// Monotonic write counter — the query side's snapshot watermark.
    /// `updated_at_ms` alone cannot pin a snapshot: two writes inside one
    /// clock millisecond read as unchanged (caught live by the merge
    /// queue's Linux leg). Additive; pre-revision manifests read 0.
    #[serde(default)]
    pub revision: u64,
    /// Keyed by `<source>:<session_id>`.
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionEntry>,
    /// Deliberately deleted sessions (dashboard/API flow): the key and
    /// when. A tombstoned session is never re-published from stale
    /// sources; tombstones expire with the retention window.
    #[serde(default)]
    pub tombstones: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SessionEntry {
    /// Content-named generation file under `generations/`.
    pub generation_file: String,
    pub records: usize,
    pub newest_ts_ms: i64,
    /// Monotonic per-session source progress: the max
    /// `last_complete_line_offset` sum the publisher had consumed. A
    /// publish carrying a LOWER watermark is a stale writer and is
    /// rejected (plan §6).
    pub source_watermark: u64,
    #[serde(default)]
    pub cursors: Vec<SourceCursor>,
    /// Coverage niceties surfaced by C1 (plan §7).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_gone: bool,
}

/// One session's shard content — records + supersession marks, from which
/// readers derive active status (never stored).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionShard {
    pub records: Vec<MessageRecord>,
    #[serde(default)]
    pub marks: Vec<SupersessionMark>,
}

pub(crate) struct Store {
    root: PathBuf,
}

/// A point-in-time view: the manifest as resolved at open time. Generation
/// files are immutable, so reads through this snapshot are stable across
/// concurrent publishes (plan §7's snapshot-pinned pagination builds on
/// this; GC can invalidate very old snapshots, surfaced as missing files).
pub(crate) struct Snapshot {
    root: PathBuf,
    pub manifest: Manifest,
}

pub(crate) enum PublishOutcome {
    Published,
    /// A newer writer got there first (higher watermark or newer parser);
    /// the caller's derivation is stale — re-derive on the next pass.
    RejectedStale,
    /// The session was deliberately deleted; do not resurrect.
    RejectedTombstoned,
}

/// One queued session publish for [`Store::publish_sessions`].
pub(crate) struct PendingPublish {
    pub session_key: String,
    pub shard: SessionShard,
    pub cursors: Vec<SourceCursor>,
    pub source_gone: bool,
}

impl Store {
    pub(crate) fn open(root: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(root.join("generations"))?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    /// The production root: `~/.intendant/cache/message_search/v1`.
    pub(crate) fn default_root() -> PathBuf {
        crate::platform::intendant_home()
            .join("cache")
            .join("message_search")
            .join("v1")
    }

    fn manifest_path(&self) -> PathBuf {
        self.root.join(MANIFEST_NAME)
    }

    fn read_manifest(&self) -> Manifest {
        let path = self.manifest_path();
        let stat_fp = match std::fs::metadata(&path) {
            Ok(meta) => ManifestFileFingerprint::from_metadata(&meta),
            Err(_) => {
                let mut cache = manifest_cache().lock().unwrap_or_else(|e| e.into_inner());
                cache.remove(&path);
                return Manifest::default();
            }
        };
        if let Some(fp) = stat_fp.as_ref() {
            let cache = manifest_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get(&path).filter(|entry| &entry.fingerprint == fp) {
                return entry.manifest.clone();
            }
        }

        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(_) => {
                let mut cache = manifest_cache().lock().unwrap_or_else(|e| e.into_inner());
                cache.remove(&path);
                return Manifest::default();
            }
        };
        // Stat the open file descriptor so the cached fingerprint matches
        // the exact inode bytes we parse, even across concurrent renames.
        let fd_fp = file
            .metadata()
            .ok()
            .and_then(|meta| ManifestFileFingerprint::from_metadata(&meta));
        let mut raw = String::new();
        if file.read_to_string(&mut raw).is_err() {
            return Manifest::default();
        }
        match serde_json::from_str::<Manifest>(&raw) {
            Ok(manifest) => {
                if let Some(fp) = fd_fp {
                    let mut cache = manifest_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if cache.len() >= MANIFEST_CACHE_MAX_STORES && !cache.contains_key(&path) {
                        cache.clear();
                    }
                    cache.insert(
                        path,
                        CachedManifest {
                            fingerprint: fp,
                            manifest: manifest.clone(),
                        },
                    );
                }
                manifest
            }
            Err(err) => {
                // Corrupt manifest: quarantine it and rebuild from empty —
                // generations are re-derivable from sources (plan §6).
                eprintln!("[message-search] corrupt manifest ({err}); quarantining");
                let _ = std::fs::rename(
                    &path,
                    self.root.join(format!("manifest.corrupt-{}", now_ms())),
                );
                let mut cache = manifest_cache().lock().unwrap_or_else(|e| e.into_inner());
                cache.remove(&path);
                Manifest::default()
            }
        }
    }

    /// Open a stable read view.
    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot {
            root: self.root.clone(),
            manifest: self.read_manifest(),
        }
    }

    /// Publish one session's freshly derived shard. `watermark` is the
    /// publisher's consumed-source progress (sum of cursor offsets).
    /// Production publishes ride [`Self::publish_sessions`] (one manifest
    /// write per batch); this single-session form serves the tests.
    #[cfg(test)]
    pub(crate) fn publish_session(
        &self,
        session_key: &str,
        shard: &SessionShard,
        cursors: Vec<SourceCursor>,
        source_gone: bool,
    ) -> std::io::Result<PublishOutcome> {
        let _lock = WriterLock::acquire(&self.root)?;
        let mut manifest = self.read_manifest();
        let outcome =
            self.apply_publish(&mut manifest, session_key, shard, cursors, source_gone)?;
        if matches!(outcome, PublishOutcome::Published) {
            self.write_published_manifest(&mut manifest)?;
        }
        Ok(outcome)
    }

    /// Publish a whole batch under ONE writer lock, ONE manifest read and
    /// (at most) ONE manifest write. The per-session publish used to
    /// read + parse and pretty-serialize + rewrite the whole manifest for
    /// every published session, every sweep — measured ~7 GB/day of
    /// manifest write traffic on a busy box. Staleness/tombstone checks
    /// run per session against the same locked view they always ran under.
    pub(crate) fn publish_sessions(
        &self,
        batch: Vec<PendingPublish>,
    ) -> Vec<std::io::Result<PublishOutcome>> {
        fn replicate_error(error: &std::io::Error) -> std::io::Error {
            std::io::Error::new(error.kind(), error.to_string())
        }
        if batch.is_empty() {
            return Vec::new();
        }
        let _lock = match WriterLock::acquire(&self.root) {
            Ok(lock) => lock,
            Err(error) => return batch.iter().map(|_| Err(replicate_error(&error))).collect(),
        };
        let mut manifest = self.read_manifest();
        let mut published_any = false;
        let outcomes: Vec<std::io::Result<PublishOutcome>> = batch
            .into_iter()
            .map(|pending| {
                let outcome = self.apply_publish(
                    &mut manifest,
                    &pending.session_key,
                    &pending.shard,
                    pending.cursors,
                    pending.source_gone,
                );
                if matches!(outcome, Ok(PublishOutcome::Published)) {
                    published_any = true;
                }
                outcome
            })
            .collect();
        if published_any {
            if let Err(error) = self.write_published_manifest(&mut manifest) {
                // Nothing persisted: report the write failure for every
                // entry (orphaned generation files are GC'd as
                // unreferenced).
                return outcomes
                    .iter()
                    .map(|_| Err(replicate_error(&error)))
                    .collect();
            }
        }
        outcomes
    }

    fn write_published_manifest(&self, manifest: &mut Manifest) -> std::io::Result<()> {
        manifest.schema = 1;
        manifest.parser_version = PARSER_VERSION;
        manifest.updated_at_ms = now_ms();
        self.write_manifest(manifest)
    }

    /// The caller holds the writer lock and owns writing `manifest` back.
    fn apply_publish(
        &self,
        manifest: &mut Manifest,
        session_key: &str,
        shard: &SessionShard,
        cursors: Vec<SourceCursor>,
        source_gone: bool,
    ) -> std::io::Result<PublishOutcome> {
        if manifest.tombstones.contains_key(session_key) {
            return Ok(PublishOutcome::RejectedTombstoned);
        }
        if manifest.parser_version > PARSER_VERSION {
            // Never let an older binary clobber a newer format (plan §6
            // no-downgrade rule).
            return Ok(PublishOutcome::RejectedStale);
        }
        let watermark: u64 = cursors
            .iter()
            .map(|cursor| cursor.last_complete_line_offset)
            .sum();
        if let Some(existing) = manifest.sessions.get(session_key) {
            // A lower watermark from the SAME source state is a stale
            // writer (lost race) — reject; the loser re-derives next pass.
            // A lower watermark with CHANGED source fingerprints OR a
            // changed cursor set is a legitimate rebuild (rewritten/
            // shrunk source, or a publisher that stopped double-counting
            // a source file — the soak's hardlink-twin dedup halved a
            // session's watermark and must not be rejected forever).
            let same_paths = existing.cursors.len() == cursors.len()
                && existing
                    .cursors
                    .iter()
                    .all(|old| cursors.iter().any(|new| new.path == old.path));
            // Same cursor set with a LOWER watermark: either a stale
            // writer (lost race — an older snapshot of the same growing
            // byte stream) or a legitimate rebuild after the source
            // itself changed under the stored cursors. Snapshot-to-
            // snapshot field comparison cannot tell those apart — two
            // honest snapshots of a growing file differ in len and in
            // tail-hash-at-offset, while a prefix-preserving in-place
            // TRUNCATION kept head hash + identity equal and was
            // rejected as stale forever (every sweep re-derived and
            // re-rejected it). Ask the STORED cursors about the live
            // files instead: while every one still describes its file
            // (Unchanged/Appended), the incoming lower watermark is a
            // stale view — once any reads Rewritten/Gone, the source
            // genuinely changed and the rebuild is the fresher truth.
            // (Two ≤4 KiB window reads per stored cursor, only on the
            // rare lower-watermark path, under the writer lock.)
            if watermark < existing.source_watermark && same_paths {
                let stored_still_current = existing.cursors.iter().all(|old| {
                    matches!(
                        old.check(),
                        super::cursor::CursorCheck::Unchanged
                            | super::cursor::CursorCheck::Appended
                    )
                });
                if stored_still_current {
                    return Ok(PublishOutcome::RejectedStale);
                }
            }
        }

        let body = serde_json::to_string(shard).map_err(std::io::Error::other)?;
        let generation_file = format!("{}.json", crate::session_log::content_hash_hex16(&body));
        let generation_path = self.root.join("generations").join(&generation_file);
        if !generation_path.exists() {
            crate::file_watcher::atomic_write(&generation_path, body.as_bytes())?;
        }

        let newest_ts_ms = shard
            .records
            .iter()
            .map(|record| record.ts_ms)
            .max()
            .unwrap_or(0);
        manifest.sessions.insert(
            session_key.to_string(),
            SessionEntry {
                generation_file,
                records: shard.records.len(),
                newest_ts_ms,
                source_watermark: watermark,
                cursors,
                source_gone,
            },
        );
        Ok(PublishOutcome::Published)
    }

    /// Flip a session's `source_gone` coverage flag without touching its
    /// records or watermark (the source file vanished; the shard serves
    /// "I remember seeing this" until window expiry — plan §6).
    pub(crate) fn mark_source_gone(&self, session_key: &str) -> std::io::Result<()> {
        let _lock = WriterLock::acquire(&self.root)?;
        let mut manifest = self.read_manifest();
        if let Some(entry) = manifest.sessions.get_mut(session_key) {
            if !entry.source_gone {
                entry.source_gone = true;
                manifest.updated_at_ms = now_ms();
                self.write_manifest(&mut manifest)?;
            }
        }
        Ok(())
    }

    /// Deliberate session deletion: drop the shard and tombstone the key.
    pub(crate) fn delete_session(&self, session_key: &str) -> std::io::Result<()> {
        let _lock = WriterLock::acquire(&self.root)?;
        let mut manifest = self.read_manifest();
        manifest.sessions.remove(session_key);
        manifest
            .tombstones
            .insert(session_key.to_string(), now_ms());
        manifest.updated_at_ms = now_ms();
        self.write_manifest(&mut manifest)?;
        self.gc_unreferenced_generations(&manifest);
        Ok(())
    }

    /// Retention GC (plan §6): drop sessions whose newest message left the
    /// window, expire old tombstones, delete unreferenced generations.
    pub(crate) fn gc(&self, now_ms_value: i64) -> std::io::Result<()> {
        let _lock = WriterLock::acquire(&self.root)?;
        let mut manifest = self.read_manifest();
        manifest
            .sessions
            .retain(|_, entry| now_ms_value.saturating_sub(entry.newest_ts_ms) <= RETENTION_MS);
        manifest
            .tombstones
            .retain(|_, at| now_ms_value.saturating_sub(*at) <= RETENTION_MS);
        manifest.updated_at_ms = now_ms_value;
        self.write_manifest(&mut manifest)?;
        self.gc_unreferenced_generations(&manifest);
        Ok(())
    }

    fn gc_unreferenced_generations(&self, manifest: &Manifest) {
        let referenced: std::collections::HashSet<&str> = manifest
            .sessions
            .values()
            .map(|entry| entry.generation_file.as_str())
            .collect();
        let Ok(entries) = std::fs::read_dir(self.root.join("generations")) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !referenced.contains(name) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn write_manifest(&self, manifest: &mut Manifest) -> std::io::Result<()> {
        manifest.revision += 1;
        // Compact, not pretty: the manifest is machine-read only, grows
        // with session count (1.2 MB at ~1,600 sessions), and is rewritten
        // on every publish flush — indentation was pure write
        // amplification.
        let body = serde_json::to_string(manifest).map_err(std::io::Error::other)?;
        let path = self.manifest_path();
        crate::file_watcher::atomic_write(&path, body.as_bytes())?;
        let mut cache = manifest_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(fp) = std::fs::metadata(&path)
            .ok()
            .and_then(|meta| ManifestFileFingerprint::from_metadata(&meta))
        {
            if cache.len() >= MANIFEST_CACHE_MAX_STORES && !cache.contains_key(&path) {
                cache.clear();
            }
            cache.insert(
                path,
                CachedManifest {
                    fingerprint: fp,
                    manifest: manifest.clone(),
                },
            );
        } else {
            cache.remove(&path);
        }
        Ok(())
    }
}

impl Snapshot {
    pub(crate) fn read_shard(&self, session_key: &str) -> Option<SessionShard> {
        let entry = self.manifest.sessions.get(session_key)?;
        let raw =
            std::fs::read_to_string(self.root.join("generations").join(&entry.generation_file))
                .ok()?;
        serde_json::from_str(&raw).ok()
    }
}

/// `O_EXCL` lockfile with stale takeover — see the module doc for why
/// this (and not flock/LockFileEx) is adequate here.
struct WriterLock {
    path: PathBuf,
}

impl WriterLock {
    fn acquire(root: &Path) -> std::io::Result<Self> {
        Self::acquire_with(root, LOCK_STALE_MS)
    }

    fn acquire_with(root: &Path, stale_ms: i64) -> std::io::Result<Self> {
        let path = root.join(LOCK_NAME);
        for attempt in 0..50u32 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    use std::io::Write;
                    let _ = write!(file, "{} {}", std::process::id(), now_ms());
                    return Ok(Self { path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Crashed holder? Take over by age; otherwise wait.
                    let stale = std::fs::metadata(&path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| now_ms().saturating_sub(d.as_millis() as i64) > stale_ms)
                        .unwrap_or(true);
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt as u64 + 1)));
                }
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "message-search writer lock is busy",
        ))
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
