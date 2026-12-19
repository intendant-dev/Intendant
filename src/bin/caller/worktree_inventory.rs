use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const MAX_SESSION_ROOTS: usize = 120;
const MAX_DISCOVERY_DIRS_PER_ROOT: usize = 12_000;
const MAX_REPOS: usize = 256;
const MAX_WORKTREES: usize = 1_000;
const MAX_SIZE_ENTRIES_PER_WORKTREE: usize = 75_000;
const MAX_SIZE_ENTRIES_PER_SCAN: usize = 300_000;
const MAX_STATUS_FILES_PER_INSPECT: usize = 300;
const DISCOVERY_DEPTH: usize = 4;
const STALE_DAYS: i64 = 14;
/// Upper bound on concurrent per-worktree enrichment workers. Each worker
/// runs a couple of short-lived read-only git subprocesses plus a bounded
/// directory walk, so a small pool stops a 100-worktree scan from paying
/// serial subprocess latency without swamping a loaded box.
const ENRICH_WORKERS_CAP: usize = 8;
/// Head-commit-time lookups are batched into one `git log --no-walk` per
/// chunk; chunking keeps the argv comfortably under platform limits.
const HEAD_TIME_BATCH: usize = 512;

#[derive(Debug, Clone, Default)]
pub struct WorktreeSessionHint {
    pub session_id: String,
    pub source: String,
    pub status: String,
    pub project_root: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorktreeScan {
    pub scanned_at: String,
    pub roots: Vec<WorktreeScanRoot>,
    pub summary: WorktreeSummary,
    pub worktrees: Vec<WorktreeEntry>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeScanRoot {
    pub path: PathBuf,
    pub kind: String,
    pub exists: bool,
    pub repo_count: usize,
    pub truncated: bool,
    pub error: Option<String>,
    /// Free/total capacity of the volume holding this root (existing roots
    /// only) — the "can I still write here?" signal next to the worktree
    /// sizes. `None` when the root is missing or the volume query fails.
    #[serde(default)]
    pub volume_free_bytes: Option<u64>,
    #[serde(default)]
    pub volume_total_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorktreeSummary {
    pub worktrees: usize,
    pub repos: usize,
    pub total_bytes: u64,
    pub dirty: usize,
    pub unmerged: usize,
    pub active: usize,
    pub stale: usize,
    pub cleanup_candidates: usize,
    pub truncated_sizes: usize,
    /// Sum of the entries' `reclaimable_bytes`: disk the clean endpoint
    /// could free without removing any checkout.
    #[serde(default)]
    pub reclaimable_bytes: u64,
    /// The tightest volume hosting the scanned worktrees: free/total of
    /// whichever such volume has the least free space (what a full disk
    /// hits first). Worktrees usually share one volume, in which case this
    /// is simply that volume's capacity.
    #[serde(default)]
    pub volume_free_bytes: Option<u64>,
    #[serde(default)]
    pub volume_total_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub repo_root: PathBuf,
    pub repo_name: String,
    pub branch: Option<String>,
    pub branch_ref: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub is_main: bool,
    pub head: Option<String>,
    pub head_short: Option<String>,
    pub head_author_time: Option<String>,
    pub head_age_days: Option<i64>,
    pub last_changed_at: Option<String>,
    pub last_changed_age_days: Option<i64>,
    pub default_branch: Option<String>,
    pub default_ahead: i64,
    pub default_behind: i64,
    pub upstream: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    pub merge_status: String,
    pub merged_targets: Vec<String>,
    pub dirty: bool,
    pub staged: usize,
    pub unstaged: usize,
    pub untracked: usize,
    pub conflicted: usize,
    pub locked: bool,
    pub locked_reason: Option<String>,
    pub git_prunable: bool,
    pub prunable_reason: Option<String>,
    pub size_bytes: u64,
    pub file_count: u64,
    pub dir_count: u64,
    pub size_truncated: bool,
    /// Bytes under the worktree's top-level `target/` when it is a real
    /// directory carrying Cargo's `CACHEDIR.TAG` marker — build output the
    /// clean endpoint can delete without touching sources. 0 otherwise.
    #[serde(default)]
    pub reclaimable_bytes: u64,
    pub active_sessions: usize,
    pub related_session_count: usize,
    pub related_sessions: Vec<RelatedSession>,
    pub labels: Vec<String>,
    pub safe_to_remove: bool,
    pub recommended_action: String,
    pub safety: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelatedSession {
    pub session_id: String,
    pub source: String,
    pub status: String,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRemoveRequest {
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub expected_head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeInspectRequest {
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub expected_head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeCleanRequest {
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub expected_head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeCleanResponse {
    pub ok: bool,
    pub path: PathBuf,
    pub repo_root: PathBuf,
    pub branch: Option<String>,
    /// Bytes actually reclaimed (re-measured on partial deletion).
    pub freed_bytes: u64,
    /// True when some entries survived the delete (Windows file locks,
    /// permissions); the survivors and cause are described in `detail`.
    pub partial: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeInspectResponse {
    pub ok: bool,
    pub entry: WorktreeEntry,
    pub reasons: Vec<WorktreeReviewReason>,
    pub status_files: Vec<WorktreeStatusFile>,
    pub status_truncated: bool,
    pub status_total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeReviewReason {
    pub code: String,
    pub severity: String,
    pub label: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeStatusFile {
    pub path: String,
    pub original_path: Option<String>,
    pub index_status: String,
    pub worktree_status: String,
    pub category: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRemoveResponse {
    pub ok: bool,
    pub path: PathBuf,
    pub repo_root: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub size_bytes: u64,
    pub safety: String,
}

#[derive(Debug, Default)]
struct RawWorktree {
    path: PathBuf,
    head: Option<String>,
    branch_ref: Option<String>,
    detached: bool,
    bare: bool,
    locked: bool,
    locked_reason: Option<String>,
    git_prunable: bool,
    prunable_reason: Option<String>,
}

#[derive(Debug, Default)]
struct StatusInfo {
    branch_head: Option<String>,
    upstream: Option<String>,
    ahead: i64,
    behind: i64,
    staged: usize,
    unstaged: usize,
    untracked: usize,
    conflicted: usize,
}

#[derive(Debug, Default)]
struct WorktreeStatusFiles {
    files: Vec<WorktreeStatusFile>,
    total: usize,
    truncated: bool,
}

#[derive(Debug, Default)]
struct TreeMeasure {
    bytes: u64,
    files: u64,
    dirs: u64,
    /// Bytes attributed to the tree's top-level `target/` dir when it is a
    /// CACHEDIR.TAG-marked Cargo build dir (see `cargo_target_dir`).
    target_bytes: u64,
    latest_mtime: Option<SystemTime>,
    truncated: bool,
}

/// The worktree's top-level `target/` when it is deletable build output: a
/// real directory (never a symlink — deleting through one would reach
/// outside the checkout) carrying the `CACHEDIR.TAG` marker Cargo writes
/// into every target dir it creates. The marker distinguishes Cargo build
/// output from a source directory that merely happens to be named
/// `target/` (e.g. Maven's).
fn cargo_target_dir(worktree_root: &Path) -> Option<PathBuf> {
    let target = worktree_root.join("target");
    let meta = std::fs::symlink_metadata(&target).ok()?;
    if !meta.is_dir() {
        return None;
    }
    if !target.join("CACHEDIR.TAG").is_file() {
        return None;
    }
    Some(target)
}

#[derive(Debug)]
struct SizeBudget {
    remaining_entries: AtomicUsize,
}

impl SizeBudget {
    fn new(remaining_entries: usize) -> Self {
        Self {
            remaining_entries: AtomicUsize::new(remaining_entries),
        }
    }

    fn take_entry(&self) -> bool {
        self.remaining_entries
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1))
            .is_ok()
    }
}

/// Repo-level facts shared by every worktree enrichment in a scan. Repo-wide
/// git questions — the default branch, ref tips, ancestry answers, divergence
/// counts, head commit times — are asked once per repository and memoized
/// here instead of re-spawned per worktree; on a box with 100+ worktrees of
/// one repository that is the difference between ~8 git subprocesses per
/// worktree and ~2.
struct RepoContext {
    /// The repository's main-worktree root: the first entry of
    /// `git worktree list`, which git documents as the main worktree.
    root: PathBuf,
    /// `path_key(root)`, precomputed once per repo.
    root_key: String,
    default_branch: Option<String>,
    cache: Mutex<RepoRefCache>,
}

#[derive(Default)]
struct RepoRefCache {
    /// ref name -> resolved tip (None = the ref does not resolve).
    tips: HashMap<String, Option<String>>,
    /// (head, target ref name) -> `merge-base --is-ancestor` answer.
    ancestry: HashMap<(String, String), bool>,
    /// (head, target ref name) -> ahead/behind counts.
    divergence: HashMap<(String, String), (i64, i64)>,
    /// head sha -> committer time, prefilled by one batched `git log`.
    head_times: HashMap<String, i64>,
}

impl RepoContext {
    fn new(root: PathBuf) -> Self {
        let root_key = path_key(&root);
        let mut ctx = Self {
            root,
            root_key,
            default_branch: None,
            cache: Mutex::new(RepoRefCache::default()),
        };
        ctx.default_branch = default_branch_for_repo(&ctx);
        ctx
    }

    /// Resolve a ref name to its tip commit, memoized (misses included).
    fn tip(&self, name: &str) -> Option<String> {
        if let Ok(cache) = self.cache.lock() {
            if let Some(hit) = cache.tips.get(name) {
                return hit.clone();
            }
        }
        let tip = git_string(&self.root, &["rev-parse", "--verify", "--quiet", name])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Ok(mut cache) = self.cache.lock() {
            cache.tips.insert(name.to_string(), tip.clone());
        }
        tip
    }

    fn ref_exists(&self, name: &str) -> bool {
        self.tip(name).is_some()
    }

    /// Is `head` reachable from `target`? Free when `head` IS the target
    /// tip; otherwise one memoized `merge-base --is-ancestor`.
    fn is_ancestor(&self, head: &str, target: &str) -> bool {
        if self.tip(target).as_deref() == Some(head) {
            return true;
        }
        let key = (head.to_string(), target.to_string());
        if let Ok(cache) = self.cache.lock() {
            if let Some(hit) = cache.ancestry.get(&key) {
                return *hit;
            }
        }
        let result = git_status(&self.root, &["merge-base", "--is-ancestor", head, target]);
        if let Ok(mut cache) = self.cache.lock() {
            cache.ancestry.insert(key, result);
        }
        result
    }

    /// Ahead/behind counts of `head` vs `target`, memoized; (0, 0) without
    /// a rev-list when `head` is exactly the target tip.
    fn divergence(&self, head: &str, target: &str) -> (i64, i64) {
        if self.tip(target).as_deref() == Some(head) {
            return (0, 0);
        }
        let key = (head.to_string(), target.to_string());
        if let Ok(cache) = self.cache.lock() {
            if let Some(hit) = cache.divergence.get(&key) {
                return *hit;
            }
        }
        let counts = git_ahead_behind(&self.root, head, target).unwrap_or((0, 0));
        if let Ok(mut cache) = self.cache.lock() {
            cache.divergence.insert(key, counts);
        }
        counts
    }

    /// Prefill committer times for a repository's worktree heads: one
    /// `git log --no-walk` per [`HEAD_TIME_BATCH`] chunk instead of one
    /// `git log -1` per worktree.
    fn prefill_head_times(&self, heads: &[String]) {
        let mut wanted: Vec<&str> = heads
            .iter()
            .map(String::as_str)
            .filter(|h| !h.is_empty() && !h.bytes().all(|b| b == b'0'))
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        for chunk in wanted.chunks(HEAD_TIME_BATCH) {
            let mut args = vec![
                "log",
                "--no-walk=unsorted",
                "--ignore-missing",
                "--format=%H %ct",
            ];
            args.extend_from_slice(chunk);
            let Ok(output) = git_string(&self.root, &args) else {
                continue;
            };
            let Ok(mut cache) = self.cache.lock() else {
                continue;
            };
            for line in output.lines() {
                if let Some((sha, secs)) = line.split_once(' ') {
                    if let Ok(secs) = secs.trim().parse::<i64>() {
                        cache.head_times.insert(sha.to_string(), secs);
                    }
                }
            }
        }
    }

    fn head_time(&self, head: &str) -> Option<i64> {
        self.cache.lock().ok()?.head_times.get(head).copied()
    }
}

/// Session hints with their path keys canonicalized once per scan: relating
/// N worktrees to H hints costs N+H canonicalizations instead of N*H
/// (the per-pair `path_key` syscalls used to dominate hint matching on
/// session-heavy daemons).
struct HintIndex<'a> {
    entries: Vec<HintEntry<'a>>,
}

struct HintEntry<'a> {
    hint: &'a WorktreeSessionHint,
    cwd_key: Option<String>,
    project_root_key: Option<String>,
}

impl<'a> HintIndex<'a> {
    fn new(hints: &'a [WorktreeSessionHint]) -> Self {
        Self {
            entries: hints
                .iter()
                .map(|hint| HintEntry {
                    hint,
                    cwd_key: hint.cwd.as_deref().map(path_key),
                    project_root_key: hint.project_root.as_deref().map(path_key),
                })
                .collect(),
        }
    }

    /// Sessions related to the worktree at `worktree_key` (a `path_key`):
    /// a session belongs to a worktree when its cwd is inside it or its
    /// project root is exactly it.
    fn related_sessions(&self, worktree_key: &str) -> Vec<RelatedSession> {
        let child_prefix = format!("{worktree_key}/");
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for entry in &self.entries {
            let hint = entry.hint;
            if hint.session_id.is_empty() {
                continue;
            }
            let related = entry
                .cwd_key
                .as_deref()
                .map(|cwd| cwd == worktree_key || cwd.starts_with(&child_prefix))
                .unwrap_or(false)
                || entry.project_root_key.as_deref() == Some(worktree_key);
            if !related || !seen.insert(hint.session_id.clone()) {
                continue;
            }
            out.push(RelatedSession {
                session_id: hint.session_id.clone(),
                source: hint.source.clone(),
                status: hint.status.clone(),
                updated_at: hint.updated_at.clone(),
            });
        }
        out
    }
}

pub fn empty_scan() -> WorktreeScan {
    WorktreeScan {
        scanned_at: String::new(),
        roots: Vec::new(),
        summary: WorktreeSummary::default(),
        worktrees: Vec::new(),
        errors: Vec::new(),
    }
}

/// Poison-tolerant lock: a panic inside one scan request must not wedge
/// every later inventory request behind a poisoned mutex.
fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct ScanCacheState {
    /// The most recent scan JSON; `None` until a scan (or the lazy disk
    /// load) fills it, and again after [`WorktreeScanCache::invalidate`].
    json: Option<String>,
    /// Whether the persisted copy was already consulted — or made moot by
    /// a store/invalidate. Guards the one-time lazy load so a missing or
    /// rejected file is not re-read on every list request, and so an
    /// invalidated cache never resurrects the file it just deleted.
    disk_probed: bool,
    /// Bumped by every store AND every invalidate — the one counter both
    /// interleaving checks read. A gate-waiter that sees it move with
    /// `json` present joined a finished scan; a walk that sees it move
    /// after the walk began was overtaken by an invalidation and must
    /// not store its pre-mutation result (durably overwriting the
    /// invalidation with an inventory that cannot have seen the
    /// mutation).
    version: u64,
}

/// The daemon-wide cache of the most recent worktree inventory scan,
/// shared by the HTTP lane and the dashboard control tunnel.
///
/// Two layers, one mental model — the persisted file is exactly the
/// in-memory value surviving a daemon restart:
/// - memory: the most recent scan JSON, dropped on invalidation;
/// - disk: an atomic mirror (under the state root in production; `None`
///   keeps tests and fixtures memory-only), loaded lazily on the first
///   read of a fresh process. A restarted daemon thus serves the
///   previous scan — honestly stamped by its own `scanned_at` — instead
///   of an empty inventory that forces the dashboard into a blocking
///   full rescan, the shape that timed out every client after a reboot.
///
/// [`Self::scan_or_join`] additionally single-flights the expensive
/// filesystem scan: stacked refresh requests (dashboard retries after a
/// client timeout) run ONE scan and all serve its result, instead of
/// piling concurrent full-disk walks onto an already loaded box.
pub struct WorktreeScanCache {
    mem: Mutex<ScanCacheState>,
    disk_path: Option<PathBuf>,
    /// Serializes actual scans; held across the blocking walk. Lock
    /// order is gate → mem (never the reverse).
    scan_gate: Mutex<()>,
}

impl WorktreeScanCache {
    pub fn new(disk_path: Option<PathBuf>) -> Self {
        WorktreeScanCache {
            mem: Mutex::new(ScanCacheState::default()),
            disk_path,
            scan_gate: Mutex::new(()),
        }
    }

    /// The disk mirror under an explicit state root (the caller — a
    /// transport edge or a test — resolves it; this function must never
    /// touch the ambient environment, per the hermetic-tests seam).
    /// Keyed by the daemon's project-root identity: daemons sharing one
    /// state root (every agent-worktree daemon on a box) must not
    /// overwrite or cross-invalidate each other's persisted scans — the
    /// disk layer mirrors THIS daemon's in-memory cache, so the key is
    /// per daemon flavor, never per machine. Daemons with the SAME
    /// canonical root (or both rootless) deliberately share one file,
    /// last scan wins — their inventories are the same view.
    pub fn default_disk_path(state_root: &Path, project_root: Option<&Path>) -> PathBuf {
        let identity = match project_root {
            Some(root) => {
                let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                let hex = crate::hosted_verify::sha256_hex(&path_identity_bytes(&canonical));
                hex[..16].to_string()
            }
            None => "projectless".to_string(),
        };
        state_root
            .join("cache")
            .join(format!("worktree-scan-{identity}.json"))
    }

    /// The most recent scan JSON, if any — memory first, then the
    /// one-time lazy disk load.
    pub fn read(&self) -> Option<String> {
        let mut state = lock_unpoisoned(&self.mem);
        if state.json.is_some() {
            return state.json.clone();
        }
        if !state.disk_probed {
            state.disk_probed = true;
            if let Some(path) = &self.disk_path {
                if let Some(json) = load_persisted_scan(path) {
                    state.json = Some(json.clone());
                    return Some(json);
                }
            }
        }
        None
    }

    /// Record a completed scan unconditionally: memory, generation, and
    /// the disk mirror. Production scan results reach the cache only
    /// through [`Self::scan_or_join`], which discards a result an
    /// invalidation overtook; this primitive seeds a warm cache in
    /// tests (this crate's transport goldens/parity pins included).
    #[cfg(test)]
    pub fn store(&self, json: String) {
        let mut state = lock_unpoisoned(&self.mem);
        self.store_locked(&mut state, json);
    }

    /// The store tail, under an already-held state lock — the version
    /// check in [`Self::scan_after_gate`] and the write must share one
    /// lock acquisition or an invalidate could slot between them. Disk
    /// IO stays under the lock for the same reason: memory and mirror
    /// must never disagree (readers block only on blocking threads —
    /// the list lanes spawn_blocking around [`Self::read`]).
    /// Best-effort on the file (a full volume must not fail the request
    /// that just scanned successfully).
    fn store_locked(&self, state: &mut ScanCacheState, json: String) {
        state.json = Some(json);
        state.disk_probed = true;
        state.version = state.version.wrapping_add(1);
        if let (Some(path), Some(json)) = (&self.disk_path, &state.json) {
            if let Err(e) = crate::file_watcher::atomic_write(path, json.as_bytes()) {
                eprintln!("[worktrees] could not persist scan cache: {e}");
            }
        }
    }

    /// Drop both layers. Called when an operation changed the inventory
    /// (remove/clean/merge): the cached scan is now wrong about it, and
    /// the persisted mirror must not resurrect it after a restart. Also
    /// moves the version so a scan already walking the disk cannot
    /// store its pre-mutation result over this.
    pub fn invalidate(&self) {
        let mut state = lock_unpoisoned(&self.mem);
        state.json = None;
        state.disk_probed = true;
        state.version = state.version.wrapping_add(1);
        if let Some(path) = &self.disk_path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    // Failing open would resurrect the invalidated scan
                    // at the next boot (Windows AV/indexer holds are the
                    // known way remove fails). Degrade harder: blank the
                    // file — an unparseable mirror reads as "no cache".
                    if let Err(e2) = crate::file_watcher::atomic_write(path, b"") {
                        eprintln!(
                            "[worktrees] could not drop persisted scan cache {} \
                             (remove: {e}; blank: {e2})",
                            path.display()
                        );
                    }
                }
            }
        }
    }

    /// Run `compute` (the full scan) with single-flight semantics: while
    /// one scan runs, further callers block on the gate and then serve
    /// the finished scan's result instead of starting their own walk. A
    /// blocking call — run it on a blocking thread, like the scan itself.
    pub fn scan_or_join(&self, compute: impl FnOnce() -> String) -> String {
        let version_before = lock_unpoisoned(&self.mem).version;
        let _gate = lock_unpoisoned(&self.scan_gate);
        self.scan_after_gate(version_before, compute)
    }

    /// The post-gate tail of [`Self::scan_or_join`], split out so the
    /// join and invalidation interleavings are testable without racing
    /// threads: if a scan completed after `version_before` was sampled
    /// (this caller waited behind it on the gate), serve its result;
    /// otherwise run a fresh scan — recorded only if no invalidation
    /// landed while it walked.
    fn scan_after_gate(&self, version_before: u64, compute: impl FnOnce() -> String) -> String {
        let version_at_walk_start = {
            let state = lock_unpoisoned(&self.mem);
            if state.version != version_before {
                // Something happened while this caller waited on the
                // gate. A present value means the scan it waited behind
                // completed — serve that. Absent means an invalidation
                // landed last — fall through and really rescan.
                if let Some(json) = state.json.clone() {
                    return json;
                }
            }
            // Re-sampled AFTER the gate: an invalidation before this
            // point is prior state the fresh walk supersedes; only one
            // landing DURING the walk may discard it.
            state.version
        };
        let json = compute();
        let mut state = lock_unpoisoned(&self.mem);
        if state.version == version_at_walk_start {
            self.store_locked(&mut state, json.clone());
        }
        // An overtaken result still answers this request — it is the
        // scan the caller asked for, as fresh as when it started — it
        // just must not outlive the mutation in the cache.
        json
    }
}

/// The platform's lossless byte representation of a path, for hashing
/// an identity. `to_string_lossy` would map distinct non-UTF-8 paths
/// (possible on Unix) onto one replacement-charactered string — two
/// such project roots must not deterministically share a cache file.
fn path_identity_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        // WTF-16 code units, little-endian: lossless for unpaired
        // surrogates, which `to_string_lossy` would also collapse.
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// Load a persisted scan, accepting only a file that parses as a stamped
/// [`WorktreeScan`] — a torn write or a schema break degrades to "no
/// cache", never to serving junk.
fn load_persisted_scan(path: &Path) -> Option<String> {
    let bytes = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<WorktreeScan>(&bytes) {
        Ok(scan) if !scan.scanned_at.is_empty() => Some(bytes),
        _ => None,
    }
}

pub fn scan_worktrees(
    home: &Path,
    project_root: Option<&Path>,
    session_hints: &[WorktreeSessionHint],
) -> WorktreeScan {
    scan_worktrees_with_size_budget(home, project_root, session_hints, MAX_SIZE_ENTRIES_PER_SCAN)
}

pub fn inspect_worktree(
    request: WorktreeInspectRequest,
    session_hints: &[WorktreeSessionHint],
) -> Result<WorktreeInspectResponse, String> {
    if !request.repo_root.is_absolute() {
        return Err("repo_root must be an absolute path".to_string());
    }
    if !request.path.is_absolute() {
        return Err("worktree path must be an absolute path".to_string());
    }

    let repo_root = git_repo_root(&request.repo_root).ok_or_else(|| {
        format!(
            "{} is not the root of a Git repository",
            request.repo_root.display()
        )
    })?;
    if !same_path(&repo_root, &request.repo_root) {
        return Err(format!(
            "repo_root resolves to {}; scan again before inspecting",
            repo_root.display()
        ));
    }

    let (listed_root, listed) = list_repo_worktrees(&repo_root)?;
    let raw = listed
        .into_iter()
        .find(|raw| same_path(&raw.path, &request.path))
        .ok_or_else(|| {
            format!(
                "{} is not registered as a worktree for {}",
                request.path.display(),
                repo_root.display()
            )
        })?;

    let repo_ctx = RepoContext::new(listed_root);
    if let Some(head) = raw.head.clone() {
        repo_ctx.prefill_head_times(std::slice::from_ref(&head));
    }
    let size_budget = SizeBudget::new(MAX_SIZE_ENTRIES_PER_WORKTREE);
    let hint_index = HintIndex::new(session_hints);
    let entry = enrich_worktree(raw, &repo_ctx, &hint_index, &size_budget)?;
    let status = worktree_status_files(&entry.path, MAX_STATUS_FILES_PER_INSPECT)?;
    let mut reasons = worktree_review_reasons(&entry);
    if let Some(expected) = request
        .expected_head
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if entry.head.as_deref() != Some(expected) {
            reasons.push(WorktreeReviewReason {
                code: "head-changed".to_string(),
                severity: "warning".to_string(),
                label: "HEAD changed".to_string(),
                detail:
                    "The worktree HEAD changed since the cached scan; scan again before removing."
                        .to_string(),
            });
        }
    }

    Ok(WorktreeInspectResponse {
        ok: true,
        entry,
        reasons,
        status_files: status.files,
        status_truncated: status.truncated,
        status_total: status.total,
    })
}

fn scan_worktrees_with_size_budget(
    home: &Path,
    project_root: Option<&Path>,
    session_hints: &[WorktreeSessionHint],
    max_size_entries: usize,
) -> WorktreeScan {
    let mut roots = default_scan_roots(home, project_root, session_hints);
    let (repo_candidates, mut errors) = discover_repos(&mut roots);
    let size_budget = SizeBudget::new(max_size_entries);

    // Discovery already dedupes candidates by repository identity, but a
    // candidate listing can still fail or race a removal, so the loop keeps
    // a repo-level guard of its own. Worktrees are deduped BEFORE the cap so
    // one repository discovered through many of its checkouts cannot burn
    // the entry budget on duplicates (the old pre-dedupe cap reported a
    // spurious "capped at 1000" on exactly that shape).
    let mut seen_repos: HashSet<String> = HashSet::new();
    let mut seen_worktrees = HashSet::new();
    let mut repo_count = 0usize;
    let mut work: Vec<(RawWorktree, Arc<RepoContext>)> = Vec::new();
    let mut capped = false;
    'candidates: for candidate in repo_candidates.iter().take(MAX_REPOS) {
        let (repo_root, listed) = match list_repo_worktrees(candidate) {
            Ok(listing) => listing,
            Err(e) => {
                errors.push(format!("{}: {}", candidate.display(), e));
                continue;
            }
        };
        if !seen_repos.insert(path_key(&repo_root)) {
            continue;
        }
        repo_count += 1;
        let ctx = Arc::new(RepoContext::new(repo_root));
        let heads: Vec<String> = listed.iter().filter_map(|raw| raw.head.clone()).collect();
        ctx.prefill_head_times(&heads);
        for raw in listed {
            if !seen_worktrees.insert(path_key(&raw.path)) {
                continue;
            }
            work.push((raw, Arc::clone(&ctx)));
            if work.len() >= MAX_WORKTREES {
                capped = true;
                break 'candidates;
            }
        }
    }
    if capped {
        errors.push(format!(
            "worktree scan capped at {} entries; narrow scan roots to see more",
            MAX_WORKTREES
        ));
    }

    let hint_index = HintIndex::new(session_hints);
    let mut worktrees = Vec::new();
    for result in enrich_worktrees(work, &hint_index, &size_budget) {
        match result {
            Ok(entry) => worktrees.push(entry),
            Err(e) => errors.push(e),
        }
    }

    worktrees.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });

    let mut summary = WorktreeSummary {
        worktrees: worktrees.len(),
        repos: repo_count,
        ..WorktreeSummary::default()
    };
    // Headline capacity = the tightest volume actually hosting scanned
    // worktrees. (A roots-based figure would let a session-cwd scan root on
    // an unrelated, nearly-full mount skew the headline red.) Volumes are
    // deduped by device id where Metadata exposes one, else by path prefix
    // (Windows drive letters), so the query runs once per volume, not per
    // worktree.
    let mut seen_volumes: HashSet<String> = HashSet::new();
    for wt in &worktrees {
        let volume_key = std::fs::symlink_metadata(&wt.path)
            .ok()
            .map(|meta| crate::platform::metadata_dev_ino(&meta).0)
            .filter(|dev| *dev != 0)
            .map(|dev| format!("dev:{dev}"))
            .unwrap_or_else(|| {
                wt.path
                    .components()
                    .next()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .unwrap_or_else(|| wt.path.to_string_lossy().into_owned())
            });
        if !seen_volumes.insert(volume_key) {
            continue;
        }
        let Some(volume) = crate::platform::volume_space(&wt.path) else {
            continue;
        };
        if summary
            .volume_free_bytes
            .is_none_or(|current| volume.free_bytes < current)
        {
            summary.volume_free_bytes = Some(volume.free_bytes);
            summary.volume_total_bytes = Some(volume.total_bytes);
        }
    }
    for wt in &worktrees {
        summary.total_bytes = summary.total_bytes.saturating_add(wt.size_bytes);
        summary.reclaimable_bytes = summary
            .reclaimable_bytes
            .saturating_add(wt.reclaimable_bytes);
        if wt.dirty {
            summary.dirty += 1;
        }
        if wt.merge_status == "unmerged" {
            summary.unmerged += 1;
        }
        if wt.active_sessions > 0 {
            summary.active += 1;
        }
        if wt.labels.iter().any(|l| l == "stale") {
            summary.stale += 1;
        }
        if wt.safe_to_remove {
            summary.cleanup_candidates += 1;
        }
        if wt.size_truncated {
            summary.truncated_sizes += 1;
        }
    }

    WorktreeScan {
        scanned_at: chrono::Utc::now().to_rfc3339(),
        roots,
        summary,
        worktrees,
        errors,
    }
}

/// Dashboard cleanup path: remove only the registered checkout after safety
/// checks. The branch ref is intentionally left in place and returned in the
/// response; fission-owned cleanup that also deletes the branch uses
/// `worktree::remove_worktree_and_branch`.
pub fn remove_worktree_if_safe(
    request: WorktreeRemoveRequest,
    session_hints: &[WorktreeSessionHint],
) -> Result<WorktreeRemoveResponse, String> {
    if !request.repo_root.is_absolute() {
        return Err("repo_root must be an absolute path".to_string());
    }
    if !request.path.is_absolute() {
        return Err("worktree path must be an absolute path".to_string());
    }

    let repo_root = git_repo_root(&request.repo_root).ok_or_else(|| {
        format!(
            "{} is not the root of a Git repository",
            request.repo_root.display()
        )
    })?;
    if !same_path(&repo_root, &request.repo_root) {
        return Err(format!(
            "repo_root resolves to {}; scan again before removing",
            repo_root.display()
        ));
    }

    let (listed_root, listed) = list_repo_worktrees(&repo_root)?;
    let raw = listed
        .into_iter()
        .find(|raw| same_path(&raw.path, &request.path))
        .ok_or_else(|| {
            format!(
                "{} is not registered as a worktree for {}",
                request.path.display(),
                repo_root.display()
            )
        })?;

    let repo_ctx = RepoContext::new(listed_root);
    if let Some(head) = raw.head.clone() {
        repo_ctx.prefill_head_times(std::slice::from_ref(&head));
    }
    let size_budget = SizeBudget::new(MAX_SIZE_ENTRIES_PER_WORKTREE);
    let hint_index = HintIndex::new(session_hints);
    let entry = enrich_worktree(raw, &repo_ctx, &hint_index, &size_budget)?;

    if let Some(expected) = request
        .expected_head
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if entry.head.as_deref() != Some(expected) {
            return Err(
                "worktree HEAD changed since the last scan; scan again before removing".to_string(),
            );
        }
    }

    if !entry.safe_to_remove {
        return Err(format!("safety check refused removal: {}", entry.safety));
    }

    let output = Command::new("git")
        .arg("-c")
        .arg("color.ui=false")
        .args(["worktree", "remove"])
        .arg(&entry.path)
        .current_dir(&entry.repo_root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "git worktree remove failed".to_string()
        };
        return Err(detail);
    }

    Ok(WorktreeRemoveResponse {
        ok: true,
        path: entry.path,
        repo_root: entry.repo_root,
        branch: entry.branch,
        head: entry.head,
        size_bytes: entry.size_bytes,
        safety: entry.safety,
    })
}

/// Dashboard reclaim path: delete a worktree's Cargo `target/` directory —
/// keep the checkout, free the build output. Deliberately deletes the
/// measured directory itself rather than spawning `cargo clean`: the
/// daemon's environment may carry `CARGO_TARGET_DIR`, under which
/// `cargo clean` would wipe a shared external build dir instead of this
/// worktree's, so direct deletion is what frees exactly the bytes the
/// inventory advertised.
///
/// Verification mirrors `remove_worktree_if_safe` (registered worktree of
/// the claimed repo, optional HEAD pin), then requires the target dir to be
/// a real, CACHEDIR.TAG-marked Cargo build dir (`cargo_target_dir`).
/// Activity is intentionally NOT a refusal: cleaning under a live build
/// only wastes that build — the frontend warns instead.
pub fn clean_worktree_target_if_safe(
    request: WorktreeCleanRequest,
    session_hints: &[WorktreeSessionHint],
) -> Result<WorktreeCleanResponse, String> {
    if !request.repo_root.is_absolute() {
        return Err("repo_root must be an absolute path".to_string());
    }
    if !request.path.is_absolute() {
        return Err("worktree path must be an absolute path".to_string());
    }

    let repo_root = git_repo_root(&request.repo_root).ok_or_else(|| {
        format!(
            "{} is not the root of a Git repository",
            request.repo_root.display()
        )
    })?;
    if !same_path(&repo_root, &request.repo_root) {
        return Err(format!(
            "repo_root resolves to {}; scan again before cleaning",
            repo_root.display()
        ));
    }

    let (listed_root, listed) = list_repo_worktrees(&repo_root)?;
    let raw = listed
        .into_iter()
        .find(|raw| same_path(&raw.path, &request.path))
        .ok_or_else(|| {
            format!(
                "{} is not registered as a worktree for {}",
                request.path.display(),
                repo_root.display()
            )
        })?;

    let repo_ctx = RepoContext::new(listed_root);
    if let Some(head) = raw.head.clone() {
        repo_ctx.prefill_head_times(std::slice::from_ref(&head));
    }
    let size_budget = SizeBudget::new(MAX_SIZE_ENTRIES_PER_WORKTREE);
    let hint_index = HintIndex::new(session_hints);
    // measure=false: this enrich exists for the HEAD pin below; the only
    // size this endpoint reports is `freed_bytes`, measured target-only.
    let entry = enrich_worktree_with_measure(raw, &repo_ctx, &hint_index, &size_budget, false)?;

    if let Some(expected) = request
        .expected_head
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if entry.head.as_deref() != Some(expected) {
            return Err(
                "worktree HEAD changed since the last scan; scan again before cleaning".to_string(),
            );
        }
    }

    let target = cargo_target_dir(&entry.path).ok_or_else(|| {
        format!(
            "{} has no deletable Cargo target dir (needs a real target/ directory carrying CACHEDIR.TAG)",
            entry.path.display()
        )
    })?;

    let before = measure_tree(&target);
    let delete_error = std::fs::remove_dir_all(&target).err();
    let (freed_bytes, partial, detail) = match delete_error {
        None => (before.bytes, false, None),
        Some(e) => {
            // Windows file locks (a live build, rust-analyzer) abort
            // remove_dir_all partway; report what actually got freed and
            // leave the survivors for a later pass.
            let after = if target.exists() {
                measure_tree(&target)
            } else {
                TreeMeasure::default()
            };
            (
                before.bytes.saturating_sub(after.bytes),
                target.exists(),
                Some(format!("some entries were not deleted: {e}")),
            )
        }
    };

    Ok(WorktreeCleanResponse {
        ok: true,
        path: entry.path,
        repo_root: entry.repo_root,
        branch: entry.branch,
        freed_bytes,
        partial,
        detail,
    })
}

fn default_scan_roots(
    home: &Path,
    project_root: Option<&Path>,
    session_hints: &[WorktreeSessionHint],
) -> Vec<WorktreeScanRoot> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |path: PathBuf, kind: &str| {
        if path.as_os_str().is_empty() {
            return;
        }
        if kind.starts_with("session") && should_skip_session_root(home, &path) {
            return;
        }
        let key = path_key(&path);
        if !seen.insert(key) {
            return;
        }
        let exists = path.exists();
        let volume = if exists {
            crate::platform::volume_space(&path)
        } else {
            None
        };
        roots.push(WorktreeScanRoot {
            path,
            kind: kind.to_string(),
            exists,
            repo_count: 0,
            truncated: false,
            error: None,
            volume_free_bytes: volume.map(|v| v.free_bytes),
            volume_total_bytes: volume.map(|v| v.total_bytes),
        });
    };

    if let Some(root) = project_root {
        add(root.to_path_buf(), "current-project");
    }

    for hint in session_hints.iter().take(MAX_SESSION_ROOTS) {
        if let Some(path) = hint.project_root.as_ref() {
            add(path.clone(), "session-project");
        }
        if let Some(path) = hint.cwd.as_ref() {
            add(path.clone(), "session-cwd");
        }
    }

    add(home.join("projects"), "common-projects");
    add(
        crate::platform::intendant_home_in(home).join("worktrees"),
        "common",
    );
    add(home.join(".codex").join("worktrees"), "common");
    add(home.join(".claude").join("worktrees"), "common");

    roots
}

fn discover_repos(roots: &mut [WorktreeScanRoot]) -> (Vec<PathBuf>, Vec<String>) {
    let mut repos = Vec::new();
    // Candidates are deduped by repository identity (the git common dir),
    // not by checkout toplevel: session cwds routinely point into many
    // worktrees of the same repository, and each duplicate candidate used
    // to cost a full `git worktree list` + default-branch derivation
    // downstream while inflating the reported repo count.
    let mut seen = HashSet::new();
    let mut errors = Vec::new();

    for root in roots {
        if !root.exists {
            continue;
        }
        if let Some((repo, identity)) = git_repo_identity(&root.path) {
            if seen.insert(identity) {
                root.repo_count += 1;
                repos.push(repo);
            }
            continue;
        }
        if !root.path.is_dir() {
            continue;
        }

        let before = repos.len();
        let mut visited = 0usize;
        let mut stack = vec![(root.path.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            visited += 1;
            if visited >= MAX_DISCOVERY_DIRS_PER_ROOT {
                root.truncated = true;
                break;
            }
            if depth > DISCOVERY_DEPTH {
                continue;
            }
            if has_git_marker(&dir) {
                if let Some((repo, identity)) = git_repo_identity(&dir) {
                    if seen.insert(identity) {
                        repos.push(repo);
                    }
                }
                continue;
            }
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) => {
                    if root.error.is_none() {
                        root.error = Some(e.to_string());
                    }
                    continue;
                }
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if should_skip_discovery_dir(&name) {
                    continue;
                }
                if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    stack.push((path, depth + 1));
                }
            }
        }
        root.repo_count += repos.len().saturating_sub(before);
        if root.truncated {
            errors.push(format!(
                "{}: discovery capped at {} directories",
                root.path.display(),
                MAX_DISCOVERY_DIRS_PER_ROOT
            ));
        }
        if repos.len() >= MAX_REPOS {
            errors.push(format!(
                "repository discovery capped at {} repositories",
                MAX_REPOS
            ));
            repos.truncate(MAX_REPOS);
            break;
        }
    }

    (repos, errors)
}

/// Enrich every listed worktree, fanning the per-worktree git subprocesses
/// and bounded directory walks across a small worker pool. Results keep the
/// input order so error output stays deterministic (the caller re-sorts
/// entries for presentation anyway).
fn enrich_worktrees(
    work: Vec<(RawWorktree, Arc<RepoContext>)>,
    hints: &HintIndex<'_>,
    size_budget: &SizeBudget,
) -> Vec<Result<WorktreeEntry, String>> {
    let total = work.len();
    if total == 0 {
        return Vec::new();
    }
    let workers = std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(1)
        .min(ENRICH_WORKERS_CAP)
        .min(total);
    if workers <= 1 {
        return work
            .into_iter()
            .map(|(raw, ctx)| enrich_worktree(raw, &ctx, hints, size_budget))
            .collect();
    }
    let jobs = Mutex::new(work.into_iter().enumerate().collect::<VecDeque<_>>());
    let mut slots: Vec<Option<Result<WorktreeEntry, String>>> = Vec::new();
    slots.resize_with(total, || None);
    let slots = Mutex::new(slots);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let job = jobs.lock().ok().and_then(|mut jobs| jobs.pop_front());
                let Some((index, (raw, ctx))) = job else {
                    break;
                };
                let result = enrich_worktree(raw, &ctx, hints, size_budget);
                if let Ok(mut slots) = slots.lock() {
                    slots[index] = Some(result);
                }
            });
        }
    });
    slots
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Err("worktree enrichment was interrupted".to_string())))
        .collect()
}

fn enrich_worktree(
    raw: RawWorktree,
    repo: &RepoContext,
    hints: &HintIndex<'_>,
    size_budget: &SizeBudget,
) -> Result<WorktreeEntry, String> {
    enrich_worktree_with_measure(raw, repo, hints, size_budget, true)
}

/// `measure: false` skips the whole-tree size walk (up to the 75k-entry
/// budget, `target/` included) and leaves the size/mtime fields at their
/// defaults. Verification-only paths use it: the safety verdict reads
/// status/merge/lock/session state, never sizes — `clean_worktree_target_
/// if_safe` was paying a full worktree walk here and then measuring the
/// same `target/` again for its `before` figure.
fn enrich_worktree_with_measure(
    raw: RawWorktree,
    repo: &RepoContext,
    hints: &HintIndex<'_>,
    size_budget: &SizeBudget,
    measure: bool,
) -> Result<WorktreeEntry, String> {
    let repo_root = repo.root.clone();
    let default_branch = repo.default_branch.clone();
    let status = if raw.path.is_dir() {
        status_info(&raw.path).unwrap_or_default()
    } else {
        StatusInfo::default()
    };
    let branch_ref = raw.branch_ref.clone();
    let branch = branch_ref
        .as_deref()
        .and_then(|r| r.strip_prefix("refs/heads/").or(Some(r)))
        .map(ToString::to_string)
        .or_else(|| status.branch_head.clone().filter(|b| b != "(detached)"));

    let mut target_refs: Vec<String> = Vec::new();
    if let Some(default_branch) = default_branch.as_ref() {
        target_refs.push(default_branch.clone());
    }
    if let Some(upstream) = status.upstream.as_ref() {
        if !target_refs.iter().any(|t| t == upstream) {
            target_refs.push(upstream.clone());
        }
    }

    let worktree_key = path_key(&raw.path);
    let is_main = raw.path == repo_root || worktree_key == repo.root_key;
    let (default_ahead, default_behind) = match (raw.head.as_ref(), default_branch.as_ref()) {
        (Some(head), Some(default_branch)) if repo.ref_exists(default_branch) => {
            repo.divergence(head, default_branch)
        }
        _ => (0, 0),
    };
    let mut merged_targets = Vec::new();
    if let Some(head) = raw.head.as_ref() {
        for target in &target_refs {
            if repo.ref_exists(target) && repo.is_ancestor(head, target) {
                merged_targets.push(target.clone());
            }
        }
    }

    let merge_status = if raw.git_prunable {
        "prunable"
    } else if target_refs.is_empty() || raw.head.is_none() {
        "unknown"
    } else if merged_targets.is_empty() {
        "unmerged"
    } else {
        "merged"
    }
    .to_string();

    let tree = if measure && raw.path.is_dir() && !is_main {
        measure_tree_with_budget(&raw.path, size_budget)
    } else {
        TreeMeasure::default()
    };
    let head_author_secs = if raw.path.is_dir() {
        raw.head.as_deref().and_then(|head| repo.head_time(head))
    } else {
        None
    };
    let now = chrono::Utc::now().timestamp();
    let head_age_days = head_author_secs.map(|secs| seconds_to_days(now.saturating_sub(secs)));
    let head_author_time = head_author_secs.map(epoch_to_rfc3339);
    let last_changed_age_days = tree
        .latest_mtime
        .and_then(system_time_secs)
        .map(|secs| seconds_to_days(now.saturating_sub(secs)));
    let last_changed_at = tree.latest_mtime.map(system_time_to_rfc3339);

    let related = hints.related_sessions(&worktree_key);
    let active_sessions = related
        .iter()
        .filter(|s| is_active_session_status(&s.status))
        .count();
    let dirty =
        status.staged > 0 || status.unstaged > 0 || status.untracked > 0 || status.conflicted > 0;

    let stale = head_age_days
        .or(last_changed_age_days)
        .map(|days| days >= STALE_DAYS)
        .unwrap_or(false);
    let safe_to_remove = !is_main
        && active_sessions == 0
        && !raw.locked
        && !dirty
        && (merge_status == "merged" || raw.git_prunable);

    let mut labels = Vec::new();
    if is_main {
        labels.push("main".to_string());
    }
    if raw.locked {
        labels.push("locked".to_string());
    }
    if active_sessions > 0 {
        labels.push("active".to_string());
    }
    if dirty {
        labels.push("dirty".to_string());
    }
    if status.untracked > 0 {
        labels.push("untracked".to_string());
    }
    if status.conflicted > 0 {
        labels.push("conflicts".to_string());
    }
    if merge_status == "merged" {
        labels.push("merged".to_string());
    } else if merge_status == "unmerged" {
        labels.push("unmerged".to_string());
    } else if merge_status == "unknown" {
        labels.push("unknown-merge".to_string());
    }
    if stale && !is_main && active_sessions == 0 {
        labels.push("stale".to_string());
    }
    if raw.git_prunable {
        labels.push("git-prunable".to_string());
    }
    if safe_to_remove {
        labels.push("cleanup-candidate".to_string());
    }

    let safety = safety_text(
        is_main,
        active_sessions,
        raw.locked,
        raw.locked_reason.as_deref(),
        dirty,
        &merge_status,
        &merged_targets,
        raw.git_prunable,
    );
    let recommended_action = if is_main || active_sessions > 0 || raw.locked {
        "keep"
    } else if safe_to_remove {
        "remove-candidate"
    } else {
        "review"
    }
    .to_string();

    let repo_name = repo_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| repo_root.display().to_string());
    let head_short = raw
        .head
        .as_deref()
        .map(|h| h.chars().take(12).collect::<String>());

    Ok(WorktreeEntry {
        path: raw.path,
        repo_root,
        repo_name,
        branch,
        branch_ref,
        detached: raw.detached,
        bare: raw.bare,
        is_main,
        head: raw.head,
        head_short,
        head_author_time,
        head_age_days,
        last_changed_at,
        last_changed_age_days,
        default_branch,
        default_ahead,
        default_behind,
        upstream: status.upstream,
        ahead: status.ahead,
        behind: status.behind,
        merge_status,
        merged_targets,
        dirty,
        staged: status.staged,
        unstaged: status.unstaged,
        untracked: status.untracked,
        conflicted: status.conflicted,
        locked: raw.locked,
        locked_reason: raw.locked_reason,
        git_prunable: raw.git_prunable,
        prunable_reason: raw.prunable_reason,
        size_bytes: tree.bytes,
        file_count: tree.files,
        dir_count: tree.dirs,
        size_truncated: tree.truncated,
        reclaimable_bytes: tree.target_bytes,
        active_sessions,
        related_session_count: related.len(),
        related_sessions: related.into_iter().take(8).collect(),
        labels,
        safe_to_remove,
        recommended_action,
        safety,
    })
}

#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
fn safety_text(
    is_main: bool,
    active_sessions: usize,
    locked: bool,
    locked_reason: Option<&str>,
    dirty: bool,
    merge_status: &str,
    merged_targets: &[String],
    git_prunable: bool,
) -> String {
    if is_main {
        return "Main worktree for this repository; keep it.".to_string();
    }
    if locked {
        return match locked_reason {
            Some(reason) if !reason.is_empty() => {
                format!("Git marks this worktree locked: {reason}")
            }
            _ => "Git marks this worktree locked.".to_string(),
        };
    }
    if active_sessions > 0 {
        return format!("Linked to {active_sessions} active session(s).");
    }
    if dirty {
        return "Has local changes, untracked files, or conflicts.".to_string();
    }
    if git_prunable {
        return "Git says this worktree metadata is prunable.".to_string();
    }
    if merge_status == "merged" {
        let targets = if merged_targets.is_empty() {
            "a configured target".to_string()
        } else {
            merged_targets.join(", ")
        };
        return format!("Clean and HEAD is reachable from {targets}.");
    }
    if merge_status == "unmerged" {
        return "HEAD is not reachable from the default branch or upstream.".to_string();
    }
    "Merge status is unknown; review manually.".to_string()
}

fn review_reason(
    code: &str,
    severity: &str,
    label: &str,
    detail: impl Into<String>,
) -> WorktreeReviewReason {
    WorktreeReviewReason {
        code: code.to_string(),
        severity: severity.to_string(),
        label: label.to_string(),
        detail: detail.into(),
    }
}

fn worktree_review_reasons(entry: &WorktreeEntry) -> Vec<WorktreeReviewReason> {
    let mut reasons = Vec::new();
    if entry.is_main {
        reasons.push(review_reason(
            "main",
            "keep",
            "Main worktree",
            "This is the repository's main checkout.",
        ));
    }
    if entry.locked {
        reasons.push(review_reason(
            "locked",
            "warning",
            "Locked by Git",
            entry
                .locked_reason
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Git marks this worktree locked."),
        ));
    }
    if entry.active_sessions > 0 {
        reasons.push(review_reason(
            "active-sessions",
            "warning",
            "Active sessions",
            format!(
                "{} active session(s) are linked to this worktree.",
                entry.active_sessions
            ),
        ));
    }
    if entry.conflicted > 0 {
        reasons.push(review_reason(
            "conflicts",
            "danger",
            "Conflicted files",
            format!("{} file(s) have unresolved conflicts.", entry.conflicted),
        ));
    }
    if entry.staged > 0 || entry.unstaged > 0 {
        reasons.push(review_reason(
            "tracked-changes",
            "warning",
            "Tracked changes",
            format!(
                "{} staged and {} unstaged tracked file(s).",
                entry.staged, entry.unstaged
            ),
        ));
    }
    if entry.untracked > 0 {
        reasons.push(review_reason(
            "untracked",
            "warning",
            "Untracked files",
            format!("{} untracked file(s).", entry.untracked),
        ));
    }
    match entry.merge_status.as_str() {
        "unmerged" => reasons.push(review_reason(
            "unmerged",
            "warning",
            "Not merged",
            "HEAD is not reachable from the default branch or upstream.",
        )),
        "unknown" => reasons.push(review_reason(
            "unknown-merge",
            "warning",
            "Unknown merge state",
            "Merge status is unknown; review manually.",
        )),
        "prunable" => reasons.push(review_reason(
            "git-prunable",
            "ok",
            "Prunable metadata",
            entry
                .prunable_reason
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Git says this worktree metadata is prunable."),
        )),
        _ => {}
    }
    if entry.size_truncated {
        reasons.push(review_reason(
            "size-truncated",
            "warning",
            "Large tree",
            "Disk usage scan was capped for this worktree.",
        ));
    }
    if entry.safe_to_remove {
        reasons.push(review_reason(
            "ready",
            "ok",
            "Ready to remove",
            entry.safety.clone(),
        ));
    } else if reasons.is_empty() {
        reasons.push(review_reason(
            "review",
            "warning",
            "Review manually",
            entry.safety.clone(),
        ));
    }
    reasons
}

/// List a repository's worktrees and identify the repo's main root: git
/// documents that the main worktree is listed first. Deriving the root from
/// the listing (instead of a `rev-parse --git-common-dir` per worktree)
/// also attributes prunable entries — whose checkout dir is gone — to their
/// true repository rather than to a parent-directory guess.
fn list_repo_worktrees(dir: &Path) -> Result<(PathBuf, Vec<RawWorktree>), String> {
    let listed = list_git_worktrees(dir)?;
    let root = listed
        .first()
        .map(|raw| raw.path.clone())
        .ok_or_else(|| format!("{}: git listed no worktrees", dir.display()))?;
    Ok((root, listed))
}

fn list_git_worktrees(repo: &Path) -> Result<Vec<RawWorktree>, String> {
    let output = git_string(repo, &["worktree", "list", "--porcelain"])?;
    let mut out = Vec::new();
    let mut cur = RawWorktree::default();
    for line in output.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            if !cur.path.as_os_str().is_empty() {
                out.push(cur);
                cur = RawWorktree::default();
            }
            cur.path = PathBuf::from(path);
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            cur.head = Some(head.to_string());
        } else if let Some(branch_ref) = line.strip_prefix("branch ") {
            cur.branch_ref = Some(branch_ref.to_string());
        } else if line == "detached" {
            cur.detached = true;
        } else if line == "bare" {
            cur.bare = true;
        } else if let Some(reason) = line.strip_prefix("locked") {
            cur.locked = true;
            let reason = reason.trim();
            if !reason.is_empty() {
                cur.locked_reason = Some(reason.to_string());
            }
        } else if let Some(reason) = line.strip_prefix("prunable") {
            cur.git_prunable = true;
            let reason = reason.trim();
            if !reason.is_empty() {
                cur.prunable_reason = Some(reason.to_string());
            }
        } else if line.trim().is_empty() && !cur.path.as_os_str().is_empty() {
            out.push(cur);
            cur = RawWorktree::default();
        }
    }
    if !cur.path.as_os_str().is_empty() {
        out.push(cur);
    }
    Ok(out)
}

fn status_info(path: &Path) -> Result<StatusInfo, String> {
    let output = git_string(
        path,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
        ],
    )?;
    let mut info = StatusInfo::default();
    for line in output.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            info.branch_head = Some(head.to_string());
        } else if let Some(upstream) = line.strip_prefix("# branch.upstream ") {
            info.upstream = Some(upstream.to_string());
        } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
            for part in ab.split_whitespace() {
                if let Some(n) = part.strip_prefix('+') {
                    info.ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = part.strip_prefix('-') {
                    info.behind = n.parse().unwrap_or(0);
                }
            }
        } else if line.starts_with("? ") {
            info.untracked += 1;
        } else if line.starts_with("u ") {
            info.conflicted += 1;
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            let bytes = line.as_bytes();
            if bytes.len() >= 4 {
                if bytes[2] != b'.' {
                    info.staged += 1;
                }
                if bytes[3] != b'.' {
                    info.unstaged += 1;
                }
            }
        }
    }
    Ok(info)
}

fn worktree_status_files(path: &Path, limit: usize) -> Result<WorktreeStatusFiles, String> {
    let output = git_string(
        path,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=normal",
            "--renames",
        ],
    )?;
    let mut out = WorktreeStatusFiles::default();
    for line in output.lines() {
        if line.len() < 3 {
            continue;
        }
        out.total += 1;
        if out.files.len() >= limit {
            out.truncated = true;
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let raw_path = line[3..].to_string();
        let (path, original_path) = split_porcelain_rename_path(raw_path);
        out.files.push(WorktreeStatusFile {
            path,
            original_path,
            index_status: x.to_string(),
            worktree_status: y.to_string(),
            category: status_file_category(x, y).to_string(),
        });
    }
    Ok(out)
}

fn split_porcelain_rename_path(path: String) -> (String, Option<String>) {
    if let Some((old, new)) = path.split_once(" -> ") {
        return (new.to_string(), Some(old.to_string()));
    }
    (path, None)
}

fn status_file_category(index: char, worktree: char) -> &'static str {
    if index == '?' && worktree == '?' {
        return "untracked";
    }
    if is_conflicted_status(index, worktree) {
        return "conflicted";
    }
    let staged = index != ' ' && index != '.' && index != '?' && index != '!';
    let unstaged = worktree != ' ' && worktree != '.' && worktree != '?' && worktree != '!';
    match (staged, unstaged) {
        (true, true) => "staged+unstaged",
        (true, false) => "staged",
        (false, true) => "unstaged",
        (false, false) => "clean",
    }
}

fn is_conflicted_status(index: char, worktree: char) -> bool {
    matches!(
        (index, worktree),
        ('D', 'D') | ('A', 'U') | ('U', 'D') | ('U', 'A') | ('D', 'U') | ('A', 'A')
    ) || index == 'U'
        || worktree == 'U'
}

fn default_branch_for_repo(ctx: &RepoContext) -> Option<String> {
    if let Ok(origin_head) = git_string(
        &ctx.root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        let trimmed = origin_head.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    // `ref_exists` resolves through the repo cache, so the main/master tip
    // probed here is already memoized for the per-worktree divergence and
    // ancestry checks that follow.
    for candidate in ["main", "master"] {
        if ctx.ref_exists(candidate) {
            return Some(candidate.to_string());
        }
    }
    git_string(&ctx.root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn git_repo_root(path: &Path) -> Option<PathBuf> {
    git_string(path, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
}

/// Resolve the checkout toplevel and the repository identity (the git
/// common dir) for a directory, in one subprocess. The identity is stable
/// across every worktree of a repository, which is what repo discovery
/// dedupes on.
fn git_repo_identity(path: &Path) -> Option<(PathBuf, String)> {
    let output = git_string(
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
    )
    .ok()?;
    let mut lines = output.lines();
    let toplevel = PathBuf::from(lines.next()?.trim());
    let common_dir = lines.next()?.trim();
    if toplevel.as_os_str().is_empty() || common_dir.is_empty() {
        return None;
    }
    Some((toplevel, path_key(Path::new(common_dir))))
}

fn git_ahead_behind(repo: &Path, left: &str, right: &str) -> Option<(i64, i64)> {
    let range = format!("{left}...{right}");
    let output = git_string(repo, &["rev-list", "--left-right", "--count", &range]).ok()?;
    let mut parts = output.split_whitespace();
    let ahead = parts.next()?.parse().ok()?;
    let behind = parts.next()?.parse().ok()?;
    Some((ahead, behind))
}

fn git_status(path: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-c")
        .arg("color.ui=false")
        .args(args)
        .current_dir(path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn git_string(path: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-c")
        .arg("color.ui=false")
        .args(args)
        .current_dir(path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(stderr.trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn measure_tree(root: &Path) -> TreeMeasure {
    let budget = SizeBudget::new(MAX_SIZE_ENTRIES_PER_WORKTREE);
    measure_tree_with_budget(root, &budget)
}

fn measure_tree_with_budget(root: &Path, size_budget: &SizeBudget) -> TreeMeasure {
    let mut measure = TreeMeasure::default();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    // Track inodes of multiply-linked files so each is counted once.
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    // Attribute bytes under a CACHEDIR.TAG-marked top-level `target/` as
    // reclaimable build output — same walk, no extra I/O beyond the one
    // marker probe.
    let target_dir = cargo_target_dir(root);
    while let Some(path) = stack.pop() {
        if visited >= MAX_SIZE_ENTRIES_PER_WORKTREE || !size_budget.take_entry() {
            measure.truncated = true;
            break;
        }
        visited += 1;
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if let Ok(modified) = meta.modified() {
            measure.latest_mtime = Some(match measure.latest_mtime {
                Some(prev) if prev > modified => prev,
                _ => modified,
            });
        }
        if meta.is_dir() {
            measure.dirs += 1;
            if path.file_name().and_then(|n| n.to_str()) == Some(".git") {
                continue;
            }
            let entries = match std::fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        } else {
            measure.files += 1;
            // Count actual on-disk allocation (512-byte blocks) and de-duplicate
            // hardlinked files by (dev, ino) so a single inode with N links is
            // counted once — matching `du` and reflecting the space actually
            // reclaimed by deleting the worktree. `meta.len()` (apparent size)
            // over-counts both sparse files and hardlink-dense trees like Cargo
            // `target/` dirs (e.g. a 5.6 GiB worktree reported as 9+ GiB).
            if crate::platform::metadata_is_multiply_linked(&meta)
                && !seen_inodes.insert(crate::platform::metadata_dev_ino(&meta))
            {
                continue;
            }
            let file_bytes = crate::platform::metadata_on_disk_bytes(&meta);
            measure.bytes = measure.bytes.saturating_add(file_bytes);
            if target_dir
                .as_deref()
                .is_some_and(|target| path.starts_with(target))
            {
                measure.target_bytes = measure.target_bytes.saturating_add(file_bytes);
            }
        }
    }
    measure
}

fn has_git_marker(dir: &Path) -> bool {
    dir.join(".git").exists()
}

fn should_skip_discovery_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | ".cache"
            | ".cargo"
            | ".rustup"
            | ".worktrees"
            | ".Trash"
            | "Library"
            | "Applications"
            | "Downloads"
    )
}

fn should_skip_session_root(home: &Path, path: &Path) -> bool {
    if same_path(path, home) {
        return true;
    }
    if path.parent().is_none() {
        return true;
    }
    let s = path.to_string_lossy();
    if matches!(s.as_ref(), "/tmp" | "/private/tmp" | "/var/tmp" | "/") {
        return true;
    }
    s.starts_with("/private/var/folders/") || s.starts_with("/var/folders/")
}

fn is_active_session_status(status: &str) -> bool {
    matches!(status, "running" | "in_progress" | "thinking")
}

fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

fn path_key(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .trim_end_matches('/')
        .to_string()
}

fn system_time_secs(time: SystemTime) -> Option<i64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn system_time_to_rfc3339(time: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Utc> = time.into();
    dt.to_rfc3339()
}

fn epoch_to_rfc3339(secs: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default()
}

fn seconds_to_days(secs: i64) -> i64 {
    (secs / 86_400).max(0)
}

// ── Serve-time worktree git state ──────────────────────────────────────
// The session envelope's stranded-work axis (dirty / unpushed / ahead),
// probed from the daemon's own worktree knowledge on the session list's
// serving path. A full `scan_worktrees` is subprocess-heavy and
// on-demand only, so this seam keeps its own bounded memo: the
// non-blocking read serves the last-known snapshot (or an honest
// "unknown"), and a stale entry re-probes on a detached background
// thread — never on the serving thread. Facts only; the closable fold
// lives with the claim's other inputs (grid envelope + the SPA).

/// How current a memoized worktree state may be before a serve kicks a
/// background re-probe. Prompt-line cadence: ~2 status probes per minute
/// per distinct live worktree, only while something serves the list.
const WORKTREE_STATE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
/// A refresh marked in-flight longer than this is presumed lost (a hung
/// git, a killed thread) and may be re-spawned.
const WORKTREE_STATE_REFRESH_STUCK: std::time::Duration = std::time::Duration::from_secs(120);
/// Clear-on-full corruption backstop, comfortably above the distinct
/// checkout paths a session list can name (`MAX_WORKTREES` per scan).
const WORKTREE_STATE_MEMO_LIMIT: usize = 4_096;

/// The honest four-way behind one checkout path: `Clean`/`Dirty` are
/// probed facts, `Missing` means the path is gone, `Unknown` means no
/// probe has answered (yet, or git failed there). Never guess clean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorktreeStateKind {
    Clean,
    Dirty,
    Missing,
    Unknown,
}

impl WorktreeStateKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            WorktreeStateKind::Clean => "clean",
            WorktreeStateKind::Dirty => "dirty",
            WorktreeStateKind::Missing => "missing",
            WorktreeStateKind::Unknown => "unknown",
        }
    }
}

/// One worktree's git state as last probed. `dirty`/`unpushed`/`ahead`
/// are meaningful only when `kind` is `Clean`/`Dirty` — consumers serve
/// state-only for `Missing`/`Unknown`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WorktreeGitState {
    pub(crate) kind: WorktreeStateKind,
    /// Any uncommitted working-tree change: staged, unstaged, untracked,
    /// or conflicted.
    pub(crate) dirty: bool,
    /// `HEAD` is reachable from NO remote ref — commits that exist only
    /// in this checkout (subsumes ahead-of-upstream and never-pushed
    /// branches alike; a remoteless repository reads unpushed, which is
    /// the truth of it).
    pub(crate) unpushed: bool,
    /// Commits ahead of the configured upstream (0 without one).
    pub(crate) ahead: i64,
    pub(crate) branch: Option<String>,
    /// Wall-clock instant of the probe that produced this snapshot.
    pub(crate) checked_ms: u64,
}

impl WorktreeGitState {
    fn factless(kind: WorktreeStateKind, checked_ms: u64) -> Self {
        Self {
            kind,
            dirty: false,
            unpushed: false,
            ahead: 0,
            branch: None,
            checked_ms,
        }
    }
}

struct WorktreeStateMemoEntry {
    snapshot: WorktreeGitState,
    checked: std::time::Instant,
    refreshing_since: Option<std::time::Instant>,
}

fn worktree_state_memo() -> &'static Mutex<HashMap<PathBuf, WorktreeStateMemoEntry>> {
    static MEMO: std::sync::OnceLock<Mutex<HashMap<PathBuf, WorktreeStateMemoEntry>>> =
        std::sync::OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Probe one checkout now, on the calling thread: one `git status
/// --porcelain=v2 --branch` plus one bounded `rev-list` for the
/// unpushed bit. Failures degrade to `Unknown`, a gone path to
/// `Missing` — never a guessed clean.
fn probe_worktree_git_state(path: &Path) -> WorktreeGitState {
    let checked_ms = wall_clock_ms();
    if !path.is_dir() {
        return WorktreeGitState::factless(WorktreeStateKind::Missing, checked_ms);
    }
    let Ok(info) = status_info(path) else {
        return WorktreeGitState::factless(WorktreeStateKind::Unknown, checked_ms);
    };
    let dirty = info.staged + info.unstaged + info.untracked + info.conflicted > 0;
    // Errors (unborn HEAD, exotic states) read as not-unpushed: `dirty`
    // already carries the evidence for a tree with no commits yet.
    let unpushed = git_string(path, &["rev-list", "-1", "HEAD", "--not", "--remotes"])
        .map(|out| !out.trim().is_empty())
        .unwrap_or(false);
    WorktreeGitState {
        kind: if dirty {
            WorktreeStateKind::Dirty
        } else {
            WorktreeStateKind::Clean
        },
        dirty,
        unpushed,
        ahead: info.ahead.max(0),
        branch: info
            .branch_head
            .filter(|head| !head.is_empty() && head != "(detached)"),
        checked_ms,
    }
}

/// Blocking probe + memo fill: the deterministic lane for tests (the
/// serving path never blocks — it goes through the cached read below).
#[cfg(test)]
pub(crate) fn probe_and_memoize_worktree_git_state(path: &Path) -> WorktreeGitState {
    let snapshot = probe_worktree_git_state(path);
    if let Ok(mut memo) = worktree_state_memo().lock() {
        if memo.len() >= WORKTREE_STATE_MEMO_LIMIT && !memo.contains_key(path) {
            memo.clear();
        }
        memo.insert(
            path.to_path_buf(),
            WorktreeStateMemoEntry {
                snapshot: snapshot.clone(),
                checked: std::time::Instant::now(),
                refreshing_since: None,
            },
        );
    }
    snapshot
}

/// Non-blocking read for the serving path: returns the last-known
/// snapshot immediately (stale included — `checked_ms` says how stale);
/// a stale or absent entry kicks ONE background re-probe (single-flight
/// per path) whose answer the next serve picks up. A gone path answers
/// `Missing` synchronously — one stat, no subprocess. First sight of a
/// live path answers an honest `Unknown` while the probe runs.
pub(crate) fn cached_worktree_git_state(path: &Path) -> WorktreeGitState {
    if !path.is_dir() {
        return WorktreeGitState::factless(WorktreeStateKind::Missing, wall_clock_ms());
    }
    let mut snapshot = WorktreeGitState::factless(WorktreeStateKind::Unknown, wall_clock_ms());
    let mut spawn = false;
    if let Ok(mut memo) = worktree_state_memo().lock() {
        match memo.get_mut(path) {
            Some(entry) => {
                let refresh_lost = entry
                    .refreshing_since
                    .is_some_and(|since| since.elapsed() >= WORKTREE_STATE_REFRESH_STUCK);
                if (entry.refreshing_since.is_none() || refresh_lost)
                    && entry.checked.elapsed() >= WORKTREE_STATE_TTL
                {
                    entry.refreshing_since = Some(std::time::Instant::now());
                    spawn = true;
                }
                snapshot = entry.snapshot.clone();
            }
            None => {
                if memo.len() >= WORKTREE_STATE_MEMO_LIMIT {
                    memo.clear();
                }
                memo.insert(
                    path.to_path_buf(),
                    WorktreeStateMemoEntry {
                        snapshot: snapshot.clone(),
                        checked: std::time::Instant::now(),
                        refreshing_since: Some(std::time::Instant::now()),
                    },
                );
                spawn = true;
            }
        }
    }
    if spawn {
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            let probed = probe_worktree_git_state(&path);
            if let Ok(mut memo) = worktree_state_memo().lock() {
                memo.insert(
                    path,
                    WorktreeStateMemoEntry {
                        snapshot: probed,
                        checked: std::time::Instant::now(),
                        refreshing_since: None,
                    },
                );
            }
        });
    }
    snapshot
}
