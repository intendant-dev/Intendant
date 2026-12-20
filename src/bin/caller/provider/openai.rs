//! The OpenAI provider: Responses-API request/response types, request-part
//! assembly, the streaming and non-streaming ChatProvider impl, and
//! computer-use action parsing.

use super::*;

// --- OpenAI (Responses API) ---

const OPENAI_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
pub(crate) const CHATGPT_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const INTENDANT_USER_AGENT: &str = concat!("intendant/", env!("CARGO_PKG_VERSION"));

#[derive(Clone)]
pub(crate) enum OpenAIAuth {
    ApiKey(ProviderAuth),
    ChatGpt,
}

impl From<ProviderAuth> for OpenAIAuth {
    fn from(auth: ProviderAuth) -> Self {
        Self::ApiKey(auth)
    }
}

impl From<String> for OpenAIAuth {
    fn from(api_key: String) -> Self {
        Self::ApiKey(ProviderAuth::Key(api_key))
    }
}

#[derive(Serialize)]
pub(crate) struct OpenAIResponsesRequest {
    model: String,
    input: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stream: bool,
}

/// Fields required by the ChatGPT Codex Responses transport but not by the
/// metered platform API. Keeping a distinct wire wrapper makes the old API-key
/// serialization byte-for-byte stable.
#[derive(Serialize)]
struct OpenAIChatGptResponsesRequest {
    #[serde(flatten)]
    base: OpenAIResponsesRequest,
    tool_choice: &'static str,
    parallel_tool_calls: bool,
    store: bool,
    include: Vec<&'static str>,
    prompt_cache_key: String,
}

#[derive(Clone, Copy)]
enum OpenAIWireAuth<'a> {
    ApiKey(&'a str),
    ChatGpt(&'a crate::openai_chatgpt_auth::ChatGptRequestAuth),
}

#[derive(Serialize, Clone)]
pub(crate) struct ReasoningConfig {
    pub(crate) effort: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) summary: Option<String>,
}

/// Build a Responses API message input item.
pub(crate) fn openai_message_item(role: &str, content: &str) -> serde_json::Value {
    serde_json::json!({
        "role": role,
        "content": content,
    })
}

/// Build a Responses API function_call_output input item.
pub(crate) fn openai_function_call_output(call_id: &str, output: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "function_call_output",
        "call_id": call_id,
        "output": output,
    })
}

/// Parse an OpenAI computer_call action into a CuAction.
pub(crate) fn parse_openai_cu_action(
    action: &serde_json::Value,
) -> Option<crate::computer_use::CuAction> {
    use crate::computer_use::*;

    let action_type = action.get("type")?.as_str()?;
    let x = || action.get("x").and_then(|v| v.as_i64()).map(|v| v as i32);
    let y = || action.get("y").and_then(|v| v.as_i64()).map(|v| v as i32);

    match action_type {
        "screenshot" => Some(CuAction::Screenshot),
        "click" => {
            let button = match action.get("button").and_then(|v| v.as_str()) {
                Some("right") => MouseButton::Right,
                Some("middle") => MouseButton::Middle,
                _ => MouseButton::Left,
            };
            Some(CuAction::Click {
                x: x()?,
                y: y()?,
                button,
            })
        }
        "double_click" => Some(CuAction::DoubleClick {
            x: x()?,
            y: y()?,
            button: MouseButton::Left,
        }),
        "type" => {
            let text = action.get("text")?.as_str()?.to_string();
            Some(CuAction::Type { text })
        }
        "keypress" => {
            let keys = action.get("keys")?.as_array()?;
            let key = keys
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join("+");
            Some(CuAction::Key { key })
        }
        "scroll" => {
            let scroll_x = action.get("scroll_x").and_then(|v| v.as_i64()).unwrap_or(0);
            let scroll_y = action.get("scroll_y").and_then(|v| v.as_i64()).unwrap_or(0);
            let (direction, amount) = if scroll_y < 0 {
                (ScrollDirection::Up, (-scroll_y) as i32)
            } else if scroll_y > 0 {
                (ScrollDirection::Down, scroll_y as i32)
            } else if scroll_x < 0 {
                (ScrollDirection::Left, (-scroll_x) as i32)
            } else {
                (ScrollDirection::Right, scroll_x.max(1) as i32)
            };
            // Convert pixel scroll to click counts (roughly 120px per notch)
            let clicks = (amount / 120).max(1);
            Some(CuAction::Scroll {
                x: x()?,
                y: y()?,
                direction,
                amount: clicks,
            })
        }
        "drag" => {
            let path = action.get("path")?.as_array()?;
            let start = path.first()?;
            let end = path.last()?;
            Some(CuAction::Drag {
                start_x: start.get("x")?.as_i64()? as i32,
                start_y: start.get("y")?.as_i64()? as i32,
                end_x: end.get("x")?.as_i64()? as i32,
                end_y: end.get("y")?.as_i64()? as i32,
            })
        }
        "move" => Some(CuAction::MoveMouse { x: x()?, y: y()? }),
        "wait" => {
            let ms = action.get("ms").and_then(|v| v.as_u64()).unwrap_or(1000);
            Some(CuAction::Wait { ms })
        }
        _ => None,
    }
}

#[derive(Deserialize)]
pub(crate) struct OpenAIResponsesResponse {
    output_text: Option<String>,
    output: Option<Vec<ResponsesOutputItem>>,
    usage: Option<ResponsesUsage>,
}

#[derive(Deserialize)]
pub(crate) struct ResponsesOutputItem {
    #[serde(rename = "type")]
    item_type: Option<String>,
    content: Option<Vec<ResponsesContentItem>>,
    summary: Option<Vec<ResponsesSummaryItem>>,
    // function_call fields (type="function_call")
    /// Item ID (fc_-prefixed), used when echoing function_call back in input.
    id: Option<String>,
    /// Correlation key (call_-prefixed), used for function_call_output.
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    // computer_call fields (type="computer_call")
    actions: Option<Vec<serde_json::Value>>,
    pending_safety_checks: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
pub(crate) struct ResponsesContentItem {
    #[serde(rename = "type")]
    item_type: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ResponsesSummaryItem {
    text: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ResponsesUsage {
    input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    /// Cached input tokens (subset of input_tokens). OpenAI Responses API
    /// returns this in `input_tokens_details.cached_tokens`.
    #[serde(default)]
    input_tokens_details: Option<ResponsesInputTokenDetails>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesInputTokenDetails {
    #[serde(default)]
    cached_tokens: u64,
    /// GPT-5.6+ prompt tokens written to cache this request.
    #[serde(default)]
    cache_write_tokens: u64,
}

impl ResponsesUsage {
    fn into_token_usage(self) -> TokenUsage {
        let details = self
            .input_tokens_details
            .unwrap_or(ResponsesInputTokenDetails {
                cached_tokens: 0,
                cache_write_tokens: 0,
            });
        TokenUsage {
            prompt_tokens: self.input_tokens,
            completion_tokens: self.output_tokens,
            total_tokens: self.total_tokens,
            cached_tokens: details.cached_tokens,
            cache_creation_tokens: details.cache_write_tokens,
            // GPT-5.6's explicit prompt cache currently has a 30-minute TTL.
            cache_ttl_seconds: (details.cache_write_tokens > 0).then_some(30 * 60),
            ..Default::default()
        }
    }
}

pub struct OpenAIProvider {
    client: Client,
    auth: OpenAIAuth,
    model: String,
    context_window: u64,
    max_output_tokens: u64,
    reasoning: Option<ReasoningConfig>,
    use_tools: bool,
    custom_tools: Option<Vec<ToolDefinition>>,
    /// When true, include native computer-use tool in API requests.
    pub cu_enabled: bool,
    /// Display dimensions for CU (width, height).
    pub cu_display: Option<(u32, u32)>,
    /// Stable request identities for ChatGPT routing and explicit prompt
    /// caching. They are transport metadata, not provider conversation ids.
    request_session_id: String,
    request_thread_id: String,
}

impl OpenAIProvider {
    pub fn new(
        auth: impl Into<OpenAIAuth>,
        model: String,
        context_window: u64,
        max_output_tokens: u64,
    ) -> Self {
        let reasoning = resolve_reasoning(&model);

        Self {
            client: api_client(),
            auth: auth.into(),
            model,
            context_window,
            max_output_tokens,
            reasoning,
            use_tools: true,
            custom_tools: None,
            cu_enabled: false,
            cu_display: None,
            request_session_id: uuid::Uuid::new_v4().to_string(),
            request_thread_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    #[allow(dead_code)]
    pub fn new_plain(
        auth: impl Into<OpenAIAuth>,
        model: String,
        context_window: u64,
        max_output_tokens: u64,
    ) -> Self {
        Self {
            client: api_client(),
            auth: auth.into(),
            model,
            context_window,
            max_output_tokens,
            reasoning: None,
            use_tools: false,
            custom_tools: None,
            cu_enabled: false,
            cu_display: None,
            request_session_id: uuid::Uuid::new_v4().to_string(),
            request_thread_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    pub fn new_with_tools(
        auth: impl Into<OpenAIAuth>,
        model: String,
        context_window: u64,
        max_output_tokens: u64,
        tools: Vec<ToolDefinition>,
    ) -> Self {
        Self {
            client: api_client(),
            auth: auth.into(),
            model,
            context_window,
            max_output_tokens,
            reasoning: None,
            use_tools: true,
            custom_tools: Some(tools),
            cu_enabled: false,
            cu_display: None,
            request_session_id: uuid::Uuid::new_v4().to_string(),
            request_thread_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    fn is_chatgpt_transport(&self) -> bool {
        matches!(self.auth, OpenAIAuth::ChatGpt)
    }

    fn request_builder(
        &self,
        prepared: &PreparedRequest,
        auth: OpenAIWireAuth<'_>,
        streaming: bool,
    ) -> reqwest::RequestBuilder {
        let builder = match auth {
            OpenAIWireAuth::ApiKey(api_key) => self
                .client
                .post(OPENAI_RESPONSES_URL)
                .header("Authorization", format!("Bearer {api_key}"))
                .header("content-type", "application/json"),
            OpenAIWireAuth::ChatGpt(auth) => self
                .client
                .post(CHATGPT_RESPONSES_URL)
                .bearer_auth(&auth.access_token)
                .header("ChatGPT-Account-Id", &auth.account_id)
                .header("originator", "intendant")
                .header("User-Agent", INTENDANT_USER_AGENT)
                .header("session-id", &self.request_session_id)
                .header("thread-id", &self.request_thread_id)
                .header("x-client-request-id", &self.request_thread_id)
                .header("accept", "text/event-stream")
                .header("content-type", "application/json"),
        };
        let builder = if streaming {
            builder.timeout(STREAM_TIMEOUT)
        } else {
            builder
        };
        builder.body(prepared.body.clone())
    }

    async fn send_prepared(
        &self,
        prepared: &PreparedRequest,
        streaming: bool,
    ) -> Result<reqwest::Response, CallerError> {
        match &self.auth {
            OpenAIAuth::ApiKey(auth) => {
                let api_key = auth.request_key()?;
                send_with_retry(
                    &self.client,
                    || {
                        self.request_builder(
                            prepared,
                            OpenAIWireAuth::ApiKey(api_key.as_ref()),
                            streaming,
                        )
                    },
                    MAX_RETRIES,
                )
                .await
            }
            OpenAIAuth::ChatGpt => {
                let auth = crate::openai_chatgpt_auth::request_auth().await?;
                let response = send_with_retry(
                    &self.client,
                    || {
                        self.request_builder(
                            prepared,
                            OpenAIWireAuth::ChatGpt(&auth),
                            /*streaming*/ true,
                        )
                    },
                    MAX_RETRIES,
                )
                .await?;
                if response.status() != reqwest::StatusCode::UNAUTHORIZED {
                    return Ok(response);
                }

                // Match the native Codex recovery shape: a 401 gets one
                // forced refresh and one replay. Access-token-only custody
                // leases fail closed here and ask the custodian to reconnect.
                let refreshed =
                    crate::openai_chatgpt_auth::request_auth_after_unauthorized(&auth.access_token)
                        .await?;
                send_with_retry(
                    &self.client,
                    || {
                        self.request_builder(
                            prepared,
                            OpenAIWireAuth::ChatGpt(&refreshed),
                            /*streaming*/ true,
                        )
                    },
                    MAX_RETRIES,
                )
                .await
            }
        }
    }
}

#[async_trait]
impl ChatProvider for OpenAIProvider {
    /// The one request build: part assembly and a single serialization
    /// straight to shared bytes. The snapshot, the first send, and every
    /// retry all derive from this build.
    fn prepare_request(
        &self,
        messages: &[Message],
        stream: bool,
    ) -> Result<PreparedRequest, CallerError> {
        let (instructions, mut input, tools) = build_openai_request_parts(messages, self);
        let chatgpt = self.is_chatgpt_transport();
        if chatgpt {
            // ChatGPT requests are explicitly `store:false`; provider-issued
            // response item ids therefore are not durable references. Keep
            // call_id and encrypted reasoning content, but clear top-level
            // item ids exactly as Codex does before echo-back.
            for item in &mut input {
                if let Some(object) = item.as_object_mut() {
                    object.remove("id");
                }
            }
        }
        let parallel_tool_calls = tools.as_ref().is_some_and(|tools| !tools.is_empty());
        let request = OpenAIResponsesRequest {
            model: self.model.clone(),
            input,
            instructions,
            // The ChatGPT Codex endpoint chooses the model's subscription
            // ceiling; sending the metered API cap changes model behavior.
            max_output_tokens: (!chatgpt).then_some(self.max_output_tokens),
            reasoning: self.reasoning.clone(),
            tools,
            // The ChatGPT Codex Responses service is an SSE transport.
            stream: stream || chatgpt,
        };
        let (format, body) = if chatgpt {
            let request = OpenAIChatGptResponsesRequest {
                base: request,
                tool_choice: "auto",
                parallel_tool_calls,
                store: false,
                include: vec!["reasoning.encrypted_content"],
                // Codex scopes prompt caching to the session while the
                // x-client-request-id follows the thread id.
                prompt_cache_key: self.request_session_id.clone(),
            };
            (
                "openai.chatgpt.responses.request.v1",
                serde_json::to_vec(&request).map_err(CallerError::Json)?,
            )
        } else {
            (
                "openai.responses.request.v1",
                serde_json::to_vec(&request).map_err(CallerError::Json)?,
            )
        };
        Ok(PreparedRequest::new(format, body))
    }

    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, CallerError> {
        // Note: OpenAI Responses API uses automatic prompt caching for prompts
        // longer than 1024 tokens. No explicit API changes are needed — caching
        // is applied server-side and reported via usage.prompt_tokens_details.
        let prepared = self.prepare_request(messages, false)?;
        if self.is_chatgpt_transport() {
            // Presence/probe callers use `chat()` rather than the streaming
            // trait method. The subscription endpoint still speaks SSE, so
            // fold it silently into the same ChatResponse.
            return self.chat_stream_prepared(&prepared, &|_| {}).await;
        }
        let response = self.send_prepared(&prepared, /*streaming*/ false).await?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(CallerError::Provider(format!(
                "{}: {}",
                status,
                mask_api_keys(&body)
            )));
        }

        // Parse the body once; the typed view and the raw echo-back items
        // both project from the same DOM (this used to re-tokenize the
        // full body a second time).
        let body: serde_json::Value =
            serde_json::from_str(&response.text().await.map_err(CallerError::http)?)?;
        // Capture raw output items for verbatim echo-back (reasoning + function_call items)
        let raw_output = body.get("output").and_then(|o| o.as_array()).cloned();
        let resp: OpenAIResponsesResponse = serde_json::from_value(body)?;

        // Extract function_call and computer_call items from the output array
        let mut tool_calls = Vec::new();
        let mut cu_calls = Vec::new();
        if let Some(ref output_items) = resp.output {
            for item in output_items {
                match item.item_type.as_deref() {
                    Some("function_call") => {
                        if let (Some(call_id), Some(name), Some(arguments)) =
                            (&item.call_id, &item.name, &item.arguments)
                        {
                            tool_calls.push(ToolCall {
                                id: item.id.clone().unwrap_or_else(|| call_id.clone()),
                                call_id: call_id.clone(),
                                name: name.clone(),
                                arguments: arguments.clone(),
                            });
                        }
                    }
                    Some("computer_call") if self.cu_enabled => {
                        if let Some(call_id) = &item.call_id {
                            let actions = item
                                .actions
                                .as_ref()
                                .map(|arr| arr.iter().filter_map(parse_openai_cu_action).collect())
                                .unwrap_or_default();
                            let safety = item.pending_safety_checks.clone().unwrap_or_default();
                            cu_calls.push(crate::computer_use::CuToolCall {
                                call_id: call_id.clone(),
                                actions,
                                metadata: crate::computer_use::CuCallMetadata {
                                    pending_safety_checks: safety,
                                    ..Default::default()
                                },
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        // Prefer output_text, fall back to digging into output array.
        // When tool calls are present, text content is optional.
        let content = resp
            .output_text
            .or_else(|| {
                resp.output.as_ref().and_then(|items| {
                    items.iter().find_map(|item| {
                        item.content
                            .as_ref()
                            .and_then(|contents| contents.iter().find_map(|c| c.text.clone()))
                    })
                })
            })
            .unwrap_or_default();

        let usage = resp
            .usage
            .map(ResponsesUsage::into_token_usage)
            .unwrap_or_default();

        // Extract reasoning summary and full content if present in Responses output.
        let reasoning_summary = resp.output.as_ref().and_then(|items| {
            let parts: Vec<String> = items
                .iter()
                .filter(|item| item.item_type.as_deref() == Some("reasoning"))
                .flat_map(|item| {
                    if let Some(summary) = &item.summary {
                        summary
                            .iter()
                            .filter_map(|s| s.text.clone())
                            .collect::<Vec<String>>()
                    } else if let Some(content) = &item.content {
                        content
                            .iter()
                            .filter(|c| {
                                c.item_type
                                    .as_deref()
                                    .is_some_and(|t| t.contains("summary"))
                            })
                            .filter_map(|c| c.text.clone())
                            .collect::<Vec<String>>()
                    } else {
                        Vec::new()
                    }
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        });

        // Extract full reasoning content (all text from reasoning items, not just summaries).
        let reasoning_content = resp.output.as_ref().and_then(|items| {
            let parts: Vec<String> = items
                .iter()
                .filter(|item| item.item_type.as_deref() == Some("reasoning"))
                .flat_map(|item| {
                    let mut texts = Vec::new();
                    if let Some(content) = &item.content {
                        for c in content {
                            if let Some(text) = &c.text {
                                texts.push(text.clone());
                            }
                        }
                    }
                    texts
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        });

        Ok(ChatResponse {
            content,
            usage,
            reasoning_summary,
            reasoning_content,
            tool_calls,
            cu_calls,
            raw_output,
        })
    }

    fn name(&self) -> &str {
        "openai"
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

    fn reasoning_effort(&self) -> Option<String> {
        self.reasoning.as_ref().map(|r| r.effort.clone())
    }

    fn cu_enabled(&self) -> bool {
        self.cu_enabled
    }

    fn set_cu_enabled(&mut self, enabled: bool) {
        // The ChatGPT Codex Responses service accepts the ordinary function
        // tool surface, but rejects the platform API's native `computer`
        // tool. Regular native sessions request CU opportunistically, so
        // degrade that transport to function tools instead of failing the
        // entire first model turn.
        self.cu_enabled = enabled && !self.is_chatgpt_transport();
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
        // Same retry policy as non-streaming: the status is known before any
        // body bytes stream, so a 429/5xx at request-open retries with
        // backoff instead of killing the session turn.
        let response = self.send_prepared(prepared, /*streaming*/ true).await?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(CallerError::Provider(format!(
                "{}: {}",
                status,
                mask_api_keys(&body)
            )));
        }

        let mut fold = OpenAIStreamFold::new(self.cu_enabled);
        streaming::run_sse_stream(ProviderHttpResponse::Direct(response), &mut fold, on_event)
            .await
            .map_err(streaming::StreamFailure::into_caller_error)?;
        let response = fold.finish();
        on_event(StreamEvent::Complete(response.clone()));
        Ok(response)
    }
}

/// The OpenAI Responses-API arm of the shared SSE driver: exactly the
/// per-event mutable state the old hand-rolled loop carried (pending
/// function calls by output index, raw echo-back items, usage from
/// `response.completed`), with the mechanics living in
/// `provider::streaming`.
pub(crate) struct OpenAIStreamFold {
    cu_enabled: bool,
    json: streaming::EventJson,
    text_parts: Vec<String>,
    tool_calls: Vec<ToolCall>,
    cu_calls: Vec<crate::computer_use::CuToolCall>,
    raw_output_items: Vec<serde_json::Value>,
    usage: TokenUsage,
    reasoning_summary_parts: Vec<String>,
    /// Never populated by the streaming vocabulary (full reasoning
    /// content only arrives on the non-streaming path); kept so the final
    /// assembly matches the old loop field-for-field.
    reasoning_content_parts: Vec<String>,
    /// In-progress function calls by output index.
    pending_tools: std::collections::HashMap<usize, ToolCall>,
}

impl OpenAIStreamFold {
    pub(crate) fn new(cu_enabled: bool) -> Self {
        Self {
            cu_enabled,
            json: streaming::EventJson::new(),
            text_parts: Vec::new(),
            tool_calls: Vec::new(),
            cu_calls: Vec::new(),
            raw_output_items: Vec::new(),
            usage: TokenUsage::default(),
            reasoning_summary_parts: Vec::new(),
            reasoning_content_parts: Vec::new(),
            pending_tools: std::collections::HashMap::new(),
        }
    }

    /// Assemble the final response after the stream ends.
    pub(crate) fn finish(mut self) -> ChatResponse {
        // Flush any remaining pending tool calls
        let mut remaining_indices: Vec<usize> = self.pending_tools.keys().copied().collect();
        remaining_indices.sort();
        for idx in remaining_indices {
            if let Some(tc) = self.pending_tools.remove(&idx) {
                self.tool_calls.push(tc);
            }
        }

        let content = self.text_parts.join("");
        let reasoning_summary = if self.reasoning_summary_parts.is_empty() {
            None
        } else {
            Some(self.reasoning_summary_parts.join("\n"))
        };
        let reasoning_content = if self.reasoning_content_parts.is_empty() {
            None
        } else {
            Some(self.reasoning_content_parts.join(""))
        };
        let raw_output = if self.raw_output_items.is_empty() {
            None
        } else {
            Some(self.raw_output_items)
        };

        ChatResponse {
            content,
            usage: self.usage,
            reasoning_summary,
            reasoning_content,
            tool_calls: self.tool_calls,
            cu_calls: self.cu_calls,
            raw_output,
        }
    }
}

impl streaming::SseFold for OpenAIStreamFold {
    fn on_data(
        &mut self,
        data: &str,
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<(), CallerError> {
        let Some(event) = self.json.parse(data) else {
            return Ok(());
        };
        let event_type = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match event_type {
            "response.output_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(|d| d.as_str()) {
                    self.text_parts.push(delta.to_string());
                    on_event(StreamEvent::Delta(delta.to_string()));
                }
            }
            "response.output_item.added" => {
                // Track raw output items
                if let Some(item) = event.get("item") {
                    self.raw_output_items.push(item.clone());
                    let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if item_type == "function_call" {
                        let idx = event
                            .get("output_index")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as usize;
                        let id = item
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let call_id = item
                            .get("call_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        self.pending_tools.insert(
                            idx,
                            ToolCall {
                                id,
                                call_id,
                                name,
                                arguments: String::new(),
                            },
                        );
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let idx = event
                    .get("output_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                if let Some(delta) = event.get("delta").and_then(|d| d.as_str()) {
                    if let Some(tc) = self.pending_tools.get_mut(&idx) {
                        tc.arguments.push_str(delta);
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let idx = event
                    .get("output_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                if let Some(tc) = self.pending_tools.remove(&idx) {
                    self.tool_calls.push(tc);
                }
            }
            "response.output_item.done" => {
                // Update raw output with final item
                if let Some(item) = event.get("item") {
                    let idx = event
                        .get("output_index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize;
                    if idx < self.raw_output_items.len() {
                        self.raw_output_items[idx] = item.clone();
                    }
                    let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    // Parse computer_call items
                    if item_type == "computer_call" && self.cu_enabled {
                        if let Some(call_id) = item.get("call_id").and_then(|v| v.as_str()) {
                            let actions = item
                                .get("actions")
                                .and_then(|a| a.as_array())
                                .map(|arr| arr.iter().filter_map(parse_openai_cu_action).collect())
                                .unwrap_or_default();
                            let safety = item
                                .get("pending_safety_checks")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            self.cu_calls.push(crate::computer_use::CuToolCall {
                                call_id: call_id.to_string(),
                                actions,
                                metadata: crate::computer_use::CuCallMetadata {
                                    pending_safety_checks: safety,
                                    ..Default::default()
                                },
                            });
                        }
                    }
                    // Extract reasoning summary
                    if item_type == "reasoning" {
                        if let Some(summary) = item.get("summary").and_then(|s| s.as_array()) {
                            for s in summary {
                                if let Some(text) = s.get("text").and_then(|t| t.as_str()) {
                                    self.reasoning_summary_parts.push(text.to_string());
                                }
                            }
                        }
                    }
                }
            }
            "response.completed" => {
                if let Some(resp) = event.get("response") {
                    if let Some(u) = resp.get("usage") {
                        self.usage.prompt_tokens =
                            u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                        self.usage.completion_tokens =
                            u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                        self.usage.total_tokens = u
                            .get("total_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(self.usage.prompt_tokens + self.usage.completion_tokens);
                        self.usage.cached_tokens = u
                            .get("input_tokens_details")
                            .and_then(|d| d.get("cached_tokens"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        self.usage.cache_creation_tokens = u
                            .get("input_tokens_details")
                            .and_then(|d| d.get("cache_write_tokens"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        self.usage.cache_ttl_seconds =
                            (self.usage.cache_creation_tokens > 0).then_some(30 * 60);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Build a Responses API `input_audio` part from an [`crate::conversation::AudioData`]
/// attachment. OpenAI natively accepts `"wav"` and `"mp3"`; other audio
/// containers are opportunistically transcoded to 24 kHz mono WAV via
/// `ffmpeg`. If `ffmpeg` is missing or fails, returns `None` so the request
/// still succeeds with the stored-path prelude already present in `m.content`.
fn openai_input_audio_part(aud: &crate::conversation::AudioData) -> Option<serde_json::Value> {
    let base_mime = aud
        .media_type
        .split(';')
        .next()
        .unwrap_or(&aud.media_type)
        .trim()
        .to_ascii_lowercase();
    let (format_str, b64_data): (&str, std::borrow::Cow<'_, str>) = match base_mime.as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" => {
            ("wav", std::borrow::Cow::Borrowed(&aud.data))
        }
        "audio/mpeg" | "audio/mp3" => ("mp3", std::borrow::Cow::Borrowed(&aud.data)),
        other => {
            let wav_b64 = transcode_audio_base64_to_wav(&aud.data, other)?;
            ("wav", std::borrow::Cow::Owned(wav_b64))
        }
    };
    Some(serde_json::json!({
        "type": "input_audio",
        "input_audio": {
            "data": b64_data.as_ref(),
            "format": format_str,
        }
    }))
}

/// Opportunistically transcode base64-encoded non-WAV/MP3 audio into 24 kHz
/// mono WAV via `ffmpeg`. Writes to a seekable temp file so container formats
/// whose metadata sits at the tail (such as MP4/M4A) decode reliably without
/// pipe deadlocks.
fn transcode_audio_base64_to_wav(b64: &str, base_mime: &str) -> Option<String> {
    use base64::Engine as _;
    use std::io::Write as _;

    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    if raw.is_empty() {
        return None;
    }
    let suffix = match base_mime {
        "audio/ogg" => ".ogg",
        "audio/flac" => ".flac",
        "audio/webm" => ".webm",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => ".m4a",
        "audio/aac" => ".aac",
        _ => ".audio",
    };
    let mut input = tempfile::Builder::new().suffix(suffix).tempfile().ok()?;
    input.write_all(&raw).ok()?;
    input.flush().ok()?;

    let output = std::process::Command::new("ffmpeg")
        .arg("-y")
        .arg("-v")
        .arg("error")
        .arg("-i")
        .arg(input.path())
        .args(["-ar", "24000", "-ac", "1", "-f", "wav", "pipe:1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    Some(base64::engine::general_purpose::STANDARD.encode(&output.stdout))
}

/// Build OpenAI request parts (shared between streaming and non-streaming).
pub(crate) fn build_openai_request_parts(
    messages: &[Message],
    provider: &OpenAIProvider,
) -> (
    Option<String>,
    Vec<serde_json::Value>,
    Option<Vec<serde_json::Value>>,
) {
    let instructions = messages
        .iter()
        .find(|m| m.role == "system")
        .map(|m| m.content.clone());

    let input: Vec<serde_json::Value> = messages
        .iter()
        .filter(|m| m.role != "system")
        .flat_map(|m| {
            let mut items = Vec::new();
            if m.role == "assistant" && m.tool_calls.is_some() {
                if let Some(ref raw) = m.raw_output {
                    items.extend(raw.iter().cloned());
                    return items;
                }
                if let Some(ref tcs) = m.tool_calls {
                    if !m.content.is_empty() {
                        items.push(openai_message_item(&m.role, &m.content));
                    }
                    for tc in tcs {
                        items.push(serde_json::json!({
                            "type": "function_call",
                            "id": tc.id,
                            "call_id": tc.call_id,
                            "name": tc.name,
                            "arguments": tc.arguments,
                        }));
                    }
                    return items;
                }
            }
            if m.role == "tool" {
                if let Some(ref call_id) = m.tool_call_id {
                    if m.is_cu_result {
                        // Native CU result: computer_call_output format.
                        // CU images are preserved by strip_old_images so
                        // the screenshot should always be present.
                        let screenshot = m.images.as_ref().and_then(|imgs| imgs.first());
                        let mut output_item = serde_json::json!({
                            "type": "computer_call_output",
                            "call_id": call_id,
                        });
                        if let Some(img) = screenshot {
                            output_item["output"] = serde_json::json!({
                                "type": "computer_screenshot",
                                "image_url": format!("data:{};base64,{}", img.media_type, img.data),
                            });
                        }
                        items.push(output_item);
                    } else {
                        items.push(openai_function_call_output(call_id, &m.content));
                        if let Some(ref images) = m.images {
                            let mut content_parts = vec![serde_json::json!({
                                "type": "input_text",
                                "text": "Screenshot from the previous tool call:",
                            })];
                            for img in images {
                                content_parts.push(serde_json::json!({
                                    "type": "input_image",
                                    "image_url": format!("data:{};base64,{}", img.media_type, img.data),
                                }));
                            }
                            items.push(serde_json::json!({
                                "role": "user",
                                "content": content_parts,
                            }));
                        }
                    }
                    return items;
                }
            }
            // User messages with images or audio: multipart content
            if m.role == "user" && (m.images.is_some() || m.audio.is_some()) {
                let images = m.images.as_deref().unwrap_or(&[]);
                let audio = m.audio.as_deref().unwrap_or(&[]);
                let mut content_parts = Vec::with_capacity(1 + images.len() + audio.len());
                if !m.content.is_empty() || (images.is_empty() && audio.is_empty()) {
                    content_parts.push(serde_json::json!({
                        "type": "input_text",
                        "text": m.content,
                    }));
                }
                for img in images {
                    content_parts.push(serde_json::json!({
                        "type": "input_image",
                        "image_url": format!("data:{};base64,{}", img.media_type, img.data),
                    }));
                }
                for aud in audio {
                    if let Some(part) = openai_input_audio_part(aud) {
                        content_parts.push(part);
                    }
                }
                if content_parts.is_empty() {
                    content_parts.push(serde_json::json!({
                        "type": "input_text",
                        "text": m.content,
                    }));
                }
                items.push(serde_json::json!({
                    "role": "user",
                    "content": content_parts,
                }));
                return items;
            }
            items.push(openai_message_item(&m.role, &m.content));
            items
        })
        .collect();

    let mut tools_vec: Vec<serde_json::Value> = Vec::new();
    if provider.use_tools {
        let defs = provider.tools();
        tools_vec.extend(defs.iter().map(|t| t.to_openai()));
    }
    if provider.cu_enabled {
        tools_vec.push(serde_json::json!({
            "type": "computer"
        }));
    }
    let tools = if tools_vec.is_empty() {
        None
    } else {
        Some(tools_vec)
    };

    (instructions, input, tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{AudioData, Message};

    #[test]
    fn build_openai_request_emits_input_audio_for_wav_and_mp3() {
        let provider =
            OpenAIProvider::new_plain("test-key".to_string(), "gpt-5.4".to_string(), 128_000, 8192);
        let messages = vec![Message {
            role: "user".to_string(),
            content: "check these takes".to_string(),
            audio: Some(vec![
                AudioData {
                    media_type: "audio/x-wav".to_string(),
                    data: "V0FW".to_string(),
                    name: Some("take1.wav".to_string()),
                },
                AudioData {
                    media_type: "audio/mpeg".to_string(),
                    data: "TVAz".to_string(),
                    name: Some("take2.mp3".to_string()),
                },
            ]),
            ..Default::default()
        }];
        let (_, input, _) = build_openai_request_parts(&messages, &provider);
        let content = input[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[0]["text"], "check these takes");
        assert_eq!(content[1]["type"], "input_audio");
        assert_eq!(content[1]["input_audio"]["format"], "wav");
        assert_eq!(content[1]["input_audio"]["data"], "V0FW");
        assert_eq!(content[2]["type"], "input_audio");
        assert_eq!(content[2]["input_audio"]["format"], "mp3");
        assert_eq!(content[2]["input_audio"]["data"], "TVAz");
    }
}
