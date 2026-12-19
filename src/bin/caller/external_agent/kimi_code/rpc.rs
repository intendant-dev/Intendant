//! Authenticated helpers for Kimi 0.27-0.29's reflected agent RPCs.
//!
//! Kimi's v1 REST facade intentionally exposes a conservative subset of the
//! underlying agent services. Kimi 0.27 exposes its bearer-authenticated
//! dispatcher at `/api/v2`; 0.28+ moved reflection behind the loopback-only,
//! opt-in `/api/v1/debug` surface. Keep that boundary private here: callers get
//! typed, allowlisted helpers rather than a user-controlled service or method
//! name. The authenticated channel catalog negotiates the small service moves
//! made by Kimi 0.29 without weakening any capability.

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::CallerError;

use super::wire::{component, external};

const MAIN_AGENT_ID: &str = "main";
const AGENT_GOAL_SERVICE: &str = "agentGoalService";
const AGENT_PROMPT_SERVICE: &str = "agentPromptService";
const AGENT_PROFILE_SERVICE: &str = "agentProfileService";
const AGENT_RPC_SERVICE: &str = "agentRPCService";
const MODEL_CATALOG_SERVICE: &str = "modelCatalogService";
const MODEL_RESOLVER_SERVICE: &str = "modelResolver";
const KIMI_RPC_RESPONSE_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KimiRpcSurface {
    LegacyV2,
    DebugV1,
}

impl KimiRpcSurface {
    fn base_path(self) -> &'static str {
        match self {
            Self::LegacyV2 => "/api/v2",
            Self::DebugV1 => "/api/v1/debug",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetActiveToolsCall {
    AgentRpc,
    ProfileUpdate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClearContextCall {
    AgentRpc,
    PromptService,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListModelsCall {
    ModelCatalog,
    ModelResolver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KimiRpcMethodSet {
    set_active_tools: SetActiveToolsCall,
    clear_context: ClearContextCall,
    list_models: ListModelsCall,
}

impl KimiRpcMethodSet {
    const LEGACY: Self = Self {
        set_active_tools: SetActiveToolsCall::AgentRpc,
        clear_context: ClearContextCall::AgentRpc,
        list_models: ListModelsCall::ModelCatalog,
    };
}

/// Native Kimi goal limits. Kimi 0.27-0.29 enforce all three in the goal
/// service; omitted fields leave the corresponding existing limit unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KimiGoalBudgetLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token_budget: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) turn_budget: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) wall_clock_budget_ms: Option<u64>,
}

impl KimiGoalBudgetLimits {
    fn is_empty(&self) -> bool {
        self.token_budget.is_none()
            && self.turn_budget.is_none()
            && self.wall_clock_budget_ms.is_none()
    }
}

/// One tool from `IAgentRPCService.getTools`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct KimiRpcTool {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) active: bool,
    pub(crate) source: String,
}

/// Kimi's current model-facing context for one exact agent.
///
/// This is the native `AgentRPCService.getContext` payload, not a
/// reconstruction from the durable wire transcript. `tokenCount` is Kimi's
/// measured prefix count and can therefore legitimately be zero before the
/// first provider response.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KimiRpcContext {
    pub(crate) history: Vec<Value>,
    pub(crate) token_count: u64,
}

/// One configured model alias from Kimi's app-scoped model catalog.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct KimiRpcModel {
    pub(crate) provider: String,
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    pub(crate) max_context_size: u64,
    #[serde(default)]
    pub(crate) capabilities: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) support_efforts: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) default_effort: Option<String>,
}

/// Result of switching one live agent to a configured model alias.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KimiRpcSetModelResult {
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) provider_name: Option<String>,
}

/// Non-sensitive agent profile facts returned by `IAgentProfileService.data`.
///
/// Unknown fields are deliberately discarded: the response also contains the
/// full system prompt, which this adapter must not retain or accidentally log.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub(crate) struct KimiRpcProfile {
    #[serde(default)]
    pub(crate) model_alias: Option<String>,
    #[serde(default)]
    pub(crate) profile_name: Option<String>,
    #[serde(default)]
    pub(crate) thinking_level: Option<String>,
    #[serde(default)]
    pub(crate) active_tool_names: Option<Vec<String>>,
}

#[derive(Clone)]
pub(crate) struct KimiRpcApi {
    client: reqwest::Client,
    origin: String,
    token: String,
    surface: KimiRpcSurface,
    methods: KimiRpcMethodSet,
}

impl KimiRpcApi {
    /// Kimi 0.27's always-mounted `/api/v2` surface.
    pub(crate) fn new(origin: String, token: String) -> Result<Self, CallerError> {
        Self::with_surface(origin, token, KimiRpcSurface::LegacyV2)
    }

    /// Kimi 0.28+'s opt-in, loopback-only `/api/v1/debug` surface.
    pub(crate) fn new_debug(origin: String, token: String) -> Result<Self, CallerError> {
        Self::with_surface(origin, token, KimiRpcSurface::DebugV1)
    }

    fn with_surface(
        origin: String,
        token: String,
        surface: KimiRpcSurface,
    ) -> Result<Self, CallerError> {
        let origin = normalize_loopback_origin(&origin)?;
        let client = reqwest::Client::builder()
            // Never send the private loopback bearer or RPC payloads through
            // an ambient HTTP(S)_PROXY configured for ordinary egress.
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| external(format!("failed to build Kimi RPC HTTP client: {error}")))?;
        Ok(Self {
            client,
            origin,
            token,
            surface,
            methods: KimiRpcMethodSet::LEGACY,
        })
    }

    /// Fail closed unless the reflected service surface contains every typed
    /// operation this adapter uses. Kimi 0.29 kept the semantics but moved
    /// three operations to their owning domain services, so choose those
    /// targets from the authenticated catalog rather than from a version
    /// string.
    pub(crate) async fn validate_required_methods(&mut self) -> Result<(), CallerError> {
        let catalog_path = format!("{}/channels", self.surface.base_path());
        let channels = self
            .request_path(Method::GET, &catalog_path, None, "channels")
            .await?;
        let channels = channels
            .as_array()
            .ok_or_else(|| external("Kimi RPC channels returned a malformed catalog"))?;
        for (service, methods) in [
            (
                AGENT_GOAL_SERVICE,
                &["getGoal", "markComplete", "setBudgetLimits"][..],
            ),
            (AGENT_RPC_SERVICE, &["getTools", "getContext"][..]),
            (AGENT_PROFILE_SERVICE, &["data", "setModel"][..]),
        ] {
            for method in methods {
                require_catalog_method(channels, service, method)?;
            }
        }

        let set_active_tools = if catalog_has_method(channels, AGENT_RPC_SERVICE, "setActiveTools")?
        {
            SetActiveToolsCall::AgentRpc
        } else if catalog_has_method(channels, AGENT_PROFILE_SERVICE, "update")? {
            SetActiveToolsCall::ProfileUpdate
        } else {
            return Err(external(
                "Kimi RPC catalog omitted an active-tool mutation method",
            ));
        };
        let clear_context = if catalog_has_method(channels, AGENT_RPC_SERVICE, "clearContext")? {
            ClearContextCall::AgentRpc
        } else if catalog_has_method(channels, AGENT_PROMPT_SERVICE, "clear")? {
            // Kimi's former AgentRPC.clearContext delegated to this exact
            // method, which clears pending/active prompts and model context.
            ClearContextCall::PromptService
        } else {
            return Err(external("Kimi RPC catalog omitted a context-clear method"));
        };
        let list_models = if catalog_has_method(channels, MODEL_CATALOG_SERVICE, "listModels")? {
            ListModelsCall::ModelCatalog
        } else if catalog_has_method(channels, MODEL_RESOLVER_SERVICE, "listModels")? {
            ListModelsCall::ModelResolver
        } else {
            return Err(external(
                "Kimi RPC catalog omitted a configured-model listing method",
            ));
        };
        self.methods = KimiRpcMethodSet {
            set_active_tools,
            clear_context,
            list_models,
        };
        Ok(())
    }

    /// Read the main agent's native goal snapshot.
    ///
    /// `IAgentGoalService.getGoal()` returns `{ goal: GoalSnapshot | null }`.
    pub(crate) async fn goal_snapshot(
        &self,
        session_id: &str,
    ) -> Result<Option<Value>, CallerError> {
        let value = self
            .call_agent(
                session_id,
                MAIN_AGENT_ID,
                AGENT_GOAL_SERVICE,
                "getGoal",
                serde_json::json!([]),
            )
            .await?;
        let object = value
            .as_object()
            .ok_or_else(|| external("Kimi agentGoalService.getGoal returned a malformed result"))?;
        match object.get("goal") {
            Some(Value::Null) => Ok(None),
            Some(goal @ Value::Object(_)) => Ok(Some(goal.clone())),
            Some(_) | None => Err(external(
                "Kimi agentGoalService.getGoal omitted a valid goal field",
            )),
        }
    }

    /// Mark an active native goal complete as the operator.
    ///
    /// Kimi returns the terminal snapshot, then clears its internal standing
    /// goal. `null` means there was no active goal to complete.
    pub(crate) async fn mark_goal_complete(
        &self,
        session_id: &str,
        reason: Option<&str>,
    ) -> Result<Option<Value>, CallerError> {
        let reason = reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(|reason| serde_json::json!({ "reason": reason }))
            .unwrap_or_else(|| serde_json::json!({}));
        let value = self
            .call_agent(
                session_id,
                MAIN_AGENT_ID,
                AGENT_GOAL_SERVICE,
                "markComplete",
                serde_json::json!([reason, "user"]),
            )
            .await?;
        match value {
            Value::Null => Ok(None),
            Value::Object(_) => Ok(Some(value)),
            _ => Err(external(
                "Kimi agentGoalService.markComplete returned a malformed result",
            )),
        }
    }

    /// Set one or more native goal budgets as the operator.
    ///
    /// The returned snapshot includes Kimi's effective limits, remaining
    /// budget, and reached flags. If a new limit is already exhausted, Kimi
    /// immediately transitions the goal to `blocked`.
    pub(crate) async fn set_goal_budget_limits(
        &self,
        session_id: &str,
        limits: KimiGoalBudgetLimits,
    ) -> Result<Value, CallerError> {
        if limits.is_empty() {
            return Err(external("at least one Kimi goal budget limit is required"));
        }
        let value = self
            .call_agent(
                session_id,
                MAIN_AGENT_ID,
                AGENT_GOAL_SERVICE,
                "setBudgetLimits",
                serde_json::json!([{ "budgetLimits": limits }, "user"]),
            )
            .await?;
        if !value.is_object() {
            return Err(external(
                "Kimi agentGoalService.setBudgetLimits returned a malformed result",
            ));
        }
        Ok(value)
    }

    /// Replace the active-tool name set for one live Kimi agent.
    ///
    /// An empty list deliberately disables every optional tool. Kimi persists
    /// this profile mutation in the agent's wire journal.
    pub(crate) async fn set_active_tools(
        &self,
        session_id: &str,
        agent_id: &str,
        names: &[String],
    ) -> Result<(), CallerError> {
        let (service, method, argument) = match self.methods.set_active_tools {
            SetActiveToolsCall::AgentRpc => (
                AGENT_RPC_SERVICE,
                "setActiveTools",
                serde_json::json!({ "names": names }),
            ),
            SetActiveToolsCall::ProfileUpdate => (
                AGENT_PROFILE_SERVICE,
                "update",
                serde_json::json!({ "activeToolNames": names }),
            ),
        };
        self.call_agent(session_id, agent_id, service, method, argument)
            .await
            .and_then(expect_null_rpc_result)
    }

    /// Read the active/inactive state of every registered tool for one agent.
    pub(crate) async fn tools(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> Result<Vec<KimiRpcTool>, CallerError> {
        let value = self
            .call_agent(
                session_id,
                agent_id,
                AGENT_RPC_SERVICE,
                "getTools",
                serde_json::json!({}),
            )
            .await?;
        serde_json::from_value(value)
            .map_err(|error| external(format!("Kimi agentRPCService.getTools malformed: {error}")))
    }

    /// Read the current, post-compaction model context of one exact agent.
    pub(crate) async fn context(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> Result<KimiRpcContext, CallerError> {
        let value = self
            .call_agent(
                session_id,
                agent_id,
                AGENT_RPC_SERVICE,
                "getContext",
                serde_json::json!({}),
            )
            .await?;
        serde_json::from_value(value).map_err(|error| {
            external(format!(
                "Kimi agentRPCService.getContext malformed: {error}"
            ))
        })
    }

    /// Read profile facts, including the persisted active-tool base.
    pub(crate) async fn profile(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> Result<KimiRpcProfile, CallerError> {
        let value = self
            .call_agent(
                session_id,
                agent_id,
                AGENT_PROFILE_SERVICE,
                "data",
                serde_json::json!([]),
            )
            .await?;
        serde_json::from_value(value).map_err(|error| {
            external(format!(
                "Kimi agentProfileService.data returned malformed profile facts: {error}"
            ))
        })
    }

    /// List configured model aliases without changing Kimi's global default.
    ///
    /// The catalog lets `/fast` discover a real `*-highspeed` companion for
    /// the current model rather than guessing or silently changing providers.
    pub(crate) async fn models(&self) -> Result<Vec<KimiRpcModel>, CallerError> {
        let (service, method) = match self.methods.list_models {
            ListModelsCall::ModelCatalog => (MODEL_CATALOG_SERVICE, "listModels"),
            ListModelsCall::ModelResolver => (MODEL_RESOLVER_SERVICE, "listModels"),
        };
        let value = self
            .call_core(service, method, serde_json::json!([]))
            .await?;
        serde_json::from_value(value)
            .map_err(|error| external(format!("Kimi {service}.{method} malformed: {error}")))
    }

    /// Switch one live Kimi agent to an already configured model alias.
    ///
    /// This is intentionally narrower than profile `bind`/`update`: it cannot
    /// replace the system prompt, working directory, profile, or tool set.
    pub(crate) async fn set_model(
        &self,
        session_id: &str,
        agent_id: &str,
        alias: &str,
    ) -> Result<KimiRpcSetModelResult, CallerError> {
        let alias = alias.trim();
        if alias.is_empty() {
            return Err(external("Kimi model alias must not be empty"));
        }
        let value = self
            .call_agent(
                session_id,
                agent_id,
                AGENT_PROFILE_SERVICE,
                "setModel",
                serde_json::json!(alias),
            )
            .await?;
        let result: KimiRpcSetModelResult = serde_json::from_value(value).map_err(|error| {
            external(format!(
                "Kimi agentProfileService.setModel returned a malformed result: {error}"
            ))
        })?;
        if result.model != alias {
            return Err(external(format!(
                "Kimi agentProfileService.setModel returned model {:?} after requesting {:?}",
                result.model, alias
            )));
        }
        Ok(result)
    }

    /// Destructively clear one agent's conversation context.
    ///
    /// This is Kimi's native context-clear operation. It is not equivalent to
    /// Codex `memory/reset`, which clears a separate persistent-memory plane.
    pub(crate) async fn clear_context(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> Result<(), CallerError> {
        let (service, method, argument) = match self.methods.clear_context {
            ClearContextCall::AgentRpc => {
                (AGENT_RPC_SERVICE, "clearContext", serde_json::json!({}))
            }
            ClearContextCall::PromptService => {
                (AGENT_PROMPT_SERVICE, "clear", serde_json::json!([]))
            }
        };
        self.call_agent(session_id, agent_id, service, method, argument)
            .await
            .and_then(expect_null_rpc_result)
    }

    async fn call_agent(
        &self,
        session_id: &str,
        agent_id: &str,
        service: &'static str,
        method: &'static str,
        argument: Value,
    ) -> Result<Value, CallerError> {
        let base = self.surface.base_path();
        self.call_path(
            &format!(
                "{base}/session/{}/agent/{}/{}/{}",
                component(session_id),
                component(agent_id),
                component(service),
                component(method)
            ),
            service,
            method,
            argument,
        )
        .await
    }

    async fn call_core(
        &self,
        service: &'static str,
        method: &'static str,
        argument: Value,
    ) -> Result<Value, CallerError> {
        let base = self.surface.base_path();
        self.call_path(
            &format!("{base}/{}/{}", component(service), component(method)),
            service,
            method,
            argument,
        )
        .await
    }

    async fn call_path(
        &self,
        path: &str,
        service: &'static str,
        method: &'static str,
        argument: Value,
    ) -> Result<Value, CallerError> {
        self.request_path(
            Method::POST,
            path,
            Some(&argument),
            &format!("{service}.{method}"),
        )
        .await
    }

    async fn request_path(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        operation: &str,
    ) -> Result<Value, CallerError> {
        let authorization =
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", self.token))
                .map_err(|_| external("Kimi server token contains invalid header bytes"))?;
        let mut request = self
            .client
            .request(method, format!("{}{}", self.origin, path))
            .header(reqwest::header::AUTHORIZATION, authorization)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| external(format!("Kimi RPC request failed: {error}")))?;
        decode_rpc_response(response, operation).await
    }
}

fn catalog_has_method(
    channels: &[Value],
    service: &str,
    method: &str,
) -> Result<bool, CallerError> {
    let Some(channel) = channels
        .iter()
        .find(|channel| channel.get("name").and_then(Value::as_str) == Some(service))
    else {
        return Ok(false);
    };
    let advertised = channel
        .get("methods")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            external(format!(
                "Kimi RPC catalog returned malformed methods for {service}"
            ))
        })?;
    Ok(advertised.iter().any(|candidate| {
        candidate.get("name").and_then(Value::as_str) == Some(method)
            && candidate.get("kind").and_then(Value::as_str) == Some("method")
    }))
}

fn require_catalog_method(
    channels: &[Value],
    service: &str,
    method: &str,
) -> Result<(), CallerError> {
    if catalog_has_method(channels, service, method)? {
        Ok(())
    } else {
        Err(external(format!(
            "Kimi RPC catalog omitted required method {service}.{method}"
        )))
    }
}

fn expect_null_rpc_result(value: Value) -> Result<(), CallerError> {
    if value.is_null() {
        Ok(())
    } else {
        Err(external("Kimi void RPC returned a non-null result"))
    }
}

async fn decode_rpc_response(
    mut response: reqwest::Response,
    operation: &str,
) -> Result<Value, CallerError> {
    let status = response.status();
    if response
        .content_length()
        .is_some_and(|length| length > KIMI_RPC_RESPONSE_LIMIT as u64)
    {
        return Err(external(format!(
            "Kimi RPC response for {operation} exceeds the {} byte limit",
            KIMI_RPC_RESPONSE_LIMIT
        )));
    }
    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or_default()
            .min(KIMI_RPC_RESPONSE_LIMIT),
    );
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| external(format!("failed to read Kimi RPC response: {error}")))?
    {
        if bytes.len().saturating_add(chunk.len()) > KIMI_RPC_RESPONSE_LIMIT {
            return Err(external(format!(
                "Kimi RPC response for {operation} exceeds the {} byte limit",
                KIMI_RPC_RESPONSE_LIMIT
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    let envelope: Value = serde_json::from_slice(&bytes).map_err(|error| {
        external(format!(
            "Kimi RPC returned non-JSON for {operation} (HTTP {status}): {error}"
        ))
    })?;
    if status.is_success() && envelope.get("code").and_then(Value::as_i64) == Some(0) {
        return Ok(envelope.get("data").cloned().unwrap_or(Value::Null));
    }
    let wire_message = envelope
        .get("msg")
        .or_else(|| envelope.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("request rejected");
    let wire_code = envelope
        .get("code")
        .map(Value::to_string)
        .unwrap_or_else(|| "unknown".to_string());
    Err(external(format!(
        "Kimi {operation} failed (HTTP {}, code {}): {}",
        status.as_u16(),
        wire_code,
        wire_message
    )))
}

fn normalize_loopback_origin(origin: &str) -> Result<String, CallerError> {
    let url = reqwest::Url::parse(origin)
        .map_err(|error| external(format!("invalid Kimi server origin: {error}")))?;
    let host = url.host_str().unwrap_or_default();
    if !matches!(host, "127.0.0.1" | "::1" | "localhost") {
        return Err(external(
            "refusing non-loopback Kimi server origin for supervised session",
        ));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(external("unsupported Kimi server URL scheme"));
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| external("Kimi server origin has no port"))?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Ok(format!("{}://{}:{}", url.scheme(), host, port))
}
