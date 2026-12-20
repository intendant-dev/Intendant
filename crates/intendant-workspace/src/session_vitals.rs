//! Per-session vitals producers — the operator-statusline port.
//!
//! Two producers write through a shared hub that merges sections and
//! emits `AppEvent::SessionVitals` on change (frontends render chips from
//! the latest value; the session log replays it on reconnect):
//!
//! - **Git segment**: fetch-free probes of a session's working directory —
//!   branch, dirty count, ahead/behind vs `origin/<primary>` (local
//!   fallback), a merge-parity preview via in-memory
//!   `git merge-tree --write-tree` (git ≥ 2.38, cached by SHA pair), and
//!   unpushed counts for the current and primary branches. Periodic for
//!   live targets; boot-restored targets get one paint and then wait for
//!   live evidence (see [`TargetOrigin`]). Each target follows the session's write
//!   activity: when `AppEvent::SessionFileActivity` paths resolve inside a
//!   different git checkout than the registered root (e.g. a worktree the
//!   session entered by absolute path without registering it), the probe
//!   target switches to that checkout — most-recent-wins with mild
//!   hysteresis, registered root kept as the fallback identity.
//! - **Cache segment**: a bus listener over `AppEvent::UsageSnapshot` —
//!   every backend's usage rail converges there (external drains, the
//!   native derivation in `usage_rail.rs`), so one listener covers Claude
//!   Code, Codex, and native sessions uniformly. Computes the latest
//!   request's cache-hit receipt and carries the TTL anchor; the countdown
//!   itself derives client-side from `last_activity_epoch + ttl_seconds`
//!   (no per-second events).
//! - **Activity segment**: the same listener folds
//!   `AppEvent::SessionActivity` — each backend's wire-fact activity
//!   machine (`session_activity.rs`) publishes through its drain (or the
//!   native loop directly), and this one consumer covers them all.
//!   Epochs + raw state ride the wire; elapsed/stall derivation ticks
//!   client-side.
//! - **Limits segment**: rate-limit windows arrive both attached to usage
//!   snapshots and as dedicated `AppEvent::SessionRateLimits` reports
//!   (the carrier for the cases with no usage to ride — a rejected turn,
//!   a between-turns warning). Provider windows are ACCOUNT-scoped truth,
//!   not per-session: a subscription's 5h/7d window state is announced
//!   only to sessions that happen to make a model call, so per-session
//!   tracking left every other live session's chip claiming a stale
//!   "allowed" through a warned span (observed live 2026-07-19). The hub
//!   therefore keeps one window store per subscription backend source
//!   ("claude-code", "codex", with credential-era attribution), folds
//!   every report into it freshest-first (per
//!   label, by `observed_at_epoch`), and mirrors the merged account view
//!   into every session of that source — including sessions that start
//!   after the report. Claude Code running with API-key billing and
//!   native sessions keep per-session windows: subscription quotas do not
//!   describe their API authority, whose key may differ per session.
//!
//! The producers arrive keyed by different members of an external
//! session's identity group (git = wrapper/log id, usage = backend-native
//! id), so the hub folds `SessionIdentity` linkages and canonicalizes
//! every write — one entry, and one complete emitted snapshot, per
//! logical session.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::dto::RecoveredSessionFacts;
use crate::event::{AppEvent, EventBus};
use crate::frontend::ModelUsageSnapshot;
use crate::project::ClaudeAuthMode;
use crate::types::{
    SessionCacheVitals, SessionConfigVitals, SessionGitVitals, SessionLimitWindow, SessionVitals,
};

/// Probe cadence. Each tick is a couple of subprocess ref reads per
/// distinct checkout; emission only happens when the probed state changes.
const PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Hard ceiling on any single git subprocess. Probes are local ref reads
/// that normally finish in milliseconds; a hung git (checkout on a dead
/// network filesystem, a wedged lock) must fail its probe — feeding the
/// existing `demote_locus` fallback — instead of freezing the sequential
/// producer loop, and with it every session's git chip, forever.
/// `pub(crate)`: the coordination radar's observed-dirty scans run under
/// the same ceiling.
pub const GIT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run one git subprocess under the anti-wedge guards: `kill_on_drop` so
/// a timed-out child is reaped instead of orphaned, and `timeout` so no
/// single invocation can stall the producer loop. `None` on spawn failure
/// or timeout — callers treat both like the command failing.
/// `pub(crate)`: shared with the coordination radar (same guards, same
/// reasons — its detection tick must survive a wedged checkout).
pub async fn run_git(
    program: &std::ffi::OsStr,
    timeout: std::time::Duration,
    cwd: &Path,
    args: &[&str],
) -> Option<std::process::Output> {
    let output = tokio::process::Command::new(program)
        .arg("-C")
        .arg(cwd)
        .args(args)
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(timeout, output).await.ok()?.ok()
}

/// Modern `git merge-tree --write-tree` needs git ≥ 2.38; probed once per
/// process. Older git silently skips the merge-parity preview.
fn merge_tree_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .ok()
            .map(|out| git_version_at_least(&String::from_utf8_lossy(&out.stdout), 2, 38))
            .unwrap_or(false)
    })
}

fn git_version_at_least(version_line: &str, want_major: u32, want_minor: u32) -> bool {
    let mut parts = version_line
        .split_whitespace()
        .find(|token| token.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or("")
        .split('.');
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    major > want_major || (major == want_major && minor >= want_minor)
}

/// Loose bound on the prober's per-path/per-checkout caches: entries are
/// tiny, the live target set is small, and a full clear simply re-resolves
/// on the next tick — cheap insurance against daemon-lifetime growth.
const PROBER_CACHE_CAP: usize = 256;

/// The one `git status` invocation every dirty-state surface runs: the
/// vitals prober (async, per-tick), the Changes tab's working-tree
/// lane (sync, per request), and the coordination radar's observed
/// working sets spawn exactly these arguments and feed the output to
/// [`parse_status_v2`], so "what counts as dirty" — the chip's count,
/// the tab's file list, and the radar's overlap domain — is a single
/// definition.
pub const GIT_STATUS_ARGS: [&str; 4] = [
    "--no-optional-locks",
    "status",
    "--porcelain=v2",
    "--branch",
];

/// How one working-tree entry differs from HEAD, collapsed to the
/// Changes-tab kind vocabulary (created / modified / deleted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitStatusEntryKind {
    Created,
    Modified,
    Deleted,
}

/// One non-header line of `git status --porcelain=v2` — the per-file
/// truth behind the `dirty_files` count. The count IS `entries.len()`,
/// so a consumer listing these can never disagree with a consumer
/// counting them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusEntry {
    /// Path relative to the checkout toplevel (the rename *target* for
    /// rename entries — one line per rename, matching the count). Git's
    /// C-style quoting is undone; an untracked directory keeps its
    /// trailing `/` (git spends one line on the whole directory).
    pub path: String,
    pub kind: GitStatusEntryKind,
}

/// Facts one `git status --porcelain=v2 --branch` run yields — the
/// collapsed replacement for the old separate branch / dirty-count /
/// upstream-verify / unpushed-count subprocess chain.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StatusFacts {
    /// `branch.head`, mapped to the spellings the old
    /// `rev-parse --abbrev-ref HEAD` emitted: `HEAD` when detached, empty
    /// on an unborn branch (where the old probe failed).
    pub branch: String,
    /// `branch.oid`: HEAD's sha — the merge-parity cache key's HEAD side.
    /// `None` on an unborn branch (`(initial)`).
    head_oid: Option<String>,
    /// `branch.ab` as (ahead, behind) vs the upstream. Git prints the line
    /// only when the upstream ref actually resolves — exactly the old
    /// `@{upstream}` verify condition — and the ahead column IS the
    /// unpushed count, so `None` here means "no upstream to check".
    upstream_ab: Option<(u32, u32)>,
    /// Non-header entry lines: changed + unmerged + untracked. One entry
    /// per path, matching porcelain v1's line count (renames included —
    /// both formats spend one line per rename).
    pub entries: Vec<GitStatusEntry>,
}

impl StatusFacts {
    /// The vitals dirty count, derived from the entry list — the chip's
    /// number and the Changes tab's row count are the same length.
    pub fn dirty_files(&self) -> u32 {
        self.entries.len() as u32
    }
}

/// Undo git's C-style path quoting (`core.quotePath` wraps paths with
/// special or non-ASCII bytes in `"…"` with backslash escapes). Unquoted
/// paths pass through untouched; a malformed quoted path falls back to
/// the raw spelling rather than dropping the entry.
pub fn unquote_git_path(raw: &str) -> String {
    let inner = match raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) => inner,
        None => return raw.to_string(),
    };
    let mut bytes: Vec<u8> = Vec::with_capacity(inner.len());
    let mut chars = inner.bytes().peekable();
    while let Some(b) = chars.next() {
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        match chars.next() {
            Some(b'n') => bytes.push(b'\n'),
            Some(b't') => bytes.push(b'\t'),
            Some(b'r') => bytes.push(b'\r'),
            Some(b'\\') => bytes.push(b'\\'),
            Some(b'"') => bytes.push(b'"'),
            Some(d @ b'0'..=b'7') => {
                // Up to three octal digits encode one raw byte.
                let mut value = (d - b'0') as u32;
                for _ in 0..2 {
                    match chars.peek() {
                        Some(d @ b'0'..=b'7') => {
                            value = value * 8 + (*d - b'0') as u32;
                            chars.next();
                        }
                        _ => break,
                    }
                }
                bytes.push(value as u8);
            }
            Some(other) => bytes.push(other),
            None => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Kind for a tracked entry's two-letter `XY` state field. Deletion on
/// either side wins (the file is gone from the working tree or staged
/// away); a pure addition is a creation; everything else — including
/// renames and unmerged conflict states — reads as modified.
fn status_xy_kind(xy: &str) -> GitStatusEntryKind {
    if xy.contains('D') {
        GitStatusEntryKind::Deleted
    } else if xy.contains('A') {
        GitStatusEntryKind::Created
    } else {
        GitStatusEntryKind::Modified
    }
}

/// One porcelain-v2 entry line → its path + kind. Field counts per line
/// type come from the format spec: ordinary `1` lines carry 8 fields
/// before the path, rename `2` lines 9 (path `\t` origPath — the target
/// leads), unmerged `u` lines 10, and `?`/`!` prefix the bare path.
fn parse_status_entry(line: &str) -> Option<GitStatusEntry> {
    let (path, kind) = if let Some(rest) = line.strip_prefix("? ") {
        (rest.to_string(), GitStatusEntryKind::Created)
    } else if let Some(rest) = line.strip_prefix("! ") {
        (rest.to_string(), GitStatusEntryKind::Modified)
    } else if line.starts_with("1 ") {
        let path = line.splitn(9, ' ').nth(8)?;
        let xy = line.split(' ').nth(1).unwrap_or("");
        (path.to_string(), status_xy_kind(xy))
    } else if line.starts_with("2 ") {
        let pair = line.splitn(10, ' ').nth(9)?;
        let target = pair.split('\t').next().unwrap_or(pair);
        let xy = line.split(' ').nth(1).unwrap_or("");
        (target.to_string(), status_xy_kind(xy))
    } else if line.starts_with("u ") {
        let path = line.splitn(11, ' ').nth(10)?;
        (path.to_string(), GitStatusEntryKind::Modified)
    } else {
        // Unknown non-header line: count it (the old counter did), shown
        // as a modification.
        (line.to_string(), GitStatusEntryKind::Modified)
    };
    Some(GitStatusEntry {
        path: unquote_git_path(&path),
        kind,
    })
}

pub fn parse_status_v2(output: &str) -> StatusFacts {
    let mut facts = StatusFacts::default();
    let mut unborn = false;
    for line in output.lines() {
        if let Some(header) = line.strip_prefix("# ") {
            if let Some(head) = header.strip_prefix("branch.head ") {
                facts.branch = match head.trim() {
                    "(detached)" => "HEAD".to_string(),
                    name => name.to_string(),
                };
            } else if let Some(oid) = header.strip_prefix("branch.oid ") {
                match oid.trim() {
                    "(initial)" => unborn = true,
                    oid => facts.head_oid = Some(oid.to_string()),
                }
            } else if let Some(ab) = header.strip_prefix("branch.ab ") {
                facts.upstream_ab = parse_status_ab(ab);
            }
        } else if !line.trim().is_empty() {
            if let Some(entry) = parse_status_entry(line) {
                facts.entries.push(entry);
            }
        }
    }
    if unborn {
        // Parity with the old chain: `rev-parse --abbrev-ref HEAD` fails
        // on an unborn branch, so the emitted branch was empty.
        facts.branch = String::new();
    }
    facts
}

/// Synchronous working-tree status for `root` — the Changes tab's
/// working-tree lane runs this on blocking paths (HTTP handler thread,
/// tunnel `spawn_blocking`). Same arguments, same parser as the async
/// vitals probe, so both surfaces state the same dirty set. `None` when
/// `root` is not a git checkout or git itself fails.
pub fn git_working_tree_status(root: &Path) -> Option<StatusFacts> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(GIT_STATUS_ARGS)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(parse_status_v2(&String::from_utf8_lossy(&output.stdout)))
}

/// `branch.ab` payload: `+<ahead> -<behind>`.
fn parse_status_ab(ab: &str) -> Option<(u32, u32)> {
    let mut cols = ab.split_whitespace();
    let ahead = cols.next()?.strip_prefix('+')?.parse().ok()?;
    let behind = cols.next()?.strip_prefix('-')?.parse().ok()?;
    Some((ahead, behind))
}

/// Git prober. One collapsed status + rev-list chain per checkout per
/// tick, plus three caches that keep the steady state at two subprocesses
/// where the old chain ran a dozen:
///
/// - per-(HEAD, primary) merge-parity verdicts — the expensive in-memory
///   merge only reruns when either side moves;
/// - registered path → checkout toplevel — resolved once per distinct
///   path, and the per-tick dedup key, so same-checkout targets share one
///   probe;
/// - checkout → primary branch discovery — rediscovered only when the
///   cached primary ref stops resolving.
pub struct GitVitalsProber {
    merge_cache: HashMap<(String, String), String>,
    /// Registered path → its checkout's toplevel (`--show-toplevel`).
    /// Dropped when the checkout stops probing so a deleted or replaced
    /// checkout re-resolves instead of pinning stale state.
    toplevel_cache: HashMap<PathBuf, PathBuf>,
    /// Checkout toplevel → (primary branch, resolved comparison ref).
    /// Invalidated by a failed ahead/behind rev-list (see
    /// [`Self::probe_checkout`]); never caches a negative — a repo with no
    /// discoverable primary re-runs discovery each tick, as the old
    /// per-tick chain did.
    primary_cache: HashMap<PathBuf, (String, String)>,
    /// Program spawned for every probe — `git` in production; tests inject
    /// a stub to prove the timeout guard without a hung real git.
    git_program: std::ffi::OsString,
    /// Per-subprocess ceiling ([`GIT_PROBE_TIMEOUT`]); tests shrink it.
    probe_timeout: std::time::Duration,
    /// Checkout probes actually run — the tick-dedup observability seam
    /// (same-checkout targets must share one probe per tick).
    checkout_probes: u64,
}

impl Default for GitVitalsProber {
    fn default() -> Self {
        Self {
            merge_cache: HashMap::new(),
            toplevel_cache: HashMap::new(),
            primary_cache: HashMap::new(),
            git_program: "git".into(),
            probe_timeout: GIT_PROBE_TIMEOUT,
            checkout_probes: 0,
        }
    }
}

impl GitVitalsProber {
    async fn git(&self, cwd: &Path, args: &[&str]) -> Option<String> {
        let output = run_git(&self.git_program, self.probe_timeout, cwd, args).await?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    async fn git_count(&self, cwd: &Path, range: &str) -> Option<u32> {
        self.git(cwd, &["rev-list", "--count", range])
            .await?
            .parse()
            .ok()
    }

    /// Canonical probe key for `cwd`: its checkout's toplevel, resolved
    /// once per distinct registered path and cached. Distinct paths inside
    /// one checkout (the root and a subdirectory) share a toplevel — and
    /// therefore one probe per tick — while linked worktrees have their
    /// own toplevels and correctly keep their own probes. `None` when
    /// `cwd` is not inside a working tree.
    async fn toplevel_for(&mut self, cwd: &Path) -> Option<PathBuf> {
        if let Some(toplevel) = self.toplevel_cache.get(cwd) {
            return Some(toplevel.clone());
        }
        let toplevel = PathBuf::from(self.git(cwd, &["rev-parse", "--show-toplevel"]).await?);
        if self.toplevel_cache.len() > PROBER_CACHE_CAP {
            self.toplevel_cache.clear();
        }
        self.toplevel_cache
            .insert(cwd.to_path_buf(), toplevel.clone());
        Some(toplevel)
    }

    /// Probe one cwd to the vitals shape alone — the prober contract's
    /// test seam (production flows through [`Self::probe_resolved`],
    /// which additionally yields the ledger harvest).
    #[cfg(test)]
    pub async fn probe(&mut self, cwd: &Path) -> Option<SessionGitVitals> {
        self.probe_resolved(cwd).await.map(|(_, vitals, _)| vitals)
    }

    /// Like [`Self::probe`], but also yields the checkout toplevel and
    /// the dirty entry paths the status run saw — the per-tick harvest
    /// the producer publishes as the [`GitStatusLedger`], so
    /// same-cadence consumers (the coordination radar's observed
    /// working sets) ride the SAME status invocation as the chip
    /// instead of spawning their own.
    async fn probe_resolved(
        &mut self,
        cwd: &Path,
    ) -> Option<(PathBuf, SessionGitVitals, BTreeSet<String>)> {
        let toplevel = self.toplevel_for(cwd).await?;
        let probed = self.probe_checkout(&toplevel).await;
        if probed.is_none() {
            // The checkout stopped probing (worktree deleted, repo gone,
            // git wedged): drop the cached resolutions so the next attempt
            // rediscovers from scratch instead of pinning stale state.
            self.toplevel_cache.remove(cwd);
            self.primary_cache.remove(&toplevel);
        }
        probed.map(|(vitals, paths)| (toplevel, vitals, paths))
    }

    async fn probe_checkout(
        &mut self,
        toplevel: &Path,
    ) -> Option<(SessionGitVitals, BTreeSet<String>)> {
        self.checkout_probes += 1;
        let status = self.git(toplevel, &GIT_STATUS_ARGS).await?;
        let facts = parse_status_v2(&status);
        let unpushed = facts.upstream_ab.map(|(ahead, _)| ahead);

        let mut ahead = 0;
        let mut behind = 0;
        let mut primary_ref = String::new();
        let mut merge_parity = String::new();
        let mut primary_unpushed = None;
        if let Some((primary_branch, resolved_ref)) = self.primary_for(toplevel).await {
            match self.ahead_behind(toplevel, &resolved_ref).await {
                Some((a, b)) => {
                    ahead = a;
                    behind = b;
                    primary_ref = resolved_ref;

                    merge_parity = if (ahead > 0) != (behind > 0) {
                        // Fast-forward in one direction: trivially clean.
                        "clean".to_string()
                    } else if ahead > 0 && behind > 0 && merge_tree_supported() {
                        match facts.head_oid.as_deref() {
                            Some(head_oid) => self
                                .merge_parity(toplevel, &primary_ref, head_oid)
                                .await
                                .unwrap_or_default(),
                            None => String::new(),
                        }
                    } else {
                        String::new()
                    };

                    if facts.branch != primary_branch {
                        // No `rev-parse --verify` gate on `@{upstream}`
                        // first: the `rev-list --count` fails to `None`
                        // identically when the upstream doesn't resolve, so
                        // the verify subprocess added no information.
                        let primary_upstream = format!("{primary_branch}@{{upstream}}");
                        primary_unpushed = self
                            .git_count(toplevel, &format!("{primary_upstream}..{primary_branch}"))
                            .await;
                    }
                }
                // The cached primary stopped resolving (remote-tracking
                // ref pruned, branch deleted): drop the cache entry so the
                // next tick rediscovers, and state NO primary-relative
                // claims this tick — `primary_ref` stays empty, so the
                // frontend shows its quiet "no primary to compare with"
                // state. The old degrade-to-0/0 read as an affirmative
                // "in sync with the primary", which a failed probe must
                // never claim (fail open, not fail affirming).
                None => {
                    self.primary_cache.remove(toplevel);
                }
            }
        }

        let dirty_paths: BTreeSet<String> = facts
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        Some((
            SessionGitVitals {
                dirty_files: facts.dirty_files(),
                branch: facts.branch,
                ahead,
                behind,
                primary_ref,
                merge_parity,
                unpushed,
                primary_unpushed,
                checkout: toplevel
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            },
            dirty_paths,
        ))
    }

    /// Primary-branch discovery, cached per checkout: origin's default
    /// (`symbolic-ref refs/remotes/origin/HEAD`) when known, else local
    /// main/master. The comparison ref prefers `origin/<primary>` — a
    /// stale local primary would misread fresh worktrees cut from the
    /// remote tip. Returns `(primary branch, comparison ref)`.
    async fn primary_for(&mut self, toplevel: &Path) -> Option<(String, String)> {
        if let Some(cached) = self.primary_cache.get(toplevel) {
            return Some(cached.clone());
        }
        let mut primary_branch = self
            .git(
                toplevel,
                &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
            )
            .await
            .map(|s| s.trim_start_matches("origin/").to_string());
        if primary_branch.is_none() {
            for candidate in ["main", "master"] {
                let refname = format!("refs/heads/{candidate}");
                if self
                    .git(toplevel, &["show-ref", "--verify", "--quiet", &refname])
                    .await
                    .is_some()
                {
                    primary_branch = Some(candidate.to_string());
                    break;
                }
            }
        }
        let primary_branch = primary_branch?;
        let remote_primary = format!("origin/{primary_branch}");
        let primary_ref = if self
            .git(
                toplevel,
                &["rev-parse", "--verify", "--quiet", &remote_primary],
            )
            .await
            .is_some()
        {
            remote_primary
        } else {
            primary_branch.clone()
        };
        if self.primary_cache.len() > PROBER_CACHE_CAP {
            self.primary_cache.clear();
        }
        self.primary_cache.insert(
            toplevel.to_path_buf(),
            (primary_branch.clone(), primary_ref.clone()),
        );
        Some((primary_branch, primary_ref))
    }

    /// Divergence vs the primary in ONE subprocess: symmetric three-dot
    /// `rev-list --left-right --count` prints `<left>\t<right>`, where the
    /// LEFT column counts commits reachable only from `primary_ref`
    /// (= behind) and the RIGHT column commits reachable only from HEAD
    /// (= ahead). Returns `(ahead, behind)`.
    async fn ahead_behind(&self, toplevel: &Path, primary_ref: &str) -> Option<(u32, u32)> {
        let counts = self
            .git(
                toplevel,
                &[
                    "rev-list",
                    "--left-right",
                    "--count",
                    &format!("{primary_ref}...HEAD"),
                ],
            )
            .await?;
        let mut cols = counts.split_whitespace();
        let behind = cols.next()?.parse().ok()?;
        let ahead = cols.next()?.parse().ok()?;
        Some((ahead, behind))
    }

    /// Would merging HEAD and the primary conflict? In-memory 3-way merge,
    /// cached by the SHA pair so it only reruns when something moves. The
    /// HEAD side of the key arrives from the status probe (`branch.oid`) —
    /// no extra `rev-parse HEAD`.
    async fn merge_parity(
        &mut self,
        cwd: &Path,
        primary_ref: &str,
        head_oid: &str,
    ) -> Option<String> {
        let primary = self.git(cwd, &["rev-parse", primary_ref]).await?;
        let key = (head_oid.to_string(), primary);
        if let Some(cached) = self.merge_cache.get(&key) {
            return Some(cached.clone());
        }
        // The exit status IS the verdict (0 clean, non-zero conflict), so
        // this reads the raw output: only spawn failure or timeout is a
        // `None` (no parity statement).
        let clean = run_git(
            &self.git_program,
            self.probe_timeout,
            cwd,
            &["merge-tree", "--write-tree", "HEAD", primary_ref],
        )
        .await?
        .status
        .success();
        let state = if clean { "clean" } else { "conflict" }.to_string();
        // The cache only grows while refs churn; entries are tiny and the
        // pair space a session actually visits is small.
        if self.merge_cache.len() > PROBER_CACHE_CAP {
            self.merge_cache.clear();
        }
        self.merge_cache.insert(key, state.clone());
        Some(state)
    }
}

/// Shared per-session vitals state. Producers merge their section in via
/// [`SessionVitalsHub::apply`]; the hub emits the combined snapshot on the
/// bus whenever an update actually changed something (the initial
/// all-empty state never emits).
///
/// External sessions run under two ids — the wrapper/log id and the
/// backend-native id announced mid-flight by `SessionIdentity` — and the
/// two vitals producers arrive keyed by *different* members of that pair
/// (git probes ride the registered wrapper id, usage snapshots the id the
/// drain stamps, native for Codex/Claude Code/Kimi Code/Pi). Without folding, each
/// logical session holds two half-empty hub entries whose emissions
/// overwrite each other on the frontend (the identity-seam drop class:
/// the git family blanks to "not reported" the moment usage wins the
/// race). The alias map canonicalizes every apply/remove so one entry —
/// and therefore every emitted snapshot — carries all sections.
pub struct SessionVitalsHub {
    pub bus: EventBus,
    pub sessions: Mutex<HashMap<String, SessionVitals>>,
    /// alias id → canonical id, fed by `SessionIdentity` (native →
    /// wrapper). Chains are flattened at link time so `resolve` is one
    /// hop in practice; the hop cap is a cycle guard only.
    pub aliases: Mutex<HashMap<String, String>>,
    /// canonical id → the (backend source, credential era) the session
    /// was spawned or last credential-reloaded under, fed by
    /// `SessionIdentity` (every backend process announce — spawns AND
    /// reload respawns re-key here). Membership key for the era-scoped
    /// limits fold; native sessions never appear here.
    pub session_sources: Mutex<HashMap<String, SessionAccountMembership>>,
    /// Claude's effective billing authority. A live process announcement
    /// outranks recovered settings, which may have been saved without a
    /// restart. API-key sessions do not join subscription account stores.
    claude_auth_modes: Mutex<HashMap<String, ClaudeAuthMembership>>,
    /// Per backend source, per credential era: the era's latest known
    /// rate-limit windows, by label, freshest report per window
    /// (`observed_at_epoch`). The provider wire carries no account
    /// identity, so without the era key two accounts' same-label windows
    /// overwrite each other into a chimera (proven live 2026-07-27: a 5h
    /// reset anchor jumping backward between two interleaved accounts).
    /// An era outlives any one session — a session starting mid-warning
    /// inherits its era's known state instead of claiming ignorance.
    pub account_limits: Mutex<HashMap<String, SourceLimitEras>>,
    /// Per backend source: the era new members join (the credential
    /// store's account as of the last observed sign-in ceremony), plus
    /// the mint counter for label-less eras. Persisted with the window
    /// store so restored sessions rejoin the right era after a restart.
    pub backend_accounts: Mutex<BackendAccountEras>,
    /// Daemon state file the account window store persists to (see
    /// `session_vitals_restore::account_limit_store`) so a restart keeps
    /// the account's last known windows; `None` disables persistence
    /// (unit tests, embedded producers).
    pub limit_store: Option<PathBuf>,
}

/// Credential-era key inside one backend source: the account label a
/// window or session belongs to. `None` is the unattributed era —
/// credentials the daemon never observed a sign-in for (pre-ceremony
/// spawns, legacy persisted stores). At most one unattributed era exists
/// per source, so daemon-unmediated credential swaps still fold together
/// — the irreducible limit of an identity-less wire.
pub type AccountEra = Option<String>;

/// One source's window stores, era-keyed. `BTreeMap` for deterministic
/// persist order (unattributed first, then labels ascending).
pub type SourceLimitEras =
    std::collections::BTreeMap<AccountEra, std::collections::BTreeMap<String, SessionLimitWindow>>;

/// A session's account-fold membership: the backend it reports for and
/// the credential era it was handed at its last process announce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAccountMembership {
    pub source: String,
    pub account: AccountEra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClaudeAuthMembership {
    mode: ClaudeAuthMode,
    live: bool,
}

/// Whether an era label is a minted nonce (`era-N`) rather than an
/// account label — the shape [`SessionVitalsHub::observe_backend_account`]
/// mints for label-less sign-ins. The credential watch skips these when
/// seeding its persisted-era baseline: a nonce names no account, so
/// nothing can truthfully conflict with it.
pub fn is_minted_era_label(label: &str) -> bool {
    label
        .strip_prefix("era-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// The per-source current-era registry (see
/// [`SessionVitalsHub::observe_backend_account`]).
#[derive(Debug, Default)]
pub struct BackendAccountEras {
    /// source → the era new spawns/reloads join. An absent key means the
    /// unattributed era is current (no sign-in observed yet).
    pub current: HashMap<String, AccountEra>,
    /// Monotonic mint counter for label-less eras ("era-N"): a sign-in
    /// whose probe stated no account still changed the credential store,
    /// and folding on as if nothing happened is the chimera this keying
    /// exists to prevent.
    pub seq: u64,
}

impl SessionVitalsHub {
    /// Persistence-free hub — the unit-test constructor (production goes
    /// through [`Self::with_limit_store`]).
    #[cfg(test)]
    pub fn new(bus: EventBus) -> Arc<Self> {
        Self::with_limit_store(bus, None)
    }

    /// Hub with rate-limit window persistence: `limit_store` (when set) is
    /// read once here — restoring the accounts' last known windows — and
    /// rewritten whenever a report changes an account store. Stale
    /// restores stay honest downstream: every window keeps its
    /// `observed_at_epoch`, and the frontends' reset-rollover degradation
    /// already refuses to present a lapsed window as current.
    pub fn with_limit_store(bus: EventBus, limit_store: Option<PathBuf>) -> Arc<Self> {
        let restored = limit_store
            .as_deref()
            .map(load_account_limit_store)
            .unwrap_or_default();
        Arc::new(Self {
            bus,
            sessions: Mutex::new(HashMap::new()),
            aliases: Mutex::new(HashMap::new()),
            session_sources: Mutex::new(HashMap::new()),
            claude_auth_modes: Mutex::new(HashMap::new()),
            account_limits: Mutex::new(restored.limits),
            backend_accounts: Mutex::new(BackendAccountEras {
                current: restored.current,
                seq: restored.era_seq,
            }),
            limit_store,
        })
    }

    /// Canonical id for any member of an identity group.
    pub fn resolve(&self, session_id: &str) -> String {
        let aliases = self.aliases.lock().expect("vitals alias lock");
        let mut id = session_id.trim();
        for _ in 0..4 {
            match aliases.get(id) {
                Some(next) => id = next,
                None => break,
            }
        }
        id.to_string()
    }

    /// Record `alias` (backend-native id) as pointing at `canonical`
    /// (wrapper/log id) and fold any sections that already accumulated
    /// under the alias — usage snapshots can arrive before the
    /// `SessionIdentity` linkage lands — into the canonical entry.
    fn link_alias(&self, alias: &str, canonical: &str) {
        let alias = alias.trim();
        let canonical = self.resolve(canonical);
        if alias.is_empty() || canonical.is_empty() || alias == canonical {
            return;
        }
        {
            let mut aliases = self.aliases.lock().expect("vitals alias lock");
            aliases.insert(alias.to_string(), canonical.clone());
            // Flatten: anything that named `alias` canonical follows it.
            for target in aliases.values_mut() {
                if target == alias {
                    *target = canonical.clone();
                }
            }
        }
        let (orphan_mode, canonical_mode, adopt_orphan_authority) = {
            let mut modes = self.claude_auth_modes.lock().expect("vitals billing lock");
            let orphan = modes.remove(alias);
            let mut adopted = false;
            if let Some(orphan) = orphan {
                if modes
                    .get(&canonical)
                    .is_none_or(|current| orphan.live && !current.live)
                {
                    modes.insert(canonical.clone(), orphan);
                    adopted = true;
                }
            }
            (orphan, modes.get(&canonical).copied(), adopted)
        };
        // Hydration can precede identity under the native id. Retire its
        // separate membership too, otherwise an account mirror can still
        // reach a session that has left subscription billing via the alias.
        let canonical_is_api =
            canonical_mode.is_some_and(|mode| mode.mode == ClaudeAuthMode::ApiKey);
        let (orphan_membership, displaced_membership) = {
            let mut sources = self.session_sources.lock().expect("vitals source lock");
            let orphan = sources.remove(alias);
            let displaced = if canonical_is_api {
                sources.remove(&canonical)
            } else if adopt_orphan_authority {
                // An orphan's live authority also carries its credential
                // era. A recovered wrapper must not keep its old membership.
                match orphan.as_ref() {
                    Some(member) => sources.insert(canonical.clone(), member.clone()),
                    None => sources.remove(&canonical),
                }
            } else {
                if let Some(orphan) = orphan.as_ref() {
                    sources
                        .entry(canonical.clone())
                        .or_insert_with(|| orphan.clone());
                }
                None
            };
            (orphan, displaced)
        };
        let different_billing = orphan_mode
            .zip(canonical_mode)
            .is_some_and(|(orphan, canonical)| orphan.mode != canonical.mode);
        let subscription_alias_to_api = canonical_is_api
            && orphan_membership
                .as_ref()
                .is_some_and(|member| member.source == "claude-code");
        let replace_limits =
            adopt_orphan_authority || (canonical_is_api && displaced_membership.is_some());
        let orphan = self
            .sessions
            .lock()
            .expect("vitals state lock")
            .remove(alias);
        if orphan.is_some() || replace_limits {
            self.apply(&canonical, |vitals| {
                if replace_limits {
                    vitals.limits.clear();
                }
                let Some(orphan) = orphan else {
                    return;
                };
                if vitals.git.is_none() {
                    vitals.git = orphan.git;
                }
                if vitals.cache.is_none() {
                    vitals.cache = orphan.cache;
                }
                if vitals.limits.is_empty() && !different_billing && !subscription_alias_to_api {
                    vitals.limits = orphan.limits;
                }
                if vitals.activity.is_none() {
                    vitals.activity = orphan.activity;
                }
                if vitals.config.is_none() {
                    vitals.config = orphan.config;
                }
                if vitals.context.is_none() {
                    vitals.context = orphan.context;
                }
            });
        }
        let mut retired = false;
        let mut affected_sources = BTreeSet::new();
        for member in [orphan_membership, displaced_membership]
            .into_iter()
            .flatten()
        {
            if self.retire_era_if_orphaned(&member.source, &member.account) {
                retired = true;
            }
            affected_sources.insert(member.source);
        }
        if retired {
            self.persist_account_limits();
        }
        for source in affected_sources {
            self.remirror_source(&source);
        }
    }

    /// Full `SessionIdentity` fold: alias linkage plus era-scope
    /// membership. Recording the membership seeds the era's known window
    /// state into the session (a session starting mid-warning must not
    /// claim "ok"); on a FIRST join, any windows the session accumulated
    /// before its identity landed seed the era store in turn. A re-link
    /// (a respawn's re-announce — the credential-reload path) must NOT
    /// re-seed: the session's limits are then the hub's own mirror of its
    /// previous era, and folding them into the new era would relabel the
    /// old account's numbers as the new one's.
    fn link_identity(&self, alias: &str, canonical: &str, source: &str) {
        self.link_alias(alias, canonical);
        let source = source.trim();
        if source.is_empty() {
            return;
        }
        let canonical = self.resolve(canonical);
        if canonical.is_empty() {
            return;
        }
        if source == "claude-code" {
            if self
                .claude_auth_modes
                .lock()
                .expect("vitals billing lock")
                .contains_key(&canonical)
            {
                // The billing announcement already assigned this process
                // its scope. Generic identity must not re-key it (or a
                // same-process child) to a newer daemon credential era.
                return;
            }
        } else {
            self.claude_auth_modes
                .lock()
                .expect("vitals billing lock")
                .remove(&canonical);
        }
        let previous = self.record_membership(&canonical, source);
        let pre_identity = if previous.is_some() {
            Vec::new()
        } else {
            self.sessions
                .lock()
                .expect("vitals state lock")
                .get(&canonical)
                .map(|vitals| vitals.limits.clone())
                .unwrap_or_default()
        };
        self.apply_rate_limit_windows(&canonical, pre_identity);
    }

    fn observe_claude_auth_mode(
        &self,
        session_id: &str,
        backend_session_id: Option<&str>,
        mode: ClaudeAuthMode,
    ) {
        self.set_claude_auth_mode(session_id, mode, true, None);
        if let Some(alias) = backend_session_id {
            self.link_alias(alias, session_id);
        }
    }

    pub fn recover_claude_auth_mode(&self, session_id: &str, mode: ClaudeAuthMode) {
        self.set_claude_auth_mode(session_id, mode, false, None);
    }

    fn set_claude_auth_mode(
        &self,
        session_id: &str,
        mode: ClaudeAuthMode,
        live: bool,
        inherited_membership: Option<SessionAccountMembership>,
    ) {
        let canonical = self.resolve(session_id);
        if canonical.is_empty() {
            return;
        }
        let previous = {
            let mut modes = self.claude_auth_modes.lock().expect("vitals billing lock");
            // Recovery fills an absent authority only. In particular, a
            // late hydrate must not apply newly saved settings to a live
            // process or move that process to a newer credential era.
            if !live && modes.contains_key(&canonical) {
                return;
            }
            modes.insert(canonical.clone(), ClaudeAuthMembership { mode, live })
        };
        let changed = previous.is_none_or(|previous| previous.mode != mode);
        if mode == ClaudeAuthMode::ApiKey {
            let previous_member = self
                .session_sources
                .lock()
                .expect("vitals source lock")
                .remove(&canonical);
            if changed || previous_member.is_some() {
                self.clear_limit_snapshot(&canonical, live);
            }
            if let Some(member) = previous_member {
                if self.retire_era_if_orphaned(&member.source, &member.account) {
                    self.persist_account_limits();
                }
                self.remirror_source(&member.source);
            }
        } else {
            let previous_member = match inherited_membership {
                Some(membership) => self.record_account_membership(&canonical, membership),
                None => self.record_membership(&canonical, "claude-code"),
            };
            let pre_identity = if previous.is_none() && previous_member.is_none() {
                self.sessions
                    .lock()
                    .expect("vitals state lock")
                    .get(&canonical)
                    .map(|vitals| vitals.limits.clone())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            self.apply_rate_limit_windows(&canonical, pre_identity);
            if changed
                && self
                    .sessions
                    .lock()
                    .expect("vitals state lock")
                    .get(&canonical)
                    .is_none_or(|vitals| vitals.limits.is_empty())
            {
                self.clear_limit_snapshot(&canonical, live);
            }
        }
    }

    /// A restart removes the old hub entry before the replacement starts,
    /// while frontends may still hold its last snapshot. Live authority
    /// forces a clear even when this entry is already empty. Recovery
    /// emits for an absent entry or changed limits, but must not repeat a
    /// complete, already-empty snapshot just emitted by recovered facts.
    fn clear_limit_snapshot(&self, session_id: &str, force: bool) {
        let vitals = {
            let mut sessions = self.sessions.lock().expect("vitals state lock");
            let absent = !sessions.contains_key(session_id);
            let entry = sessions.entry(session_id.to_string()).or_default();
            let changed = !entry.limits.is_empty();
            entry.limits.clear();
            (force || absent || changed).then(|| entry.clone())
        };
        if let Some(vitals) = vitals {
            self.bus.send(AppEvent::SessionVitals {
                session_id: session_id.to_string(),
                vitals,
            });
        }
    }

    fn inherit_claude_auth_mode(&self, parent: &str, child: &str) {
        let parent = self.resolve(parent);
        let child = self.resolve(child);
        let inherited = {
            let modes = self.claude_auth_modes.lock().expect("vitals billing lock");
            if modes.get(&child).is_some_and(|mode| mode.live) {
                return;
            }
            // Supervisor-created native/other-backend children share the
            // relationship vocabulary, but have independent processes.
            // In-process Claude children announce identity before this edge.
            if !modes.contains_key(&child)
                && self
                    .session_sources
                    .lock()
                    .expect("vitals source lock")
                    .get(&child)
                    .is_none_or(|member| member.source != "claude-code")
            {
                return;
            }
            modes.get(&parent).copied()
        };
        if let Some(inherited) = inherited {
            // These children share the parent's process and credentials,
            // including a prior subscription account after a new sign-in.
            let membership = self
                .session_sources
                .lock()
                .expect("vitals source lock")
                .get(&parent)
                .cloned();
            self.set_claude_auth_mode(&child, inherited.mode, inherited.live, membership);
        }
    }

    /// The era a `source`'s new members join right now.
    fn current_era(&self, source: &str) -> AccountEra {
        self.backend_accounts
            .lock()
            .expect("vitals era lock")
            .current
            .get(source)
            .cloned()
            .unwrap_or(None)
    }

    /// Record `canonical` as a member of `source`'s CURRENT credential
    /// era. Backends re-read the credential store only at process start,
    /// and `SessionIdentity` fires exactly at process announces — so both
    /// a fresh spawn and a credential-reload respawn stamp here, and a
    /// reload re-keys the session out of its birth era. A re-key that
    /// empties a non-current era retires that era's windows: the last
    /// member carried them out. Returns the membership this stamp
    /// replaced (`None` on a session's first join).
    pub fn record_membership(
        &self,
        canonical: &str,
        source: &str,
    ) -> Option<SessionAccountMembership> {
        let membership = SessionAccountMembership {
            source: source.to_string(),
            account: self.current_era(source),
        };
        self.record_account_membership(canonical, membership)
    }

    fn record_account_membership(
        &self,
        canonical: &str,
        membership: SessionAccountMembership,
    ) -> Option<SessionAccountMembership> {
        let previous = self
            .session_sources
            .lock()
            .expect("vitals source lock")
            .insert(canonical.to_string(), membership.clone());
        if let Some(rekeyed) = previous
            .as_ref()
            .filter(|previous| **previous != membership)
        {
            if self.retire_era_if_orphaned(&rekeyed.source, &rekeyed.account) {
                self.persist_account_limits();
            }
            if rekeyed.source != membership.source {
                self.remirror_source(&rekeyed.source);
            }
        }
        previous
    }

    /// A sign-in ceremony completed for `source`: open the credential era
    /// new spawns and reloads will join. `label` is the ceremony's
    /// account when the provider probe stated one; a label-less success
    /// mints an opaque era nonce — the credential store changed either
    /// way. Re-signing into the SAME labeled account keeps its era (the
    /// windows are account-anchored truth). Existing sessions keep their
    /// birth era — they run on the credentials they were spawned with
    /// until a reload respawns them — and the superseded era's bucket
    /// retires immediately only when nothing references it (it survived
    /// memberless purely as the then-active account's truth).
    pub fn observe_backend_account(&self, source: &str, label: Option<String>) {
        let source = source.trim();
        if source.is_empty() {
            return;
        }
        let previous = {
            let mut eras = self.backend_accounts.lock().expect("vitals era lock");
            let era = match label
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
            {
                Some(label) => Some(label),
                None => {
                    eras.seq += 1;
                    Some(format!("era-{}", eras.seq))
                }
            };
            let previous = eras.current.insert(source.to_string(), era.clone());
            if previous == Some(era) {
                return;
            }
            previous.unwrap_or(None)
        };
        self.retire_era_if_orphaned(source, &previous);
        // The current-era registry changed regardless of retirement.
        self.persist_account_limits();
        // Members that stay on the superseded era must gain their
        // `account_prior` cue NOW — at the switch, not at their era's
        // next report (which, for an idle stale era, never comes).
        self.remirror_source(source);
    }

    /// Drop `era`'s window bucket for `source` when it has no member
    /// sessions left AND it is not the era new members would join — the
    /// active account's windows deliberately survive memberless (account
    /// truth the next session inherits), a switched-out account's die
    /// with their last member. Returns whether a bucket was removed.
    fn retire_era_if_orphaned(&self, source: &str, era: &AccountEra) -> bool {
        if self.current_era(source) == *era {
            return false;
        }
        let has_members = self
            .session_sources
            .lock()
            .expect("vitals source lock")
            .values()
            .any(|member| member.source == source && member.account == *era);
        if has_members {
            return false;
        }
        let mut accounts = self.account_limits.lock().expect("vitals account lock");
        let Some(eras) = accounts.get_mut(source) else {
            return false;
        };
        let removed = eras.remove(era).is_some();
        if removed && eras.is_empty() {
            accounts.remove(source);
        }
        removed
    }

    /// Deliver every member session of `source` its own era's window
    /// view. The `account` stamp on delivered windows is the ambiguity
    /// cue: present while more than one era has live members, so the
    /// frontends label ambiguous chips apart, and a single-era steady
    /// state renders exactly as before (the unattributed era never
    /// stamps — the daemon has no truthful label to give it). A member
    /// whose LABELED era is no longer the source's current era
    /// additionally carries `account_prior` — and always its label, even
    /// as the only live era: its backend has not announced (= re-read
    /// credentials) since a newer sign-in, and an unlabeled chip would
    /// read as the current account's truth (the 2026-07-30 grid: two
    /// sessions wearing red limited chips of the switched-out account
    /// beside fresh-era sessions wearing none, nothing explaining the
    /// split). A member whose era holds no windows gets an EMPTY view:
    /// after a re-key the alternative is the old era's chips lingering
    /// on a session that no longer runs those credentials.
    fn remirror_source(&self, source: &str) {
        let members: Vec<(String, AccountEra)> = {
            let sources = self.session_sources.lock().expect("vitals source lock");
            sources
                .iter()
                .filter(|(_, member)| member.source == source)
                .map(|(id, member)| (id.clone(), member.account.clone()))
                .collect()
        };
        if members.is_empty() {
            return;
        }
        let live_eras: std::collections::BTreeSet<&AccountEra> =
            members.iter().map(|(_, era)| era).collect();
        let multiple = live_eras.len() > 1;
        let current = self.current_era(source);
        for (member, era) in &members {
            let prior = era.is_some() && *era != current;
            let view: Vec<SessionLimitWindow> = {
                let accounts = self.account_limits.lock().expect("vitals account lock");
                accounts
                    .get(source)
                    .and_then(|eras| eras.get(era))
                    .map(|store| {
                        store
                            .values()
                            .map(|window| {
                                let mut window = window.clone();
                                window.account = if multiple || prior { era.clone() } else { None };
                                window.account_prior = prior;
                                window
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            self.apply(member, |vitals| vitals.limits = view);
        }
    }

    /// Fold a rate-limit report from `session_id` into the vitals limit
    /// gauges. Sessions with a backend source share one view PER
    /// (source, credential era): the report — stamped with the reporting
    /// session's era, since the wire itself carries no identity — merges
    /// into that era's window store (per label, freshest
    /// `observed_at_epoch` wins) and every member session of the source
    /// then receives its own era's view. Native sessions and Claude Code
    /// API-key sessions keep per-session windows. An empty report still re-mirrors — that
    /// is how a newly linked session inherits known state.
    pub fn apply_rate_limit_windows(&self, session_id: &str, windows: Vec<SessionLimitWindow>) {
        let session_id = self.resolve(session_id);
        let membership = self
            .session_sources
            .lock()
            .expect("vitals source lock")
            .get(&session_id)
            .cloned();
        let Some(SessionAccountMembership { source, account }) = membership else {
            if !windows.is_empty() {
                let claude_api = self
                    .claude_auth_modes
                    .lock()
                    .expect("vitals billing lock")
                    .get(&session_id)
                    .is_some_and(|mode| mode.mode == ClaudeAuthMode::ApiKey);
                self.apply(&session_id, |vitals| {
                    if claude_api {
                        // Claude reports one window per event. Preserve
                        // unrelated API throttles and reject older reports,
                        // just as the subscription fold does, without any
                        // account sharing or persisted subscription store.
                        let mut local = vitals
                            .limits
                            .iter()
                            .map(|window| (window.label.clone(), window.clone()))
                            .collect();
                        fold_limit_windows(&mut local, &windows);
                        vitals.limits = local.into_values().collect();
                    } else {
                        vitals.limits = windows;
                    }
                });
            }
            return;
        };
        if !windows.is_empty() {
            let stamped: Vec<SessionLimitWindow> = windows
                .into_iter()
                .map(|mut window| {
                    window.account = account.clone();
                    // Store rows are era truth, not a view: prior-ness is
                    // relative to the CURRENT era and stamps only on the
                    // per-session mirror (`remirror_source`).
                    window.account_prior = false;
                    window
                })
                .collect();
            let store_changed = {
                let mut accounts = self.account_limits.lock().expect("vitals account lock");
                let store = accounts
                    .entry(source.clone())
                    .or_default()
                    .entry(account.clone())
                    .or_default();
                fold_limit_windows(store, &stamped)
            };
            if store_changed {
                self.persist_account_limits();
            }
        }
        self.remirror_source(&source);
    }

    pub fn apply(&self, session_id: &str, update: impl FnOnce(&mut SessionVitals)) {
        let session_id = self.resolve(session_id);
        let changed = {
            let mut sessions = self.sessions.lock().expect("vitals state lock");
            let entry = sessions.entry(session_id.clone()).or_default();
            let before = entry.clone();
            update(entry);
            (*entry != before).then(|| entry.clone())
        };
        if let Some(vitals) = changed {
            self.bus
                .send(AppEvent::SessionVitals { session_id, vitals });
        }
    }

    /// Fold a partial config-facts emission into a session's `config`
    /// section, sticky per field: producers emit what a protocol seam just
    /// taught them (launch snapshot, a model echo, an accepted mode
    /// switch), and a known value is never blanked by a later partial
    /// that omits it. The permission fields travel as one datum — a mode
    /// update carries its display kind and echo provenance with it.
    ///
    /// This is the LIVE fold: a field it states overwrites any
    /// disk-recovered value and clears that field's recovered stamp, so a
    /// hydrator/live race settles on the live claim regardless of arrival
    /// order (`apply_recovered_facts` is fill-if-absent — see
    /// `session_vitals_restore`).
    pub fn apply_config_facts(&self, session_id: &str, update: SessionConfigVitals) {
        if update == SessionConfigVitals::default() {
            return;
        }
        self.apply(session_id, |vitals| {
            let config = vitals.config.get_or_insert_with(Default::default);
            if update.model.is_some() {
                config.model = update.model;
                config.model_recovered_at_epoch = None;
            }
            if update.effort.is_some() {
                config.effort = update.effort;
            }
            if update.permission_mode.is_some() {
                config.permission_mode = update.permission_mode;
                config.permission_kind = update.permission_kind;
                config.permission_echoed = update.permission_echoed;
                config.permission_recovered_at_epoch = None;
            }
        });
    }

    /// The daemon-global autonomy level changed: update every session
    /// whose permission facts are autonomy-backed (native sessions —
    /// external backends carry their own modes). The level is shared
    /// state, so this fold is exact, not a heuristic.
    fn apply_autonomy_change(&self, level: &str) {
        let autonomy_sessions: Vec<String> = {
            let sessions = self.sessions.lock().expect("vitals state lock");
            sessions
                .iter()
                .filter(|(_, vitals)| {
                    vitals.config.as_ref().is_some_and(|config| {
                        config.permission_kind.as_deref()
                            == Some(intendant_core::vitals::PERMISSION_KIND_AUTONOMY)
                    })
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for session_id in autonomy_sessions {
            self.apply(&session_id, |vitals| {
                if let Some(config) = vitals.config.as_mut() {
                    config.permission_mode = Some(level.to_string());
                }
            });
        }
    }

    fn remove(&self, session_id: &str) {
        let canonical = self.resolve(session_id);
        {
            let mut modes = self.claude_auth_modes.lock().expect("vitals billing lock");
            modes.remove(session_id.trim());
            modes.remove(&canonical);
        }
        {
            let mut sessions = self.sessions.lock().expect("vitals state lock");
            sessions.remove(session_id.trim());
            sessions.remove(&canonical);
        }
        let membership = {
            let mut sources = self.session_sources.lock().expect("vitals source lock");
            let trimmed = sources.remove(session_id.trim());
            sources.remove(&canonical).or(trimmed)
        };
        // Drop the group's alias records too — an ended session's ids
        // never come back, and the map otherwise grows for daemon-life.
        // The ACTIVE era's window store deliberately survives: it is
        // account truth, and the next session of that backend inherits
        // it. A switched-out era's store dies with its last member —
        // nothing will ever refresh it, and reviving it on a future
        // session would present another account's numbers as current.
        self.aliases
            .lock()
            .expect("vitals alias lock")
            .retain(|alias, target| {
                alias != session_id.trim() && target != &canonical && alias != &canonical
            });
        if let Some(membership) = membership {
            if self.retire_era_if_orphaned(&membership.source, &membership.account) {
                self.persist_account_limits();
            }
            // The live-era set may have shrunk to one — the remaining
            // members' chips drop their account suffixes.
            self.remirror_source(&membership.source);
        }
    }

    /// Fold disk-recovered facts into a session's vitals, fill-if-absent
    /// per field: a value any live producer already stated — launch
    /// emission, wire echo, usage fold — is never overwritten, so the
    /// hydrator can lose every race safely (live folds conversely
    /// overwrite recovered values and clear their stamps; see
    /// `apply_config_facts` and the usage listener).
    ///
    /// A known `source` additionally records account membership and
    /// mirrors the account's known rate-limit windows into the session —
    /// how a restored session inherits the persisted account state
    /// without waiting for a live `SessionIdentity`.
    pub fn apply_recovered_facts(&self, session_id: &str, facts: RecoveredSessionFacts) {
        if facts.is_empty() {
            return;
        }
        let RecoveredSessionFacts {
            source,
            claude_auth_mode,
            config,
            cache,
            context,
        } = facts;
        if config != SessionConfigVitals::default() || cache.is_some() || context.is_some() {
            self.apply(session_id, |vitals| {
                if config != SessionConfigVitals::default() {
                    let section = vitals.config.get_or_insert_with(Default::default);
                    if section.model.is_none() && config.model.is_some() {
                        section.model = config.model.clone();
                        section.model_recovered_at_epoch = config.model_recovered_at_epoch;
                    }
                    if section.effort.is_none() && config.effort.is_some() {
                        section.effort = config.effort.clone();
                    }
                    if section.permission_mode.is_none() && config.permission_mode.is_some() {
                        section.permission_mode = config.permission_mode.clone();
                        section.permission_kind = config.permission_kind.clone();
                        // Disk facts are never a backend's own voucher.
                        section.permission_echoed = false;
                        section.permission_recovered_at_epoch =
                            config.permission_recovered_at_epoch;
                    }
                }
                if vitals.cache.is_none() {
                    vitals.cache = cache.clone();
                }
                if vitals.context.is_none() {
                    vitals.context = context.clone();
                }
            });
        }
        // Membership last, so the mirrored account-limit emission (if
        // any) already carries the sections filled above. Restored
        // sessions join the source's CURRENT era — the credential store
        // survives a daemon restart unchanged, so the persisted era is
        // the honest attribution for whatever these sessions report next.
        if let Some(source) = source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let canonical = self.resolve(session_id);
            if !canonical.is_empty() {
                if source == "claude-code" {
                    self.recover_claude_auth_mode(&canonical, claude_auth_mode.unwrap_or_default());
                } else {
                    self.record_membership(&canonical, source);
                    // An empty report re-mirrors the era's known windows into
                    // the newly joined member (the `link_identity` pattern).
                    self.apply_rate_limit_windows(session_id, Vec::new());
                }
            }
        }
    }

    /// Persist the account rate-limit window store — era-keyed windows
    /// plus the current-era registry — to the hub's state file, if one is
    /// configured. Serialization happens under the locks (the store is a
    /// handful of windows); the write itself is handed to the blocking
    /// pool when a runtime is present, falling back to an inline write in
    /// plain-sync callers (tests).
    pub fn persist_account_limits(&self) {
        let Some(path) = self.limit_store.clone() else {
            return;
        };
        let limits = self
            .account_limits
            .lock()
            .expect("vitals account lock")
            .clone();
        let (current, era_seq) = {
            let eras = self.backend_accounts.lock().expect("vitals era lock");
            (eras.current.clone(), eras.seq)
        };
        let write = move || {
            if let Err(err) = persist_account_limit_store(&path, &limits, &current, era_seq) {
                eprintln!("Session vitals: account limit store write failed: {err}");
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(write);
        } else {
            write();
        }
    }
}

// ---------------------------------------------------------------------------
// Account rate-limit window persistence
// ---------------------------------------------------------------------------

/// Store format version this daemon writes. Readers accept exactly this
/// major shape; unknown FIELDS anywhere are ignored (additive evolution
/// needs no bump — the credential-era fields below rode in that way,
/// and account-less files from before them load as the unattributed
/// era), while a future breaking shape bumps the version and this
/// reader fails closed to an empty store (windows re-learn on the next
/// provider report — honest, never corrupting).
const ACCOUNT_LIMIT_STORE_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct AccountLimitStoreFile {
    version: u32,
    /// Backend source → its windows across every era (each window's
    /// `account` stamp is its era; era-and-label re-key on load; the
    /// label-keyed maps flatten to a list on disk).
    accounts: BTreeMap<String, Vec<SessionLimitWindow>>,
    /// Backend source → the current era's account label. Absent entries
    /// (and files from before this field) mean the unattributed era is
    /// current.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    current_accounts: BTreeMap<String, String>,
    /// Mint counter for label-less eras ("era-N") — persisted so a
    /// restart can never re-mint a live era's name.
    #[serde(default, skip_serializing_if = "era_seq_is_zero")]
    era_seq: u64,
}

fn era_seq_is_zero(seq: &u64) -> bool {
    *seq == 0
}

/// The persisted store, decoded: era-keyed windows plus the current-era
/// registry, exactly the hub fields they hydrate.
#[derive(Debug, Default, PartialEq)]
pub struct AccountLimitStoreState {
    pub limits: HashMap<String, SourceLimitEras>,
    pub current: HashMap<String, AccountEra>,
    pub era_seq: u64,
}

/// Production location of the account rate-limit window store.
pub fn account_limit_store_path() -> PathBuf {
    crate::platform::intendant_home().join("account-rate-limits.json")
}

/// An era bucket whose EVERY window's provider-stated reset has passed
/// is a corpse: nothing will refresh it (its reporters are gone or
/// re-keyed), and each entry describes a window that no longer exists.
/// Applied at load and persist so corpses never resurrect through the
/// restore hydrator. Windows that never stated a reset keep the bucket
/// alive — nothing proves them stale.
pub fn era_bucket_lapsed(store: &BTreeMap<String, SessionLimitWindow>, now_epoch: u64) -> bool {
    !store.is_empty()
        && store
            .values()
            .all(|window| matches!(window.resets_at_epoch, Some(resets) if resets <= now_epoch))
}

/// Load the persisted per-account window store. Missing file, parse
/// failures, and future-versioned files all read as empty — the store is
/// a warm-start convenience, never load-bearing state. Windows group
/// into era buckets by their `account` stamp (absent = the unattributed
/// era, which is how pre-era files load), and fully-lapsed era buckets
/// expire here instead of rehydrating.
pub fn load_account_limit_store(path: &Path) -> AccountLimitStoreState {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return AccountLimitStoreState::default();
    };
    let Ok(file) = serde_json::from_str::<AccountLimitStoreFile>(&raw) else {
        return AccountLimitStoreState::default();
    };
    if file.version != ACCOUNT_LIMIT_STORE_VERSION {
        return AccountLimitStoreState::default();
    }
    let now = epoch_seconds();
    let limits: HashMap<String, SourceLimitEras> = file
        .accounts
        .into_iter()
        .map(|(source, windows)| {
            let mut eras = SourceLimitEras::default();
            for window in windows {
                let label = window.label.trim().to_string();
                if label.is_empty() {
                    continue;
                }
                eras.entry(window.account.clone())
                    .or_default()
                    .insert(label, window);
            }
            eras.retain(|_, store| !era_bucket_lapsed(store, now));
            (source, eras)
        })
        .filter(|(source, eras)| !source.trim().is_empty() && !eras.is_empty())
        .collect();
    AccountLimitStoreState {
        limits,
        current: file
            .current_accounts
            .into_iter()
            .filter(|(source, label)| !source.trim().is_empty() && !label.trim().is_empty())
            .map(|(source, label)| (source, Some(label)))
            .collect(),
        era_seq: file.era_seq,
    }
}

/// Atomically write the account window store (temp file + rename via the
/// shared helper). Windows persist exactly as reported — `used_pct`
/// stays absent when the provider never stated one — and fully-lapsed
/// era buckets are dropped at the write, the persist half of
/// [`era_bucket_lapsed`].
pub fn persist_account_limit_store(
    path: &Path,
    accounts: &HashMap<String, SourceLimitEras>,
    current: &HashMap<String, AccountEra>,
    era_seq: u64,
) -> Result<(), String> {
    let now = epoch_seconds();
    let file = AccountLimitStoreFile {
        version: ACCOUNT_LIMIT_STORE_VERSION,
        accounts: accounts
            .iter()
            .map(|(source, eras)| {
                let windows: Vec<SessionLimitWindow> = eras
                    .iter()
                    .filter(|(_, store)| !era_bucket_lapsed(store, now))
                    .flat_map(|(_, store)| store.values().cloned())
                    .collect();
                (source.clone(), windows)
            })
            .filter(|(_, windows)| !windows.is_empty())
            .collect(),
        current_accounts: current
            .iter()
            .filter_map(|(source, era)| era.as_ref().map(|label| (source.clone(), label.clone())))
            .collect(),
        era_seq,
    };
    let json = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    crate::file_watcher::atomic_write(path, json.as_bytes()).map_err(|e| e.to_string())
}

/// Merge one rate-limit report into a per-account window store: per
/// label, the freshest report wins (`observed_at_epoch`; an unstamped
/// incumbent — legacy emissions predate the stamp — always yields to a
/// report). Windows the report does not mention persist: providers
/// announce one window per event (Claude Code), and an unmentioned
/// window's last known state is still the account's best truth. Returns
/// whether the store actually changed (the persistence trigger).
fn fold_limit_windows(
    store: &mut std::collections::BTreeMap<String, SessionLimitWindow>,
    incoming: &[SessionLimitWindow],
) -> bool {
    let mut changed = false;
    for window in incoming {
        let label = window.label.trim();
        if label.is_empty() {
            continue;
        }
        match store.get(label) {
            Some(existing)
                if existing.observed_at_epoch.unwrap_or(0)
                    > window.observed_at_epoch.unwrap_or(0) => {}
            Some(existing) if existing == window => {}
            _ => {
                store.insert(label.to_string(), window.clone());
                changed = true;
            }
        }
    }
    changed
}

/// Unix seconds now — the cache-countdown anchor.
fn epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Context-section percentage for one usage snapshot. The snapshot's own
/// `usage_pct` is authoritative when it says anything — external backends
/// compute it from this very footprint, and some (Codex managed context)
/// know better than a naive division. The exception is the
/// zero-with-tokens shape: the native usage rail's `usage_pct` mirrors
/// `TurnStarted.budget_pct`, which is 0.0 on a session's FIRST turn while
/// `tokens_used` is already real (the budget figure lags one turn) — the
/// context section must not claim an empty window beside a stated
/// footprint, so that one inconsistent shape derives the percentage from
/// the section's own tokens/window instead (clamped like every producer).
fn context_usage_pct(main: &ModelUsageSnapshot) -> f64 {
    if main.usage_pct > 0.0 || main.tokens_used == 0 || main.context_window == 0 {
        return main.usage_pct;
    }
    let effective_window = main.context_window.max(main.tokens_used);
    (main.tokens_used as f64 / effective_window as f64) * 100.0
}

/// Fold one usage snapshot into a session's cache section. Returns `None`
/// when the snapshot carries no per-request cache sample (nothing to
/// learn). `previous_ttl` keeps the last known TTL flavor across read-only
/// responses — only cache writes state a flavor.
fn cache_vitals_from_usage(
    main: &ModelUsageSnapshot,
    previous_ttl: Option<u32>,
    now_epoch: u64,
) -> Option<SessionCacheVitals> {
    let read = main.last_cache_read_tokens;
    let sample_total = read + main.last_cache_creation_tokens + main.last_uncached_input_tokens;
    if sample_total == 0 {
        return None;
    }
    // Floor, never round: 100 must mean the entire sample was served from
    // the cache (read == sample_total exactly). Rounding displayed a
    // 99.5%+ hit as a lying "100%" — a fraction of a percent of fresh
    // input is still fresh input, and the number should say so.
    let hit_pct = ((read * 100) / sample_total).min(100) as u8;
    let ttl_seconds = main
        .cache_ttl_seconds
        .or(previous_ttl)
        // Anthropic's default flavor is 5 minutes; a read-only first sample
        // still means a live cache. Other providers (undocumented TTLs)
        // show the hit receipt without a countdown.
        .or_else(|| (main.provider == "anthropic" && read > 0).then_some(300));
    Some(SessionCacheVitals {
        hit_pct: Some(hit_pct),
        last_activity_epoch: now_epoch,
        ttl_seconds,
        recovered_at_epoch: None,
    })
}

/// Bus listener feeding the cache, limits, and activity sections: every
/// backend's usage rail converges on `AppEvent::UsageSnapshot`, rate-limit
/// reports on `AppEvent::SessionRateLimits` (plus the usage-attached
/// copies), and every activity machine on `AppEvent::SessionActivity`, so
/// this one consumer covers native, Claude Code, Codex, and Kimi Code
/// sessions alike. `SessionIdentity` linkages feed the hub's alias map so
/// usage keyed by the backend-native id and git probes keyed by the wrapper
/// id land in one entry (split entries emit half-empty snapshots that blank
/// each other's chips) — and record each session's backend source, the
/// membership key of the account-scoped limits fold. Sessions are pruned on
/// `SessionEnded`.
pub fn spawn_cache_vitals_listener(
    bus: EventBus,
    hub: Arc<SessionVitalsHub>,
) -> tokio::task::JoinHandle<()> {
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(AppEvent::UsageSnapshot {
                    session_id: Some(session_id),
                    main,
                    ..
                }) => {
                    // Sticky: rate limits move slowly and not every usage
                    // emission re-states them. Routed through the account
                    // fold so one session's report reaches every session
                    // sharing the backend account — and folded FIRST, so
                    // the cache apply below emits one complete snapshot
                    // (limits + cache) rather than a cache-only interim.
                    if !main.limits.is_empty() {
                        hub.apply_rate_limit_windows(&session_id, main.limits.clone());
                    }
                    hub.apply(&session_id, |vitals| {
                        let previous_ttl = vitals.cache.as_ref().and_then(|c| c.ttl_seconds);
                        let now_epoch = epoch_seconds();
                        if let Some(cache) = cache_vitals_from_usage(&main, previous_ttl, now_epoch)
                        {
                            vitals.cache = Some(cache);
                        }
                        // Context footprint: every backend's usage rail
                        // states tokens/window/pct in one vocabulary, so
                        // this single fill covers them all. A LIVE fold:
                        // it overwrites any disk-recovered section (the
                        // absent stamp clears the caveat by construction).
                        // All-zero snapshots carry no footprint claim.
                        if main.tokens_used > 0 {
                            vitals.context = Some(crate::types::SessionContextVitals {
                                tokens_used: main.tokens_used,
                                context_window: main.context_window,
                                usage_pct: context_usage_pct(&main),
                                observed_at_epoch: now_epoch,
                                recovered_at_epoch: None,
                            });
                        }
                    });
                }
                // Rate-limit windows at the report itself — the carrier
                // for updates with no usage to ride (a rejected turn, a
                // between-turns warning).
                Ok(AppEvent::SessionRateLimits {
                    session_id: Some(session_id),
                    windows,
                }) => {
                    hub.apply_rate_limit_windows(&session_id, windows);
                }
                Ok(AppEvent::SessionClaudeAuthMode {
                    session_id,
                    backend_session_id,
                    auth_mode,
                }) => hub.observe_claude_auth_mode(
                    &session_id,
                    backend_session_id.as_deref(),
                    auth_mode,
                ),
                Ok(AppEvent::SessionActivity {
                    session_id: Some(session_id),
                    activity,
                }) => {
                    hub.apply(&session_id, |vitals| {
                        // Sticky attention folds: a respawned backend's
                        // fresh machine settling to idle knows nothing of
                        // its predecessor's task deaths, and a failing
                        // round's own turn-state publishes know nothing
                        // of the classified auth failure; only
                        // demonstrable work clears each family's fields
                        // (see `session_activity::fold_died_tasks_attention`
                        // / `fold_backend_auth_attention` for the
                        // per-family evidence rules).
                        let folded = crate::session_activity::fold_died_tasks_attention(
                            vitals.activity.as_ref(),
                            activity,
                        );
                        vitals.activity =
                            Some(crate::session_activity::fold_backend_auth_attention(
                                vitals.activity.as_ref(),
                                folded,
                            ));
                    });
                }
                Ok(AppEvent::SessionConfigFacts {
                    session_id: Some(session_id),
                    facts,
                }) => hub.apply_config_facts(&session_id, facts),
                // Disk-recovered facts from the boot/resume hydrator:
                // fill-if-absent, so whatever a live producer already
                // stated wins regardless of arrival order (see
                // `session_vitals_restore`).
                Ok(AppEvent::SessionRecoveredFacts {
                    session_id: Some(session_id),
                    facts,
                }) => hub.apply_recovered_facts(&session_id, *facts),
                // The autonomy level is daemon-global shared state; the
                // fold updates every autonomy-backed config section so a
                // Control-tab change shows up mid-session.
                Ok(AppEvent::AutonomyChanged { autonomy }) => {
                    hub.apply_autonomy_change(&autonomy);
                }
                Ok(AppEvent::SessionIdentity {
                    session_id,
                    backend_session_id,
                    source,
                }) => hub.link_identity(&backend_session_id, &session_id, &source),
                Ok(AppEvent::SessionRelationship {
                    parent_session_id,
                    child_session_id,
                    relationship,
                    ..
                }) if matches!(relationship.as_str(), "side" | "subagent") => {
                    hub.inherit_claude_auth_mode(&parent_session_id, &child_session_id);
                }
                // A sign-in ceremony completed: open the backend's new
                // credential era (spawns/reloads from here on report
                // under it; running sessions keep their birth era).
                Ok(AppEvent::BackendCredentialAccount { source, account }) => {
                    hub.observe_backend_account(&source, account);
                }
                Ok(AppEvent::SessionEnded { session_id, .. }) => hub.remove(&session_id),
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

/// Activity events that must resolve to the same non-current checkout
/// before the probe target switches to it (mild anti-flap hysteresis; the
/// same threshold applies to switching back to the registered root).
const LOCUS_SWITCH_SIGHTINGS: u32 = 2;

/// Resolve the git checkout containing `path`: the nearest ancestor with a
/// `.git` entry — a directory for ordinary checkouts, a FILE for linked
/// worktrees — via pure filesystem stats (no subprocess). `None` when no
/// ancestor is a checkout. The leaf itself may not exist yet (a write
/// about to create it): nonexistent components simply don't match and the
/// walk climbs on.
fn resolve_git_checkout_root(path: &Path) -> Option<PathBuf> {
    let mut current = Some(path);
    while let Some(dir) = current {
        if dir.join(".git").symlink_metadata().is_ok() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

/// Where a registry entry came from — the probe-cadence discriminator.
///
/// `Live` entries (launch/resume registrations, the primary seed, or
/// restored entries upgraded by live bus evidence) ride the full periodic
/// cadence. `Restored` entries (the boot scan over the on-disk session
/// store) are probed ONCE, to paint the idle session card's git chips
/// with boot-instant state, and then left alone: until something live
/// touches the session, its card renders as a pre-boot ghost whose
/// vitals the dashboard already refuses to present as live claims, so a
/// standing cadence would spend git subprocesses on chips no surface
/// shows as current (observed live 2026-08-01: two daemons statusing
/// ~16 distinct checkouts every tick, the large majority for sessions
/// whose cards render Ended/Died). Any live evidence — a launch/resume
/// registration, observed file activity, a backend cwd or VCS announce —
/// upgrades the entry to `Live` and full cadence.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetOrigin {
    Live,
    /// `painted` flips after the one-shot boot probe attempt, success or
    /// failure — a restored checkout that stopped existing must not be
    /// re-spawned against every tick either.
    Restored {
        painted: bool,
    },
}

/// One session's probe target: the registered root (the session's durable
/// identity — never lost) plus the activity-locus overlay.
struct GitTarget {
    registered_root: PathBuf,
    /// Checkout the session's recent write activity resolved into, when it
    /// differs from the registered root's checkout. Overrides the probe
    /// target while set; cleared when activity returns home or the locus
    /// stops probing (worktree deleted).
    active_locus: Option<PathBuf>,
    /// Pending switch: (proposed override, activity events seen). A `None`
    /// proposal is "switch back to the registered root". Reset whenever an
    /// event confirms the current target instead.
    candidate: Option<(Option<PathBuf>, u32)>,
    /// Probe-cadence class (see [`TargetOrigin`]).
    origin: TargetOrigin,
}

impl GitTarget {
    fn new(registered_root: PathBuf) -> Self {
        Self {
            registered_root,
            active_locus: None,
            candidate: None,
            origin: TargetOrigin::Live,
        }
    }

    fn new_restored(registered_root: PathBuf) -> Self {
        Self {
            origin: TargetOrigin::Restored { painted: false },
            ..Self::new(registered_root)
        }
    }

    fn effective(&self) -> PathBuf {
        self.active_locus
            .clone()
            .unwrap_or_else(|| self.registered_root.clone())
    }

    /// Fold one activity event's write paths into the locus state.
    /// Relative paths and paths outside any checkout are ignored; each
    /// distinct checkout counts once per event, so a burst of writes in
    /// one batch is a single sighting.
    fn observe_write_activity(&mut self, paths: &[String]) {
        let home_checkout = resolve_git_checkout_root(&self.registered_root);
        let mut seen_this_event: Vec<PathBuf> = Vec::new();
        for path in paths {
            let path = Path::new(path);
            if !path.is_absolute() {
                continue;
            }
            let Some(checkout) = resolve_git_checkout_root(path) else {
                continue;
            };
            if seen_this_event.contains(&checkout) {
                continue;
            }
            seen_this_event.push(checkout.clone());
            let proposal = if Some(&checkout) == home_checkout.as_ref() {
                None
            } else {
                Some(checkout)
            };
            if proposal == self.active_locus {
                // Activity confirms the current target — most-recent-wins
                // means a stale candidate no longer represents the recent
                // trend, so drop it.
                self.candidate = None;
                continue;
            }
            match &mut self.candidate {
                Some((candidate, sightings)) if *candidate == proposal => {
                    *sightings += 1;
                    if *sightings >= LOCUS_SWITCH_SIGHTINGS {
                        self.active_locus = proposal;
                        self.candidate = None;
                    }
                }
                _ => self.candidate = Some((proposal, 1)),
            }
        }
    }

    /// Seed the locus from a FIRST-HAND statement of the session's working
    /// directory — a resumed transcript's recorded cwd, the backend's own
    /// init echo. Unlike [`Self::observe_write_activity`] this is not a
    /// heuristic over tool traffic, so it applies immediately: no
    /// sightings threshold, and a statement matching the registered root's
    /// checkout clears any override the same way. A cwd outside any git
    /// checkout says nothing about where to probe and changes nothing
    /// (the registered root remains the fallback identity).
    fn seed_locus(&mut self, cwd: &Path) {
        let Some(checkout) = resolve_git_checkout_root(cwd) else {
            return;
        };
        let home_checkout = resolve_git_checkout_root(&self.registered_root);
        self.candidate = None;
        self.active_locus = if Some(&checkout) == home_checkout.as_ref() {
            None
        } else {
            Some(checkout)
        };
    }
}

/// Live registry of (session id → working dir) git-probe targets. The
/// daemon seeds the primary session at startup; the session supervisor
/// registers every managed session at launch — which is what puts the
/// dirty-count / merge-parity / unpushed rows on dashboard-spawned
/// sessions and on projectless daemons (whose primary has no repo) —
/// and a boot-time scan restores targets for the store's non-ended
/// sessions (`session_vitals_restore::restore_session_vitals_at_boot`) so idle
/// session windows keep their chips across daemon restarts — painted
/// once at boot, then off-cadence until live evidence upgrades them
/// (see [`TargetOrigin`]).
/// `SessionEnded` prunes entries, so a handle owner only has to register.
///
/// Each entry also tracks the session's activity locus: write paths from
/// `AppEvent::SessionFileActivity` that resolve inside a different git
/// checkout retarget the probe (see [`GitTarget`]), so the git chip shows
/// the checkout actually being worked in — e.g. a nested worktree the
/// session entered by absolute path without registering it.
#[derive(Clone, Default)]
pub struct GitVitalsTargets {
    targets: Arc<Mutex<HashMap<String, GitTarget>>>,
}

impl GitVitalsTargets {
    /// Register (or retarget) a session's git probe root. No-ops on empty
    /// ids so callers can pass through unresolved values unchecked.
    /// Re-registering resets any activity-locus override — registration is
    /// an explicit statement of where the session lives.
    pub fn register(&self, session_id: &str, cwd: PathBuf) {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return;
        }
        self.targets
            .lock()
            .expect("git vitals targets lock")
            .insert(session_id.to_string(), GitTarget::new(cwd));
    }

    /// Register a session RESTORED from the on-disk session store at
    /// daemon boot, unless the id already has a live registration —
    /// launch/resume registrations (and the primary seed) carry the
    /// freshest root and an explicit statement of where the session
    /// lives, so the restore scan must never clobber one or reset its
    /// activity locus. The entry enters at [`TargetOrigin::Restored`]:
    /// one boot paint, then no standing cadence until live evidence
    /// upgrades it. Returns whether the target was inserted.
    pub fn register_restored(&self, session_id: &str, cwd: PathBuf) -> bool {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return false;
        }
        match self
            .targets
            .lock()
            .expect("git vitals targets lock")
            .entry(session_id.to_string())
        {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(GitTarget::new_restored(cwd));
                true
            }
        }
    }

    pub fn remove(&self, session_id: &str) {
        self.targets
            .lock()
            .expect("git vitals targets lock")
            .remove(session_id.trim());
    }

    /// Effective probe targets: the activity locus where one is active,
    /// the registered root otherwise. The FULL registry view — restored
    /// entries included — for identity resolution (the maintainer's
    /// alias walks) and read-side lookups; the periodic prober draws
    /// from [`Self::snapshot_probe`] and the radar from
    /// [`Self::snapshot_live`] instead.
    pub fn snapshot(&self) -> Vec<(String, PathBuf)> {
        self.targets
            .lock()
            .expect("git vitals targets lock")
            .iter()
            .map(|(id, target)| (id.clone(), target.effective()))
            .collect()
    }

    /// The periodic prober's tick domain: every live entry, plus each
    /// restored entry that still owes its one-shot boot paint.
    pub fn snapshot_probe(&self) -> Vec<(String, PathBuf)> {
        self.targets
            .lock()
            .expect("git vitals targets lock")
            .iter()
            .filter(|(_, target)| target.origin != TargetOrigin::Restored { painted: true })
            .map(|(id, target)| (id.clone(), target.effective()))
            .collect()
    }

    /// Live entries only — the coordination radar's scan domain. Overlap
    /// detection covers sessions being WORKED (§2.8's supervised set);
    /// boot-restored ghosts contribute no observed working set until
    /// live evidence upgrades them.
    pub fn snapshot_live(&self) -> Vec<(String, PathBuf)> {
        self.targets
            .lock()
            .expect("git vitals targets lock")
            .iter()
            .filter(|(_, target)| target.origin == TargetOrigin::Live)
            .map(|(id, target)| (id.clone(), target.effective()))
            .collect()
    }

    /// The periodic prober finished this session's probe attempt: a
    /// restored entry's one-shot boot paint is now spent, whatever the
    /// outcome (no-op for live entries and unregistered ids).
    fn mark_probed(&self, session_id: &str) {
        let mut targets = self.targets.lock().expect("git vitals targets lock");
        if let Some(target) = targets.get_mut(session_id.trim()) {
            if let TargetOrigin::Restored { painted } = &mut target.origin {
                *painted = true;
            }
        }
    }

    /// Live evidence arrived on the bus for this session — observed file
    /// activity, a backend cwd or VCS announce: upgrade a restored entry
    /// to full probe cadence (no-op for live entries and unregistered
    /// ids). Launch/resume lanes upgrade through [`Self::register`],
    /// which overwrites the entry outright.
    fn mark_live(&self, session_id: &str) {
        let mut targets = self.targets.lock().expect("git vitals targets lock");
        if let Some(target) = targets.get_mut(session_id.trim()) {
            target.origin = TargetOrigin::Live;
        }
    }

    /// One session's effective probe target — the checkout the dirty chip
    /// is counting right now (activity locus when one is active, else the
    /// registered root). Read-side lanes (the Changes tab's working-tree
    /// list) resolve through this so they state the SAME checkout as the
    /// chip; `None` for unregistered ids.
    pub fn effective_for(&self, session_id: &str) -> Option<PathBuf> {
        self.targets
            .lock()
            .expect("git vitals targets lock")
            .get(session_id.trim())
            .map(|target| target.effective())
    }

    /// Fold a session's write activity into its locus state (no-op for
    /// unregistered ids).
    fn observe_write_activity(&self, session_id: &str, paths: &[String]) {
        let mut targets = self.targets.lock().expect("git vitals targets lock");
        if let Some(target) = targets.get_mut(session_id.trim()) {
            target.observe_write_activity(paths);
        }
    }

    /// Seed a session's activity locus from a first-hand working-directory
    /// statement (see [`GitTarget::seed_locus`]) — the launch/resume path
    /// calls this right after [`Self::register`] so the FIRST probe tick
    /// already measures the checkout the backend actually works in, and
    /// the backend's own cwd echo re-seeds it live. No-op for
    /// unregistered ids.
    pub fn seed_locus(&self, session_id: &str, cwd: &Path) {
        let mut targets = self.targets.lock().expect("git vitals targets lock");
        if let Some(target) = targets.get_mut(session_id.trim()) {
            target.seed_locus(cwd);
        }
    }

    /// The active locus stopped probing (worktree deleted, repo gone):
    /// fall back to the registered root. Returns the root to re-probe when
    /// `failed_target` was indeed the session's active locus.
    fn demote_locus(&self, session_id: &str, failed_target: &Path) -> Option<PathBuf> {
        let mut targets = self.targets.lock().expect("git vitals targets lock");
        let target = targets.get_mut(session_id.trim())?;
        if target.active_locus.as_deref() != Some(failed_target) {
            return None;
        }
        target.active_locus = None;
        target.candidate = None;
        Some(target.registered_root.clone())
    }
}

/// The daemon's live git-target registry, published once at startup for
/// read-side lanes that must state the same checkout the vitals prober
/// probes (the Changes tab's working-tree list — see
/// `web_gateway::routes_sessions`). Same precedent as
/// `file_watcher`'s live-watcher registry: request handlers have no
/// path to the startup wiring, so the edge publishes and the transport
/// edge reads. Tests never publish — resolution seams take the registry
/// as a parameter and inject their own.
static PUBLISHED_GIT_TARGETS: OnceLock<GitVitalsTargets> = OnceLock::new();

/// Publish the daemon's live registry (first publisher wins; the daemon
/// startup paths create exactly one registry per process).
pub fn publish_git_vitals_targets(registry: &GitVitalsTargets) {
    let _ = PUBLISHED_GIT_TARGETS.set(registry.clone());
}

/// The published live registry, when a daemon startup path wired one.
pub fn published_git_vitals_targets() -> Option<&'static GitVitalsTargets> {
    PUBLISHED_GIT_TARGETS.get()
}

/// One tick's working-tree status harvest, published by the vitals
/// producer over a `watch` channel for same-cadence consumers — the
/// coordination radar's observed working sets ride the SAME
/// `git status` invocations as the session chips instead of spawning
/// their own (one status per checkout per tick, daemon-wide).
///
/// `dirty_by_toplevel`: per probed checkout toplevel, the status run's
/// entry paths — `None` records that the status probe FAILED there this
/// tick, so consumers state nothing rather than something stale.
/// `toplevel_by_cwd`: the cwd → toplevel resolutions the tick performed
/// (consumers skip their own `rev-parse` spawns).
/// `seq` increments per tick: a consumer that already saw this seq
/// holds no fresher data than its own last look and should fall back
/// to probing rather than re-reading a stalled ledger.
#[derive(Clone, Default)]
pub struct GitStatusLedger {
    pub seq: u64,
    pub dirty_by_toplevel: Arc<HashMap<PathBuf, Option<BTreeSet<String>>>>,
    pub toplevel_by_cwd: Arc<HashMap<PathBuf, PathBuf>>,
}

/// The per-tick accumulation behind [`GitStatusLedger`] (unshared: the
/// tick fills plain maps and Arcs them once at publish).
#[derive(Default)]
struct TickLedger {
    dirty_by_toplevel: HashMap<PathBuf, Option<BTreeSet<String>>>,
    toplevel_by_cwd: HashMap<PathBuf, PathBuf>,
}

/// Probe `cwd` through the per-tick cache, keyed by checkout TOPLEVEL:
/// sessions sharing a checkout (the common shape once restored sessions
/// register at boot — many idle sessions per project root, or the root
/// and a subdirectory of one checkout) pay for one probe per tick
/// instead of one per session. Git state is a pure function of the
/// checkout within a tick, so the shared result is exact; linked
/// worktrees have distinct toplevels and correctly keep their own
/// probes. Paths outside any checkout cache their miss under the raw
/// path.
async fn probe_cached(
    prober: &mut GitVitalsProber,
    tick_cache: &mut HashMap<PathBuf, Option<SessionGitVitals>>,
    ledger: &mut TickLedger,
    cwd: &Path,
) -> Option<SessionGitVitals> {
    if let Some(cached) = tick_cache.get(cwd) {
        return cached.clone();
    }
    let Some(key) = prober.toplevel_for(cwd).await else {
        tick_cache.insert(cwd.to_path_buf(), None);
        return None;
    };
    ledger
        .toplevel_by_cwd
        .insert(cwd.to_path_buf(), key.clone());
    if let Some(cached) = tick_cache.get(&key) {
        return cached.clone();
    }
    // Re-resolves the toplevel through the prober's cache (no
    // subprocess) — keeps the drop-caches-on-failure path in one place.
    match prober.probe_resolved(cwd).await {
        Some((toplevel, vitals, dirty_paths)) => {
            ledger
                .dirty_by_toplevel
                .insert(toplevel.clone(), Some(dirty_paths));
            tick_cache.insert(toplevel, Some(vitals.clone()));
            Some(vitals)
        }
        None => {
            // Status failed (or the checkout vanished): the ledger
            // records the failure so consumers claim nothing here.
            ledger.dirty_by_toplevel.insert(key.clone(), None);
            tick_cache.insert(key, None);
            None
        }
    }
}

/// Vitals producer: spawns the cache listener and runs the periodic git
/// prober over the live target registry (seeded with the primary session,
/// fed by the session supervisor as sessions launch). All emission flows
/// through the change-detecting hub; the session log persists each
/// emission so reconnecting frontends replay the latest.
///
/// The seed may be empty: the cache/limits sections are usage-driven and
/// backend-agnostic, so the listener runs wherever a bus exists — a
/// projectless daemon still reports cache and rate-limit vitals for every
/// session; only the git segment needs a repo target.
///
/// `limit_store` (production: [`account_limit_store_path`]) makes the
/// per-account rate-limit window store survive restarts: restored here,
/// rewritten on change. `None` keeps the store memory-only.
///
/// The returned `watch` receiver carries the per-tick
/// [`GitStatusLedger`] — the status harvest same-cadence consumers (the
/// coordination radar) read instead of spawning their own `git status`
/// per checkout.
pub fn spawn_session_vitals_producer(
    bus: EventBus,
    seed_targets: Vec<(String, PathBuf)>,
    limit_store: Option<PathBuf>,
) -> (
    GitVitalsTargets,
    tokio::sync::watch::Receiver<GitStatusLedger>,
    tokio::task::JoinHandle<()>,
) {
    let registry = GitVitalsTargets::default();
    for (session_id, cwd) in seed_targets {
        registry.register(&session_id, cwd);
    }
    let hub = SessionVitalsHub::with_limit_store(bus.clone(), limit_store);
    let wake = Arc::new(tokio::sync::Notify::new());
    let _cache_listener = spawn_cache_vitals_listener(bus.clone(), hub.clone());
    let _target_maintainer =
        spawn_git_target_maintainer(bus, registry.clone(), hub.clone(), wake.clone());
    let (status_tx, status_rx) = tokio::sync::watch::channel(GitStatusLedger::default());
    let handle = tokio::spawn({
        let registry = registry.clone();
        async move {
            let mut prober = GitVitalsProber::default();
            let mut tick_seq: u64 = 0;
            let mut prev_empty = false;
            loop {
                // Live targets every tick; restored targets exactly once
                // (the boot paint) until live evidence upgrades them —
                // see [`TargetOrigin`]. When there are zero live targets on
                // consecutive ticks, skip advancing `tick_seq` and replacing
                // the watch value so idle daemons don't wake `coordination::radar`
                // every 5 s with empty ledgers.
                let targets = registry.snapshot_probe();
                let is_empty = targets.is_empty();
                if !is_empty || !prev_empty {
                    let mut tick_cache: HashMap<PathBuf, Option<SessionGitVitals>> = HashMap::new();
                    let mut tick_ledger = TickLedger::default();
                    for (session_id, cwd) in targets {
                        let mut probed =
                            probe_cached(&mut prober, &mut tick_cache, &mut tick_ledger, &cwd)
                                .await;
                        if probed.is_none() {
                            // A dead activity locus (worktree deleted, checkout
                            // gone) falls back to the registered root in the
                            // same tick so the chip never blanks.
                            if let Some(root) = registry.demote_locus(&session_id, &cwd) {
                                probed = probe_cached(
                                    &mut prober,
                                    &mut tick_cache,
                                    &mut tick_ledger,
                                    &root,
                                )
                                .await;
                            }
                        }
                        hub.apply(&session_id, |vitals| vitals.git = probed);
                        registry.mark_probed(&session_id);
                    }
                    tick_seq += 1;
                    status_tx.send_replace(GitStatusLedger {
                        seq: tick_seq,
                        dirty_by_toplevel: Arc::new(tick_ledger.dirty_by_toplevel),
                        toplevel_by_cwd: Arc::new(tick_ledger.toplevel_by_cwd),
                    });
                }
                prev_empty = is_empty;
                // Wait out the cadence, or probe immediately when the
                // maintainer sees a backend VCS notice. `Notify` holds at
                // most one stored permit, so a burst of notices (a merge
                // announcing commit+merge back-to-back) coalesces into one
                // early tick instead of queueing probe storms.
                tokio::select! {
                    _ = tokio::time::sleep(PROBE_INTERVAL) => {}
                    _ = wake.notified() => {}
                }
            }
        }
    });
    (registry, status_rx, handle)
}

/// Bus maintenance for the git-target registry:
///
/// - `SessionEnded` prunes targets — mirrors the cache listener's hygiene
///   so registered sessions never leak probe work past their lifetime.
/// - `SessionFileActivity` folds a session's structured write paths into
///   its activity-locus state, retargeting the probe when the work moved
///   into a different checkout (see [`GitTarget::observe_write_activity`]).
/// - `SessionCwdAnnounced` seeds the locus from the backend's own
///   working-directory statement (Claude Code's `system:init` echo, Codex/Kimi
///   applied thread settings) — authoritative, so it retargets
///   immediately (see [`GitTarget::seed_locus`]).
/// - `SessionVcsActivity` (a backend's own commit/push/merge/rebase
///   notice) seeds the locus the same first-hand way when it carries a
///   cwd, then wakes the prober so the chip reflects the operation now
///   instead of on the next cadence tick.
///
/// Resolution runs through the hub's alias map both ways: resume lanes
/// register the live (backend-native) id while events may carry the
/// wrapper id, and vice versa.
fn spawn_git_target_maintainer(
    bus: EventBus,
    registry: GitVitalsTargets,
    hub: Arc<SessionVitalsHub>,
    wake: Arc<tokio::sync::Notify>,
) -> tokio::task::JoinHandle<()> {
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(AppEvent::SessionEnded { session_id, .. }) => {
                    registry.remove(&session_id);
                    let ended = hub.resolve(&session_id);
                    for (id, _) in registry.snapshot() {
                        if hub.resolve(&id) == ended {
                            registry.remove(&id);
                        }
                    }
                }
                Ok(AppEvent::SessionFileActivity {
                    session_id: Some(session_id),
                    paths,
                }) => {
                    let canonical = hub.resolve(&session_id);
                    for (id, _) in registry.snapshot() {
                        if hub.resolve(&id) == canonical {
                            // A session writing files is live: a restored
                            // entry rejoins the probe cadence.
                            registry.mark_live(&id);
                            registry.observe_write_activity(&id, &paths);
                        }
                    }
                }
                Ok(AppEvent::SessionCwdAnnounced {
                    session_id: Some(session_id),
                    cwd,
                }) => {
                    let canonical = hub.resolve(&session_id);
                    for (id, _) in registry.snapshot() {
                        if hub.resolve(&id) == canonical {
                            // A backend announcing its cwd is live — this
                            // is also how readopted sessions (which skip
                            // the launch/resume registration lane) rejoin
                            // the probe cadence: every backend re-announces
                            // on adoption.
                            registry.mark_live(&id);
                            registry.seed_locus(&id, Path::new(&cwd));
                        }
                    }
                }
                Ok(AppEvent::SessionVcsActivity {
                    session_id: Some(session_id),
                    cwd,
                    ..
                }) => {
                    // First-hand like SessionCwdAnnounced: the backend
                    // states where it just committed/pushed, so the probe
                    // follows even if no prior signal moved the locus.
                    if let Some(cwd) = cwd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                        let canonical = hub.resolve(&session_id);
                        for (id, _) in registry.snapshot() {
                            if hub.resolve(&id) == canonical {
                                // A backend reporting its own VCS
                                // operation is live.
                                registry.mark_live(&id);
                                registry.seed_locus(&id, Path::new(cwd));
                            }
                        }
                    }
                    wake.notify_one();
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}
