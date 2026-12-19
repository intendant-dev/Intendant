//! Parameter and response-schema types for the MCP tools, plus the
//! persisted-log readers behind `get_logs`.

use super::*;
pub(crate) use crate::macos_monitor::arrow::{
    PrepareMacosWindowArrowleftParams, PrepareMacosWindowArrowrightParams,
    PressMacosWindowArrowleftParams, PressMacosWindowArrowrightParams,
};
pub(crate) use crate::macos_monitor::controls::{
    ActMacosWindowElementParams, ReadMacosWindowElementsParams,
};
pub(crate) use crate::macos_monitor::keyboard::ReadMacosWindowKeyboardTargetParams;
pub(crate) use crate::macos_monitor::placement::{
    BindMacosWindowParams, ListMacosWindowsParams, PlaceMacosWindowParams, UnbindMacosWindowParams,
};
pub(crate) use crate::macos_monitor::pointer::{
    ClickMacosWindowParams, PrepareMacosWindowClickParams,
};
pub(crate) use crate::macos_monitor::scroll::{
    PrepareMacosWindowScrollParams, ScrollMacosWindowParams,
};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct EmptyToolParams {}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ApproveParams {
    /// The approval ID (turn number) to approve.
    pub id: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DenyParams {
    /// The approval ID (turn number) to deny.
    pub id: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SkipParams {
    /// The approval ID (turn number) to skip.
    pub id: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ApproveAllParams {
    /// The approval ID (turn number) to approve (also sets autonomy to Full).
    pub id: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RespondParams {
    /// The text response to the askHuman question.
    pub text: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetAutonomyParams {
    /// The autonomy level: "low", "medium", "high", or "full".
    pub level: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AgendaListParams {
    /// Filter by status: "open", "done", or "retired". Omit for every item.
    #[serde(default)]
    pub status: Option<String>,
    /// Delta cursor: only items changed by ops at or after this seq (the
    /// `seq` a previous response reported). Omit for the full ledger.
    #[serde(default)]
    pub since_seq: Option<u64>,
    /// Item grain: "full" (default) or "summary" (titles, chips, edges,
    /// and served flags — no bodies; fetch the item for full detail).
    #[serde(default)]
    pub shape: Option<String>,
    /// Server-side search over title, body, tags, id, and ≥8-hex-char
    /// digest prefixes. Omit for no filter.
    #[serde(default)]
    pub q: Option<String>,
    /// Serving window: "all" (default — the frozen full ledger), "live"
    /// (every open item + closed items from the last 14 days), or
    /// "archive" (older closed items, newest first, paged by
    /// before/before_id/limit).
    #[serde(default)]
    pub window: Option<String>,
    /// Archive page cursor: only items updated strictly before this
    /// epoch-ms instant (with before_id breaking ties).
    #[serde(default)]
    pub before: Option<u64>,
    /// Archive page tiebreak id for `before`.
    #[serde(default)]
    pub before_id: Option<String>,
    /// Archive page size (default 50, max 200).
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AgendaItemParams {
    /// The item's id, or a unique id prefix (an exact id always wins;
    /// an ambiguous prefix is refused with the candidates).
    pub id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MemorySearchParams {
    /// Substring query over statements, labels, and kind. Omit to list.
    #[serde(default)]
    pub query: Option<String>,
    /// Max results (default 10, hard ceiling 50).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Include `candidate` claims (excluded by default; results are
    /// always status-labeled).
    #[serde(default)]
    pub include_candidates: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MemoryReadParams {
    /// Claim id prefix (≥ 8 hex chars of the claim's operation hash).
    pub id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetVerbosityParams {
    /// The verbosity level: "quiet", "normal", "verbose", or "debug".
    pub level: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StartTaskParams {
    /// Optional target session. When present, route the text as a follow-up
    /// turn for that managed session instead of starting a brand-new task.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// The task description for the AI agent to execute.
    pub task: String,
    /// When true, use orchestration mode (spawns orchestrator + sub-agents)
    /// instead of direct mode. When false or omitted, the mode is chosen
    /// automatically: complex tasks use orchestration, simple tasks use direct.
    #[serde(default)]
    pub orchestrate: Option<bool>,
    /// Frame IDs the user was looking at when they made this request.
    /// When present, routes to the ephemeral CU task runner with a fast
    /// CU-capable model instead of the regular agent loop.
    #[serde(default)]
    pub reference_frame_ids: Vec<String>,
    /// Explicit display target for CU tasks: "user_session", "display_99", etc.
    #[serde(default)]
    pub display_target: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListCodexCloudWorkersParams {
    /// Optional Codex Cloud environment identifier.
    #[serde(default, alias = "environmentId")]
    pub environment_id: Option<String>,
    /// Maximum tasks to refresh from the provider (1-20, default 20).
    #[serde(default)]
    pub limit: Option<u8>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SubmitCodexCloudTaskParams {
    /// Codex Cloud environment identifier.
    #[serde(alias = "environmentId")]
    pub environment_id: String,
    /// Task prompt to execute in Codex Cloud.
    pub prompt: String,
    /// Optional Git branch. The Codex CLI uses its normal default when omitted.
    #[serde(default)]
    pub branch: Option<String>,
    /// Best-of-N assistant attempts (default 1).
    #[serde(default)]
    pub attempts: Option<u16>,
    /// Optional local lease title used until provider refresh returns its title.
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FollowUpCodexCloudTaskParams {
    /// Codex Cloud task id (task_…) to continue with a new turn.
    #[serde(alias = "taskId")]
    pub task_id: String,
    /// Follow-up prompt appended as a new user turn on the task.
    pub prompt: String,
}

/// Provider-neutral remote command job operations. `cloud:<task-id>` is the
/// first host backend; the contract intentionally does not expose Codex Cloud
/// concepts beyond that opaque host locator.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
// Every internally tagged variant is an object. rmcp 3 validates the root
// before transport-specific schema normalization, so declare that here too.
#[schemars(extend("type" = "object"))]
pub enum RemoteCommandParams {
    /// Start a non-interactive argv command and return its job id immediately.
    Start {
        /// Remote compute host. Omit or use `auto` to reuse/acquire a matching
        /// Codex Cloud worker; an explicit `cloud:<codex-task-id>` remains
        /// available for operator-selected attachments.
        #[serde(default)]
        host: Option<String>,
        /// Pushed provider branch that contains `expected_revision`. This is
        /// useful for owner-triggered calls without a supervised project
        /// root. The attached worker still has to report the exact revision.
        #[serde(default)]
        branch: Option<String>,
        /// Executable followed by its arguments. This is never parsed by a shell.
        argv: Vec<String>,
        /// Repository-relative working directory; omitted means repository root.
        #[serde(default)]
        cwd: Option<String>,
        /// Explicit environment additions for the child process.
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
        /// Source policy. `git_revision` (default) runs a pushed provider
        /// checkout. `working_tree` sends an explicit bounded snapshot relative
        /// to the selected base and excludes ignored files such as `.env` and
        /// `target/`.
        #[serde(default)]
        source: crate::remote_compute::RemoteSourceMode,
        /// Required hexadecimal commit for `git_revision`. For `working_tree`,
        /// this may be an optional local base ref/commit; omitted resolves
        /// INTENDANT_REMOTE_COMPUTE_BASE_REF (default `origin/main`).
        #[serde(default, alias = "expectedRevision")]
        expected_revision: Option<String>,
        /// Refuse changes relative to the selected checkout/snapshot before
        /// execution. Defaults to true.
        #[serde(default)]
        require_clean: Option<bool>,
        /// Cache policy. `durable_sccache` explicitly configures sccache from
        /// dedicated INTENDANT_REMOTE_CACHE_* variables and reports hit/miss
        /// deltas; it fails if no durable backend is configured.
        #[serde(default)]
        cache: crate::remote_compute::RemoteCacheMode,
        /// Command timeout in seconds (1-3600, default 900).
        #[serde(default)]
        timeout_s: Option<u64>,
    },
    /// Read the latest state/result without waiting.
    Status {
        #[serde(alias = "jobId")]
        job_id: String,
    },
    /// Wait briefly for a state change or terminal result.
    Wait {
        #[serde(alias = "jobId")]
        job_id: String,
        /// Maximum wait for this call in seconds (1-60, default 30).
        #[serde(default)]
        wait_s: Option<u64>,
    },
    /// Request cancellation. The terminal result appears through status/wait.
    Cancel {
        #[serde(alias = "jobId")]
        job_id: String,
    },
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionNoteImageParams {
    /// Image MIME type: image/png, image/jpeg, image/gif, image/webp, or image/bmp.
    pub media_type: String,
    /// Base64-encoded image bytes (standard alphabet; an optional data-URL prefix is tolerated).
    pub data: String,
    /// Optional display filename for the attachment.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PostSessionNoteParams {
    /// Note text shown in the session transcript. Plain text (rendered escaped).
    pub text: String,
    /// Optional target session id. Omit to post into the calling session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// Optional short source label shown on the entry (e.g. "codex"). Defaults to "note".
    #[serde(default)]
    pub source: Option<String>,
    /// Optional images to attach. Each is committed to the session upload store and rendered as a clickable thumbnail.
    #[serde(default)]
    pub images: Vec<SessionNoteImageParams>,
}

// Clone/Eq/Serialize: the agenda park command (`AgendaCommand::Ask`)
// embeds this wire type verbatim — derive, don't mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AskUserOptionParams {
    /// Short option label the user clicks (also the answer value returned).
    pub label: String,
    /// Optional one-line explanation of what choosing this option means.
    #[serde(default)]
    pub description: Option<String>,
}

// Clone/Eq/Serialize: the agenda park command (`AgendaCommand::Ask`)
// embeds this wire type verbatim — derive, don't mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AskUserPreviewParams {
    /// Short card caption shown above the preview (e.g. "A", "Before", "After",
    /// or a matching option label).
    pub label: String,
    /// A complete self-contained HTML document rendered in a locked-down
    /// sandboxed iframe (opaque origin: its scripts run, but external fetches
    /// and daemon APIs do not resolve — inline all CSS/JS and use data: URLs
    /// for images).
    #[serde(default)]
    pub html: Option<String>,
    /// Base64-encoded image bytes (standard alphabet; a data-URL prefix is
    /// tolerated). Requires media_type.
    #[serde(default)]
    pub image: Option<String>,
    /// Image MIME type for `image`: image/png, image/jpeg, image/gif,
    /// image/webp, or image/bmp.
    #[serde(default)]
    pub media_type: Option<String>,
    /// Plain text or code snippet rendered preformatted.
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AskUserParams {
    /// The question to ask the user (single-question form). Keep it
    /// self-contained — it renders on the dashboard question rail without
    /// surrounding context. Leave empty when using `questions`.
    #[serde(default)]
    pub question: String,
    /// Optional very short topic chip (e.g. "Auth method").
    #[serde(default)]
    pub header: Option<String>,
    /// Structured choices (0..=4). With zero options the rail shows a
    /// free-text field only; free-text answers are always allowed on top
    /// unless `free_text` is false.
    #[serde(default)]
    pub options: Vec<AskUserOptionParams>,
    /// Optional preview cards rendered above the options — show, then ask
    /// (prototype variants to pick between, before/after states to judge).
    /// Each card carries exactly one of html / image / text. Caps: 4 cards
    /// per question, 2 MB per html document, 4 MB per image (decoded),
    /// 4 KB per text snippet, 8 MB total per ask.
    #[serde(default)]
    pub previews: Vec<AskUserPreviewParams>,
    /// Allow selecting multiple options (answers join with ", ").
    /// Legacy sugar for `pick_min`/`pick_max`.
    #[serde(default)]
    pub multi_select: Option<bool>,
    /// Minimum selections required to submit (0 = optional question).
    /// Default 1: an answer is required (free text satisfies it).
    #[serde(default)]
    pub pick_min: Option<u8>,
    /// Maximum selections allowed. Default 1, or unbounded under
    /// `multi_select`.
    #[serde(default)]
    pub pick_max: Option<u8>,
    /// Whether a typed free-text answer is accepted (default true).
    #[serde(default)]
    pub free_text: Option<bool>,
    /// Consequence-on-silence (the decision contract): what you will do —
    /// or what happens — if this question lapses unanswered. Rendered on
    /// the question card so the owner sees the cost of silence; pairs
    /// with a committed recommendation in the options ("… (Recommended)").
    #[serde(default)]
    pub consequence: Option<String>,
    /// Multi-question form: up to 4 questions in one ask, each with its
    /// own options, previews, and pick bounds — the user answers them on
    /// one panel and every answer returns together. Mutually exclusive
    /// with `question`.
    #[serde(default)]
    pub questions: Vec<AskUserQuestionParams>,
    /// How long to block waiting for the answer, in seconds
    /// (default 300, max 900). On timeout the call returns a structured
    /// timeout result telling the agent to proceed on its best judgment.
    #[serde(default)]
    pub wait_seconds: Option<u64>,
    /// Park instead of blocking: file the question as a durable agenda
    /// item and return {status:"parked", item_id, ask_id} immediately.
    /// The question stays on the rail and the agenda until answered; the
    /// reply lands on the item and, while the asking session lives, is
    /// delivered back into it as a user message. Don't combine with
    /// wait_seconds.
    #[serde(default)]
    pub park: bool,
    /// Expiry (the decision contract): when the decision window closes and
    /// the consequence-on-silence takes effect. Same vocabulary as agenda
    /// due dates ("2h", "tomorrow 9am", RFC3339); lands as the created
    /// agenda item's due date, so it renders as the item's due chip and
    /// rides reminder policy. Advisory — a lapsed question stays OPEN
    /// (timeout is not expiry); this names when silence starts to mean
    /// the consequence.
    #[serde(default)]
    pub expiry: Option<String>,
    /// Optional target session id. Omit to ask as the calling session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
}

/// One question of the multi-question `ask_user` form. Same vocabulary as
/// the flat form, minus call-level fields (wait, session).
// Clone/Eq/Serialize: the agenda park command (`AgendaCommand::Ask`)
// embeds this wire type verbatim — derive, don't mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AskUserQuestionParams {
    /// The question text.
    pub question: String,
    /// Optional very short topic chip (e.g. "Lineage").
    #[serde(default)]
    pub header: Option<String>,
    /// Structured choices (0..=4).
    #[serde(default)]
    pub options: Vec<AskUserOptionParams>,
    /// Preview cards for THIS question (≤4; the 8 MB byte cap spans the
    /// whole ask).
    #[serde(default)]
    pub previews: Vec<AskUserPreviewParams>,
    /// Minimum selections required to submit (0 = optional question).
    #[serde(default)]
    pub pick_min: Option<u8>,
    /// Maximum selections allowed (default 1 — radio semantics).
    #[serde(default)]
    pub pick_max: Option<u8>,
    /// Whether a typed free-text answer is accepted (default true).
    #[serde(default)]
    pub free_text: Option<bool>,
    /// Consequence-on-silence for THIS question (see the flat form's
    /// `consequence`).
    #[serde(default)]
    pub consequence: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NotifyUserParams {
    /// Notification text shown to the user. Plain text (rendered escaped).
    pub text: String,
    /// Optional short title (e.g. "Build finished").
    #[serde(default)]
    pub title: Option<String>,
    /// Delivery urgency: "info" (default; dashboard toast + transcript row),
    /// "attention" (+ tab badge and hidden-tab browser notification), or
    /// "urgent" (+ immediate push nudge to the owner's opted-in browsers —
    /// reserve for being blocked).
    #[serde(default)]
    pub urgency: Option<String>,
    /// Optional target session id. Omit to notify as the calling session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RewindContextAnchorParams {
    /// Exact Codex thread item/tool-call id to roll back to. Once a rewind is needed, use list_rewind_anchors first when the id is not already known.
    pub item_id: String,
    /// Whether the anchored item itself should survive rollback: "before" or "after".
    pub position: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RewindContextParams {
    /// Optional Intendant or backend session id. Omit for the active Codex session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// Exact item anchor for the rollback target.
    pub anchor: RewindContextAnchorParams,
    /// Why the current branch should be rewound.
    pub reason: String,
    /// Carry-forward context for the resumed branch. Include only useful facts from the pruned span.
    pub primer: String,
    /// Optional facts, decisions, or artifacts to preserve.
    #[serde(default)]
    pub preserve: Vec<String>,
    /// Optional dead ends, assumptions, or work to discard.
    #[serde(default)]
    pub discard: Vec<String>,
    /// Optional files, commits, logs, or outputs created before the rewind.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Optional recommended next actions for the resumed branch.
    #[serde(default)]
    pub next_steps: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListRewindAnchorsParams {
    /// Optional Intendant or backend session id. Omit for the active Codex session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// Page offset. Omit for the first bounded compact page.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Page size. The backend caps this to keep output bounded.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Optional case-insensitive search over anchor ids, item types, tool names, roles, and summaries.
    #[serde(default)]
    pub query: Option<String>,
    /// Return anchors from newest to oldest when true. This only changes ordering; choose
    /// an exact returned row based on its positions, summary, and optional estimates.
    #[serde(default)]
    pub reverse: bool,
    /// Include per-anchor rollout-size estimates for how much recent context each
    /// before/after position would discard. This is included automatically for
    /// query and reverse listings.
    #[serde(default, alias = "includePruningEstimates")]
    pub include_pruning_estimates: bool,
    /// Density handoff mode. Hides anchors with no density-valid position and
    /// narrows positions to values accepted by rewind_context density validation.
    #[serde(default, alias = "densityCandidatesOnly", alias = "densityMode")]
    pub density_candidates_only: bool,
    /// Return detailed paged rows instead of the default bounded compact rows.
    #[serde(default)]
    pub detail: bool,
    /// Include managed-context maintenance and supervisor status calls such as
    /// list_rewind_anchors, rewind_context, or get_status. When omitted these are
    /// hidden from rows and excluded from the catalog's totals, so repeated
    /// listings during one recovery stall stay identical. Omit this during
    /// ordinary recovery so discovery does not target its own tool calls.
    #[serde(default, alias = "includeManagementTools")]
    pub include_management_tools: bool,
    /// Deprecated bypass flag. Normal model-facing listings keep this enabled unless
    /// include_non_recovery=true is set for an explicit diagnostic audit.
    #[serde(default, alias = "recoveryCandidatesOnly")]
    pub recovery_candidates_only: Option<bool>,
    /// Diagnostic-only audit mode. Includes anchors/positions known to still be
    /// at/above the rewind-only limit or without enough restore headroom; these
    /// rows are not valid rewind_context targets when recovery_eligible=false or
    /// the requested position is absent from default positions / audit
    /// recovery_eligible_positions.
    #[serde(default, alias = "includeNonRecovery")]
    pub include_non_recovery: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct InspectRewindAnchorParams {
    /// Optional Intendant or backend session id. Omit for the active Codex session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// Exact Codex thread item/tool-call id to inspect.
    pub item_id: String,
    /// Number of neighboring response items to include on each side. The backend caps this.
    #[serde(default)]
    pub radius: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RewindBackoutParams {
    /// Optional Intendant or backend session id. Omit for the active Codex session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// Context rewind record id returned by rewind_context.
    pub record_id: String,
    /// Backout mode: "inspect" (default) returns the saved rollout path; "restore" restores the active Codex thread in place; "fork"/"backout" create a new Codex thread that inherits the lineage prompt-cache key when the patched Codex binary is used.
    #[serde(default)]
    pub mode: Option<String>,
    /// Optional display name for the recovery fork.
    #[serde(default)]
    pub name: Option<String>,
    /// Legacy compatibility flag. Fork/backout no longer require this with the patched Codex lineage-cache-key support.
    #[serde(default)]
    pub allow_cache_reset: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClaimFissionCanonicalParams {
    /// Fission group id from get_status().fission_ledger.groups[].group_id.
    pub group_id: String,
    /// Branch/session id to claim as the canonical continuation for this group.
    pub branch_session_id: String,
    /// Optional compare-and-swap guard. Omit for first-writer-wins behavior; provide the current canonical id to reassign deliberately.
    #[serde(default)]
    pub expected_canonical_session_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FissionSpawnParams {
    /// Optional Intendant or backend session id. Omit for the active Codex session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// 1-4 branch charters; one sibling branch session is spawned per entry.
    pub branches: Vec<FissionBranchSpec>,
    /// Override worktree isolation for all branches. Omit for the default:
    /// branches that declare a write_scope get an isolated git worktree.
    #[serde(default, alias = "useWorktree")]
    pub use_worktree: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FissionBranchSpec {
    /// Self-contained charter for the branch: what it exists to accomplish.
    /// Branches fork from the last completed turn and do not see the current turn.
    pub objective: String,
    /// Optional owned write scope (paths the branch may edit).
    #[serde(default, alias = "writeScope")]
    pub write_scope: Option<Vec<String>>,
    /// Optional display name for the branch session.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FissionControlParams {
    /// Optional Intendant or backend session id. Omit for the active Codex session.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// Fission group id from fission_spawn or get_status().fission_ledger.groups[].group_id.
    pub group_id: String,
    /// Branch session id. Required for op=import/cancel/detach; optional for
    /// op=wait (omit to wait for ANY branch of the group to become terminal).
    #[serde(default, alias = "branchSessionId")]
    pub branch_session_id: Option<String>,
    /// Operation: "wait", "import", "cancel", or "detach".
    pub op: String,
    /// op=wait timeout in seconds, clamped to [5, 300]. Default 60.
    #[serde(default, alias = "timeoutS")]
    pub timeout_s: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TakeDisplayParams {
    /// Display ID to claim (e.g. 99 for virtual display 99).
    pub display_id: u32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReleaseDisplayParams {
    /// Display ID to release.
    pub display_id: u32,
    /// Optional note explaining why control was released.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GrantUserDisplayParams {
    /// User session display ID to grant. Omit for the primary display (0).
    #[serde(default)]
    pub display_id: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateVirtualDisplayParams {
    /// Optional width in pixels (default 1920; clamped to sane bounds and
    /// rounded down to even on Linux; macOS requires even 64..4096 without clamping).
    #[serde(default)]
    pub width: Option<u32>,
    /// Optional height in pixels (default 1080; same clamping).
    #[serde(default)]
    pub height: Option<u32>,
    /// Linux only: inclusive subset of the managed pool (99..199). Supply both bounds or neither.
    #[serde(default)]
    pub minimum_display_id: Option<u32>,
    #[serde(default)]
    pub maximum_display_id: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DestroyVirtualDisplayParams {
    /// Display id returned by `create_virtual_display`. On macOS this is broker-local, never a native ID.
    pub display_id: u32,
    /// Opaque generation returned by the same create call. Both values are
    /// required so a stale cleanup cannot destroy a replacement display. On macOS this is the complete macos_virtual selector.
    pub capture_generation: String,
    /// Optional short lifecycle note included in retirement events.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct RunBoundedCuTaskParams {
    /// `stage` permits bounded native computer input; `attest` is strictly
    /// observation-only after its internally captured initial frame.
    pub mode: crate::bounded_cu_task::BoundedCuTaskMode,
    /// Exact application attempt that owns the browser-workspace lease.
    pub attempt_id: String,
    /// Exact ready, local CDP workspace created for this attempt.
    pub workspace_id: String,
    /// Numeric daemon-created virtual-display ID.
    pub display_id: u32,
    /// Canonical `display_N` target; must agree with `display_id`.
    pub display_target: String,
    /// Opaque generation returned by the matching display-create operation.
    pub capture_generation: String,
    /// Fully primed task and required JSON result shape.
    pub task: String,
    /// Stage receipt continued by an attestation; forbidden in stage mode.
    #[serde(default)]
    pub prior_receipt_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RevokeUserDisplayParams {
    /// User session display ID to revoke. Omit for the primary display (0).
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Optional note explaining why access was revoked.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RequestUserDisplayParams {
    /// Short justification shown to the user in the request popup
    /// (required; capped at 280 bytes).
    pub reason: String,
    /// Access level to request: "view" (the agent can see the display
    /// stream/frames; no input) or "view_and_control" (the full
    /// user-display grant: screenshots + input). Default: "view".
    #[serde(default)]
    pub access: Option<String>,
    /// How long to wait for the user's decision, in seconds.
    /// Default 120, capped at 600. Timing out counts as a decline.
    #[serde(default)]
    pub wait_seconds: Option<u64>,
    /// Session the request is attributed to. Normally injected from the
    /// session-scoped MCP URL; explicit values win.
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SpawnLiveAudioParams {
    /// Unique identifier for this live audio session.
    pub id: String,
    /// Live audio model provider: "openai" or "gemini".
    pub provider: String,
    /// System prompt with goal, talking points, and decision tree for the conversation.
    pub playbook: String,
    /// Schema defining the structured response fields. Must be an object with a
    /// "fields" array. Each field has: name (string), field_type (object with
    /// "type": "string"|"integer"|"boolean"|"array"), required (bool), description (string).
    pub response_schema: McpResponseSchema,
    /// Hard timeout in seconds. Default: 300.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Voice name (e.g. "alloy" for OpenAI, "Aoede" for Gemini).
    #[serde(default)]
    pub voice: Option<String>,
    /// Optional model override (e.g. "gpt-4o-realtime-preview").
    #[serde(default)]
    pub model: Option<String>,
    /// Optional text sent to the model after setup, before audio bridging.
    #[serde(default)]
    pub initial_message: Option<String>,
}

/// Response schema for spawn_live_audio. Mirrors live_audio_types::ResponseSchema
/// but derives JsonSchema so MCP advertises concrete types instead of "any".
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct McpResponseSchema {
    /// Array of field definitions.
    pub fields: Vec<McpFieldSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct McpFieldSpec {
    /// Field name.
    pub name: String,
    /// Field type definition (e.g. {"type":"string","max_length":100,"tainted":true}).
    pub field_type: McpFieldType,
    /// Whether this field is required for submission.
    #[serde(default)]
    pub required: bool,
    /// Description of the field.
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpFieldType {
    String {
        #[serde(default)]
        max_length: Option<usize>,
        #[serde(default)]
        allowed_values: Option<Vec<String>>,
        #[serde(default)]
        tainted: bool,
    },
    Integer {
        #[serde(default)]
        min: Option<i64>,
        #[serde(default)]
        max: Option<i64>,
    },
    Boolean,
    Array {
        /// Element type for the array. Non-recursive: arrays of arrays are
        /// not supported in response schemas.
        element_type: McpArrayElement,
        #[serde(default)]
        max_items: Option<usize>,
    },
}

/// Non-recursive array element type. Keeps the MCP schema free of self-
/// referencing `$ref`s so inlining is straightforward.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpArrayElement {
    String {
        #[serde(default)]
        max_length: Option<usize>,
        #[serde(default)]
        tainted: bool,
    },
    Integer {
        #[serde(default)]
        min: Option<i64>,
        #[serde(default)]
        max: Option<i64>,
    },
    Boolean,
}

pub(crate) fn default_timeout() -> u64 {
    300
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TakeScreenshotParams {
    /// Memory-only PNG for an exact owned macos_virtual generation. No artifact
    /// is written. Requires an explicit target and inline output; defaults false.
    #[serde(default)]
    pub ephemeral: bool,
    /// On macOS, also accepts the exact opaque macos_virtual selector from
    /// create_virtual_display for a read-only, cursor-free owned-monitor frame.
    /// Display target: "user_session", "display_99", etc. Auto-detects if
    /// omitted: a live agent virtual display when one exists, else the
    /// user session.
    #[serde(default)]
    pub display_target: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadScreenParams {
    /// Display target. Accessibility reads are user-session only on every
    /// supported platform: macOS AX, Linux AT-SPI, and Windows UIA.
    /// Defaults to the user session.
    #[serde(default)]
    pub display_target: Option<String>,
    /// "text" (default) for the compact indented tree, or "json".
    #[serde(default)]
    pub format: Option<String>,
    /// Return element values and window titles uncapped. By default long
    /// texts are capped at 80 chars with a stable marker (`… [N chars
    /// total, #hash]`) so one long URL cannot dominate the result; set
    /// true only when you need an exact long value.
    #[serde(default)]
    pub full_values: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DisplayReadinessParams {
    /// Display target to probe: "user_session", "display_99", etc.
    /// Auto-detects like take_screenshot if omitted: a live agent virtual
    /// display when one exists, else the user session.
    #[serde(default)]
    pub display_target: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateBrowserWorkspaceParams {
    /// URL to open in the browser workspace. Omit for about:blank.
    #[serde(default)]
    pub url: Option<String>,
    /// Human label shown in the dashboard.
    #[serde(default)]
    pub label: Option<String>,
    /// Provider: auto, cdp, system_cdp, playwright, agent_browser, or stream. The default cdp backend uses managed Chromium; system_cdp deliberately launches the user's installed browser.
    #[serde(default)]
    pub provider: Option<String>,
    /// Optional federation peer id. Remote placement is part of the contract but not wired yet.
    #[serde(default)]
    pub peer_id: Option<String>,
    /// Session or agent that owns this workspace.
    #[serde(default)]
    pub owner_session_id: Option<String>,
    /// Explicit daemon-created virtual display (`display_99`, `:99`, or `99`). User-session, session-local, and foreign X servers are rejected.
    #[serde(default)]
    pub display_target: Option<String>,
    /// Explicit browser profile directory. If omitted, Intendant creates one under its data dir.
    #[serde(default)]
    pub profile_dir: Option<String>,
    /// Absolute path to a startup-policy-approved immutable extension zip. The archive identity,
    /// byte length, manifest version, and extension version fields are
    /// required together and are accepted only with provider=cdp.
    #[serde(default)]
    pub extension_archive_path: Option<String>,
    #[serde(default)]
    pub extension_archive_sha256: Option<String>,
    #[serde(default)]
    pub extension_archive_byte_length: Option<u64>,
    #[serde(default)]
    pub extension_manifest_version: Option<u32>,
    #[serde(default)]
    pub extension_version: Option<String>,
    /// Owner-surface-only private profile-template ZIP; Linux managed-extension
    /// owned-display workspaces only. All three identity fields are required.
    #[serde(default)]
    pub profile_template_archive_path: Option<String>,
    #[serde(default)]
    pub profile_template_archive_sha256: Option<String>,
    #[serde(default)]
    pub profile_template_archive_byte_length: Option<u64>,
    /// Exact CSS viewport WIDTHxHEIGHT on a fresh daemon-created Linux display.
    #[serde(default)]
    pub viewport: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CloseBrowserWorkspaceParams {
    pub workspace_id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AcquireBrowserWorkspaceParams {
    pub workspace_id: String,
    pub holder_id: String,
    #[serde(default)]
    pub holder_kind: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReleaseBrowserWorkspaceParams {
    pub workspace_id: String,
    #[serde(default)]
    pub holder_id: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExecuteCuActionsParams {
    /// Array of computer-use actions to execute. Each action is a tagged object
    /// with "type" (click, double_click, type, key, scroll, move_mouse, drag,
    /// screenshot, wait) and type-specific fields.
    pub actions: Vec<crate::computer_use::CuAction>,
    /// Display target. Auto-detects if omitted: a live agent virtual
    /// display when one exists, else the user session.
    #[serde(default)]
    pub display_target: Option<String>,
    /// Coordinate space for click/scroll/move coordinates. Default: "pixel"
    /// (coordinates are in display logical points). Set to "normalized_1000"
    /// if the model outputs coordinates on a 0-1000 grid (e.g. Gemini CU).
    #[serde(default)]
    pub coordinate_space: Option<String>,
    /// Post-action observation policy. "pixels" (default): attach the
    /// post-action screenshot. "ax": attach the frontmost UI element tree
    /// instead — a few hundred tokens instead of an image; user-session
    /// targets only. "auto": element tree when usable, screenshot fallback.
    /// "none": per-action results only. The result names the observation it
    /// carries and why. An explicit trailing screenshot/zoom action always
    /// returns its pixels.
    #[serde(default)]
    pub observe: Option<crate::computer_use::ObserveMode>,
    /// Draw click markers (crosshairs at click coordinates) on captured
    /// screenshots. Default false: screenshots are clean — markers obscure
    /// the controls being verified; the dashboard already overlays actions
    /// live. The disk artifact carries the same bytes as the returned image.
    #[serde(default)]
    pub annotate: Option<bool>,
    /// Bounded UI-quiescence wait after the last input action, before the
    /// observation — use instead of guessed wait actions after clicks that
    /// trigger loading/animation. `true`: wait until the display stops
    /// changing for ~300ms, up to 2s. A number sets the cap in ms (max
    /// 5000). The result reports settled / still_loading (+ elapsed);
    /// platforms without a damage signal run a fixed minimal wait and say
    /// so. Default off (a plain 300ms freshness floor still applies to
    /// captures).
    #[serde(default)]
    pub settle: Option<crate::computer_use::SettleParam>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListFramesParams {
    /// Filter by stream name (e.g. "display_99", "display_user_session").
    #[serde(default)]
    pub stream: Option<String>,
    /// Maximum number of frames to return. Default: 20.
    #[serde(default)]
    pub count: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadFrameParams {
    /// Frame ID to read. Use "latest" for the most recent frame.
    pub frame_id: String,
    /// Stream filter (used when frame_id is "latest").
    #[serde(default)]
    pub stream: Option<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SharedViewRegionParams {
    /// Normalized left coordinate, from 0.0 to 1.0.
    pub x: f64,
    /// Normalized top coordinate, from 0.0 to 1.0.
    pub y: f64,
    /// Normalized width, from 0.0 to 1.0.
    pub width: f64,
    /// Normalized height, from 0.0 to 1.0.
    pub height: f64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ShowSharedViewParams {
    /// Display target to foreground, such as "user_session" or "display_99".
    #[serde(default)]
    pub display_target: Option<String>,
    /// Numeric display id. Prefer this when known.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Why the agent wants the user to watch or collaborate.
    #[serde(default)]
    pub reason: Option<String>,
    /// Optional normalized region to highlight after the view opens.
    #[serde(default)]
    pub focus_region: Option<SharedViewRegionParams>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct HideSharedViewParams {
    /// Optional reason for dismissing the collaboration view.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClearSharedViewFocusParams {
    /// Optional reason for clearing the focus annotation.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FocusSharedViewParams {
    /// Display target to focus, such as "user_session" or "display_99".
    #[serde(default)]
    pub display_target: Option<String>,
    /// Numeric display id. Prefer this when known.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Normalized region to highlight.
    pub region: SharedViewRegionParams,
    /// Short label for what the user should look at.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RequestSharedViewInputParams {
    /// Display target where user input is useful, such as "user_session" or "display_99".
    #[serde(default)]
    pub display_target: Option<String>,
    /// Numeric display id. Prefer this when known.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Why the agent wants input authority or human interaction.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CaptureSharedViewFrameParams {
    /// Display target to capture, such as "user_session" or "display_99". Auto-detects if omitted.
    #[serde(default)]
    pub display_target: Option<String>,
    /// Numeric display id. Prefer this when known.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Optional note that appears in the dashboard shared-view banner.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PeerSendMessageParams {
    /// Peer daemon id, as returned by list_peers.
    pub peer_id: String,
    /// Message text delivered to the peer's agent.
    pub message: String,
    /// Optional peer-side session id to scope the message to. Omit to
    /// address the peer's current/default session.
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PeerDelegateTaskParams {
    /// Peer daemon id, as returned by list_peers.
    pub peer_id: String,
    /// Free-form natural-language instructions for the peer's agent.
    pub instructions: String,
    /// Optional structured context passed through to the peer (file
    /// paths, prior state, anything not expressible in the instructions).
    #[serde(default)]
    pub context: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PeerListDisplaysParams {
    /// Peer daemon id, as returned by list_peers.
    pub peer_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PeerTakeScreenshotParams {
    /// Peer daemon id, as returned by list_peers.
    pub peer_id: String,
    /// Peer-side display selector (e.g. "display_99", "user_session"),
    /// from peer_list_displays or list_peers' displays field. The peer
    /// auto-detects when omitted.
    #[serde(default)]
    pub display_target: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PeerExecuteCuActionsParams {
    /// Peer daemon id, as returned by list_peers.
    pub peer_id: String,
    /// Computer-use actions in the peer's CuAction vocabulary, passed
    /// through verbatim: tagged objects like
    /// {"type":"click","x":100,"y":200}, {"type":"type","text":"hi"},
    /// {"type":"key","key":"Return"}, {"type":"screenshot"},
    /// {"type":"wait","ms":500}.
    pub actions: Vec<serde_json::Value>,
    /// Peer-side display selector; the peer auto-detects when omitted.
    #[serde(default)]
    pub display_target: Option<String>,
    /// "pixel" (default) or "normalized_1000" when coordinates are on
    /// a 0-1000 grid.
    #[serde(default)]
    pub coordinate_space: Option<String>,
    /// Post-action observation policy, forwarded to the peer's
    /// execute_cu_actions: "pixels" (default), "ax", "auto", or "none".
    /// Older peers ignore it and return pixels.
    #[serde(default)]
    pub observe: Option<crate::computer_use::ObserveMode>,
    /// Draw click markers on the peer's captured screenshot (off by
    /// default: clean pixels). Older peers ignore it.
    #[serde(default)]
    pub annotate: Option<bool>,
    /// Bounded quiescence wait on the peer after its last input action:
    /// `true` (default cap 2s) or a cap in ms (max 5000). Older peers
    /// ignore it.
    #[serde(default)]
    pub settle: Option<crate::computer_use::SettleParam>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScheduleControllerRestartParams {
    /// Identifier for the controlling agent/client (e.g. "codex", "claude_code").
    pub controller_id: String,
    /// Goal for the next controller session / autonomous cycle.
    pub north_star_goal: String,
    /// Optional operator-provided reason.
    #[serde(default)]
    pub reason: Option<String>,
    /// When to execute restart: "turn_end" (default) or "now".
    #[serde(default)]
    pub restart_after: Option<String>,
    /// Optional command to spawn for controller restart.
    #[serde(default)]
    pub restart_command: Option<String>,
    /// Auto-start the next intendant task with north_star_goal (default: false).
    #[serde(default)]
    pub auto_start_task: Option<bool>,
    /// Maximum restart attempts before failing (default: 1).
    #[serde(default)]
    pub max_attempts: Option<u32>,
    /// Cooldown between restart attempts in seconds (default: 30).
    #[serde(default)]
    pub cooldown_sec: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ControllerTurnCompleteParams {
    /// Restart ID returned by schedule_controller_restart.
    pub restart_id: String,
    /// Completion token returned by schedule_controller_restart.
    pub turn_complete_token: String,
    /// Optional completion status from the controller.
    #[serde(default)]
    pub status: Option<String>,
    /// Optional final handoff summary from the controller.
    #[serde(default)]
    pub handoff_summary: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CancelControllerRestartParams {
    /// Optional restart ID guard. If provided and mismatched, cancellation is rejected.
    #[serde(default)]
    pub restart_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RequestControllerLoopHaltParams {
    /// When true (default), block all future loop cycles until cleared.
    /// When false, request a one-shot halt after the next cycle boundary.
    #[serde(default)]
    pub persistent: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct InterveneControllerLoopParams {
    /// Intervention mode: "stop" (graceful TERM) or "abort" (immediate KILL).
    pub mode: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetLogsParams {
    /// Optional Intendant session id. HTTP MCP requests also default this from the session_id query parameter.
    #[serde(default, alias = "sessionId")]
    pub session_id: Option<String>,
    /// Only return log entries with IDs greater than this value (cursor-based pagination).
    #[serde(default)]
    pub since_id: Option<u64>,
    /// Filter by log level: "info", "model", "agent", "error", "warn", "subagent", "debug".
    #[serde(default)]
    pub level_filter: Option<String>,
    /// Maximum number of entries to return (default: 100).
    #[serde(default)]
    pub limit: Option<usize>,
}

pub(crate) fn read_persisted_log_entries_for_session(
    home: &std::path::Path,
    session_id: Option<&str>,
    params: &GetLogsParams,
) -> Option<Vec<LogEntrySnapshot>> {
    let session_id = session_id.map(str::trim).filter(|id| !id.is_empty())?;
    let log_dir = persisted_log_dir_for_session_in_home(home, session_id)?;
    read_persisted_log_entries_from_dir(&log_dir, params)
}

/// Bytes covered by a cursor's frozen prefix-identity window (mirrors the
/// message-search `SourceCursor` discipline, `PREFIX_HASH_BYTES`).
const SESSION_JSONL_PREFIX_WINDOW: usize = 4096;

/// First-8-bytes-of-SHA-256 as a number — the same fingerprint shape as
/// message-search's `prefix_hash16` / `session_log::content_hash_hex16`,
/// kept numeric because these cursors live in memory only.
fn session_jsonl_prefix_hash(bytes: &[u8]) -> u64 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    u64::from_be_bytes(digest[..8].try_into().unwrap_or([0u8; 8]))
}

/// Byte/line cursor into an append-only `session.jsonl`.
///
/// `lines` counts the newline-terminated lines fully consumed from the start
/// of the file and `bytes` is the offset just past the last consumed
/// terminator, so a later pass can resume at a stable line id without
/// re-reading (or re-parsing) the whole log.
///
/// Identity: length + a newline at the boundary cannot detect a
/// same-or-longer-length replacement (log rotation, dir reuse), so the
/// cursor also freezes a hash over the file's first
/// `min(consumed, SESSION_JSONL_PREFIX_WINDOW)` bytes when it is first
/// established from a full read. Append-only writers never rewrite that
/// window, so the frozen hash stays comparable as the cursor advances;
/// a mismatch on resume forces a full replay. The claim is exactly the
/// window: a same-or-longer-length rewrite that preserves the frozen
/// window (and the boundary byte) but diverges only beyond it is NOT
/// detected — acceptable because the in-repo writer is append-only, so
/// any real replacement (a different session's log) diverges from its
/// first line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionJsonlCursor {
    pub(crate) lines: u64,
    pub(crate) bytes: u64,
    pub(crate) prefix_len: u32,
    pub(crate) prefix_hash: u64,
}

/// Read `path` from `cursor` when the cursor still describes a valid prefix
/// of the (append-only) file: the offset must sit inside the file, the
/// frozen prefix-identity window must hash to the same value, and the byte
/// before the offset must be a `\n`. Any mismatch — a truncated, replaced,
/// or rotated file — falls back to a full read from byte 0 so callers
/// self-heal with one full pass. Returns the unread tail plus the validated
/// base cursor it starts at.
pub(crate) fn read_session_jsonl_tail(
    path: &std::path::Path,
    cursor: Option<SessionJsonlCursor>,
) -> Option<(String, SessionJsonlCursor)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut base = cursor.unwrap_or_default();
    // A consumed prefix always has an identity window (frozen at first
    // capture); a cursor without one is not trustworthy.
    let mut valid = base.bytes > 0
        && base.prefix_len > 0
        && u64::from(base.prefix_len) <= base.bytes
        && file
            .metadata()
            .map(|meta| meta.len() >= base.bytes)
            .unwrap_or(false);
    if valid {
        let mut window = vec![0u8; base.prefix_len as usize];
        valid = file.seek(SeekFrom::Start(0)).is_ok()
            && file.read_exact(&mut window).is_ok()
            && session_jsonl_prefix_hash(&window) == base.prefix_hash;
    }
    if valid {
        let mut byte = [0u8; 1];
        valid = file.seek(SeekFrom::Start(base.bytes - 1)).is_ok()
            && file.read_exact(&mut byte).is_ok()
            && byte[0] == b'\n';
    }
    if !valid {
        base = SessionJsonlCursor::default();
        file.seek(SeekFrom::Start(0)).ok()?;
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents).ok()?;
    Some((contents, base))
}

/// Walk the lines of a `session.jsonl` tail read at `base`, invoking `visit`
/// with each line's stable id (its line index from the start of the file).
/// Returns the advanced cursor. The cursor only moves past newline-terminated
/// lines: an unterminated final fragment is still visited (matching the
/// historical `str::lines` behavior) but stays ahead of the cursor, so the
/// next pass re-reads it once the writer finishes the line. `visit` returns
/// `false` to stop before consuming the current line (pagination limits).
pub(crate) fn walk_session_jsonl_tail(
    tail: &str,
    base: SessionJsonlCursor,
    mut visit: impl FnMut(u64, &str) -> bool,
) -> SessionJsonlCursor {
    let mut cursor = base;
    let bytes = tail.as_bytes();
    let mut line_start = 0usize;
    let mut line_id = base.lines;
    while line_start < bytes.len() {
        let (line_end, next_start, terminated) =
            match bytes[line_start..].iter().position(|byte| *byte == b'\n') {
                Some(nl) => (line_start + nl, line_start + nl + 1, true),
                None => (bytes.len(), bytes.len(), false),
            };
        let mut line = &tail[line_start..line_end];
        if let Some(stripped) = line.strip_suffix('\r') {
            line = stripped;
        }
        if !visit(line_id, line) {
            break;
        }
        line_id += 1;
        if terminated {
            cursor.lines = line_id;
            cursor.bytes = base.bytes + next_start as u64;
        }
        line_start = next_start;
    }
    // First establishment (base at byte 0): freeze the prefix-identity
    // window over the consumed head bytes. Tail walks (base.bytes > 0)
    // carry the frozen identity forward untouched — the window bytes are
    // immutable under an append-only writer.
    if base.bytes == 0 && cursor.bytes > 0 {
        let window = &bytes[..(cursor.bytes as usize).min(SESSION_JSONL_PREFIX_WINDOW)];
        cursor.prefix_len = window.len() as u32;
        cursor.prefix_hash = session_jsonl_prefix_hash(window);
    }
    cursor
}

/// Last read position per `session.jsonl` path for `get_logs` pagination.
/// Bounded like the session-dir lookup cache: crude clear-on-overflow keeps
/// it from growing with daemon lifetime.
fn persisted_log_read_cursors(
) -> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, SessionJsonlCursor>> {
    static CURSORS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, SessionJsonlCursor>>,
    > = std::sync::OnceLock::new();
    CURSORS.get_or_init(Default::default)
}

const PERSISTED_LOG_READ_CURSOR_CAP: usize = 256;

fn load_persisted_log_read_cursor(path: &std::path::Path) -> Option<SessionJsonlCursor> {
    persisted_log_read_cursors()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .copied()
}

fn store_persisted_log_read_cursor(path: &std::path::Path, cursor: SessionJsonlCursor) {
    let mut cursors = persisted_log_read_cursors()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cursors.len() >= PERSISTED_LOG_READ_CURSOR_CAP && !cursors.contains_key(path) {
        cursors.clear();
    }
    cursors.insert(path.to_path_buf(), cursor);
}

pub(crate) fn read_persisted_log_entries_from_dir(
    log_dir: &std::path::Path,
    params: &GetLogsParams,
) -> Option<Vec<LogEntrySnapshot>> {
    let path = log_dir.join("session.jsonl");
    // A stored cursor is only usable when every line before it is skippable
    // anyway, i.e. the caller's since_id covers the whole consumed prefix
    // (ids are line indexes, so lines 0..cursor.lines all have id <=
    // cursor.lines - 1). The designed poller pattern — page forward with
    // since_id = last returned id — always qualifies; filtered pollers whose
    // since_id lags the consumed prefix fall back to the historical full
    // scan.
    let prior = params.since_id.and_then(|since| {
        let cursor = load_persisted_log_read_cursor(&path)?;
        (cursor.lines > 0 && since >= cursor.lines - 1).then_some(cursor)
    });
    let (tail, base) = read_session_jsonl_tail(&path, prior)?;
    let limit = params.limit.unwrap_or(100);
    let mut entries = Vec::new();

    let advanced = walk_session_jsonl_tail(&tail, base, |line_id, line| {
        if entries.len() >= limit {
            return false;
        }
        if params
            .since_id
            .map(|since| line_id <= since)
            .unwrap_or(false)
        {
            return true;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return true;
        };
        let level = persisted_log_entry_level(&value);
        if params
            .level_filter
            .as_deref()
            .map(|filter| filter != level)
            .unwrap_or(false)
        {
            return true;
        }
        entries.push(LogEntrySnapshot {
            id: line_id,
            ts: persisted_log_entry_ts(&value),
            level,
            content: persisted_log_entry_content(&value),
        });
        true
    });
    store_persisted_log_read_cursor(&path, advanced);

    Some(entries)
}

pub(crate) fn persisted_log_dir_for_session_in_home(
    home: &std::path::Path,
    session_id: &str,
) -> Option<std::path::PathBuf> {
    if let Some(log_dir) = find_session_log_dir_in_home(home, session_id) {
        return Some(log_dir);
    }
    crate::external_agent::AgentBackend::ALL
        .iter()
        .map(crate::external_agent::AgentBackend::as_short_str)
        .chain(["gemini"]) // Preserve read access to retired wrappers.
        .find_map(|source| {
            crate::external_wrapper_index::active_wrapper_for(home, source, session_id)
                .map(|record| std::path::PathBuf::from(record.log_path))
        })
}

pub(crate) fn find_session_log_dir_in_home(
    home: &std::path::Path,
    session_id: &str,
) -> Option<std::path::PathBuf> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return None;
    }
    // Derive, don't mirror: this used to be a hand-rolled copy of the
    // session-log lookup (path-form anchor, direct join, then a full store
    // scan interleaving name-prefix checks with per-dir session_meta.json
    // reads). The canonical [`SessionLog::find_session_by_id_in_home`] does
    // the same resolution behind a validated memo and a two-pass scan, so
    // alias-id lookups stop paying a whole-store scan per `get_logs` poll.
    crate::session_log::SessionLog::find_session_by_id_in_home(home, session_id)
}

pub(crate) fn persisted_log_entry_level(value: &serde_json::Value) -> String {
    match value.get("event").and_then(serde_json::Value::as_str) {
        Some("model_response") | Some("reasoning") => "model".to_string(),
        Some("agent_output") | Some("agent_input") => "agent".to_string(),
        Some("error") => "error".to_string(),
        Some("warn") => "warn".to_string(),
        _ => value
            .get("level")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("info")
            .to_string(),
    }
}

pub(crate) fn persisted_log_entry_ts(value: &serde_json::Value) -> String {
    value
        .get("ts")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn persisted_log_entry_content(value: &serde_json::Value) -> String {
    let event = value
        .get("event")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("log");
    if let Some(message) = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .filter(|message| !message.is_empty())
    {
        return message.to_string();
    }
    if let Some(turn) = value.get("turn").and_then(serde_json::Value::as_u64) {
        return format!("{event} (turn {turn})");
    }
    event.to_string()
}

// ---------------------------------------------------------------------------
// MCP Server
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn get_logs_resolves_backend_session_id_through_wrapper_index() {
        let home = tempdir().unwrap();

        let wrapper_session_id = "ec5865e5-a5af-4b8c-81a1-545a3a6f8ba9";
        let backend_session_id = "019ea8b9-0000-7000-8000-000000000001";
        let wrapper_dir = home
            .path()
            .join(".intendant")
            .join("logs")
            .join(wrapper_session_id);
        std::fs::create_dir_all(&wrapper_dir).unwrap();
        std::fs::write(
            wrapper_dir.join("session.jsonl"),
            serde_json::json!({
                "ts": "2026-06-08T12:00:00",
                "event": "info",
                "level": "info",
                "message": "live wrapper follow-up"
            })
            .to_string()
                + "\n",
        )
        .unwrap();
        crate::external_wrapper_index::upsert(
            home.path(),
            "codex",
            backend_session_id,
            wrapper_session_id,
            &wrapper_dir,
            None,
        )
        .unwrap();

        let resolved =
            persisted_log_dir_for_session_in_home(home.path(), backend_session_id).unwrap();
        assert_eq!(resolved, wrapper_dir);
        let entries = read_persisted_log_entries_from_dir(
            &resolved,
            &GetLogsParams {
                session_id: None,
                since_id: None,
                level_filter: None,
                limit: Some(10),
            },
        )
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "live wrapper follow-up");
    }

    fn info_line(message: &str) -> String {
        serde_json::json!({
            "ts": "2026-07-15T12:00:00",
            "event": "info",
            "level": "info",
            "message": message,
        })
        .to_string()
    }

    fn get_logs_params(since_id: Option<u64>, limit: Option<usize>) -> GetLogsParams {
        GetLogsParams {
            session_id: None,
            since_id,
            level_filter: None,
            limit,
        }
    }

    #[test]
    fn cursor_paginated_get_logs_serves_appended_tail_with_stable_ids() {
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("session.jsonl");
        std::fs::write(
            &log_path,
            format!("{}\n{}\n", info_line("a"), info_line("b")),
        )
        .unwrap();

        let first =
            read_persisted_log_entries_from_dir(dir.path(), &get_logs_params(None, None)).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[1].id, 1);

        // Append two more lines; the cursored follow-up (since_id = last id)
        // must serve exactly the appended tail with continuous ids.
        let mut appended = std::fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .unwrap();
        use std::io::Write as _;
        write!(appended, "{}\n{}\n", info_line("c"), info_line("d")).unwrap();
        drop(appended);

        let tail = read_persisted_log_entries_from_dir(
            dir.path(),
            &get_logs_params(Some(first[1].id), None),
        )
        .unwrap();
        assert_eq!(
            tail.iter()
                .map(|entry| (entry.id, entry.content.clone()))
                .collect::<Vec<_>>(),
            vec![(2, "c".to_string()), (3, "d".to_string())]
        );
    }

    #[test]
    fn replaced_log_file_invalidates_the_read_cursor() {
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("session.jsonl");
        std::fs::write(
            &log_path,
            format!("{}\n{}\n", info_line("a"), info_line("b")),
        )
        .unwrap();

        // Seed the cursor with a full pass.
        let seeded =
            read_persisted_log_entries_from_dir(dir.path(), &get_logs_params(None, None)).unwrap();
        assert_eq!(seeded.len(), 2);

        // Replace the file with different content that is LONGER than the
        // stored byte offset but has no line boundary there. Without the
        // boundary validation, a cursored read would seek into the middle
        // of the first line and serve a torn fragment as a phantom new id.
        let long_first = info_line("a much longer replacement first line than before");
        std::fs::write(&log_path, format!("{}\n{}\n", long_first, info_line("z"))).unwrap();
        let cursored = read_persisted_log_entries_from_dir(
            dir.path(),
            &get_logs_params(Some(seeded[1].id), None),
        )
        .unwrap();
        assert!(
            cursored.is_empty(),
            "stale cursor must self-heal to a full scan (ids 0..=1 are all \
             covered by since_id), not serve torn phantom lines: {cursored:?}"
        );

        // And an uncursored pass sees the replacement content under fresh ids.
        let rescanned =
            read_persisted_log_entries_from_dir(dir.path(), &get_logs_params(None, None)).unwrap();
        assert_eq!(rescanned.len(), 2);
        assert_eq!(rescanned[1].content, "z");
    }

    #[test]
    fn unterminated_tail_line_is_served_and_re_read_once_completed() {
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("session.jsonl");
        // Final line lacks its terminator (a partially flushed write).
        std::fs::write(
            &log_path,
            format!("{}\n{}", info_line("done"), info_line("partial")),
        )
        .unwrap();

        let first =
            read_persisted_log_entries_from_dir(dir.path(), &get_logs_params(None, None)).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[1].content, "partial");

        // Terminate the line and append another; the cursored follow-up must
        // re-serve the (now complete) line under its stable id, then the new
        // one.
        let mut appended = std::fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .unwrap();
        use std::io::Write as _;
        write!(appended, "\n{}\n", info_line("next")).unwrap();
        drop(appended);

        let tail = read_persisted_log_entries_from_dir(dir.path(), &get_logs_params(Some(0), None))
            .unwrap();
        assert_eq!(
            tail.iter()
                .map(|entry| (entry.id, entry.content.clone()))
                .collect::<Vec<_>>(),
            vec![(1, "partial".to_string()), (2, "next".to_string())]
        );
    }

    #[test]
    fn same_length_replacement_is_detected_by_the_prefix_identity_window() {
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("session.jsonl");

        // Replacement: four short lines.
        let replacement_lines: Vec<String> = ["r0", "r1", "r2", "r3"]
            .iter()
            .map(|msg| info_line(msg))
            .collect();
        let replacement = replacement_lines.join("\n") + "\n";

        // Original: two lines padded to EXACTLY the replacement's byte
        // length, so metadata length and the newline at the cursor
        // boundary both still match after the swap.
        let first = info_line("orig-0");
        let overhead = info_line("").len();
        let second_message_len = replacement.len() - (first.len() + 1) - 1 - overhead;
        let second = info_line(&"p".repeat(second_message_len));
        let original = format!("{first}\n{second}\n");
        assert_eq!(original.len(), replacement.len());
        std::fs::write(&log_path, &original).unwrap();

        // Seed the cursor with a full pass (2 lines consumed).
        let seeded =
            read_persisted_log_entries_from_dir(dir.path(), &get_logs_params(None, None)).unwrap();
        assert_eq!(seeded.len(), 2);

        // Rotate: same total length, same trailing newline — only the
        // frozen prefix hash can tell the file was replaced. A resumed
        // cursor would report "nothing new"; the heal is a full replay
        // that serves the replacement's lines past since_id.
        std::fs::write(&log_path, &replacement).unwrap();
        let healed = read_persisted_log_entries_from_dir(
            dir.path(),
            &get_logs_params(Some(seeded[1].id), None),
        )
        .unwrap();
        assert_eq!(
            healed
                .iter()
                .map(|entry| (entry.id, entry.content.clone()))
                .collect::<Vec<_>>(),
            vec![(2, "r2".to_string()), (3, "r3".to_string())]
        );
    }

    #[test]
    fn limit_break_keeps_cursor_resumable_from_last_served_id() {
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("session.jsonl");
        let lines: Vec<String> = (0..5).map(|i| info_line(&format!("m{i}"))).collect();
        std::fs::write(&log_path, lines.join("\n") + "\n").unwrap();

        let page1 =
            read_persisted_log_entries_from_dir(dir.path(), &get_logs_params(None, Some(2)))
                .unwrap();
        assert_eq!(
            page1.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            vec![0, 1]
        );
        let page2 = read_persisted_log_entries_from_dir(
            dir.path(),
            &get_logs_params(Some(page1[1].id), Some(2)),
        )
        .unwrap();
        assert_eq!(
            page2.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            vec![2, 3]
        );
        let page3 = read_persisted_log_entries_from_dir(
            dir.path(),
            &get_logs_params(Some(page2[1].id), Some(2)),
        )
        .unwrap();
        assert_eq!(
            page3.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            vec![4]
        );
    }
}
