use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Provider for the live audio model connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveAudioProvider {
    Gemini,
    OpenAI,
}

/// What the parent agent provides to spawn a live audio session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveAudioSpec {
    pub id: String,
    pub provider: LiveAudioProvider,
    #[serde(default)]
    pub model: Option<String>,
    pub playbook: String,
    pub response_schema: ResponseSchema,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Optional text sent to the model after setup completes, before audio
    /// bridging begins. Use this to prompt the model when the other party is
    /// already on the line (e.g. "The call has connected, introduce yourself.").
    /// When None, the model waits for audio input from the other party.
    #[serde(default)]
    pub initial_message: Option<String>,
}

fn default_timeout() -> u64 {
    300
}

/// Constrained response schema that the live model must produce.
///
/// The parent defines this schema and the live model's output is validated
/// against it programmatically. String fields support constraints (max length,
/// enum values) and a "tainted" marker for fields that may contain injected text.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResponseSchema {
    pub fields: Vec<FieldSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldSpec {
    pub name: String,
    pub field_type: FieldType,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum FieldType {
    String {
        #[serde(default)]
        max_length: Option<usize>,
        #[serde(default)]
        allowed_values: Option<Vec<String>>,
        /// When true, the parent must treat this field's content as opaque data
        /// that may contain injected text. It will not be interpreted as instructions.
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
        element_type: Box<FieldType>,
        #[serde(default)]
        max_items: Option<usize>,
    },
}

/// Result returned from a completed live audio session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveAudioResult {
    pub id: String,
    pub status: LiveAudioStatus,
    pub response_data: Option<serde_json::Value>,
    pub quarantine_ids: Vec<String>,
    pub transcript_path: PathBuf,
    pub duration_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum LiveAudioStatus {
    Completed,
    TimedOut,
    Disconnected,
    SchemaError(String),
    Failed(String),
}

/// Progress update from a running live audio session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct LiveAudioProgress {
    pub id: String,
    pub state: LiveAudioState,
    pub elapsed_secs: f64,
    pub transcript_preview: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub enum LiveAudioState {
    Connecting,
    SetupComplete,
    Speaking,
    Listening,
    Finished,
}

/// A quarantined payload reference. The actual content is stored on disk only;
/// this struct intentionally does NOT contain the content itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantinePayload {
    pub payload_id: String,
    pub timestamp: String,
    pub live_audio_id: String,
    pub content_type: String,
    pub summary: String,
}
