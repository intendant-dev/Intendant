use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use async_trait::async_trait;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::error::CallerError;
use crate::session_activity::ActivityObservation as ActivityObs;

use super::{
    normalize_plan_status, AgentConfig, AgentEvent, AgentImageAttachment, AgentThread,
    AgentUsageSnapshot, ApprovalCategory, ApprovalDecision, ConversationRewindOutcome,
    ExternalAgent, GoalActionOutcome, GoalEngine, SubAgentState, ToolCompletionStatus,
};

/// First heading of the supervision addendum that used to be appended to a
/// supervised session's first user prompt (retired — the materialized
/// skill catalog and the MCP server's self-describing schemas teach
/// capabilities; nothing is injected into prompts). Historical session
/// JSONLs carry the addendum forever, so consumers deriving task labels
/// or pairing transcript lanes from a supervised session's first user
/// message still strip everything from this marker on — this const and
/// every strip site stay, serving history.
pub const CLAUDE_CODE_BOOTSTRAP_ADDENDUM_MARKER: &str = "### Intendant Supervision";

/// Claude models currently ship a 200k context window; the authoritative
/// value arrives with the first `result` message's `modelUsage` map and
/// replaces this default.
/// Assumed context window until the first turn `result` reveals the real
/// one (`modelUsage.<model>.contextWindow`). Known residual: on a resumed
/// session whose model has a larger window (1M-beta) and >200k tokens on
/// board, the FIRST turn's mid-turn meter divides by this default and can
/// read >100% until that first result corrects it.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;

/// Placeholder thread id used until Claude Code reveals the native session
/// id (it stamps one on every stdout message once the first turn begins).
/// `AgentBackend::ClaudeCode::thread_id_is_canonical` treats exactly this
/// value as non-canonical.
const PLACEHOLDER_THREAD_ID: &str = "claude-code-session";

// ---------------------------------------------------------------------------
// Outbound JSONL types (stdin)
// ---------------------------------------------------------------------------

/// User message written to Claude Code stdin (JSONL).
#[derive(Serialize)]
struct CcUserMessage {
    #[serde(rename = "type")]
    msg_type: String,
    message: CcMessageContent,
    parent_tool_use_id: Option<String>,
}

#[derive(Serialize)]
struct CcMessageContent {
    role: String,
    content: Vec<CcContentBlock>,
}

/// One content block in an outbound user message. Claude Code's stream-json
/// stdin takes the Anthropic Messages content-block shapes, so images travel
/// natively as base64 blocks alongside the text (parse acceptance probed
/// live on 2.1.2xx with the adapter's exact spawn flags).
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum CcContentBlock {
    Text { text: String },
    Image { source: CcImageSource },
}

/// Anthropic-style base64 image source:
/// `{"type":"base64","media_type":…,"data":…}`.
#[derive(Serialize)]
struct CcImageSource {
    #[serde(rename = "type")]
    source_type: String,
    media_type: String,
    data: String,
}

impl CcContentBlock {
    fn text(text: impl Into<String>) -> Self {
        CcContentBlock::Text { text: text.into() }
    }

    fn image(img: &AgentImageAttachment) -> Self {
        CcContentBlock::Image {
            source: CcImageSource {
                source_type: "base64".into(),
                media_type: img.mime_type.clone(),
                data: img.base64.clone(),
            },
        }
    }
}

/// Control response written to stdin, answering a CLI→client
/// `control_request` (permission prompts arrive this way with
/// `--permission-prompt-tool stdio`).
#[derive(Serialize)]
struct CcControlResponse {
    #[serde(rename = "type")]
    msg_type: String,
    response: CcControlResponseInner,
}

#[derive(Serialize)]
struct CcControlResponseInner {
    subtype: String,
    request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Client→CLI control request. Interrupt is the only subtype Intendant
/// sends: it aborts the running turn (the turn's `result` arrives with
/// subtype `error_during_execution`) while the process stays usable for
/// follow-up turns.
#[derive(Serialize)]
struct CcControlRequest {
    #[serde(rename = "type")]
    msg_type: String,
    request_id: String,
    request: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

type SharedWriter = Arc<Mutex<BufWriter<ChildStdin>>>;

/// One in-flight `can_use_tool` permission request.
struct PendingCcApproval {
    /// Claude Code's control request id (Intendant hands frontends its own).
    cc_request_id: String,
    /// Original tool input. The allow response must echo it back as
    /// `updatedInput` — Claude Code 2.x validates the field's presence and
    /// fails the permission request without it.
    tool_input: serde_json::Value,
    /// `addRules`/allow entries from the request's own
    /// `permission_suggestions`, retargeted at the `session` destination.
    /// AcceptForSession returns these so the standing grant is exactly
    /// Claude Code's generalization of this call, held in process memory —
    /// never written into the checkout's settings files.
    session_rules: Vec<serde_json::Value>,
}

/// Pending approvals: Intendant request_id → the Claude Code request state.
type PendingApprovals = Arc<StdMutex<HashMap<String, PendingCcApproval>>>;

fn lock_pending(
    pending: &PendingApprovals,
) -> StdMutexGuard<'_, HashMap<String, PendingCcApproval>> {
    match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Waiters for `control_response`s to OUR outbound `control_request`s,
/// keyed by request_id — the correlated upgrade over the historically
/// fire-and-forget `write_control_request`. The reader completes a
/// waiter with the envelope's whole `response` object; requests without
/// a registered waiter keep the fire-and-forget log behavior.
type PendingControlResponses = Arc<StdMutex<HashMap<String, oneshot::Sender<serde_json::Value>>>>;

fn lock_pending_controls(
    pending: &PendingControlResponses,
) -> StdMutexGuard<'_, HashMap<String, oneshot::Sender<serde_json::Value>>> {
    match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The stream-json control subtype for CC's native in-place conversation
/// rewind. Present in the installed CLI since 2.1.218; `rewind_wire_subtype_canary`
/// pins this token and the probe mechanics, and
/// `tests/skills/session-fork-probes/` carries the live-binary probe run
/// on every CC bump.
pub(crate) const CLAUDE_REWIND_WIRE_SUBTYPE: &str = "rewind_conversation";

/// The CLI answers a rewind in ~0.1 s when idle and within its own 10 s
/// interrupt wait when aborting a turn; past this the subtype is being
/// ignored and the ladder should fall back.
const CC_REWIND_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// After a `result` line the CLI stays non-idle briefly (worst observed
/// 3.3 s → `"turn running"` refusals); this retry cadence and budget
/// absorb that window without masking a genuinely stuck session.
const CC_REWIND_BUSY_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
const CC_REWIND_BUSY_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);

/// What a scan of the installed CC binary says about the rewind wire
/// subtype. `Unknown` (unresolvable or unreadable executable — e.g. a
/// wrapper script) is treated optimistically by callers: the wire
/// refusal→fallback ladder catches a CLI that doesn't answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeRewindWireCapability {
    Supported,
    Unsupported,
    Unknown,
}

/// Capability-probe the configured CC executable for
/// [`CLAUDE_REWIND_WIRE_SUBTYPE`]. Reads the binary in chunks (the CLI
/// is ~250 MB) and caches the verdict per executable fingerprint, so
/// the cost is paid once per installed version, not per edit.
pub(crate) fn claude_rewind_wire_capability(command: &str) -> ClaudeRewindWireCapability {
    static CACHE: std::sync::OnceLock<StdMutex<HashMap<String, (String, bool)>>> =
        std::sync::OnceLock::new();
    let Some(fingerprint) =
        super::protocol_watch::executable_fingerprint(&super::AgentBackend::ClaudeCode, command)
    else {
        return ClaudeRewindWireCapability::Unknown;
    };
    let cache = CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
    {
        let guard = match cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some((digest, found)) = guard.get(&fingerprint.canonical_path) {
            if *digest == fingerprint.digest {
                return if *found {
                    ClaudeRewindWireCapability::Supported
                } else {
                    ClaudeRewindWireCapability::Unsupported
                };
            }
        }
    }
    let found = match binary_contains_token(
        Path::new(&fingerprint.canonical_path),
        CLAUDE_REWIND_WIRE_SUBTYPE.as_bytes(),
    ) {
        Ok(found) => found,
        Err(_) => return ClaudeRewindWireCapability::Unknown,
    };
    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.insert(fingerprint.canonical_path, (fingerprint.digest, found));
    if found {
        ClaudeRewindWireCapability::Supported
    } else {
        ClaudeRewindWireCapability::Unsupported
    }
}

/// Chunked byte-substring scan (8 MiB windows overlapped by the token
/// length), so a quarter-gigabyte executable never sits in memory whole.
fn binary_contains_token(path: &Path, token: &[u8]) -> std::io::Result<bool> {
    use std::io::Read;
    if token.is_empty() {
        return Ok(true);
    }
    const CHUNK: usize = 8 * 1024 * 1024;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; CHUNK + token.len() - 1];
    let mut carry = 0usize;
    loop {
        let read = file.read(&mut buf[carry..])?;
        if read == 0 {
            return Ok(false);
        }
        let filled = carry + read;
        if buf[..filled]
            .windows(token.len())
            .any(|window| window == token)
        {
            return Ok(true);
        }
        carry = token.len().saturating_sub(1).min(filled);
        let tail_start = filled - carry;
        buf.copy_within(tail_start..filled, 0);
    }
}

/// One observed limit rejection (`rate_limit_event` with a non-allowed
/// status), pending correlation with the turn's terminal result.
#[derive(Debug, Clone)]
struct CcLimitRejection {
    /// The `rateLimitType` window that rejected (`five_hour`, `seven_day`).
    window_kind: String,
    /// Unix seconds when that window resets, when the event carried one.
    resets_at_epoch: Option<u64>,
}

/// State shared between the adapter and its stdout reader task.
struct CcShared {
    /// Backend-native session id, captured from the first stdout message
    /// that carries one. `--resume` keeps the id stable across processes.
    session_id: StdMutex<Option<String>>,
    /// Set by `interrupt_turn`. The interrupted turn ends with a `result`
    /// of subtype `error_during_execution`; this flag keeps that expected
    /// outcome from being reported as a backend error.
    interrupt_pending: AtomicBool,
    /// Set by the rate-limit arm when the CLI reports a non-allowed
    /// status (`rejected`); consumed by `handle_result` so the turn's
    /// terminal result reads as ONE structured limit rejection instead of
    /// a mislabeled `backend error (success)` triple. Cleared by an
    /// explicit allowed/allowed_warning status. Same expected-outcome
    /// pattern as `interrupt_pending` above.
    limit_rejected: StdMutex<Option<CcLimitRejection>>,
    /// Set by `thread_action("compact")`. An out-of-band `/compact` ends
    /// with a FREE result (`num_turns: 0`, all-zero usage) that is not a
    /// conversation turn; this flag lets the reader absorb it so it cannot
    /// prematurely complete the next real turn.
    compact_pending: AtomicBool,
    /// Wrapper-level goal engine (the shared backend-agnostic
    /// `external_agent::GoalEngine`). Claude Code has no native `/goal`,
    /// so the adapter owns the operator goal and rides the universal
    /// `GoalUpdated`/`GoalCleared` rails (window chip, log persistence, and
    /// replay all come for free from the Codex-built plumbing).
    goal: StdMutex<GoalEngine>,
    /// Fresh tokens spent by this process — uncached input + cache creation +
    /// output, accumulated per result. The goal-budget currency: cache reads
    /// are excluded so a budget measures real work, not re-reads.
    cumulative_fresh_tokens: AtomicU64,
    /// True while a turn runs (user message written, result pending). Goal
    /// notices are written mid-turn (absorbed by the running turn) instead
    /// of being queued as a prelude for the next message.
    turn_active: AtomicBool,
    /// The permission mode Intendant asked the CLI to run — set at spawn
    /// alongside `--permission-mode`, updated by a live
    /// `set_permission_mode` switch — so the reader can reconcile the
    /// `system:init` echo against it.
    requested_permission_mode: StdMutex<String>,
    /// The effective mode the CLI last echoed in `system:init`. `None`
    /// until the first init.
    effective_permission_mode: StdMutex<Option<String>>,
    /// Wire-fact activity state machine (vitals `activity` section).
    /// Shared because its observations span both sides of the pipe: the
    /// writer half marks turn dispatch, the reader half everything else.
    activity: StdMutex<crate::session_activity::ActivityMachine>,
}

impl CcShared {
    fn new(resume_session: Option<String>) -> Self {
        Self {
            session_id: StdMutex::new(resume_session),
            interrupt_pending: AtomicBool::new(false),
            limit_rejected: StdMutex::new(None),
            compact_pending: AtomicBool::new(false),
            goal: StdMutex::new(GoalEngine::default()),
            cumulative_fresh_tokens: AtomicU64::new(0),
            turn_active: AtomicBool::new(false),
            requested_permission_mode: StdMutex::new("default".to_string()),
            effective_permission_mode: StdMutex::new(None),
            activity: StdMutex::new(crate::session_activity::ActivityMachine::default()),
        }
    }

    /// Feed the activity machine one wire observation; returns the vitals
    /// snapshot to publish when it changed (see `session_activity.rs`).
    fn observe_activity(
        &self,
        obs: crate::session_activity::ActivityObservation,
    ) -> Option<crate::types::SessionActivityVitals> {
        let mut machine = match self.activity.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        machine.observe(obs, crate::session_activity::epoch_seconds())
    }

    /// Whether the activity machine currently has a turn open (dispatch or
    /// task-wake seen, no settle yet). The reader's wake discriminator: a
    /// background-task notification with no open turn wakes the agent, a
    /// mid-turn one is plain bookkeeping. Deliberately the machine's view,
    /// not `turn_active` (the dispatch-side bool stays false through
    /// task-woken rounds Intendant never dispatched).
    fn activity_turn_active(&self) -> bool {
        let machine = match self.activity.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        machine.turn_active()
    }

    fn lock_goal(&self) -> std::sync::MutexGuard<'_, GoalEngine> {
        match self.goal.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn lock_limit_rejected(&self) -> StdMutexGuard<'_, Option<CcLimitRejection>> {
        match self.limit_rejected.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn set_limit_rejected(&self, rejection: CcLimitRejection) {
        *self.lock_limit_rejected() = Some(rejection);
    }

    fn take_limit_rejected(&self) -> Option<CcLimitRejection> {
        self.lock_limit_rejected().take()
    }

    fn clear_limit_rejected(&self) {
        *self.lock_limit_rejected() = None;
    }

    /// Flip an active operator goal to `usageLimited` because the
    /// provider rejected a turn at a rate limit; `None` when nothing
    /// changed (no goal, or not active).
    fn park_goal_for_usage_limit(&self) -> Option<crate::types::SessionGoal> {
        let fresh = self.fresh_tokens();
        self.lock_goal().park_for_usage_limit(fresh)
    }

    /// Resume a goal the limit itself parked; `None` when nothing changed.
    fn resume_goal_from_usage_limit(&self) -> Option<crate::types::SessionGoal> {
        let fresh = self.fresh_tokens();
        self.lock_goal().resume_from_usage_limit(fresh)
    }

    fn fresh_tokens(&self) -> u64 {
        self.cumulative_fresh_tokens.load(Ordering::Relaxed)
    }

    /// Refresh the goal after a turn result: recompute spend, flip an
    /// `active` goal to `budgetLimited` when the budget is exhausted, and
    /// return the updated snapshot for a `GoalUpdated` emission.
    fn refresh_goal_after_result(&self) -> Option<crate::types::SessionGoal> {
        let fresh = self.fresh_tokens();
        self.lock_goal().refresh_after_result(fresh)
    }

    fn session_id(&self) -> Option<String> {
        match self.session_id.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn set_session_id(&self, id: &str) {
        let mut guard = match self.session_id.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(id.to_string());
    }

    fn requested_permission_mode(&self) -> String {
        match self.requested_permission_mode.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn set_requested_permission_mode(&self, mode: &str) {
        let mut guard = match self.requested_permission_mode.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = mode.to_string();
    }

    /// The permission mode the CLI last reported running (`None` until
    /// the first echo). The reader's change edge for config-facts
    /// emissions, and the divergence-warning baseline.
    fn effective_permission_mode(&self) -> Option<String> {
        match self.effective_permission_mode.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn set_effective_permission_mode(&self, mode: &str) {
        let mut guard = match self.effective_permission_mode.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(mode.to_string());
    }
}

// ---------------------------------------------------------------------------
// Pure protocol helpers
// ---------------------------------------------------------------------------

/// Structured write paths of a Claude Code tool_use block, verbatim as the
/// wire input stated them: `Write`/`Edit` carry `file_path`, `NotebookEdit`
/// `notebook_path`. Feeds `AgentEvent::FileActivity` for the git-vitals
/// activity-locus tracker (the Codex `fileChange` twin) — structural wire
/// fields only, never derived from a rendered preview.
/// Observe a main-thread `ScheduleWakeup` tool_use — the Claude Code
/// harness's self-pacing loop timer, which lives inside the CC process
/// and dies with every backend respawn. Records the wire-proven pending
/// state in the [`crate::native_wakeup`] registry and returns the
/// durable-marker statement to emit (`Some(Some(_))` = armed/replaced,
/// `Some(None)` = the model stopped its loop, `None` = nothing
/// observable: no announced session id yet or an unparseable input).
/// Observation only — the call still renders as an ordinary tool row.
fn schedule_wakeup_marker_observation(
    session_id: Option<&str>,
    tool_use_id: &str,
    input: &serde_json::Value,
) -> Option<Option<crate::session_log::SessionNativeWakeupMeta>> {
    let session_id = session_id.map(str::trim).filter(|s| !s.is_empty())?;
    if input.get("stop").and_then(|v| v.as_bool()) == Some(true) {
        crate::native_wakeup::record_stopped(session_id);
        return Some(None);
    }
    // The wire schema says number; accept a float and round rather than
    // discarding a real arm over a fractional delay.
    let delay = input
        .get("delaySeconds")
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite() && *d > 0.0)?;
    let delay = crate::native_wakeup::clamp_delay_seconds(delay.round() as u64);
    let now_epoch = crate::session_activity::epoch_seconds();
    let record = crate::native_wakeup::NativeWakeupRecord {
        armed_at_epoch: now_epoch,
        fire_at_epoch: now_epoch + delay,
        prompt: crate::native_wakeup::bounded_prompt(
            input.get("prompt").and_then(|v| v.as_str()).unwrap_or(""),
        ),
        reason: input
            .get("reason")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        tool_use_id: tool_use_id.to_string(),
        rearmed_cause: None,
    };
    let meta = record.to_meta();
    crate::native_wakeup::record_armed(session_id, record);
    Some(Some(meta))
}

fn cc_write_tool_paths(tool_name: &str, input: &serde_json::Value) -> Vec<String> {
    if !matches!(tool_name, "Write" | "Edit" | "NotebookEdit") {
        return Vec::new();
    }
    ["file_path", "notebook_path"]
        .iter()
        .filter_map(|key| input.get(*key).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Human preview for a tool invocation: shell command, file path (plus the
/// model's own description when present), or a truncated JSON dump.
/// `pub(crate)`: the disk-transcript reconstruction
/// (`session_catalog::transcripts::parse_claude_session_entries`) builds the
/// same preview so hydrated tool-call rows are byte-identical to live ones.
pub(crate) fn tool_input_preview(input: &serde_json::Value) -> String {
    let raw = if let Some(cmd) = input.get("command").and_then(|c| c.as_str()) {
        cmd.to_string()
    } else if let Some(path) = input.get("file_path").and_then(|p| p.as_str()) {
        match input.get("description").and_then(|d| d.as_str()) {
            Some(desc) => format!("{path} — {desc}"),
            None => path.to_string(),
        }
    } else if let serde_json::Value::String(s) = input {
        s.clone()
    } else {
        input.to_string()
    };
    raw.chars().take(200).collect()
}

fn approval_category_for_tool(tool_name: &str) -> ApprovalCategory {
    match tool_name {
        "Edit" | "Write" | "NotebookEdit" => ApprovalCategory::FileChange,
        name if name.starts_with("mcp__") => ApprovalCategory::McpTool,
        _ => ApprovalCategory::CommandExecution,
    }
}

/// Parse an `AskUserQuestion` tool input into structured questions.
///
/// Returns `None` when the input doesn't carry at least one question with
/// text, so a malformed call degrades to the generic approval prompt
/// instead of being dropped.
fn parse_user_questions(input: &serde_json::Value) -> Option<Vec<crate::types::UserQuestion>> {
    let questions: Vec<crate::types::UserQuestion> = input
        .get("questions")?
        .as_array()?
        .iter()
        .filter_map(|q| {
            let text = q.get("question")?.as_str()?.trim();
            if text.is_empty() {
                return None;
            }
            let mut options = Vec::new();
            let mut previews = Vec::new();
            for opt in q
                .get("options")
                .and_then(|o| o.as_array())
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                // The schema says `{label, description}`, but older
                // CLIs sent plain strings — accept both.
                let (label, description) = match opt {
                    serde_json::Value::String(s) => (s.trim(), ""),
                    _ => {
                        let Some(label) = opt.get("label").and_then(|l| l.as_str()) else {
                            continue;
                        };
                        (
                            label.trim(),
                            opt.get("description")
                                .and_then(|d| d.as_str())
                                .unwrap_or(""),
                        )
                    }
                };
                if label.is_empty() {
                    continue;
                }
                // Claude Code's option schema also carries an optional
                // `preview` (mockups, code snippets) its own picker renders
                // on focus; surface it as an inline text card on the
                // dashboard rail, labeled by its option.
                let preview = opt
                    .get("preview")
                    .and_then(|p| p.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if !preview.is_empty() {
                    previews.push(crate::types::QuestionPreview {
                        label: label.to_string(),
                        source: crate::types::QuestionPreviewSource::Text {
                            content: crate::types::truncate_str(
                                preview,
                                crate::mcp::ASK_USER_MAX_TEXT_PREVIEW_BYTES,
                            )
                            .to_string(),
                        },
                    });
                }
                options.push(crate::types::UserQuestionOption {
                    label: label.to_string(),
                    description: description.trim().to_string(),
                });
            }
            Some(crate::types::UserQuestion {
                question: text.to_string(),
                header: q
                    .get("header")
                    .and_then(|h| h.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                options,
                multi_select: q
                    .get("multiSelect")
                    .and_then(|m| m.as_bool())
                    .unwrap_or(false),
                // CC's AskUserQuestion speaks multiSelect only — the
                // legacy bounds derivation applies; no consequence in its
                // vocabulary either.
                pick_min: None,
                pick_max: None,
                free_text: None,
                previews,
                consequence: String::new(),
            })
        })
        .collect();
    if questions.is_empty() {
        None
    } else {
        Some(questions)
    }
}

/// PermissionResult payload answering an `AskUserQuestion` request with the
/// human's answers. Echoes the original input (Claude Code validates
/// `updatedInput` against the tool's strict schema — only `questions`,
/// `answers`, `annotations`, `metadata` are legal keys) and adds
/// `answers: {question text → answer}`, exactly what the CLI's own
/// interactive picker returns.
fn question_answer_payload(
    pending: &PendingCcApproval,
    answers: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    let mut updated = pending.tool_input.clone();
    if !updated.is_object() {
        updated = serde_json::json!({});
    }
    if let Some(obj) = updated.as_object_mut() {
        obj.insert(
            "answers".into(),
            serde_json::to_value(answers).unwrap_or_else(|_| serde_json::json!({})),
        );
    }
    serde_json::json!({
        "behavior": "allow",
        "updatedInput": updated,
    })
}

/// Extract the `addRules`/allow suggestions from a `can_use_tool` request,
/// retargeted at the `session` destination. Claude Code's own suggestions
/// default to `localSettings`, which would persist policy into the
/// supervised checkout's `.claude/settings.local.json` — a supervised
/// backend must never mutate on-disk approval policy, so `session`
/// (process-memory, this run only) is the only destination ever returned.
fn session_scoped_permission_rules(request: &serde_json::Value) -> Vec<serde_json::Value> {
    let Some(suggestions) = request
        .get("permission_suggestions")
        .and_then(|s| s.as_array())
    else {
        return Vec::new();
    };
    suggestions
        .iter()
        .filter(|s| {
            s.get("type").and_then(|t| t.as_str()) == Some("addRules")
                && s.get("behavior").and_then(|b| b.as_str()) == Some("allow")
        })
        .map(|s| {
            let mut rule = s.clone();
            if let Some(obj) = rule.as_object_mut() {
                obj.insert(
                    "destination".into(),
                    serde_json::Value::String("session".into()),
                );
            }
            rule
        })
        .collect()
}

/// PermissionResult payload answering a `can_use_tool` request.
fn approval_response_payload(
    pending: &PendingCcApproval,
    decision: &ApprovalDecision,
) -> serde_json::Value {
    match decision {
        ApprovalDecision::Accept => serde_json::json!({
            "behavior": "allow",
            "updatedInput": pending.tool_input,
        }),
        ApprovalDecision::AcceptForSession => {
            let mut payload = serde_json::json!({
                "behavior": "allow",
                "updatedInput": pending.tool_input,
            });
            if !pending.session_rules.is_empty() {
                payload["updatedPermissions"] =
                    serde_json::Value::Array(pending.session_rules.clone());
            }
            payload
        }
        ApprovalDecision::Decline => serde_json::json!({
            "behavior": "deny",
            "message": "Denied by the Intendant supervisor",
        }),
        // Cancel aborts the whole turn, not just this tool call.
        ApprovalDecision::Cancel => serde_json::json!({
            "behavior": "deny",
            "message": "Cancelled by the Intendant supervisor",
            "interrupt": true,
        }),
    }
}

/// TTL flavor stated by a usage object's per-TTL `cache_creation` split:
/// 1-hour writes → 3600, else 5-minute writes → 300, else None (split
/// absent or all-zero — no statement). The split rides `assistant`
/// envelope and `message_start` usage; the flat `message_delta`/`result`
/// shapes drop it and carry only the summed counter.
fn cache_ttl_flavor_from_split(usage: &serde_json::Value) -> Option<u32> {
    let ephemeral = |key: &str| {
        usage
            .get("cache_creation")
            .and_then(|c| c.get(key))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
    };
    if ephemeral("ephemeral_1h_input_tokens") > 0 {
        Some(3600)
    } else if ephemeral("ephemeral_5m_input_tokens") > 0 {
        Some(300)
    } else {
        None
    }
}

/// Context-meter snapshot from an Anthropic API usage object. The reader
/// consumes this shape from `message_delta` stream events and the turn's
/// `result`; prompt-side tokens (fresh + cached) approximate the live
/// context footprint. Those shapes carry only the flat
/// `cache_creation_input_tokens` counter, so `fallback_ttl` supplies the
/// session's sticky flavor (learned from the shapes that DO carry the
/// per-TTL split) for cache writes without a split of their own.
fn usage_snapshot_from_api_usage(
    usage: &serde_json::Value,
    model: &str,
    context_window: u64,
    fallback_ttl: Option<u32>,
) -> Option<AgentUsageSnapshot> {
    let read = |key: &str| usage.get(key).and_then(|v| v.as_u64());
    let input = read("input_tokens")?;
    let output = read("output_tokens").unwrap_or(0);
    let cache_read = read("cache_read_input_tokens").unwrap_or(0);
    let cache_creation = read("cache_creation_input_tokens").unwrap_or(0);
    let prompt_tokens = input + cache_read + cache_creation;
    let tokens_used = prompt_tokens + output;
    // All-zero snapshots carry no information (the compact free result, some
    // synthetic results) and would stomp the dashboard meter to 0%.
    if tokens_used == 0 {
        return None;
    }
    // A footprint above the window means the WINDOW figure is stale, not
    // that the context is over-full (a resumed 1M-window session divided by
    // the 200k default read >100% until the first result corrected it).
    // Divide by the larger of the two: the meter tops out at 100% and the
    // corrected window restores precision on the next result.
    let effective_window = context_window.max(tokens_used);
    let usage_pct = if effective_window > 0 {
        (tokens_used as f64 / effective_window as f64) * 100.0
    } else {
        0.0
    };
    // TTL flavor for the cache-vitals countdown: only cache writes make a
    // flavor statement. A split of this usage's own is authoritative; a
    // flat write falls back to the session's last split-stated flavor,
    // then to the API's 5-minute default. Read-only usage stays None.
    let cache_ttl_seconds = match cache_ttl_flavor_from_split(usage) {
        Some(flavor) => Some(flavor),
        None if cache_creation > 0 => Some(fallback_ttl.unwrap_or(300)),
        None => None,
    };
    Some(AgentUsageSnapshot {
        provider: "anthropic".to_string(),
        model: model.to_string(),
        tokens_used,
        context_window: effective_window,
        hard_context_window: Some(effective_window),
        usage_pct,
        prompt_tokens,
        completion_tokens: output,
        cached_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        last_cache_read_tokens: cache_read,
        last_cache_creation_tokens: cache_creation,
        last_uncached_input_tokens: input,
        cache_ttl_seconds,
        // Attached by the reader from its rate-limit gauge state.
        limits: Vec::new(),
    })
}

/// The per-model `contextWindow` from a result's `modelUsage` map. Prefers
/// the entry for `model`, falls back to the first entry (the map usually
/// has exactly one).
fn context_window_from_model_usage(model_usage: &serde_json::Value, model: &str) -> Option<u64> {
    let map = model_usage.as_object()?;
    let entry = map.get(model).or_else(|| map.values().next())?;
    entry.get("contextWindow").and_then(|v| v.as_u64())
}

/// Known context windows by model-id family, per Anthropic's model catalog:
/// the Claude 5 family (Fable/Mythos/Sonnet 5), Opus 4.6+, and Sonnet 4.6
/// are 1M-window models; Haiku 4.5 is 200k. Matched on the id prefix so
/// dated snapshot ids (`claude-haiku-4-5-20251001`) resolve too. Only a
/// fallback: an explicit `modelUsage.contextWindow` report always wins.
/// Without this, a 1M-window session whose results never state a window is
/// divided by the 200k default — the footprint/window clamp then pins the
/// context meter at exactly 100% for the whole session (observed live on a
/// claude-fable-5 session at 442k real footprint).
///
/// `pub(crate)`: the vitals restore hydrator
/// (`session_vitals_restore.rs`) sizes a recovered transcript footprint
/// against this same table.
pub(crate) fn claude_model_context_window(model: &str) -> Option<u64> {
    const ONE_M: u64 = 1_000_000;
    let model = model.trim();
    for (prefix, window) in [
        ("claude-fable-5", ONE_M),
        ("claude-mythos-5", ONE_M),
        ("claude-opus-4-8", ONE_M),
        ("claude-opus-4-7", ONE_M),
        ("claude-opus-4-6", ONE_M),
        ("claude-sonnet-5", ONE_M),
        ("claude-sonnet-4-6", ONE_M),
        ("claude-haiku-4-5", 200_000),
    ] {
        if model.starts_with(prefix) {
            return Some(window);
        }
    }
    None
}

/// Map Intendant's configured permission mode onto Claude Code's CLI
/// values. Always yields a flag value — `default` included: when
/// `--permission-mode` is omitted the CLI resolves its default from the
/// user's own settings (`~/.claude/settings.json` `permissions.defaultMode`),
/// so the process can silently run a different mode than the one Intendant
/// recorded in the session's launch config. Canonicalization lives in
/// [`crate::project::normalize_claude_permission_mode`] (unknown values pass
/// through trimmed, deliberately — future CLI modes stay usable) so the
/// settings surfaces and this adapter agree on the vocabulary.
fn normalize_permission_mode(mode: &str) -> String {
    crate::project::normalize_claude_permission_mode(mode)
}

// ---------------------------------------------------------------------------
// Stream interpreter
// ---------------------------------------------------------------------------

/// Events to emit and JSONL lines to write back for one stdout line.
#[derive(Default)]
struct CcLineOutcome {
    events: Vec<AgentEvent>,
    outbound: Vec<String>,
    protocol_findings: Vec<super::protocol_watch::ProtocolFinding>,
    protocol_observed: bool,
    reported_version: Option<String>,
}

impl CcLineOutcome {
    fn log(&mut self, level: &str, message: impl Into<String>) {
        self.events.push(AgentEvent::Log {
            level: level.to_string(),
            message: message.into(),
        });
    }
}

/// One in-band Task/Agent sub-agent (the 2.1.x `Agent` tool; async by
/// default — the tool_result returns launch metadata immediately and the
/// child keeps streaming tagged envelopes, potentially past the parent
/// turn's `result`, until a `system:task_notification` reports the end).
struct CcTaskChild {
    /// Synthetic session id the child's activity is scoped to. Frontends
    /// see it as an ephemeral child session wired to the parent via a
    /// `session_relationship` — it is not resumable or addressable.
    child_id: String,
    /// A terminal state was already emitted. The latch guards against a
    /// duplicate terminal for the same run segment only: envelopes routed
    /// back into a terminal child (the main agent resuming the task — the
    /// stream re-enters tagged with the same spawn tool_use id) clear it
    /// again in `task_scope_for`, so the resumed run's own end can emit.
    terminal: bool,
}

/// Synthetic child session id for an in-band sub-agent. Derived from the
/// spawning tool_use id (the correlation key Claude Code stamps on child
/// envelopes as `parent_tool_use_id`), with the constant `toolu_01` prefix
/// stripped so 8-char short forms stay distinctive.
///
/// `pub(crate)`: the session catalog's task-thread resolver
/// (`web_gateway::session_catalog::task_threads`) maps these ids back to
/// the subagent transcript Claude Code persisted by minting each sidecar's
/// `toolUseId` through this SAME function — the sanitization must never
/// fork into a second copy.
pub(crate) fn task_tool_child_id(tool_use_id: &str) -> String {
    let suffix = tool_use_id
        .strip_prefix("toolu_")
        .unwrap_or(tool_use_id)
        .strip_prefix("01")
        .filter(|rest| rest.len() >= 8)
        .unwrap_or(tool_use_id.strip_prefix("toolu_").unwrap_or(tool_use_id));
    let safe: String = suffix
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("task-{safe}")
}

/// The in-band sub-agent spawn tool: `Agent` since Claude Code 2.1.x,
/// `Task` in earlier releases.
fn is_task_tool(name: &str) -> bool {
    name == "Agent" || name == "Task"
}

/// Durable spawn-binding facts for one in-band task, resolved from the
/// Claude Code store's subagent sidecar meta (`agent-<task_id>.meta.json`
/// carries the spawning `toolUseId`). This is the correlation that
/// survives supervisor/process rotation: `task_children` and `task_ids`
/// live in the per-process reader, so a terminal arriving in a LATER
/// process than the registration finds nothing in memory — the sidecar
/// meta is the only place the spawn binding outlives the process.
#[derive(Debug, Clone)]
pub(crate) struct CcTaskSpawnBinding {
    /// The spawning tool_use id — the key child envelopes carry as
    /// `parent_tool_use_id`, and the input to `task_tool_child_id`.
    pub(crate) tool_use_id: String,
    /// The spawn's `description`, for the synthesized terminal's context.
    pub(crate) description: Option<String>,
}

/// Injected resolver: stable `task_id` → durable spawn binding. Production
/// injects a Claude-store probe closure at the transport edge
/// (`ClaudeCodeAgent::initialize` resolves home there — the parser itself
/// never touches the real environment); tests inject map-backed closures.
pub(crate) type CcTaskSpawnResolver = Arc<dyn Fn(&str) -> Option<CcTaskSpawnBinding> + Send + Sync>;

/// `<task-notification>` block markers, shared with the session catalog's
/// hydration-lane synthesis (`web_gateway::session_catalog::task_threads`)
/// so the wire grammar has exactly one owner.
pub(crate) const TASK_NOTIFICATION_OPEN: &str = "<task-notification>";
pub(crate) const TASK_NOTIFICATION_CLOSE: &str = "</task-notification>";

/// `<tag>text</tag>` extraction inside one notification block — the same
/// tolerant, non-greedy read the hydration lane uses.
pub(crate) fn task_notification_tag_text(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = block.find(&open)? + open.len();
    let end = block[start..].find(&close)? + start;
    let text = block[start..end].trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// One queue-delivered `<task-notification>` block's terminal facts.
/// Claude Code has TWO wire shapes for a task's end: the live
/// `system:task_notification` stream event, and — when the CLI queues the
/// notification and injects it as a plain user message (observed live
/// 2026-07-22: every agent-task terminal of the evening arrived ONLY this
/// way, as `queue-operation` enqueue/dequeue plus a string-content `user`
/// envelope) — this XMLish block inside user text. Both must terminate
/// the child window.
#[derive(Debug, Clone)]
struct CcInjectedTaskNotification {
    task_id: Option<String>,
    tool_use_id: Option<String>,
    status: String,
    summary: Option<String>,
    output_file: Option<String>,
}

/// Every well-formed `<task-notification>` block in `text`, in order. A
/// block without a `<status>` carries no terminal fact and is skipped.
fn cc_injected_task_notifications(text: &str) -> Vec<CcInjectedTaskNotification> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(TASK_NOTIFICATION_OPEN) {
        let after_open = &rest[start + TASK_NOTIFICATION_OPEN.len()..];
        let (block, next) = match after_open.find(TASK_NOTIFICATION_CLOSE) {
            Some(end) => (
                &after_open[..end],
                &after_open[end + TASK_NOTIFICATION_CLOSE.len()..],
            ),
            None => (after_open, ""),
        };
        if let Some(status) = task_notification_tag_text(block, "status") {
            found.push(CcInjectedTaskNotification {
                task_id: task_notification_tag_text(block, "task-id"),
                tool_use_id: task_notification_tag_text(block, "tool-use-id"),
                status,
                summary: task_notification_tag_text(block, "summary"),
                output_file: task_notification_tag_text(block, "output-file"),
            });
        }
        rest = next;
    }
    found
}

/// One short line (~60 chars) describing a background task, for the
/// armed-set vitals and the wake-attribution log row.
fn bg_desc_snippet(text: &str) -> Option<String> {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > 60 {
        Some(format!("{}…", trimmed.chars().take(60).collect::<String>()))
    } else {
        Some(trimmed.to_string())
    }
}

/// Description for a `run_in_background` Bash tool_use: the model's own
/// `description` input when it gave one, else the command's head.
fn bg_desc_from_bash_input(input: &serde_json::Value) -> Option<String> {
    for key in ["description", "command"] {
        if let Some(desc) = input
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(bg_desc_snippet)
        {
            return Some(desc);
        }
    }
    None
}

/// One armed background command (`task_started` → `task_notification`
/// lifetime). `output_file` fills once the launch ack announces a path
/// (its `is_none` gates re-parsing) and stays `None` otherwise — never
/// guessed. The full inspector record — backend task id, launch epoch,
/// terminal status — lives in `crate::background_tasks`, mirrored at
/// each transition; this entry keeps only what the reader itself reads.
#[derive(Debug, Clone)]
struct BgArmedTask {
    tool_use_id: String,
    description: String,
    output_file: Option<std::path::PathBuf>,
}

/// A path string from the wire (launch-ack parse or a notification's
/// `output_file`), admitted only when non-empty and absolute — the
/// notification fixture with `"output_file":""` is real (probed), and a
/// relative path is ambiguous about whose cwd anchors it.
fn bg_wire_output_path(value: Option<&str>) -> Option<std::path::PathBuf> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Plan entries from a `TodoWrite` tool_use input, in `PlanUpdate` shape:
/// `(content, priority, status)` — todos carry no priority, and statuses
/// normalize to the shared plan vocabulary ("in_progress" → "inprogress").
fn cc_plan_entries(input: &serde_json::Value) -> Vec<(String, String, String)> {
    let Some(todos) = input.get("todos").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    todos
        .iter()
        .filter_map(|todo| {
            let content = todo
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let status = todo
                .get("status")
                .and_then(|v| v.as_str())
                .map(normalize_plan_status)
                .unwrap_or_default();
            Some((content.to_string(), String::new(), status))
        })
        .collect()
}

/// Insertion-ordered task-list state for one scope (the main thread or one
/// sub-agent child), folded from the incremental `TaskCreate`/`TaskUpdate`
/// tools — TodoWrite's successors send deltas, not full snapshots, so
/// rendering a plan takes running state. Keys are the CLI-assigned task ids;
/// a create whose result never yielded an id keeps its provisional
/// `pending:<tool_use_id>` key (quiet degradation — later updates by real id
/// then materialize a separate entry).
#[derive(Default)]
struct CcTaskListFold {
    order: Vec<String>,
    /// key → (subject, normalized status)
    tasks: HashMap<String, (String, String)>,
}

impl CcTaskListFold {
    /// Insert or update one task. `None` fields keep the existing values; a
    /// fresh entry fills them with a placeholder subject / "pending" (an
    /// update for a task whose creation predates this supervisor still
    /// deserves a row).
    fn upsert(&mut self, key: &str, subject: Option<String>, status: Option<String>) {
        if let Some(slot) = self.tasks.get_mut(key) {
            if let Some(subject) = subject {
                slot.0 = subject;
            }
            if let Some(status) = status {
                slot.1 = status;
            }
        } else {
            self.tasks.insert(
                key.to_string(),
                (
                    subject.unwrap_or_else(|| format!("Task #{key}")),
                    status.unwrap_or_else(|| "pending".to_string()),
                ),
            );
            self.order.push(key.to_string());
        }
    }

    /// Adopt the CLI-assigned id for a provisionally-keyed create, keeping
    /// its position.
    fn rekey(&mut self, old: &str, new: String) {
        let Some(value) = self.tasks.remove(old) else {
            return;
        };
        if self.tasks.contains_key(&new) {
            // Impossible in stream order (the model only learns the id from
            // this very result) — but on a collision the existing entry is
            // newer truth; just retire the provisional row.
            self.order.retain(|k| k != old);
            return;
        }
        if let Some(slot) = self.order.iter_mut().find(|k| **k == old) {
            *slot = new.clone();
        }
        self.tasks.insert(new, value);
    }

    fn remove(&mut self, key: &str) {
        if self.tasks.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }

    /// The full list in `PlanUpdate` shape: `(content, priority, status)`.
    fn entries(&self) -> Vec<(String, String, String)> {
        self.order
            .iter()
            .filter_map(|key| {
                let (subject, status) = self.tasks.get(key)?;
                Some((subject.clone(), String::new(), status.clone()))
            })
            .collect()
    }
}

/// The assigned id from a `TaskCreate` result ("Created task #12: …") — the
/// first `#`-prefixed digit run in the text.
fn cc_created_task_id(text: &str) -> Option<String> {
    for (idx, _) in text.match_indices('#') {
        let digits: String = text[idx + 1..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() {
            return Some(digits);
        }
    }
    None
}

/// Terminal summaries ride log lines; keep them one line and short.
fn task_summary_snippet(text: &str) -> Option<String> {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > 240 {
        Some(format!(
            "{}…",
            trimmed.chars().take(240).collect::<String>()
        ))
    } else {
        Some(trimmed.to_string())
    }
}

/// Spawn details for a task child, from the Agent tool_use input or the
/// `system:task_started` event.
#[derive(Default)]
struct CcTaskSpawn {
    tool_name: Option<String>,
    description: Option<String>,
    prompt: Option<String>,
    model: Option<String>,
}

/// Per-block cap on buffered streamed thinking text. Thinking blocks can
/// be long (extended-thinking budgets) but not unbounded; past the cap the
/// tail is dropped and the drain appends a truncation marker.
const THINKING_BUFFER_MAX_BYTES: usize = 512 * 1024;
/// Cap on a buffered streamed signature (real ones are a few hundred
/// bytes; a truncated signature simply won't match its envelope copy and
/// the drain falls back to FIFO order).
const THINKING_SIGNATURE_MAX_BYTES: usize = 4 * 1024;
/// Cap on concurrently buffered thinking blocks across all scopes —
/// defensive only: buffers drain on their envelope and clear at
/// message/turn/child boundaries, so this is reachable only if the wire
/// misbehaves. Oldest entries are evicted first.
const THINKING_BUFFER_MAX_BLOCKS: usize = 32;

/// One thinking block's streamed text, accumulated from `thinking_delta`
/// stream events until the completed assistant envelope drains it
/// (`CcReader::thinking_buffers`). Print-mode Claude Code ≥ 2.1.211 no
/// longer materializes thinking text into the assistant envelope — the
/// block arrives as `{"thinking":"","signature":…}` and the deltas hold
/// the only copy — while older CLIs still materialize it; buffering plus
/// a consume-always drain serves both without ever emitting twice.
#[derive(Default)]
struct CcThinkingBuffer {
    /// RAW wrapper `parent_tool_use_id` (None = the main thread).
    scope: Option<String>,
    /// The block's `content_block_*` stream index within its API message.
    index: u64,
    /// Accumulated `thinking_delta` text (capped).
    text: String,
    /// Accumulated `signature_delta` — equals the completed block's
    /// `signature` when the CLI provides one.
    signature: String,
    /// The text cap was hit; the drain appends a truncation marker.
    truncated: bool,
}

/// Append `src` to `dst` under a byte cap, cutting at a char boundary;
/// returns true when anything was dropped.
fn append_capped(dst: &mut String, src: &str, cap: usize) -> bool {
    let remaining = cap.saturating_sub(dst.len());
    if src.len() <= remaining {
        dst.push_str(src);
        return false;
    }
    let mut cut = remaining;
    while cut > 0 && !src.is_char_boundary(cut) {
        cut -= 1;
    }
    dst.push_str(&src[..cut]);
    true
}

/// Line-by-line interpreter for Claude Code's stream-json stdout. Pure with
/// respect to I/O — `process_line` returns the events to emit and any
/// auto-responses to write — so the protocol mapping is unit-testable
/// without a child process.
struct CcReader {
    shared: Arc<CcShared>,
    pending_approvals: PendingApprovals,
    /// Waiters for correlated outbound control requests; completed in
    /// `handle_control_response`, keyed by request_id.
    pending_control_responses: PendingControlResponses,
    /// True when an Intendant MCP endpoint was injected, so a missing or
    /// unhealthy `intendant` entry in the init message warrants a warning.
    expect_intendant_mcp: bool,
    approval_counter: u64,
    /// tool_use ids started but not yet completed, mapped to the synthetic
    /// child session that owns them (None = the main thread). Main-thread
    /// tools are force-closed as cancelled at turn end (an interrupted turn
    /// never reports results for its in-flight tools); child-owned tools
    /// survive turn end — async sub-agents legitimately outlive the turn —
    /// and close with their child instead.
    open_tools: HashMap<String, Option<String>>,
    /// In-band sub-agents by spawning tool_use id (the value child
    /// envelopes carry as `parent_tool_use_id`).
    task_children: HashMap<String, CcTaskChild>,
    /// `task_id` (the key `system:task_*` events use) → the SPAWN
    /// tool_use id, first-write-wins. Claude Code keys each
    /// `system:task_notification` by whichever tool_use initiated THAT
    /// run segment — the spawn for run #1, the resume message for a
    /// resumed run — while the task_id stays stable across runs and
    /// children stay keyed by the spawn id (the value child envelopes
    /// carry as `parent_tool_use_id`). The first binding for a task_id is
    /// therefore the spawn binding, and later `task_started`s for the
    /// same task must never overwrite it: this map is how a resumed
    /// run's notification finds its child again.
    task_ids: HashMap<String, String>,
    /// tool_use ids of plan-shaped calls (`TodoWrite`, `TaskUpdate`) already
    /// rendered as `PlanUpdate`, mapped to the tool name for failure logs, so
    /// their bookkeeping tool_result ("Todos have been modified
    /// successfully…") is dropped instead of rendered. Entries are removed
    /// when the result arrives; ids orphaned by an interrupted turn are
    /// inert (tool_use ids never recur) and merely idle here.
    plan_tools: HashMap<String, &'static str>,
    /// Per-scope folded task lists (None = the main thread) for the
    /// incremental `TaskCreate`/`TaskUpdate` tools. Print-mode Claude Code
    /// exposes these instead of `TodoWrite` (which it answers as "not
    /// enabled in this context"), so this fold is how supervised sessions
    /// surface plans at all.
    task_list_folds: HashMap<Option<String>, CcTaskListFold>,
    /// `TaskCreate` tool_use ids whose result — the only place the CLI
    /// reveals the assigned task id — hasn't arrived yet, mapped to the
    /// owning scope. An id orphaned by an interrupted turn leaves its
    /// provisional row parked as pending, mirroring the CLI's own
    /// uncertainty about whether the create took.
    pending_task_creates: HashMap<String, Option<String>>,
    /// Main-thread `Bash` tool_use ids launched with `run_in_background`,
    /// mapped to a short description — candidates only: arming waits for
    /// the CLI's own launch evidence (`system:task_started` with
    /// `task_type:"local_bash"`), whose notification lifecycle guarantees
    /// a disarm exists. Ids whose launch never materialized (denied,
    /// failed) idle here inertly, like `plan_tools` orphans.
    bg_task_candidates: HashMap<String, String>,
    /// The armed background-command set, in launch order. Non-empty at
    /// turn end means the session parks waiting on background work
    /// instead of going idle; entries disarm on their
    /// `system:task_notification` (completion, failure, or kill), which
    /// — arriving between turns — is the wake signal. Every arm/ack/
    /// disarm is mirrored into the inspector registry
    /// (`crate::background_tasks`) under the backend session id, which
    /// is what the gateway's background-task routes serve.
    bg_armed: Vec<BgArmedTask>,
    /// Latest rate-limit window per `rateLimitType` (`five_hour`,
    /// `seven_day`) from `rate_limit_event` — attached to outgoing usage
    /// snapshots for the vitals limit gauges. BTreeMap for stable order.
    limit_windows: std::collections::BTreeMap<String, crate::types::SessionLimitWindow>,
    /// Most recent model name seen (init message / message_start).
    model: String,
    context_window: u64,
    /// The window came from an explicit `modelUsage.contextWindow` report;
    /// once true, model-echo fallbacks never overwrite it.
    context_window_reported: bool,
    /// Raw usage of the turn's most recent API call (`message_delta`).
    /// The turn `result`'s own usage SUMS every call in the turn — spend,
    /// not footprint — so the end-of-turn context meter re-emits this
    /// last-call usage instead (a multi-call turn's summed usage exceeds
    /// the context window and read as >100%).
    last_call_usage: Option<serde_json::Value>,
    /// Sticky cache-TTL flavor from the most recent usage that carried the
    /// per-TTL `cache_creation` split (`assistant` envelopes,
    /// `message_start`). The snapshot-feeding `message_delta`/`result`
    /// shapes carry only the flat creation counter, which alone reads as
    /// the 5-minute default — wrong for every 1-hour-cache session
    /// (subscription Claude Code).
    cache_ttl_flavor: Option<u32>,
    /// Streamed thinking text accumulated per open block, in arrival order
    /// (the drain is FIFO within a scope). See `CcThinkingBuffer` for why
    /// the deltas must be kept at all.
    thinking_buffers: Vec<CcThinkingBuffer>,
    last_intendant_mcp_status: Option<String>,
    init_logged: bool,
    /// The echoed effective permission mode a divergence warning was
    /// already emitted for. `system:init` re-fires after every user
    /// message, so the warning fires once per distinct echoed value, not
    /// per init.
    permission_mode_warned: Option<String>,
    /// The CLI's last effort echo (2.1.2xx never states one; kept as the
    /// change edge if a future protocol does).
    effort_echo: Option<String>,
    /// The last `system:init` `cwd` a `CwdAnnounced` was emitted for.
    /// Init re-fires after every user message, so the git-vitals locus
    /// seed fires once per distinct working directory, not per init.
    cwd_echo: Option<String>,
    announced_session_id: Option<String>,
    /// Durable `task_id` → spawn-binding lookup (Claude-store sidecar
    /// metas), consulted when a task terminal arrives for ids this
    /// process never registered — the cross-process strand class: the
    /// registration lived in a previous reader instance (usage-limit
    /// kill, wrapper rotation), and dropping the terminal left child
    /// windows running forever. None in readers without a store
    /// (unit tests by default).
    task_spawn_resolver: Option<CcTaskSpawnResolver>,
}

impl CcReader {
    fn new(
        shared: Arc<CcShared>,
        pending_approvals: PendingApprovals,
        pending_control_responses: PendingControlResponses,
        expect_intendant_mcp: bool,
    ) -> Self {
        Self {
            shared,
            pending_approvals,
            pending_control_responses,
            expect_intendant_mcp,
            approval_counter: 0,
            open_tools: HashMap::new(),
            task_children: HashMap::new(),
            task_ids: HashMap::new(),
            plan_tools: HashMap::new(),
            task_list_folds: HashMap::new(),
            pending_task_creates: HashMap::new(),
            bg_task_candidates: HashMap::new(),
            bg_armed: Vec::new(),
            limit_windows: std::collections::BTreeMap::new(),
            model: "claude".to_string(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            context_window_reported: false,
            last_call_usage: None,
            cache_ttl_flavor: None,
            thinking_buffers: Vec::new(),
            last_intendant_mcp_status: None,
            init_logged: false,
            permission_mode_warned: None,
            effort_echo: None,
            cwd_echo: None,
            announced_session_id: None,
            task_spawn_resolver: None,
        }
    }

    /// Attach the durable spawn-binding resolver (see the field docs).
    fn with_task_spawn_resolver(mut self, resolver: CcTaskSpawnResolver) -> Self {
        self.task_spawn_resolver = Some(resolver);
        self
    }

    /// Durable spawn binding for `task_id`, when a resolver is attached
    /// and the store knows the task.
    fn resolve_task_spawn(&self, task_id: &str) -> Option<CcTaskSpawnBinding> {
        let resolver = self.task_spawn_resolver.as_ref()?;
        resolver(task_id)
            .filter(|binding| !binding.tool_use_id.trim().is_empty())
            .map(|binding| CcTaskSpawnBinding {
                tool_use_id: binding.tool_use_id.trim().to_string(),
                description: binding.description,
            })
    }

    /// Track the wire-echoed model and surface a config-facts update when
    /// it actually changed (`system:init` re-echoes every turn; a live
    /// `set_model` switch is confirmed by the next echo).
    fn note_model_echo(&mut self, model: &str, out: &mut CcLineOutcome) {
        if self.model == model {
            return;
        }
        self.model = model.to_string();
        // No result has stated a window yet: size the meter from the model
        // family instead of the 200k default (a 1M-window model against the
        // default reads as a meter pinned at 100%).
        if !self.context_window_reported {
            if let Some(window) = claude_model_context_window(model) {
                self.context_window = window;
            }
        }
        out.events.push(AgentEvent::ConfigFacts {
            facts: crate::types::SessionConfigVitals {
                model: Some(model.to_string()),
                ..Default::default()
            },
        });
    }

    /// Reconcile a CLI-echoed EFFECTIVE permission mode (init echo, or the
    /// 2.1.201 status-channel echo after a live switch) against the mode
    /// Intendant requested, and surface the echo as config facts. The echo
    /// is the truth — Claude Code resolves its mode through a 3-layer
    /// chain (runtime flag / project toml / user settings), so a
    /// divergence means the process runs under authority the recorded
    /// session config doesn't name.
    fn note_permission_mode_echo(&mut self, echoed: &str, out: &mut CcLineOutcome) {
        let changed = self.shared.effective_permission_mode().as_deref() != Some(echoed);
        self.shared.set_effective_permission_mode(echoed);
        let requested = self.shared.requested_permission_mode();
        if echoed != requested && self.permission_mode_warned.as_deref() != Some(echoed) {
            self.permission_mode_warned = Some(echoed.to_string());
            out.log(
                "warn",
                format!(
                    "Claude Code permission mode diverged: requested {requested}, running {echoed}"
                ),
            );
        }
        if changed {
            out.events.push(AgentEvent::ConfigFacts {
                facts: crate::types::SessionConfigVitals {
                    permission_mode: Some(echoed.to_string()),
                    permission_kind: intendant_core::vitals::claude_permission_kind(echoed)
                        .map(str::to_string),
                    permission_echoed: true,
                    ..Default::default()
                },
            });
        }
    }

    /// First-hand effort echo: adopt the CLI's own statement of the
    /// session's effort level and surface it as config facts when it
    /// actually changed. Probed on `system:init` (`effort` /
    /// `reasoningEffort`) and on assistant envelopes' top-level `effort`
    /// — the transcript records the latter on every assistant line, but
    /// the LIVE stream envelope does not carry it as of 2.1.217 (probed
    /// live: assistant envelope keys are message / parent_tool_use_id /
    /// request_id / session_id / timestamp / type / uuid), so the
    /// assistant arm is defensive future-proofing. Until a CLI states
    /// one, the launch `--effort` value seeds the config facts at spawn —
    /// effort is never inferred from output.
    fn note_effort_echo(&mut self, effort: &str, out: &mut CcLineOutcome) {
        if self.effort_echo.as_deref() == Some(effort) {
            return;
        }
        self.effort_echo = Some(effort.to_string());
        out.events.push(AgentEvent::ConfigFacts {
            facts: crate::types::SessionConfigVitals {
                effort: Some(effort.to_string()),
                ..Default::default()
            },
        });
    }

    /// Route one wire observation through the shared activity machine and
    /// queue the resulting vitals snapshot (if any) for the drain.
    fn observe_activity(&self, obs: ActivityObs, out: &mut CcLineOutcome) {
        if let Some(activity) = self.shared.observe_activity(obs) {
            out.events.push(AgentEvent::ActivityUpdate { activity });
        }
    }

    /// Sync the armed background-command set into the activity machine
    /// (call after every arm/disarm).
    fn observe_bg_tasks(&self, out: &mut CcLineOutcome) {
        let tasks: Vec<String> = self
            .bg_armed
            .iter()
            .map(|task| task.description.clone())
            .collect();
        self.observe_activity(ActivityObs::BackgroundTasksChanged { tasks }, out);
    }

    fn process_line(&mut self, line: &str) -> CcLineOutcome {
        let mut out = CcLineOutcome::default();
        let msg = match serde_json::from_str::<serde_json::Value>(line) {
            Ok(msg) => msg,
            Err(_) => {
                out.protocol_findings
                    .push(super::protocol_watch::ProtocolFinding::malformed());
                return out;
            }
        };
        out.protocol_findings
            .extend(super::protocol_watch::claude_findings(&msg));
        self.capture_session_id(&msg, &mut out);
        let msg_type = msg.get("type").and_then(|t| t.as_str()).unwrap_or("");

        // In-band sub-agent activity: assistant/user envelopes carry the
        // spawning tool_use id as top-level `parent_tool_use_id`. Route the
        // whole envelope to the child's synthetic session. (Complete
        // envelopes only — stream_events are never routed here: their one
        // per-scope concern, the thinking buffers, reads the raw tag itself
        // in `handle_stream_event`, and their activity claims stay
        // main-thread.)
        if matches!(msg_type, "assistant" | "user") {
            if let Some(child_id) = self.task_scope_for(&msg, &mut out) {
                let mut child_out = CcLineOutcome::default();
                match msg_type {
                    "assistant" => {
                        self.handle_assistant(&msg, &mut child_out, Some(child_id.as_str()))
                    }
                    _ => self.handle_user(&msg, &mut child_out, Some(child_id.as_str())),
                }
                out.events
                    .extend(child_out.events.into_iter().map(|ev| match ev {
                        // Already-scoped events (a nested task's terminal state
                        // targets the grandchild) keep their own scope.
                        ev @ AgentEvent::Scoped { .. } => ev,
                        ev => AgentEvent::scoped(Some(child_id.clone()), None, ev),
                    }));
                out.outbound.extend(child_out.outbound);
                return out;
            }
        }

        match msg_type {
            "system" => self.handle_system(&msg, &mut out),
            "assistant" => self.handle_assistant(&msg, &mut out, None),
            "user" => self.handle_user(&msg, &mut out, None),
            "stream_event" => self.handle_stream_event(&msg, &mut out),
            "result" => self.handle_result(&msg, &mut out),
            "control_request" => self.handle_control_request(&msg, &mut out),
            "control_response" => self.handle_control_response(&msg, &mut out),
            "rate_limit_event" => self.handle_rate_limit(&msg, &mut out),
            _ => {}
        }
        out
    }

    /// Resolve which child session a tagged envelope belongs to,
    /// materializing the child if the spawn wasn't observed (resumed
    /// transcript replay, or a spawn that predates this supervisor). The
    /// registration event this may push must stay unscoped: the drain
    /// learns the child→parent route from it.
    fn task_scope_for(
        &mut self,
        msg: &serde_json::Value,
        out: &mut CcLineOutcome,
    ) -> Option<String> {
        let ptid = msg
            .get("parent_tool_use_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();
        if !self.task_children.contains_key(&ptid) {
            // The lazy path exists for resume replays whose Agent tool_use
            // was never observed. An id currently open as an ordinary tool
            // is that command's own tool_use, never a spawn scope — route
            // such envelopes to the main thread instead of materializing a
            // ghost child (the task_started guard's belt, mirrored here).
            if self.open_tools.contains_key(&ptid) {
                return None;
            }
            let spawn = CcTaskSpawn {
                description: msg
                    .get("task_description")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                ..Default::default()
            };
            self.register_task_child(&ptid, None, spawn, out);
        }
        let child = self.task_children.get_mut(&ptid)?;
        if child.terminal {
            // The stream flowing into a terminal child proves the agent
            // lives again: a resumed Task run re-enters the same child
            // window (same spawn tool_use id), and its own end must be
            // able to emit — re-arm the once-guard. Deliberately no fresh
            // `SubAgentToolCall { inProgress }` rides the re-arm: the
            // frontend derives the window's active look from the scoped
            // stream itself and its end from the terminal's log line, not
            // from the inProgress state, while a re-registration event
            // would add parent-turn bookkeeping (AgentStarted/turn
            // counters) — and, arriving while the parent sits idle, would
            // open a spurious observe-drain round on it. The drain re-arms
            // its SessionEnded dedupe from the same scoped stream
            // (`thread_actions::note_external_subagent_liveness`). Side
            // effect, intended: a re-armed child is non-terminal again,
            // so shutdown (`close_open_task_children`) properly closes it.
            child.terminal = false;
        }
        Some(child.child_id.clone())
    }

    /// Register an in-band sub-agent and announce it as a synthetic child
    /// session (`SubAgentToolCall` status `inProgress` → the drain wires
    /// the relationship, creates the child window, and shows the spawn as
    /// the turn's work item — which is why the Agent tool_use deliberately
    /// does NOT also emit `ToolStarted`).
    fn register_task_child(
        &mut self,
        tool_use_id: &str,
        sender_scope: Option<&str>,
        spawn: CcTaskSpawn,
        out: &mut CcLineOutcome,
    ) {
        let tool_use_id = tool_use_id.trim();
        if tool_use_id.is_empty() || self.task_children.contains_key(tool_use_id) {
            return;
        }
        let child_id = task_tool_child_id(tool_use_id);
        self.task_children.insert(
            tool_use_id.to_string(),
            CcTaskChild {
                child_id: child_id.clone(),
                terminal: false,
            },
        );
        let sender_thread_id = sender_scope
            .map(str::to_string)
            .or_else(|| self.announced_session_id.clone())
            .unwrap_or_default();
        out.events.push(AgentEvent::SubAgentToolCall {
            item_id: tool_use_id.to_string(),
            tool: spawn.tool_name.unwrap_or_else(|| "Agent".to_string()),
            status: "inProgress".to_string(),
            sender_thread_id,
            receiver_thread_ids: vec![child_id.clone()],
            prompt: spawn
                .prompt
                .as_deref()
                .or(spawn.description.as_deref())
                .and_then(task_summary_snippet),
            model: spawn.model,
            reasoning_effort: None,
            agents: vec![SubAgentState {
                thread_id: child_id,
                status: "running".to_string(),
                message: spawn.description,
            }],
        });
    }

    /// Emit the child's terminal state exactly once: a scoped
    /// `SubAgentToolCall` whose agent state ends the child session in
    /// frontends, preceded by scoped cancellations for any of the child's
    /// still-open tools.
    fn emit_task_terminal(
        &mut self,
        tool_use_id: &str,
        outer_status: &str,
        state_status: &str,
        message: Option<String>,
        out: &mut CcLineOutcome,
    ) {
        let child_id = match self.task_children.get_mut(tool_use_id) {
            Some(child) if !child.terminal => {
                child.terminal = true;
                child.child_id.clone()
            }
            _ => return,
        };
        // Thread-scope boundary: the child's undrained streamed thinking
        // (interrupted mid-block) must not leak into a resumed run's
        // blocks.
        self.clear_thinking_buffers_for_scope(Some(tool_use_id));
        let owned: Vec<String> = self
            .open_tools
            .iter()
            .filter(|(_, owner)| owner.as_deref() == Some(child_id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for tool_id in owned {
            self.open_tools.remove(&tool_id);
            out.events.push(AgentEvent::scoped(
                Some(child_id.clone()),
                None,
                AgentEvent::ToolCompleted {
                    item_id: tool_id,
                    status: ToolCompletionStatus::Cancelled,
                    // Synthesized closer — no transcript line of its own.
                    message_uuid: None,
                },
            ));
        }
        out.events.push(AgentEvent::scoped(
            Some(child_id.clone()),
            None,
            AgentEvent::SubAgentToolCall {
                item_id: tool_use_id.to_string(),
                tool: "Agent".to_string(),
                status: outer_status.to_string(),
                sender_thread_id: self.announced_session_id.clone().unwrap_or_default(),
                receiver_thread_ids: vec![child_id.clone()],
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents: vec![SubAgentState {
                    thread_id: child_id,
                    status: state_status.to_string(),
                    message,
                }],
            },
        ));
    }

    /// The process is going away; close every child that never reported a
    /// terminal state so frontends don't show sub-agents running forever.
    fn close_open_task_children(&mut self, out: &mut CcLineOutcome) {
        let open: Vec<String> = self
            .task_children
            .iter()
            .filter(|(_, child)| !child.terminal)
            .map(|(tool_use_id, _)| tool_use_id.clone())
            .collect();
        for tool_use_id in open {
            self.emit_task_terminal(&tool_use_id, "interrupted", "shutdown", None, out);
        }
    }

    /// Claude Code stamps the native session id on every stdout message
    /// once the first turn begins. Announce it the first time it appears
    /// (and again if it ever changes) so the controller can upgrade its
    /// identity and resume records from the placeholder thread id.
    fn capture_session_id(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let Some(id) = msg
            .get("session_id")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        if self.announced_session_id.as_deref() == Some(id) {
            return;
        }
        // Fresh adoption of an id by THIS reader: still-running
        // inspector-registry records under it belong to a previous
        // process's background children (a resumed CLI does not own them
        // — their task events will never arrive here), and on an id
        // CHANGE the old id's records lose their observer the same way.
        // Flip them to died-with-restart instead of clearing: terminal
        // rows are history the owner can still inspect and re-run, and
        // the wrapper's respawn seams usually pre-marked them with the
        // specific restart cause (this generic mark then finds nothing
        // running). Precedes any arm this reader performs, since
        // adoption happens before the line's handler runs.
        let now_epoch = crate::session_activity::epoch_seconds();
        if let Some(previous) = self.announced_session_id.as_deref() {
            crate::background_tasks::mark_running_died_with_restart(
                previous,
                "a backend restart",
                now_epoch,
            );
            // An id CHANGE on this live reader: the arming process (and
            // its harness ScheduleWakeup timer) continues — only the key
            // rotated. Follow it, unlike the background-task records
            // above, whose OS children genuinely do not survive.
            crate::native_wakeup::migrate(previous, id);
        } else if let Some(taken) =
            crate::native_wakeup::take_over_at_respawn(id, "a backend restart")
        {
            // Fresh adoption of the id by THIS reader with a pending
            // harness-owned wakeup still on record: the process that
            // armed it is gone (a resumed CLI restores no timers), and
            // no supervision seam claimed the record first — the orphan
            // case (a re-dispatched session whose previous wrapper died
            // un-seamed). Take delivery over here, exactly like the
            // seams do, so the wake is re-armed instead of silently
            // lost.
            out.events.push(AgentEvent::Log {
                level: "info".to_string(),
                message: format!(
                    "⏰ A pending native scheduled wakeup from the previous backend process \
                     was re-armed by Intendant ({}) — the fresh process restores no \
                     harness timers",
                    crate::native_wakeup::due_phrase(taken.fire_at_epoch, now_epoch),
                ),
            });
            out.events.push(AgentEvent::NativeWakeupMarker {
                marker: Some(taken.to_meta()),
            });
        }
        crate::background_tasks::mark_running_died_with_restart(id, "a backend restart", now_epoch);
        self.announced_session_id = Some(id.to_string());
        self.shared.set_session_id(id);
        out.events.push(AgentEvent::NativeSessionId {
            session_id: id.to_string(),
        });
    }

    fn handle_system(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        match msg.get("subtype").and_then(|s| s.as_str()) {
            Some("init") => {
                out.protocol_observed = true;
                out.reported_version = super::protocol_watch::claude_reported_version(msg);
            }
            // General status channel (2.1.201): compaction progress and
            // permission-mode echoes arrive here.
            Some("status") => {
                if let Some(echoed) = msg.get("permissionMode").and_then(|m| m.as_str()) {
                    // The CLI's own echo of the live mode (e.g. after an
                    // accepted set_permission_mode switch).
                    self.note_permission_mode_echo(echoed, out);
                }
                if msg.get("status").and_then(|s| s.as_str()) == Some("compacting") {
                    out.log("info", "Compacting context…");
                } else if let Some(result) = msg.get("compact_result").and_then(|s| s.as_str()) {
                    out.log(
                        if result == "success" { "info" } else { "warn" },
                        format!("Context compaction {result}"),
                    );
                }
                return;
            }
            Some("compact_boundary") => {
                let pre_tokens = msg
                    .get("compact_metadata")
                    .and_then(|m| m.get("pre_tokens"))
                    .and_then(|t| t.as_u64());
                out.log(
                    "info",
                    match pre_tokens {
                        Some(tokens) => format!(
                            "Context compacted — {tokens} tokens summarized into a fresh window"
                        ),
                        None => "Context compacted".to_string(),
                    },
                );
                return;
            }
            // Async sub-agent lifecycle (2.1.x `Agent` tool).
            Some("task_started") => {
                self.handle_task_started(msg, out);
                return;
            }
            Some("task_notification") => {
                self.handle_task_notification(msg, out);
                return;
            }
            // task_progress duplicates what the child's scoped tool events
            // already show live; task_updated's terminal patch is followed
            // by the authoritative task_notification;
            // background_tasks_changed (2.1.206) mirrors the background-task
            // tray, which the per-task signals already cover — including
            // the armed set (task_started arms, task_notification disarms);
            // reconciling from the tray instead would eat wake attribution,
            // since the emptied tray precedes the notification (probed).
            Some("task_progress") | Some("task_updated") | Some("background_tasks_changed") => {
                return
            }
            // The CLI's own notice of a commit/push/merge/rebase it
            // performed (2.1.216). Forwarded as a freshness hint so the
            // git chip and Changes tab refresh ahead of the vitals poll
            // tick; git itself stays the source of truth, so a missing or
            // bogus notice can never corrupt derived state.
            Some("vcs_state_changed") => {
                let kind = msg
                    .get("kind")
                    .and_then(|k| k.as_str())
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .unwrap_or("unknown");
                let cwd = msg
                    .get("cwd")
                    .and_then(|c| c.as_str())
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(str::to_string);
                out.events.push(AgentEvent::VcsActivity {
                    kind: kind.to_string(),
                    cwd,
                });
                return;
            }
            // The CLI linked this session to a PR it published (2.1.216).
            // Wire fields verbatim; the drain owns URL validation.
            Some("code_change_published") => {
                let field = |name: &str| {
                    msg.get(name)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_string()
                };
                let identifier = field("identifier");
                // A linkage without even a PR number renders nothing —
                // drop it here rather than shipping an empty chip.
                if identifier.is_empty() {
                    return;
                }
                out.events.push(AgentEvent::CodeChangePublished {
                    provider: field("provider"),
                    url: field("url"),
                    repo: field("repo"),
                    identifier,
                });
                return;
            }
            _ => return,
        }
        if let Some(model) = msg.get("model").and_then(|m| m.as_str()) {
            self.note_model_echo(model, out);
        }
        // The CLI's own statement of the directory it operates in — the
        // authoritative confirmation for the git-vitals locus (a resumed
        // session can work in a checkout the registered project root
        // knows nothing about). Emitted once per distinct value: init
        // re-fires after every user message.
        if let Some(cwd) = msg
            .get("cwd")
            .and_then(|c| c.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            if self.cwd_echo.as_deref() != Some(cwd) {
                self.cwd_echo = Some(cwd.to_string());
                out.events.push(AgentEvent::CwdAnnounced {
                    cwd: cwd.to_string(),
                });
            }
        }
        // First-hand effort: adopt the CLI's own echo if an init ever
        // states one (2.1.2xx doesn't — see `note_effort_echo`).
        if let Some(effort) = msg
            .get("effort")
            .or_else(|| msg.get("reasoningEffort"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            self.note_effort_echo(effort, out);
        }
        if !self.init_logged {
            self.init_logged = true;
            let permission_mode = msg
                .get("permissionMode")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            let tool_count = msg
                .get("tools")
                .and_then(|t| t.as_array())
                .map(|t| t.len())
                .unwrap_or(0);
            out.log(
                "info",
                format!(
                    "Claude Code ready: model {}, permission mode {}, {} tools",
                    self.model, permission_mode, tool_count
                ),
            );
        }
        // Reconcile the CLI's echoed effective mode against the mode
        // Intendant requested (spawn `--permission-mode`, or a live
        // `set_permission_mode`), and surface the echo as config facts —
        // the init echo is the EFFECTIVE truth.
        if let Some(echoed) = msg.get("permissionMode").and_then(|m| m.as_str()) {
            self.note_permission_mode_echo(echoed, out);
        }
        if self.expect_intendant_mcp {
            self.report_intendant_mcp_status(msg, out);
        }
    }

    /// Surface the injected Intendant MCP server's health as Claude Code
    /// reports it in the init message — the client-side echo, phrased as
    /// such. The daemon's gate reports its own serves firsthand and
    /// immediately (`web_gateway::note_supervised_mcp_serve`); this
    /// turn-boundary echo is the only authority on client-side
    /// *registration* — the CLI can accept the transport yet reject the
    /// served tool list (schema validation), so "connected" is reported
    /// with the number of Intendant tools it actually registered. A failed
    /// loopback connection was previously invisible: the backend simply
    /// ran without display/CU tools and nobody could tell why from a
    /// frontend.
    fn report_intendant_mcp_status(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let status = msg
            .get("mcp_servers")
            .and_then(|s| s.as_array())
            .and_then(|servers| {
                servers
                    .iter()
                    .find(|server| server.get("name").and_then(|n| n.as_str()) == Some("intendant"))
            })
            .and_then(|server| server.get("status").and_then(|s| s.as_str()))
            .unwrap_or("missing")
            .to_string();
        if self.last_intendant_mcp_status.as_deref() == Some(status.as_str()) {
            return;
        }
        self.last_intendant_mcp_status = Some(status.clone());
        match status.as_str() {
            "connected" => {
                // Registration truth: count the Intendant tools the CLI
                // accepted into its tool set (`mcp__intendant__*` names).
                // Transport-connected with zero registered tools is the
                // client-side-rejection signature — the count keeps that
                // visible.
                let registered = msg.get("tools").and_then(|t| t.as_array()).map(|tools| {
                    tools
                        .iter()
                        .filter(|tool| {
                            tool.as_str()
                                .is_some_and(|name| name.starts_with("mcp__intendant__"))
                        })
                        .count()
                });
                out.log(
                    "info",
                    match registered {
                        Some(count) => format!(
                            "Claude Code reports MCP: connected — {count} tools registered"
                        ),
                        None => "Claude Code reports MCP: connected".to_string(),
                    },
                );
            }
            "missing" => out.log(
                "warn",
                "Claude Code reports MCP: Intendant server missing from its MCP config — display/CU tools unavailable",
            ),
            other => out.log(
                "warn",
                format!("Claude Code reports MCP: {other} — display/CU tools may be unavailable"),
            ),
        }
    }

    /// `system:task_started`: the spawn signal for an async task. Usually
    /// the Agent tool_use block already registered the child; this event
    /// contributes the `task_id` correlation key (and is the registration
    /// fallback if the tool_use was never seen).
    ///
    /// Only *sub-agent* tasks may register a child session: since 2.1.206
    /// the task system also announces background and auto-backgrounded
    /// Bash commands (`task_type:"local_bash"`), and registering those
    /// opens one ghost child window per slow command. Agent tasks are
    /// identified affirmatively — `task_type` naming an agent
    /// (`local_agent`), or, on CLIs predating `task_type`, a
    /// `subagent_type`/`prompt` field. An id that is already open as an
    /// ordinary tool is that command's own tool_use, never a spawn.
    fn handle_task_started(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let tool_use_id = msg
            .get("tool_use_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(tool_use_id) = tool_use_id else {
            return;
        };
        // The correlation key is recorded for every task kind: it only
        // feeds task_notification's id resolution, and a stray entry for a
        // Bash task resolves to an id with no registered child (no-op).
        // First-write-wins: the first tool_use seen for a task_id is the
        // spawn segment's (see the `task_ids` field docs).
        let task_id = msg
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(task_id) = task_id {
            // First-write repair across process rotation: in a FRESH
            // reader the first task_started for a task may be a RESUME
            // segment (the original spawn ran in a previous process), so
            // trusting its tool_use id would burn the binding on the
            // segment id and strand the real child window. The durable
            // sidecar meta states the true spawn id — prefer it.
            let durable_spawn = if self.task_ids.contains_key(task_id) {
                None
            } else {
                self.resolve_task_spawn(task_id)
                    .map(|binding| binding.tool_use_id)
            };
            let spawn_tool_use_id = self
                .task_ids
                .entry(task_id.to_string())
                .or_insert_with(|| durable_spawn.unwrap_or_else(|| tool_use_id.to_string()));
            // A task_started re-announcing a known task under a NEW
            // tool_use id describes a later run segment of the same task
            // (a resume), never a second spawn. Registering or arming
            // under the segment id would ghost a second child that then
            // captures the run's task_notification away from the real
            // child window.
            if spawn_tool_use_id.as_str() != tool_use_id {
                return;
            }
        }
        // Background command announced (`run_in_background` Bash and
        // auto-backgrounded commands alike, live-probed on 2.1.211): arm
        // it. Main-thread only — a sub-agent's background work belongs to
        // the child's window, not the parent's parked claim — established
        // by the run_in_background candidate or the open tool's owner.
        // The same task system delivers `task_notification`, so every arm
        // has its disarm.
        if msg.get("task_type").and_then(|v| v.as_str()) == Some("local_bash") {
            let main_thread = self.bg_task_candidates.contains_key(tool_use_id)
                || matches!(self.open_tools.get(tool_use_id), Some(None));
            if main_thread
                && !self
                    .bg_armed
                    .iter()
                    .any(|task| task.tool_use_id == tool_use_id)
            {
                let desc = self
                    .bg_task_candidates
                    .remove(tool_use_id)
                    .or_else(|| {
                        msg.get("description")
                            .and_then(|v| v.as_str())
                            .and_then(bg_desc_snippet)
                    })
                    .unwrap_or_else(|| "background command".to_string());
                let started_at_epoch = crate::session_activity::epoch_seconds();
                // Mirror the arm into the inspector registry, keyed by
                // the backend session id (adopted before any handler
                // runs — every wire line carries it). Wire-first: no
                // task_id on the event means no addressable inspector
                // row, but the parked claim still arms.
                if let (Some(session), Some(task_id)) =
                    (self.announced_session_id.as_deref(), task_id)
                {
                    crate::background_tasks::record_started(
                        session,
                        task_id,
                        tool_use_id,
                        &desc,
                        started_at_epoch,
                    );
                }
                self.bg_armed.push(BgArmedTask {
                    tool_use_id: tool_use_id.to_string(),
                    description: desc,
                    output_file: None,
                });
                self.observe_bg_tasks(out);
            }
            return;
        }
        // `subagent_type` only ever rides agent spawns (live-probed: Bash
        // payloads carry neither it nor `prompt`), so its presence is
        // affirmative regardless of task_type — a future CLI renaming the
        // agent task kind (e.g. "subagent") must not drop registration
        // while the field still identifies the spawn.
        let is_agent_task = msg.get("subagent_type").and_then(|v| v.as_str()).is_some()
            || match msg.get("task_type").and_then(|v| v.as_str()) {
                Some(task_type) => task_type == "agent" || task_type.ends_with("_agent"),
                // Pre-task_type CLIs (< 2.1.206) emitted task_started only
                // for Agent spawns, and those payloads carried `prompt`
                // (live-probed) — the affirmative check stays fail-closed
                // for unknown task kinds.
                None => msg.get("prompt").and_then(|v| v.as_str()).is_some(),
            };
        if !is_agent_task || self.open_tools.contains_key(tool_use_id) {
            return;
        }
        if !self.task_children.contains_key(tool_use_id) {
            let spawn = CcTaskSpawn {
                description: msg
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                prompt: msg
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                ..Default::default()
            };
            self.register_task_child(tool_use_id, None, spawn, out);
        }
    }

    /// `system:task_notification`: the async sub-agent's authoritative end
    /// (status + final summary).
    fn handle_task_notification(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let task_id = msg
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let tool_use_id = msg
            .get("tool_use_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let status = msg
            .get("status")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("completed")
            .to_string();
        let summary = msg.get("summary").and_then(|v| v.as_str());
        let output_file = msg.get("output_file").and_then(|v| v.as_str());
        self.apply_task_notification(
            task_id.as_deref(),
            tool_use_id,
            &status,
            summary,
            output_file,
            out,
        );
    }

    /// Queue-delivered task notifications: when the CLI cannot (or does
    /// not) fire the live `system:task_notification`, the terminal
    /// arrives as a `<task-notification>` block inside a string-content
    /// `user` envelope (the queue injection the transcript records as
    /// `queue-operation` + `user`). Observed live 2026-07-22: every
    /// agent-task terminal of an evening's usage-limit strand arrived
    /// ONLY this way, so ignoring the shape left nine child windows
    /// running forever. Parses every block and routes each through the
    /// same application path as the system event; the block grammar is
    /// precise (`<status>` required), so ordinary user prose never
    /// matches, and a duplicate delivery of a live-fired notification
    /// dedupes on the child's terminal latch.
    fn handle_injected_task_notifications(&mut self, text: &str, out: &mut CcLineOutcome) {
        for note in cc_injected_task_notifications(text) {
            self.apply_task_notification(
                note.task_id.as_deref(),
                note.tool_use_id.clone(),
                &note.status,
                note.summary.as_deref(),
                note.output_file.as_deref(),
                out,
            );
        }
    }

    /// Shared terminal application for BOTH task-notification wire shapes
    /// (the `system:task_notification` stream event and the queue-injected
    /// `<task-notification>` user block): disarm/wake background
    /// commands, resolve the child window across run segments AND process
    /// rotations, and emit the terminal exactly once. Never silent — an
    /// unresolvable terminal logs its drop instead of vanishing (the
    /// pre-2026-07-22 silent early return is the bug that stranded child
    /// windows at "running" forever).
    fn apply_task_notification(
        &mut self,
        task_id: Option<&str>,
        tool_use_id: Option<String>,
        status: &str,
        summary: Option<&str>,
        output_file: Option<&str>,
        out: &mut CcLineOutcome,
    ) {
        let tool_use_id =
            tool_use_id.or_else(|| task_id.and_then(|task_id| self.task_ids.get(task_id).cloned()));
        let Some(tool_use_id) = tool_use_id else {
            return;
        };
        // An armed background command ended. Between turns a completion or
        // failure wakes the agent (live-probed: the CLI immediately opens a
        // self-initiated round) — attribute the wake in the log BEFORE the
        // round's activity. Mid-turn (a task finishing while the agent
        // works, or its own TaskStop) it is calm bookkeeping.
        if let Some(pos) = self
            .bg_armed
            .iter()
            .position(|task| task.tool_use_id == tool_use_id)
        {
            let BgArmedTask {
                description: desc, ..
            } = self.bg_armed.remove(pos);
            // Finish the inspector record: the notification's
            // `output_file` is the authoritative path statement (probed:
            // present on completed/failed/stopped alike, sometimes "").
            if let Some(session) = self.announced_session_id.as_deref() {
                crate::background_tasks::record_finished(
                    session,
                    &tool_use_id,
                    crate::background_tasks::BackgroundTaskStatus::from_wire_terminal(status),
                    bg_wire_output_path(output_file),
                    crate::session_activity::epoch_seconds(),
                );
            }
            let woke =
                !self.shared.activity_turn_active() && matches!(status, "completed" | "failed");
            if woke {
                out.log("info", format!("⏰ Woken by background task: {desc}"));
                self.observe_activity(ActivityObs::WokenByTask, out);
            } else {
                let verb = match status {
                    "completed" | "success" => "completed",
                    "failed" | "error" | "errored" => "failed",
                    "stopped" | "killed" | "cancelled" | "interrupted" => "stopped",
                    other => other,
                };
                out.log("info", format!("Background task {verb}: {desc}"));
            }
            self.observe_bg_tasks(out);
            return;
        }
        // Segment re-keying: Claude Code keys a resumed run's notification
        // by the tool_use that initiated THAT run segment (the resume
        // message's id), while the child stays keyed by the spawn tool_use
        // and the task_id stays stable across runs. When the notification's
        // id misses the children, resolve through the first-write spawn
        // binding — and past this process's memory, through the durable
        // sidecar-meta binding, since the spawn may have been observed by
        // a PREVIOUS supervisor process entirely.
        let mut resolved_binding: Option<CcTaskSpawnBinding> = None;
        let tool_use_id = if self.task_children.contains_key(&tool_use_id) {
            tool_use_id
        } else if let Some(spawn) = task_id
            .and_then(|task_id| self.task_ids.get(task_id).cloned())
            .filter(|spawn| self.task_children.contains_key(spawn))
        {
            spawn
        } else if let Some(binding) = task_id.and_then(|task_id| self.resolve_task_spawn(task_id)) {
            let spawn = binding.tool_use_id.clone();
            resolved_binding = Some(binding);
            spawn
        } else {
            tool_use_id
        };
        if !self.task_children.contains_key(&tool_use_id) {
            // The terminal outlived its registration: the spawn was
            // observed by a previous reader instance (usage-limit kill,
            // wrapper rotation), so this process has no in-memory child
            // for it. With durable spawn evidence (the sidecar meta) the
            // child is re-derived and the terminal still lands; without
            // it the drop is logged, never silent — an unarmed bash
            // task's notification legitimately ends here.
            let Some(binding) = resolved_binding
                .take()
                .or_else(|| task_id.and_then(|task_id| self.resolve_task_spawn(task_id)))
                .filter(|binding| binding.tool_use_id == tool_use_id)
            else {
                out.log(
                    "debug",
                    format!(
                        "task_notification for unknown task dropped (task_id {}, tool_use {tool_use_id}, status {status})",
                        task_id.unwrap_or("-"),
                    ),
                );
                return;
            };
            let child_id = task_tool_child_id(&binding.tool_use_id);
            // Silent registration: no `inProgress` announcement rides the
            // synthesis — the terminal SubAgentToolCall below carries the
            // child route itself, and an inProgress here would open a
            // spurious parent turn (the same reasoning as the re-arm path
            // in `task_scope_for`).
            self.task_children.insert(
                binding.tool_use_id.clone(),
                CcTaskChild {
                    child_id: child_id.clone(),
                    terminal: false,
                },
            );
            if let Some(task_id) = task_id {
                self.task_ids
                    .entry(task_id.to_string())
                    .or_insert_with(|| binding.tool_use_id.clone());
            }
            out.log(
                "info",
                format!(
                    "Reconciled sub-agent {child_id} from a previous supervisor process; applying its \"{status}\" terminal"
                ),
            );
        }
        let (outer_status, state_status) = match status {
            "completed" | "success" => ("completed", "completed"),
            "failed" | "error" | "errored" => ("failed", "errored"),
            "killed" | "stopped" | "cancelled" | "interrupted" => ("interrupted", "interrupted"),
            other => (other, other),
        };
        let summary = summary.and_then(task_summary_snippet);
        self.emit_task_terminal(&tool_use_id, outer_status, state_status, summary, out);
    }

    fn handle_assistant(
        &mut self,
        msg: &serde_json::Value,
        out: &mut CcLineOutcome,
        child_scope: Option<&str>,
    ) {
        // The full assistant envelope is a shape that carries the per-TTL
        // `cache_creation` split — remember the flavor for the flat
        // `message_delta`/`result` usage the snapshots are built from.
        if let Some(usage) = msg.get("message").and_then(|m| m.get("usage")) {
            self.note_cache_ttl_flavor(usage);
        }
        // Top-level `effort` on the envelope, main thread only (a Task
        // child can run its own settings): first-hand echo when a CLI
        // ever states it — 2.1.217's live envelopes don't (transcript
        // records do); see `note_effort_echo`.
        if child_scope.is_none() {
            if let Some(effort) = msg
                .get("effort")
                .and_then(|e| e.as_str())
                .map(str::trim)
                .filter(|e| !e.is_empty())
            {
                self.note_effort_echo(effort, out);
            }
        }
        let Some(content) = msg
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
        else {
            return;
        };
        // The thinking buffers' scope key — the RAW wrapper tag, matching
        // how the streamed deltas were buffered (deliberately not the
        // resolved child id `child_scope` carries).
        let thinking_scope = Self::thinking_scope(msg);
        // The LINE's transcript address (top-level envelope `uuid`, not
        // anything inside `message`): every tool_use block in this
        // envelope lives at this uuid, which is where the fork engine can
        // chain-slice the transcript.
        let message_uuid = Self::envelope_message_uuid(msg);
        for block in content {
            match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "text" => {
                    if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                        out.events.push(AgentEvent::Message {
                            text: text.to_string(),
                        });
                    }
                }
                "thinking" => {
                    // Print-mode Claude Code ≥ 2.1.211 ships this block with
                    // empty text (`{"thinking":"","signature":…}`) — the
                    // real text exists only in the streamed thinking_deltas
                    // buffered by `handle_stream_event`. Older CLIs still
                    // materialize it here. Always consume the buffered copy
                    // so the two sources can never double-emit, then prefer
                    // the envelope's own text when it has one.
                    let signature = block
                        .get("signature")
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    let buffered = self.take_thinking_buffer(thinking_scope.as_deref(), signature);
                    let envelope = block.get("thinking").and_then(|t| t.as_str()).unwrap_or("");
                    let text = if envelope.trim().is_empty() {
                        buffered.unwrap_or_default()
                    } else {
                        envelope.to_string()
                    };
                    if !text.trim().is_empty() {
                        out.events.push(AgentEvent::Reasoning { text });
                    }
                }
                "tool_use" => {
                    let tool_id = block
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let tool_name = block
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let input = block.get("input").cloned().unwrap_or_default();
                    if is_task_tool(&tool_name) && !tool_id.is_empty() {
                        // Spawns a sub-agent: announce the synthetic child
                        // session instead of a plain tool call. (Nested
                        // spawns pass the enclosing child as the sender, so
                        // the relationship edge nests correctly.)
                        let spawn = CcTaskSpawn {
                            tool_name: Some(tool_name),
                            description: input
                                .get("description")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                            prompt: input
                                .get("prompt")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                            model: input
                                .get("model")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                        };
                        self.register_task_child(&tool_id, child_scope, spawn, out);
                        if child_scope.is_none() {
                            // The main thread is executing its Agent tool
                            // (sync spawns block on the child; async ones
                            // flip state again on the next API stream).
                            self.observe_activity(ActivityObs::ToolsRunning, out);
                        }
                        continue;
                    }
                    if tool_name == "TodoWrite" && !tool_id.is_empty() {
                        let entries = cc_plan_entries(&input);
                        if !entries.is_empty() {
                            // Render the todo list as a plan, not a raw
                            // tool call; the acknowledgment tool_result is
                            // dropped in tool_result_events. Malformed
                            // inputs fall through to the plain-tool path.
                            self.plan_tools.insert(tool_id, "TodoWrite");
                            out.events.push(AgentEvent::PlanUpdate { entries });
                            continue;
                        }
                    }
                    if tool_name == "TaskCreate" && !tool_id.is_empty() {
                        let subject = input
                            .get("subject")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(subject) = subject {
                            // Fold the create into this scope's task list
                            // and render the full snapshot. The assigned id
                            // only arrives in the tool_result, so the entry
                            // holds a provisional key until then
                            // (tool_result_events adopts the real id).
                            let scope = child_scope.map(str::to_string);
                            let fold = self.task_list_folds.entry(scope.clone()).or_default();
                            fold.upsert(
                                &format!("pending:{tool_id}"),
                                Some(subject.to_string()),
                                Some("pending".to_string()),
                            );
                            out.events.push(AgentEvent::PlanUpdate {
                                entries: fold.entries(),
                            });
                            self.pending_task_creates.insert(tool_id, scope);
                            continue;
                        }
                    }
                    if tool_name == "TaskUpdate" && !tool_id.is_empty() {
                        let task_id = input
                            .get("taskId")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(task_id) = task_id {
                            let scope = child_scope.map(str::to_string);
                            let fold = self.task_list_folds.entry(scope).or_default();
                            let status = input
                                .get("status")
                                .and_then(|v| v.as_str())
                                .map(normalize_plan_status);
                            if status.as_deref() == Some("deleted") {
                                fold.remove(task_id);
                            } else {
                                let subject = input
                                    .get("subject")
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string);
                                fold.upsert(task_id, subject, status);
                            }
                            self.plan_tools.insert(tool_id, "TaskUpdate");
                            out.events.push(AgentEvent::PlanUpdate {
                                entries: fold.entries(),
                            });
                            continue;
                        }
                    }
                    // A main-thread ScheduleWakeup is the harness's loop
                    // timer: record its pending state (arm / replace /
                    // stop) so the respawn seams can tell a killed timer
                    // from plain idleness, and mirror the durable marker
                    // through the drain. Observation only — the call
                    // falls through and renders as a normal tool row.
                    if tool_name == "ScheduleWakeup" && child_scope.is_none() {
                        if let Some(marker) = schedule_wakeup_marker_observation(
                            self.announced_session_id.as_deref(),
                            &tool_id,
                            &input,
                        ) {
                            out.events.push(AgentEvent::NativeWakeupMarker { marker });
                        }
                    }
                    if !tool_id.is_empty() {
                        self.open_tools
                            .insert(tool_id.clone(), child_scope.map(str::to_string));
                        // A main-thread Bash launched with run_in_background
                        // is a background-task candidate (live-probed shape,
                        // 2.1.211). Candidate only: the armed set flips on
                        // the CLI's own launch evidence (task_started), so a
                        // denied or failed launch never claims "parked".
                        // Sub-agent tasks stay off the parent's armed set —
                        // children carry their own visibility.
                        if child_scope.is_none()
                            && tool_name == "Bash"
                            && input.get("run_in_background").and_then(|v| v.as_bool())
                                == Some(true)
                        {
                            if let Some(desc) = bg_desc_from_bash_input(&input) {
                                self.bg_task_candidates.insert(tool_id.clone(), desc);
                            }
                        }
                    }
                    let write_paths = cc_write_tool_paths(&tool_name, &input);
                    out.events.push(AgentEvent::ToolStarted {
                        item_id: tool_id,
                        tool_name,
                        preview: tool_input_preview(&input),
                        message_uuid: message_uuid.clone(),
                    });
                    if child_scope.is_none() {
                        // Structured write-path signal for the git-vitals
                        // activity-locus tracker (the Codex fileChange
                        // twin). Primary-conversation writes only: a
                        // sub-agent's edits must not retarget the
                        // supervising session's git chip.
                        if !write_paths.is_empty() {
                            out.events
                                .push(AgentEvent::FileActivity { paths: write_paths });
                        }
                        // Main-thread tool execution begins here (the API
                        // message with the tool_use closed). Child-scoped
                        // tools run concurrently and say nothing about the
                        // main thread's phase.
                        self.observe_activity(ActivityObs::ToolsRunning, out);
                    }
                }
                "tool_result" => {
                    self.tool_result_events(block, out, false, None, message_uuid.as_deref())
                }
                _ => {}
            }
        }
    }

    /// Tool results arrive as `user`-type messages carrying `tool_result`
    /// content blocks (not on assistant messages). Synthetic text markers
    /// like "[Request interrupted by user]" also ride user messages and are
    /// intentionally dropped — the `result` message carries the outcome.
    fn handle_user(
        &mut self,
        msg: &serde_json::Value,
        out: &mut CcLineOutcome,
        child_scope: Option<&str>,
    ) {
        // An async Agent spawn acknowledges immediately with internal launch
        // metadata (envelope-level `tool_use_result.status =
        // "async_launched"`); the child's real end arrives later as
        // `system:task_notification`.
        let async_launch = msg
            .get("tool_use_result")
            .map(|r| {
                r.get("status").and_then(|s| s.as_str()) == Some("async_launched")
                    || r.get("isAsync").and_then(|b| b.as_bool()) == Some(true)
            })
            .unwrap_or(false);
        // STRING-content user envelopes are the CLI's own injections (queue
        // deliveries), not tool results. The one shape that matters is the
        // queued `<task-notification>` — the child-terminal signal that
        // otherwise never reaches this reader (see
        // `handle_injected_task_notifications`). Main thread only: a block
        // quoted inside a child's conversation is prose, not a delivery.
        if let Some(text) = msg
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
        {
            if child_scope.is_none() && text.contains(TASK_NOTIFICATION_OPEN) {
                self.handle_injected_task_notifications(text, out);
            }
            return;
        }
        let Some(content) = msg
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
        else {
            return;
        };
        // The result LINE's own transcript uuid (top-level of the user
        // envelope) — distinct from the call's assistant-envelope uuid.
        let message_uuid = Self::envelope_message_uuid(msg);
        for block in content {
            if block.get("type").and_then(|t| t.as_str()) == Some("tool_result") {
                self.tool_result_events(
                    block,
                    out,
                    async_launch,
                    msg.get("tool_use_result"),
                    message_uuid.as_deref(),
                );
            }
        }
    }

    fn tool_result_events(
        &mut self,
        block: &serde_json::Value,
        out: &mut CcLineOutcome,
        async_launch: bool,
        tool_use_result: Option<&serde_json::Value>,
        message_uuid: Option<&str>,
    ) {
        let tool_id = block
            .get("tool_use_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let is_error = block
            .get("is_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let content_text = block
            .get("content")
            .and_then(|c| {
                if let serde_json::Value::String(s) = c {
                    Some(s.clone())
                } else if let Some(arr) = c.as_array() {
                    Some(
                        arr.iter()
                            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                } else {
                    None
                }
            })
            .unwrap_or_default();

        if self.task_children.contains_key(&tool_id) {
            // The Agent tool's own result. Async launch: internal metadata,
            // never surfaced (the spawn was already announced and the child
            // ends via task_notification). Otherwise — a synchronous run or
            // a launch failure — the result IS the child's terminal state.
            if !async_launch {
                let (outer, state) = if is_error {
                    ("failed", "errored")
                } else {
                    ("completed", "completed")
                };
                self.emit_task_terminal(
                    &tool_id,
                    outer,
                    state,
                    task_summary_snippet(&content_text),
                    out,
                );
            }
            return;
        }

        if let Some(scope) = self.pending_task_creates.remove(&tool_id) {
            // TaskCreate's result is bookkeeping like TodoWrite's, but it
            // carries the one fact the input lacked: the assigned task id.
            // Adopt it so later TaskUpdates land on this entry.
            let fold = self.task_list_folds.entry(scope).or_default();
            let provisional = format!("pending:{tool_id}");
            if is_error {
                fold.remove(&provisional);
                out.events.push(AgentEvent::PlanUpdate {
                    entries: fold.entries(),
                });
                let message: String = content_text.chars().take(200).collect();
                out.log("warn", format!("TaskCreate failed: {}", message.trim()));
            } else if let Some(id) = cc_created_task_id(&content_text) {
                fold.rekey(&provisional, id);
            }
            return;
        }

        if let Some(plan_tool) = self.plan_tools.remove(&tool_id) {
            // The plan tool's acknowledgment is bookkeeping — the PlanUpdate
            // already rendered. Failures still surface.
            if is_error {
                let message: String = content_text.chars().take(200).collect();
                out.log("warn", format!("{plan_tool} failed: {}", message.trim()));
            }
            return;
        }

        // An armed background command's launch ack: the CLI's only
        // running-phase statement of WHERE output is being written.
        // Structured field first — live-probed 2.1.211: the envelope
        // `tool_use_result` carries only `backgroundTaskId` (no path), so
        // the probe is for a future CLI that adds one — then the ack
        // text ("Output is being written to: <path>."). No parse → the
        // task stays listed without a peek affordance, never a guessed
        // path. task_started precedes this ack (probed order), so the
        // armed entry already exists.
        if !is_error
            && self
                .bg_armed
                .iter()
                .any(|task| task.tool_use_id == tool_id && task.output_file.is_none())
        {
            let structured = tool_use_result
                .and_then(|r| r.get("outputFile").or_else(|| r.get("output_file")))
                .and_then(|v| v.as_str());
            let announced = bg_wire_output_path(structured)
                .or_else(|| crate::background_tasks::parse_output_path_from_ack(&content_text));
            if let Some(path) = announced {
                if let Some(session) = self.announced_session_id.as_deref() {
                    crate::background_tasks::record_output_file(session, &tool_id, path.clone());
                }
                if let Some(task) = self
                    .bg_armed
                    .iter_mut()
                    .find(|task| task.tool_use_id == tool_id)
                {
                    task.output_file = Some(path);
                }
            }
        }

        // Build the failure snippet before the delta event so the (possibly
        // large) result text can move into the event instead of being cloned
        // wholesale just to keep a 200-char error excerpt alive.
        let failure_message = is_error.then(|| {
            let message: String = content_text.chars().take(200).collect();
            if message.trim().is_empty() {
                "tool error".to_string()
            } else {
                message
            }
        });
        if !content_text.is_empty() {
            out.events.push(AgentEvent::ToolOutputDelta {
                item_id: tool_id.clone(),
                text: content_text,
                message_uuid: message_uuid.map(str::to_string),
            });
        }

        let owner = self.open_tools.remove(&tool_id);
        if matches!(owner, Some(None)) && !self.open_tools.values().any(|o| o.is_none()) {
            // The main thread's last open tool settled — the CLI has to
            // call the API again to continue, so the honest phase is
            // awaiting the model (the next stream bytes flip it onward).
            self.observe_activity(ActivityObs::SegmentSettled, out);
        }
        let status = match failure_message {
            Some(message) => ToolCompletionStatus::Failed { message },
            None => ToolCompletionStatus::Success,
        };
        out.events.push(AgentEvent::ToolCompleted {
            item_id: tool_id,
            status,
            message_uuid: message_uuid.map(str::to_string),
        });
    }

    /// Remember the session's cache-TTL flavor whenever a usage shape
    /// carries the per-TTL split. Splitless usage never clears it: a
    /// read-only call makes no statement, and the flavor is a per-session
    /// property of the account's cache configuration.
    fn note_cache_ttl_flavor(&mut self, usage: &serde_json::Value) {
        if let Some(flavor) = cache_ttl_flavor_from_split(usage) {
            self.cache_ttl_flavor = Some(flavor);
        }
    }

    /// The RAW top-level `parent_tool_use_id` of a wrapper line — the
    /// thinking buffers' scope key (None = the main thread). Deliberately
    /// not `task_scope_for`'s resolved child id: the same raw value tags a
    /// scope's stream_events and its completed envelopes, which is exactly
    /// the pairing the buffers need, and reading it has no
    /// child-materializing side effects.
    fn thinking_scope(msg: &serde_json::Value) -> Option<String> {
        msg.get("parent_tool_use_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// The wrapper LINE's transcript uuid — the top-level `uuid` every
    /// stream-json envelope carries, naming its line in the CLI's own
    /// transcript file. Deliberately NOT read from inside `message`: the
    /// fork engine chain-slices the transcript by these line uuids, so
    /// only the envelope's own address is honest. Absent (older CLIs,
    /// synthetic lines) → `None`, never a guess.
    fn envelope_message_uuid(msg: &serde_json::Value) -> Option<String> {
        msg.get("uuid")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Accumulate one streamed `thinking_delta` into its block's buffer
    /// (created on first sight).
    fn buffer_thinking_delta(&mut self, scope: Option<String>, index: u64, text: &str) {
        let entry = self.thinking_buffer_entry(scope, index);
        if append_capped(&mut entry.text, text, THINKING_BUFFER_MAX_BYTES) {
            entry.truncated = true;
        }
    }

    /// Record a thinking block's streamed signature — the drain key that
    /// pairs the buffer with its completed envelope copy.
    fn buffer_thinking_signature(&mut self, scope: Option<String>, index: u64, sig: &str) {
        let entry = self.thinking_buffer_entry(scope, index);
        append_capped(&mut entry.signature, sig, THINKING_SIGNATURE_MAX_BYTES);
    }

    fn thinking_buffer_entry(
        &mut self,
        scope: Option<String>,
        index: u64,
    ) -> &mut CcThinkingBuffer {
        if let Some(pos) = self
            .thinking_buffers
            .iter()
            .position(|b| b.scope == scope && b.index == index)
        {
            return &mut self.thinking_buffers[pos];
        }
        if self.thinking_buffers.len() >= THINKING_BUFFER_MAX_BLOCKS {
            // Oldest first — the newest block is the one whose envelope
            // drain is nearest.
            self.thinking_buffers.remove(0);
        }
        self.thinking_buffers.push(CcThinkingBuffer {
            scope,
            index,
            ..Default::default()
        });
        self.thinking_buffers.last_mut().expect("just pushed")
    }

    /// Remove and return the buffered streamed thinking for a completed
    /// block — the signature match when both sides have one, else the
    /// oldest buffered block in the same scope (blocks complete in stream
    /// order, and message/turn/child boundaries clear leftovers, so FIFO
    /// within a scope pairs correctly). None when nothing was buffered.
    fn take_thinking_buffer(&mut self, scope: Option<&str>, signature: &str) -> Option<String> {
        let pos = (!signature.is_empty())
            .then(|| {
                self.thinking_buffers
                    .iter()
                    .position(|b| b.scope.as_deref() == scope && b.signature == signature)
            })
            .flatten()
            .or_else(|| {
                self.thinking_buffers
                    .iter()
                    .position(|b| b.scope.as_deref() == scope)
            })?;
        let entry = self.thinking_buffers.remove(pos);
        let mut text = entry.text;
        if entry.truncated {
            text.push_str("\n… [thinking truncated]");
        }
        Some(text)
    }

    /// Drop buffered thinking for one scope (see the `message_start`,
    /// `handle_result`, and `emit_task_terminal` call sites for the
    /// boundary semantics).
    fn clear_thinking_buffers_for_scope(&mut self, scope: Option<&str>) {
        self.thinking_buffers
            .retain(|b| b.scope.as_deref() != scope);
    }

    fn handle_stream_event(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let Some(event) = msg.get("event") else {
            return;
        };
        match event.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "content_block_start" => {
                // First-hand phase evidence: a thinking block opening is the
                // only honest ground for a "Thinking" claim, and we launch
                // with --include-partial-messages so live thinking deltas
                // follow as its heartbeat. Every other block type (text,
                // tool_use args) is the model responding.
                match event
                    .pointer("/content_block/type")
                    .and_then(|t| t.as_str())
                {
                    Some("thinking") | Some("redacted_thinking") => {
                        // The stream shape permits the opening block to carry
                        // initial `thinking` text. No shipped CLI does today
                        // (2.1.220 wire capture: {"thinking":"","signature":""},
                        // and print mode withholds summarized-thinking text
                        // everywhere), but text materialized here has no other
                        // path into the envelope drain — buffer it exactly
                        // like a thinking_delta so it would render, never be
                        // silently dropped.
                        if let Some(text) = event
                            .pointer("/content_block/thinking")
                            .and_then(|t| t.as_str())
                            .filter(|t| !t.is_empty())
                        {
                            let index = event.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                            self.buffer_thinking_delta(Self::thinking_scope(msg), index, text);
                        }
                        self.observe_activity(
                            ActivityObs::ReasoningStarted {
                                delta_heartbeat: true,
                            },
                            out,
                        )
                    }
                    _ => self.observe_activity(ActivityObs::ResponseDelta, out),
                }
            }
            "content_block_delta" => {
                if let Some(delta) = event.get("delta") {
                    match delta.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "text_delta" => {
                            if let Some(text) = delta.get("text").and_then(|t| t.as_str()) {
                                out.events.push(AgentEvent::MessageDelta {
                                    text: text.to_string(),
                                });
                            }
                            self.observe_activity(ActivityObs::ResponseDelta, out);
                        }
                        // thinking_delta content still renders nothing here —
                        // reasoning emits once per completed block from the
                        // assistant envelope — but print-mode CLIs ≥ 2.1.211
                        // ship that envelope block with EMPTY text
                        // (`{"thinking":"","signature":…}`), so the deltas
                        // are the only copy of the thinking text: accumulate
                        // them for `handle_assistant`'s thinking arm to
                        // drain. Each delta also stays the live heartbeat
                        // that keeps the "Thinking" activity claim honest.
                        "thinking_delta" => {
                            if let Some(text) = delta.get("thinking").and_then(|t| t.as_str()) {
                                let index =
                                    event.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                                self.buffer_thinking_delta(Self::thinking_scope(msg), index, text);
                            }
                            self.observe_activity(ActivityObs::ReasoningDelta, out);
                        }
                        // signature_delta closes a thinking block and counts
                        // as the same reasoning-stream evidence; the
                        // signature doubles as the drain key that pairs a
                        // buffered block with its completed envelope copy.
                        "signature_delta" => {
                            if let Some(sig) = delta.get("signature").and_then(|s| s.as_str()) {
                                let index =
                                    event.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                                self.buffer_thinking_signature(
                                    Self::thinking_scope(msg),
                                    index,
                                    sig,
                                );
                            }
                            self.observe_activity(ActivityObs::ReasoningDelta, out);
                        }
                        // Streamed tool-call arguments: response bytes.
                        "input_json_delta" => {
                            self.observe_activity(ActivityObs::ResponseDelta, out);
                        }
                        _ => self.observe_activity(ActivityObs::StreamByte, out),
                    }
                }
            }
            "message_start" => {
                // A new API message in this scope: every prior block's
                // envelope already had its drain chance, so leftover
                // thinking buffers (killed turn, envelope never emitted)
                // are stale — drop them before this message's blocks
                // stream, or they would FIFO-pair with the wrong block.
                self.clear_thinking_buffers_for_scope(Self::thinking_scope(msg).as_deref());
                let message = event.get("message");
                if let Some(model) = message
                    .and_then(|m| m.get("model"))
                    .and_then(|m| m.as_str())
                {
                    // Mid-session model changes ride message_start; the
                    // note emits config facts only on an actual change.
                    self.note_model_echo(model, out);
                }
                // message_start usage carries the per-TTL split that the
                // flat message_delta shape drops.
                if let Some(usage) = message.and_then(|m| m.get("usage")) {
                    self.note_cache_ttl_flavor(usage);
                }
                self.observe_activity(ActivityObs::StreamByte, out);
            }
            "message_delta" => {
                // Final usage for one API call within the turn — the live
                // context-footprint signal during long multi-tool turns.
                if let Some(usage) = event.get("usage") {
                    if let Some(mut snapshot) = usage_snapshot_from_api_usage(
                        usage,
                        &self.model,
                        self.context_window,
                        self.cache_ttl_flavor,
                    ) {
                        self.last_call_usage = Some(usage.clone());
                        snapshot.limits = self.current_limit_windows();
                        out.events.push(AgentEvent::Usage { usage: snapshot });
                    }
                }
                self.observe_activity(ActivityObs::StreamByte, out);
            }
            _ => {}
        }
    }

    fn handle_result(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let was_interrupt = self.shared.interrupt_pending.swap(false, Ordering::SeqCst);
        self.shared.turn_active.store(false, Ordering::SeqCst);
        // Turn boundary: main-thread thinking buffers are stale (their
        // envelopes already drained or died with the turn). Child-scoped
        // buffers survive — async sub-agents legitimately stream past the
        // turn's result and drain on their own envelopes / terminals.
        self.clear_thinking_buffers_for_scope(None);
        // Every result path — success, error, interrupt — ends the turn's
        // activity claim. (The absorbed out-of-band /compact result is a
        // no-op here: no turn was dispatched, the machine is already idle.)
        self.observe_activity(ActivityObs::TurnSettled, out);

        if let Some(model_usage) = msg.get("modelUsage") {
            if let Some(window) = context_window_from_model_usage(model_usage, &self.model) {
                self.context_window = window;
                self.context_window_reported = true;
            }
        }
        if self.shared.compact_pending.swap(false, Ordering::SeqCst)
            && msg.get("num_turns").and_then(|v| v.as_u64()) == Some(0)
        {
            // The free result of an out-of-band `/compact` (dispatched via
            // thread_action, not as a user turn). Absorb it: emitting
            // TurnCompleted here would prematurely complete whatever real
            // turn was queued behind the compaction.
            out.log(
                "info",
                "Compaction settled — continuing on the fresh context",
            );
            return;
        }
        let last_call_usage = self.last_call_usage.take();
        if let Some(usage) = msg.get("usage") {
            // Goal-budget currency: fresh work only (cache reads excluded).
            // The result usage SUMS every API call in the turn — exactly
            // right for spend accounting.
            let fresh: u64 = [
                "input_tokens",
                "cache_creation_input_tokens",
                "output_tokens",
            ]
            .iter()
            .filter_map(|key| usage.get(*key).and_then(|v| v.as_u64()))
            .sum();
            if fresh > 0 {
                self.shared
                    .cumulative_fresh_tokens
                    .fetch_add(fresh, Ordering::Relaxed);
            }
            // Context meter: the summed turn usage is NOT a footprint — a
            // multi-call turn sums past the context window and reads >100%.
            // Re-emit the turn's LAST per-call usage instead (now against
            // the window this result just corrected); fall back to the
            // result usage only when no per-call usage was streamed (then
            // the turn had a single call and the sum IS that call).
            let meter_usage = last_call_usage.as_ref().unwrap_or(usage);
            if let Some(mut snapshot) = usage_snapshot_from_api_usage(
                meter_usage,
                &self.model,
                self.context_window,
                self.cache_ttl_flavor,
            ) {
                snapshot.limits = self.current_limit_windows();
                out.events.push(AgentEvent::Usage { usage: snapshot });
            }
        }
        if let Some(goal) = self.shared.refresh_goal_after_result() {
            out.events.push(AgentEvent::GoalUpdated { goal });
        }

        // An aborted turn never reports results for its in-flight tools;
        // close them so frontends don't show tools running forever. Only
        // main-thread tools: async sub-agents (and their tools) legitimately
        // outlive the turn and close with their own terminal event.
        let unowned: Vec<String> = self
            .open_tools
            .iter()
            .filter(|(_, owner)| owner.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        for tool_id in unowned {
            self.open_tools.remove(&tool_id);
            out.events.push(AgentEvent::ToolCompleted {
                item_id: tool_id,
                status: ToolCompletionStatus::Cancelled,
                // Synthesized closer — no transcript line of its own.
                message_uuid: None,
            });
        }

        let subtype = msg
            .get("subtype")
            .and_then(|s| s.as_str())
            .unwrap_or("success");
        let safe_subtype = super::protocol_watch::claude_result_identifier(subtype);
        let is_error = msg
            .get("is_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let message = msg
            .get("result")
            .and_then(|r| r.as_str())
            .map(str::to_string);

        // Correlate a pending limit rejection (rate_limit_event status
        // `rejected`) with this result. Only an abnormal result claims it
        // — the live wire ends the rejected turn with subtype `success`
        // but `is_error: true`. An interrupt outcome wins when both
        // raced, and a clean success proves the flag stale.
        let limit_rejection = if was_interrupt {
            self.shared.clear_limit_rejected();
            None
        } else if is_error || subtype != "success" {
            self.shared.take_limit_rejected()
        } else {
            // The turn actually ran: the provider is serving again, so a
            // goal parked by an earlier rejection resumes even if no
            // explicit `allowed` event was observed.
            self.shared.clear_limit_rejected();
            if let Some(goal) = self.shared.resume_goal_from_usage_limit() {
                out.log("info", "Goal resumed — the provider rate limit cleared");
                out.events.push(AgentEvent::GoalUpdated { goal });
            }
            None
        };
        if let Some(rejection) = limit_rejection {
            // ONE structured event instead of the model_response /
            // backend-error / done triple: a log row plus the terminal
            // TurnLimitRejected the host lanes park on. Never a
            // BackendError — the rejection is an expected outcome, not a
            // backend failure (and `(success)` as an error code was a lie).
            let phrase = super::limit_reset_phrase(
                rejection.resets_at_epoch,
                crate::session_activity::epoch_seconds(),
            );
            out.log(
                "warn",
                format!("Rate-limited ({} window) — {phrase}", rejection.window_kind),
            );
            if let Some(goal) = self.shared.park_goal_for_usage_limit() {
                out.log(
                    "info",
                    "Goal paused — rate limited; will auto-resume when the limit clears",
                );
                out.events.push(AgentEvent::GoalUpdated { goal });
            }
            out.events.push(AgentEvent::TurnLimitRejected {
                resets_at_epoch: rejection.resets_at_epoch,
                message,
            });
            return;
        }

        if is_error || subtype != "success" {
            if was_interrupt {
                out.log("info", "Claude Code turn interrupted");
            } else {
                // The budget backstop is cumulative for the process AND its
                // resumes — without a hint this reads as a mystery failure.
                let recovery_hint = (subtype == "error_max_budget_usd").then(|| {
                    "The session hit its --max-budget-usd backstop (spend is \
                     cumulative across resumes, and forks/side conversations \
                     inherit the parent session's counted spend); raise \
                     [agent.claude_code] max_budget_usd (or unset it) and \
                     restart the session"
                        .to_string()
                });
                out.events.push(AgentEvent::BackendError {
                    message: message
                        .clone()
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| format!("Claude Code turn failed: {safe_subtype}")),
                    code: Some(safe_subtype),
                    details: None,
                    will_retry: false,
                    likely_generation_starvation: false,
                    recovery_hint,
                });
            }
        }
        // Armed background tasks outlive the turn: the session parks to
        // wait on them (the activity machine flipped to parked-on-tasks at
        // the TurnSettled above) — say so next to the round bookkeeping,
        // so "round complete" never reads as done/stuck while work runs.
        if !self.bg_armed.is_empty() {
            let descs: Vec<&str> = self
                .bg_armed
                .iter()
                .map(|task| task.description.as_str())
                .collect();
            out.log(
                "info",
                format!(
                    "Parked — waiting on {} background task{}: {}",
                    descs.len(),
                    if descs.len() == 1 { "" } else { "s" },
                    descs.join("; "),
                ),
            );
        }
        out.events.push(AgentEvent::TurnCompleted { message });
    }

    fn handle_control_request(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let cc_request_id = msg
            .get("request_id")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .to_string();
        let Some(request) = msg.get("request") else {
            return;
        };
        let subtype = request
            .get("subtype")
            .and_then(|s| s.as_str())
            .unwrap_or("");

        if subtype == "can_use_tool" {
            let tool_name = request
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let input = request.get("input").cloned().unwrap_or_default();

            // AskUserQuestion is not a permission request — it's the model
            // asking the human something, with the answer riding back on
            // `updatedInput.answers`. Surface it as a structured question
            // (a malformed input falls through to the generic approval so
            // the request is never dropped on the floor).
            let questions = if tool_name == "AskUserQuestion" {
                parse_user_questions(&input)
            } else {
                None
            };
            let preview = tool_input_preview(&input);

            self.approval_counter += 1;
            let our_id = format!("cc-approval-{}", self.approval_counter);

            lock_pending(&self.pending_approvals).insert(
                our_id.clone(),
                PendingCcApproval {
                    cc_request_id,
                    tool_input: input,
                    session_rules: session_scoped_permission_rules(request),
                },
            );

            out.events.push(match questions {
                Some(questions) => AgentEvent::UserQuestionRequest {
                    request_id: our_id,
                    questions,
                },
                None => AgentEvent::ApprovalRequest {
                    request_id: our_id,
                    command: format!("{}: {}", tool_name, preview),
                    category: approval_category_for_tool(&tool_name),
                },
            });
        } else {
            // Fail closed: never auto-approve a control request Intendant
            // doesn't understand (a future permission-shaped subtype must
            // not slip through as an implicit allow). The error response
            // unblocks the CLI's pending promise.
            let safe_subtype = super::protocol_watch::redact_protocol_identifier(subtype);
            out.log(
                "warn",
                format!(
                    "Rejecting unsupported Claude Code control request subtype '{safe_subtype}'"
                ),
            );
            let response = CcControlResponse {
                msg_type: "control_response".into(),
                response: CcControlResponseInner {
                    subtype: "error".into(),
                    request_id: cc_request_id,
                    response: None,
                    error: Some(format!(
                        "control request subtype '{safe_subtype}' is not supported by the Intendant supervisor"
                    )),
                },
            };
            if let Ok(line) = serde_json::to_string(&response) {
                out.outbound.push(line);
            }
        }
    }

    fn handle_control_response(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let Some(response) = msg.get("response") else {
            return;
        };
        let request_id = response
            .get("request_id")
            .and_then(|r| r.as_str())
            .unwrap_or("?");
        // A correlated request's waiter takes the whole response object;
        // fire-and-forget requests keep the log-only treatment below.
        if let Some(waiter) =
            lock_pending_controls(&self.pending_control_responses).remove(request_id)
        {
            let _ = waiter.send(response.clone());
            return;
        }
        if response.get("subtype").and_then(|s| s.as_str()) == Some("error") {
            let error = response
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown error");
            out.log(
                "warn",
                format!("Claude Code control request {request_id} failed: {error}"),
            );
        } else {
            out.log(
                "detail",
                format!("Claude Code acknowledged control request {request_id}"),
            );
        }
    }

    fn handle_rate_limit(&mut self, msg: &serde_json::Value, out: &mut CcLineOutcome) {
        let Some(info) = msg.get("rate_limit_info") else {
            return;
        };
        let kind = info
            .get("rateLimitType")
            .and_then(|t| t.as_str())
            .unwrap_or("unknown");
        // Vitals gauge: every event updates its window. Older CLIs carried a
        // `utilization` fraction; 2.1.2xx dropped it in normal operation
        // (live wire: {"status":"allowed","resetsAt":…,"rateLimitType":
        // "five_hour","overageStatus":…}), so the pct is optional and the
        // status/reset still feed the gauge. A newer event without
        // utilization keeps the last known pct — it says nothing about
        // consumption, only about status. Attached to the next usage
        // snapshot rather than emitted on its own — an all-zero usage event
        // would stomp the dashboard meter.
        let status = info.get("status").and_then(|s| s.as_str()).unwrap_or("");
        let used_pct = info
            .get("utilization")
            .and_then(|v| v.as_f64())
            .map(|utilization| (utilization * 100.0).round().clamp(0.0, 100.0) as u8);
        let window = self
            .limit_windows
            .entry(kind.to_string())
            .or_insert_with(|| crate::types::SessionLimitWindow {
                label: cc_rate_limit_label(kind),
                ..Default::default()
            });
        // The CLI re-announces the window's CURRENT status on roughly
        // every model call while it persists (live: one allowed_warning
        // per call through the whole warned span). The gauge takes every
        // event; the log arm at the bottom fires on genuine status
        // transitions only, so capture what this event overwrites.
        let prev_status = window.status.clone();
        if used_pct.is_some() {
            window.used_pct = used_pct;
        }
        if let Some(resets_at) = info.get("resetsAt").and_then(|v| v.as_u64()) {
            window.resets_at_epoch = Some(resets_at);
        }
        if !status.is_empty() {
            window.status = Some(status.to_string());
        }
        window.observed_at_epoch = Some(crate::session_activity::epoch_seconds());
        let resets_at_epoch = window.resets_at_epoch;
        // Deliver the change NOW, not only on the next usage snapshot: a
        // rejected turn produces no usage at all, and a warning arriving
        // between calls would otherwise sit invisible while the chip keeps
        // claiming the previous status. Same per-model-call cadence as the
        // usage rail; the vitals hub emits only on actual change.
        out.events.push(AgentEvent::RateLimitWindows {
            windows: self.current_limit_windows(),
        });
        // Activity: a non-allowed status while a turn runs is the honest
        // "rate-limited" claim (with the reset countdown when carried);
        // an explicit allowed status retires it. `allowed_warning` still
        // allows requests — the limits gauge carries the warning.
        match status {
            "" => {}
            "allowed" | "allowed_warning" => {
                // Never park on an allowed status: retire any pending
                // rejection flag and resume a goal the limit itself parked.
                self.shared.clear_limit_rejected();
                if let Some(goal) = self.shared.resume_goal_from_usage_limit() {
                    out.log("info", "Goal resumed — the provider rate limit cleared");
                    out.events.push(AgentEvent::GoalUpdated { goal });
                }
                self.observe_activity(ActivityObs::RateLimitCleared, out);
            }
            _ => {
                // Expected-outcome flag for this turn's result: the CLI
                // ends a limit-rejected turn with a `result` whose subtype
                // is still `success`; `handle_result` consumes this to
                // report the rejection first-hand instead of a backend
                // error.
                self.shared.set_limit_rejected(CcLimitRejection {
                    window_kind: kind.to_string(),
                    resets_at_epoch,
                });
                self.observe_activity(ActivityObs::RateLimited { resets_at_epoch }, out);
            }
        }
        // Log rows fire on status TRANSITIONS only. Same-status
        // re-announcements are vitals traffic, not news — logging each one
        // put a warn row in the Activity log (and the persisted session
        // JSONL) once per model call for as long as a warning persisted;
        // the limits vitals chip is the continuous surface for the state.
        if status.is_empty() || prev_status.as_deref() == Some(status) {
            return;
        }
        match status {
            "allowed" => {
                // Recovery is only news after a non-allowed status; the
                // session's first plain allowed stays silent.
                if prev_status.is_some() {
                    out.log(
                        "info",
                        format!("Claude Code rate limit cleared ({kind} window)"),
                    );
                }
            }
            "allowed_warning" => {
                let reset = resets_at_epoch
                    .map(|at| {
                        let phrase = super::limit_reset_phrase_verb(
                            "resets",
                            Some(at),
                            crate::session_activity::epoch_seconds(),
                        );
                        format!(" — {phrase}")
                    })
                    .unwrap_or_default();
                out.log(
                    "warn",
                    format!(
                        "Claude Code rate limit warning: the {kind} window is approaching its limit{reset}"
                    ),
                );
            }
            _ => {
                // Hard statuses (rejected, …): the turn-level report with
                // the resume time rides handle_result's structured
                // TurnLimitRejected; this row records the wire status flip.
                out.log(
                    "warn",
                    format!("Claude Code rate limit: status {status} ({kind} window)"),
                );
            }
        }
    }

    /// Current rate-limit windows for attaching to usage snapshots.
    fn current_limit_windows(&self) -> Vec<crate::types::SessionLimitWindow> {
        self.limit_windows.values().cloned().collect()
    }
}

/// Compact gauge label for a Claude Code `rateLimitType`. The mapped
/// types are the ones observed on the live wire (2.1.2xx announces
/// `five_hour` on every call, and `seven_day` /
/// `seven_day_overage_included` once those windows are elevated); unknown
/// vocabulary passes through softened, never truncated.
fn cc_rate_limit_label(kind: &str) -> String {
    match kind {
        "five_hour" => "5h".to_string(),
        "seven_day" => "7d".to_string(),
        "seven_day_overage_included" => "7d-overage".to_string(),
        other => other.replace('_', " "),
    }
}

// ---------------------------------------------------------------------------
// Reader task
// ---------------------------------------------------------------------------

async fn reader_task(
    stdout: tokio::process::ChildStdout,
    event_tx: mpsc::UnboundedSender<AgentEvent>,
    writer: SharedWriter,
    mut reader_state: CcReader,
    protocol_watch: Option<super::protocol_watch::ProtocolWatchHandle>,
) {
    let reader = BufReader::new(stdout);
    let mut lines = reader.lines();

    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => {
                if let Some(watch) = protocol_watch.as_ref() {
                    watch.flush_async().await;
                }
                let mut cleanup = CcLineOutcome::default();
                reader_state.close_open_task_children(&mut cleanup);
                // A process that dies mid-turn never sends its result —
                // settle the activity claim so the chip can't show a
                // phantom "thinking" for a dead backend, and clear the
                // dispatch-side latch so owner follow-ups can't take the
                // inject-into-running-turn lane against a dead model and
                // wait forever (the 2026-07-31 zombie-turn specimen: a
                // safeguards flag killed the backend mid-turn and the
                // latched bool kept "awaiting the model's next activity"
                // alive indefinitely).
                reader_state.observe_activity(ActivityObs::TurnSettled, &mut cleanup);
                reader_state
                    .shared
                    .turn_active
                    .store(false, Ordering::SeqCst);
                for event in cleanup.events {
                    let _ = event_tx.send(event);
                }
                let _ = event_tx.send(AgentEvent::Terminated {
                    reason: "Claude Code process closed stdout".into(),
                    exit_code: None,
                });
                break;
            }
            Err(e) => {
                if let Some(watch) = protocol_watch.as_ref() {
                    watch.flush_async().await;
                }
                let mut cleanup = CcLineOutcome::default();
                reader_state.close_open_task_children(&mut cleanup);
                // Same turn-close as the EOF arm: an IO-error death must
                // not leave either latch claiming a running turn.
                reader_state.observe_activity(ActivityObs::TurnSettled, &mut cleanup);
                reader_state
                    .shared
                    .turn_active
                    .store(false, Ordering::SeqCst);
                for event in cleanup.events {
                    let _ = event_tx.send(event);
                }
                let _ = event_tx.send(AgentEvent::Terminated {
                    reason: format!("IO error reading Claude Code stdout: {}", e),
                    exit_code: None,
                });
                break;
            }
        };

        let outcome = reader_state.process_line(&line);
        if let Some(watch) = protocol_watch.as_ref() {
            for message in watch.observe_all(outcome.protocol_findings) {
                let _ = event_tx.send(AgentEvent::Log {
                    level: "warn".to_string(),
                    message,
                });
            }
            if outcome.protocol_observed {
                watch.mark_observed(outcome.reported_version);
            }
        }
        for event in outcome.events {
            let _ = event_tx.send(event);
        }
        if !outcome.outbound.is_empty() {
            let mut w = writer.lock().await;
            for line in outcome.outbound {
                let _ = w.write_all(line.as_bytes()).await;
                let _ = w.write_all(b"\n").await;
            }
            let _ = w.flush().await;
        }
    }
}

// ---------------------------------------------------------------------------
// ClaudeCodeAgent
// ---------------------------------------------------------------------------

pub struct ClaudeCodeAgent {
    command: String,
    auth_mode: crate::project::ClaudeAuthMode,
    model: Option<String>,
    permission_mode: String,
    /// Reasoning-effort level for `--effort` (low/medium/high/xhigh/max/
    /// ultracode); `None` omits the flag.
    effort: Option<String>,
    /// Hard dollar backstop for `--max-budget-usd`; `None` omits the flag.
    /// On exceed the CLI fails every further turn with a `result` of
    /// subtype `error_max_budget_usd` (probed 2.1.206) — cumulative across
    /// the process, its resumes, AND forks (a forked child inherits the
    /// parent's counted spend, probed: forking an over-budget parent fails
    /// immediately). Deliberately still armed on forks — an uncapped
    /// side/fork child would violate the operator's explicit ceiling.
    max_budget_usd: Option<f64>,
    allowed_tools: Vec<String>,
    web_port: Option<u16>,
    working_dir: Option<PathBuf>,
    child: Option<Child>,
    writer: Option<SharedWriter>,
    event_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
    pending_approvals: PendingApprovals,
    reader_handle: Option<tokio::task::JoinHandle<()>>,
    protocol_watch: Option<super::protocol_watch::ProtocolWatchHandle>,
    /// Backend session id to resume via `--resume`. Claude Code keeps the
    /// same id across resumed processes, so this doubles as the known
    /// native id until the stream confirms it.
    resume_session: Option<String>,
    /// Resume with `--fork-session`: the process continues the resumed
    /// thread's context under a NEW native session id (announced on the
    /// first turn), leaving the parent thread untouched. The resume id is
    /// the fork source, not this session's identity.
    fork_resume: bool,
    /// Goal notice queued while idle; prepended to the next user message so
    /// an idle goal update never burns a turn of its own (a mid-turn update
    /// is written immediately instead — the running turn absorbs it).
    pending_goal_notice: Option<String>,
    /// Loopback MCP auth token from the daemon. The ctl URL carries it in
    /// the child environment; Claude's argv contains only an environment
    /// placeholder for the equivalent Authorization header.
    mcp_auth_token: Option<String>,
    /// Intendant session id scoping the injected MCP URL and ctl env.
    mcp_session_id: Option<String>,
    /// State shared with the stdout reader task.
    shared: Arc<CcShared>,
    /// Ids for client→CLI control requests (interrupts).
    control_counter: AtomicU64,
    /// Correlated-response waiters shared with the reader
    /// (`write_control_request_correlated`).
    pending_control_responses: PendingControlResponses,
}

impl ClaudeCodeAgent {
    pub fn new(
        command: String,
        model: Option<String>,
        permission_mode: String,
        effort: Option<String>,
        allowed_tools: Vec<String>,
        web_port: Option<u16>,
    ) -> Self {
        Self {
            command,
            auth_mode: crate::project::ClaudeAuthMode::Subscription,
            model,
            permission_mode,
            effort: crate::project::normalize_claude_effort(effort.as_deref()),
            max_budget_usd: None,
            allowed_tools,
            web_port,
            working_dir: None,
            child: None,
            writer: None,
            event_tx: None,
            pending_approvals: Arc::new(StdMutex::new(HashMap::new())),
            reader_handle: None,
            protocol_watch: None,
            resume_session: None,
            fork_resume: false,
            pending_goal_notice: None,
            mcp_auth_token: None,
            mcp_session_id: None,
            shared: Arc::new(CcShared::new(None)),
            control_counter: AtomicU64::new(0),
            pending_control_responses: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// Arm the CLI-enforced dollar backstop (`--max-budget-usd`). Kept out
    /// of `new()` so the many existing constructor sites stay unchanged.
    /// The value is kept verbatim and validated at `initialize`: a
    /// non-positive or non-finite cap refuses the spawn instead of silently
    /// disarming (fail-closed — and the CLI itself crashes on
    /// `--max-budget-usd 0`, probed 2.1.206).
    pub fn with_max_budget_usd(mut self, budget: Option<f64>) -> Self {
        self.max_budget_usd = budget;
        self
    }

    /// Billing belongs to this supervised external session. Changing it takes
    /// effect at the next spawn/resume, never through a global env mutation.
    pub fn with_auth_mode(mut self, mode: crate::project::ClaudeAuthMode) -> Self {
        self.auth_mode = mode;
        self
    }

    /// The configured budget when it cannot be passed to the CLI (zero,
    /// negative, or non-finite). `initialize` refuses to spawn on `Some`.
    fn invalid_max_budget(&self) -> Option<f64> {
        self.max_budget_usd.filter(|b| !(b.is_finite() && *b > 0.0))
    }

    /// The scoped loopback MCP URL injected into the ctl env. Claude Code has
    /// no managed-context mode, so the server treats the session as vanilla;
    /// `tool_profile=core` keeps the advertised tool list to the bootstrap set
    /// (full surface stays callable via `ctl tools`).
    fn intendant_mcp_url(&self, port: u16) -> String {
        super::intendant_bootstrap_mcp_url(
            port,
            self.mcp_session_id.as_deref(),
            None,
            self.mcp_auth_token.as_deref(),
        )
    }

    /// Token-free endpoint placed in the inline MCP JSON on argv.
    fn intendant_mcp_config_url(&self, port: u16) -> String {
        super::intendant_bootstrap_mcp_url(port, self.mcp_session_id.as_deref(), None, None)
    }

    /// Inline Claude MCP config whose Authorization header expands from the
    /// explicitly injected child environment. The serialized argv contains
    /// `${INTENDANT_MCP_BEARER_TOKEN}`, never the credential value.
    fn intendant_mcp_config(&self, port: u16) -> serde_json::Value {
        let mut server = serde_json::json!({
            "type": "http",
            "url": self.intendant_mcp_config_url(port),
        });
        if super::intendant_mcp_bearer_token(
            self.mcp_auth_token.as_deref(),
            self.mcp_session_id.as_deref(),
        )
        .is_some()
        {
            server["headers"] = serde_json::json!({
                "Authorization": format!(
                    "Bearer ${{{}}}",
                    super::INTENDANT_MCP_BEARER_TOKEN_ENV
                )
            });
        }
        serde_json::json!({
            "mcpServers": {
                "intendant": server
            }
        })
    }

    async fn write_line(&self, line: &str) -> Result<(), CallerError> {
        let writer = self
            .writer
            .as_ref()
            .ok_or_else(|| CallerError::ExternalAgent("Not initialized".into()))?;
        let mut w = writer.lock().await;
        w.write_all(line.as_bytes()).await?;
        w.write_all(b"\n").await?;
        w.flush().await?;
        Ok(())
    }

    fn emit_agent_event(&self, event: AgentEvent) {
        if let Some(tx) = self.event_tx.as_ref() {
            let _ = tx.send(event);
        }
    }

    /// Deliver an operator-goal notice to the model: queued as a prelude on
    /// the next user message, always. Mid-turn stdin absorption exists again
    /// on current CLIs (see `steer_turn`), but its delivery is unconfirmable
    /// (no stdout echo) and one CLI era (2.1.207) was observed discarding
    /// such lines — a goal notice must never silently vanish, and a
    /// standalone user message would start (and pay for) a whole turn. The
    /// prelude path costs nothing and cannot be dropped; a notice raced by
    /// an in-flight turn reaches the model one turn later.
    async fn deliver_goal_notice(&mut self, notice: String) -> Result<(), CallerError> {
        self.pending_goal_notice = match self.pending_goal_notice.take() {
            // Coalesce an undelivered notice instead of overwriting it —
            // both statements still reach the model, in order.
            Some(previous) => Some(format!("{previous}\n{notice}")),
            None => Some(notice),
        };
        Ok(())
    }

    /// Wrapper-level `/goal` engine (Claude Code has no native goals).
    /// Semantics live in the shared `external_agent::GoalEngine` so every
    /// backend speaks one goal dialect; this host emits the goal events
    /// and delivers notices (mid-turn steer or next-prompt prelude).
    async fn dispatch_goal_action(
        &mut self,
        op: &str,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let fresh = self.shared.fresh_tokens();
        let outcome = self.shared.lock_goal().dispatch(op, params, fresh)?;
        match outcome {
            GoalActionOutcome::Report { message, goal } => {
                if let Some(goal) = goal {
                    self.emit_agent_event(AgentEvent::GoalUpdated { goal });
                }
                Ok(message)
            }
            GoalActionOutcome::Cleared { message, notice } => {
                self.emit_agent_event(AgentEvent::GoalCleared);
                self.deliver_goal_notice(notice).await?;
                Ok(message)
            }
            GoalActionOutcome::Updated {
                message,
                goal,
                notice,
            } => {
                self.emit_agent_event(AgentEvent::GoalUpdated { goal });
                if let Some(notice) = notice {
                    self.deliver_goal_notice(notice).await?;
                }
                Ok(message)
            }
        }
    }

    /// Send a live-reconfig control request (verified on CC 2.1.201:
    /// `set_model` and `set_permission_mode` succeed on a running process —
    /// no restart). Fire-and-forget like interrupt: the reader logs the
    /// CLI's ack or failure when the `control_response` arrives. Ops that
    /// need the CLI's answer use `write_control_request_correlated`.
    async fn write_control_request(
        &mut self,
        kind: &str,
        request: serde_json::Value,
    ) -> Result<(), CallerError> {
        if self.writer.is_none() {
            return Err(CallerError::ExternalAgent("Not initialized".into()));
        }
        let request_id = format!(
            "intendant-{kind}-{}",
            self.control_counter.fetch_add(1, Ordering::Relaxed) + 1
        );
        let request = CcControlRequest {
            msg_type: "control_request".into(),
            request_id,
            request,
        };
        let line = serde_json::to_string(&request)?;
        self.write_line(&line).await
    }

    /// The correlated twin of `write_control_request`: registers a
    /// waiter BEFORE the write so the reader cannot race the
    /// registration, and hands back the receiver the reader completes
    /// with the envelope's `response` object. The caller owns the
    /// timeout and MUST call `abandon_control_waiter` on expiry so the
    /// map never leaks a dead entry.
    async fn write_control_request_correlated(
        &mut self,
        kind: &str,
        request: serde_json::Value,
    ) -> Result<(String, oneshot::Receiver<serde_json::Value>), CallerError> {
        if self.writer.is_none() {
            return Err(CallerError::ExternalAgent("Not initialized".into()));
        }
        let request_id = format!(
            "intendant-{kind}-{}",
            self.control_counter.fetch_add(1, Ordering::Relaxed) + 1
        );
        let (tx, rx) = oneshot::channel();
        lock_pending_controls(&self.pending_control_responses).insert(request_id.clone(), tx);
        let envelope = CcControlRequest {
            msg_type: "control_request".into(),
            request_id: request_id.clone(),
            request,
        };
        let line = match serde_json::to_string(&envelope) {
            Ok(line) => line,
            Err(err) => {
                self.abandon_control_waiter(&request_id);
                return Err(err.into());
            }
        };
        if let Err(err) = self.write_line(&line).await {
            self.abandon_control_waiter(&request_id);
            return Err(err);
        }
        Ok((request_id, rx))
    }

    fn abandon_control_waiter(&self, request_id: &str) {
        lock_pending_controls(&self.pending_control_responses).remove(request_id);
    }

    /// One `rewind_conversation` control round-trip. Distinguishes the
    /// wire's three shapes: success-subtype with `rewound: true`,
    /// success-subtype refusal (`rewound: false` + `error` string — the
    /// CLI's normal way of saying no), and error-subtype (malformed
    /// request / unknown subtype on an older CLI). Only transport
    /// failures are `Err`.
    async fn rewind_conversation_once(
        &mut self,
        target_message_uuid: &str,
        interrupt_if_running: bool,
    ) -> Result<ConversationRewindOutcome, CallerError> {
        let (request_id, rx) = self
            .write_control_request_correlated(
                "rewind",
                serde_json::json!({
                    "subtype": CLAUDE_REWIND_WIRE_SUBTYPE,
                    "target_message_uuid": target_message_uuid,
                    "interrupt_if_running": interrupt_if_running,
                }),
            )
            .await?;
        let response = match tokio::time::timeout(CC_REWIND_RESPONSE_TIMEOUT, rx).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => {
                // Reader dropped the sender (process shutdown mid-wait).
                self.abandon_control_waiter(&request_id);
                return Err(CallerError::ExternalAgent(
                    "claude-code exited before answering the rewind request".into(),
                ));
            }
            Err(_) => {
                self.abandon_control_waiter(&request_id);
                // A CLI that never answers (subtype silently ignored) is
                // a refusal, not a transport failure: the ladder's next
                // rung serves the edit.
                return Ok(ConversationRewindOutcome {
                    rewound: false,
                    detail: Some(format!(
                        "no control_response within {}s",
                        CC_REWIND_RESPONSE_TIMEOUT.as_secs()
                    )),
                });
            }
        };
        if response.get("subtype").and_then(|s| s.as_str()) == Some("error") {
            return Ok(ConversationRewindOutcome {
                rewound: false,
                detail: Some(
                    response
                        .get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("control request failed")
                        .to_string(),
                ),
            });
        }
        let payload = response.get("response");
        let rewound = payload
            .and_then(|p| p.get("rewound"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let detail = payload
            .and_then(|p| p.get("error"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        Ok(ConversationRewindOutcome { rewound, detail })
    }

    /// Live model switch. Only changes the RUNNING process (and the latch a
    /// respawn reads); the persisted per-session pin is the Launch-config
    /// overlay's job (`ConfigureSessionAgent`).
    async fn set_model_live(&mut self, params: &serde_json::Value) -> Result<String, CallerError> {
        let model = params
            .get("model")
            .or_else(|| params.get("value"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CallerError::ExternalAgent(
                    "model requires a model id or alias (e.g. sonnet)".into(),
                )
            })?;
        self.write_control_request(
            "set-model",
            serde_json::json!({ "subtype": "set_model", "model": model }),
        )
        .await?;
        self.model = Some(model.to_string());
        // The reader re-learns the live model from the next system:init /
        // message_start, so usage snapshots key correctly after the switch.
        Ok(format!("model switched to {model} for the running session"))
    }

    /// Live permission-mode switch (the status system message echoes the new
    /// `permissionMode`).
    async fn set_permission_mode_live(
        &mut self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let mode = params
            .get("mode")
            .or_else(|| params.get("permission_mode"))
            .or_else(|| params.get("value"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CallerError::ExternalAgent(
                    "permission-mode requires a mode (default, acceptEdits, plan, auto, dontAsk, bypassPermissions)"
                        .into(),
                )
            })?;
        let mode = crate::project::normalize_claude_permission_mode(mode);
        self.write_control_request(
            "set-permission-mode",
            serde_json::json!({ "subtype": "set_permission_mode", "mode": mode }),
        )
        .await?;
        self.permission_mode = mode.clone();
        // Keep the reader's reconciliation baseline current, so the next
        // init echo is compared against the live mode, not the spawn mode.
        self.shared.set_requested_permission_mode(&mode);
        // Config facts: the requested switch, honestly unconfirmed until
        // the CLI's own echo (status channel / next init) upgrades it.
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(AgentEvent::ConfigFacts {
                facts: crate::types::SessionConfigVitals {
                    permission_mode: Some(mode.clone()),
                    permission_kind: intendant_core::vitals::claude_permission_kind(&mode)
                        .map(str::to_string),
                    permission_echoed: false,
                    ..Default::default()
                },
            });
        }
        Ok(format!(
            "permission mode switched to {mode} for the running session"
        ))
    }

    async fn write_user_message(&self, text: &str) -> Result<(), CallerError> {
        self.write_user_message_blocks(vec![CcContentBlock::text(text)])
            .await
    }

    /// Write a user message with an explicit content-block list (the text
    /// prompt plus any base64 image blocks).
    async fn write_user_message_blocks(
        &self,
        content: Vec<CcContentBlock>,
    ) -> Result<(), CallerError> {
        let user_msg = CcUserMessage {
            msg_type: "user".into(),
            message: CcMessageContent {
                role: "user".into(),
                content,
            },
            parent_tool_use_id: None,
        };
        let line = serde_json::to_string(&user_msg)?;
        self.write_line(&line).await
    }
}

// ---------------------------------------------------------------------------
// ExternalAgent implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl ExternalAgent for ClaudeCodeAgent {
    fn name(&self) -> &str {
        "claude-code"
    }

    fn next_round_reads_fresh_credentials(&mut self) -> bool {
        match self.child.as_mut() {
            // No process: the next round spawns one, and the spawn reads
            // the credential store fresh.
            None => true,
            // An exited process equally cannot carry its old credential
            // read into the next round (the resume respawn reads fresh).
            // A live child CAN — the persistent stream-input shape sends
            // later turns into the same process — so only a confirmed
            // exit answers true.
            Some(child) => matches!(child.try_wait(), Ok(Some(_))),
        }
    }

    async fn initialize(
        &mut self,
        config: AgentConfig,
    ) -> Result<mpsc::UnboundedReceiver<AgentEvent>, CallerError> {
        let dns_credential_env = config.dns_credential_env.clone();
        let dns_credential_store = config.dns_credential_store.clone();
        if let Some(budget) = self.invalid_max_budget() {
            return Err(CallerError::ExternalAgent(format!(
                "claude-code max_budget_usd must be a positive dollar amount, got {budget}; \
                 unset [agent.claude_code] max_budget_usd to run without the backstop \
                 (the claude CLI itself rejects --max-budget-usd 0)"
            )));
        }
        let auth =
            super::claude_auth::PreparedClaudeAuth::resolve(self.auth_mode, &config.working_dir)
                .map_err(CallerError::ExternalAgent)?;
        auth.verify(
            &self.command,
            &config.working_dir,
            dns_credential_env.as_deref(),
            dns_credential_store.as_deref(),
        )
        .await
        .map_err(CallerError::ExternalAgent)?;
        self.working_dir = Some(config.working_dir.clone());
        self.resume_session = config
            .resume_session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.fork_resume = config.fork_resume && self.resume_session.is_some();
        self.mcp_auth_token = config.mcp_auth_token;
        self.mcp_session_id = config.mcp_session_id;
        let protocol_watch = config.protocol_watch;
        self.protocol_watch = protocol_watch.clone();
        // In fork mode the resume id is the PARENT thread, not this
        // session's identity — seed nothing and let the stream announce the
        // forked child's own id.
        self.shared = Arc::new(CcShared::new(if self.fork_resume {
            None
        } else {
            self.resume_session.clone()
        }));

        // Build command args
        let mut args = vec![
            "-p".to_string(),
            "--output-format".into(),
            "stream-json".into(),
            "--input-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--include-partial-messages".into(),
            "--permission-prompt-tool".into(),
            "stdio".into(),
        ];

        if let Some(ref model) = self.model.as_ref().or(config.model.as_ref()) {
            args.push("--model".into());
            args.push(model.to_string());
        }

        if let Some(ref session_id) = self.resume_session {
            args.push("--resume".into());
            args.push(session_id.clone());
            if self.fork_resume {
                args.push("--fork-session".into());
            }
        }

        // Always passed explicitly, so the effective mode can never be
        // silently substituted by the user's own settings default (see
        // `normalize_permission_mode`). The reader reconciles the CLI's
        // `system:init` echo against this requested value.
        let permission_mode = normalize_permission_mode(&self.permission_mode);
        self.shared.set_requested_permission_mode(&permission_mode);
        args.push("--permission-mode".into());
        args.push(permission_mode.clone());

        if let Some(ref effort) = self.effort {
            args.push("--effort".into());
            args.push(effort.clone());
        }

        if let Some(budget) = self.max_budget_usd {
            args.push("--max-budget-usd".into());
            args.push(budget.to_string());
        }

        if !self.allowed_tools.is_empty() {
            args.push("--allowedTools".into());
            args.push(self.allowed_tools.join(","));
        }

        // MCP config for Intendant display/CU tools: argv carries the scoped,
        // token-free bootstrap URL and a header placeholder. The
        // session-derived bearer itself is injected into the child env after
        // the clear below, so local process listings cannot scrape it.
        let web_port = config.web_port.or(self.web_port);
        self.web_port = web_port;
        if let Some(port) = web_port {
            args.push("--mcp-config".into());
            args.push(self.intendant_mcp_config(port).to_string());
        }

        // Spawn the process
        // Detection's resolution ladder, not the daemon's inherited PATH:
        // a CLI that reports installed must spawn.
        let mut command =
            super::spawn_backend_command(&super::AgentBackend::ClaudeCode, &self.command);
        command
            .args(&args)
            .current_dir(&config.working_dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Reset to the external-child env allowlist FIRST: the deliberate
        // `.env()` injections below survive the clear; inherited provider
        // keys and ambient credentials do not.
        super::apply_external_child_env_policy(&mut command);
        auth.apply(&mut command);
        // `"$INTENDANT" ctl ...` bootstrap env, so the lazy CLI surface works
        // from Claude Code's shell without any PATH or port assumptions.
        if let Some(port) = web_port {
            super::add_intendant_bootstrap_env(
                &mut command,
                &self.intendant_mcp_url(port),
                self.mcp_session_id.as_deref(),
                self.mcp_auth_token.as_deref(),
                Some(&config.working_dir),
            );
        }
        crate::platform::die_with_parent(&mut command);
        #[cfg(target_os = "linux")]
        crate::linux_display_env::apply_to_tokio_command(&mut command);
        let mut child = crate::credential_leases::spawn_with_dns_credential_scrub(
            &mut command,
            dns_credential_env.as_deref(),
            dns_credential_store.as_deref(),
        )
        .map_err(|e| {
            CallerError::ExternalAgent(format!("Failed to spawn '{}': {}", self.command, e))
        })?;
        let child_pid = child.id();

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CallerError::ExternalAgent("Failed to capture child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CallerError::ExternalAgent("Failed to capture child stdout".into()))?;
        let stderr = child.stderr.take();

        if let Some(pid) = child_pid {
            super::register_child_process(pid);
        }
        self.child = Some(child);
        let writer = Arc::new(Mutex::new(BufWriter::new(stdin)));
        self.writer = Some(writer.clone());

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        self.event_tx = Some(event_tx.clone());
        if let Some(stderr) = stderr {
            super::spawn_stderr_forwarder("claude", stderr, event_tx.clone());
        }

        // Launch-config facts, honestly marked unconfirmed: what Intendant
        // asked the CLI to run (`--model` / `--effort` /
        // `--permission-mode`). The first `system:init` echo — the
        // EFFECTIVE truth — upgrades the mode to `permission_echoed` and
        // corrects the model if the CLI resolved differently.
        let _ = event_tx.send(AgentEvent::ConfigFacts {
            facts: crate::types::SessionConfigVitals {
                model: self.model.clone().or_else(|| config.model.clone()),
                effort: self.effort.clone(),
                permission_mode: Some(permission_mode.clone()),
                permission_kind: intendant_core::vitals::claude_permission_kind(&permission_mode)
                    .map(str::to_string),
                permission_echoed: false,
                ..Default::default()
            },
        });

        // Durable spawn-binding resolver: the transport edge resolves the
        // real home once; the reader consults the store only when a task
        // terminal arrives for an id no in-memory registration covers
        // (spawned under a previous CLI process — see
        // `CcReader::task_spawn_resolver`). Reads the CURRENT backend
        // session id at call time, so it works both for resumed sessions
        // (seeded) and fresh ones (announced by the first stream line,
        // always before any task can end).
        let spawn_resolver: CcTaskSpawnResolver = {
            let home = crate::platform::home_dir();
            let shared = Arc::clone(&self.shared);
            Arc::new(move |task_id: &str| {
                let backend_session_id = shared.session_id()?;
                crate::web_gateway::session_catalog::claude_task_spawn_binding(
                    &home,
                    &backend_session_id,
                    task_id,
                )
            })
        };
        let reader_state = CcReader::new(
            Arc::clone(&self.shared),
            Arc::clone(&self.pending_approvals),
            Arc::clone(&self.pending_control_responses),
            web_port.is_some(),
        )
        .with_task_spawn_resolver(spawn_resolver);
        let handle = tokio::spawn(reader_task(
            stdout,
            event_tx,
            writer,
            reader_state,
            protocol_watch,
        ));
        self.reader_handle = Some(handle);

        // No handshake needed — Claude Code starts immediately.
        // The first user message triggers the agent loop.

        Ok(event_rx)
    }

    async fn start_thread(&mut self) -> Result<AgentThread, CallerError> {
        // Claude Code has no explicit thread-creation step: the session is
        // implicit, and its id first appears on the stream once the first
        // prompt is sent (announced via `AgentEvent::NativeSessionId`). On
        // resume the id is already known — and stays stable — so it can be
        // returned as canonical immediately. A `--fork-session` resume is
        // the exception: the shared state is seeded empty there, so the
        // placeholder is returned until the forked child announces its own
        // id.
        Ok(AgentThread {
            thread_id: self
                .shared
                .session_id()
                .unwrap_or_else(|| PLACEHOLDER_THREAD_ID.into()),
        })
    }

    fn fork_handling(&self) -> super::ForkHandling {
        // Claude Code has no in-process fork: the drain respawns a resumed
        // process with `--fork-session` as a new supervisor session, and
        // the child announces its own native id on its first turn.
        super::ForkHandling::RespawnResume {
            thread_id: self
                .shared
                .session_id()
                .filter(|id| id != PLACEHOLDER_THREAD_ID),
        }
    }

    async fn thread_action(
        &mut self,
        op: &str,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let _ = params;
        match op {
            "compact" => {
                if self.writer.is_none() {
                    return Err(CallerError::ExternalAgent("Not initialized".into()));
                }
                // `/compact` sent as a user message is the native compaction
                // trigger (verified against 2.1.201; no control_request
                // equivalent exists). The CLI answers with
                // `status: compacting` → `compact_boundary` → a FREE result
                // (num_turns 0, zero usage). Flag it so the reader absorbs
                // that result instead of letting it complete the next turn.
                self.shared.compact_pending.store(true, Ordering::SeqCst);
                if let Err(e) = self.write_user_message("/compact").await {
                    self.shared.compact_pending.store(false, Ordering::SeqCst);
                    return Err(e);
                }
                Ok(
                    "Compaction requested — Claude Code is summarizing the conversation in place"
                        .into(),
                )
            }
            op if op == "goal" || op.starts_with("goal-") => {
                self.dispatch_goal_action(op, params).await
            }
            "model" | "model-set" | "set-model" => self.set_model_live(params).await,
            "permission-mode" | "permission_mode" | "permissions" => {
                self.set_permission_mode_live(params).await
            }
            // `fork` and `side`/`btw` never reach this method: the drain
            // sees `ForkHandling::RespawnResume` and respawns instead
            // (side carries the boundary + question as the first prompt).
            other => Err(CallerError::ExternalAgent(format!(
                "thread action /{} not supported by Claude Code (supported: compact, fork, side, goal…, model, permission-mode)",
                other
            ))),
        }
    }

    async fn send_message(
        &mut self,
        thread: &AgentThread,
        message: &str,
    ) -> Result<(), CallerError> {
        self.send_message_with_images(thread, message, &[]).await
    }

    async fn send_message_with_images(
        &mut self,
        _thread: &AgentThread,
        message: &str,
        images: &[AgentImageAttachment],
    ) -> Result<(), CallerError> {
        // A goal update made while idle rides the next prompt instead of
        // paying for its own turn.
        let message = match self.pending_goal_notice.take() {
            Some(notice) => format!("{notice}\n\n{message}"),
            None => message.to_string(),
        };
        self.shared.turn_active.store(true, Ordering::SeqCst);
        // Turn dispatch is a first-hand wire fact from our side of the
        // pipe: the honest "awaiting model" claim starts here (and the
        // stall clock with it) until stream bytes confirm or degrade it.
        if let Some(activity) = self.shared.observe_activity(ActivityObs::TurnDispatched) {
            if let Some(tx) = &self.event_tx {
                let _ = tx.send(AgentEvent::ActivityUpdate { activity });
            }
        }
        // send_message is non-blocking. The reader task emits events
        // (MessageDelta, ToolStarted, …) as they arrive and TurnCompleted
        // when a "result" message appears. No deadlock risk because the
        // approval flow uses the same stdout stream (control_request), not
        // a blocking request/response pair.
        let mut content = Vec::with_capacity(images.len() + 1);
        content.push(CcContentBlock::text(message));
        content.extend(images.iter().map(CcContentBlock::image));
        self.write_user_message_blocks(content).await
    }

    fn supports_image_input(&self) -> bool {
        true
    }

    async fn steer_turn(&mut self, text: &str) -> Result<(), CallerError> {
        // A stdin user message written mid-turn is absorbed into the RUNNING
        // turn at the CLI's next checkpoint (probed live on 2.1.215: a
        // message injected during a tool call shaped that same turn's final
        // reply; 2.1.207 was observed discarding such lines, 2.1.200
        // absorbed them). The CLI never echoes the injected message on
        // stream-json stdout, so delivery is inferred at the next model
        // checkpoint via the drain's pending-runtime-steer tracking, and a
        // line a discarding CLI eats would still be marked delivered at turn
        // completion — accepted imprecision; the alternative is refusing
        // native steering entirely and parking every steer until turn end.
        if !self.shared.turn_active.load(Ordering::SeqCst) {
            return Err(CallerError::ExternalAgent(
                "claude-code has no active turn to steer".into(),
            ));
        }
        // Benign race: if the turn ends between the check above and this
        // write, the CLI treats the line as the next turn's prompt — a
        // spontaneous round the drain already supervises (same shape as a
        // task-notification turn).
        self.write_user_message(text).await
    }

    async fn interrupt_turn(&mut self) -> Result<(), CallerError> {
        if self.writer.is_none() {
            return Err(CallerError::ExternalAgent("Not initialized".into()));
        }
        let request_id = format!(
            "intendant-interrupt-{}",
            self.control_counter.fetch_add(1, Ordering::Relaxed) + 1
        );
        // Flag first: the aborted turn's `result` can arrive before this
        // method returns, and the reader must classify it as an interrupt
        // rather than a backend failure.
        self.shared.interrupt_pending.store(true, Ordering::SeqCst);
        // Claude Code discards its in-flight permission promises on abort;
        // drop ours so stale entries can't shadow future requests.
        lock_pending(&self.pending_approvals).clear();
        let request = CcControlRequest {
            msg_type: "control_request".into(),
            request_id,
            request: serde_json::json!({ "subtype": "interrupt" }),
        };
        let line = serde_json::to_string(&request)?;
        if let Err(e) = self.write_line(&line).await {
            self.shared.interrupt_pending.store(false, Ordering::SeqCst);
            return Err(e);
        }
        Ok(())
    }

    async fn rewind_conversation_to_message(
        &mut self,
        target_message_uuid: &str,
        interrupt_if_running: bool,
    ) -> Result<ConversationRewindOutcome, CallerError> {
        let started = std::time::Instant::now();
        loop {
            let outcome = self
                .rewind_conversation_once(target_message_uuid, interrupt_if_running)
                .await?;
            if outcome.rewound {
                return Ok(outcome);
            }
            let busy = outcome.detail.as_deref().is_some_and(|detail| {
                let detail = detail.to_ascii_lowercase();
                detail.contains("turn running") || detail.contains("commands queued")
            });
            if !busy || started.elapsed() >= CC_REWIND_BUSY_RETRY_BUDGET {
                return Ok(outcome);
            }
            tokio::time::sleep(CC_REWIND_BUSY_RETRY_INTERVAL).await;
        }
    }

    async fn resolve_approval(
        &mut self,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), CallerError> {
        let pending = {
            let mut map = lock_pending(&self.pending_approvals);
            map.remove(request_id).ok_or_else(|| {
                CallerError::ExternalAgent(format!(
                    "No pending approval for request_id '{}'",
                    request_id
                ))
            })?
        };

        let response = CcControlResponse {
            msg_type: "control_response".into(),
            response: CcControlResponseInner {
                subtype: "success".into(),
                request_id: pending.cc_request_id.clone(),
                response: Some(approval_response_payload(&pending, &decision)),
                error: None,
            },
        };

        let line = serde_json::to_string(&response)?;
        self.write_line(&line).await
    }

    async fn resolve_user_question(
        &mut self,
        request_id: &str,
        answers: &std::collections::HashMap<String, String>,
    ) -> Result<(), CallerError> {
        let pending = {
            let mut map = lock_pending(&self.pending_approvals);
            map.remove(request_id).ok_or_else(|| {
                CallerError::ExternalAgent(format!(
                    "No pending question for request_id '{}'",
                    request_id
                ))
            })?
        };

        let response = CcControlResponse {
            msg_type: "control_response".into(),
            response: CcControlResponseInner {
                subtype: "success".into(),
                request_id: pending.cc_request_id.clone(),
                response: Some(question_answer_payload(&pending, answers)),
                error: None,
            },
        };

        let line = serde_json::to_string(&response)?;
        self.write_line(&line).await
    }

    async fn shutdown(&mut self) -> Result<(), CallerError> {
        // The CLI is going away and its background commands die with it:
        // flip any still-running inspector records to died-with-restart
        // (retained history — the owner can still inspect and choose to
        // re-run) instead of claiming a running state nobody will ever
        // confirm again. Respawn seams that know the specific restart
        // pre-marked with its name; this generic mark is the backstop.
        if let Some(session) = self.shared.session_id() {
            crate::background_tasks::mark_running_died_with_restart(
                &session,
                "the backend shutdown",
                crate::session_activity::epoch_seconds(),
            );
        }
        if let Some(handle) = self.reader_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(watch) = self.protocol_watch.take() {
            watch.flush_async().await;
        }

        if let Some(ref mut child) = self.child {
            let child_pid = child.id();
            let _ = child.kill().await;
            if let Some(pid) = child_pid {
                super::unregister_child_process(pid);
            }
        }

        self.writer = None;
        self.event_tx = None;
        self.child = None;

        Ok(())
    }
}

impl Drop for ClaudeCodeAgent {
    fn drop(&mut self) {
        // Backstop for the shutdown-path mark (drop without shutdown):
        // a dead wrapper's still-running inspector records claim
        // knowledge nobody has — flip them, keep the history.
        if let Some(session) = self.shared.session_id() {
            crate::background_tasks::mark_running_died_with_restart(
                &session,
                "the backend shutdown",
                crate::session_activity::epoch_seconds(),
            );
        }
        if let Some(ref mut child) = self.child {
            let child_pid = child.id();
            let _ = child.start_kill();
            if let Some(pid) = child_pid {
                super::unregister_child_process(pid);
            }
        }
        if let Some(handle) = self.reader_handle.take() {
            handle.abort();
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
