//! The Gemini provider: generateContent request assembly, the streaming
//! and non-streaming ChatProvider impl, and computer-use function parsing.

use super::*;

// --- Gemini ---

pub struct GeminiProvider {
    client: Client,
    auth: ProviderAuth,
    model: String,
    context_window: u64,
    max_output_tokens: u64,
    use_tools: bool,
    custom_tools: Option<Vec<ToolDefinition>>,
    endpoint: String,
    /// When true, include native computer-use tool in API requests.
    pub cu_enabled: bool,
    /// Display dimensions for CU (width, height).
    pub cu_display: Option<(u32, u32)>,
}

impl GeminiProvider {
    pub fn new(
        api_key: impl Into<ProviderAuth>,
        model: String,
        context_window: u64,
        max_output_tokens: u64,
    ) -> Self {
        let endpoint = env::var("GEMINI_ENDPOINT")
            .unwrap_or_else(|_| "https://generativelanguage.googleapis.com".to_string());
        Self {
            client: api_client(),
            auth: api_key.into(),
            model,
            context_window,
            max_output_tokens,
            use_tools: true,
            custom_tools: None,
            endpoint,
            cu_enabled: false,
            cu_display: None,
        }
    }

    /// Create a provider with native tool calling explicitly disabled.
    pub fn new_plain(
        api_key: impl Into<ProviderAuth>,
        model: String,
        context_window: u64,
        max_output_tokens: u64,
    ) -> Self {
        let endpoint = env::var("GEMINI_ENDPOINT")
            .unwrap_or_else(|_| "https://generativelanguage.googleapis.com".to_string());
        Self {
            client: api_client(),
            auth: api_key.into(),
            model,
            context_window,
            max_output_tokens,
            use_tools: false,
            custom_tools: None,
            endpoint,
            cu_enabled: false,
            cu_display: None,
        }
    }

    pub fn new_with_tools(
        api_key: impl Into<ProviderAuth>,
        model: String,
        context_window: u64,
        max_output_tokens: u64,
        tools: Vec<ToolDefinition>,
    ) -> Self {
        let endpoint = env::var("GEMINI_ENDPOINT")
            .unwrap_or_else(|_| "https://generativelanguage.googleapis.com".to_string());
        Self {
            client: api_client(),
            auth: api_key.into(),
            model,
            context_window,
            max_output_tokens,
            use_tools: true,
            custom_tools: Some(tools),
            endpoint,
            cu_enabled: false,
            cu_display: None,
        }
    }

    /// A tool-less instance forced through the client-egress relay —
    /// the probe path; normal selection converts availability into
    /// `ProviderAuth::ClientEgress` instead.
    pub fn new_client_egress(model: String, context_window: u64, max_output_tokens: u64) -> Self {
        let mut provider = Self::new_plain(String::new(), model, context_window, max_output_tokens);
        provider.auth = ProviderAuth::ClientEgress {
            kind: crate::credential_egress::KIND_GEMINI,
        };
        provider
    }

    /// POST a generateContent-family request through whichever auth path
    /// this instance carries. Auth never rides an egress request — the
    /// relay attaches `x-goog-api-key` from the vault. Takes the request
    /// pre-serialized as shared `Bytes` so the body is produced exactly
    /// once per turn and every attempt (first send and retries) reuses
    /// the same allocation via a refcount bump.
    pub(crate) async fn post_generate(
        &self,
        url: &str,
        request_body: &bytes::Bytes,
        streaming: bool,
    ) -> Result<ProviderHttpResponse, CallerError> {
        match &self.auth {
            auth @ (ProviderAuth::Key(_) | ProviderAuth::PerRequest { .. }) => {
                let api_key = auth.request_key()?;
                let builder = || {
                    let request = self
                        .client
                        .post(url)
                        .header("content-type", "application/json")
                        .header("x-goog-api-key", api_key.as_ref())
                        .body(request_body.clone());
                    if streaming {
                        request.timeout(STREAM_TIMEOUT)
                    } else {
                        request
                    }
                };
                // Streaming goes through the same retry policy: the status
                // is known before any body bytes stream, so a 429/5xx at
                // request-open retries with backoff instead of killing the
                // session turn.
                let response = send_with_retry(&self.client, builder, MAX_RETRIES).await?;
                Ok(ProviderHttpResponse::Direct(response))
            }
            ProviderAuth::ClientEgress { kind } => {
                let headers = vec![("content-type".to_string(), "application/json".to_string())];
                // The relay ships the request as owned frames — one copy
                // at this boundary, accepted (egress `fetch` takes Vec).
                crate::credential_egress::fetch(kind, "POST", url, headers, request_body.to_vec())
                    .await
                    .map(ProviderHttpResponse::Egress)
                    .map_err(CallerError::Provider)
            }
        }
    }
}

/// Map our role names to Gemini roles.
pub(crate) fn gemini_role(role: &str) -> &str {
    match role {
        "assistant" => "model",
        "user" | "developer" | "tool" => "user",
        _ => "user",
    }
}

/// Normalize common audio MIME aliases to canonical IANA media types for
/// Gemini `inlineData`. Strips optional parameters (such as `;codecs=opus`
/// from browser `MediaRecorder`) while passing standard `audio/*` types
/// through unchanged.
fn canonical_gemini_audio_mime(mime: &str) -> &str {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    if base.eq_ignore_ascii_case("audio/x-wav")
        || base.eq_ignore_ascii_case("audio/wave")
        || base.eq_ignore_ascii_case("audio/wav")
    {
        "audio/wav"
    } else if base.eq_ignore_ascii_case("audio/mp3") || base.eq_ignore_ascii_case("audio/mpeg") {
        "audio/mpeg"
    } else if base.eq_ignore_ascii_case("audio/m4a")
        || base.eq_ignore_ascii_case("audio/x-m4a")
        || base.eq_ignore_ascii_case("audio/mp4")
    {
        "audio/mp4"
    } else if base.eq_ignore_ascii_case("audio/ogg") {
        "audio/ogg"
    } else if base.eq_ignore_ascii_case("audio/flac") {
        "audio/flac"
    } else if base.eq_ignore_ascii_case("audio/aac") {
        "audio/aac"
    } else if base.eq_ignore_ascii_case("audio/webm") {
        "audio/webm"
    } else {
        base
    }
}

#[async_trait]
impl ChatProvider for GeminiProvider {
    /// The one request build: contents assembly, systemInstruction, and a
    /// single serialization straight to shared bytes. The snapshot, the
    /// first send, and every retry all derive from this build. The
    /// `stream` flag does not change the body — Gemini selects streaming
    /// by endpoint (`:streamGenerateContent?alt=sse`), not by a field.
    fn prepare_request(
        &self,
        messages: &[Message],
        stream: bool,
    ) -> Result<PreparedRequest, CallerError> {
        let _ = stream;
        let (system_text, mut request_body) = build_gemini_request_parts(messages, self);

        if let Some(ref sys) = system_text {
            request_body["systemInstruction"] = serde_json::json!({
                "parts": [{"text": sys}]
            });
        }

        Ok(PreparedRequest::new(
            "gemini.generate-content.request.v1",
            serde_json::to_vec(&request_body).map_err(CallerError::Json)?,
        ))
    }

    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, CallerError> {
        // Note: Gemini API uses implicit context caching. Requests with the same
        // prefix are automatically cached server-side. No explicit API changes needed.
        let prepared = self.prepare_request(messages, false)?;
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.endpoint, self.model
        );

        let response = self.post_generate(&url, &prepared.body, false).await?;

        if !response.status_success() {
            let status = response.status_line();
            let body = response.body_text().await;
            return Err(CallerError::Provider(format!(
                "{}: {}",
                status,
                mask_api_keys(&body)
            )));
        }

        let resp: serde_json::Value = response.json().await?;

        // Extract content from candidates[0].content.parts[]
        let mut text_parts = Vec::new();
        let mut tool_calls = Vec::new();
        let mut cu_calls = Vec::new();

        if let Some(parts) = resp
            .pointer("/candidates/0/content/parts")
            .and_then(|p| p.as_array())
        {
            for part in parts {
                if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                    text_parts.push(text.to_string());
                }
                if let Some(fc) = part.get("functionCall") {
                    let name = fc
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string();
                    let args_val = fc.get("args").cloned().unwrap_or(serde_json::json!({}));

                    // Check if this is a CU function call
                    if self.cu_enabled && GEMINI_CU_FUNCTIONS.contains(&name.as_str()) {
                        let (dw, dh) = self.cu_display.unwrap_or((1440, 900));
                        if let Some(action) = parse_gemini_cu_action(&name, &args_val, dw, dh) {
                            let id = format!("gemini_cu_{}", cu_calls.len());
                            cu_calls.push(crate::computer_use::CuToolCall {
                                call_id: id,
                                actions: vec![action],
                                metadata: crate::computer_use::CuCallMetadata::default(),
                            });
                        }
                    } else {
                        let args =
                            serde_json::to_string(&args_val).unwrap_or_else(|_| "{}".to_string());
                        let id = format!("gemini_call_{}", tool_calls.len());
                        tool_calls.push(ToolCall {
                            id: id.clone(),
                            call_id: id,
                            name,
                            arguments: args,
                        });
                    }
                }
            }
        }

        let content = text_parts.join("");

        // Extract usage
        let usage = resp
            .get("usageMetadata")
            .map(|u| {
                let prompt = u
                    .get("promptTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let completion = u
                    .get("candidatesTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let total = u
                    .get("totalTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(prompt + completion);
                let cached = u
                    .get("cachedContentTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                TokenUsage {
                    prompt_tokens: prompt,
                    completion_tokens: completion,
                    total_tokens: total,
                    cached_tokens: cached,
                    ..Default::default()
                }
            })
            .unwrap_or_default();

        Ok(ChatResponse {
            content,
            usage,
            reasoning_summary: None,
            reasoning_content: None,
            tool_calls,
            cu_calls,
            raw_output: None,
        })
    }

    fn name(&self) -> &str {
        "gemini"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn context_window(&self) -> u64 {
        self.context_window
    }

    fn max_output_tokens(&self) -> u64 {
        self.max_output_tokens
    }

    fn cu_enabled(&self) -> bool {
        self.cu_enabled
    }

    fn set_cu_enabled(&mut self, enabled: bool) {
        self.cu_enabled = enabled;
    }

    fn cu_display(&self) -> Option<(u32, u32)> {
        self.cu_display
    }

    fn set_cu_display(&mut self, dims: (u32, u32)) {
        self.cu_display = Some(dims);
    }

    fn tools(&self) -> Vec<ToolDefinition> {
        if self.use_tools {
            self.custom_tools
                .clone()
                .unwrap_or_else(crate::tools::all_tools)
        } else {
            vec![]
        }
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<ChatResponse, CallerError> {
        let prepared = self.prepare_request(messages, true)?;
        self.chat_stream_prepared(&prepared, on_event).await
    }

    async fn chat_stream_prepared(
        &self,
        prepared: &PreparedRequest,
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<ChatResponse, CallerError> {
        // Use streamGenerateContent endpoint
        let url = format!(
            "{}/v1beta/models/{}:streamGenerateContent?alt=sse",
            self.endpoint, self.model
        );

        let response = self.post_generate(&url, &prepared.body, true).await?;

        if !response.status_success() {
            let status = response.status_line();
            let body = response.body_text().await;
            return Err(CallerError::Provider(format!(
                "{}: {}",
                status,
                mask_api_keys(&body)
            )));
        }

        let mut fold = GeminiStreamFold::new(self.cu_enabled, self.cu_display);
        streaming::run_sse_stream(response, &mut fold, on_event)
            .await
            .map_err(streaming::StreamFailure::into_caller_error)?;
        let response = fold.finish();
        on_event(StreamEvent::Complete(response.clone()));
        Ok(response)
    }
}

/// The Gemini streamGenerateContent arm of the shared SSE driver: exactly
/// the per-chunk mutable state the old hand-rolled loop carried
/// (candidate parts, raw echo-back parts, last-chunk `usageMetadata`),
/// with the mechanics living in `provider::streaming`.
pub(crate) struct GeminiStreamFold {
    cu_enabled: bool,
    cu_display: Option<(u32, u32)>,
    json: streaming::EventJson,
    text_parts: Vec<String>,
    tool_calls: Vec<ToolCall>,
    cu_calls: Vec<crate::computer_use::CuToolCall>,
    raw_model_parts: Vec<serde_json::Value>,
    usage: TokenUsage,
}

impl GeminiStreamFold {
    pub(crate) fn new(cu_enabled: bool, cu_display: Option<(u32, u32)>) -> Self {
        Self {
            cu_enabled,
            cu_display,
            json: streaming::EventJson::new(),
            text_parts: Vec::new(),
            tool_calls: Vec::new(),
            cu_calls: Vec::new(),
            raw_model_parts: Vec::new(),
            usage: TokenUsage::default(),
        }
    }

    /// Assemble the final response after the stream ends.
    pub(crate) fn finish(self) -> ChatResponse {
        let content = self.text_parts.join("");
        // Store raw parts for echo-back (preserves thoughtSignature for
        // Gemini CU). Adjacent pure-text delta parts are coalesced first:
        // streaming produced one `{"text": …}` fragment per delta, and
        // echoing hundreds of them back in every subsequent request body
        // was pure wire/parse bloat.
        let raw_model_parts = coalesce_adjacent_text_parts(self.raw_model_parts);
        let raw_output = if !raw_model_parts.is_empty() {
            Some(raw_model_parts)
        } else {
            None
        };
        ChatResponse {
            content,
            usage: self.usage,
            reasoning_summary: None,
            reasoning_content: None,
            tool_calls: self.tool_calls,
            cu_calls: self.cu_calls,
            raw_output,
        }
    }
}

impl streaming::SseFold for GeminiStreamFold {
    fn on_data(
        &mut self,
        data: &str,
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<(), CallerError> {
        let Some(resp) = self.json.parse(data) else {
            return Ok(());
        };
        // Extract text and function calls from candidates
        if let Some(parts) = resp
            .pointer("/candidates/0/content/parts")
            .and_then(|p| p.as_array())
        {
            for part in parts {
                // Capture raw parts for verbatim echo-back (preserves thoughtSignature)
                self.raw_model_parts.push(part.clone());

                if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                    self.text_parts.push(text.to_string());
                    on_event(StreamEvent::Delta(text.to_string()));
                }
                if let Some(fc) = part.get("functionCall") {
                    let name = fc
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string();
                    let args_val = fc.get("args").cloned().unwrap_or(serde_json::json!({}));

                    if self.cu_enabled && GEMINI_CU_FUNCTIONS.contains(&name.as_str()) {
                        let (dw, dh) = self.cu_display.unwrap_or((1440, 900));
                        if let Some(action) = parse_gemini_cu_action(&name, &args_val, dw, dh) {
                            let id = format!("gemini_cu_{}", self.cu_calls.len());
                            self.cu_calls.push(crate::computer_use::CuToolCall {
                                call_id: id,
                                actions: vec![action],
                                metadata: crate::computer_use::CuCallMetadata::default(),
                            });
                        }
                    } else {
                        let args =
                            serde_json::to_string(&args_val).unwrap_or_else(|_| "{}".to_string());
                        let id = format!("gemini_call_{}", self.tool_calls.len());
                        self.tool_calls.push(ToolCall {
                            id: id.clone(),
                            call_id: id,
                            name,
                            arguments: args,
                        });
                    }
                }
            }
        }

        // Extract usage from the last chunk
        if let Some(u) = resp.get("usageMetadata") {
            let prompt = u
                .get("promptTokenCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let completion = u
                .get("candidatesTokenCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let total = u
                .get("totalTokenCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(prompt + completion);
            let cached = u
                .get("cachedContentTokenCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            self.usage = TokenUsage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: total,
                cached_tokens: cached,
                ..Default::default()
            };
        }
        Ok(())
    }
}

/// Merge runs of pure-text parts (objects whose only key is `"text"`) into
/// single parts. Streaming pushes one raw part per delta, so an echoed-back
/// model turn otherwise carries hundreds of one-word `{"text": …}`
/// fragments in every subsequent request. Parts with any other field
/// (`functionCall`, `thoughtSignature`, `inlineData`, …) are kept verbatim
/// and act as merge boundaries.
pub(crate) fn coalesce_adjacent_text_parts(
    parts: Vec<serde_json::Value>,
) -> Vec<serde_json::Value> {
    let is_pure_text = |part: &serde_json::Value| -> bool {
        part.as_object()
            .is_some_and(|obj| obj.len() == 1 && obj.get("text").is_some_and(|t| t.is_string()))
    };
    let mut out: Vec<serde_json::Value> = Vec::with_capacity(parts.len());
    for part in parts {
        if is_pure_text(&part) {
            if let Some(last) = out.last_mut() {
                if is_pure_text(last) {
                    let addition = part["text"].as_str().unwrap_or_default().to_string();
                    if let Some(serde_json::Value::String(text)) = last.get_mut("text") {
                        text.push_str(&addition);
                    }
                    continue;
                }
            }
        }
        out.push(part);
    }
    out
}

/// Build the Gemini request body (shared between streaming and
/// non-streaming): `(system_text, request_body)` with the transcript
/// already in `request_body["contents"]`.
pub(crate) fn build_gemini_request_parts(
    messages: &[Message],
    provider: &GeminiProvider,
) -> (Option<String>, serde_json::Value) {
    let system_text = messages
        .iter()
        .find(|m| m.role == "system")
        .map(|m| m.content.clone());

    let mut contents: Vec<serde_json::Value> = Vec::new();
    for m in messages {
        if m.role == "system" {
            continue;
        }
        let role = gemini_role(&m.role);
        if m.role == "tool" {
            if let (Some(ref _call_id), Some(ref tool_name)) = (&m.tool_call_id, &m.tool_name) {
                if m.is_cu_result {
                    // CU result: screenshot goes INSIDE functionResponse.parts (not as sibling)
                    let response_val = serde_json::json!({
                        "output": m.content,
                        "url": "desktop://local",
                    });
                    let mut fr = serde_json::json!({
                        "functionResponse": {
                            "name": tool_name,
                            "response": response_val,
                        }
                    });
                    if let Some(ref images) = m.images {
                        let fr_parts: Vec<serde_json::Value> = images
                            .iter()
                            .map(|img| {
                                serde_json::json!({
                                    "inlineData": {
                                        "mimeType": img.media_type,
                                        "data": img.data,
                                    }
                                })
                            })
                            .collect();
                        if !fr_parts.is_empty() {
                            fr["functionResponse"]["parts"] = serde_json::Value::Array(fr_parts);
                        }
                    }
                    contents.push(serde_json::json!({
                        "role": role,
                        "parts": [fr],
                    }));
                } else {
                    let response_val: serde_json::Value = serde_json::from_str(&m.content)
                        .unwrap_or(serde_json::json!({
                            "output": m.content,
                        }));
                    contents.push(serde_json::json!({
                        "role": role,
                        "parts": [{
                            "functionResponse": {
                                "name": tool_name,
                                "response": response_val,
                            }
                        }]
                    }));
                    if let Some(ref images) = m.images {
                        let mut parts = vec![serde_json::json!({
                            "text": "Screenshot from the previous tool call:",
                        })];
                        for img in images {
                            parts.push(serde_json::json!({
                                "inlineData": {
                                    "mimeType": img.media_type,
                                    "data": img.data,
                                }
                            }));
                        }
                        contents.push(serde_json::json!({
                            "role": "user",
                            "parts": parts,
                        }));
                    }
                }
                continue;
            }
        }
        if m.role == "assistant" {
            if let Some(ref tcs) = m.tool_calls {
                // Use raw_output if available (preserves thoughtSignature for Gemini CU)
                if let Some(ref raw) = m.raw_output {
                    contents.push(serde_json::json!({
                        "role": role,
                        "parts": raw,
                    }));
                    continue;
                }
                let mut parts = Vec::new();
                if !m.content.is_empty() {
                    parts.push(serde_json::json!({"text": m.content}));
                }
                for tc in tcs {
                    let args: serde_json::Value =
                        serde_json::from_str(&tc.arguments).unwrap_or(serde_json::json!({}));
                    parts.push(serde_json::json!({
                        "functionCall": {
                            "name": tc.name,
                            "args": args,
                        }
                    }));
                }
                contents.push(serde_json::json!({
                    "role": role,
                    "parts": parts,
                }));
                continue;
            }
        }
        if m.role == "user" && (m.images.is_some() || m.audio.is_some()) {
            let images = m.images.as_deref().unwrap_or(&[]);
            let audio = m.audio.as_deref().unwrap_or(&[]);
            let mut parts = Vec::with_capacity(1 + images.len() + audio.len());
            if !m.content.is_empty() || (images.is_empty() && audio.is_empty()) {
                parts.push(serde_json::json!({"text": m.content}));
            }
            for img in images {
                parts.push(serde_json::json!({
                    "inlineData": {
                        "mimeType": img.media_type,
                        "data": img.data,
                    }
                }));
            }
            for aud in audio {
                parts.push(serde_json::json!({
                    "inlineData": {
                        "mimeType": canonical_gemini_audio_mime(&aud.media_type),
                        "data": aud.data,
                    }
                }));
            }
            contents.push(serde_json::json!({
                "role": role,
                "parts": parts,
            }));
            continue;
        }
        contents.push(serde_json::json!({
            "role": role,
            "parts": [{"text": m.content}]
        }));
    }

    let mut request_body = serde_json::json!({
        "generationConfig": {
            "maxOutputTokens": provider.max_output_tokens,
        }
    });
    // Move the contents tree into the body: `json!({"contents": contents})`
    // serialized a deep copy of the whole transcript (base64 screenshots
    // included) that every caller then dropped.
    request_body["contents"] = serde_json::Value::Array(contents);

    let has_func_tools = provider.use_tools;
    let has_cu = provider.cu_enabled;
    if has_func_tools || has_cu {
        let mut tools_arr = Vec::new();
        if has_func_tools {
            let defs = provider.tools();
            let func_decls: Vec<serde_json::Value> = defs.iter().map(|t| t.to_gemini()).collect();
            tools_arr.push(serde_json::json!({
                "functionDeclarations": func_decls,
            }));
        }
        if has_cu {
            // Gemini v1beta only supports ENVIRONMENT_BROWSER for computer_use.
            // No display_size field is available — the model infers dimensions
            // from screenshot resolution and uses normalized 0-999 coordinates.
            tools_arr.push(serde_json::json!({
                "computer_use": {
                    "environment": "ENVIRONMENT_BROWSER"
                }
            }));
        }
        request_body["tools"] = serde_json::Value::Array(tools_arr);
    }

    (system_text, request_body)
}

/// CU function names used by Gemini's computer_use tool.
pub(crate) const GEMINI_CU_FUNCTIONS: &[&str] = &[
    "click_at",
    "type_text_at",
    "hover_at",
    "scroll_document",
    "scroll_at",
    "key_combination",
    "navigate",
    "go_back",
    "go_forward",
    "search",
    "open_web_browser",
    "wait_5_seconds",
    "drag_and_drop",
];

/// Parse a Gemini CU function call into a CuAction.
/// Gemini uses 0-999 normalized coordinates; they are converted to pixels here.
pub(crate) fn parse_gemini_cu_action(
    name: &str,
    args: &serde_json::Value,
    display_width: u32,
    display_height: u32,
) -> Option<crate::computer_use::CuAction> {
    use crate::computer_use::*;

    let coord = |xk: &str, yk: &str| -> Option<(i32, i32)> {
        let nx = args.get(xk)?.as_i64()? as i32;
        let ny = args.get(yk)?.as_i64()? as i32;
        Some(normalized_to_pixels(nx, ny, display_width, display_height))
    };

    match name {
        "click_at" => {
            let (x, y) = coord("x", "y")?;
            Some(CuAction::Click {
                x,
                y,
                button: MouseButton::Left,
            })
        }
        "type_text_at" => {
            let (x, y) = coord("x", "y")?;
            let text = args.get("text")?.as_str()?.to_string();
            let press_enter = args
                .get("press_enter")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // Click to focus, then type
            // We return just the Type action; the click is handled by the executor
            // Actually, return Click + Type as separate actions is complex.
            // For simplicity, just return Type and let caller handle focus.
            let mut result_text = text;
            if press_enter {
                result_text.push('\n');
            }
            // First click to position, then type. We'll do this as a Click action
            // followed by a Type action at the agent loop level.
            // For now, just return Type — the model already positions via click_at.
            let _ = (x, y); // coordinates ignored; model handles focus separately
            Some(CuAction::Type { text: result_text })
        }
        "hover_at" => {
            let (x, y) = coord("x", "y")?;
            Some(CuAction::MoveMouse { x, y })
        }
        "scroll_document" | "scroll_at" => {
            let dir_str = args.get("direction")?.as_str()?;
            let direction = match dir_str {
                "up" => ScrollDirection::Up,
                "down" => ScrollDirection::Down,
                "left" => ScrollDirection::Left,
                "right" => ScrollDirection::Right,
                _ => return None,
            };
            let amount = args.get("magnitude").and_then(|v| v.as_i64()).unwrap_or(3) as i32;
            let (x, y) = if name == "scroll_at" {
                coord("x", "y").unwrap_or((display_width as i32 / 2, display_height as i32 / 2))
            } else {
                (display_width as i32 / 2, display_height as i32 / 2)
            };
            Some(CuAction::Scroll {
                x,
                y,
                direction,
                amount,
            })
        }
        "key_combination" => {
            let keys = args.get("keys")?.as_str()?.to_string();
            Some(CuAction::Key { key: keys })
        }
        "wait_5_seconds" => Some(CuAction::Wait { ms: 5000 }),
        "drag_and_drop" => {
            let (sx, sy) = coord("x", "y")?;
            let (ex, ey) = coord("destination_x", "destination_y")?;
            Some(CuAction::Drag {
                start_x: sx,
                start_y: sy,
                end_x: ex,
                end_y: ey,
            })
        }
        // Browser-like navigation actions — mapped to keyboard shortcuts / xdg-open
        "navigate" => {
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("about:blank");
            // Type the URL into the address bar via xdg-open (best-effort)
            Some(CuAction::Key {
                key: format!("xdg-open {}", url),
            })
        }
        "open_web_browser" => {
            // No-op screenshot — the model wants to see the screen
            Some(CuAction::Screenshot)
        }
        "go_back" => Some(CuAction::Key {
            key: "alt+Left".to_string(),
        }),
        "go_forward" => Some(CuAction::Key {
            key: "alt+Right".to_string(),
        }),
        "search" => Some(CuAction::Key {
            key: "ctrl+l".to_string(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{AudioData, ImageData, Message};

    #[test]
    fn canonical_gemini_audio_mime_normalizes_aliases() {
        assert_eq!(canonical_gemini_audio_mime("audio/x-wav"), "audio/wav");
        assert_eq!(canonical_gemini_audio_mime("audio/wave"), "audio/wav");
        assert_eq!(canonical_gemini_audio_mime("audio/mp3"), "audio/mpeg");
        assert_eq!(canonical_gemini_audio_mime("audio/m4a"), "audio/mp4");
        assert_eq!(canonical_gemini_audio_mime("audio/x-m4a"), "audio/mp4");
        assert_eq!(
            canonical_gemini_audio_mime("audio/webm;codecs=opus"),
            "audio/webm"
        );
        assert_eq!(canonical_gemini_audio_mime("audio/flac"), "audio/flac");
    }

    #[test]
    fn build_gemini_request_inlines_user_audio_and_images() {
        let provider = GeminiProvider::new_plain(
            "test-key".to_string(),
            "gemini-2.5-pro".to_string(),
            128_000,
            8192,
        );
        let messages = vec![Message {
            role: "user".to_string(),
            content: "listen to this".to_string(),
            images: Some(vec![ImageData {
                media_type: "image/png".to_string(),
                data: "IMGDATA".to_string(),
            }]),
            audio: Some(vec![AudioData {
                media_type: "audio/x-wav".to_string(),
                data: "AUDDATA".to_string(),
                name: Some("take.wav".to_string()),
            }]),
            ..Default::default()
        }];
        let (_, body) = build_gemini_request_parts(&messages, &provider);
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["text"], "listen to this");
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["inlineData"]["data"], "IMGDATA");
        assert_eq!(parts[2]["inlineData"]["mimeType"], "audio/wav");
        assert_eq!(parts[2]["inlineData"]["data"], "AUDDATA");
    }
}
