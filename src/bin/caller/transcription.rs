//! Audio transcription via Whisper API (or compatible endpoints).
//!
//! Off by default — enabled via `[transcription] enabled = true` in intendant.toml.
//! Audio is buffered in ~3s chunks by the web gateway, wrapped in WAV, and sent here.

use crate::error::CallerError;
use crate::provider::mask_api_keys;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// A single transcription result.
#[derive(Debug, Clone)]
pub struct TranscriptSegment {
    pub text: String,
    #[allow(dead_code)]
    pub language: Option<String>,
    #[allow(dead_code)]
    pub duration_secs: f32,
}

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

/// Trait for audio transcription backends.
#[async_trait]
pub trait Transcriber: Send + Sync {
    async fn transcribe(&self, audio_wav: &[u8]) -> Result<TranscriptSegment, CallerError>;
}

/// OpenAI Whisper API transcriber.
pub struct WhisperTranscriber {
    client: reqwest::Client,
    api_key: String,
    endpoint: String,
    model: String,
    language: Option<String>,
}

impl WhisperTranscriber {
    pub fn new(config: &TranscriptionConfig) -> Result<Self, CallerError> {
        // Enforce the opt-in at the boundary: transcription ships user audio
        // to an API, so a disabled config must never yield a working
        // transcriber, no matter which surface asks.
        if !config.enabled {
            return Err(CallerError::Config(
                "transcription is disabled — enable it with [transcription] enabled = true in intendant.toml".to_string(),
            ));
        }
        let api_key =
            crate::credential_leases::provider_api_key("OPENAI_API_KEY").ok_or_else(|| {
                CallerError::Config(
                    "OPENAI_API_KEY not set (required for Whisper transcription)".to_string(),
                )
            })?;
        let endpoint = config
            .endpoint
            .clone()
            .unwrap_or_else(|| "https://api.openai.com/v1/audio/transcriptions".to_string());
        Ok(Self {
            client: reqwest::Client::new(),
            api_key,
            endpoint,
            model: config.model.clone(),
            language: config.language.clone(),
        })
    }
}

#[derive(Deserialize)]
struct WhisperResponse {
    text: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    duration: Option<f32>,
}

#[async_trait]
impl Transcriber for WhisperTranscriber {
    async fn transcribe(&self, audio_wav: &[u8]) -> Result<TranscriptSegment, CallerError> {
        if std::env::var("RUST_LOG").is_ok() {
            eprintln!(
                "transcription: POST {} (model={}, audio_size={})",
                self.endpoint,
                self.model,
                audio_wav.len()
            );
        }

        let file_part = reqwest::multipart::Part::bytes(audio_wav.to_vec())
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|e| CallerError::Provider(format!("multipart error: {}", e)))?;

        let mut form = reqwest::multipart::Form::new()
            .text("model", self.model.clone())
            .text("response_format", "verbose_json")
            .part("file", file_part);

        if let Some(ref lang) = self.language {
            form = form.text("language", lang.clone());
        }

        let resp = self
            .client
            .post(&self.endpoint)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .multipart(form)
            .send()
            .await
            .map_err(CallerError::http)?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(CallerError::Provider(format!(
                "Whisper API HTTP {}: {}",
                status,
                mask_api_keys(&body)
            )));
        }

        let wr: WhisperResponse = resp.json().await.map_err(CallerError::http)?;
        if std::env::var("RUST_LOG").is_ok() {
            eprintln!(
                "transcription: text={:?} language={:?} duration={:?}",
                wr.text, wr.language, wr.duration
            );
        }

        Ok(TranscriptSegment {
            text: wr.text,
            language: wr.language,
            duration_secs: wr.duration.unwrap_or(0.0),
        })
    }
}

/// Encode raw PCM16 samples into a WAV byte buffer.
///
/// Writes a standard 44-byte RIFF/WAV header followed by the raw PCM data.
pub fn encode_wav(pcm16: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = pcm16.len() as u32;
    let bits_per_sample: u16 = 16;
    let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
    let block_align = channels * (bits_per_sample / 8);
    let file_size = 36 + data_len; // total - 8 bytes for RIFF header

    let mut buf = Vec::with_capacity(44 + pcm16.len());
    // RIFF header
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&file_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    // fmt chunk
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes()); // chunk size
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    // data chunk
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(pcm16);
    buf
}
