use serde::{Deserialize, Serialize};

/// Configuration for the presence layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    // --- Text mode (TUI / MCP) ---
    /// Provider name for text mode (e.g. "gemini", "anthropic", "openai").
    /// Default: auto-detect (prefers gemini when GEMINI_API_KEY is set).
    #[serde(default)]
    pub provider: Option<String>,
    /// Model for text mode. Default: "gemini-3-flash-preview".
    #[serde(default)]
    pub model: Option<String>,
    /// Context window size for the text-mode presence conversation.
    #[serde(default = "default_context_window")]
    pub context_window: u64,

    // --- Live mode (browser-side voice/realtime) ---
    /// Provider for the browser-side live model (e.g. "gemini", "openai").
    #[serde(default)]
    pub live_provider: Option<String>,
    /// Model name for live mode.
    #[serde(default)]
    pub live_model: Option<String>,
    /// Context window for the live model.
    #[serde(default = "default_live_context_window")]
    pub live_context_window: u64,

    /// ChatGPT-subscription voice lane pins (`[presence.voice]`).
    #[serde(default)]
    pub voice: crate::voice::PresenceVoiceConfig,
}

fn default_true() -> bool {
    true
}

fn default_context_window() -> u64 {
    1_048_576
}

fn default_live_context_window() -> u64 {
    32_768
}

/// Default text presence model.
pub const DEFAULT_TEXT_MODEL: &str = "gemini-3-flash-preview";
/// Preferred text presence model (Gemini 3 Flash, when available).
#[allow(dead_code)]
pub const PREFERRED_TEXT_MODEL: &str = "gemini-3-flash-preview";
/// Default text presence provider.
#[allow(dead_code)]
pub const DEFAULT_TEXT_PROVIDER: &str = "gemini";

impl Default for PresenceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: None,
            model: None,
            context_window: default_context_window(),
            live_provider: None,
            live_model: None,
            live_context_window: default_live_context_window(),
            voice: crate::voice::PresenceVoiceConfig::default(),
        }
    }
}

/// A structured task submission from presence to the agent loop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskEnvelope {
    pub task: String,
    #[serde(default)]
    pub force_direct: bool,
    #[serde(default)]
    pub context_hints: Vec<String>,
    /// Frame IDs the user was looking at when they issued this task.
    /// Used to give the CU agent temporal context about what the user was referring to.
    #[serde(default)]
    pub reference_frame_ids: Vec<String>,
    /// Explicit display target for CU actions. When set, the CU pipeline
    /// targets this display instead of auto-resolving from env.
    /// Use "user_session" for the user's real display, or ":99" etc. for virtual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_target: Option<String>,
    /// Frame IDs explicitly attached by the user via the dashboard's "Attach"
    /// buttons. Resolved against the frame registry and prepended to the first
    /// user message of the resulting agent conversation.
    ///
    /// Distinct from `reference_frame_ids` (which routes to the CU runner) and
    /// `context_hints` (which are `frames:`-prefixed strings used by presence).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_frame_ids: Vec<String>,
    /// Optional dashboard steer correlation id. Present when a mid-turn steer
    /// had attachments and was forced through the next-turn task path so the
    /// frontend can retire its queued steer row after delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_id: Option<String>,
}

/// Filtered events pushed to the presence layer from the agent loop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PresenceEvent {
    PhaseChanged {
        phase: String,
    },
    TaskComplete {
        reason: String,
        #[serde(default)]
        summary: Option<String>,
    },
    ApprovalNeeded {
        id: u64,
        preview: String,
        category: String,
    },
    ApprovalResolved {
        id: u64,
        action: String,
    },
    /// The voice lane's backing model was rerouted mid-call by the
    /// provider (`model/rerouted`). Named so acceptance of the
    /// account-default backing lane rests on reroutes being visible,
    /// not inferred (Stage A binding refinement 2).
    VoiceModelRerouted {
        from_model: String,
        to_model: String,
        #[serde(default)]
        reason: Option<String>,
    },
    HumanQuestion {
        question: String,
    },
    BudgetWarning {
        pct: f64,
        remaining: u64,
    },
    RoundComplete {
        round: usize,
        turns_in_round: usize,
    },
    Error {
        message: String,
    },
    /// A display became available.
    DisplayReady {
        display_id: u32,
        width: u32,
        height: u32,
        is_user_session: bool,
    },
    /// User granted agent access to their session display.
    UserDisplayGranted,
    /// User revoked agent access to their session display.
    UserDisplayRevoked,
}

/// Token usage snapshot from the presence layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceUsage {
    pub total_tokens: u64,
    pub context_window: u64,
    pub usage_pct: f64,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
}

/// Queryable snapshot of the agent's current state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentStateSnapshot {
    pub phase: String,
    pub turn: usize,
    pub budget_pct: f64,
    pub last_output_summary: String,
    pub last_command_preview: String,
    pub active_workers: Vec<String>,
    /// Pending approval details (set when phase is "waiting_approval").
    /// Cleared when the approval is resolved (agent starts running).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<PendingApprovalSnapshot>,
    /// Pending structured user question (set when phase is
    /// "waiting_human" because of a `user_question` prompt). Cleared when
    /// answered/dismissed. Lets a late-joining browser re-render the
    /// question panel — questions routinely outlive page loads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_question: Option<PendingQuestionSnapshot>,
    /// Full result text from the last completed task (available via `query_detail` scope `task_result`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_task_result: Option<String>,
    /// Available displays for CU targeting.
    /// Each entry is a human-readable string like ":99 (1024x768, virtual)" or
    /// "user_session (1920x1080, granted)".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_displays: Vec<String>,
}

/// Serializable snapshot of a pending approval for the live model bootstrap.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApprovalSnapshot {
    pub id: u64,
    pub command_preview: String,
    pub category: String,
}

/// Serializable snapshot of a pending structured user question.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingQuestionSnapshot {
    pub id: u64,
    /// Raw `UserQuestion[]` JSON exactly as sent on the `user_question`
    /// event ({question, header, options: [{label, description}],
    /// multi_select}).
    pub questions: serde_json::Value,
}

impl AgentStateSnapshot {
    /// Update state from a server-sent event (OutboundEvent JSON).
    /// Returns an optional `PresenceEvent` if this event is worth narrating.
    pub fn update_from_server_event(&mut self, event: &serde_json::Value) -> Option<PresenceEvent> {
        let event_type = event.get("event")?.as_str()?;
        match event_type {
            "turn_started" => {
                if let Some(t) = event["turn"].as_u64() {
                    self.turn = t as usize;
                }
                if let Some(b) = event["budget_pct"].as_f64() {
                    self.budget_pct = b;
                }
                self.phase = "thinking".to_string();
                Some(PresenceEvent::PhaseChanged {
                    phase: "thinking".to_string(),
                })
            }
            "status" => {
                if let Some(p) = event["phase"].as_str() {
                    self.phase = p.to_string();
                    Some(PresenceEvent::PhaseChanged {
                        phase: p.to_string(),
                    })
                } else {
                    None
                }
            }
            "agent_output" => {
                let stdout = event["stdout"].as_str().unwrap_or("");
                self.last_output_summary = crate::truncate(stdout, 500);
                None // agent_output is not narrated by default
            }
            "approval_required" => {
                let id = event["id"].as_u64().unwrap_or(0);
                let command = event["command"].as_str().unwrap_or("").to_string();
                let category = event["category"].as_str().unwrap_or("").to_string();
                self.phase = "waiting_approval".to_string();
                self.pending_approval = Some(PendingApprovalSnapshot {
                    id,
                    command_preview: command.clone(),
                    category: category.clone(),
                });
                Some(PresenceEvent::ApprovalNeeded {
                    id,
                    preview: command,
                    category,
                })
            }
            "agent_started" => {
                let preview = event["commands_preview"].as_str().unwrap_or("").to_string();
                self.on_agent_started(&preview);
                Some(PresenceEvent::PhaseChanged {
                    phase: "running_agent".to_string(),
                })
            }
            "approval_resolved" => {
                let id = event["id"].as_u64().unwrap_or(0);
                let action = event["action"].as_str().unwrap_or("").to_string();
                self.pending_approval = None;
                if action == "deny" {
                    self.phase = "done".to_string();
                } else {
                    self.phase = "running_agent".to_string();
                }
                Some(PresenceEvent::ApprovalResolved { id, action })
            }
            "ask_human" => {
                let question = event["question"].as_str().unwrap_or("").to_string();
                self.phase = "waiting_human".to_string();
                Some(PresenceEvent::HumanQuestion { question })
            }
            "user_question" => {
                // Structured question (options ride the payload); narrate the
                // first question with its option labels so voice presence can
                // read the choices out.
                let questions = event["questions"].as_array();
                let first = questions.and_then(|qs| qs.first());
                let mut question = first
                    .and_then(|q| q["question"].as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(options) = first.and_then(|q| q["options"].as_array()) {
                    let labels: Vec<&str> =
                        options.iter().filter_map(|o| o["label"].as_str()).collect();
                    if !labels.is_empty() {
                        question.push_str(&format!(" ({})", labels.join(" / ")));
                    }
                }
                let extra = questions.map(|qs| qs.len().saturating_sub(1)).unwrap_or(0);
                if extra > 0 {
                    question.push_str(&format!(" [+{} more]", extra));
                }
                self.phase = "waiting_human".to_string();
                Some(PresenceEvent::HumanQuestion { question })
            }
            "task_complete" => {
                let reason = event["reason"].as_str().unwrap_or("done").to_string();
                let summary = event["summary"].as_str().map(|s| s.to_string());
                self.phase = "idle".to_string();
                self.pending_approval = None;
                self.last_task_result = Some("(available via query_detail)".to_string());
                Some(PresenceEvent::TaskComplete { reason, summary })
            }
            "round_complete" => {
                self.phase = "idle".to_string();
                self.pending_approval = None;
                let round = event["round"].as_u64().unwrap_or(0) as usize;
                let turns = event["turns_in_round"].as_u64().unwrap_or(0) as usize;
                Some(PresenceEvent::RoundComplete {
                    round,
                    turns_in_round: turns,
                })
            }
            "error" => {
                let message = event["message"]
                    .as_str()
                    .unwrap_or("unknown error")
                    .to_string();
                Some(PresenceEvent::Error { message })
            }
            _ => None,
        }
    }

    /// Update state when agent starts running (clears pending approval).
    pub fn on_agent_started(&mut self, commands_preview: &str) {
        self.phase = "running_agent".to_string();
        self.last_command_preview = commands_preview.to_string();
        self.pending_approval = None;
    }
}

/// Minimum interval between phase-change narrations (in milliseconds).
/// Phase events arriving faster than this are skipped.
pub const NARRATION_DEBOUNCE_MS: u64 = 500;

/// Presence turn offset to avoid collisions with agent turns in TUI collapse logic.
pub const PRESENCE_TURN_OFFSET: usize = 100_000;

// ── Video / frame types ──

/// A unique frame identifier, assigned client-side.
/// Format: `{stream_prefix}-f{monotonic_counter}`, e.g. `cam0-f00047`.
pub type FrameId = String;

/// Metadata for a single captured frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameMeta {
    /// Unique frame identifier.
    pub frame_id: FrameId,
    /// Source stream (e.g. "cam0", "display:99").
    pub stream: String,
    /// UTC timestamp when the frame was captured.
    pub timestamp: String,
    /// Whether this frame was sent to the live model.
    pub sent_to_live: bool,
    /// Resolution of the live-res version sent to the model (e.g. "768x768").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_resolution: Option<String>,
    /// Resolution of the HQ version stored server-side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hq_resolution: Option<String>,
    /// User-provided note (annotation description, clip note, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Summary of active video streams for the presence model.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideoState {
    /// Currently active video streams.
    pub active_streams: Vec<String>,
    /// Most recent frame ID across all streams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_frame_id: Option<FrameId>,
    /// Total frames captured this session.
    pub total_frames: u64,
}

// ── Presence session protocol types ──

/// Browser → server: initiate presence handshake.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceConnect {
    /// If reconnecting, the session ID from a previous `PresenceWelcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_session_id: Option<String>,
    /// Last event sequence number the client has seen (for replay).
    #[serde(default)]
    pub last_event_seq: u64,
}

/// Server → browser: welcome response with state + replay window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceWelcome {
    pub session_id: String,
    pub state: AgentStateSnapshot,
    pub events: Vec<SequencedPresenceEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checkpoint_summary: Option<String>,
    pub current_seq: u64,
}

/// A `PresenceEvent` with a monotonic sequence number.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SequencedPresenceEvent {
    pub seq: u64,
    pub event: PresenceEvent,
}

/// Browser → server: voice transcript log entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceLog {
    pub text: String,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_context: Option<String>,
}

/// Browser → server: context checkpoint from presence model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceCheckpoint {
    pub summary: String,
    pub last_event_seq: u64,
}

/// Server → browser: acknowledgement of a checkpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceCheckpointAck {
    pub seq: u64,
}

/// Bounded ring buffer of sequenced presence events for replay on reconnect.
#[derive(Debug, Clone)]
pub struct PresenceEventWindow {
    events: Vec<SequencedPresenceEvent>,
    capacity: usize,
    next_seq: u64,
}

impl PresenceEventWindow {
    /// Create a new event window with the given capacity (default 200).
    pub fn new(capacity: usize) -> Self {
        Self {
            events: Vec::with_capacity(capacity),
            capacity,
            next_seq: 1,
        }
    }

    /// Push a new event, assigning the next sequence number. Returns the assigned seq.
    pub fn push(&mut self, event: PresenceEvent) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events.push(SequencedPresenceEvent { seq, event });
        // Trim from the front if over capacity
        if self.events.len() > self.capacity {
            let excess = self.events.len() - self.capacity;
            self.events.drain(..excess);
        }
        seq
    }

    /// Return all events with seq > `since_seq`.
    pub fn since(&self, since_seq: u64) -> Vec<SequencedPresenceEvent> {
        self.events
            .iter()
            .filter(|e| e.seq > since_seq)
            .cloned()
            .collect()
    }

    /// The current (latest assigned) sequence number, or 0 if no events pushed.
    pub fn current_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    /// Clear all events and reset the sequence counter.
    pub fn clear(&mut self) {
        self.events.clear();
        self.next_seq = 1;
    }
}

impl Default for PresenceEventWindow {
    fn default() -> Self {
        Self::new(200)
    }
}
