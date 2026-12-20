//! Small standalone wire/config DTOs (`TranscriptionConfig`, `ForkAnchorSpec`,
//! `RecoveredSessionFacts`).

use crate::project::ClaudeAuthMode;
use crate::types::{SessionCacheVitals, SessionConfigVitals, SessionContextVitals};
use serde::{Deserialize, Serialize};

/// Configuration for transcription, parsed from `[transcription]` in intendant.toml.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptionConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_provider")]
    #[allow(dead_code)]
    pub provider: String,
    #[serde(default = "default_model")]
    pub model: String,
    /// Custom endpoint URL (for self-hosted whisper.cpp, etc.).
    /// Defaults to OpenAI's API.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Optional language hint (ISO-639-1). Auto-detect if omitted.
    #[serde(default)]
    pub language: Option<String>,
    /// Audio buffer duration in seconds before sending to API.
    #[serde(default = "default_buffer_secs")]
    #[allow(dead_code)]
    pub buffer_secs: f32,
}

fn default_provider() -> String {
    "openai".to_string()
}
fn default_model() -> String {
    "whisper-1".to_string()
}
fn default_buffer_secs() -> f32 {
    3.0
}

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            // Off by default (matches the module contract and the serde
            // field default): transcribing user audio costs API spend and
            // has privacy weight, so it requires explicit opt-in.
            enabled: false,
            provider: default_provider(),
            model: default_model(),
            endpoint: None,
            language: None,
            buffer_secs: default_buffer_secs(),
        }
    }
}

/// The wire form of a chosen fork point, carried by
/// `ControlMsg::ForkSessionAtAnchor`. Field usage mirrors `ForkPoint`:
/// Codex anchors use `item_id`/`position` or `turn`, Kimi uses `turn`,
/// native uses `seq`, and Claude Code uses `message_uuid`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkAnchorSpec {
    /// Fork-point kind from the catalog (`turn-boundary`, `item-anchor`,
    /// `round`, `head`, `message`, `branch-tip`).
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_uuid: Option<String>,
}

impl ForkAnchorSpec {
    /// One-line summary for result events and logs.
    pub fn summary(&self) -> String {
        let mut parts = vec![self.kind.clone()];
        if let Some(turn) = self.turn {
            parts.push(format!("turn {turn}"));
        }
        if let Some(seq) = self.seq {
            parts.push(format!("seq {seq}"));
        }
        if let Some(item_id) = &self.item_id {
            let position = self.position.as_deref().unwrap_or("after");
            parts.push(format!("{position} {item_id}"));
        }
        if let Some(uuid) = &self.message_uuid {
            parts.push(format!("through {uuid}"));
        }
        parts.join(", ")
    }
}

/// One session's disk-recovered vitals facts, pre-merged across the two
/// disk layers (recorded launch config over transcript snapshot) with
/// every provenance stamp already baked in. Carried by
/// `AppEvent::SessionRecoveredFacts`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecoveredSessionFacts {
    /// Canonical backend source when known — the
    /// membership key that lets a restored session inherit the account's
    /// persisted rate-limit windows.
    pub source: Option<String>,
    /// Persisted Claude billing choice, used only until a live process
    /// announces its actual authority. Legacy Claude records default to
    /// subscription; API-key sessions never inherit subscription quotas.
    pub claude_auth_mode: Option<ClaudeAuthMode>,
    /// Config-section facts; absent fields claim nothing. Recovered
    /// stamps ride the fields themselves.
    pub config: SessionConfigVitals,
    /// Prompt-cache receipt recovered from the transcript's last usage
    /// record (`recovered_at_epoch` set; `last_activity_epoch` is the
    /// record's own time, so the client-side TTL countdown reads
    /// honestly stale).
    pub cache: Option<SessionCacheVitals>,
    /// Context footprint recovered from the transcript's last usage
    /// record (`recovered_at_epoch` set).
    pub context: Option<SessionContextVitals>,
}

impl RecoveredSessionFacts {
    /// Nothing to state: the hydrator skips the emission entirely.
    pub fn is_empty(&self) -> bool {
        self.source.is_none()
            && self.claude_auth_mode.is_none()
            && self.config == SessionConfigVitals::default()
            && self.cache.is_none()
            && self.context.is_none()
    }
}
