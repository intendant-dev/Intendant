use crate::conversation::Message;
use crate::error::CallerError;
use crate::tools::ToolDefinition;
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::env;
use std::time::Duration;

mod openai;
pub(crate) use openai::*;
mod anthropic;
pub(crate) use anthropic::*;
mod gemini;
pub(crate) use gemini::*;
pub(crate) mod streaming;

/// HTTP client timeout for API requests (120 seconds).
const API_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum number of retries for rate-limited or server-error responses.
const MAX_RETRIES: u32 = 5;

fn api_client() -> Client {
    Client::builder()
        .timeout(API_TIMEOUT)
        .build()
        .unwrap_or_else(|_| Client::new())
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn backoff_delay(attempt: u32) -> Duration {
    let base_ms = 1000u64 * 2u64.saturating_pow(attempt);
    // Add simple jitter: up to 500ms
    let jitter_ms = (attempt as u64 * 137) % 500;
    Duration::from_millis(base_ms + jitter_ms)
}

async fn send_with_retry(
    _client: &Client,
    build_request: impl Fn() -> reqwest::RequestBuilder,
    max_retries: u32,
) -> Result<reqwest::Response, CallerError> {
    let mut last_err: Option<CallerError> = None;
    for attempt in 0..=max_retries {
        match build_request().send().await {
            Ok(response) => {
                if response.status().is_success() || !is_retryable_status(response.status()) {
                    return Ok(response);
                }
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                last_err = Some(CallerError::Provider(format!(
                    "{}: {}",
                    status,
                    mask_api_keys(&body)
                )));
            }
            // Transport-level failure before a response arrived (connection
            // reset, refused, DNS): as retryable as a 5xx — nothing was
            // consumed. Timeouts are excluded: each attempt already waited
            // the full request timeout, so backoff-retrying them multiplies
            // a hung endpoint into `timeout × (retries+1)` of wall clock.
            Err(e) if !e.is_timeout() => last_err = Some(CallerError::http(e)),
            Err(e) => return Err(CallerError::http(e)),
        }
        if attempt < max_retries {
            tokio::time::sleep(backoff_delay(attempt)).await;
        }
    }
    Err(last_err
        .unwrap_or_else(|| CallerError::Provider("request failed after retries".to_string())))
}

// SSE mechanics — chunk→event framing, the stream driver, and the
// per-provider fold seam — live in [`streaming`]. The line-buffer and
// `parse_sse_line` helpers the three provider loops used to share were
// superseded by `streaming::SseFramer` (which also fixes the multi-line
// `data:` joining those helpers documented but never implemented).

/// Streaming timeout for SSE connections (10 minutes).
const STREAM_TIMEOUT: Duration = Duration::from_secs(600);

// TokenUsage is hoisted to intendant-core (its consumers span the event
// vocabulary and session layers); re-exported at the old mount point.
pub use intendant_core::usage::TokenUsage;

/// Parse Anthropic's per-minute rate-limit headers into vitals windows.
/// `-reset` is RFC 3339; a missing or unparsable header degrades to a
/// gauge without a countdown.
fn anthropic_rate_limit_windows_from_headers(
    headers: &reqwest::header::HeaderMap,
) -> Vec<crate::types::SessionLimitWindow> {
    let read = |name: String| headers.get(name).and_then(|v| v.to_str().ok());
    let mut windows = Vec::new();
    for (label, prefix) in [
        ("req/min", "anthropic-ratelimit-requests"),
        ("tok/min", "anthropic-ratelimit-tokens"),
    ] {
        let limit = read(format!("{prefix}-limit")).and_then(|s| s.parse::<f64>().ok());
        let remaining = read(format!("{prefix}-remaining")).and_then(|s| s.parse::<f64>().ok());
        let (Some(limit), Some(remaining)) = (limit, remaining) else {
            continue;
        };
        if limit <= 0.0 {
            continue;
        }
        let used_pct = (((limit - remaining) / limit) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        let resets_at_epoch = read(format!("{prefix}-reset"))
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp().max(0) as u64);
        windows.push(crate::types::SessionLimitWindow {
            label: label.to_string(),
            used_pct: Some(used_pct),
            resets_at_epoch,
            status: None,
            observed_at_epoch: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            ),
            // The wire carries no account identity; the vitals hub stamps
            // the reporting session's credential era at the fold (and
            // prior-ness only on the per-session mirror).
            account: None,
            account_prior: false,
        });
    }
    windows
}

/// A tool call returned by the model.
#[derive(Debug, Clone)]
pub struct ToolCall {
    /// Provider item identity when the provider exposes one.
    pub id: String,
    /// Local correlation key used to pair calls with tool results.
    /// For some providers this is distinct from `id`; for others it equals
    /// the provider item identity or a synthetic local id.
    pub call_id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct ChatResponse {
    pub content: String,
    pub usage: TokenUsage,
    pub reasoning_summary: Option<String>,
    pub reasoning_content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// Native computer-use tool calls (parsed from provider-specific format).
    pub cu_calls: Vec<super::computer_use::CuToolCall>,
    /// Opaque provider transcript items that must be echoed back verbatim in
    /// subsequent requests. Currently used for OpenAI Responses output items
    /// and Gemini raw parts carrying `thoughtSignature`.
    pub raw_output: Option<Vec<serde_json::Value>>,
}

/// How a provider instance authenticates its requests: a fixed key
/// captured at construction, the per-request marker that re-resolves the
/// lease/env chain on every request, or the client-egress marker — a
/// registered browser relay holds the credential, the daemon ships
/// auth-less requests to it, and the browser attaches the key
/// (credential custody, rollout step 5). `From<String>` keeps every
/// existing key-shaped construction site source-compatible.
#[derive(Debug, Clone)]
pub enum ProviderAuth {
    Key(String),
    /// Re-resolved through `credential_leases::provider_api_key` at every
    /// request boundary, with the session project's `.env` overlay as the
    /// last layer — so lease revocation, expiry, re-grant, and dashboard
    /// key saves take effect at the next request instead of session end.
    PerRequest {
        env_name: &'static str,
        project_key: Option<String>,
    },
    ClientEgress {
        kind: &'static str,
    },
}

impl From<String> for ProviderAuth {
    fn from(api_key: String) -> Self {
        ProviderAuth::Key(api_key)
    }
}

impl ProviderAuth {
    /// The credential for the request being built *now*. `Key` is a fixed
    /// capture; `PerRequest` re-resolves so a revoked or expired lease
    /// stops fueling at the next request boundary, failing closed with a
    /// named error when nothing replaces it. The egress marker carries no
    /// daemon-side key by design — callers route it before asking.
    pub(crate) fn request_key(&self) -> Result<std::borrow::Cow<'_, str>, CallerError> {
        match self {
            ProviderAuth::Key(key) => Ok(std::borrow::Cow::Borrowed(key.as_str())),
            ProviderAuth::PerRequest {
                env_name,
                project_key,
            } => {
                if let Some(key) = crate::credential_leases::provider_api_key(env_name) {
                    return Ok(std::borrow::Cow::Owned(key));
                }
                if let Some(key) = project_key {
                    return Ok(std::borrow::Cow::Borrowed(key.as_str()));
                }
                let note = crate::credential_leases::expired_lease_note()
                    .map(|note| format!(" — {note}"))
                    .unwrap_or_default();
                Err(CallerError::Config(format!(
                    "{env_name} went dry mid-session: no credential lease, environment \
                     key, custody entry, or project key currently serves it{note}"
                )))
            }
            ProviderAuth::ClientEgress { kind } => Err(CallerError::Config(format!(
                "client-egress auth for {kind} carries no daemon-side key; \
                 this request path requires a direct credential"
            ))),
        }
    }
}

/// The credential a selector binds for a provider: available iff the
/// lease/env chain (or the project overlay) serves a key right now, but
/// bound as `PerRequest` so every request re-resolves. Precedence matches
/// the pre-per-request selectors: key sources first (lease shadows env,
/// as everywhere), else the egress marker when a browser relay is
/// attached, else the project overlay alone.
fn provider_auth_with_project(
    env_name: &'static str,
    egress_kind: Option<&'static str>,
    project_keys: &ProjectEnvKeys,
) -> Option<ProviderAuth> {
    let project_key = project_keys.get(env_name);
    // Availability only — the keystore is not consulted at selection
    // time; `PerRequest` unseals when a request actually goes out.
    if crate::credential_leases::provider_key_available(env_name) {
        return Some(ProviderAuth::PerRequest {
            env_name,
            project_key,
        });
    }
    if let Some(kind) = egress_kind {
        if crate::credential_egress::available(kind) {
            return Some(ProviderAuth::ClientEgress { kind });
        }
    }
    project_key.map(|key| ProviderAuth::PerRequest {
        env_name,
        project_key: Some(key),
    })
}

/// [`provider_auth_with_project`] for the selectors that carry no session
/// project overlay.
fn provider_auth_for(env_name: &'static str, egress_kind: &'static str) -> Option<ProviderAuth> {
    provider_auth_with_project(env_name, Some(egress_kind), &ProjectEnvKeys::none())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenAIAuthMode {
    Auto,
    ApiKey,
    ChatGpt,
}

impl OpenAIAuthMode {
    fn from_env() -> Result<Self, CallerError> {
        let raw = env::var("OPENAI_AUTH_MODE").ok();
        Self::parse(raw.as_deref())
    }

    fn parse(raw: Option<&str>) -> Result<Self, CallerError> {
        let normalized = raw.map(|value| value.trim().to_ascii_lowercase());
        match normalized.as_deref() {
            None | Some("") | Some("auto") => Ok(Self::Auto),
            Some("api-key") | Some("api_key") | Some("apikey") => Ok(Self::ApiKey),
            Some("chatgpt") | Some("oauth") => Ok(Self::ChatGpt),
            Some(other) => Err(CallerError::Config(format!(
                "Unknown OPENAI_AUTH_MODE value: '{other}'. Expected 'auto', 'api-key', or 'chatgpt'."
            ))),
        }
    }
}

/// Resolve the OpenAI transport independently from the provider identity.
/// Auto preserves the historical billing choice when a key exists, then
/// falls back to Intendant-owned ChatGPT OAuth. An explicit mode never falls
/// across to the other billing authority.
fn openai_auth_with_project(
    project_keys: &ProjectEnvKeys,
) -> Result<Option<OpenAIAuth>, CallerError> {
    let api_key = provider_auth_with_project("OPENAI_API_KEY", None, project_keys);
    match OpenAIAuthMode::from_env()? {
        OpenAIAuthMode::Auto => Ok(api_key
            .map(OpenAIAuth::ApiKey)
            .or_else(|| crate::openai_chatgpt_auth::available().then_some(OpenAIAuth::ChatGpt))),
        OpenAIAuthMode::ApiKey => Ok(api_key.map(OpenAIAuth::ApiKey)),
        OpenAIAuthMode::ChatGpt => {
            Ok(crate::openai_chatgpt_auth::available().then_some(OpenAIAuth::ChatGpt))
        }
    }
}

/// OpenAI auth for selectors that carry no session project overlay.
fn openai_auth() -> Result<Option<OpenAIAuth>, CallerError> {
    openai_auth_with_project(&ProjectEnvKeys::none())
}

fn missing_openai_auth_error(scope: &str) -> CallerError {
    let requested = OpenAIAuthMode::from_env().unwrap_or(OpenAIAuthMode::Auto);
    let detail = match requested {
        OpenAIAuthMode::ApiKey => "no OPENAI_API_KEY was found",
        OpenAIAuthMode::ChatGpt => {
            "ChatGPT OAuth is not signed in; run `intendant auth chatgpt login`"
        }
        OpenAIAuthMode::Auto => {
            "no OPENAI_API_KEY or ChatGPT OAuth login was found; set a key or run `intendant auth chatgpt login`"
        }
    };
    CallerError::Config(format!("{scope} provider=openai but {detail}."))
}

fn chatgpt_native_cu_error() -> CallerError {
    CallerError::Config(
        "CU provider=openai requires the metered API-key transport because the ChatGPT Codex Responses service does not accept OpenAI's native `computer` tool. Set OPENAI_AUTH_MODE=api-key with OPENAI_API_KEY, or choose anthropic/gemini."
            .into(),
    )
}

/// The provider API-key environment variables — the single authoritative
/// list. The credential-custody save endpoint (`POST /api/api-keys`,
/// CredentialsManage-gated), the key-status endpoint, the `fueled`
/// aggregate, and the per-session project `.env` overlay all derive from
/// it.
pub const PROVIDER_KEY_ENV_VARS: &[&str] =
    &["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY"];

/// Where the startup `.env` search actually looked, recorded once by
/// `main()`. Under a daemon, the CLI-era "your project root" reads as the
/// project a session was created with — which is NOT searched at startup —
/// so credential errors name these concrete paths instead.
#[derive(Debug, Clone, Default)]
pub struct EnvSearchReport {
    /// The `.env` the cwd walk-up found and loaded, if any.
    pub cwd_env: Option<std::path::PathBuf>,
    /// The daemon project root's `.env` and whether it loaded.
    pub project_env: Option<(std::path::PathBuf, bool)>,
    /// `~/.config/intendant/.env` and whether it loaded.
    pub global_env: Option<(std::path::PathBuf, bool)>,
}

static ENV_SEARCH: std::sync::OnceLock<EnvSearchReport> = std::sync::OnceLock::new();

/// Record the startup `.env` search (first call wins; later calls no-op).
pub fn record_env_search(report: EnvSearchReport) {
    let _ = ENV_SEARCH.set(report);
}

/// Provider API keys read from a session project's `.env` — the LAST
/// resolution layer: credential leases, the daemon's environment, and a
/// registered browser egress relay all win over it. Only the names in
/// [`PROVIDER_KEY_ENV_VARS`] are honored. A project directory is
/// agent-writable, so nothing with endpoint-shaped power (base URLs,
/// `PROVIDER`/model selection) may load from there — a planted key bills
/// the planter, a planted endpoint would exfiltrate conversations. Parsed
/// per session and never written into the process environment, so
/// concurrent sessions with different projects cannot contaminate each
/// other.
#[derive(Debug, Clone, Default)]
pub struct ProjectEnvKeys {
    env_path: Option<std::path::PathBuf>,
    file_present: bool,
    keys: std::collections::HashMap<String, String>,
}

impl ProjectEnvKeys {
    /// The empty overlay: resolution is exactly the classic
    /// lease → environment → relay chain.
    pub fn none() -> Self {
        Self::default()
    }

    /// Parse `<project_root>/.env`, keeping only provider API keys.
    pub fn load(project_root: &std::path::Path) -> Self {
        let env_path = project_root.join(".env");
        let mut keys = std::collections::HashMap::new();
        let mut file_present = false;
        if let Ok(iter) = dotenvy::from_path_iter(&env_path) {
            file_present = true;
            for (name, value) in iter.flatten() {
                if PROVIDER_KEY_ENV_VARS.contains(&name.as_str()) && !value.trim().is_empty() {
                    keys.insert(name, value);
                }
            }
        }
        Self {
            env_path: Some(env_path),
            file_present,
            keys,
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<String> {
        self.keys.get(name).cloned()
    }

    #[cfg(test)]
    fn has_any(&self) -> bool {
        !self.keys.is_empty()
    }
}

/// A provider HTTP response from either path. Only the surface the
/// provider parsers actually consume: status, text, JSON, chunk stream.
pub(crate) enum ProviderHttpResponse {
    Direct(reqwest::Response),
    Egress(crate::credential_egress::EgressResponse),
}

impl ProviderHttpResponse {
    fn status_success(&self) -> bool {
        match self {
            ProviderHttpResponse::Direct(response) => response.status().is_success(),
            ProviderHttpResponse::Egress(response) => response.status_success(),
        }
    }

    fn status_line(&self) -> String {
        match self {
            ProviderHttpResponse::Direct(response) => response.status().to_string(),
            ProviderHttpResponse::Egress(response) => response.status.to_string(),
        }
    }

    async fn body_text(self) -> String {
        match self {
            ProviderHttpResponse::Direct(response) => response.text().await.unwrap_or_default(),
            ProviderHttpResponse::Egress(response) => {
                response.body_text().await.unwrap_or_default()
            }
        }
    }

    async fn json<T: serde::de::DeserializeOwned>(self) -> Result<T, CallerError> {
        match self {
            ProviderHttpResponse::Direct(response) => {
                response.json().await.map_err(CallerError::http)
            }
            ProviderHttpResponse::Egress(response) => {
                let body = response.body_text().await.map_err(CallerError::Provider)?;
                serde_json::from_str(&body).map_err(CallerError::Json)
            }
        }
    }

    fn bytes_stream(
        self,
    ) -> std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<bytes::Bytes, String>> + Send>>
    {
        match self {
            // reqwest chunks are already refcounted `Bytes` — hand them
            // through as-is (the old `.to_vec()` copied the entire
            // response body once per chunk for nothing).
            ProviderHttpResponse::Direct(response) => Box::pin(
                response
                    .bytes_stream()
                    .map(|chunk| chunk.map_err(|e| e.to_string())),
            ),
            // The egress relay assembles owned Vecs from base64 frames;
            // `Bytes::from(Vec)` takes ownership without copying.
            ProviderHttpResponse::Egress(response) => Box::pin(
                response
                    .bytes_stream()
                    .map(|chunk| chunk.map(bytes::Bytes::from)),
            ),
        }
    }

    /// Anthropic rate-limit windows from the response headers; empty for
    /// egress-relayed calls (the relay strips headers).
    fn anthropic_rate_limit_windows(&self) -> Vec<crate::types::SessionLimitWindow> {
        match self {
            ProviderHttpResponse::Direct(response) => {
                anthropic_rate_limit_windows_from_headers(response.headers())
            }
            ProviderHttpResponse::Egress(_) => Vec::new(),
        }
    }
}

/// One provider request, built exactly once per turn: the serialized
/// wire bytes plus the stable schema label the Context tab keys on. The
/// same `Bytes` feed every HTTP attempt (first send and retries are
/// refcount bumps, not copies) and the snapshot view — parsed back from
/// those bytes by [`PreparedRequest::snapshot_value`], so the Context
/// tab's "exact request payload" guarantee holds by construction instead
/// of by parallel rebuild.
#[derive(Debug, Clone)]
pub struct PreparedRequest {
    /// Stable schema label (e.g. `anthropic.messages.request.v1`).
    pub(crate) format: String,
    /// The serialized request body — the exact bytes on the wire.
    pub(crate) body: bytes::Bytes,
}

impl PreparedRequest {
    pub(crate) fn new(format: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            format: format.into(),
            body: body.into(),
        }
    }

    /// The snapshot-facing DOM view, parsed from the wire bytes. Costs
    /// one parse, so only snapshot consumers (the per-turn Context-tab
    /// event) pay for it — `chat`/`chat_stream` never do.
    pub(crate) fn snapshot_value(&self) -> Result<serde_json::Value, CallerError> {
        serde_json::from_slice(&self.body).map_err(CallerError::Json)
    }
}

/// Events emitted during streaming responses.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// A text delta from the model.
    Delta(String),
    /// A tool call delta (accumulated; final call emitted with Complete).
    #[allow(dead_code)]
    ToolCallDelta {
        index: usize,
        id: String,
        name: String,
        arguments_delta: String,
    },
    /// The complete response (same as non-streaming `chat()` would return).
    #[allow(dead_code)]
    Complete(ChatResponse),
}

#[async_trait]
pub trait ChatProvider: Send + Sync {
    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, CallerError>;
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    fn context_window(&self) -> u64;
    #[allow(dead_code)]
    fn max_output_tokens(&self) -> u64;

    /// The configured reasoning effort, when this provider instance has
    /// one (OpenAI reasoning models via `REASONING_EFFORT`). `None` means
    /// no such setting exists — surfaced as honest absence, never a
    /// guessed default.
    fn reasoning_effort(&self) -> Option<String> {
        None
    }

    /// Whether this provider instance has native tool calling enabled.
    fn use_tools(&self) -> bool {
        false
    }

    /// Whether this provider instance has native computer-use enabled.
    fn cu_enabled(&self) -> bool {
        false
    }

    /// Display dimensions for CU (width, height), if CU is enabled.
    fn cu_display(&self) -> Option<(u32, u32)> {
        None
    }

    /// Enable or disable native computer-use on this provider instance.
    fn set_cu_enabled(&mut self, _enabled: bool) {}

    /// Override display dimensions for CU. Used when the actual display size
    /// differs from the default (e.g. user's real display vs virtual display).
    fn set_cu_display(&mut self, _dims: (u32, u32)) {}

    /// Whether the agent loop must strip superseded non-CU screenshots from
    /// the conversation before each request (`Conversation::strip_old_images`).
    /// The OpenAI `computer` tool rejects requests carrying more than one
    /// non-CU image, so CU-enabled OpenAI instances require it. Anthropic
    /// overrides this to `false`: it accepts multi-image histories, and
    /// mutating old messages would invalidate its prompt-cache prefix from
    /// the mutation point on every new screenshot.
    fn requires_image_stripping(&self) -> bool {
        self.cu_enabled()
    }

    /// Return tool definitions when native tool calling is enabled.
    #[allow(dead_code)]
    fn tools(&self) -> Vec<ToolDefinition> {
        vec![]
    }

    /// Build the provider-specific request exactly once: role conversion,
    /// system/developer fields, tools, native computer-use blocks, and
    /// serialization. The returned [`PreparedRequest`] carries the exact
    /// wire bytes; [`ChatProvider::request_snapshot`] and
    /// [`ChatProvider::chat_stream_prepared`] both derive from it, so the
    /// agent loop's per-turn Context snapshot and the HTTP body are one
    /// build instead of two.
    fn prepare_request(
        &self,
        _messages: &[Message],
        _stream: bool,
    ) -> Result<PreparedRequest, CallerError> {
        Err(CallerError::Provider(
            "provider does not expose a request payload snapshot".to_string(),
        ))
    }

    /// The provider request as a `(format, payload)` pair for the
    /// dashboard Context tab — derived from [`ChatProvider::prepare_request`]
    /// (the payload is a parse of the exact wire bytes). Kept as a trait
    /// method for snapshot-only consumers; the agent loop calls
    /// `prepare_request` directly so the same build also feeds the wire.
    #[allow(dead_code)]
    fn request_snapshot(
        &self,
        messages: &[Message],
        stream: bool,
    ) -> Result<(String, serde_json::Value), CallerError> {
        let prepared = self.prepare_request(messages, stream)?;
        let value = prepared.snapshot_value()?;
        Ok((prepared.format, value))
    }

    /// Stream a chat response, emitting deltas via the callback.
    /// Default implementation falls back to non-streaming `chat()`.
    async fn chat_stream(
        &self,
        messages: &[Message],
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<ChatResponse, CallerError> {
        let response = self.chat(messages).await?;
        if !response.content.is_empty() {
            on_event(StreamEvent::Delta(response.content.clone()));
        }
        on_event(StreamEvent::Complete(response.clone()));
        Ok(response)
    }

    /// Stream a chat response from an already-built request (`stream:
    /// true` builds only). The agent loop prepares once per turn and
    /// hands the same [`PreparedRequest`] to every retry attempt, so
    /// neither the snapshot nor a retry ever rebuilds or re-serializes
    /// the request. Providers that implement [`ChatProvider::prepare_request`]
    /// implement this too; the default mirrors `prepare_request`'s
    /// absence so callers fall back to [`ChatProvider::chat_stream`].
    async fn chat_stream_prepared(
        &self,
        _prepared: &PreparedRequest,
        _on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<ChatResponse, CallerError> {
        Err(CallerError::Provider(
            "provider does not stream prepared requests".to_string(),
        ))
    }
}

// --- Provider selection ---

fn default_context_window(model: &str) -> u64 {
    match model {
        m if m.starts_with("gpt-5") => 1_000_000,
        m if m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") => 200_000,
        m if m.contains("claude") => 200_000,
        m if m.starts_with("gemini") => 1_048_576,
        _ => 200_000,
    }
}

fn default_max_output_tokens(model: &str) -> u64 {
    match model {
        m if m.starts_with("gpt-5") => 128_000,
        m if m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") => 100_000,
        // Anthropic ceilings by family: the Claude 3 generation caps at 8K
        // and Opus 4/4.1 at 32K (matched in dated and undated-alias forms:
        // claude-opus-4-0, claude-opus-4-1-20250805, claude-opus-4-20250514),
        // while Sonnet 4 and every 4.5+ model accept at least 64K output.
        // The old blanket 8_192 was a Claude-3-era default that truncated
        // long completions (or forced continuation turns, each re-billing
        // the full prompt). `max_tokens` is a ceiling, not a target —
        // raising it costs nothing unless output is generated.
        m if m.starts_with("claude-3") => 8_192,
        m if m.starts_with("claude-opus-4-0")
            || m.starts_with("claude-opus-4-1")
            || m.starts_with("claude-opus-4-2") =>
        {
            32_000
        }
        m if m.contains("claude") => 64_000,
        m if m.starts_with("gemini") => 65_536,
        _ => 16_384,
    }
}

fn resolve_context_window(model: &str) -> u64 {
    env::var("MODEL_CONTEXT_WINDOW")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| default_context_window(model))
}

fn resolve_max_output_tokens(model: &str) -> u64 {
    env::var("MAX_OUTPUT_TOKENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| default_max_output_tokens(model))
}

fn supports_structured_output(model: &str) -> bool {
    model.starts_with("gpt-5") || model.starts_with("o3") || model.starts_with("o4")
}

fn resolve_structured_output(model: &str) -> bool {
    env::var("STRUCTURED_OUTPUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| supports_structured_output(model))
}

fn supports_reasoning(model: &str) -> bool {
    model.starts_with("gpt-5") || model.starts_with("o3") || model.starts_with("o4")
}

fn resolve_reasoning(model: &str) -> Option<ReasoningConfig> {
    if !supports_reasoning(model) {
        return None;
    }
    let effort = env::var("REASONING_EFFORT")
        .ok()
        .and_then(|v| {
            let v = v.trim().to_string();
            if v.is_empty() || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(v)
            }
        })
        .unwrap_or_else(|| "high".to_string());
    let summary = env::var("REASONING_SUMMARY")
        .ok()
        .and_then(|s| {
            let s = s.trim().to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        })
        .or_else(|| Some("auto".to_string()));
    Some(ReasoningConfig { effort, summary })
}

/// Resolve whether native tool calling should be enabled.
/// Checks `USE_NATIVE_TOOLS` env var, defaults to `true`.
pub fn resolve_use_tools() -> bool {
    env::var("USE_NATIVE_TOOLS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(true)
}

/// Mask API keys in error messages to prevent accidental leakage.
pub(crate) fn mask_api_keys(s: &str) -> String {
    static API_KEY_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // Match sk- (OpenAI), key- (Anthropic), AIza (Google) prefixed keys
        // Capture first 14 chars (prefix + 10) then mask the rest
        regex::Regex::new(r"(sk-[A-Za-z0-9_-]{10})[A-Za-z0-9_-]+|(key-[A-Za-z0-9_-]{10})[A-Za-z0-9_-]+|(AIzaSy[A-Za-z0-9_-]{6})[A-Za-z0-9_-]+").unwrap()
    });
    API_KEY_RE
        .replace_all(s, |caps: &regex::Captures| {
            if let Some(m) = caps.get(1) {
                format!("{}***", m.as_str())
            } else if let Some(m) = caps.get(2) {
                format!("{}***", m.as_str())
            } else if let Some(m) = caps.get(3) {
                format!("{}***", m.as_str())
            } else {
                caps[0].to_string()
            }
        })
        .to_string()
}

pub fn select_provider() -> Result<Box<dyn ChatProvider>, CallerError> {
    select_provider_with_project_keys(&ProjectEnvKeys::none())
}

/// [`select_provider`] with the session project's `.env` joining key
/// resolution as the last layer (see [`ProjectEnvKeys`] for what is and
/// isn't honored from it). This is what makes "I picked this project in
/// the dashboard and its `.env` has keys" actually work for native
/// sessions on an otherwise unfueled daemon.
pub fn select_provider_for_project(
    project_root: Option<&std::path::Path>,
) -> Result<Box<dyn ChatProvider>, CallerError> {
    let keys = project_root.map(ProjectEnvKeys::load).unwrap_or_default();
    select_provider_with_project_keys(&keys)
}

fn select_provider_with_project_keys(
    project_keys: &ProjectEnvKeys,
) -> Result<Box<dyn ChatProvider>, CallerError> {
    let openai_auth = openai_auth_with_project(project_keys)?;
    let anthropic_key = provider_auth_with_project(
        "ANTHROPIC_API_KEY",
        Some(crate::credential_egress::KIND_ANTHROPIC),
        project_keys,
    );
    let gemini_key = provider_auth_with_project(
        "GEMINI_API_KEY",
        Some(crate::credential_egress::KIND_GEMINI),
        project_keys,
    );

    let preferred = env::var("PROVIDER").ok();

    // Keyless scripted provider for headless E2E and demos. Never
    // auto-selected — only an explicit PROVIDER=mock opts in, and the
    // script path must be supplied via INTENDANT_MOCK_SCRIPT.
    if preferred.as_deref() == Some("mock") {
        return Ok(Box::new(crate::provider_mock::MockProvider::from_env()?));
    }

    // Explicit Gemini selection
    if preferred.as_deref() == Some("gemini") {
        let key = gemini_key.ok_or_else(|| {
            CallerError::Config("PROVIDER=gemini but no GEMINI_API_KEY found.".to_string())
        })?;
        let model = env::var("MODEL_NAME").unwrap_or_else(|_| "gemini-2.5-pro".to_string());
        let ctx = resolve_context_window(&model);
        let max_out = resolve_max_output_tokens(&model);
        return Ok(Box::new(GeminiProvider::new(key, model, ctx, max_out)));
    }

    if preferred.as_deref() == Some("openai") && openai_auth.is_none() {
        return Err(missing_openai_auth_error("Native"));
    }

    match (openai_auth, anthropic_key, preferred.as_deref()) {
        // Both available, check PROVIDER preference
        (Some(oai), Some(ant), Some("anthropic")) => {
            let _ = oai;
            let model =
                env::var("MODEL_NAME").unwrap_or_else(|_| "claude-sonnet-4-5-20250929".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(AnthropicProvider::new(ant, model, ctx, max_out)))
        }
        (Some(oai), Some(_ant), Some("openai")) | (Some(oai), Some(_ant), None) => {
            let model = env::var("MODEL_NAME").unwrap_or_else(|_| "gpt-5.5".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(OpenAIProvider::new(oai, model, ctx, max_out)))
        }
        (Some(oai), None, _) => {
            let model = env::var("MODEL_NAME").unwrap_or_else(|_| "gpt-5.5".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(OpenAIProvider::new(oai, model, ctx, max_out)))
        }
        (None, Some(ant), _) => {
            let model =
                env::var("MODEL_NAME").unwrap_or_else(|_| "claude-sonnet-4-5-20250929".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(AnthropicProvider::new(ant, model, ctx, max_out)))
        }
        // Only Gemini key available (no explicit PROVIDER)
        (None, None, _) if gemini_key.is_some() => {
            let key = gemini_key.unwrap();
            let model = env::var("MODEL_NAME").unwrap_or_else(|_| "gemini-2.5-pro".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(GeminiProvider::new(key, model, ctx, max_out)))
        }
        (Some(_oai), Some(_ant), Some(other)) => Err(CallerError::Config(format!(
            "Unknown PROVIDER value: '{}'. Expected 'openai', 'anthropic', or 'gemini'.",
            other
        ))),
        (None, None, _) => Err(CallerError::Unfueled(unfueled_error_text(project_keys))),
    }
}

/// The daemon is unfueled: no leased credential, no browser relay, no local
/// API key, and no usable native ChatGPT login. Name the places that were actually consulted — under a
/// daemon, "your project root" would read as the project a session was
/// created with, which is only consulted for the whitelisted keys in
/// [`ProjectEnvKeys`] — and point at the remediations that work without a
/// restart. When a lease recently expired, say so — "reconnect a fueling
/// session" is the fix, not editing .env. The opening sentence is stable:
/// automation greps stderr for it.
fn unfueled_error_text(project_keys: &ProjectEnvKeys) -> String {
    let mut text = String::from(
        "No API key found. For the selected provider/auth mode, set OPENAI_API_KEY, ANTHROPIC_API_KEY, or GEMINI_API_KEY, or sign in with `intendant auth chatgpt login`.",
    );
    let mut checked: Vec<String> =
        vec!["credential leases and browser relays (none active)".to_string()];
    if let Some(report) = ENV_SEARCH.get() {
        match &report.cwd_env {
            Some(path) => checked.push(format!("{} (loaded at startup)", path.display())),
            None => checked.push("no .env found from the startup directory upward".to_string()),
        }
        for (path, loaded) in [&report.project_env, &report.global_env]
            .into_iter()
            .flatten()
        {
            // Skip duplicates: the walk-up and the project root often
            // resolve to the same file.
            if report.cwd_env.as_deref() == Some(path.as_path()) {
                continue;
            }
            checked.push(format!(
                "{} ({})",
                path.display(),
                if *loaded {
                    "loaded at startup"
                } else {
                    "missing"
                }
            ));
        }
    }
    if let Some(path) = &project_keys.env_path {
        checked.push(format!(
            "session project {} ({})",
            path.display(),
            if project_keys.file_present {
                "no provider keys"
            } else {
                "missing"
            }
        ));
    }
    text.push_str(&format!(" Checked: {}.", checked.join("; ")));
    text.push_str(
        " Fix: Dashboard \u{2192} Settings \u{2192} API Keys (applies immediately, no restart), \
         add the key to ~/.config/intendant/.env, sign in with `intendant auth chatgpt login`, \
         or grant a credential lease from your vault.",
    );
    match crate::credential_leases::expired_lease_note() {
        Some(note) => format!("Unfueled: {note}. {text}"),
        None => text,
    }
}

/// Like `select_provider()` but accepts explicit provider/model overrides
/// instead of reading from the primary `PROVIDER`/`MODEL_NAME` env vars.
/// Falls back to env-based API key resolution.
#[allow(dead_code)]
pub fn select_provider_with_overrides(
    provider_name: Option<&str>,
    model_name: Option<&str>,
) -> Result<Box<dyn ChatProvider>, CallerError> {
    // Also check PRESENCE_PROVIDER / PRESENCE_MODEL env vars as secondary fallback
    let provider_str = provider_name
        .map(|s| s.to_string())
        .or_else(|| env::var("PRESENCE_PROVIDER").ok())
        .or_else(|| env::var("PROVIDER").ok());
    let model_str = model_name
        .map(|s| s.to_string())
        .or_else(|| env::var("PRESENCE_MODEL").ok());

    let openai_key = openai_auth()?;
    let anthropic_key = provider_auth_for(
        "ANTHROPIC_API_KEY",
        crate::credential_egress::KIND_ANTHROPIC,
    );
    let gemini_key = provider_auth_for("GEMINI_API_KEY", crate::credential_egress::KIND_GEMINI);

    match provider_str.as_deref() {
        Some("gemini") => {
            let key = gemini_key.ok_or_else(|| {
                CallerError::Config("Presence provider=gemini but no GEMINI_API_KEY found.".into())
            })?;
            let model = model_str.unwrap_or_else(|| "gemini-2.5-flash".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(GeminiProvider::new(key, model, ctx, max_out)))
        }
        Some("anthropic") => {
            let key = anthropic_key.ok_or_else(|| {
                CallerError::Config(
                    "Presence provider=anthropic but no ANTHROPIC_API_KEY found.".into(),
                )
            })?;
            let model = model_str.unwrap_or_else(|| "claude-sonnet-4-5-20250929".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(AnthropicProvider::new(key, model, ctx, max_out)))
        }
        Some("openai") => {
            let key = openai_key.ok_or_else(|| missing_openai_auth_error("Presence"))?;
            let model = model_str.unwrap_or_else(|| "gpt-5.2-codex".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(OpenAIProvider::new(key, model, ctx, max_out)))
        }
        // Keyless scripted provider (headless E2E/demos); explicit opt-in
        // only — see `select_provider`.
        Some("mock") => Ok(Box::new(crate::provider_mock::MockProvider::from_env()?)),
        Some(other) => Err(CallerError::Config(format!(
            "Unknown presence provider: '{}'. Expected 'openai', 'anthropic', or 'gemini'.",
            other
        ))),
        None => {
            // No explicit override — fall back to the standard select_provider logic
            select_provider()
        }
    }
}

/// Select a provider for computer-use tasks (tasks with reference frames).
///
/// Priority: explicit config > CU_PROVIDER/CU_MODEL env > default select_provider.
/// Select the dedicated computer-use provider/model.
///
/// Reached from two places: the all-tasks CU-first interception, which is
/// VAULTED behind `[experimental] cu_first_routing` (off by default), and
/// the frame-grounded dashboard dispatch (explicit CU request — always
/// available). Priority: `[computer_use]` config > `CU_PROVIDER`/`CU_MODEL`
/// env > auto-detect by available key (OpenAI, Anthropic, then Gemini —
/// the Gemini CU arm is kept runnable but unmaintained).
pub fn select_cu_provider(
    cu_config: &crate::project::ComputerUseConfig,
) -> Result<Box<dyn ChatProvider>, CallerError> {
    select_cu_provider_with_tools(cu_config, vec![crate::tools::escalate_to_agent_tool()])
}

/// Select a native computer-use provider without exposing any function tool.
///
/// The bounded CU lane uses this selector so neither escalation nor a general
/// agent capability exists in the provider request. Native computer actions
/// remain available and are separately constrained by the bounded runner.
pub fn select_bounded_cu_provider(
    cu_config: &crate::project::ComputerUseConfig,
) -> Result<Box<dyn ChatProvider>, CallerError> {
    select_cu_provider_with_tools(cu_config, Vec::new())
}

fn select_cu_provider_with_tools(
    cu_config: &crate::project::ComputerUseConfig,
    cu_tools: Vec<ToolDefinition>,
) -> Result<Box<dyn ChatProvider>, CallerError> {
    let provider_str = cu_config
        .provider
        .as_deref()
        .map(String::from)
        .or_else(|| env::var("CU_PROVIDER").ok())
        .or_else(|| env::var("PROVIDER").ok());
    let model_str = cu_config
        .model
        .as_deref()
        .map(String::from)
        .or_else(|| env::var("CU_MODEL").ok());

    let openai_key = openai_auth()?;
    let anthropic_key = provider_auth_for(
        "ANTHROPIC_API_KEY",
        crate::credential_egress::KIND_ANTHROPIC,
    );
    let gemini_key = provider_auth_for("GEMINI_API_KEY", crate::credential_egress::KIND_GEMINI);

    match provider_str.as_deref() {
        Some("gemini") => {
            let key = gemini_key.ok_or_else(|| {
                CallerError::Config("CU provider=gemini but no GEMINI_API_KEY found.".into())
            })?;
            let model = model_str.unwrap_or_else(|| "gemini-3-flash-preview".to_string());
            let display = crate::vision::display_resolution_for_provider("gemini");
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            let mut p = GeminiProvider::new_with_tools(key, model, ctx, max_out, cu_tools);
            p.cu_enabled = true;
            p.cu_display = Some(display);
            Ok(Box::new(p))
        }
        Some("anthropic") => {
            let key = anthropic_key.ok_or_else(|| {
                CallerError::Config("CU provider=anthropic but no ANTHROPIC_API_KEY found.".into())
            })?;
            let model = model_str.unwrap_or_else(|| "claude-haiku-4-5-20251001".to_string());
            let display = crate::vision::display_resolution_for_provider("anthropic");
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            let mut p = AnthropicProvider::new_with_tools(key, model, ctx, max_out, cu_tools);
            p.cu_enabled = true;
            p.cu_display = Some(display);
            Ok(Box::new(p))
        }
        Some("openai") => {
            let key = openai_key.ok_or_else(|| missing_openai_auth_error("CU"))?;
            if matches!(key, OpenAIAuth::ChatGpt) {
                return Err(chatgpt_native_cu_error());
            }
            let model = model_str.unwrap_or_else(|| "gpt-5.4-mini".to_string());
            let display = crate::vision::display_resolution_for_provider("openai");
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            let mut p = OpenAIProvider::new_with_tools(key, model, ctx, max_out, cu_tools);
            p.set_cu_enabled(true);
            p.cu_display = Some(display);
            Ok(Box::new(p))
        }
        Some(other) => Err(CallerError::Config(format!(
            "Unknown CU provider: '{}'. Expected 'openai', 'anthropic', or 'gemini'.",
            other
        ))),
        None => {
            // No CU-specific override — auto-detect a CU-capable provider.
            // Gemini goes LAST: its CU arm is de-facto unmaintained (kept
            // runnable, not preferred), so keyed deployments land on the
            // maintained OpenAI/Anthropic paths first.
            let chatgpt_openai_only = matches!(&openai_key, Some(OpenAIAuth::ChatGpt));
            if let Some(OpenAIAuth::ApiKey(key)) = openai_key {
                let model = model_str.unwrap_or_else(|| "gpt-5.4-mini".to_string());
                let display = crate::vision::display_resolution_for_provider("openai");
                let ctx = resolve_context_window(&model);
                let max_out = resolve_max_output_tokens(&model);
                let mut p = OpenAIProvider::new_with_tools(
                    OpenAIAuth::ApiKey(key),
                    model,
                    ctx,
                    max_out,
                    cu_tools,
                );
                p.set_cu_enabled(true);
                p.cu_display = Some(display);
                Ok(Box::new(p))
            } else if let Some(key) = anthropic_key {
                let model = model_str.unwrap_or_else(|| "claude-haiku-4-5-20251001".to_string());
                let display = crate::vision::display_resolution_for_provider("anthropic");
                let ctx = resolve_context_window(&model);
                let max_out = resolve_max_output_tokens(&model);
                let mut p = AnthropicProvider::new_with_tools(key, model, ctx, max_out, cu_tools);
                p.cu_enabled = true;
                p.cu_display = Some(display);
                Ok(Box::new(p))
            } else if let Some(key) = gemini_key {
                let model = model_str.unwrap_or_else(|| "gemini-3-flash-preview".to_string());
                let display = crate::vision::display_resolution_for_provider("gemini");
                let ctx = resolve_context_window(&model);
                let max_out = resolve_max_output_tokens(&model);
                let mut p = GeminiProvider::new_with_tools(key, model, ctx, max_out, cu_tools);
                p.cu_enabled = true;
                p.cu_display = Some(display);
                Ok(Box::new(p))
            } else {
                if chatgpt_openai_only {
                    Err(chatgpt_native_cu_error())
                } else {
                    Err(CallerError::Config(
                        "No API key found for CU provider. Set OPENAI_API_KEY, ANTHROPIC_API_KEY, or GEMINI_API_KEY.".into(),
                    ))
                }
            }
        }
    }
}

/// Select a provider for the presence layer (text mode).
///
/// Priority: explicit config > PRESENCE_PROVIDER/PRESENCE_MODEL env > auto-detect.
/// Auto-detect prefers gemini (`gemini-3-flash-preview`) when GEMINI_API_KEY is set,
/// falling back to the cheapest available provider.
///
/// Presence providers receive the presence-native tool set through provider
/// tool calling. These are distinct from the main agent tools and include
/// presence actions such as submit_task and check_status.
pub fn select_presence_provider(
    provider_name: Option<&str>,
    model_name: Option<&str>,
) -> Result<Box<dyn ChatProvider>, CallerError> {
    use crate::presence;

    let provider_str = provider_name
        .map(|s| s.to_string())
        .or_else(|| env::var("PRESENCE_PROVIDER").ok());
    let model_str = model_name
        .map(|s| s.to_string())
        .or_else(|| env::var("PRESENCE_MODEL").ok());

    let openai_key = openai_auth()?;
    let anthropic_key = provider_auth_for(
        "ANTHROPIC_API_KEY",
        crate::credential_egress::KIND_ANTHROPIC,
    );
    let gemini_key = provider_auth_for("GEMINI_API_KEY", crate::credential_egress::KIND_GEMINI);

    let tools = presence::presence_tools();

    match provider_str.as_deref() {
        Some("gemini") => {
            let key = gemini_key.ok_or_else(|| {
                CallerError::Config("Presence provider=gemini but no GEMINI_API_KEY found.".into())
            })?;
            let model = model_str.unwrap_or_else(|| presence::DEFAULT_TEXT_MODEL.to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(GeminiProvider::new_with_tools(
                key, model, ctx, max_out, tools,
            )))
        }
        Some("anthropic") => {
            let key = anthropic_key.ok_or_else(|| {
                CallerError::Config(
                    "Presence provider=anthropic but no ANTHROPIC_API_KEY found.".into(),
                )
            })?;
            let model = model_str.unwrap_or_else(|| "claude-haiku-4-5-20251001".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(AnthropicProvider::new_with_tools(
                key, model, ctx, max_out, tools,
            )))
        }
        Some("openai") => {
            let key = openai_key.ok_or_else(|| missing_openai_auth_error("Presence"))?;
            let model = model_str.unwrap_or_else(|| "gpt-4.1-mini".to_string());
            let ctx = resolve_context_window(&model);
            let max_out = resolve_max_output_tokens(&model);
            Ok(Box::new(OpenAIProvider::new_with_tools(
                key, model, ctx, max_out, tools,
            )))
        }
        Some(other) => Err(CallerError::Config(format!(
            "Unknown presence provider: '{}'. Expected 'openai', 'anthropic', or 'gemini'.",
            other
        ))),
        None => {
            // Auto-detect: prefer gemini (cheapest/fastest for presence)
            if let Some(key) = gemini_key {
                let model = model_str.unwrap_or_else(|| presence::DEFAULT_TEXT_MODEL.to_string());
                let ctx = resolve_context_window(&model);
                let max_out = resolve_max_output_tokens(&model);
                Ok(Box::new(GeminiProvider::new_with_tools(
                    key, model, ctx, max_out, tools,
                )))
            } else if let Some(key) = anthropic_key {
                let model = model_str.unwrap_or_else(|| "claude-haiku-4-5-20251001".to_string());
                let ctx = resolve_context_window(&model);
                let max_out = resolve_max_output_tokens(&model);
                Ok(Box::new(AnthropicProvider::new_with_tools(
                    key, model, ctx, max_out, tools,
                )))
            } else if let Some(key) = openai_key {
                let model = model_str.unwrap_or_else(|| "gpt-4.1-mini".to_string());
                let ctx = resolve_context_window(&model);
                let max_out = resolve_max_output_tokens(&model);
                Ok(Box::new(OpenAIProvider::new_with_tools(
                    key, model, ctx, max_out, tools,
                )))
            } else {
                Err(CallerError::Config(
                    "No API key found for presence layer. Set GEMINI_API_KEY, ANTHROPIC_API_KEY, or OPENAI_API_KEY.".into(),
                ))
            }
        }
    }
}
