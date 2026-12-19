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

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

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
pub(crate) const GIT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run one git subprocess under the anti-wedge guards: `kill_on_drop` so
/// a timed-out child is reaped instead of orphaned, and `timeout` so no
/// single invocation can stall the producer loop. `None` on spawn failure
/// or timeout — callers treat both like the command failing.
/// `pub(crate)`: shared with the coordination radar (same guards, same
/// reasons — its detection tick must survive a wedged checkout).
pub(crate) async fn run_git(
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
pub(crate) const GIT_STATUS_ARGS: [&str; 4] = [
    "--no-optional-locks",
    "status",
    "--porcelain=v2",
    "--branch",
];

/// How one working-tree entry differs from HEAD, collapsed to the
/// Changes-tab kind vocabulary (created / modified / deleted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitStatusEntryKind {
    Created,
    Modified,
    Deleted,
}

/// One non-header line of `git status --porcelain=v2` — the per-file
/// truth behind the `dirty_files` count. The count IS `entries.len()`,
/// so a consumer listing these can never disagree with a consumer
/// counting them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitStatusEntry {
    /// Path relative to the checkout toplevel (the rename *target* for
    /// rename entries — one line per rename, matching the count). Git's
    /// C-style quoting is undone; an untracked directory keeps its
    /// trailing `/` (git spends one line on the whole directory).
    pub(crate) path: String,
    pub(crate) kind: GitStatusEntryKind,
}

/// Facts one `git status --porcelain=v2 --branch` run yields — the
/// collapsed replacement for the old separate branch / dirty-count /
/// upstream-verify / unpushed-count subprocess chain.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StatusFacts {
    /// `branch.head`, mapped to the spellings the old
    /// `rev-parse --abbrev-ref HEAD` emitted: `HEAD` when detached, empty
    /// on an unborn branch (where the old probe failed).
    pub(crate) branch: String,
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
    pub(crate) entries: Vec<GitStatusEntry>,
}

impl StatusFacts {
    /// The vitals dirty count, derived from the entry list — the chip's
    /// number and the Changes tab's row count are the same length.
    pub(crate) fn dirty_files(&self) -> u32 {
        self.entries.len() as u32
    }
}

/// Undo git's C-style path quoting (`core.quotePath` wraps paths with
/// special or non-ASCII bytes in `"…"` with backslash escapes). Unquoted
/// paths pass through untouched; a malformed quoted path falls back to
/// the raw spelling rather than dropping the entry.
pub(crate) fn unquote_git_path(raw: &str) -> String {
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

pub(crate) fn parse_status_v2(output: &str) -> StatusFacts {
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
pub(crate) fn git_working_tree_status(root: &Path) -> Option<StatusFacts> {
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
pub(crate) struct GitVitalsProber {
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
    pub(crate) async fn probe(&mut self, cwd: &Path) -> Option<SessionGitVitals> {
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
pub(crate) struct SessionVitalsHub {
    pub(crate) bus: EventBus,
    pub(crate) sessions: Mutex<HashMap<String, SessionVitals>>,
    /// alias id → canonical id, fed by `SessionIdentity` (native →
    /// wrapper). Chains are flattened at link time so `resolve` is one
    /// hop in practice; the hop cap is a cycle guard only.
    pub(crate) aliases: Mutex<HashMap<String, String>>,
    /// canonical id → the (backend source, credential era) the session
    /// was spawned or last credential-reloaded under, fed by
    /// `SessionIdentity` (every backend process announce — spawns AND
    /// reload respawns re-key here). Membership key for the era-scoped
    /// limits fold; native sessions never appear here.
    pub(crate) session_sources: Mutex<HashMap<String, SessionAccountMembership>>,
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
    pub(crate) account_limits: Mutex<HashMap<String, SourceLimitEras>>,
    /// Per backend source: the era new members join (the credential
    /// store's account as of the last observed sign-in ceremony), plus
    /// the mint counter for label-less eras. Persisted with the window
    /// store so restored sessions rejoin the right era after a restart.
    pub(crate) backend_accounts: Mutex<BackendAccountEras>,
    /// Daemon state file the account window store persists to (see
    /// `session_vitals_restore::account_limit_store`) so a restart keeps
    /// the account's last known windows; `None` disables persistence
    /// (unit tests, embedded producers).
    pub(crate) limit_store: Option<PathBuf>,
}

/// Credential-era key inside one backend source: the account label a
/// window or session belongs to. `None` is the unattributed era —
/// credentials the daemon never observed a sign-in for (pre-ceremony
/// spawns, legacy persisted stores). At most one unattributed era exists
/// per source, so daemon-unmediated credential swaps still fold together
/// — the irreducible limit of an identity-less wire.
pub(crate) type AccountEra = Option<String>;

/// One source's window stores, era-keyed. `BTreeMap` for deterministic
/// persist order (unattributed first, then labels ascending).
pub(crate) type SourceLimitEras =
    std::collections::BTreeMap<AccountEra, std::collections::BTreeMap<String, SessionLimitWindow>>;

/// A session's account-fold membership: the backend it reports for and
/// the credential era it was handed at its last process announce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionAccountMembership {
    pub(crate) source: String,
    pub(crate) account: AccountEra,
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
pub(crate) fn is_minted_era_label(label: &str) -> bool {
    label
        .strip_prefix("era-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// The per-source current-era registry (see
/// [`SessionVitalsHub::observe_backend_account`]).
#[derive(Debug, Default)]
pub(crate) struct BackendAccountEras {
    /// source → the era new spawns/reloads join. An absent key means the
    /// unattributed era is current (no sign-in observed yet).
    pub(crate) current: HashMap<String, AccountEra>,
    /// Monotonic mint counter for label-less eras ("era-N"): a sign-in
    /// whose probe stated no account still changed the credential store,
    /// and folding on as if nothing happened is the chimera this keying
    /// exists to prevent.
    pub(crate) seq: u64,
}

impl SessionVitalsHub {
    /// Persistence-free hub — the unit-test constructor (production goes
    /// through [`Self::with_limit_store`]).
    #[cfg(test)]
    pub(crate) fn new(bus: EventBus) -> Arc<Self> {
        Self::with_limit_store(bus, None)
    }

    /// Hub with rate-limit window persistence: `limit_store` (when set) is
    /// read once here — restoring the accounts' last known windows — and
    /// rewritten whenever a report changes an account store. Stale
    /// restores stay honest downstream: every window keeps its
    /// `observed_at_epoch`, and the frontends' reset-rollover degradation
    /// already refuses to present a lapsed window as current.
    pub(crate) fn with_limit_store(bus: EventBus, limit_store: Option<PathBuf>) -> Arc<Self> {
        let restored = limit_store
            .as_deref()
            .map(crate::session_vitals_restore::load_account_limit_store)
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
    pub(crate) fn resolve(&self, session_id: &str) -> String {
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

    pub(crate) fn recover_claude_auth_mode(&self, session_id: &str, mode: ClaudeAuthMode) {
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
    pub(crate) fn record_membership(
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
    pub(crate) fn observe_backend_account(&self, source: &str, label: Option<String>) {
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
    pub(crate) fn apply_rate_limit_windows(
        &self,
        session_id: &str,
        windows: Vec<SessionLimitWindow>,
    ) {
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

    pub(crate) fn apply(&self, session_id: &str, update: impl FnOnce(&mut SessionVitals)) {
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
    pub(crate) fn apply_config_facts(&self, session_id: &str, update: SessionConfigVitals) {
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
pub(crate) fn spawn_cache_vitals_listener(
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
/// sessions (see [`register_restored_session_targets`]) so idle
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
pub(crate) struct GitVitalsTargets {
    targets: Arc<Mutex<HashMap<String, GitTarget>>>,
}

impl GitVitalsTargets {
    /// Register (or retarget) a session's git probe root. No-ops on empty
    /// ids so callers can pass through unresolved values unchecked.
    /// Re-registering resets any activity-locus override — registration is
    /// an explicit statement of where the session lives.
    pub(crate) fn register(&self, session_id: &str, cwd: PathBuf) {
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
    pub(crate) fn register_restored(&self, session_id: &str, cwd: PathBuf) -> bool {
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

    pub(crate) fn remove(&self, session_id: &str) {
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
    pub(crate) fn snapshot(&self) -> Vec<(String, PathBuf)> {
        self.targets
            .lock()
            .expect("git vitals targets lock")
            .iter()
            .map(|(id, target)| (id.clone(), target.effective()))
            .collect()
    }

    /// The periodic prober's tick domain: every live entry, plus each
    /// restored entry that still owes its one-shot boot paint.
    pub(crate) fn snapshot_probe(&self) -> Vec<(String, PathBuf)> {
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
    pub(crate) fn snapshot_live(&self) -> Vec<(String, PathBuf)> {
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
    pub(crate) fn effective_for(&self, session_id: &str) -> Option<PathBuf> {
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
    pub(crate) fn seed_locus(&self, session_id: &str, cwd: &Path) {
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
pub(crate) fn publish_git_vitals_targets(registry: &GitVitalsTargets) {
    let _ = PUBLISHED_GIT_TARGETS.set(registry.clone());
}

/// The published live registry, when a daemon startup path wired one.
pub(crate) fn published_git_vitals_targets() -> Option<&'static GitVitalsTargets> {
    PUBLISHED_GIT_TARGETS.get()
}

/// Register git-probe targets for sessions RESTORED from the on-disk
/// session store (`<home>/.intendant/logs`) — the daemon-boot
/// complement to the supervisor's launch/resume registration. Without
/// it a restart empties the registry, and idle session windows lose
/// their git/health chips until the next resume touches them. Restored
/// targets are painted once and then rest off-cadence until live
/// evidence upgrades them (see [`TargetOrigin`]).
///
/// The candidate walk (scope, recency cap, worktree-checkout roots)
/// lives in [`crate::session_vitals_restore::restored_session_candidates`]
/// — shared with the boot vitals hydrator so both restore lanes cover
/// exactly the same sessions. Registration is insert-if-absent so the
/// primary seed and any launch/resume racing the scan keep their
/// fresher roots.
///
/// Returns how many sessions were registered. Synchronous filesystem
/// walk. Production boots through
/// `session_vitals_restore::restore_session_vitals_at_boot`, which runs
/// this same registration over one shared walk; this wrapper remains the
/// registration contract's test seam.
#[cfg(test)]
pub(crate) fn register_restored_session_targets(home: &Path, registry: &GitVitalsTargets) -> usize {
    crate::session_vitals_restore::restored_session_candidates(home)
        .into_iter()
        .filter(|candidate| {
            registry.register_restored(&candidate.session_id, candidate.root.clone())
        })
        .count()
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
pub(crate) struct GitStatusLedger {
    pub(crate) seq: u64,
    pub(crate) dirty_by_toplevel: Arc<HashMap<PathBuf, Option<BTreeSet<String>>>>,
    pub(crate) toplevel_by_cwd: Arc<HashMap<PathBuf, PathBuf>>,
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
/// `limit_store` (production:
/// [`crate::session_vitals_restore::account_limit_store_path`]) makes the
/// per-account rate-limit window store survive restarts: restored here,
/// rewritten on change. `None` keeps the store memory-only.
///
/// The returned `watch` receiver carries the per-tick
/// [`GitStatusLedger`] — the status harvest same-cadence consumers (the
/// coordination radar) read instead of spawning their own `git status`
/// per checkout.
pub(crate) fn spawn_session_vitals_producer(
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
            loop {
                let mut tick_cache: HashMap<PathBuf, Option<SessionGitVitals>> = HashMap::new();
                let mut tick_ledger = TickLedger::default();
                // Live targets every tick; restored targets exactly once
                // (the boot paint) until live evidence upgrades them —
                // see [`TargetOrigin`].
                for (session_id, cwd) in registry.snapshot_probe() {
                    let mut probed =
                        probe_cached(&mut prober, &mut tick_cache, &mut tick_ledger, &cwd).await;
                    if probed.is_none() {
                        // A dead activity locus (worktree deleted, checkout
                        // gone) falls back to the registered root in the
                        // same tick so the chip never blanks.
                        if let Some(root) = registry.demote_locus(&session_id, &cwd) {
                            probed =
                                probe_cached(&mut prober, &mut tick_cache, &mut tick_ledger, &root)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_vitals_restore::RESTORED_TARGET_CAP;

    fn sh(cwd: &Path, args: &[&str]) {
        let status = std::process::Command::new(args[0])
            .args(&args[1..])
            .current_dir(cwd)
            .status()
            .expect("spawn");
        assert!(status.success(), "command failed: {args:?}");
    }

    fn git_cmd(cwd: &Path, args: &[&str]) {
        let mut full = vec![
            "git",
            "-c",
            "user.email=t@e2e",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
        ];
        full.extend_from_slice(args);
        sh(cwd, &full);
    }

    #[test]
    fn git_version_gate_parses_common_formats() {
        assert!(git_version_at_least("git version 2.39.5", 2, 38));
        assert!(git_version_at_least("git version 2.38.0", 2, 38));
        assert!(!git_version_at_least("git version 2.37.9", 2, 38));
        assert!(git_version_at_least("git version 3.0.0", 2, 38));
        assert!(!git_version_at_least("garbage", 2, 38));
    }

    #[test]
    fn status_v2_parser_maps_branch_facts() {
        // The everyday shape: branch + resolving upstream + entries. Entry
        // lines count one per path — ordinary change, rename (one line in
        // v2, exactly as in v1), unmerged, untracked.
        let facts = parse_status_v2(concat!(
            "# branch.oid 2066c7d7db74e9e097ad8526b47c53a0fa0c39a9\n",
            "# branch.head main\n",
            "# branch.upstream origin/main\n",
            "# branch.ab +3 -1\n",
            "1 .M N... 100644 100644 100644 aaaa bbbb src/lib.rs\n",
            "2 R. N... 100644 100644 100644 cccc cccc R100 new.rs\told.rs\n",
            "u UU N... 100644 100644 100644 100644 dddd eeee ffff conflict.rs\n",
            "? scratch.txt\n",
        ));
        assert_eq!(facts.branch, "main");
        assert_eq!(
            facts.head_oid.as_deref(),
            Some("2066c7d7db74e9e097ad8526b47c53a0fa0c39a9")
        );
        assert_eq!(facts.upstream_ab, Some((3, 1)));
        assert_eq!(facts.dirty_files(), 4);
        // The count derives from the entry list — path + kind per line,
        // renames keyed by their target.
        let listed: Vec<(&str, GitStatusEntryKind)> = facts
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.kind))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("src/lib.rs", GitStatusEntryKind::Modified),
                ("new.rs", GitStatusEntryKind::Modified),
                ("conflict.rs", GitStatusEntryKind::Modified),
                ("scratch.txt", GitStatusEntryKind::Created),
            ]
        );

        // Upstream configured but its ref gone: git prints branch.upstream
        // without branch.ab — exactly the old failed `@{upstream}` verify,
        // so there is no unpushed statement.
        let facts = parse_status_v2(
            "# branch.oid 2066c7d7\n# branch.head main\n# branch.upstream origin/main\n",
        );
        assert_eq!(facts.upstream_ab, None);
        assert_eq!(facts.dirty_files(), 0);

        // Detached HEAD keeps the old `rev-parse --abbrev-ref` spelling.
        let facts = parse_status_v2("# branch.oid 2066c7d7\n# branch.head (detached)\n");
        assert_eq!(facts.branch, "HEAD");
        assert_eq!(facts.upstream_ab, None);

        // Unborn branch: the old probe's rev-parse failed, so the emitted
        // branch stays empty; there is no HEAD oid to key parity with.
        let facts = parse_status_v2("# branch.oid (initial)\n# branch.head main\n? f.txt\n");
        assert_eq!(facts.branch, "");
        assert_eq!(facts.head_oid, None);
        assert_eq!(facts.dirty_files(), 1);
    }

    #[test]
    fn status_v2_entry_kinds_and_quoting() {
        // Staged add / staged+worktree deletions map to created/deleted;
        // git's C-style quoting (spaces stay bare, specials escape) is
        // undone so entry paths match real files.
        let facts = parse_status_v2(concat!(
            "1 A. N... 000000 100644 100644 0000 aaaa fresh.rs\n",
            "1 .D N... 100644 100644 000000 aaaa aaaa gone.rs\n",
            "1 D. N... 100644 000000 000000 aaaa 0000 staged-gone.rs\n",
            "1 .M N... 100644 100644 100644 aaaa bbbb has space.rs\n",
            "? \"we\\ttab.rs\"\n",
            "? untracked-dir/\n",
        ));
        let listed: Vec<(&str, GitStatusEntryKind)> = facts
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.kind))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("fresh.rs", GitStatusEntryKind::Created),
                ("gone.rs", GitStatusEntryKind::Deleted),
                ("staged-gone.rs", GitStatusEntryKind::Deleted),
                ("has space.rs", GitStatusEntryKind::Modified),
                ("we\ttab.rs", GitStatusEntryKind::Created),
                ("untracked-dir/", GitStatusEntryKind::Created),
            ]
        );
        assert_eq!(facts.dirty_files(), listed.len() as u32);

        // Octal escapes decode to their bytes (non-ASCII paths under the
        // default core.quotePath).
        assert_eq!(unquote_git_path("\"caf\\303\\251.rs\""), "café.rs");
        assert_eq!(unquote_git_path("plain.rs"), "plain.rs");
    }

    /// Build a repo with a local bare `origin` whose `main` is pushed and
    /// tracked (upstream configured) — the shape the upstream/primary
    /// probes need, without any network. Returns the working checkout.
    fn repo_with_origin(root: &Path) -> PathBuf {
        let remote = root.join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git_cmd(root, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        git_cmd(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("a.txt"), "one\n").unwrap();
        git_cmd(&work, &["add", "."]);
        git_cmd(&work, &["commit", "-qm", "base"]);
        git_cmd(
            &work,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git_cmd(&work, &["push", "-q", "-u", "origin", "main"]);
        work
    }

    #[tokio::test]
    async fn probe_reports_upstream_unpushed_and_remote_primary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = repo_with_origin(dir.path());

        // In sync with the upstream: unpushed is a visible zero ("checked
        // and synced") and the primary comparison rides the remote ref.
        let mut prober = GitVitalsProber::default();
        let vitals = prober.probe(&work).await.expect("repo probes");
        assert_eq!(vitals.branch, "main");
        assert_eq!(vitals.primary_ref, "origin/main");
        assert_eq!(vitals.unpushed, Some(0));
        assert_eq!((vitals.ahead, vitals.behind), (0, 0));
        assert_eq!(vitals.merge_parity, "");
        assert_eq!(vitals.primary_unpushed, None, "on the primary itself");
        assert_eq!(
            vitals.checkout, "work",
            "vitals name the probed checkout's toplevel basename"
        );

        // A local commit: ahead of the upstream (unpushed) and of the
        // remote primary (ahead) by the same one commit.
        std::fs::write(work.join("b.txt"), "two\n").unwrap();
        git_cmd(&work, &["add", "."]);
        git_cmd(&work, &["commit", "-qm", "local work"]);
        let vitals = prober.probe(&work).await.expect("repo probes");
        assert_eq!(vitals.unpushed, Some(1));
        assert_eq!((vitals.ahead, vitals.behind), (1, 0));
        assert_eq!(vitals.merge_parity, "clean");

        // A branch without an upstream: unpushed hides entirely, while the
        // primary's own unpushed count appears (main is 1 ahead of its
        // upstream and the session is no longer on main).
        git_cmd(&work, &["checkout", "-qb", "feature"]);
        std::fs::write(work.join("c.txt"), "three\n").unwrap();
        git_cmd(&work, &["add", "."]);
        git_cmd(&work, &["commit", "-qm", "feature work"]);
        let vitals = prober.probe(&work).await.expect("repo probes");
        assert_eq!(vitals.branch, "feature");
        assert_eq!(vitals.unpushed, None, "no upstream, nothing to check");
        assert_eq!(vitals.primary_unpushed, Some(1));
        assert_eq!((vitals.ahead, vitals.behind), (2, 0));

        // Detached HEAD keeps the old rev-parse spelling.
        git_cmd(&work, &["checkout", "-q", "--detach"]);
        let vitals = prober.probe(&work).await.expect("repo probes");
        assert_eq!(vitals.branch, "HEAD");
        assert_eq!(vitals.unpushed, None);
    }

    #[tokio::test]
    async fn probe_fails_open_when_the_cached_primary_stops_resolving() {
        // A cached primary whose comparison ref no longer resolves
        // (remote-tracking ref pruned, branch deleted) must not degrade to
        // an affirmative `+0/−0` against a dead ref: the tick states NO
        // primary-relative claims (empty primary_ref → the frontend's
        // quiet "no primary" state) and drops the cache entry so the next
        // tick rediscovers honestly.
        let dir = tempfile::tempdir().expect("tempdir");
        let work = repo_with_origin(dir.path());

        let mut prober = GitVitalsProber::default();
        let toplevel = prober.toplevel_for(&work).await.expect("toplevel");
        prober.primary_cache.insert(
            toplevel.clone(),
            ("main".to_string(), "origin/pruned-away".to_string()),
        );

        let vitals = prober.probe(&work).await.expect("repo still probes");
        assert_eq!(
            vitals.primary_ref, "",
            "no affirmative divergence against a dead comparison ref"
        );
        assert_eq!((vitals.ahead, vitals.behind), (0, 0));
        assert_eq!(vitals.merge_parity, "");
        assert_eq!(
            vitals.primary_unpushed, None,
            "primary-relative counts stay silent on the failed tick"
        );
        assert_eq!(vitals.branch, "main", "checkout-local facts still report");
        assert!(
            !prober.primary_cache.contains_key(&toplevel),
            "the dead primary entry is dropped for rediscovery"
        );

        // The next tick rediscovers the real primary and the divergence
        // claims return.
        let vitals = prober.probe(&work).await.expect("repo probes");
        assert_eq!(vitals.primary_ref, "origin/main");
    }

    #[tokio::test]
    async fn left_right_divergence_mapping_pinned() {
        // Ahead 2 / behind 3 of the primary — asymmetric on purpose so a
        // swapped left/right mapping in the combined rev-list cannot pass.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        git_cmd(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-qm", "base"]);
        git_cmd(root, &["checkout", "-qb", "feature"]);
        for i in 0..2 {
            std::fs::write(root.join(format!("f{i}.txt")), "x\n").unwrap();
            git_cmd(root, &["add", "."]);
            git_cmd(root, &["commit", "-qm", "feature work"]);
        }
        git_cmd(root, &["checkout", "-q", "main"]);
        for i in 0..3 {
            std::fs::write(root.join(format!("m{i}.txt")), "x\n").unwrap();
            git_cmd(root, &["add", "."]);
            git_cmd(root, &["commit", "-qm", "main work"]);
        }
        git_cmd(root, &["checkout", "-q", "feature"]);

        let mut prober = GitVitalsProber::default();
        let vitals = prober.probe(root).await.expect("repo probes");
        assert_eq!(vitals.primary_ref, "main");
        assert_eq!(vitals.ahead, 2, "right column = commits only on HEAD");
        assert_eq!(
            vitals.behind, 3,
            "left column = commits only on the primary"
        );
        if merge_tree_supported() {
            assert_eq!(vitals.merge_parity, "clean", "disjoint files merge clean");
        }
    }

    #[tokio::test]
    async fn same_checkout_subdir_targets_share_one_probe_per_tick() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        git_cmd(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "one\n").unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-qm", "base"]);

        let mut prober = GitVitalsProber::default();
        let mut tick_cache: HashMap<PathBuf, Option<SessionGitVitals>> = HashMap::new();
        let at_root = probe_cached(
            &mut prober,
            &mut tick_cache,
            &mut TickLedger::default(),
            root,
        )
        .await;
        let at_subdir = probe_cached(
            &mut prober,
            &mut tick_cache,
            &mut TickLedger::default(),
            &root.join("src"),
        )
        .await;
        assert_eq!(at_root.as_ref().map(|g| g.branch.as_str()), Some("main"));
        assert_eq!(at_root, at_subdir, "one checkout, one shared result");
        assert_eq!(
            prober.checkout_probes, 1,
            "root and subdir share a single probe within the tick"
        );
        assert_eq!(tick_cache.len(), 1, "cached under the shared toplevel key");

        // Next tick: fresh per-tick cache, still one probe per checkout —
        // the path→toplevel resolutions are already cached.
        let mut next_tick: HashMap<PathBuf, Option<SessionGitVitals>> = HashMap::new();
        probe_cached(
            &mut prober,
            &mut next_tick,
            &mut TickLedger::default(),
            &root.join("src"),
        )
        .await;
        probe_cached(
            &mut prober,
            &mut next_tick,
            &mut TickLedger::default(),
            root,
        )
        .await;
        assert_eq!(prober.checkout_probes, 2);

        // Paths outside any checkout cache their per-tick miss under the
        // raw path and never reach a checkout probe.
        let outside = tempfile::tempdir().expect("tempdir");
        let mut tick: HashMap<PathBuf, Option<SessionGitVitals>> = HashMap::new();
        assert!(probe_cached(
            &mut prober,
            &mut tick,
            &mut TickLedger::default(),
            outside.path()
        )
        .await
        .is_none());
        assert!(probe_cached(
            &mut prober,
            &mut tick,
            &mut TickLedger::default(),
            outside.path()
        )
        .await
        .is_none());
        assert_eq!(prober.checkout_probes, 2);
        assert!(tick.contains_key(outside.path()), "miss cached per tick");
    }

    #[tokio::test]
    async fn primary_cache_invalidation_rediscovers_after_ref_loss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = repo_with_origin(dir.path());
        git_cmd(&work, &["checkout", "-qb", "feature"]);
        std::fs::write(work.join("b.txt"), "two\n").unwrap();
        git_cmd(&work, &["add", "."]);
        git_cmd(&work, &["commit", "-qm", "feature work"]);

        let mut prober = GitVitalsProber::default();
        let vitals = prober.probe(&work).await.expect("repo probes");
        assert_eq!(vitals.primary_ref, "origin/main");
        assert_eq!((vitals.ahead, vitals.behind), (1, 0));
        assert_eq!(prober.primary_cache.len(), 1, "discovery cached");

        // The remote-tracking ref vanishes (remote pruned): the cached
        // primary stops resolving. The failing tick states NO
        // primary-relative claims (fail open — an affirmative +0/−0
        // against a dead ref would read as "in sync") and invalidates
        // the entry...
        git_cmd(&work, &["update-ref", "-d", "refs/remotes/origin/main"]);
        let vitals = prober.probe(&work).await.expect("repo probes");
        assert_eq!(vitals.primary_ref, "", "no stale claim on the failed tick");
        assert_eq!((vitals.ahead, vitals.behind), (0, 0));
        assert!(
            prober.primary_cache.is_empty(),
            "failed rev-list drops the discovery cache entry"
        );

        // ...so the next tick rediscovers: local main is the primary now.
        let vitals = prober.probe(&work).await.expect("repo probes");
        assert_eq!(vitals.primary_ref, "main");
        assert_eq!((vitals.ahead, vitals.behind), (1, 0));
    }

    /// A git stand-in that hangs far longer than the probe timeout —
    /// proves the anti-wedge guard without a hung real git. Hermetic on
    /// the process ledger too: the unix script `exec`s its sleep so the
    /// pid `kill_on_drop` reaps IS the sleeper (no shell child to
    /// orphan), and the Windows sleeper self-bounds at ~3s.
    fn write_hanging_git_stub(dir: &Path) -> PathBuf {
        #[cfg(unix)]
        {
            let path = dir.join("hung-git.sh");
            std::fs::write(&path, "#!/bin/sh\nexec sleep 30\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
        #[cfg(windows)]
        {
            let path = dir.join("hung-git.bat");
            // `ping -n` is the canonical batch sleep (`timeout` refuses
            // the null stdin the probe runner hands its children); the
            // short count bounds any orphan outliving the killed cmd.exe.
            std::fs::write(&path, "@ping -n 4 127.0.0.1 > nul\r\n").unwrap();
            path
        }
    }

    #[tokio::test]
    async fn hung_git_times_out_and_fails_the_probe_promptly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stub = write_hanging_git_stub(dir.path());
        let mut prober = GitVitalsProber {
            git_program: stub.into(),
            probe_timeout: std::time::Duration::from_millis(200),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        assert!(
            prober.probe(dir.path()).await.is_none(),
            "hung git must fail the probe, not wedge it"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "the timeout bounds the probe: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn probe_reports_branch_dirty_and_divergence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        git_cmd(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-qm", "base"]);

        // Feature branch one commit ahead of main, plus a dirty file.
        git_cmd(root, &["checkout", "-qb", "feature"]);
        std::fs::write(root.join("b.txt"), "two\n").unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-qm", "feature work"]);
        std::fs::write(root.join("a.txt"), "one modified\n").unwrap();

        let mut prober = GitVitalsProber::default();
        let vitals = prober.probe(root).await.expect("git repo probes");
        assert_eq!(vitals.branch, "feature");
        assert_eq!(vitals.dirty_files, 1);
        assert_eq!(vitals.primary_ref, "main");
        assert_eq!(vitals.ahead, 1);
        assert_eq!(vitals.behind, 0);
        // One-sided divergence is trivially clean; no upstreams exist.
        assert_eq!(vitals.merge_parity, "clean");
        assert_eq!(vitals.unpushed, None);
        assert_eq!(vitals.primary_unpushed, None);

        // Non-repo directories probe to None (section hidden).
        let empty = tempfile::tempdir().expect("tempdir");
        assert!(prober.probe(empty.path()).await.is_none());
    }

    fn usage_with_sample(
        provider: &str,
        read: u64,
        creation: u64,
        uncached: u64,
        ttl: Option<u32>,
    ) -> ModelUsageSnapshot {
        ModelUsageSnapshot {
            provider: provider.to_string(),
            last_cache_read_tokens: read,
            last_cache_creation_tokens: creation,
            last_uncached_input_tokens: uncached,
            cache_ttl_seconds: ttl,
            ..Default::default()
        }
    }

    /// The context section's percentage: the snapshot's own figure is
    /// authoritative whenever it says anything, and the one inconsistent
    /// shape — the native rail's first-turn `budget_pct` 0.0 beside a
    /// real `tokens_used` (observed live: 4499 tokens / 200k window
    /// logged as 0.0%) — derives from the section's own tokens/window
    /// instead of claiming an empty context.
    #[test]
    fn context_usage_pct_derives_only_for_the_zero_with_tokens_shape() {
        let mut main = ModelUsageSnapshot {
            tokens_used: 4_499,
            context_window: 200_000,
            usage_pct: 0.0,
            ..Default::default()
        };
        let derived = context_usage_pct(&main);
        assert!(
            (derived - 2.2495).abs() < 0.001,
            "zero-with-tokens derives tokens/window, got {derived}"
        );

        // A stated percentage passes through verbatim — external
        // backends' own figures (managed context) know better.
        main.usage_pct = 41.5;
        assert_eq!(context_usage_pct(&main), 41.5);

        // No tokens (guarded earlier by the caller) and no window both
        // pass the snapshot's figure through unchanged.
        main.usage_pct = 0.0;
        main.tokens_used = 0;
        assert_eq!(context_usage_pct(&main), 0.0);
        main.tokens_used = 4_499;
        main.context_window = 0;
        assert_eq!(context_usage_pct(&main), 0.0);

        // A footprint past the window clamps via the effective window —
        // never above 100.
        main.context_window = 2_000;
        let clamped = context_usage_pct(&main);
        assert!((clamped - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn cache_vitals_hit_math_and_ttl_resolution() {
        // 90 read / 10 fresh → 90% hit; explicit flavor wins.
        let vitals = cache_vitals_from_usage(
            &usage_with_sample("anthropic", 90, 5, 5, Some(3600)),
            None,
            42,
        )
        .expect("sample present");
        assert_eq!(vitals.hit_pct, Some(90));
        assert_eq!(vitals.last_activity_epoch, 42);
        assert_eq!(vitals.ttl_seconds, Some(3600));

        // Read-only response: no flavor statement — sticky TTL survives.
        // 100% is honest here: creation + uncached == 0, so the whole
        // sample really was served from cache.
        let sticky = cache_vitals_from_usage(
            &usage_with_sample("anthropic", 100, 0, 0, None),
            Some(3600),
            43,
        )
        .expect("sample present");
        assert_eq!(sticky.hit_pct, Some(100));
        assert_eq!(sticky.ttl_seconds, Some(3600));

        // Anthropic read without prior flavor: the 5-minute default.
        let default_flavor =
            cache_vitals_from_usage(&usage_with_sample("anthropic", 50, 0, 50, None), None, 44)
                .expect("sample present");
        assert_eq!(default_flavor.hit_pct, Some(50));
        assert_eq!(default_flavor.ttl_seconds, Some(300));

        // OpenAI: hit receipt without a countdown (TTL undocumented).
        let openai =
            cache_vitals_from_usage(&usage_with_sample("openai", 75, 0, 25, None), None, 45)
                .expect("sample present");
        assert_eq!(openai.hit_pct, Some(75));
        assert_eq!(openai.ttl_seconds, None);

        // No per-request sample → nothing to learn.
        assert!(
            cache_vitals_from_usage(&usage_with_sample("anthropic", 0, 0, 0, None), None, 46)
                .is_none()
        );
    }

    /// The hit percentage floors — it never rounds a near-miss up to a
    /// dishonest 100 (or any x.5+ up to the next integer). 100 appears
    /// only when creation + uncached == 0, i.e. read == sample_total.
    #[test]
    fn cache_hit_pct_floors_never_rounds() {
        // 999 cached / 1 fresh = 99.9% — rounding displayed 100 (the
        // observed live lie); floor says 99.
        let near_miss =
            cache_vitals_from_usage(&usage_with_sample("anthropic", 999, 0, 1, None), None, 47)
                .expect("sample present");
        assert_eq!(near_miss.hit_pct, Some(99));

        // Same fraction with the fresh tokens split across creation and
        // uncached input — both count against the hit.
        let split =
            cache_vitals_from_usage(&usage_with_sample("anthropic", 1998, 1, 1, None), None, 48)
                .expect("sample present");
        assert_eq!(split.hit_pct, Some(99));

        // Mid-range: 2/3 = 66.7% floors to 66, never rounds to 67.
        let mid = cache_vitals_from_usage(&usage_with_sample("openai", 2, 0, 1, None), None, 49)
            .expect("sample present");
        assert_eq!(mid.hit_pct, Some(66));

        // Exactly everything cached is the one honest 100.
        let full = cache_vitals_from_usage(&usage_with_sample("openai", 7, 0, 0, None), None, 50)
            .expect("sample present");
        assert_eq!(full.hit_pct, Some(100));
    }

    #[tokio::test]
    async fn hub_merges_sections_and_emits_on_change_only() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let hub = SessionVitalsHub::new(bus);

        // A no-op update on a fresh entry (git stays None) never emits.
        hub.apply("s1", |v| v.git = None);

        // First real section → one emission with just that section.
        let git = SessionGitVitals {
            branch: "feature".into(),
            dirty_files: 1,
            ..Default::default()
        };
        hub.apply("s1", |v| v.git = Some(git.clone()));
        // Cache joins → merged snapshot carries both sections.
        hub.apply("s1", |v| {
            v.cache = Some(SessionCacheVitals {
                hit_pct: Some(90),
                last_activity_epoch: 1,
                ttl_seconds: Some(300),
                recovered_at_epoch: None,
            })
        });
        // Identical rewrite → no emission.
        hub.apply("s1", |v| v.git = Some(git.clone()));
        hub.remove("s1");
        // Post-removal update starts from a fresh default entry.
        hub.apply("s1", |v| v.git = Some(git.clone()));

        let mut emissions = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AppEvent::SessionVitals { session_id, vitals } = event {
                emissions.push((session_id, vitals));
            }
        }
        assert_eq!(
            emissions.len(),
            3,
            "changes emit, no-ops and rewrites do not"
        );
        assert_eq!(emissions[0].1.git.as_ref().unwrap().branch, "feature");
        assert!(emissions[0].1.cache.is_none());
        assert!(emissions[1].1.git.is_some(), "merged snapshot keeps git");
        assert_eq!(emissions[1].1.cache.as_ref().unwrap().hit_pct, Some(90));
        assert!(
            emissions[2].1.cache.is_none(),
            "removed session re-registers from scratch"
        );
    }

    /// The config-facts fold is sticky per field: partial emissions from
    /// different protocol seams (launch snapshot, model echo, mode
    /// switch) accumulate instead of blanking each other, the permission
    /// fields travel as one datum, and a mid-session autonomy change
    /// updates exactly the autonomy-backed sections.
    #[tokio::test]
    async fn config_facts_fold_sticky_and_autonomy_change_scoped() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let hub = SessionVitalsHub::new(bus.clone());
        let _listener = spawn_cache_vitals_listener(bus.clone(), hub.clone());

        let deadline = std::time::Duration::from_secs(5);
        async fn wait_config(
            rx: &mut tokio::sync::broadcast::Receiver<AppEvent>,
        ) -> (String, SessionConfigVitals) {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if let Some(config) = vitals.config {
                        return (session_id, config);
                    }
                }
            }
        }

        // Launch snapshot: unconfirmed mode + configured effort.
        bus.send(AppEvent::SessionConfigFacts {
            session_id: Some("cc-1".into()),
            facts: SessionConfigVitals {
                model: Some("claude-fable-5".into()),
                effort: Some("max".into()),
                permission_mode: Some("bypassPermissions".into()),
                permission_kind: Some("bypass".into()),
                permission_echoed: false,
                ..Default::default()
            },
        });
        let (sid, config) = tokio::time::timeout(deadline, wait_config(&mut rx))
            .await
            .expect("launch facts emit");
        assert_eq!(sid, "cc-1");
        assert_eq!(config.model.as_deref(), Some("claude-fable-5"));
        assert!(!config.permission_echoed);

        // Init mode echo: partial — model/effort must survive the fold.
        bus.send(AppEvent::SessionConfigFacts {
            session_id: Some("cc-1".into()),
            facts: SessionConfigVitals {
                permission_mode: Some("bypassPermissions".into()),
                permission_kind: Some("bypass".into()),
                permission_echoed: true,
                ..Default::default()
            },
        });
        let (_, config) = tokio::time::timeout(deadline, wait_config(&mut rx))
            .await
            .expect("echo upgrade emits");
        assert!(config.permission_echoed, "echo provenance upgraded");
        assert_eq!(
            config.model.as_deref(),
            Some("claude-fable-5"),
            "partial mode echo must not blank the model"
        );
        assert_eq!(config.effort.as_deref(), Some("max"));

        // A native session with autonomy-backed permissions, plus the CC
        // session above: an autonomy change updates only the former.
        bus.send(AppEvent::SessionConfigFacts {
            session_id: Some("native-loop".into()),
            facts: SessionConfigVitals {
                model: Some("gpt-5.5".into()),
                permission_mode: Some("Medium".into()),
                permission_kind: Some(intendant_core::vitals::PERMISSION_KIND_AUTONOMY.to_string()),
                permission_echoed: true,
                ..Default::default()
            },
        });
        let (sid, _) = tokio::time::timeout(deadline, wait_config(&mut rx))
            .await
            .expect("native facts emit");
        assert_eq!(sid, "native-loop");

        bus.send(AppEvent::AutonomyChanged {
            autonomy: "Full".into(),
        });
        let (sid, config) = tokio::time::timeout(deadline, wait_config(&mut rx))
            .await
            .expect("autonomy fold emits");
        assert_eq!(
            sid, "native-loop",
            "only the autonomy-backed session updates"
        );
        assert_eq!(config.permission_mode.as_deref(), Some("Full"));
        assert_eq!(
            config.permission_kind.as_deref(),
            Some(intendant_core::vitals::PERMISSION_KIND_AUTONOMY)
        );

        // The CC session's mode is untouched (no further cc-1 emission —
        // the autonomy fold matched nothing there, so nothing changed).
        let cc = hub
            .sessions
            .lock()
            .expect("vitals state lock")
            .get("cc-1")
            .cloned()
            .expect("cc entry");
        assert_eq!(
            cc.config
                .as_ref()
                .and_then(|c| c.permission_mode.as_deref()),
            Some("bypassPermissions")
        );

        // An all-empty facts emission is a no-op, never an empty section.
        hub.apply_config_facts("fresh", SessionConfigVitals::default());
        assert!(
            !hub.sessions
                .lock()
                .expect("vitals state lock")
                .contains_key("fresh"),
            "empty facts must not materialize an entry"
        );
    }

    #[tokio::test]
    async fn identity_alias_folds_split_sections_into_one_snapshot() {
        // The live failure shape (2026-07-15 screenshot): git probes rode
        // the wrapper id while usage rode the codex-native id — two hub
        // entries whose alternating emissions blanked each other's chips
        // on the frontend. With the alias fold, everything lands in the
        // wrapper entry and every snapshot carries all sections.
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let hub = SessionVitalsHub::new(bus.clone());
        let _listener = spawn_cache_vitals_listener(bus.clone(), hub.clone());

        // Usage arrives under the native id BEFORE the identity linkage.
        bus.send(AppEvent::UsageSnapshot {
            session_id: Some("native-1".into()),
            main: usage_with_sample("anthropic", 80, 10, 10, Some(300)),
            presence: None,
        });
        // Git probes land under the wrapper id (registered at launch).
        let git = SessionGitVitals {
            branch: "main".into(),
            dirty_files: 2,
            ..Default::default()
        };
        let deadline = std::time::Duration::from_secs(5);
        async fn wait_vitals(
            rx: &mut tokio::sync::broadcast::Receiver<AppEvent>,
        ) -> (String, SessionVitals) {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    return (session_id, vitals);
                }
            }
        }
        let (sid, _) = tokio::time::timeout(deadline, wait_vitals(&mut rx))
            .await
            .expect("pre-identity usage emission");
        assert_eq!(sid, "native-1", "pre-linkage usage stays under native id");
        hub.apply("wrapper-1", |v| v.git = Some(git.clone()));
        let (sid, vitals) = tokio::time::timeout(deadline, wait_vitals(&mut rx))
            .await
            .expect("git emission");
        assert_eq!(sid, "wrapper-1");
        assert!(vitals.cache.is_none(), "entries still split pre-linkage");

        // The identity linkage migrates the native orphan into the
        // wrapper entry and re-emits a complete snapshot.
        bus.send(AppEvent::SessionIdentity {
            session_id: "wrapper-1".into(),
            source: "codex".into(),
            backend_session_id: "native-1".into(),
        });
        let (sid, vitals) = tokio::time::timeout(deadline, wait_vitals(&mut rx))
            .await
            .expect("post-linkage merged emission");
        assert_eq!(sid, "wrapper-1");
        assert_eq!(vitals.git.as_ref().unwrap().dirty_files, 2);
        assert_eq!(vitals.cache.as_ref().unwrap().hit_pct, Some(80));

        // Later usage keyed by the native id resolves to the wrapper
        // entry: the git section survives (the user-visible regression
        // was exactly this write blanking it).
        bus.send(AppEvent::UsageSnapshot {
            session_id: Some("native-1".into()),
            main: usage_with_sample("anthropic", 40, 40, 20, Some(300)),
            presence: None,
        });
        let (sid, vitals) = tokio::time::timeout(deadline, wait_vitals(&mut rx))
            .await
            .expect("post-linkage usage emission");
        assert_eq!(sid, "wrapper-1", "usage now emits under the canonical id");
        assert!(
            vitals.git.is_some(),
            "usage writes must not blank the git section"
        );
        assert_eq!(vitals.cache.as_ref().unwrap().hit_pct, Some(40));

        // Group teardown clears both ids and the alias record.
        hub.remove("native-1");
        hub.apply("native-1", |v| v.git = Some(git.clone()));
        let (sid, _) = tokio::time::timeout(deadline, wait_vitals(&mut rx))
            .await
            .expect("post-removal emission");
        assert_eq!(
            sid, "native-1",
            "removal drops the alias — the id starts a fresh group"
        );
    }

    #[test]
    fn checkout_resolution_walks_to_git_dir_or_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        // Ordinary checkout: `.git` directory.
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        // Linked worktree nested INSIDE the repo (the real failure case:
        // `<root>/.claude/worktrees/<name>`): `.git` is a FILE.
        let worktree = repo.join(".claude/worktrees/session-fork");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();

        assert_eq!(
            resolve_git_checkout_root(&repo.join("src/main.rs")),
            Some(repo.clone()),
            "file under an ordinary checkout resolves to it"
        );
        assert_eq!(
            resolve_git_checkout_root(&worktree.join("src/lib.rs")),
            Some(worktree.clone()),
            "a nested worktree's .git FILE wins over the enclosing repo"
        );
        // The leaf need not exist (a write about to create it).
        assert_eq!(
            resolve_git_checkout_root(&worktree.join("deep/new/dir/file.rs")),
            Some(worktree.clone()),
            "nonexistent leading components climb to the checkout"
        );
        assert_eq!(
            resolve_git_checkout_root(&worktree),
            Some(worktree.clone()),
            "the checkout root itself resolves to itself"
        );
        // No checkout anywhere up the chain.
        let bare = root.join("no-repo/sub");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(resolve_git_checkout_root(&bare.join("f.txt")), None);
    }

    #[test]
    fn write_activity_switches_target_with_hysteresis_both_ways() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let worktree = repo.join(".claude/worktrees/wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();

        let targets = GitVitalsTargets::default();
        targets.register("s1", repo.clone());
        let effective = |targets: &GitVitalsTargets| targets.snapshot()[0].1.clone();
        let wt_file = || vec![worktree.join("src/a.rs").to_string_lossy().into_owned()];
        let home_file = || vec![repo.join("src/b.rs").to_string_lossy().into_owned()];

        // One sighting is not enough (anti-flap).
        targets.observe_write_activity("s1", &wt_file());
        assert_eq!(effective(&targets), repo, "single sighting must not switch");
        // Second sighting switches to the worktree.
        targets.observe_write_activity("s1", &wt_file());
        assert_eq!(effective(&targets), worktree, "two sightings switch");
        // Alternating activity never flaps: a home sighting arms a
        // candidate, but the next worktree write confirms the current
        // target and clears it.
        targets.observe_write_activity("s1", &home_file());
        assert_eq!(effective(&targets), worktree);
        targets.observe_write_activity("s1", &wt_file());
        assert_eq!(effective(&targets), worktree);
        targets.observe_write_activity("s1", &home_file());
        assert_eq!(
            effective(&targets),
            worktree,
            "one home sighting is not enough"
        );
        // Two consecutive home sightings switch back to the registered root.
        targets.observe_write_activity("s1", &home_file());
        assert_eq!(
            effective(&targets),
            repo,
            "activity back home switches back"
        );

        // Relative paths and non-checkout paths are ignored entirely.
        targets.observe_write_activity("s1", &["relative/path.rs".to_string()]);
        targets.observe_write_activity("s1", &["relative/path.rs".to_string()]);
        let outside = temp.path().join("no-repo/x.rs");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        let outside = vec![outside.to_string_lossy().into_owned()];
        targets.observe_write_activity("s1", &outside);
        targets.observe_write_activity("s1", &outside);
        assert_eq!(
            effective(&targets),
            repo,
            "relative / checkout-less paths never retarget"
        );

        // A multi-path burst in ONE event counts once per checkout.
        let burst = vec![
            worktree.join("one.rs").to_string_lossy().into_owned(),
            worktree.join("two.rs").to_string_lossy().into_owned(),
        ];
        targets.observe_write_activity("s1", &burst);
        assert_eq!(effective(&targets), repo, "one burst = one sighting");
        targets.observe_write_activity("s1", &burst);
        assert_eq!(
            effective(&targets),
            worktree,
            "second event completes the switch"
        );

        // Re-registering resets the locus override.
        targets.register("s1", repo.clone());
        assert_eq!(effective(&targets), repo, "re-register resets the locus");
    }

    #[test]
    fn dead_locus_demotes_to_registered_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let worktree = repo.join(".claude/worktrees/wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();

        let targets = GitVitalsTargets::default();
        targets.register("s1", repo.clone());
        let path = vec![worktree.join("f.rs").to_string_lossy().into_owned()];
        targets.observe_write_activity("s1", &path);
        targets.observe_write_activity("s1", &path);
        assert_eq!(targets.snapshot()[0].1, worktree);

        // Demoting a path that is NOT the active locus is a no-op.
        assert_eq!(targets.demote_locus("s1", &repo), None);
        assert_eq!(targets.snapshot()[0].1, worktree);
        // The active locus failing its probe falls back to the root.
        assert_eq!(targets.demote_locus("s1", &worktree), Some(repo.clone()));
        assert_eq!(targets.snapshot()[0].1, repo);
        // Unknown sessions are a calm no-op.
        assert_eq!(targets.demote_locus("nope", &worktree), None);
    }

    #[test]
    fn seed_locus_is_immediate_and_authoritative() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let worktree = repo.join(".claude/worktrees/wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();

        let targets = GitVitalsTargets::default();
        targets.register("s1", repo.clone());
        let effective = |targets: &GitVitalsTargets| targets.snapshot()[0].1.clone();

        // One first-hand statement retargets immediately — no sightings
        // threshold (the launch/resume seed and the backend's own cwd
        // echo are statements, not write-path heuristics).
        targets.seed_locus("s1", &worktree.join("src"));
        assert_eq!(effective(&targets), worktree, "one seed switches");

        // A cwd outside any checkout says nothing — the locus stands.
        let outside = temp.path().join("no-repo/deep");
        std::fs::create_dir_all(&outside).unwrap();
        targets.seed_locus("s1", &outside);
        assert_eq!(effective(&targets), worktree, "checkout-less seed is inert");

        // A seed pending write-activity candidate is superseded: the
        // statement wins and clears it (repo sighting below starts over).
        targets.observe_write_activity("s1", &[repo.join("x.rs").to_string_lossy().into_owned()]);
        targets.seed_locus("s1", &worktree);
        targets.observe_write_activity("s1", &[repo.join("x.rs").to_string_lossy().into_owned()]);
        assert_eq!(
            effective(&targets),
            worktree,
            "seed cleared the stale candidate — one sighting cannot switch"
        );

        // A statement matching the registered root's checkout clears the
        // override the same way (immediately).
        targets.seed_locus("s1", &repo.join("src"));
        assert_eq!(effective(&targets), repo, "home statement clears the locus");

        // Unregistered ids are a calm no-op.
        targets.seed_locus("nope", &worktree);
        assert_eq!(targets.snapshot().len(), 1);
    }

    #[test]
    fn effective_for_states_the_chips_checkout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let worktree = repo.join(".claude/worktrees/wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();

        let targets = GitVitalsTargets::default();
        assert_eq!(targets.effective_for("s1"), None, "unregistered id");

        targets.register("s1", repo.clone());
        assert_eq!(targets.effective_for("s1"), Some(repo.clone()));

        // The activity locus IS the effective target — the same value the
        // prober snapshot probes, so a reader resolves the chip's checkout.
        targets.seed_locus("s1", &worktree.join("src"));
        assert_eq!(targets.effective_for("s1"), Some(worktree.clone()));
        assert_eq!(targets.snapshot()[0].1, worktree);

        assert_eq!(targets.effective_for("  s1  "), Some(worktree));
        assert_eq!(targets.effective_for("other"), None);
    }

    /// Seed one restored-session record (`session_meta.json`) under
    /// `<home>/.intendant/logs/<id>/`, the store layout the boot scan
    /// walks. Returns the meta path (tests stagger its mtime).
    fn write_restored_meta(
        home: &Path,
        session_id: &str,
        status: &str,
        project_root: Option<&Path>,
        worktree_path: Option<&Path>,
    ) -> PathBuf {
        let dir = home.join(".intendant").join("logs").join(session_id);
        std::fs::create_dir_all(&dir).unwrap();
        let meta = crate::session_log::SessionMeta {
            session_id: session_id.to_string(),
            created_at: "2026-07-16T00:00:00".to_string(),
            created_at_ms: None,
            project_root: project_root.map(|p| p.to_string_lossy().to_string()),
            name: None,
            task: None,
            status: Some(status.to_string()),
            last_turn: None,
            role: None,
            rounds: None,
            worktree: worktree_path.map(|p| crate::session_log::SessionWorktreeMeta {
                branch: "wt-branch".to_string(),
                path: p.to_string_lossy().to_string(),
                base_root: home.to_string_lossy().to_string(),
                base_branch: None,
                base_sha: None,
            }),
            limit_park: None,
            safeguards_flag: None,
            bg_park: None,
            native_wakeup: None,
        };
        let meta_path = dir.join("session_meta.json");
        std::fs::write(&meta_path, serde_json::to_string_pretty(&meta).unwrap()).unwrap();
        meta_path
    }

    #[tokio::test]
    async fn restore_scan_registers_non_ended_sessions_and_first_tick_emits() {
        // The daemon-restart gap: sessions restored from the store used to
        // stay unregistered until resumed, so idle windows lost their git
        // chips. The boot scan must register every non-ended session (the
        // SessionEnded-prune parity) and the first probe tick must emit a
        // git section for it — registration alone repopulates the hub.
        let home = tempfile::tempdir().expect("tempdir");
        let repo = tempfile::tempdir().expect("tempdir");
        git_cmd(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-qm", "base"]);

        write_restored_meta(
            home.path(),
            "restored-idle",
            "idle",
            Some(repo.path()),
            None,
        );
        // Ended before the restart: the prune would have dropped it.
        write_restored_meta(home.path(), "ended", "completed", Some(repo.path()), None);
        // No root recorded: nothing to probe.
        write_restored_meta(home.path(), "rootless", "idle", None, None);

        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (targets, _status_feed, _producer) =
            spawn_session_vitals_producer(bus.clone(), Vec::new(), None);
        assert_eq!(
            register_restored_session_targets(home.path(), &targets),
            1,
            "only the non-ended rooted session registers"
        );
        let snapshot = targets.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].0, "restored-idle");
        assert_eq!(snapshot[0].1, repo.path());

        let deadline = std::time::Duration::from_secs(20);
        let vitals = tokio::time::timeout(deadline, async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    assert_eq!(
                        session_id, "restored-idle",
                        "only the restored session emits"
                    );
                    return vitals;
                }
            }
        })
        .await
        .expect("restored session emits git vitals on the first tick");
        assert_eq!(vitals.git.expect("git section").branch, "main");
    }

    #[test]
    fn restored_targets_leave_probe_and_radar_domains_until_live() {
        let targets = GitVitalsTargets::default();
        let root = PathBuf::from("/tmp/checkout");
        assert!(targets.register_restored("restored", root.clone()));

        // Full view keeps the entry — identity resolution and read-side
        // lanes (the Changes tab) must still resolve restored sessions.
        assert_eq!(targets.snapshot().len(), 1);
        assert_eq!(targets.effective_for("restored"), Some(root.clone()));
        // The radar never sees it; the prober sees it while the boot
        // paint is owed…
        assert!(targets.snapshot_live().is_empty());
        assert_eq!(targets.snapshot_probe().len(), 1);
        // …and stops seeing it once the paint is spent.
        targets.mark_probed("restored");
        assert!(targets.snapshot_probe().is_empty());
        assert!(targets.snapshot_live().is_empty());
        assert_eq!(targets.snapshot().len(), 1, "read-side view survives");

        // Live bus evidence restores full cadence, and a spent paint
        // never returns: live entries ignore mark_probed.
        targets.mark_live("restored");
        assert_eq!(targets.snapshot_probe().len(), 1);
        assert_eq!(targets.snapshot_live().len(), 1);
        targets.mark_probed("restored");
        assert_eq!(targets.snapshot_probe().len(), 1);

        // A launch/resume registration overwrites a restored entry
        // outright — the other upgrade lane.
        let resumed = GitVitalsTargets::default();
        assert!(resumed.register_restored("resumed", root.clone()));
        resumed.mark_probed("resumed");
        resumed.register("resumed", root);
        assert_eq!(resumed.snapshot_live().len(), 1);
        assert_eq!(resumed.snapshot_probe().len(), 1);
    }

    #[tokio::test]
    async fn restored_target_paints_once_and_rejoins_cadence_on_live_evidence() {
        let home = tempfile::tempdir().expect("tempdir");
        let repo = tempfile::tempdir().expect("tempdir");
        git_cmd(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-qm", "base"]);

        write_restored_meta(home.path(), "ghost", "idle", Some(repo.path()), None);

        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (targets, _status_feed, _producer) =
            spawn_session_vitals_producer(bus.clone(), Vec::new(), None);
        assert_eq!(register_restored_session_targets(home.path(), &targets), 1);

        let deadline = std::time::Duration::from_secs(20);
        let painted = tokio::time::timeout(deadline, async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "ghost" {
                        if let Some(git) = vitals.git {
                            return git;
                        }
                    }
                }
            }
        })
        .await
        .expect("restored session gets its one-shot boot paint");
        assert_eq!(painted.branch, "main");
        assert_eq!(painted.dirty_files, 0);

        // Dirty the checkout AFTER the paint (the emission implies the
        // probe completed and the paint is spent — no await point sits
        // between the hub apply and mark_probed). With no live evidence
        // the prober must not follow: the change-gated hub would emit
        // if a probe ran, so silence across a full cadence is the skip.
        std::fs::write(repo.path().join("dirty.txt"), "x\n").unwrap();
        let silence =
            tokio::time::timeout(PROBE_INTERVAL + std::time::Duration::from_secs(2), async {
                loop {
                    if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                        if session_id == "ghost"
                            && vitals.git.as_ref().is_some_and(|git| git.dirty_files > 0)
                        {
                            return;
                        }
                    }
                }
            })
            .await;
        assert!(
            silence.is_err(),
            "a painted restored target must not be re-probed without live evidence"
        );

        // Observed file activity upgrades the entry; the next tick sees
        // the dirty file.
        bus.send(AppEvent::SessionFileActivity {
            session_id: Some("ghost".to_string()),
            paths: vec![repo.path().join("dirty.txt").to_string_lossy().into_owned()],
        });
        let refreshed = tokio::time::timeout(deadline, async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "ghost" {
                        if let Some(git) = vitals.git {
                            if git.dirty_files > 0 {
                                return git;
                            }
                        }
                    }
                }
            }
        })
        .await
        .expect("live evidence returns the target to the probe cadence");
        assert_eq!(refreshed.dirty_files, 1);
    }

    #[tokio::test]
    async fn producer_publishes_the_status_ledger_each_tick() {
        let repo = tempfile::tempdir().expect("tempdir");
        git_cmd(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-qm", "base"]);

        let bus = EventBus::new();
        let (_targets, mut status_feed, _producer) = spawn_session_vitals_producer(
            bus.clone(),
            vec![("ledger-session".to_string(), repo.path().to_path_buf())],
            None,
        );

        let deadline = std::time::Duration::from_secs(20);
        tokio::time::timeout(deadline, status_feed.changed())
            .await
            .expect("a ledger arrives within the cadence")
            .expect("producer alive");
        let (toplevel, first_seq) = {
            let ledger = status_feed.borrow();
            assert!(ledger.seq > 0);
            // The probed cwd resolves in the ledger (the toplevel may be
            // a canonicalized spelling of the tempdir — consumers key by
            // the mapping, never by textual equality).
            let toplevel = ledger
                .toplevel_by_cwd
                .get(repo.path())
                .cloned()
                .expect("the probed cwd resolves in the ledger");
            assert_eq!(
                ledger.dirty_by_toplevel.get(&toplevel),
                Some(&Some(BTreeSet::new())),
                "clean checkout publishes an empty dirty set"
            );
            (toplevel, ledger.seq)
        };

        // Dirty the checkout: a later tick's ledger carries the path.
        std::fs::write(repo.path().join("dirty.txt"), "x\n").unwrap();
        let dirty = tokio::time::timeout(deadline, async {
            loop {
                status_feed.changed().await.expect("producer alive");
                let ledger = status_feed.borrow().clone();
                assert!(ledger.seq > first_seq, "seq is monotonic");
                if let Some(Some(paths)) = ledger.dirty_by_toplevel.get(&toplevel) {
                    if !paths.is_empty() {
                        return paths.clone();
                    }
                }
            }
        })
        .await
        .expect("a later ledger sees the dirty file");
        assert!(dirty.contains("dirty.txt"));
    }

    #[tokio::test]
    async fn vcs_activity_seeds_locus_and_wakes_prober() {
        // A backend's commit notice must retarget the probe to the
        // checkout the backend named (first-hand, like
        // SessionCwdAnnounced) and wake the producer immediately. The
        // timing bound is what proves the wake: the cadence alone cannot
        // deliver a second emission earlier than PROBE_INTERVAL after the
        // first, so a re-probe well inside that window can only have come
        // from the notice.
        let repo_a = tempfile::tempdir().expect("tempdir");
        git_cmd(repo_a.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo_a.path().join("a.txt"), "one\n").unwrap();
        git_cmd(repo_a.path(), &["add", "."]);
        git_cmd(repo_a.path(), &["commit", "-qm", "base"]);
        let repo_b = tempfile::tempdir().expect("tempdir");
        git_cmd(repo_b.path(), &["init", "-q", "-b", "feature"]);
        std::fs::write(repo_b.path().join("b.txt"), "two\n").unwrap();
        git_cmd(repo_b.path(), &["add", "."]);
        git_cmd(repo_b.path(), &["commit", "-qm", "base"]);

        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (_targets, _status_feed, _producer) = spawn_session_vitals_producer(
            bus.clone(),
            vec![("vcs-session".to_string(), repo_a.path().to_path_buf())],
            None,
        );

        let deadline = std::time::Duration::from_secs(20);
        let first = tokio::time::timeout(deadline, async {
            loop {
                if let Ok(AppEvent::SessionVitals { vitals, .. }) = rx.recv().await {
                    if let Some(git) = vitals.git {
                        return git;
                    }
                }
            }
        })
        .await
        .expect("registered session emits git vitals on the first tick");
        assert_eq!(first.branch, "main");

        let woke = std::time::Instant::now();
        bus.send(AppEvent::SessionVcsActivity {
            session_id: Some("vcs-session".to_string()),
            kind: "commit".to_string(),
            cwd: Some(repo_b.path().to_string_lossy().into_owned()),
        });
        let second = tokio::time::timeout(deadline, async {
            loop {
                if let Ok(AppEvent::SessionVitals { vitals, .. }) = rx.recv().await {
                    if let Some(git) = vitals.git {
                        if git.branch == "feature" {
                            return git;
                        }
                    }
                }
            }
        })
        .await
        .expect("the vcs notice retargets the probe to the announced checkout");
        assert!(
            woke.elapsed() < PROBE_INTERVAL,
            "re-probe took {:?} — the notice must wake the prober instead of \
             waiting out the cadence",
            woke.elapsed()
        );
        assert_eq!(second.branch, "feature");
    }

    #[test]
    fn restore_scan_prefers_worktree_checkout_over_project_root() {
        // Worktree sessions must register their CHECKOUT (a `.git`-FILE
        // linked worktree), mirroring launch-time registration — even when
        // a later resume rewrote meta.project_root to the base root.
        let home = tempfile::tempdir().expect("tempdir");
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let checkout = repo.join(".claude/worktrees/wt");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join(".git"), "gitdir: elsewhere\n").unwrap();

        write_restored_meta(
            home.path(),
            "wt-session",
            "idle",
            Some(&repo),
            Some(&checkout),
        );

        let targets = GitVitalsTargets::default();
        assert_eq!(register_restored_session_targets(home.path(), &targets), 1);
        let snapshot = targets.snapshot();
        assert_eq!(snapshot[0].0, "wt-session");
        assert_eq!(
            snapshot[0].1, checkout,
            "the worktree checkout wins over the recorded project root"
        );
    }

    #[test]
    fn restore_scan_caps_at_newest_and_never_clobbers_live_registrations() {
        let home = tempfile::tempdir().expect("tempdir");
        let root = tempfile::tempdir().expect("tempdir");
        // CAP + 3 non-ended sessions with deterministic, strictly
        // increasing mtimes: s-0..s-2 are the oldest and must lose.
        let total = RESTORED_TARGET_CAP + 3;
        for i in 0..total {
            let meta_path = write_restored_meta(
                home.path(),
                &format!("s-{i}"),
                "idle",
                Some(root.path()),
                None,
            );
            let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(&meta_path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        }

        // One of the newest ids is already live-registered (launch/resume
        // raced the scan): the restore pass must not clobber its root.
        let live_root = tempfile::tempdir().expect("tempdir");
        let targets = GitVitalsTargets::default();
        let live_id = format!("s-{}", total - 1);
        targets.register(&live_id, live_root.path().to_path_buf());

        let registered = register_restored_session_targets(home.path(), &targets);
        assert_eq!(
            registered,
            RESTORED_TARGET_CAP - 1,
            "cap slots minus the already-live session"
        );
        let snapshot: HashMap<String, PathBuf> = targets.snapshot().into_iter().collect();
        assert_eq!(snapshot.len(), RESTORED_TARGET_CAP);
        for i in 0..3 {
            assert!(
                !snapshot.contains_key(&format!("s-{i}")),
                "oldest sessions fall past the cap"
            );
        }
        assert_eq!(
            snapshot.get(&live_id),
            Some(&live_root.path().to_path_buf()),
            "live registration survives the restore scan"
        );
        assert_eq!(
            snapshot.get(&format!("s-{}", total - 2)),
            Some(&root.path().to_path_buf()),
            "newest restored sessions register their recorded root"
        );
    }

    #[tokio::test]
    async fn same_root_sessions_share_one_probe_and_both_emit() {
        // Restored stores routinely hold many idle sessions per project
        // root; the per-tick probe cache must serve them all one probe's
        // worth of git state without dropping anyone's emission.
        let repo = tempfile::tempdir().expect("tempdir");
        git_cmd(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-qm", "base"]);

        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (targets, _status_feed, _producer) =
            spawn_session_vitals_producer(bus.clone(), Vec::new(), None);
        targets.register("shared-a", repo.path().to_path_buf());
        targets.register("shared-b", repo.path().to_path_buf());

        let deadline = std::time::Duration::from_secs(20);
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        tokio::time::timeout(deadline, async {
            while seen.len() < 2 {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    let git = vitals.git.expect("git section probed");
                    assert_eq!(git.branch, "main");
                    seen.insert(session_id);
                }
            }
        })
        .await
        .expect("both same-root sessions emit git vitals");
        assert!(seen.contains("shared-a") && seen.contains("shared-b"));
    }

    #[tokio::test]
    async fn activity_locus_follows_worktree_and_falls_back_when_deleted() {
        // End-to-end through the producer: a session registered at the
        // repo root writes (via absolute paths) inside a nested linked
        // worktree it never registered — the git chip must follow the
        // activity and report the worktree's branch, then fall back to the
        // registered root when the worktree disappears.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        git_cmd(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-qm", "base"]);
        let worktree = root.join(".claude/worktrees/session-fork");
        std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
        git_cmd(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worktree-session-fork",
                worktree.to_str().unwrap(),
            ],
        );

        let bus = EventBus::new();
        // Subscribed before the producer spawns, so every change-only hub
        // emission is queued here — sequential waits never miss one.
        let mut rx = bus.subscribe();
        let (targets, _status_feed, _producer) =
            spawn_session_vitals_producer(bus.clone(), Vec::new(), None);
        targets.register("s-fork", root.to_path_buf());

        let deadline = std::time::Duration::from_secs(20);
        async fn wait_for_branch(rx: &mut tokio::sync::broadcast::Receiver<AppEvent>, want: &str) {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    assert_eq!(session_id, "s-fork");
                    if vitals.git.as_ref().is_some_and(|g| g.branch == want) {
                        return;
                    }
                }
            }
        }
        tokio::time::timeout(deadline, wait_for_branch(&mut rx, "main"))
            .await
            .expect("registered root probes on main before activity");

        // Two write-activity events inside the (unregistered) worktree.
        let wt_path = worktree.join("src/new.rs").to_string_lossy().into_owned();
        for _ in 0..2 {
            bus.send(AppEvent::SessionFileActivity {
                session_id: Some("s-fork".into()),
                paths: vec![wt_path.clone()],
            });
        }
        tokio::time::timeout(deadline, wait_for_branch(&mut rx, "worktree-session-fork"))
            .await
            .expect("git chip follows the activity into the worktree");

        // Worktree deleted out from under the session: fall back to the
        // registered root (same tick — the chip never blanks).
        std::fs::remove_dir_all(&worktree).unwrap();
        tokio::time::timeout(deadline, wait_for_branch(&mut rx, "main"))
            .await
            .expect("dead locus falls back to the registered root");
    }

    #[tokio::test]
    async fn announced_cwd_retargets_the_probe_immediately() {
        // End-to-end through the producer: the backend STATES its working
        // directory (`AppEvent::SessionCwdAnnounced` — a system:init echo
        // or the registration-time transcript seed re-announced) and the
        // git chip must measure that checkout from the next tick — ONE
        // event, no write-activity sightings, and the emitted vitals name
        // the checkout they were measured at.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        git_cmd(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-qm", "base"]);
        let worktree = root.join(".claude/worktrees/session-fork");
        std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
        git_cmd(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worktree-announced",
                worktree.to_str().unwrap(),
            ],
        );

        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (targets, _status_feed, _producer) =
            spawn_session_vitals_producer(bus.clone(), Vec::new(), None);
        targets.register("s-announce", root.to_path_buf());

        let deadline = std::time::Duration::from_secs(20);
        async fn wait_for_branch(
            rx: &mut tokio::sync::broadcast::Receiver<AppEvent>,
            want_branch: &str,
            want_checkout: &str,
        ) {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    assert_eq!(session_id, "s-announce");
                    if let Some(git) = vitals.git.as_ref() {
                        if git.branch == want_branch {
                            assert_eq!(
                                git.checkout, want_checkout,
                                "vitals must name the measured checkout"
                            );
                            return;
                        }
                    }
                }
            }
        }
        // The registered root probes first (its checkout basename is the
        // tempdir's name).
        let root_name = root.file_name().unwrap().to_string_lossy().into_owned();
        tokio::time::timeout(deadline, wait_for_branch(&mut rx, "main", &root_name))
            .await
            .expect("registered root probes before any announcement");

        // ONE first-hand statement — no hysteresis.
        bus.send(AppEvent::SessionCwdAnnounced {
            session_id: Some("s-announce".into()),
            cwd: worktree.to_string_lossy().into_owned(),
        });
        tokio::time::timeout(
            deadline,
            wait_for_branch(&mut rx, "worktree-announced", "session-fork"),
        )
        .await
        .expect("one announced cwd retargets the probe");

        // Announcing the registered root clears the override immediately.
        bus.send(AppEvent::SessionCwdAnnounced {
            session_id: Some("s-announce".into()),
            cwd: root.to_string_lossy().into_owned(),
        });
        tokio::time::timeout(deadline, wait_for_branch(&mut rx, "main", &root_name))
            .await
            .expect("announcing the home checkout switches back");
    }

    #[tokio::test]
    async fn registered_target_probes_and_session_end_prunes() {
        // Supervisor-registered sessions get git rows without a restart;
        // SessionEnded prunes the target (registry drops the entry).
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        git_cmd(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-qm", "init"]);
        std::fs::write(root.join("b.txt"), "dirty\n").unwrap();

        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let (targets, _status_feed, _producer) =
            spawn_session_vitals_producer(bus.clone(), Vec::new(), None);
        targets.register("supervised-1", root.to_path_buf());

        let deadline = std::time::Duration::from_secs(20);
        loop {
            let event = tokio::time::timeout(deadline, rx.recv())
                .await
                .expect("git vitals emission before timeout")
                .expect("bus open");
            if let AppEvent::SessionVitals { session_id, vitals } = event {
                assert_eq!(session_id, "supervised-1");
                let git = vitals.git.expect("git section probed");
                assert_eq!(git.branch, "main");
                assert_eq!(git.dirty_files, 1);
                break;
            }
        }

        bus.send(AppEvent::SessionEnded {
            session_id: "supervised-1".into(),
            reason: "done".into(),
            error_kind: None,
        });
        // The pruner runs on the bus; poll until the entry is gone.
        let start = std::time::Instant::now();
        while !targets.snapshot().is_empty() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "SessionEnded did not prune the git target"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn producer_with_no_git_targets_still_serves_cache_vitals() {
        // A projectless daemon has no git target, but cache/limits vitals
        // are usage-driven and must keep flowing for every session
        // (regression: the listener used to die with the git gating,
        // blanking the dashboard's Prompt cache row daemon-wide).
        let bus = EventBus::new();
        let (_targets, _status_feed, _producer) =
            spawn_session_vitals_producer(bus.clone(), Vec::new(), None);
        let mut rx = bus.subscribe();
        bus.send(AppEvent::UsageSnapshot {
            session_id: Some("cc-session".into()),
            main: usage_with_sample("anthropic", 80, 10, 10, Some(3600)),
            presence: None,
        });
        let deadline = std::time::Duration::from_secs(5);
        loop {
            let event = tokio::time::timeout(deadline, rx.recv())
                .await
                .expect("vitals emission before timeout")
                .expect("bus open");
            if let AppEvent::SessionVitals { session_id, vitals } = event {
                assert_eq!(session_id, "cc-session");
                assert_eq!(vitals.cache.as_ref().unwrap().hit_pct, Some(80));
                assert_eq!(vitals.cache.as_ref().unwrap().ttl_seconds, Some(3600));
                assert!(vitals.git.is_none(), "no git target, no git section");
                break;
            }
        }
    }

    #[tokio::test]
    async fn cache_listener_folds_usage_snapshots() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());
        let _listener = spawn_cache_vitals_listener(bus.clone(), hub.clone());
        let mut rx = bus.subscribe();

        let mut with_limits = usage_with_sample("anthropic", 80, 10, 10, Some(300));
        with_limits.limits = vec![crate::types::SessionLimitWindow {
            label: "7d".into(),
            used_pct: Some(49),
            resets_at_epoch: Some(1_783_807_200),
            status: None,
            observed_at_epoch: Some(1_783_800_000),
            account: None,
            account_prior: false,
        }];
        bus.send(AppEvent::UsageSnapshot {
            session_id: Some("s7".into()),
            main: with_limits,
            presence: None,
        });
        // The limits fold may emit a limits-only snapshot first (the
        // account fan-out); the cache apply that follows emits the
        // complete one — scan for it. Frontends merge per section, so the
        // interim emission blanks nothing.
        let vitals = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    assert_eq!(session_id, "s7");
                    if vitals.cache.is_some() {
                        return vitals;
                    }
                }
            }
        })
        .await
        .expect("listener emits vitals");
        let cache = vitals.cache.expect("cache section");
        assert_eq!(cache.hit_pct, Some(80));
        assert_eq!(cache.ttl_seconds, Some(300));
        assert!(cache.last_activity_epoch > 0);
        assert_eq!(vitals.limits.len(), 1);
        assert_eq!(vitals.limits[0].used_pct, Some(49));

        // Limits are sticky: a later usage emission without them keeps the
        // last known gauges.
        bus.send(AppEvent::UsageSnapshot {
            session_id: Some("s7".into()),
            main: usage_with_sample("anthropic", 90, 0, 10, None),
            presence: None,
        });
        let vitals = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "s7"
                        && vitals.cache.as_ref().and_then(|c| c.hit_pct) == Some(90)
                    {
                        return vitals;
                    }
                }
            }
        })
        .await
        .expect("listener emits updated vitals");
        assert_eq!(vitals.limits.len(), 1, "limits survive limit-less usage");
        assert_eq!(vitals.limits[0].label, "7d");
    }

    fn warn_window(observed_at: u64) -> crate::types::SessionLimitWindow {
        crate::types::SessionLimitWindow {
            label: "5h".into(),
            // No percentage: the provider didn't report one, and nothing
            // downstream may invent it (the honesty rule under test).
            used_pct: None,
            resets_at_epoch: Some(observed_at + 3_600),
            status: Some("allowed_warning".into()),
            observed_at_epoch: Some(observed_at),
            account: None,
            account_prior: false,
        }
    }

    /// The reported live mismatch (2026-07-19): a warning-status report
    /// reaching the daemon through ONE session's backend must elevate the
    /// limit section of EVERY session sharing that backend account — the
    /// chip next to the toast may not keep claiming "ok". Also pins the
    /// dedicated `SessionRateLimits` carrier (a rejected turn has no
    /// usage snapshot to ride) and the no-synthesized-percentage rule
    /// through the fold.
    #[tokio::test]
    async fn rate_limit_reports_fold_account_wide_across_sessions() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());
        let _listener = spawn_cache_vitals_listener(bus.clone(), hub.clone());
        let mut rx = bus.subscribe();

        // Two live Claude Code sessions on one daemon (one account).
        bus.send(AppEvent::SessionIdentity {
            session_id: "wrapper-a".into(),
            source: "claude-code".into(),
            backend_session_id: "native-a".into(),
        });
        bus.send(AppEvent::SessionIdentity {
            session_id: "wrapper-b".into(),
            source: "claude-code".into(),
            backend_session_id: "native-b".into(),
        });

        // Session A's CLI announces the account-wide warning (keyed by the
        // backend-native id, as the drains stamp it).
        bus.send(AppEvent::SessionRateLimits {
            session_id: Some("native-a".into()),
            windows: vec![warn_window(1_000_000)],
        });

        let deadline = std::time::Duration::from_secs(5);
        let mut warned: std::collections::HashSet<String> = Default::default();
        tokio::time::timeout(deadline, async {
            while warned.len() < 2 {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    let window = vitals.limits.iter().find(|w| w.label == "5h");
                    if let Some(window) = window {
                        assert_eq!(window.status.as_deref(), Some("allowed_warning"));
                        assert_eq!(
                            window.used_pct, None,
                            "no percentage was reported; none may be synthesized"
                        );
                        assert_eq!(window.resets_at_epoch, Some(1_003_600));
                        warned.insert(session_id);
                    }
                }
            }
        })
        .await
        .expect("both sessions' vitals elevate");
        assert!(warned.contains("wrapper-a") && warned.contains("wrapper-b"));

        // A session that starts AFTER the report inherits the account
        // state the moment its identity lands — no "ok" claim while the
        // account is warned.
        bus.send(AppEvent::SessionIdentity {
            session_id: "wrapper-c".into(),
            source: "claude-code".into(),
            backend_session_id: "native-c".into(),
        });
        tokio::time::timeout(deadline, async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "wrapper-c" {
                        let window = vitals.limits.iter().find(|w| w.label == "5h");
                        if window.map(|w| w.status.as_deref()) == Some(Some("allowed_warning")) {
                            return;
                        }
                    }
                }
            }
        })
        .await
        .expect("a late session inherits the account's known window state");
    }

    /// Freshest report wins per window label: a stale report (an idle
    /// session flushing old state) must not roll back a newer one, and a
    /// newer recovery must clear the warning everywhere.
    #[tokio::test]
    async fn account_fold_prefers_the_freshest_report_per_window() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());
        let _listener = spawn_cache_vitals_listener(bus.clone(), hub.clone());
        let mut rx = bus.subscribe();

        bus.send(AppEvent::SessionIdentity {
            session_id: "wrapper-a".into(),
            source: "claude-code".into(),
            backend_session_id: "native-a".into(),
        });
        bus.send(AppEvent::SessionRateLimits {
            session_id: Some("native-a".into()),
            windows: vec![warn_window(2_000_000)],
        });
        // Stale report from the same account (older observed_at): ignored.
        bus.send(AppEvent::SessionRateLimits {
            session_id: Some("native-a".into()),
            windows: vec![crate::types::SessionLimitWindow {
                status: Some("allowed".into()),
                ..warn_window(1_999_000)
            }],
        });
        // Fresh recovery: wins.
        bus.send(AppEvent::SessionRateLimits {
            session_id: Some("native-a".into()),
            windows: vec![crate::types::SessionLimitWindow {
                status: Some("allowed".into()),
                ..warn_window(2_000_100)
            }],
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id != "wrapper-a" {
                        continue;
                    }
                    let Some(window) = vitals.limits.iter().find(|w| w.label == "5h") else {
                        continue;
                    };
                    if window.observed_at_epoch == Some(2_000_100) {
                        assert_eq!(window.status.as_deref(), Some("allowed"));
                        return;
                    }
                    // Until the fresh recovery lands, the warning must
                    // hold — the stale allowed may never surface.
                    assert_eq!(
                        window.status.as_deref(),
                        Some("allowed_warning"),
                        "stale report rolled back a fresher window"
                    );
                }
            }
        })
        .await
        .expect("fresh recovery reaches the vitals");
    }

    /// A session's mirrored limit view, straight from the hub state.
    fn limits_of(
        hub: &SessionVitalsHub,
        session_id: &str,
    ) -> Vec<crate::types::SessionLimitWindow> {
        hub.sessions
            .lock()
            .expect("vitals state lock")
            .get(session_id)
            .map(|vitals| vitals.limits.clone())
            .unwrap_or_default()
    }

    #[test]
    fn claude_api_limits_are_local_and_switches_restore_subscription_scope() {
        let hub = SessionVitalsHub::new(EventBus::new());
        hub.observe_claude_auth_mode(
            "subscription",
            Some("sub-native"),
            ClaudeAuthMode::Subscription,
        );
        let exhausted = SessionLimitWindow {
            status: Some("rejected".into()),
            ..warn_window(1_000)
        };
        hub.apply_rate_limit_windows("sub-native", vec![exhausted.clone()]);

        for (wrapper, native) in [("api-a", "api-native-a"), ("api-b", "api-native-b")] {
            hub.observe_claude_auth_mode(wrapper, Some(native), ClaudeAuthMode::ApiKey);
            hub.link_identity(native, wrapper, "claude-code");
            assert!(
                limits_of(&hub, wrapper).is_empty(),
                "new API session inherited subscription quota"
            );
        }
        let api_limit = SessionLimitWindow {
            label: "req/min".into(),
            status: Some("rejected".into()),
            ..warn_window(2_000)
        };
        hub.apply_rate_limit_windows("api-native-a", vec![api_limit.clone()]);
        assert_eq!(limits_of(&hub, "api-a"), vec![api_limit.clone()]);
        assert!(
            limits_of(&hub, "api-b").is_empty(),
            "different API keys cannot share a quota bucket"
        );
        assert_eq!(limits_of(&hub, "subscription"), vec![exhausted.clone()]);

        let token_limit = SessionLimitWindow {
            label: "tokens/min".into(),
            status: Some("rejected".into()),
            ..warn_window(3_000)
        };
        hub.apply_rate_limit_windows("api-native-a", vec![token_limit.clone()]);
        hub.apply_rate_limit_windows(
            "api-native-a",
            vec![SessionLimitWindow {
                label: "req/min".into(),
                status: Some("allowed".into()),
                ..warn_window(1_000)
            }],
        );
        assert_eq!(
            limits_of(&hub, "api-a"),
            vec![api_limit.clone(), token_limit],
            "one-window reports retain other API throttles and newer observations"
        );

        // Switching back rejoins the subscription's existing account view,
        // without folding API throttles into that account store.
        hub.observe_claude_auth_mode("api-a", Some("api-native-a"), ClaudeAuthMode::Subscription);
        assert_eq!(limits_of(&hub, "api-a"), vec![exhausted.clone()]);
        assert_eq!(limits_of(&hub, "subscription"), vec![exhausted.clone()]);
        hub.observe_claude_auth_mode("api-a", Some("api-native-a"), ClaudeAuthMode::ApiKey);
        assert!(limits_of(&hub, "api-a").is_empty());

        // Actual backend recovery still updates the API session normally.
        let recovered = SessionLimitWindow {
            status: Some("allowed".into()),
            ..api_limit
        };
        hub.apply_rate_limit_windows("api-native-a", vec![recovered.clone()]);
        assert_eq!(limits_of(&hub, "api-a"), vec![recovered]);
        assert_eq!(limits_of(&hub, "subscription"), vec![exhausted]);
    }

    #[test]
    fn claude_api_restart_clears_frontend_snapshot_and_retires_subscription_alias() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());
        hub.observe_claude_auth_mode("wrapper", Some("native"), ClaudeAuthMode::Subscription);
        hub.apply_rate_limit_windows("native", vec![warn_window(1_000)]);
        hub.remove("wrapper");

        // A boot/resume hydrate can race the replacement under its native id.
        hub.apply_recovered_facts(
            "native",
            crate::session_vitals_restore::RecoveredSessionFacts {
                source: Some("claude-code".into()),
                claude_auth_mode: Some(ClaudeAuthMode::Subscription),
                ..Default::default()
            },
        );
        let mut rx = bus.subscribe();
        hub.observe_claude_auth_mode("wrapper", Some("native"), ClaudeAuthMode::ApiKey);
        assert!(limits_of(&hub, "wrapper").is_empty());
        assert!(
            hub.session_sources.lock().unwrap().is_empty(),
            "native alias retained subscription membership"
        );
        hub.remirror_source("claude-code");
        assert!(limits_of(&hub, "wrapper").is_empty());
        let mut last_wire = None;
        while let Ok(event) = rx.try_recv() {
            if let AppEvent::SessionVitals { session_id, vitals } = event {
                assert_eq!(session_id, "wrapper");
                assert!(vitals.limits.is_empty(), "no interim subscription warning");
                last_wire = Some(serde_json::to_value(vitals).unwrap());
            }
        }
        assert_eq!(last_wire.unwrap()["limits"], serde_json::json!([]));

        // Even when the hub has no old row left, the browser may have one.
        hub.remove("wrapper");
        let mut rx = bus.subscribe();
        hub.observe_claude_auth_mode("wrapper", Some("native"), ClaudeAuthMode::ApiKey);
        assert!(
            matches!(rx.try_recv(), Ok(AppEvent::SessionVitals { vitals, .. }) if vitals.limits.is_empty())
        );
    }

    #[test]
    fn live_native_billing_replaces_conflicting_recovered_wrapper_scope() {
        for live_mode in [ClaudeAuthMode::ApiKey, ClaudeAuthMode::Subscription] {
            let hub = SessionVitalsHub::new(EventBus::new());
            hub.observe_claude_auth_mode("account", None, ClaudeAuthMode::Subscription);
            let subscription_limit = warn_window(1_000);
            hub.apply_rate_limit_windows("account", vec![subscription_limit.clone()]);
            let recovered_mode = match live_mode {
                ClaudeAuthMode::ApiKey => ClaudeAuthMode::Subscription,
                ClaudeAuthMode::Subscription => ClaudeAuthMode::ApiKey,
            };
            hub.recover_claude_auth_mode("wrapper", recovered_mode);
            hub.observe_claude_auth_mode("native", None, live_mode);
            let api_limit = SessionLimitWindow {
                label: "req/min".into(),
                ..warn_window(2_000)
            };
            if live_mode == ClaudeAuthMode::ApiKey {
                hub.apply_rate_limit_windows("native", vec![api_limit.clone()]);
            }
            hub.link_identity("native", "wrapper", "claude-code");
            hub.remirror_source("claude-code");
            assert_eq!(
                hub.claude_auth_modes.lock().unwrap()["wrapper"],
                ClaudeAuthMembership {
                    mode: live_mode,
                    live: true,
                }
            );
            assert!(!hub.session_sources.lock().unwrap().contains_key("native"));
            match live_mode {
                ClaudeAuthMode::ApiKey => {
                    assert!(!hub.session_sources.lock().unwrap().contains_key("wrapper"));
                    assert_eq!(limits_of(&hub, "wrapper"), vec![api_limit]);
                }
                ClaudeAuthMode::Subscription => {
                    assert!(hub.session_sources.lock().unwrap().contains_key("wrapper"));
                    assert_eq!(limits_of(&hub, "wrapper"), vec![subscription_limit]);
                }
            }
        }
    }

    #[test]
    fn recovered_billing_cannot_change_live_authority_or_credential_era() {
        let hub = SessionVitalsHub::new(EventBus::new());
        hub.observe_backend_account("claude-code", Some("first@example.invalid".into()));
        hub.observe_claude_auth_mode("live-sub", None, ClaudeAuthMode::Subscription);
        hub.apply_rate_limit_windows("live-sub", vec![warn_window(1_000)]);
        hub.observe_backend_account("claude-code", Some("second@example.invalid".into()));

        let saved_api = crate::session_vitals_restore::RecoveredSessionFacts {
            source: Some("claude-code".into()),
            claude_auth_mode: Some(ClaudeAuthMode::ApiKey),
            ..Default::default()
        };
        hub.apply_recovered_facts("live-sub", saved_api);
        let membership = hub.session_sources.lock().unwrap()["live-sub"].clone();
        assert_eq!(membership.account.as_deref(), Some("first@example.invalid"));
        assert_eq!(
            limits_of(&hub, "live-sub")[0].status.as_deref(),
            Some("allowed_warning")
        );

        hub.observe_claude_auth_mode("live-api", None, ClaudeAuthMode::ApiKey);
        let api_limit = SessionLimitWindow {
            label: "req/min".into(),
            ..warn_window(2_000)
        };
        hub.apply_rate_limit_windows("live-api", vec![api_limit.clone()]);
        hub.apply_recovered_facts(
            "live-api",
            crate::session_vitals_restore::RecoveredSessionFacts {
                source: Some("claude-code".into()),
                claude_auth_mode: Some(ClaudeAuthMode::Subscription),
                ..Default::default()
            },
        );
        hub.link_identity("api-native", "live-api", "claude-code");
        assert_eq!(limits_of(&hub, "live-api"), vec![api_limit]);
        assert!(!hub.session_sources.lock().unwrap().contains_key("live-api"));
    }

    #[tokio::test]
    async fn live_billing_event_scopes_claude_children_without_suppressing_their_limits() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());
        hub.link_identity("sub-native", "subscription", "claude-code");
        hub.apply_rate_limit_windows("subscription", vec![warn_window(1_000)]);
        let listener = spawn_cache_vitals_listener(bus.clone(), hub.clone());
        let mut rx = bus.subscribe();
        bus.send(AppEvent::SessionClaudeAuthMode {
            session_id: "api-parent".into(),
            backend_session_id: Some("api-native".into()),
            auth_mode: ClaudeAuthMode::ApiKey,
        });
        bus.send(AppEvent::SessionIdentity {
            session_id: "api-child".into(),
            source: "claude-code".into(),
            backend_session_id: "child-native".into(),
        });
        bus.send(AppEvent::SessionRelationship {
            parent_session_id: "api-native".into(),
            child_session_id: "api-child".into(),
            relationship: "subagent".into(),
            ephemeral: false,
        });
        let api_limit = SessionLimitWindow {
            label: "req/min".into(),
            ..warn_window(2_000)
        };
        bus.send(AppEvent::SessionRateLimits {
            session_id: Some("child-native".into()),
            windows: vec![api_limit.clone()],
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "api-child" && vitals.limits == vec![api_limit.clone()] {
                        break;
                    }
                }
            }
        })
        .await
        .expect("child API limit reaches the wire");
        assert!(limits_of(&hub, "api-parent").is_empty());
        assert_eq!(limits_of(&hub, "subscription"), vec![warn_window(1_000)]);
        listener.abort();
    }

    #[test]
    fn subscription_children_keep_the_parent_process_credential_era() {
        let hub = SessionVitalsHub::new(EventBus::new());
        hub.observe_backend_account("claude-code", Some("parent@example.invalid".into()));
        hub.observe_claude_auth_mode(
            "parent",
            Some("parent-native"),
            ClaudeAuthMode::Subscription,
        );
        hub.apply_rate_limit_windows("parent", vec![warn_window(1_000)]);
        hub.observe_backend_account("claude-code", Some("current@example.invalid".into()));
        hub.observe_claude_auth_mode("current", None, ClaudeAuthMode::Subscription);
        hub.apply_rate_limit_windows("current", vec![warn_window(2_000)]);

        hub.link_identity("child-native", "child", "claude-code");
        hub.inherit_claude_auth_mode("parent-native", "child");
        // A later identity echo must not move a same-process child to the
        // daemon's newly signed-in account either.
        hub.link_identity("child-native", "child", "claude-code");
        assert_eq!(
            hub.session_sources.lock().unwrap()["child"]
                .account
                .as_deref(),
            Some("parent@example.invalid")
        );
        hub.apply_rate_limit_windows("child-native", vec![warn_window(3_000)]);
        assert_eq!(limits_of(&hub, "child"), limits_of(&hub, "parent"));
        assert_eq!(limits_of(&hub, "parent")[0].observed_at_epoch, Some(3_000));
        assert_eq!(limits_of(&hub, "current")[0].observed_at_epoch, Some(2_000));

        // An independently supervised child has its own process authority.
        hub.observe_claude_auth_mode("own-process", None, ClaudeAuthMode::Subscription);
        hub.inherit_claude_auth_mode("parent", "own-process");
        assert_eq!(
            hub.session_sources.lock().unwrap()["own-process"]
                .account
                .as_deref(),
            Some("current@example.invalid")
        );

        hub.link_identity("codex-native", "codex-child", "codex");
        hub.inherit_claude_auth_mode("parent", "codex-child");
        hub.inherit_claude_auth_mode("parent", "native-child");
        assert_eq!(
            hub.session_sources.lock().unwrap()["codex-child"].source,
            "codex"
        );
        let modes = hub.claude_auth_modes.lock().unwrap();
        assert!(!modes.contains_key("codex-child"));
        assert!(!modes.contains_key("native-child"));
    }

    /// The minted-nonce matcher recognizes exactly the shape
    /// `observe_backend_account` mints for label-less sign-ins — the
    /// credential watch relies on this to keep nonces out of its
    /// persisted-era baseline.
    #[test]
    fn minted_era_label_matcher_pins_the_mint_format() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus);
        hub.observe_backend_account("claude-code", None);
        let minted = hub
            .current_era("claude-code")
            .expect("label-less sign-in mints an era");
        assert!(
            is_minted_era_label(&minted),
            "the matcher must recognize the mint shape: {minted}"
        );
        for not_minted in ["a@x", "era-", "era-x", "era-1x", "owner@era-2.com", ""] {
            assert!(!is_minted_era_label(not_minted), "{not_minted}");
        }
    }

    /// THE COMMISSIONED KEYING PIN (2026-07-28): the limits fold is keyed
    /// (backend, credential era), so same-label windows from different
    /// accounts COEXIST — a fresher report from account B may never
    /// overwrite account A's window (the live chimera of 2026-07-27: a 5h
    /// reset anchor jumping backward within minutes as two accounts'
    /// wrappers interleaved through one unkeyed bucket). Each session's
    /// mirror carries exactly its own era's windows. A label-less sign-in
    /// still opens a fresh era under a minted nonce.
    #[test]
    fn limit_windows_keyed_by_account_era() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());

        hub.observe_backend_account("claude-code", Some("a@x".into()));
        hub.link_identity("native-a", "wrapper-a", "claude-code");
        hub.apply_rate_limit_windows(
            "native-a",
            vec![crate::types::SessionLimitWindow {
                resets_at_epoch: Some(5_000),
                ..warn_window(1_000)
            }],
        );

        hub.observe_backend_account("claude-code", Some("b@x".into()));
        hub.link_identity("native-b", "wrapper-b", "claude-code");
        // Fresher observation, same label, different reset anchor: under
        // the old (backend, label) keying this overwrote account A.
        hub.apply_rate_limit_windows(
            "native-b",
            vec![crate::types::SessionLimitWindow {
                resets_at_epoch: Some(9_000),
                status: Some("allowed".into()),
                ..warn_window(2_000)
            }],
        );

        let a = limits_of(&hub, "wrapper-a");
        assert_eq!(a.len(), 1);
        assert_eq!(
            a[0].resets_at_epoch,
            Some(5_000),
            "account B's fresher report may not move account A's anchor"
        );
        assert_eq!(a[0].account.as_deref(), Some("a@x"));
        let b = limits_of(&hub, "wrapper-b");
        assert_eq!(b[0].resets_at_epoch, Some(9_000));
        assert_eq!(b[0].account.as_deref(), Some("b@x"));

        {
            let accounts = hub.account_limits.lock().expect("vitals account lock");
            let eras = accounts.get("claude-code").expect("source store");
            assert_eq!(eras.len(), 2, "both eras' buckets coexist");
            assert_eq!(
                eras[&Some("a@x".to_string())]["5h"].resets_at_epoch,
                Some(5_000)
            );
            assert_eq!(
                eras[&Some("b@x".to_string())]["5h"].resets_at_epoch,
                Some(9_000)
            );
        }

        // A sign-in whose probe stated no label mints an opaque era: the
        // credential store changed, and pretending otherwise re-opens the
        // chimera.
        hub.observe_backend_account("claude-code", None);
        assert_eq!(hub.current_era("claude-code").as_deref(), Some("era-1"));
    }

    /// THE COMMISSIONED EVICTION PIN (2026-07-28): when the last member
    /// session of a NON-active era ends, the era's windows evict — nothing
    /// will ever refresh them, and the next session would inherit another
    /// account's numbers as current. The ACTIVE era's store deliberately
    /// survives memberless: it is account truth for the next spawn.
    #[test]
    fn stale_era_windows_evict_on_last_member_end() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());

        hub.observe_backend_account("claude-code", Some("a@x".into()));
        hub.link_identity("native-a", "wrapper-a", "claude-code");
        hub.apply_rate_limit_windows("native-a", vec![warn_window(1_000)]);
        hub.observe_backend_account("claude-code", Some("b@x".into()));
        hub.link_identity("native-b", "wrapper-b", "claude-code");
        hub.apply_rate_limit_windows("native-b", vec![warn_window(2_000)]);

        // Two live eras: B's view is era-labeled.
        assert_eq!(
            limits_of(&hub, "wrapper-b")[0].account.as_deref(),
            Some("b@x")
        );

        hub.remove("wrapper-a");
        {
            let accounts = hub.account_limits.lock().expect("vitals account lock");
            let eras = accounts.get("claude-code").expect("source store");
            assert!(
                !eras.contains_key(&Some("a@x".to_string())),
                "switched-out era dies with its last member"
            );
            assert!(eras.contains_key(&Some("b@x".to_string())));
        }
        // Back to a single era: the survivor's chips drop the suffix.
        assert_eq!(limits_of(&hub, "wrapper-b")[0].account, None);

        // The ACTIVE era survives its last member's end.
        hub.remove("wrapper-b");
        {
            let accounts = hub.account_limits.lock().expect("vitals account lock");
            let eras = accounts.get("claude-code").expect("source store");
            assert!(
                eras.contains_key(&Some("b@x".to_string())),
                "the active account's windows are the next session's inheritance"
            );
        }
    }

    /// THE COMMISSIONED RELOAD PIN (2026-07-28): a credential reload
    /// respawns the backend process, which re-announces its identity —
    /// re-keying the session into the CURRENT era. Until then the running
    /// wrapper keeps reporting into its BIRTH era (it still runs on the
    /// credentials it was spawned with); after the re-key the old era
    /// retires when the session was its last member, and the session's
    /// view stops showing the old account's windows at once.
    #[test]
    fn reload_rekeys_membership_and_retires_old_era() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());

        hub.observe_backend_account("claude-code", Some("a@x".into()));
        hub.link_identity("native-a", "wrapper-a", "claude-code");
        hub.apply_rate_limit_windows("native-a", vec![warn_window(1_000)]);

        // Vault sign-in to B: the RUNNING wrapper still reports its birth
        // account's windows — they must keep folding into era A.
        hub.observe_backend_account("claude-code", Some("b@x".into()));
        hub.apply_rate_limit_windows(
            "native-a",
            vec![crate::types::SessionLimitWindow {
                resets_at_epoch: Some(7_777),
                ..warn_window(1_500)
            }],
        );
        {
            let accounts = hub.account_limits.lock().expect("vitals account lock");
            let eras = accounts.get("claude-code").expect("source store");
            assert_eq!(
                eras[&Some("a@x".to_string())]["5h"].resets_at_epoch,
                Some(7_777),
                "pre-reload reports stay in the birth era"
            );
            assert!(!eras.contains_key(&Some("b@x".to_string())));
        }

        // Reload: the respawned process re-announces identity (the same
        // ids), which re-keys membership to the current era.
        hub.link_identity("native-a", "wrapper-a", "claude-code");
        {
            let sources = hub.session_sources.lock().expect("vitals source lock");
            assert_eq!(
                sources.get("wrapper-a").map(|m| m.account.clone()),
                Some(Some("b@x".to_string()))
            );
        }
        {
            let accounts = hub.account_limits.lock().expect("vitals account lock");
            assert!(
                !accounts
                    .get("claude-code")
                    .is_some_and(|eras| eras.contains_key(&Some("a@x".to_string()))),
                "the re-key carried the old era's last member out — its windows retire"
            );
        }
        assert!(
            limits_of(&hub, "wrapper-a").is_empty(),
            "the old account's chips stop rendering on the reloaded session"
        );

        // The next report lands in the new era.
        hub.apply_rate_limit_windows("native-a", vec![warn_window(2_000)]);
        {
            let accounts = hub.account_limits.lock().expect("vitals account lock");
            let eras = accounts.get("claude-code").expect("source store");
            assert!(eras.contains_key(&Some("b@x".to_string())));
        }
        assert_eq!(limits_of(&hub, "wrapper-a")[0].account, None);
    }

    /// THE COMMISSIONED SUFFIX PIN (2026-07-28), daemon half: delivered
    /// windows carry their era's account label ONLY while more than one
    /// era has live members — the single-era steady state renders exactly
    /// as before, and the unattributed era never stamps (the daemon has
    /// no truthful label to give it; its chips stay plain and the LABELED
    /// era's suffix is what tells them apart). Amended 2026-07-30 (card
    /// 01KYRPSG3D9FHVAS2N4RF2A9S4): a SUPERSEDED era also stamps its
    /// label regardless of the member count — see
    /// `prior_era_members_carry_labeled_staleness_cue`; every era in
    /// this test is current when it is the only live one, so the
    /// original claims hold unchanged. The SPA half renders the suffix
    /// whenever `account` is present — pinned against the fragment
    /// beside the wire-parity test.
    #[test]
    fn chips_suffix_account_only_when_multiple_eras() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());

        // Pre-ceremony spawn: the unattributed era, alone — no stamp.
        hub.link_identity("native-a", "wrapper-a", "claude-code");
        hub.apply_rate_limit_windows("native-a", vec![warn_window(1_000)]);
        assert_eq!(limits_of(&hub, "wrapper-a")[0].account, None);

        // A labeled era joins: the labeled member's windows stamp, the
        // unattributed member's stay plain — and the existing member was
        // re-mirrored without any report of its own.
        hub.observe_backend_account("claude-code", Some("b@x".into()));
        hub.link_identity("native-b", "wrapper-b", "claude-code");
        hub.apply_rate_limit_windows("native-b", vec![warn_window(2_000)]);
        assert_eq!(limits_of(&hub, "wrapper-a")[0].account, None);
        assert_eq!(
            limits_of(&hub, "wrapper-b")[0].account.as_deref(),
            Some("b@x")
        );

        // The unattributed member ends: single era again — the stamp
        // drops from the survivor without a fresh report.
        hub.remove("wrapper-a");
        assert_eq!(limits_of(&hub, "wrapper-b")[0].account, None);

        // SPA half: the vitals catalog consumes the account field and
        // renders it as the chip suffix.
        let fragment = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("static/app/39-session-windows.js"),
        )
        .expect("dashboard session-windows fragment");
        let begin = fragment.find("VITALS_SYMBOLS_BEGIN").expect("begin marker");
        let end = fragment.find("VITALS_SYMBOLS_END").expect("end marker");
        let catalog = &fragment[begin..end];
        assert!(
            catalog.contains("vitalsLimitAccountShort(v.account)"),
            "the limit chip grammar renders the account suffix from the single map"
        );
    }

    /// THE COMMISSIONED RE-ANNOUNCE-GAP PIN (2026-07-30, card
    /// 01KYRPSG3D9FHVAS2N4RF2A9S4): announce-based era membership is
    /// deliberate — after an account switch a member that has not
    /// re-announced keeps its birth era — but its mirrored windows must
    /// SAY so. A superseded labeled era stamps `account_prior` and its
    /// label even as the only live era (an unlabeled chip reads as the
    /// current sign-in's truth — the 2026-07-30 grid confusion), the cue
    /// lands AT the switch rather than at the era's next report (an idle
    /// stale era never reports again), the current era never claims
    /// prior, and a re-announce — the next process start, or the
    /// pending-less park wake's turn-free announce riding the same
    /// `SessionIdentity` path — re-keys membership and clears the cue.
    #[test]
    fn prior_era_members_carry_labeled_staleness_cue() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());

        hub.observe_backend_account("claude-code", Some("a@x".into()));
        hub.link_identity("native-a", "wrapper-a", "claude-code");
        hub.apply_rate_limit_windows("native-a", vec![warn_window(1_000)]);
        // Current era, single: unlabeled, no cue — steady state.
        let view = limits_of(&hub, "wrapper-a");
        assert_eq!(view[0].account, None);
        assert!(!view[0].account_prior);

        // The switch. The member keeps era A (announce-based membership),
        // but its chips gain label + cue IMMEDIATELY — era A is the only
        // live era, and no report of its own ever arrives again.
        hub.observe_backend_account("claude-code", Some("b@x".into()));
        let view = limits_of(&hub, "wrapper-a");
        assert_eq!(
            view[0].account.as_deref(),
            Some("a@x"),
            "a superseded era's numbers never render unlabeled"
        );
        assert!(
            view[0].account_prior,
            "the superseded era must carry the staleness cue"
        );

        // A member announces under the new era: both labeled (multi-era
        // ambiguity), only the superseded one prior.
        hub.link_identity("native-b", "wrapper-b", "claude-code");
        hub.apply_rate_limit_windows("native-b", vec![warn_window(2_000)]);
        assert!(limits_of(&hub, "wrapper-a")[0].account_prior);
        let b = limits_of(&hub, "wrapper-b");
        assert_eq!(b[0].account.as_deref(), Some("b@x"));
        assert!(!b[0].account_prior, "the current era never claims prior");

        // The stale member re-announces (a respawn's process start, or
        // the park wake's turn-free announce): membership re-keys into
        // the current era, era A retires with its last member, and the
        // cue clears everywhere.
        hub.link_identity("native-a", "wrapper-a", "claude-code");
        let a = limits_of(&hub, "wrapper-a");
        assert_eq!(a[0].account, None, "single CURRENT era — suffix-free");
        assert!(!a[0].account_prior);
        assert!(!limits_of(&hub, "wrapper-b")[0].account_prior);
    }

    /// The unattributed era never claims prior: the daemon has no
    /// truthful account to anchor "still ‹account›" to, and the
    /// pre-ceremony credentials may well BE the account the owner then
    /// signed into (same-label re-login keeps its era for the same
    /// reason). Its chips stay plain through a switch.
    #[test]
    fn unattributed_era_never_carries_prior_cue() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());

        hub.link_identity("native-u", "wrapper-u", "claude-code");
        hub.apply_rate_limit_windows("native-u", vec![warn_window(1_000)]);
        hub.observe_backend_account("claude-code", Some("b@x".into()));
        let view = limits_of(&hub, "wrapper-u");
        assert_eq!(view[0].account, None);
        assert!(!view[0].account_prior);
    }

    /// The bucket-mate caveat, delivery half (the store half — a bucket
    /// with any live window survives whole — is pinned in
    /// session_vitals_restore::lapsed_resets_expire_at_load_and_persist):
    /// a reset-passed row beside a live bucket-mate is neither deduped
    /// into its mate nor dropped from the member's mirror. Both rows
    /// deliver, label-keyed, so the frontend renders the lapsed one as
    /// "reset" until the next report replaces it — 7d base and
    /// 7d-overage stay two real windows (the 01KYKA22 lesson).
    #[test]
    fn lapsed_row_beside_live_mate_stays_delivered() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());

        hub.observe_backend_account("claude-code", Some("a@x".into()));
        hub.link_identity("native-a", "wrapper-a", "claude-code");
        hub.apply_rate_limit_windows(
            "native-a",
            vec![
                // Reset already passed (epoch 1_000).
                crate::types::SessionLimitWindow {
                    resets_at_epoch: Some(1_000),
                    status: Some("rejected".into()),
                    ..warn_window(900)
                },
                // Live mate, far-future reset.
                crate::types::SessionLimitWindow {
                    label: "7d-overage".into(),
                    used_pct: Some(79),
                    resets_at_epoch: Some(4_000_000_000),
                    ..warn_window(950)
                },
            ],
        );
        let view = limits_of(&hub, "wrapper-a");
        assert_eq!(view.len(), 2, "lapsed row and live mate both deliver");
        let lapsed = view.iter().find(|w| w.label == "5h").expect("lapsed row");
        assert_eq!(lapsed.resets_at_epoch, Some(1_000));
        assert_eq!(lapsed.status.as_deref(), Some("rejected"));
        let mate = view
            .iter()
            .find(|w| w.label == "7d-overage")
            .expect("live mate");
        assert_eq!(mate.used_pct, Some(79));
    }

    /// SPA half of the re-announce-gap pin: the fragment's chip grammar
    /// carries the "still ‹acct›" cue on both text twins, the
    /// tap-to-explain sentence rides the live AND reset-passed paths,
    /// the reset-passed row keeps its neutral "reset" wording composed
    /// with the account suffix (the bucket-mate caveat's display half —
    /// beside a live mate it reads "reset", never a live claim), and a
    /// rolled window can never elevate.
    #[test]
    fn prior_and_rolled_chip_grammar_pinned_in_fragment() {
        let catalog = vitals_catalog_slice();
        assert_eq!(
            catalog
                .matches("v.accountPrior ? ` · still ${acct}` : ` · ${acct}`")
                .count(),
            2,
            "chip and fact-line twins lost the still-cue suffix grammar"
        );
        assert!(
            catalog.contains("function vitalsLimitPriorAccountLine"),
            "the fragment lost the prior-era explainer sentence"
        );
        assert_eq!(
            catalog
                .matches("vitalsLimitPriorAccountLine(v.account)")
                .count(),
            2,
            "the prior-era explainer must ride the live and reset-passed explain paths"
        );
        assert_eq!(
            catalog.matches("`${label} reset${suffix}`").count(),
            2,
            "the reset-passed row lost its neutral grammar (chip + fact-line twins)"
        );
        assert!(
            catalog.contains("if (limitWindowRolled(w)) return '';"),
            "a reset-passed window must never elevate (severity none)"
        );
        // The wire field feeding the cue is consumed inside the catalog.
        assert!(
            catalog.contains("w?.accountPrior"),
            "the catalog stopped consuming accountPrior"
        );
    }

    /// The pure fold: union by label, freshest wins, unstamped incumbents
    /// yield, unmentioned windows persist (Claude Code announces one
    /// window per event — a five_hour report must not erase the known
    /// seven_day state).
    #[test]
    fn fold_limit_windows_unions_by_label_and_keeps_unmentioned_windows() {
        let mut store = std::collections::BTreeMap::new();
        fold_limit_windows(&mut store, &[warn_window(1_000)]);
        let seven_day = crate::types::SessionLimitWindow {
            label: "7d".into(),
            status: Some("allowed_warning".into()),
            observed_at_epoch: Some(900),
            ..Default::default()
        };
        fold_limit_windows(&mut store, &[seven_day.clone()]);
        assert_eq!(store.len(), 2, "windows union by label");

        // A fresher five_hour report replaces only its own label.
        fold_limit_windows(
            &mut store,
            &[crate::types::SessionLimitWindow {
                status: Some("allowed".into()),
                ..warn_window(1_100)
            }],
        );
        assert_eq!(store["5h"].status.as_deref(), Some("allowed"));
        assert_eq!(store["7d"], seven_day, "unmentioned window persists");

        // Unstamped incumbent (legacy emission) yields to a report.
        let mut legacy = std::collections::BTreeMap::new();
        legacy.insert(
            "5h".to_string(),
            crate::types::SessionLimitWindow {
                label: "5h".into(),
                status: Some("allowed".into()),
                observed_at_epoch: None,
                ..Default::default()
            },
        );
        fold_limit_windows(&mut legacy, &[warn_window(5)]);
        assert_eq!(legacy["5h"].status.as_deref(), Some("allowed_warning"));

        // Unlabeled windows are dropped, never folded under "".
        fold_limit_windows(&mut legacy, &[crate::types::SessionLimitWindow::default()]);
        assert!(!legacy.contains_key(""));
    }

    /// Sourceless (native) sessions keep per-session windows: no account
    /// to share, and their per-minute header gauges must not leak into
    /// other sessions.
    #[tokio::test]
    async fn sourceless_sessions_keep_per_session_windows() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());

        hub.apply_rate_limit_windows(
            "native-anthropic",
            vec![crate::types::SessionLimitWindow {
                label: "req/min".into(),
                used_pct: Some(12),
                ..Default::default()
            }],
        );
        let sessions = hub.sessions.lock().expect("state lock");
        let vitals = sessions.get("native-anthropic").expect("entry");
        assert_eq!(vitals.limits.len(), 1);
        assert_eq!(vitals.limits[0].label, "req/min");
        assert!(
            !sessions.contains_key(""),
            "no account fan-out for sourceless sessions"
        );
    }

    #[tokio::test]
    async fn activity_listener_folds_snapshots_without_blanking_sections() {
        let bus = EventBus::new();
        let hub = SessionVitalsHub::new(bus.clone());
        let _listener = spawn_cache_vitals_listener(bus.clone(), hub.clone());
        let mut rx = bus.subscribe();

        // Seed another producer's section first.
        hub.apply("s9", |v| {
            v.git = Some(SessionGitVitals {
                branch: "main".into(),
                ..Default::default()
            })
        });
        let activity = crate::types::SessionActivityVitals {
            state: crate::types::SessionActivityState::Reasoning,
            since_epoch: 100,
            last_stream_byte_epoch: 104,
            stalled_after_seconds: Some(20),
            ..Default::default()
        };
        bus.send(AppEvent::SessionActivity {
            session_id: Some("s9".into()),
            activity: activity.clone(),
        });
        let vitals = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "s9" && vitals.activity.is_some() {
                        return vitals;
                    }
                }
            }
        })
        .await
        .expect("listener folds the activity section");
        assert_eq!(vitals.activity.as_ref(), Some(&activity));
        assert!(
            vitals.git.is_some(),
            "activity writes must not blank other sections"
        );

        // The died-with-restart attention is sticky across a fresh
        // machine's quiet idle publish (the respawned backend knows
        // nothing of its predecessor's task deaths) and clears on a
        // turn-state publish — the hub twin of the durable marker's
        // lifecycle.
        bus.send(AppEvent::SessionActivity {
            session_id: Some("s9".into()),
            activity: crate::types::SessionActivityVitals {
                state: crate::types::SessionActivityState::Idle,
                since_epoch: 150,
                died_background_tasks: vec!["cargo test battery".into()],
                died_tasks_cause: Some("the credential-reload restart".into()),
                ..Default::default()
            },
        });
        bus.send(AppEvent::SessionActivity {
            session_id: Some("s9".into()),
            activity: crate::types::SessionActivityVitals {
                state: crate::types::SessionActivityState::Idle,
                since_epoch: 160,
                ..Default::default()
            },
        });
        let vitals = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "s9"
                        && vitals.activity.as_ref().map(|a| a.since_epoch) == Some(160)
                    {
                        return vitals;
                    }
                }
            }
        })
        .await
        .expect("listener folds the quiet idle");
        let act = vitals.activity.as_ref().expect("activity present");
        assert_eq!(
            act.died_background_tasks,
            vec!["cargo test battery".to_string()],
            "quiet idle keeps the attention fields"
        );
        bus.send(AppEvent::SessionActivity {
            session_id: Some("s9".into()),
            activity: crate::types::SessionActivityVitals {
                state: crate::types::SessionActivityState::AwaitingApi,
                since_epoch: 170,
                ..Default::default()
            },
        });
        let vitals = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "s9"
                        && vitals.activity.as_ref().map(|a| a.since_epoch) == Some(170)
                    {
                        return vitals;
                    }
                }
            }
        })
        .await
        .expect("listener folds the turn state");
        assert!(
            vitals
                .activity
                .as_ref()
                .is_some_and(|a| a.died_background_tasks.is_empty()),
            "demonstrable work clears the attention fields"
        );

        // Id-less snapshots (a native loop without a session id) are
        // skipped, not folded under an empty key.
        bus.send(AppEvent::SessionActivity {
            session_id: None,
            activity: activity.clone(),
        });
        bus.send(AppEvent::SessionActivity {
            session_id: Some("s9".into()),
            activity: crate::types::SessionActivityVitals {
                state: crate::types::SessionActivityState::Idle,
                since_epoch: 200,
                last_stream_byte_epoch: 104,
                ..Default::default()
            },
        });
        let vitals = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(AppEvent::SessionVitals { session_id, vitals }) = rx.recv().await {
                    if session_id == "s9"
                        && vitals.activity.as_ref().map(|a| a.since_epoch) == Some(200)
                    {
                        return vitals;
                    }
                }
            }
        })
        .await
        .expect("listener folds the follow-up snapshot");
        assert_eq!(
            vitals.activity.as_ref().map(|a| a.state),
            Some(crate::types::SessionActivityState::Idle)
        );
    }

    #[tokio::test]
    async fn probe_flags_conflicting_divergence() {
        if !merge_tree_supported() {
            return; // old git: the preview is skipped by design
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        git_cmd(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "base\n").unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-qm", "base"]);
        git_cmd(root, &["checkout", "-qb", "feature"]);
        std::fs::write(root.join("a.txt"), "feature\n").unwrap();
        git_cmd(root, &["commit", "-qam", "feature edit"]);
        git_cmd(root, &["checkout", "-q", "main"]);
        std::fs::write(root.join("a.txt"), "main\n").unwrap();
        git_cmd(root, &["commit", "-qam", "main edit"]);
        git_cmd(root, &["checkout", "-q", "feature"]);

        let mut prober = GitVitalsProber::default();
        let vitals = prober.probe(root).await.expect("git repo probes");
        assert_eq!(vitals.ahead, 1);
        assert_eq!(vitals.behind, 1);
        assert_eq!(vitals.merge_parity, "conflict");
        // Cached by SHA pair: a second probe reuses the verdict.
        assert_eq!(prober.merge_cache.len(), 1);
        let again = prober.probe(root).await.expect("git repo probes");
        assert_eq!(again.merge_parity, "conflict");
        assert_eq!(prober.merge_cache.len(), 1);
    }

    /// The dashboard's vitals symbol catalog (static/app/39-session-windows.js,
    /// VITALS_SYMBOLS_BEGIN..END) is the single source for every vitals chip,
    /// rail tooltip, and tap-to-explain popover — and the backend-parity
    /// surface: every backend renders the same symbol grammar from these
    /// wire fields. Pin both directions so a `SessionVitals` schema change or
    /// a catalog refactor fails here instead of shipping as silent drift.
    #[test]
    fn vitals_symbol_catalog_covers_wire_fields() {
        let fragment = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("static/app/39-session-windows.js"),
        )
        .expect("dashboard session-windows fragment");
        let begin = fragment
            .find("VITALS_SYMBOLS_BEGIN")
            .expect("catalog begin marker");
        let end = fragment
            .find("VITALS_SYMBOLS_END")
            .expect("catalog end marker");
        let catalog = &fragment[begin..end];
        for key in [
            "health:",
            "activity:",
            "model:",
            "permissions:",
            "branch:",
            "worktree:",
            "dirty:",
            "divergence:",
            "parity:",
            "unpushed:",
            "'primary-unpushed':",
            "'cache-hit':",
            "'cache-ttl':",
            "limit:",
            // Grid-envelope symbols (catalog-row `agenda` + `boot`
            // blocks — grid_envelope.rs pins their wire fields).
            "'agenda-source':",
            "'agenda-occurrence':",
            "'agenda-attestation':",
            "'sealed-inputs':",
            "boot:",
        ] {
            assert!(catalog.contains(key), "catalog lost symbol {key}");
        }
        // The serde-camelCase wire fields of SessionVitals/SessionGitVitals/
        // SessionCacheVitals/SessionLimitWindow/SessionActivityVitals/
        // SessionConfigVitals the catalog must consume.
        for field in [
            "branch",
            "dirtyFiles",
            "primaryRef",
            "ahead",
            "behind",
            "mergeParity",
            "unpushed",
            "primaryUnpushed",
            "hitPct",
            "ttlSeconds",
            "lastActivityEpoch",
            "usedPct",
            "resetsAtEpoch",
            "status",
            "observedAtEpoch",
            "label",
            // Credential-era attribution (present under multi-era
            // ambiguity and on superseded eras — the chip-suffix cue).
            "account",
            // The superseded-era staleness cue ("still ‹account›"): the
            // backend hasn't announced since a newer sign-in.
            "accountPrior",
            "state",
            "sinceEpoch",
            "lastStreamByteEpoch",
            "stalledAfterSeconds",
            "effort",
            "backgroundTasks",
            // The classified backend auth-failure attention (the named
            // "signed out — sign in under Settings → Agent accounts" state).
            "authFailure",
            "authFailureBackend",
            "model",
            "permissionMode",
            "permissionKind",
            "permissionEchoed",
            // Recovered-provenance stamps (instant vitals hydration): the
            // model/permissions/cache chips caveat disk-hydrated values.
            "modelRecoveredAtEpoch",
            "permissionRecoveredAtEpoch",
            "recoveredAtEpoch",
        ] {
            assert!(
                catalog.contains(field),
                "catalog stopped consuming wire field {field} — SessionVitals and VITALS_SYMBOLS drifted"
            );
        }
        // The recovered caveat itself: one sentence pattern, dated.
        assert!(
            catalog.contains("From the session log as of"),
            "catalog lost the recovered-provenance caveat line"
        );
        // The permission display kinds (the daemon-side catalog in
        // intendant-core vitals.rs) must each have plain-language copy in
        // the frontend catalog — one vocabulary, two responsibilities.
        for kind in intendant_core::vitals::PERMISSION_DISPLAY_KINDS {
            assert!(
                catalog.contains(kind),
                "catalog lost permission display kind {kind} — extend PERMISSION_KIND_COPY alongside PERMISSION_DISPLAY_KINDS"
            );
        }
        // The wire spellings of the activity states the catalog renders —
        // and the derived-only `stalled` / `died-tasks` / `signed-out` —
        // must all be explained.
        for state in [
            "reasoning",
            "responding",
            "tool-running",
            "awaiting-api",
            "parked-on-tasks",
            "rate-limited",
            "stalled",
            "died-tasks",
            "signed-out",
        ] {
            assert!(
                catalog.contains(state),
                "catalog stopped handling activity state {state}"
            );
        }
        // The context section rides the vitals store (normalize + merge
        // in this fragment) and feeds the header meter's fallback lane in
        // fragment 41 — pin both consumers so the wire section can't
        // silently lose its frontend.
        for marker in [
            "src.context",
            "context: incoming.context || existing.context",
        ] {
            assert!(
                fragment.contains(marker),
                "fragment 39 stopped carrying vitals.context ({marker})"
            );
        }
        let actions_fragment = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("static/app/41-session-window-actions.js"),
        )
        .expect("dashboard session-window-actions fragment");
        for marker in ["contextPctFromVitals", "vitals?.context", "usagePct"] {
            assert!(
                actions_fragment.contains(marker),
                "fragment 41 lost the context-meter vitals fallback ({marker})"
            );
        }
    }

    /// The vitals-catalog slice of fragment 39 (VITALS_SYMBOLS_BEGIN..END).
    fn vitals_catalog_slice() -> String {
        let fragment = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("static/app/39-session-windows.js"),
        )
        .expect("dashboard session-windows fragment");
        let begin = fragment
            .find("VITALS_SYMBOLS_BEGIN")
            .expect("catalog begin marker");
        let end = fragment
            .find("VITALS_SYMBOLS_END")
            .expect("catalog end marker");
        fragment[begin..end].to_string()
    }

    /// THE COMMISSIONED LABELING PIN (2026-07-28, Part 1 of the sealed
    /// findings): the 7-day overage window is a DISTINCT provider window
    /// — beside the base 7d chip, an identical prefix and pixel-identical
    /// gauge icon made two real allowances read as one chip rendered
    /// twice. Both distinctions live in the single label/symbol map
    /// ("derive, don't mirror"): the short label says "7d extra", the
    /// long name says "extra usage", and the icon resolver hands the
    /// overage window its own glyph variant.
    #[test]
    fn overage_window_labeled_distinct_in_the_single_map() {
        let catalog = vitals_catalog_slice();
        assert!(
            catalog.contains("'7d extra'"),
            "vitalsLimitLabelShort lost the overage window's distinct short label"
        );
        assert!(
            catalog.contains("'7-day extra usage'"),
            "vitalsLimitLabelLong lost the overage window's product wording"
        );
        assert!(
            catalog.contains("'gauge-plus' : 'gauge'"),
            "the limit icon resolver stopped giving the overage window its own glyph"
        );
        // The variant glyph must actually exist in the icon set, outside
        // the catalog slice.
        let fragment = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("static/app/39-session-windows.js"),
        )
        .expect("dashboard session-windows fragment");
        assert!(
            fragment.contains("'gauge-plus':"),
            "VITALS_ICON_PATHS lost the gauge-plus glyph"
        );
    }

    /// THE COMMISSIONED A11Y PIN (2026-07-28, Part 1 of the sealed
    /// findings): the 1 Hz in-place ticker updates chip text and title —
    /// and must update `aria-label` in the same pass (both the per-window
    /// chips and the compact attention chip, through the one shared aria
    /// grammar). The drift seen live: aria announcing ↻2:25:14 against a
    /// visible ↻2:07:43 in a long-lived grid.
    #[test]
    fn aria_countdown_tracks_ticker() {
        let fragment = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("static/app/39-session-windows.js"),
        )
        .expect("dashboard session-windows fragment");
        let tick_start = fragment
            .find("win.vitals.dataset.vitSig === signature")
            .expect("stable-DOM tick fast path");
        let tick_end = fragment[tick_start..]
            .find("return models.some((m) => m.ticking);")
            .map(|offset| tick_start + offset)
            .expect("tick fast path return");
        let tick_path = &fragment[tick_start..tick_end];
        assert!(
            tick_path.contains("chip.setAttribute('aria-label'"),
            "the in-place ticker stopped refreshing chip aria-labels"
        );
        assert!(
            tick_path.contains(
                "attnChip.setAttribute('aria-label', vitalsAttentionAriaLabel(attention))"
            ),
            "the in-place ticker stopped refreshing the attention chip's aria-label"
        );
        // One aria grammar, used by build AND tick — the announced text
        // can never fork from the rendered text.
        assert_eq!(
            fragment
                .matches("setAttribute('aria-label', vitalsAttentionAriaLabel(attention))")
                .count(),
            2,
            "build and tick must share the single attention aria grammar"
        );
    }
}
