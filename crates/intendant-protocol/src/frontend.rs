//! Serializable state snapshots shared by the frontends.
//!
//! The cross-frontend vocabulary is [`ControlMsg`](crate::event::ControlMsg) and
//! [`AppEvent`](crate::event::AppEvent). The web dashboard, MCP server, and
//! control socket all meet on that EventBus surface; the snapshot types here
//! (status, usage, logs, pending approval/input, and the `StateResult`
//! envelope) are how that state serializes onto those surfaces.

use crate::types::LogLevel;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Snapshots
// ---------------------------------------------------------------------------

/// A snapshot of the current status bar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub session_id: String,
    pub task: String,
    pub provider: String,
    pub model: String,
    pub turn: usize,
    pub budget_pct: f64,
    pub phase: String,
    pub autonomy: String,
    pub verbosity: String,
    pub session_tokens: u64,
    #[serde(default)]
    pub round: usize,
}

/// Token usage snapshot for a single model.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelUsageSnapshot {
    pub provider: String,
    pub model: String,
    pub tokens_used: u64,
    /// Effective context window used for density/soft-limit pressure.
    pub context_window: u64,
    /// Raw model/backend context window. This is the hard request limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_context_window: Option<u64>,
    pub usage_pct: f64,
    /// Cumulative prompt (input) tokens across the session.
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Cumulative completion (output) tokens across the session.
    #[serde(default)]
    pub completion_tokens: u64,
    /// Cumulative cached tokens (subset of prompt_tokens, cheaper pricing).
    #[serde(default)]
    pub cached_tokens: u64,
    /// Cumulative cache-write tokens (subset of prompt_tokens, charged at
    /// the provider's cache-write rate). GPT-5.6+ and Anthropic expose this
    /// separately from cache reads.
    #[serde(default)]
    pub cache_creation_tokens: u64,
    /// Latest request's prompt-cache sample (reads / writes / uncached
    /// input) — feeds the cache-vitals hit receipt. All-zero when the
    /// backend reports no per-request split.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub last_cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub last_cache_creation_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub last_uncached_input_tokens: u64,
    /// Prompt-cache TTL implied by the latest cache write, seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_seconds: Option<u32>,
    /// Latest known provider rate-limit windows (subscription 5h/7d,
    /// per-minute API windows) — feeds the vitals limit gauges. Empty when
    /// the backend has reported none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<crate::types::SessionLimitWindow>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Combined usage snapshot for all models.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub main: ModelUsageSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence: Option<ModelUsageSnapshot>,
}

/// A single log entry in serializable form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntrySnapshot {
    pub id: u64,
    pub ts: String,
    pub level: String,
    pub content: String,
}

/// A pending approval in serializable form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalSnapshot {
    pub id: u64,
    pub command_preview: String,
    pub category: String,
}

/// A pending human question in serializable form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HumanQuestionSnapshot {
    pub question: String,
}

/// Result of a state query.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateResult {
    Status(StatusSnapshot),
    Usage(UsageSnapshot),
    Logs {
        entries: Vec<LogEntrySnapshot>,
    },
    PendingApproval {
        approval: Option<ApprovalSnapshot>,
    },
    PendingInput {
        question: Option<HumanQuestionSnapshot>,
    },
}

/// Convert a LogLevel to its string representation for snapshots.
pub fn log_level_to_str(level: &LogLevel) -> &'static str {
    match level {
        LogLevel::Info => "info",
        LogLevel::Model => "model",
        LogLevel::Agent => "agent",
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::SubAgent => "subagent",
        LogLevel::Detail => "detail",
        LogLevel::Debug => "debug",
    }
}
