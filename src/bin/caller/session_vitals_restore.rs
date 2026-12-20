//! Instant vitals hydration — the disk-recovery side of the session
//! vitals hub (`session_vitals.rs`, at its size budget, keeps only the
//! live producers).
//!
//! After a resume or daemon restart the Model/effort and permission
//! chips used to wait on the backend's first wire echo (seconds — or
//! forever, for restored sessions nobody resumes), and the context
//! meter waited on the first live usage snapshot. The ground truth
//! already sits on disk: the wrapper log dir's recorded launch config
//! (`session_agent_config.json`) and the backend's own transcript
//! (Claude Code stamps model / top-level effort / permissionMode /
//! usage / cwd on its `~/.claude/projects` records). This module reads
//! both and feeds the hub — under a strict precedence:
//!
//! **wire echo > launch config > disk snapshot**, per field, by
//! construction: the hydrator merges its two disk layers itself
//! (recorded launch config beats the transcript) and the hub folds the
//! result **fill-if-absent** ([`SessionVitalsHub::apply_recovered_facts`]
//! never overwrites a field a live producer stated), while every live
//! fold overwrites recovered values and clears their `recovered_at`
//! stamps. Races between the hydrator and a spawning backend are
//! harmless in either order.
//!
//! Recovered fields carry provenance stamps (`model_recovered_at_epoch`,
//! `permission_recovered_at_epoch`, the cache/context sections'
//! `recovered_at_epoch`) so frontends can caveat the chip ("from the
//! session log as of …"); disk-sourced permission facts keep
//! `permission_echoed: false`.
//!
//! Two call sites hydrate: the boot restore scan (same candidate walk
//! and newest-N cap as the git-target restore — [`restored_session_candidates`])
//! and the resume/attach lanes (`session_supervisor/launch.rs`, beside
//! `seed_resumed_git_vitals_locus`). Both emit
//! `AppEvent::SessionRecoveredFacts` — hub-internal, no outbound twin,
//! never persisted — and everything downstream (session-log vitals
//! rows, `session_state_lines` bootstrap, tunnel, Station, peers)
//! inherits from the hub's ordinary `SessionVitals` emission.
//!
//! This module also owns the hub's account rate-limit window
//! persistence: the per-account store (account truth that outlives any
//! session) survives restarts in a small versioned state file, and the
//! existing `observed_at_epoch` / reset-rollover degradation keeps a
//! stale restore honest. Reported percentages persist as reported;
//! nothing is ever synthesized.

use std::path::{Path, PathBuf};

use crate::event::{AppEvent, EventBus};
use crate::external_agent::AgentBackend;
use crate::project::ClaudeAuthMode;
use crate::session_config::SessionAgentConfig;
use crate::session_vitals::GitVitalsTargets;
use crate::types::{SessionCacheVitals, SessionConfigVitals, SessionContextVitals};

// ---------------------------------------------------------------------------
// Recovered facts + account rate-limit store (moved to intendant-workspace)
// ---------------------------------------------------------------------------

pub use intendant_protocol::dto::RecoveredSessionFacts;
#[allow(unused_imports)]
pub(crate) use crate::session_vitals::{
    account_limit_store_path, era_bucket_lapsed, load_account_limit_store,
    persist_account_limit_store, AccountLimitStoreState,
};

// ---------------------------------------------------------------------------
// Claude Code transcript tail extractor
// ---------------------------------------------------------------------------

/// The last usage entry a transcript records, in the fields the vitals
/// sections need (verified live against Claude Code 2.1.215–2.1.217
/// records: `message.usage` with the per-TTL `cache_creation` split).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RecordedUsage {
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    /// Per-TTL cache-write split (`cache_creation.ephemeral_{5m,1h}_input_tokens`)
    /// — the cache chip's TTL flavor.
    pub ephemeral_5m_tokens: u64,
    pub ephemeral_1h_tokens: u64,
    /// Epoch seconds of the record carrying this usage, when it stated a
    /// parseable `timestamp`.
    pub observed_at_epoch: Option<u64>,
}

impl RecordedUsage {
    fn footprint_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens + self.cache_creation_tokens + self.output_tokens
    }
}

/// Facts one bounded read of a Claude Code transcript yields — the
/// last-recorded value per field. Absent fields make no claim.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RecordedSessionFacts {
    /// `message.model` of the last main-thread assistant record.
    pub model: Option<String>,
    /// Top-level `effort` of the last main-thread assistant record
    /// (transcript-only in 2.1.217 — live stream envelopes don't carry
    /// it; absent = no claim, never inferred).
    pub effort: Option<String>,
    /// Top-level `permissionMode` (user records and the dedicated
    /// `permission-mode` records).
    pub permission_mode: Option<String>,
    /// Last main-thread usage entry with any tokens in it.
    pub usage: Option<RecordedUsage>,
    /// Top-level `cwd` of the last record stating one (any record type —
    /// identical scope to `latest_recorded_cwd`, which resume-locus
    /// seeding already trusts).
    pub cwd: Option<String>,
    /// Epoch seconds of the newest record that contributed any fact —
    /// the "as of" the recovered chips are caveated with.
    pub as_of_epoch: Option<u64>,
}

impl RecordedSessionFacts {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Fold one JSONL record, last-writer-wins per field. Sidechain
    /// records (in-band Task children) are skipped for the session facts
    /// — a child can run a different model, and its usage is the child's
    /// context, not the main thread's — but still count for `cwd`.
    fn fold_record(&mut self, obj: &serde_json::Value) {
        let record_epoch = obj
            .get("timestamp")
            .and_then(|t| t.as_str())
            .and_then(parse_record_epoch);
        if let Some(cwd) = obj
            .get("cwd")
            .and_then(|c| c.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            self.cwd = Some(cwd.to_string());
            self.as_of_epoch = record_epoch.or(self.as_of_epoch);
        }
        if obj.get("isSidechain").and_then(|v| v.as_bool()) == Some(true) {
            return;
        }
        let mut contributed = false;
        if let Some(mode) = obj
            .get("permissionMode")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            self.permission_mode = Some(mode.to_string());
            contributed = true;
        }
        if obj.get("type").and_then(|t| t.as_str()) == Some("assistant") {
            if let Some(model) = obj
                .get("message")
                .and_then(|m| m.get("model"))
                .and_then(|m| m.as_str())
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                self.model = Some(model.to_string());
                contributed = true;
            }
            if let Some(effort) = obj
                .get("effort")
                .and_then(|e| e.as_str())
                .map(str::trim)
                .filter(|e| !e.is_empty())
            {
                self.effort = Some(effort.to_string());
                contributed = true;
            }
            if let Some(usage) = obj
                .get("message")
                .and_then(|m| m.get("usage"))
                .and_then(|usage| recorded_usage_from_value(usage, record_epoch))
            {
                self.usage = Some(usage);
                contributed = true;
            }
        }
        if contributed {
            self.as_of_epoch = record_epoch.or(self.as_of_epoch);
        }
    }

    /// Whether every field the transcript can state is already known —
    /// the head-window fallback is only read for the remainder.
    fn saturated(&self) -> bool {
        self.model.is_some()
            && self.effort.is_some()
            && self.permission_mode.is_some()
            && self.usage.is_some()
            && self.cwd.is_some()
    }
}

/// A `message.usage` object → the recovered-usage fields. All-zero usage
/// carries no information (synthetic records) and claims nothing.
fn recorded_usage_from_value(
    usage: &serde_json::Value,
    observed_at_epoch: Option<u64>,
) -> Option<RecordedUsage> {
    let read = |key: &str| usage.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    let ephemeral = |key: &str| {
        usage
            .get("cache_creation")
            .and_then(|c| c.get(key))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
    };
    let recorded = RecordedUsage {
        input_tokens: read("input_tokens"),
        cache_read_tokens: read("cache_read_input_tokens"),
        cache_creation_tokens: read("cache_creation_input_tokens"),
        output_tokens: read("output_tokens"),
        ephemeral_5m_tokens: ephemeral("ephemeral_5m_input_tokens"),
        ephemeral_1h_tokens: ephemeral("ephemeral_1h_input_tokens"),
        observed_at_epoch,
    };
    (recorded.footprint_tokens() > 0).then_some(recorded)
}

/// ISO-8601 record timestamp → epoch seconds.
fn parse_record_epoch(timestamp: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(timestamp.trim())
        .ok()
        .map(|dt| dt.timestamp())
        .filter(|secs| *secs > 0)
        .map(|secs| secs as u64)
}

/// Byte windows for the bounded transcript read — the
/// `latest_recorded_cwd` shape (tail nearly always answers; the head is
/// the fallback for facts a tail of cwd-less oversized records missed).
const FACTS_TAIL_BYTES: u64 = 256 * 1024;
const FACTS_HEAD_BYTES: u64 = 64 * 1024;

/// The most recent session facts a Claude Code transcript records, in
/// two bounded reads (tail, then a head fallback for still-unknown
/// fields) — a resume must not pay a full parse of a multi-megabyte
/// transcript. `None` when the file can't be read or no scanned window
/// states any fact.
pub(crate) fn latest_recorded_session_facts(path: &Path) -> Option<RecordedSessionFacts> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let tail_start = len.saturating_sub(FACTS_TAIL_BYTES);
    file.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    // Lossy: a mid-file seek can split a multi-byte character; the
    // replacement bytes only ever corrupt the partial line the scan
    // skips anyway.
    let tail = String::from_utf8_lossy(&tail);
    let mut facts = fold_facts_in_lines(&tail, tail_start > 0);
    if tail_start > 0 && !facts.saturated() {
        let mut head = vec![0u8; FACTS_HEAD_BYTES.min(tail_start) as usize];
        file.seek(SeekFrom::Start(0)).ok()?;
        file.read_exact(&mut head).ok()?;
        let head = String::from_utf8_lossy(&head);
        let head_facts = fold_facts_in_lines(&head, false);
        // The tail is newer: head facts only fill fields the tail left
        // unknown, and never advance the as-of stamp on their own.
        if facts.model.is_none() {
            facts.model = head_facts.model;
        }
        if facts.effort.is_none() {
            facts.effort = head_facts.effort;
        }
        if facts.permission_mode.is_none() {
            facts.permission_mode = head_facts.permission_mode;
        }
        if facts.usage.is_none() {
            facts.usage = head_facts.usage;
        }
        if facts.cwd.is_none() {
            facts.cwd = head_facts.cwd;
        }
        if facts.as_of_epoch.is_none() {
            facts.as_of_epoch = head_facts.as_of_epoch;
        }
    }
    (!facts.is_empty()).then_some(facts)
}

/// Fold the complete JSONL lines of one chunk. `skip_first_line` drops
/// the leading partial line of a mid-file read; a trailing partial line
/// simply fails its JSON parse.
fn fold_facts_in_lines(chunk: &str, skip_first_line: bool) -> RecordedSessionFacts {
    let mut facts = RecordedSessionFacts::default();
    let mut lines = chunk.lines();
    if skip_first_line {
        let _ = lines.next();
    }
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) {
            facts.fold_record(&obj);
        }
    }
    facts
}

// ---------------------------------------------------------------------------
// Layer merge: recorded launch config over transcript snapshot
// ---------------------------------------------------------------------------

/// Merge the two disk layers into one recovered-facts payload for a
/// session of `backend`. Field precedence inside the hydrator: the
/// wrapper's recorded launch config (what Intendant asked the backend to
/// run — the same layer a live spawn emission states) beats the
/// transcript snapshot; the live-wire layer wins later at the hub by
/// fill-if-absent. Cache/context only ever come from the transcript's
/// usage record.
///
/// Stamps state where a field's value actually came from:
/// transcript-sourced fields carry the record's as-of epoch;
/// launch-config-sourced fields carry `launch_config_as_of_epoch` — the
/// config file's mtime on the boot lane, and `None` on the resume lane
/// (the effective config computed this instant is current intent, the
/// same claim the spawn's own launch emission makes moments later, so
/// no caveat is owed).
pub(crate) fn recovered_facts_from_layers(
    backend: &AgentBackend,
    launch_config: Option<&SessionAgentConfig>,
    launch_config_as_of_epoch: Option<u64>,
    recorded: Option<&RecordedSessionFacts>,
) -> RecoveredSessionFacts {
    let recorded_as_of = recorded.and_then(|facts| facts.as_of_epoch);
    let (config_model, config_effort, config_mode): (
        Option<&String>,
        Option<&String>,
        Option<&String>,
    ) = match (backend, launch_config) {
        (AgentBackend::ClaudeCode, Some(config)) => (
            config.claude_model.as_ref(),
            config.claude_effort.as_ref(),
            config.claude_permission_mode.as_ref(),
        ),
        (AgentBackend::Codex, Some(config)) => (
            config.codex_model.as_ref(),
            config.codex_reasoning_effort.as_ref(),
            None, // sandbox·approval pair handled below
        ),
        (AgentBackend::Kimi, Some(config)) => (
            config.kimi_model.as_ref(),
            config.kimi_thinking.as_ref(),
            config.kimi_permission_mode.as_ref(),
        ),
        (AgentBackend::Pi, Some(config)) => {
            (config.pi_model.as_ref(), config.pi_thinking.as_ref(), None)
        }
        (AgentBackend::Agy, Some(config)) => (config.agy_model.as_ref(), None, None),
        (_, None) => (None, None, None),
    };

    let mut config = SessionConfigVitals::default();
    let stamp_for = |from_config: bool| {
        if from_config {
            launch_config_as_of_epoch
        } else {
            recorded_as_of
        }
    };

    let recorded_model = recorded.and_then(|facts| facts.model.as_ref());
    if let Some(model) = config_model.or(recorded_model) {
        config.model = Some(model.clone());
        config.model_recovered_at_epoch = stamp_for(config_model.is_some());
    }
    let recorded_effort = recorded.and_then(|facts| facts.effort.as_ref());
    if let Some(effort) = config_effort.or(recorded_effort) {
        config.effort = Some(effort.clone());
    }

    // Permission mode + display kind, per backend vocabulary.
    match backend {
        AgentBackend::ClaudeCode => {
            let recorded_mode = recorded.and_then(|facts| facts.permission_mode.as_ref());
            if let Some(mode) = config_mode.or(recorded_mode) {
                config.permission_mode = Some(mode.clone());
                config.permission_kind =
                    intendant_core::vitals::claude_permission_kind(mode).map(str::to_string);
                config.permission_recovered_at_epoch = stamp_for(config_mode.is_some());
            }
        }
        AgentBackend::Codex => {
            // The launch pair renders exactly like the live launch-facts
            // emission ("sandbox · approval"); no transcript layer here
            // (the Codex rollout extractor is a flagged follow-up).
            let sandbox = launch_config
                .and_then(|c| c.codex_sandbox.as_deref())
                .map(str::trim)
                .unwrap_or_default();
            let approval = launch_config
                .and_then(|c| c.codex_approval_policy.as_deref())
                .map(str::trim)
                .unwrap_or_default();
            let mode = match (sandbox.is_empty(), approval.is_empty()) {
                (true, true) => None,
                (false, true) => Some(sandbox.to_string()),
                (true, false) => Some(approval.to_string()),
                (false, false) => Some(format!("{sandbox} · {approval}")),
            };
            if let Some(mode) = mode {
                config.permission_mode = Some(mode);
                config.permission_kind =
                    intendant_core::vitals::codex_permission_kind(approval, sandbox)
                        .map(str::to_string);
                config.permission_recovered_at_epoch = stamp_for(true);
            }
        }
        AgentBackend::Kimi => {
            if let Some(mode) = config_mode {
                config.permission_mode = Some(mode.clone());
                config.permission_kind =
                    crate::external_agent::kimi_code::kimi_permission_kind(mode)
                        .map(str::to_string);
                config.permission_recovered_at_epoch = stamp_for(true);
            }
        }
        // agy's terminal sandbox flag says nothing about the effective
        // ACP permission mode or the CLI's local allow/deny rules.
        AgentBackend::Agy => {}
        AgentBackend::Pi => {
            // Pi's provider/tool process is always supervised through
            // Intendant's approval extension; unlike the other external
            // engines this permission vocabulary is an adapter invariant,
            // not a user-selectable launch field.
            config.permission_mode =
                Some(crate::external_agent::pi::PI_PERMISSION_MODE.to_string());
            config.permission_kind = Some(intendant_core::vitals::PERMISSION_KIND_ASK.to_string());
            config.permission_recovered_at_epoch = launch_config_as_of_epoch.or(recorded_as_of);
        }
    }

    // Cache + context from the transcript's last usage record.
    let usage = recorded.and_then(|facts| facts.usage.as_ref());
    let (cache, context) = usage
        .map(|usage| {
            let model = config.model.as_deref().unwrap_or_default();
            (
                recovered_cache_vitals(usage),
                recovered_context_vitals(usage, model),
            )
        })
        .unwrap_or((None, None));

    RecoveredSessionFacts {
        source: Some(backend.as_short_str().to_string()),
        claude_auth_mode: (*backend == AgentBackend::ClaudeCode).then(|| {
            launch_config
                .and_then(|config| config.claude_auth_mode.as_deref())
                .and_then(|mode| ClaudeAuthMode::parse(mode).ok())
                .unwrap_or_default()
        }),
        config,
        cache,
        context,
    }
}

/// Cache receipt from a recorded usage entry — the
/// `cache_vitals_from_usage` formula over transcript fields. The TTL
/// flavor comes from the per-TTL split when it states one; a flat write
/// or a bare read falls back to the Anthropic 5-minute default (the
/// transcript is always an Anthropic backend). `last_activity_epoch` is
/// the record's own time — the client countdown then reads honestly
/// stale/cold instead of restarting.
fn recovered_cache_vitals(usage: &RecordedUsage) -> Option<SessionCacheVitals> {
    let sample_total = usage.cache_read_tokens + usage.cache_creation_tokens + usage.input_tokens;
    if sample_total == 0 {
        return None;
    }
    // Floor, never round — 100 must mean fully cache-served.
    let hit_pct = ((usage.cache_read_tokens * 100) / sample_total).min(100) as u8;
    let ttl_seconds = if usage.ephemeral_1h_tokens > 0 {
        Some(3600)
    } else if usage.ephemeral_5m_tokens > 0
        || usage.cache_creation_tokens > 0
        || usage.cache_read_tokens > 0
    {
        // A stated 5m split, a flat write, and a bare read all resolve to
        // the Anthropic 5-minute default.
        Some(300)
    } else {
        None
    };
    let observed = usage.observed_at_epoch?;
    Some(SessionCacheVitals {
        hit_pct: Some(hit_pct),
        last_activity_epoch: observed,
        ttl_seconds,
        recovered_at_epoch: Some(observed),
    })
}

/// Context footprint from a recorded usage entry — the live formula
/// (tokens = input + cache reads + cache writes + output; pct clamped by
/// the effective window) against the model family's known window, so a
/// 1M-window session never reads >100% against the 200k default.
fn recovered_context_vitals(usage: &RecordedUsage, model: &str) -> Option<SessionContextVitals> {
    let tokens_used = usage.footprint_tokens();
    if tokens_used == 0 {
        return None;
    }
    let window = crate::external_agent::claude_code::claude_model_context_window(model)
        .unwrap_or(crate::external_agent::claude_code::DEFAULT_CONTEXT_WINDOW);
    let effective_window = window.max(tokens_used);
    let usage_pct = (tokens_used as f64 / effective_window as f64) * 100.0;
    let observed = usage.observed_at_epoch?;
    Some(SessionContextVitals {
        tokens_used,
        context_window: effective_window,
        usage_pct,
        observed_at_epoch: observed,
        recovered_at_epoch: Some(observed),
    })
}

// ---------------------------------------------------------------------------
// Hydration call sites
// ---------------------------------------------------------------------------

/// One restored-session candidate from the on-disk session store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestoredSessionCandidate {
    pub session_id: String,
    /// Effective probe root: the worktree checkout for worktree
    /// sessions, else the recorded project root.
    pub root: PathBuf,
}

/// Cap on boot-time restoration. A long-lived store accumulates
/// thousands of non-ended session dirs (a real store measured ~2.1k
/// across ~100 distinct roots); the newest N by meta mtime cover the
/// session windows a dashboard realistically shows, and older idle
/// sessions regain their chips the moment they are resumed. Both boot
/// restore lanes — git-target registration and vitals hydration — run
/// over exactly this candidate list, so their coverage can't drift.
/// Registration is one-shot on the probe side: each restored target is
/// painted once and then holds off-cadence until live evidence
/// upgrades it (`session_vitals::TargetOrigin`), so the cap bounds a
/// single boot pass, not a standing per-tick git bill.
pub(crate) const RESTORED_TARGET_CAP: usize = 64;

/// Walk the session store for restore candidates: non-ended sessions
/// (scope mirrors the `SessionEnded` prune — a `completed` meta ended
/// before the restart), newest [`RESTORED_TARGET_CAP`] by meta mtime
/// (re-stamped on every lifecycle transition), worktree sessions keyed
/// by their checkout. Synchronous filesystem walk — call it from a
/// blocking context.
pub(crate) fn restored_session_candidates(home: &Path) -> Vec<RestoredSessionCandidate> {
    let logs_dir = crate::platform::intendant_home_in(home).join("logs");
    let Ok(entries) = std::fs::read_dir(&logs_dir) else {
        return Vec::new();
    };
    let mut restored: Vec<(std::time::SystemTime, RestoredSessionCandidate)> = Vec::new();
    for entry in entries.flatten() {
        let meta_path = entry.path().join("session_meta.json");
        let Ok(raw) = std::fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<crate::session_log::SessionMeta>(&raw) else {
            continue;
        };
        // Parity with the SessionEnded prune: completed = ended.
        if meta.status.as_deref() == Some("completed") {
            continue;
        }
        let root = meta
            .worktree
            .as_ref()
            .map(|worktree| worktree.path.clone())
            .or(meta.project_root);
        let Some(root) = root.filter(|root| !root.trim().is_empty()) else {
            continue;
        };
        let session_id = meta.session_id.trim().to_string();
        if session_id.is_empty() {
            continue;
        }
        let mtime = meta_path
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        restored.push((
            mtime,
            RestoredSessionCandidate {
                session_id,
                root: PathBuf::from(root),
            },
        ));
    }
    // Newest first; the cap keeps probe work and emission fan-out bounded.
    restored.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    restored
        .into_iter()
        .take(RESTORED_TARGET_CAP)
        .map(|(_, candidate)| candidate)
        .collect()
}

/// The boot restore pass: one candidate walk feeding both restore lanes
/// — git-target registration (insert-if-absent, exactly
/// `register_restored_session_targets`) and vitals hydration for each
/// candidate's wrapper dir. Returns (targets registered, sessions
/// hydrated). Synchronous — the boot call sites run it on the blocking
/// pool.
pub(crate) fn restore_session_vitals_at_boot(
    home: &Path,
    registry: &GitVitalsTargets,
    bus: &EventBus,
) -> (usize, usize) {
    let candidates = restored_session_candidates(home);
    let registered = candidates
        .iter()
        .filter(|candidate| {
            registry.register_restored(&candidate.session_id, candidate.root.clone())
        })
        .count();
    let mut hydrated = 0usize;
    for candidate in &candidates {
        let facts = recover_wrapper_session_facts(home, &candidate.session_id);
        let Some((facts, cwd)) = facts else {
            continue;
        };
        // First-hand locus seed, exactly like the resume lane: the
        // transcript's recorded cwd is where the session actually works
        // (a worktree the registered root knows nothing about).
        if let Some(cwd) = cwd.as_deref() {
            registry.seed_locus(&candidate.session_id, Path::new(cwd));
        }
        if !facts.is_empty() {
            hydrated += 1;
            bus.send(AppEvent::SessionRecoveredFacts {
                session_id: Some(candidate.session_id.clone()),
                facts: Box::new(facts),
            });
        }
    }
    (registered, hydrated)
}

/// Disk recovery for one wrapper session dir: the recorded launch config
/// (`session_agent_config.json`), the wrapper-index mapping to the
/// backend conversation, and — for Claude Code — the transcript tail.
/// Returns the merged facts plus the transcript's recorded cwd (the
/// boot locus seed). `None` when the wrapper resolves to no external
/// backend (native sessions have no disk layer beyond what the daemon
/// already replays).
fn recover_wrapper_session_facts(
    home: &Path,
    wrapper_session_id: &str,
) -> Option<(RecoveredSessionFacts, Option<String>)> {
    let log_dir = crate::platform::intendant_home_in(home)
        .join("logs")
        .join(wrapper_session_id);
    let launch_config = crate::session_config::read_log_dir_config(&log_dir);
    let config_as_of = launch_config.as_ref().and_then(|_| {
        log_dir
            .join(crate::session_config::SESSION_AGENT_CONFIG_FILE)
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_secs())
    });
    let conversation =
        crate::external_wrapper_index::conversation_for_wrapper(home, wrapper_session_id);
    let source = conversation
        .as_ref()
        .map(|(source, _)| source.clone())
        .or_else(|| {
            launch_config
                .as_ref()
                .and_then(|config| config.source.clone())
        });
    let backend = crate::external_agent::AgentBackend::from_str_loose(source.as_deref()?)?;
    let recorded = match (&backend, conversation.as_ref()) {
        (AgentBackend::ClaudeCode, Some((_, backend_session_id))) => {
            crate::web_gateway::find_claude_session_file(home, backend_session_id)
                .and_then(|transcript| latest_recorded_session_facts(&transcript))
        }
        _ => None,
    };
    let cwd = recorded.as_ref().and_then(|facts| facts.cwd.clone());
    let facts = recovered_facts_from_layers(
        &backend,
        launch_config.as_ref(),
        config_as_of,
        recorded.as_ref(),
    );
    Some((facts, cwd))
}

/// The resume/attach hydration lane, called beside
/// `seed_resumed_git_vitals_locus` with the just-computed effective
/// launch config: reads the backend transcript tail (Claude Code) off
/// the blocking pool and emits the merged recovered facts keyed exactly
/// like the lane's git-vitals registration. Fire-and-forget — the live
/// spawn's own launch emission and echoes win any race by construction.
pub(crate) fn hydrate_resumed_session_vitals(
    bus: EventBus,
    home: PathBuf,
    vitals_session_id: String,
    backend: AgentBackend,
    resume_token: String,
    launch_config: Option<SessionAgentConfig>,
) {
    if vitals_session_id.trim().is_empty() {
        return;
    }
    let work = move || {
        let recorded = match &backend {
            AgentBackend::ClaudeCode => {
                let token = resume_token.trim();
                if token.is_empty() {
                    None
                } else {
                    crate::web_gateway::find_claude_session_file(&home, token)
                        .and_then(|transcript| latest_recorded_session_facts(&transcript))
                }
            }
            // Other backends: launch-config layer only (transcript extractors
            // are a flagged follow-up).
            _ => None,
        };
        let facts = recovered_facts_from_layers(
            &backend,
            launch_config.as_ref(),
            // The effective config was computed this instant — current
            // intent, not a disk snapshot: no stamp (see
            // `recovered_facts_from_layers`).
            None,
            recorded.as_ref(),
        );
        if !facts.is_empty() {
            bus.send(AppEvent::SessionRecoveredFacts {
                session_id: Some(vitals_session_id),
                facts: Box::new(facts),
            });
        }
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(work);
    } else {
        work();
    }
}
