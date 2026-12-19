use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// The wire/back-compat fission ledger view: just the groups, no extension
/// state. Read by the MCP `get_status` surface and embedded into rewind-record
/// snapshots (`context_rewind.rs`); see [`FissionLedgerDocument`] for the full
/// on-disk shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FissionLedger {
    pub groups: Vec<FissionGroup>,
}

/// One fission group: every branch spawned at a single `(parent session,
/// anchor item)` tool call, plus the optional canonical-continuation claim.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FissionGroup {
    pub group_id: String,
    pub parent_session_id: String,
    pub anchor_item_id: String,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_session_id: Option<String>,
    pub branches: Vec<FissionBranch>,
}

/// One spawned sibling/fork within a [`FissionGroup`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FissionBranch {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_session_id: Option<String>,
    /// Branch lifecycle status. Canonical vocabulary:
    /// `running | blocked | completed | failed | detached | cancelled`
    /// (legacy/observed values such as `ended`, `interrupted`, and `unknown`
    /// also occur — see [`normalize_branch_status`]). Kept as a free string
    /// for wire/back compat with ledgers written before the vocabulary
    /// existed. `detached` and `cancelled` are *sticky* once written:
    /// detach functions write `detached`, and the lifecycle watcher writes
    /// `cancelled` when it observes `AppEvent::Interrupted`. After either
    /// status exists, [`record_fission_observation`] refuses to overwrite it,
    /// so a stray completion event from a still-running child of a detached
    /// anchor cannot resurrect the branch. See [`branch_status_is_terminal`] /
    /// [`branch_status_is_sticky`].
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    pub raw_log: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
    pub updated_at: String,
}

/// The full on-disk fission ledger document: the wire/back-compat
/// [`FissionLedger`] groups plus the [`FissionLedgerExt`] extension state
/// (detach markers, import markers, charters, work metadata).
///
/// `FissionLedger`/`FissionGroup`/`FissionBranch` are constructed as full
/// struct literals elsewhere in the codebase (rewind-record snapshots and
/// their tests), so their field sets are frozen; everything the fission flow
/// needs beyond them lives in `ext`, inside the same atomically-written
/// `fission_ledger.json`. Old ledger files (no `ext` key) deserialize with an
/// empty extension, and old readers deserializing a new file simply ignore
/// `ext` — and while `ext` is empty the file stays byte-identical to the old
/// format.
///
/// Read-side callers that need detach/import/charter state (dashboard wiring,
/// MCP status tools) use [`read_fission_ledger_document`] /
/// [`read_fission_ledger_document_for_session`] instead of the plain ledger
/// readers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FissionLedgerDocument {
    #[serde(default)]
    pub groups: Vec<FissionGroup>,
    #[serde(default, skip_serializing_if = "FissionLedgerExt::is_empty")]
    pub ext: FissionLedgerExt,
}

impl FissionLedgerDocument {
    /// Split off the wire/back-compat ledger view (drops extension state).
    /// For callers that feed a plain [`FissionLedger`] into existing surfaces
    /// (e.g. rewind-record snapshots).
    #[allow(dead_code)] // wired by the fission/lineage integration stage
    pub fn into_ledger(self) -> FissionLedger {
        FissionLedger {
            groups: self.groups,
        }
    }

    /// Extension entry for a group, if any state was recorded for it.
    #[allow(dead_code)] // wired by the fission/lineage integration stage
    pub fn group_ext(&self, group_id: &str) -> Option<&FissionGroupExt> {
        self.ext.group(group_id)
    }

    /// Extension entry for a branch, if any state was recorded for it.
    #[allow(dead_code)] // wired by the fission/lineage integration stage
    pub fn branch_ext(&self, group_id: &str, branch_session_id: &str) -> Option<&FissionBranchExt> {
        self.ext.group(group_id)?.branch(branch_session_id)
    }

    /// True when the group has been detached (its anchor left the effective
    /// history, or it was explicitly severed).
    #[allow(dead_code)] // wired by the fission/lineage integration stage
    pub fn group_is_detached(&self, group_id: &str) -> bool {
        self.ext
            .group(group_id)
            .is_some_and(FissionGroupExt::is_detached)
    }
}

/// Extension state for the fission ledger (see [`FissionLedgerDocument`]).
/// Entries are keyed by group/branch ids and are created lazily, only when
/// something is recorded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FissionLedgerExt {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<FissionGroupExt>,
}

impl FissionLedgerExt {
    /// True when there is no extension state at all; used by serde so files
    /// without extension state stay byte-identical to the old format.
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Extension entry for a group, if any state was recorded for it.
    pub fn group(&self, group_id: &str) -> Option<&FissionGroupExt> {
        self.groups.iter().find(|group| group.group_id == group_id)
    }

    fn group_mut_or_insert(&mut self, group_id: &str) -> &mut FissionGroupExt {
        if let Some(idx) = self
            .groups
            .iter()
            .position(|group| group.group_id == group_id)
        {
            return &mut self.groups[idx];
        }
        self.groups.push(FissionGroupExt {
            group_id: group_id.to_string(),
            ..FissionGroupExt::default()
        });
        self.groups.last_mut().expect("pushed group ext")
    }
}

/// Per-group extension state, keyed by [`FissionGroup::group_id`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FissionGroupExt {
    pub group_id: String,
    /// RFC 3339 time the group was detached. Set once by
    /// [`detach_groups_with_invalid_anchors`] / [`detach_group`] and then
    /// preserved (re-detaching is a no-op), so it records the *first* moment
    /// the anchor was severed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_at: Option<String>,
    /// Why the group was detached (e.g.
    /// [`DETACH_REASON_ANCHOR_UNREACHABLE`], or a caller-supplied reason).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detach_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<FissionBranchExt>,
}

impl FissionGroupExt {
    /// True when the group has been detached.
    pub fn is_detached(&self) -> bool {
        self.detached_at.is_some()
    }

    /// Extension entry for a branch, if any state was recorded for it.
    pub fn branch(&self, branch_session_id: &str) -> Option<&FissionBranchExt> {
        self.branches
            .iter()
            .find(|branch| branch.session_id == branch_session_id)
    }

    fn branch_mut_or_insert(&mut self, branch_session_id: &str) -> &mut FissionBranchExt {
        if let Some(idx) = self
            .branches
            .iter()
            .position(|branch| branch.session_id == branch_session_id)
        {
            return &mut self.branches[idx];
        }
        self.branches.push(FissionBranchExt {
            session_id: branch_session_id.to_string(),
            ..FissionBranchExt::default()
        });
        self.branches.last_mut().expect("pushed branch ext")
    }
}

/// Per-branch extension state, keyed by [`FissionBranch::session_id`] within
/// the owning group.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FissionBranchExt {
    pub session_id: String,
    /// RFC 3339 time the branch's result was last explicitly imported into
    /// the active lineage (see [`mark_branch_imported`]); re-importing
    /// refreshes the timestamp. Import never changes the branch status — a
    /// detached branch stays detached even after its artifact is salvaged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_at: Option<String>,
    /// The charter the parent recorded at spawn time (model-driven fission via
    /// [`register_spawned_branch`]); observation-discovered branches have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter: Option<BranchCharter>,
    /// Files the branch reported changing: a first-seen-ordered, deduplicated
    /// union across [`update_branch_work`] calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    /// Test invocations the branch reported running, merged like
    /// `changed_files`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests_run: Vec<String>,
}

/// The scoped mandate a parent gives a model-driven fission branch at spawn
/// time. Stored per branch ([`FissionBranchExt::charter`]); supplied by the
/// spawn MCP tool that a later stage adds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct BranchCharter {
    /// What the branch exists to accomplish.
    pub objective: String,
    /// Optional write-scope constraint (e.g. paths the branch may edit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scope: Option<String>,
    /// Whether the spawner asked for an isolated worktree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worktree_requested: bool,
}

/// Identity and launch metadata for a branch being registered via
/// [`register_spawned_branch`]. Construct with functional-update syntax
/// (`NewSpawnedBranch { session_id, ..Default::default() }`) so later field
/// additions don't break callers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(dead_code)] // wired by the fission/lineage integration stage
pub struct NewSpawnedBranch {
    pub session_id: String,
    pub backend_session_id: Option<String>,
    pub worktree_path: Option<PathBuf>,
    pub task: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    /// Raw-log pointer; when `None` the ledger synthesizes the
    /// `session.jsonl#session_id=…` convention used by observed branches.
    pub raw_log: Option<String>,
}

/// What a detach call changed; returned so the rewind path can log/surface the
/// exact set of severed groups, flipped branches, and voided canonical claims.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DetachReport {
    /// Groups marked detached by this call (already-detached groups are not
    /// re-reported).
    pub detached_group_ids: Vec<String>,
    /// Branches whose status was flipped to `detached` by this call (branches
    /// already terminal kept their status and are not listed).
    pub detached_branch_session_ids: Vec<String>,
    /// Canonical claims cleared because the canonical branch was detached.
    pub cleared_canonicals: Vec<ClearedCanonical>,
}

impl DetachReport {
    /// True when the call changed nothing.
    #[allow(dead_code)] // wired by the fission/lineage integration stage
    pub fn is_empty(&self) -> bool {
        self.detached_group_ids.is_empty()
            && self.detached_branch_session_ids.is_empty()
            && self.cleared_canonicals.is_empty()
    }
}

/// A canonical claim voided by a detach: the branch that owned canonical
/// continuation was itself detached, and a detached branch cannot own
/// canonical continuation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClearedCanonical {
    pub group_id: String,
    pub canonical_session_id: String,
}

/// A passively observed fission event (a Codex collab/sub-agent tool call and
/// its reported children), assembled by the observation hooks in `main.rs` /
/// `mcp.rs` and fed to [`record_fission_observation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FissionObservation {
    pub parent_session_id: String,
    pub anchor_item_id: String,
    pub tool: String,
    pub status: String,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub branches: Vec<FissionBranchObservation>,
}

/// One child reported inside a [`FissionObservation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FissionBranchObservation {
    pub session_id: String,
    pub status: String,
    pub summary: Option<String>,
}

/// Why a canonical-continuation claim was refused. Returned by
/// [`claim_canonical`] / [`claim_canonical_checked`]; the
/// `claim_fission_canonical` MCP tool renders it via `Display`.
#[derive(Debug)]
pub enum ClaimCanonicalError {
    Io(io::Error),
    GroupNotFound(String),
    BranchNotFound {
        group_id: String,
        branch_session_id: String,
    },
    Conflict {
        group_id: String,
        expected: Option<String>,
        current: Option<String>,
    },
    /// The group is detached, or its anchor is no longer reachable from the
    /// active lineage. Canonical continuation can only be claimed at an anchor
    /// that is still part of the effective (post-rewind) history.
    AnchorDetached {
        group_id: String,
        anchor_item_id: String,
    },
    /// The claiming branch carries a sticky `detached`/`cancelled` status and
    /// therefore cannot own canonical continuation.
    BranchDetached {
        group_id: String,
        branch_session_id: String,
        status: String,
    },
}

impl fmt::Display for ClaimCanonicalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::GroupNotFound(group_id) => {
                write!(f, "fission group `{group_id}` was not found")
            }
            Self::BranchNotFound {
                group_id,
                branch_session_id,
            } => write!(
                f,
                "branch `{branch_session_id}` is not part of fission group `{group_id}`"
            ),
            Self::Conflict {
                group_id,
                expected,
                current,
            } => write!(
                f,
                "canonical claim conflict for `{group_id}`: expected {}, current {}",
                display_optional_id(expected),
                display_optional_id(current)
            ),
            Self::AnchorDetached {
                group_id,
                anchor_item_id,
            } => write!(
                f,
                "fission anchor `{anchor_item_id}` of group `{group_id}` is detached or no longer reachable from the active lineage; canonical continuation cannot be claimed at a detached anchor"
            ),
            Self::BranchDetached {
                group_id,
                branch_session_id,
                status,
            } => write!(
                f,
                "branch `{branch_session_id}` of fission group `{group_id}` is `{status}` and cannot claim canonical continuation"
            ),
        }
    }
}

impl std::error::Error for ClaimCanonicalError {}

impl From<io::Error> for ClaimCanonicalError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Absolute path of the fission ledger file under the session log dir; shared
/// by every reader/writer in this module.
pub fn ledger_path(log_dir: &Path) -> PathBuf {
    log_dir.join("fission_ledger.json")
}

/// Stable group id for a `(parent session, spawn anchor)` pair — the keying
/// shared by [`record_fission_observation`] and [`register_spawned_branch`],
/// so observed collab events and explicit registrations for the same anchor
/// land in the same group. Also used by external callers (MCP tools) to
/// address a group.
pub fn group_id(parent_session_id: &str, anchor_item_id: &str) -> String {
    // The slugs are lossy (non-alphanumerics collapse to `_`, truncated to 96
    // chars) and are joined with `-`, which is itself a legal slug char — so
    // distinct (parent, anchor) pairs can slug to the same string. Append a
    // stable hash of the exact raw bytes so the id stays collision-resistant
    // while the slug remains human-readable.
    format!(
        "fission-{}-{}-{}",
        stable_slug(parent_session_id),
        stable_slug(anchor_item_id),
        stable_pair_hash(parent_session_id, anchor_item_id),
    )
}

/// Read the plain wire/back-compat ledger (groups only, extension state
/// ignored); `Ok(None)` when no ledger file exists. Called by
/// [`read_fission_ledger_for_session`] and read sites that don't need
/// detach/import/charter state.
pub fn read_fission_ledger(log_dir: &Path) -> io::Result<Option<FissionLedger>> {
    let path = ledger_path(log_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::other)
}

/// Connected-component view of the plain ledger for one session. Called by
/// the MCP `get_status` surface (`mcp.rs`) and the rewind-record snapshot
/// path (`main.rs`).
pub fn read_fission_ledger_for_session(
    log_dir: &Path,
    session_id: &str,
) -> io::Result<Option<FissionLedger>> {
    let Some(ledger) = read_fission_ledger(log_dir)? else {
        return Ok(None);
    };
    Ok(filter_ledger_for_session(ledger, session_id))
}

/// Persist a plain (extension-less) ledger view. Pre-existing public write
/// surface, kept for external callers that own only the back-compat groups;
/// the in-module mutators now write through
/// [`persist_fission_ledger_document`] instead.
#[allow(dead_code)] // retained compat surface; in-module writers use the document path
pub fn persist_fission_ledger(log_dir: &Path, ledger: &FissionLedger) -> io::Result<()> {
    // Read-modify-write: take the same lock as the other mutators.
    let _guard = ledger_write_lock();
    // The caller only owns the back-compat ledger section; preserve whatever
    // extension state is already on disk so a plain-ledger writer can't
    // silently drop detach/import/charter records. A corrupt or unreadable
    // existing file falls back to writing without `ext`, matching the old
    // overwrite-to-heal behavior instead of introducing a new failure mode.
    let ext = read_fission_ledger_document(log_dir)
        .ok()
        .flatten()
        .map(|document| document.ext)
        .unwrap_or_default();
    persist_fission_ledger_document(
        log_dir,
        &FissionLedgerDocument {
            groups: ledger.groups.clone(),
            ext,
        },
    )
}

/// Read the full ledger document (groups + extension state); `Ok(None)` when
/// no ledger file exists. The read entry point for callers that need
/// detach/import/charter state — dashboard and MCP status wiring.
pub fn read_fission_ledger_document(log_dir: &Path) -> io::Result<Option<FissionLedgerDocument>> {
    let path = ledger_path(log_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::other)
}

/// Session-filtered document view: groups are filtered with the same
/// connected-component rule as [`read_fission_ledger_for_session`], and
/// extension entries follow their groups. For per-session dashboard/MCP
/// surfaces.
#[allow(dead_code)] // wired by the fission/lineage integration stage
pub fn read_fission_ledger_document_for_session(
    log_dir: &Path,
    session_id: &str,
) -> io::Result<Option<FissionLedgerDocument>> {
    let Some(document) = read_fission_ledger_document(log_dir)? else {
        return Ok(None);
    };
    let FissionLedgerDocument { groups, mut ext } = document;
    let Some(ledger) = filter_ledger_for_session(FissionLedger { groups }, session_id) else {
        return Ok(None);
    };
    let keep: BTreeSet<&str> = ledger
        .groups
        .iter()
        .map(|group| group.group_id.as_str())
        .collect();
    ext.groups
        .retain(|group| keep.contains(group.group_id.as_str()));
    Ok(Some(FissionLedgerDocument {
        groups: ledger.groups,
        ext,
    }))
}

/// Persist the full document atomically (same crash-safety rationale as
/// [`persist_fission_ledger`]). Internal mutators and any future caller that
/// owns extension state write through this.
pub fn persist_fission_ledger_document(
    log_dir: &Path,
    document: &FissionLedgerDocument,
) -> io::Result<()> {
    fs::create_dir_all(log_dir)?;
    let bytes = serde_json::to_vec_pretty(document).map_err(io::Error::other)?;
    // Atomic write so a crash mid-write can't truncate the ledger into invalid
    // JSON that the read side would then silently drop.
    crate::file_watcher::atomic_write(&ledger_path(log_dir), &bytes)
}

/// Upsert the `(parent, anchor)` group from a passively observed collab /
/// sub-agent event. Called by the external-agent supervision hooks in
/// `main.rs` / `mcp.rs` whenever a spawn/wait/status event is seen.
/// `Ok(None)` when the observation lacks the identifying ids.
///
/// Status handling: a sticky `detached`/`cancelled` branch status is never
/// overwritten (a detach must survive stray completion events from a child
/// that is still running — see [`branch_status_is_sticky`]); a terminal
/// status is never downgraded by a later, coarser non-terminal observation;
/// and a branch arriving late into a detached group is recorded for
/// observability but enters directly as `detached`.
pub fn record_fission_observation(
    log_dir: &Path,
    observation: FissionObservation,
) -> io::Result<Option<FissionGroup>> {
    let _guard = ledger_write_lock();
    let parent_session_id = clean_string(&observation.parent_session_id);
    let anchor_item_id = clean_string(&observation.anchor_item_id);
    if parent_session_id.is_none() || anchor_item_id.is_none() {
        return Ok(None);
    }
    let parent_session_id = parent_session_id.unwrap();
    let anchor_item_id = anchor_item_id.unwrap();
    let tool = clean_string(&observation.tool).unwrap_or_else(|| "spawn_agent".to_string());
    let now = chrono::Utc::now().to_rfc3339();
    let group_id = group_id(&parent_session_id, &anchor_item_id);
    let mut document = read_fission_ledger_document(log_dir)?.unwrap_or_default();
    let group_is_detached = document
        .ext
        .group(&group_id)
        .is_some_and(FissionGroupExt::is_detached);
    let idx = document
        .groups
        .iter()
        .position(|group| group.group_id == group_id);
    let group = if let Some(idx) = idx {
        &mut document.groups[idx]
    } else {
        document.groups.push(FissionGroup {
            group_id: group_id.clone(),
            parent_session_id: parent_session_id.clone(),
            anchor_item_id: anchor_item_id.clone(),
            tool: tool.clone(),
            objective: clean_string(observation.prompt.as_deref().unwrap_or_default()),
            prompt: clean_string(observation.prompt.as_deref().unwrap_or_default()),
            created_at: now.clone(),
            updated_at: now.clone(),
            canonical_session_id: None,
            branches: Vec::new(),
        });
        document.groups.last_mut().expect("pushed group")
    };

    group.parent_session_id = parent_session_id;
    group.anchor_item_id = anchor_item_id;
    group.tool = tool;
    if let Some(prompt) = clean_string(observation.prompt.as_deref().unwrap_or_default()) {
        group.objective = Some(prompt.clone());
        group.prompt = Some(prompt);
    }
    group.updated_at = now.clone();

    for branch in observation.branches {
        let Some(session_id) = clean_string(&branch.session_id) else {
            continue;
        };
        if session_id == group.parent_session_id {
            continue;
        }
        let status = normalize_status(
            clean_string(&branch.status)
                .as_deref()
                .unwrap_or(&observation.status),
        );
        // A detached group cannot host live branches: its anchor left the
        // effective history, so a late-arriving child is recorded for
        // observability but enters directly as `detached`.
        let status = if group_is_detached {
            "detached".to_string()
        } else {
            status
        };
        let summary = clean_string(branch.summary.as_deref().unwrap_or_default());
        let raw_log = format!("session.jsonl#session_id={session_id}");
        let branch_idx = group
            .branches
            .iter()
            .position(|existing| existing.session_id == session_id);
        if let Some(idx) = branch_idx {
            let existing = &mut group.branches[idx];
            // Sticky statuses (`detached`/`cancelled`) survive any later
            // observation: a detached branch's child may still be running and
            // will eventually emit stray completion events that must not
            // resurrect or "complete" the branch behind the supervisor's
            // back. Beyond that, don't let a stale/coarser observation
            // downgrade a terminal status (e.g. a receiver-only
            // `wait`/`completed` collab call re-recording an already-completed
            // child as `running`).
            if !branch_status_is_sticky(&existing.status)
                && (!branch_status_is_terminal(&existing.status)
                    || branch_status_is_terminal(&status))
            {
                existing.status = status;
            }
            if summary.is_some() {
                existing.summary = summary;
            }
            if existing.task.is_none() {
                existing.task = group.objective.clone();
            }
            if existing.model.is_none() {
                existing.model = clean_string(observation.model.as_deref().unwrap_or_default());
            }
            if existing.reasoning_effort.is_none() {
                existing.reasoning_effort =
                    clean_string(observation.reasoning_effort.as_deref().unwrap_or_default());
            }
            existing.updated_at = now.clone();
        } else {
            group.branches.push(FissionBranch {
                backend_session_id: Some(session_id.clone()),
                status,
                summary,
                task: group.objective.clone(),
                model: clean_string(observation.model.as_deref().unwrap_or_default()),
                reasoning_effort: clean_string(
                    observation.reasoning_effort.as_deref().unwrap_or_default(),
                ),
                worktree_path: None,
                raw_log,
                ephemeral: false,
                updated_at: now.clone(),
                session_id,
            });
        }
    }
    group
        .branches
        .sort_by(|a, b| a.session_id.cmp(&b.session_id));
    let updated = group.clone();
    persist_fission_ledger_document(log_dir, &document)?;
    Ok(Some(updated))
}

/// First-writer-wins / compare-and-swap canonical claim. Retained compat
/// surface: the `claim_fission_canonical` MCP tool moved to
/// [`claim_canonical_checked`] with an explicit reachability predicate. This
/// wrapper skips the anchor-reachability check but still refuses detached
/// groups and detached/cancelled branches — a detached branch can never own
/// canonical continuation, no matter which surface the claim arrives through.
/// New wiring should prefer [`claim_canonical_checked`] with a real predicate.
#[allow(dead_code)] // retained compat surface; live callers use claim_canonical_checked
pub fn claim_canonical(
    log_dir: &Path,
    group_id: &str,
    branch_session_id: &str,
    expected_canonical_session_id: Option<&str>,
) -> Result<FissionGroup, ClaimCanonicalError> {
    claim_canonical_checked(
        log_dir,
        group_id,
        branch_session_id,
        expected_canonical_session_id,
        |_| true,
    )
}

/// Claim a group's canonical branch while enforcing the invariant that a
/// branch can claim canonical continuation only at an anchor still reachable
/// from the active lineage. Called by the canonical-claim MCP tool / the
/// supervisor with a predicate over the effective (post-rewind) history:
/// `anchor_is_reachable` receives the group's `anchor_item_id` and answers
/// "is this item id still in effective history?".
///
/// Refusals beyond [`claim_canonical`]'s:
/// - [`ClaimCanonicalError::AnchorDetached`] when the group is already marked
///   detached or the predicate rejects its anchor;
/// - [`ClaimCanonicalError::BranchDetached`] when the claiming branch carries
///   a sticky `detached`/`cancelled` status.
pub fn claim_canonical_checked(
    log_dir: &Path,
    group_id: &str,
    branch_session_id: &str,
    expected_canonical_session_id: Option<&str>,
    anchor_is_reachable: impl Fn(&str) -> bool,
) -> Result<FissionGroup, ClaimCanonicalError> {
    let _guard = ledger_write_lock();
    let group_id = clean_string(group_id).unwrap_or_default();
    let branch_session_id = clean_string(branch_session_id).unwrap_or_default();
    let expected = expected_canonical_session_id.and_then(clean_string);
    let mut document = read_fission_ledger_document(log_dir)?.unwrap_or_default();
    let group_is_detached = document
        .ext
        .group(&group_id)
        .is_some_and(FissionGroupExt::is_detached);
    let group = document
        .groups
        .iter_mut()
        .find(|group| group.group_id == group_id)
        .ok_or_else(|| ClaimCanonicalError::GroupNotFound(group_id.clone()))?;
    if group_is_detached || !anchor_is_reachable(&group.anchor_item_id) {
        return Err(ClaimCanonicalError::AnchorDetached {
            group_id,
            anchor_item_id: group.anchor_item_id.clone(),
        });
    }
    let Some(branch) = group
        .branches
        .iter()
        .find(|branch| branch.session_id == branch_session_id)
    else {
        return Err(ClaimCanonicalError::BranchNotFound {
            group_id,
            branch_session_id,
        });
    };
    if branch_status_is_sticky(&branch.status) {
        return Err(ClaimCanonicalError::BranchDetached {
            group_id,
            branch_session_id,
            status: normalize_branch_status(&branch.status).to_string(),
        });
    }

    let current = group.canonical_session_id.clone();
    if let Some(expected) = expected {
        if current.as_deref() != Some(expected.as_str()) {
            return Err(ClaimCanonicalError::Conflict {
                group_id,
                expected: Some(expected),
                current,
            });
        }
    } else if current
        .as_deref()
        .is_some_and(|current| current != branch_session_id)
    {
        return Err(ClaimCanonicalError::Conflict {
            group_id,
            expected: None,
            current,
        });
    }

    group.canonical_session_id = Some(branch_session_id);
    group.updated_at = chrono::Utc::now().to_rfc3339();
    let updated = group.clone();
    persist_fission_ledger_document(log_dir, &document)?;
    Ok(updated)
}

/// Default `detach_reason` recorded by [`detach_groups_with_invalid_anchors`].
#[allow(dead_code)] // wired by the fission/lineage integration stage
pub const DETACH_REASON_ANCHOR_UNREACHABLE: &str = "anchor-unreachable";

/// Detach every fission group whose parent matches one of
/// `parent_session_id_candidates` and whose `anchor_item_id` fails
/// `anchor_is_reachable`. Called by the rewind path (the supervisor's
/// `apply_external_context_rewind`) right after a successful anchored
/// rollback: pass every id the rewound parent is known by (Intendant session
/// id and backend thread id — recording paths differ in which they store) and
/// a predicate answering "is this item id still in the effective post-rewind
/// history?".
///
/// Detaching a group flips every non-terminal branch to the sticky `detached`
/// status, stamps `detached_at` + `detach_reason`
/// ([`DETACH_REASON_ANCHOR_UNREACHABLE`]) on the group's extension entry, and
/// clears `canonical_session_id` if the canonical branch itself was detached
/// — a detached branch cannot own canonical continuation. Branches that
/// already reached a terminal status (`completed`, `failed`, …) keep it:
/// their recorded results stay real even though the join point is gone.
/// Already-detached groups are skipped, so the call is idempotent.
#[allow(dead_code)] // wired by the fission/lineage integration stage
pub fn detach_groups_with_invalid_anchors(
    log_dir: &Path,
    parent_session_id_candidates: &[String],
    anchor_is_reachable: impl Fn(&str) -> bool,
) -> io::Result<DetachReport> {
    let _guard = ledger_write_lock();
    let candidates: BTreeSet<&str> = parent_session_id_candidates
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .collect();
    let mut report = DetachReport::default();
    if candidates.is_empty() {
        return Ok(report);
    }
    let Some(mut document) = read_fission_ledger_document(log_dir)? else {
        return Ok(report);
    };
    let now = chrono::Utc::now().to_rfc3339();
    for group in document.groups.iter_mut() {
        if !candidates.contains(group.parent_session_id.as_str()) {
            continue;
        }
        if document
            .ext
            .group(&group.group_id)
            .is_some_and(FissionGroupExt::is_detached)
        {
            // Idempotence: an already-detached group keeps its original
            // detached_at/detach_reason and is not re-reported.
            continue;
        }
        if anchor_is_reachable(&group.anchor_item_id) {
            continue;
        }
        detach_group_in_place(
            group,
            &mut document.ext,
            DETACH_REASON_ANCHOR_UNREACHABLE,
            &now,
            &mut report,
        );
    }
    if !report.detached_group_ids.is_empty() {
        persist_fission_ledger_document(log_dir, &document)?;
    }
    Ok(report)
}

/// Detach a single group by id, with a caller-supplied reason. For explicit
/// "sever this group" intents (dashboard action, MCP tool, model-driven
/// cancellation flows). Same semantics as
/// [`detach_groups_with_invalid_anchors`] for the one group; idempotent —
/// re-detaching returns the group unchanged and keeps the original
/// `detached_at`/`detach_reason`. `ErrorKind::NotFound` when the group does
/// not exist.
#[allow(dead_code)] // wired by the fission/lineage integration stage
pub fn detach_group(log_dir: &Path, group_id: &str, reason: &str) -> io::Result<FissionGroup> {
    let _guard = ledger_write_lock();
    let group_id = clean_string(group_id).unwrap_or_default();
    let mut document = read_fission_ledger_document(log_dir)?.unwrap_or_default();
    let already_detached = document
        .ext
        .group(&group_id)
        .is_some_and(FissionGroupExt::is_detached);
    let Some(group) = document
        .groups
        .iter_mut()
        .find(|group| group.group_id == group_id)
    else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("fission group `{group_id}` was not found"),
        ));
    };
    if already_detached {
        return Ok(group.clone());
    }
    let now = chrono::Utc::now().to_rfc3339();
    let mut report = DetachReport::default();
    detach_group_in_place(group, &mut document.ext, reason, &now, &mut report);
    let updated = group.clone();
    persist_fission_ledger_document(log_dir, &document)?;
    Ok(updated)
}

/// Shared detach core: flips non-terminal branches to `detached`, stamps the
/// group's extension entry, clears a detached canonical claim, and records
/// what changed into `report`.
fn detach_group_in_place(
    group: &mut FissionGroup,
    ext: &mut FissionLedgerExt,
    reason: &str,
    now: &str,
    report: &mut DetachReport,
) {
    let group_ext = ext.group_mut_or_insert(&group.group_id);
    group_ext.detached_at = Some(now.to_string());
    group_ext.detach_reason = clean_string(reason);
    for branch in group.branches.iter_mut() {
        if branch_status_is_terminal(&branch.status) {
            continue;
        }
        branch.status = "detached".to_string();
        branch.updated_at = now.to_string();
        report
            .detached_branch_session_ids
            .push(branch.session_id.clone());
    }
    if let Some(canonical) = group.canonical_session_id.clone() {
        // A detached branch cannot own canonical continuation; a canonical
        // branch that finished before the detach keeps its claim (the claim
        // happened at a then-valid anchor and its result is still real).
        let canonical_detached = group.branches.iter().any(|branch| {
            branch.session_id == canonical && normalize_branch_status(&branch.status) == "detached"
        });
        if canonical_detached {
            report.cleared_canonicals.push(ClearedCanonical {
                group_id: group.group_id.clone(),
                canonical_session_id: canonical,
            });
            group.canonical_session_id = None;
        }
    }
    group.updated_at = now.to_string();
    report.detached_group_ids.push(group.group_id.clone());
}

/// Record that a branch's result was explicitly imported into the active
/// lineage. Called by the import flow (MCP tool / dashboard "import result"
/// action) after the parent pulled a branch's artifact or summary into its
/// own continuation. Stamps `imported_at` on the branch's extension entry
/// (re-importing refreshes it) and updates the summary when given.
///
/// Deliberately does NOT touch the branch status: import is artifact-level,
/// so a detached branch stays detached — the ledger keeps showing that the
/// branch's join point is gone even though its result was salvaged.
/// `ErrorKind::NotFound` when the group or branch does not exist.
#[allow(dead_code)] // wired by the fission/lineage integration stage
pub fn mark_branch_imported(
    log_dir: &Path,
    group_id: &str,
    branch_session_id: &str,
    summary: Option<&str>,
) -> io::Result<FissionGroup> {
    let _guard = ledger_write_lock();
    let group_id = clean_string(group_id).unwrap_or_default();
    let branch_session_id = clean_string(branch_session_id).unwrap_or_default();
    let mut document = read_fission_ledger_document(log_dir)?.unwrap_or_default();
    let now = chrono::Utc::now().to_rfc3339();
    let Some(group) = document
        .groups
        .iter_mut()
        .find(|group| group.group_id == group_id)
    else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("fission group `{group_id}` was not found"),
        ));
    };
    let Some(branch) = group
        .branches
        .iter_mut()
        .find(|branch| branch.session_id == branch_session_id)
    else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("branch `{branch_session_id}` is not part of fission group `{group_id}`"),
        ));
    };
    if let Some(summary) = summary.and_then(clean_string) {
        branch.summary = Some(summary);
    }
    branch.updated_at = now.clone();
    group.updated_at = now.clone();
    let updated = group.clone();
    document
        .ext
        .group_mut_or_insert(&group_id)
        .branch_mut_or_insert(&branch_session_id)
        .imported_at = Some(now);
    persist_fission_ledger_document(log_dir, &document)?;
    Ok(updated)
}

/// Record work metadata a branch reported (changed files, tests run) and
/// optionally refresh its summary. Called by the supervisor when a child
/// reports progress or completes (collab progress events, or the
/// branch-report MCP tool a later stage adds). Lists are merged as a
/// first-seen-ordered, deduplicated union — children may report cumulatively
/// or in deltas without losing earlier facts; an empty list leaves the stored
/// list unchanged. Even a metadata-free call bumps the branch's `updated_at`
/// (heartbeat). `ErrorKind::NotFound` when the group or branch does not
/// exist.
#[allow(dead_code)] // wired by the fission/lineage integration stage
pub fn update_branch_work(
    log_dir: &Path,
    group_id: &str,
    branch_session_id: &str,
    changed_files: &[String],
    tests_run: &[String],
    summary: Option<&str>,
) -> io::Result<FissionGroup> {
    let _guard = ledger_write_lock();
    let group_id = clean_string(group_id).unwrap_or_default();
    let branch_session_id = clean_string(branch_session_id).unwrap_or_default();
    let mut document = read_fission_ledger_document(log_dir)?.unwrap_or_default();
    let now = chrono::Utc::now().to_rfc3339();
    let Some(group) = document
        .groups
        .iter_mut()
        .find(|group| group.group_id == group_id)
    else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("fission group `{group_id}` was not found"),
        ));
    };
    let Some(branch) = group
        .branches
        .iter_mut()
        .find(|branch| branch.session_id == branch_session_id)
    else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("branch `{branch_session_id}` is not part of fission group `{group_id}`"),
        ));
    };
    if let Some(summary) = summary.and_then(clean_string) {
        branch.summary = Some(summary);
    }
    branch.updated_at = now.clone();
    group.updated_at = now;
    let updated = group.clone();
    let branch_ext = document
        .ext
        .group_mut_or_insert(&group_id)
        .branch_mut_or_insert(&branch_session_id);
    merge_unique(&mut branch_ext.changed_files, changed_files);
    merge_unique(&mut branch_ext.tests_run, tests_run);
    persist_fission_ledger_document(log_dir, &document)?;
    Ok(updated)
}

/// One branch's changed-file delta for [`update_branches_changed_files`].
#[derive(Debug, Clone)]
pub struct BranchChangedFiles {
    pub group_id: String,
    pub branch_session_id: String,
    pub changed_files: Vec<String>,
}

/// Batched changed-file accumulation for the lifecycle watcher: apply every
/// branch's delta in ONE read→modify→write cycle — one parse and one
/// atomic (fsync'd) write for the whole batch instead of one per branch per
/// file. Unknown groups/branches are skipped (stale watcher routes), and
/// nothing is written when no delta adds a new path — matching the
/// watcher's ignore-stale, dedup-first behavior around
/// [`update_branch_work`].
pub fn update_branches_changed_files(
    log_dir: &Path,
    updates: &[BranchChangedFiles],
) -> io::Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let _guard = ledger_write_lock();
    let mut document = read_fission_ledger_document(log_dir)?.unwrap_or_default();
    let now = chrono::Utc::now().to_rfc3339();
    let mut changed = false;
    for update in updates {
        let group_id = clean_string(&update.group_id).unwrap_or_default();
        let branch_session_id = clean_string(&update.branch_session_id).unwrap_or_default();
        let Some(group) = document
            .groups
            .iter_mut()
            .find(|group| group.group_id == group_id)
        else {
            continue;
        };
        let Some(branch) = group
            .branches
            .iter_mut()
            .find(|branch| branch.session_id == branch_session_id)
        else {
            continue;
        };
        let branch_ext = document
            .ext
            .group_mut_or_insert(&group_id)
            .branch_mut_or_insert(&branch_session_id);
        let before = branch_ext.changed_files.len();
        merge_unique(&mut branch_ext.changed_files, &update.changed_files);
        if branch_ext.changed_files.len() == before {
            continue;
        }
        changed = true;
        branch.updated_at = now.clone();
        group.updated_at = now.clone();
    }
    if !changed {
        return Ok(());
    }
    persist_fission_ledger_document(log_dir, &document)
}

/// Register a model-driven fission branch at its exact spawn anchor. Called by
/// the spawn MCP tool (added in a later stage) immediately after launching a
/// sibling/fork on the model's behalf, before any collab observation can
/// arrive. Creates the `(parent, anchor)` group if needed — same keying as
/// [`record_fission_observation`], so later observed collab events for the
/// same anchor merge into the same group — upserts the branch with status
/// `running`, and stores the charter on the branch's extension entry.
///
/// Group-level `objective`/`prompt` are filled by the first writer only:
/// charters are per-branch, so a sibling's later registration must not
/// clobber them. Re-registering an existing branch (e.g. a retried spawn)
/// treats the explicit metadata as authoritative but never downgrades a
/// terminal or sticky status. Refuses (`ErrorKind::InvalidInput`) to register
/// into a detached group: a severed anchor cannot host new live branches.
#[allow(dead_code)] // wired by the fission/lineage integration stage
pub fn register_spawned_branch(
    log_dir: &Path,
    parent_session_id: &str,
    anchor_item_id: &str,
    charter: BranchCharter,
    branch: NewSpawnedBranch,
) -> io::Result<FissionGroup> {
    let _guard = ledger_write_lock();
    let parent_session_id = clean_string(parent_session_id).ok_or_else(|| {
        invalid_input("register_spawned_branch requires a non-empty parent_session_id")
    })?;
    let anchor_item_id = clean_string(anchor_item_id).ok_or_else(|| {
        invalid_input("register_spawned_branch requires a non-empty anchor_item_id")
    })?;
    let session_id = clean_string(&branch.session_id).ok_or_else(|| {
        invalid_input("register_spawned_branch requires a non-empty branch session_id")
    })?;
    if session_id == parent_session_id {
        return Err(invalid_input(
            "a fission branch cannot be its own parent session",
        ));
    }
    let objective = clean_string(&charter.objective).ok_or_else(|| {
        invalid_input("register_spawned_branch requires a non-empty charter objective")
    })?;
    let charter = BranchCharter {
        objective: objective.clone(),
        write_scope: charter.write_scope.as_deref().and_then(clean_string),
        worktree_requested: charter.worktree_requested,
    };
    let now = chrono::Utc::now().to_rfc3339();
    let group_id = group_id(&parent_session_id, &anchor_item_id);
    let mut document = read_fission_ledger_document(log_dir)?.unwrap_or_default();
    if document
        .ext
        .group(&group_id)
        .is_some_and(FissionGroupExt::is_detached)
    {
        return Err(invalid_input(format!(
            "fission group `{group_id}` is detached; a severed anchor cannot host new branches"
        )));
    }
    let idx = document
        .groups
        .iter()
        .position(|group| group.group_id == group_id);
    let group = if let Some(idx) = idx {
        &mut document.groups[idx]
    } else {
        document.groups.push(FissionGroup {
            group_id: group_id.clone(),
            parent_session_id: parent_session_id.clone(),
            anchor_item_id: anchor_item_id.clone(),
            // Match the observation default so groups look uniform no matter
            // which path created them, and later collab observations for the
            // same anchor merge cleanly.
            tool: "spawn_agent".to_string(),
            objective: None,
            prompt: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            canonical_session_id: None,
            branches: Vec::new(),
        });
        document.groups.last_mut().expect("pushed group")
    };
    let task = branch.task.as_deref().and_then(clean_string);
    if group.objective.is_none() {
        group.objective = Some(objective.clone());
    }
    if group.prompt.is_none() {
        group.prompt = task.clone().or_else(|| Some(objective.clone()));
    }
    group.updated_at = now.clone();
    let backend_session_id = branch.backend_session_id.as_deref().and_then(clean_string);
    let model = branch.model.as_deref().and_then(clean_string);
    let reasoning_effort = branch.reasoning_effort.as_deref().and_then(clean_string);
    let raw_log = branch.raw_log.as_deref().and_then(clean_string);
    let worktree_path = branch.worktree_path.clone();
    if let Some(existing) = group
        .branches
        .iter_mut()
        .find(|existing| existing.session_id == session_id)
    {
        if !branch_status_is_sticky(&existing.status)
            && !branch_status_is_terminal(&existing.status)
        {
            existing.status = "running".to_string();
        }
        if backend_session_id.is_some() {
            existing.backend_session_id = backend_session_id;
        }
        if task.is_some() {
            existing.task = task;
        }
        if model.is_some() {
            existing.model = model;
        }
        if reasoning_effort.is_some() {
            existing.reasoning_effort = reasoning_effort;
        }
        if worktree_path.is_some() {
            existing.worktree_path = worktree_path;
        }
        if let Some(raw_log) = raw_log {
            existing.raw_log = raw_log;
        }
        existing.updated_at = now.clone();
    } else {
        group.branches.push(FissionBranch {
            session_id: session_id.clone(),
            backend_session_id,
            status: "running".to_string(),
            summary: None,
            task: task.or_else(|| Some(objective.clone())),
            model,
            reasoning_effort,
            worktree_path,
            raw_log: raw_log.unwrap_or_else(|| format!("session.jsonl#session_id={session_id}")),
            ephemeral: false,
            updated_at: now.clone(),
        });
        group
            .branches
            .sort_by(|a, b| a.session_id.cmp(&b.session_id));
    }
    let updated = group.clone();
    document
        .ext
        .group_mut_or_insert(&group_id)
        .branch_mut_or_insert(&session_id)
        .charter = Some(charter);
    persist_fission_ledger_document(log_dir, &document)?;
    Ok(updated)
}

fn filter_ledger_for_session(ledger: FissionLedger, session_id: &str) -> Option<FissionLedger> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return if ledger.groups.is_empty() {
            None
        } else {
            Some(ledger)
        };
    }

    let mut related: BTreeSet<String> = [session_id.to_string()].into_iter().collect();
    loop {
        let before = related.len();
        for group in &ledger.groups {
            let group_touches_related = related.contains(&group.parent_session_id)
                || group
                    .canonical_session_id
                    .as_ref()
                    .is_some_and(|id| related.contains(id))
                || group
                    .branches
                    .iter()
                    .any(|branch| related.contains(&branch.session_id));
            if group_touches_related {
                related.insert(group.parent_session_id.clone());
                if let Some(canonical) = &group.canonical_session_id {
                    related.insert(canonical.clone());
                }
                for branch in &group.branches {
                    related.insert(branch.session_id.clone());
                }
            }
        }
        if related.len() == before {
            break;
        }
    }

    let groups: Vec<FissionGroup> = ledger
        .groups
        .into_iter()
        .filter(|group| {
            related.contains(&group.parent_session_id)
                || group
                    .canonical_session_id
                    .as_ref()
                    .is_some_and(|id| related.contains(id))
                || group
                    .branches
                    .iter()
                    .any(|branch| related.contains(&branch.session_id))
        })
        .collect();
    if groups.is_empty() {
        None
    } else {
        Some(FissionLedger { groups })
    }
}

fn normalize_status(status: &str) -> String {
    match status.trim() {
        "inProgress" | "pendingInit" => "running".to_string(),
        "errored" => "failed".to_string(),
        // `notFound` is frequently transient (a state lookup miss while a child is
        // starting/migrating); treat it as non-terminal `unknown` rather than
        // conflating it with a definitive failure.
        "notFound" => "unknown".to_string(),
        "shutdown" => "ended".to_string(),
        "completed" | "interrupted" | "failed" | "running" => status.trim().to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "running".to_string(),
    }
}

fn clean_string(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// Merge `additions` into `target` as a first-seen-ordered, deduplicated
/// union, ignoring empty/whitespace-only entries. Lets children report
/// cumulatively or in deltas without losing earlier facts (see
/// [`update_branch_work`]).
fn merge_unique(target: &mut Vec<String>, additions: &[String]) {
    for addition in additions {
        let Some(addition) = clean_string(addition) else {
            continue;
        };
        if !target.contains(&addition) {
            target.push(addition);
        }
    }
}

/// Uniform `InvalidInput` error for the validation paths.
fn invalid_input(message: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// FNV-1a 64-bit fold; deterministic across processes and crate versions
/// (unlike `std`'s `DefaultHasher`), so it is safe for a persisted, equality-
/// matched key.
fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Stable hex hash of the exact (parent, anchor) bytes, length-prefixed so a
/// byte that straddles the field boundary can't forge a collision.
fn stable_pair_hash(parent_session_id: &str, anchor_item_id: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    hash = fnv1a(hash, &(parent_session_id.len() as u64).to_le_bytes());
    hash = fnv1a(hash, parent_session_id.as_bytes());
    hash = fnv1a(hash, &(anchor_item_id.len() as u64).to_le_bytes());
    hash = fnv1a(hash, anchor_item_id.as_bytes());
    format!("{hash:016x}")
}

/// Project a stored or observed branch status onto the canonical vocabulary
/// (`running | blocked | completed | failed | detached | cancelled`, see
/// [`FissionBranch::status`]):
///
/// - `inProgress` / `pendingInit` / `unknown` / `notFound`, the empty string,
///   and unrecognized values are non-terminal and map to `running`;
/// - `errored` maps to `failed`;
/// - `ended` / `shutdown` (a child whose lifecycle finished) map to
///   `completed`;
/// - `interrupted` / `canceled` (a child stopped before completion) map to
///   `cancelled`;
/// - canonical values pass through unchanged.
///
/// Called by status-display consumers (the dashboard Managed tab and MCP
/// fission status surfaces) that want a closed set to switch on, and
/// internally by [`branch_status_is_terminal`] and the detach/claim paths.
/// Stickiness is deliberately *not* derivable from the normalized value: use
/// [`branch_status_is_sticky`] (exact raw match), because a legacy
/// `interrupted` displays as `cancelled` yet must stay upgradeable by a real
/// completion observation.
pub fn normalize_branch_status(status: &str) -> &'static str {
    match status.trim() {
        "blocked" => "blocked",
        "completed" | "ended" | "shutdown" => "completed",
        "failed" | "errored" => "failed",
        "detached" => "detached",
        "cancelled" | "canceled" | "interrupted" => "cancelled",
        _ => "running",
    }
}

/// True for statuses whose branch lifecycle is finished: `completed`,
/// `failed`, `detached`, or `cancelled` after [`normalize_branch_status`]
/// folding (so the legacy `ended` / `interrupted` count too). A later,
/// coarser observation must not downgrade a terminal status back to
/// `running`, and the detach paths skip terminal branches so their recorded
/// results stay real even when the join point is severed. Called by
/// [`record_fission_observation`], [`register_spawned_branch`],
/// [`detach_groups_with_invalid_anchors`], and [`detach_group`].
pub fn branch_status_is_terminal(status: &str) -> bool {
    matches!(
        normalize_branch_status(status),
        "completed" | "failed" | "detached" | "cancelled"
    )
}

/// True for the *sticky* statuses — exactly `detached` or `cancelled`, raw
/// value. Sticky statuses are written by the detach paths or by lifecycle
/// observation of an `Interrupted` event, and no later observation may
/// overwrite them, not even with another terminal status: a detached branch's
/// child process may still be running and will eventually emit stray
/// completion events that must not resurrect or "complete" the branch behind
/// the supervisor's back. Matches the raw value rather than the normalized one
/// on purpose — the observation-recorded legacy `interrupted` normalizes to
/// `cancelled` for display but keeps its pre-vocabulary upgradeability.
/// Called by [`record_fission_observation`], [`register_spawned_branch`], and
/// [`claim_canonical_checked`].
pub fn branch_status_is_sticky(status: &str) -> bool {
    matches!(status.trim(), "detached" | "cancelled")
}

fn stable_slug(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('_');
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out.chars().take(96).collect()
    }
}

fn display_optional_id(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("<none>")
}

fn ledger_write_lock() -> MutexGuard<'static, ()> {
    static LEDGER_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LEDGER_WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
