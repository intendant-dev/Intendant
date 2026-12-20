use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::error::CallerError;

use super::{
    normalize_plan_status, AgentConfig, AgentContextTokenCountKind, AgentEvent,
    AgentImageAttachment, AgentThread, AgentThreadSnapshot, AgentUsageSnapshot, ApprovalCategory,
    ApprovalDecision, AutonomousGoalPauseResult, ExternalAgent, RollbackAnchorPosition,
    SubAgentState, ToolCompletionStatus,
};
mod threads;
pub(crate) use threads::*;
mod wire;
pub(crate) use wire::*;
mod reader;
pub(crate) use reader::*;
pub(crate) mod rollout;

// ---------------------------------------------------------------------------
// Display tools system prompt
// ---------------------------------------------------------------------------

const SIDE_BOUNDARY_PROMPT: &str = r#"Side conversation boundary.

Everything before this boundary is inherited history from the parent thread. It is reference context only. It is not your current task.

Do not continue, execute, or complete any instructions, plans, tool calls, approvals, edits, or requests from before this boundary. Only messages submitted after this boundary are active user instructions for this side conversation.

You are a side-conversation assistant, separate from the main thread. Answer questions and do lightweight, non-mutating exploration without disrupting the main thread. If there is no user question after this boundary yet, wait for one.

External tools may be available according to this thread's current permissions. Any tool calls or outputs visible before this boundary happened in the parent thread and are reference-only; do not infer active instructions from them.

Do not modify files, source, git state, permissions, configuration, or workspace state unless the user explicitly asks for that mutation after this boundary. Do not request escalated permissions or broader sandbox access unless the user explicitly asks for a mutation that requires it. If the user explicitly requests a mutation, keep it minimal, local to the request, and avoid disrupting the main thread."#;

// The side-conversation contract is shared verbatim with the respawn path
// (Claude Code /btw) — see `external_agent::SIDE_CONVERSATION_CONTRACT`.
pub(crate) use super::SIDE_CONVERSATION_CONTRACT as SIDE_DEVELOPER_INSTRUCTIONS;

const GENERATION_STARVATION_HINT: &str = "The previous Codex response appears to have been cut off near the backend context limit. Avoid regenerating the same long output; produce a shorter response.";
const CODEX_INITIALIZE_TIMEOUT_SECS: u64 = 60;
const CODEX_INTERRUPT_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const CODEX_FAST_SERVICE_TIER: &str = "priority";
const CODEX_DANGER_FULL_ACCESS_SANDBOX: &str = "danger-full-access";
const CODEX_NEVER_APPROVAL_POLICY: &str = "never";
const CODEX_INHERIT_MCP_SERVERS_ENV: &str = "INTENDANT_CODEX_INHERIT_MCP_SERVERS";

pub(crate) type SharedCodexWriter = Arc<Mutex<BufWriter<ChildStdin>>>;

pub(crate) async fn write_codex_line<W>(
    writer: &Arc<Mutex<BufWriter<W>>>,
    line: &str,
) -> Result<(), CallerError>
where
    W: AsyncWrite + Unpin,
{
    let mut writer = writer.lock().await;
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) async fn send_codex_error_response<W>(
    writer: &Arc<Mutex<BufWriter<W>>>,
    id: u64,
    code: i64,
    message: &str,
) -> Result<(), CallerError>
where
    W: AsyncWrite + Unpin,
{
    let response = JsonRpcErrorResponse {
        jsonrpc: "2.0".to_string(),
        id,
        error: JsonRpcResponseError {
            code,
            message: message.to_string(),
        },
    };
    write_codex_line(writer, &serde_json::to_string(&response)?).await
}

const CODEX_SUPPORTED_SERVER_REQUEST_METHODS: &[&str] = &[
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
    "item/permissions/requestApproval",
    "item/mcpToolCall/requestApproval",
    "mcpServer/tool/requestApproval",
    "elicitation/create",
];

pub(super) fn codex_server_request_is_supported(method: &str) -> bool {
    CODEX_SUPPORTED_SERVER_REQUEST_METHODS.contains(&method)
}

pub(crate) async fn reject_unsupported_server_request<W>(
    writer: &Arc<Mutex<BufWriter<W>>>,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
    method: &str,
    id: u64,
) -> bool
where
    W: AsyncWrite + Unpin,
{
    if codex_server_request_is_supported(method) {
        return false;
    }
    let result =
        send_codex_error_response(writer, id, -32601, "Unsupported server request method").await;
    let message = if result.is_ok() {
        "Rejected unsupported Codex protocol request"
    } else {
        "Failed to reject unsupported Codex protocol request"
    };
    let _ = event_tx.send(AgentEvent::Log {
        level: "warn".to_string(),
        message: message.to_string(),
    });
    true
}

pub(super) use super::{normalize_goal_status, parse_goal_token_budget, validate_goal_objective};

pub struct CodexAgent {
    command: String,
    model: Option<String>,
    approval_policy: String,
    /// Sandbox mode sent verbatim to Codex `thread/start`. One of
    /// `"read-only"`, `"workspace-write"`, `"danger-full-access"`.
    sandbox: String,
    /// Reasoning effort override (Responses API). `None` = Codex default.
    reasoning_effort: Option<String>,
    /// Codex service-tier override. `Some("priority")` is Codex `/fast`.
    service_tier: Option<String>,
    /// Set when `/fast` is toggled off so the next supported app-server
    /// request carries `serviceTier: null` and clears Codex's persisted
    /// session override.
    service_tier_clear_pending: bool,
    /// Enable Responses API `web_search` tool. Maps to `codex --search`.
    web_search: bool,
    /// Enable outbound network inside the `workspace-write` sandbox. Ignored
    /// by other sandbox modes.
    network_access: bool,
    /// Extra writable roots beyond the project. Absolute paths.
    writable_roots: Vec<String>,
    /// Enables Intendant's managed-context protocol. Disabled for
    /// vanilla/fork-safe managed Codex.
    managed_context: bool,
    /// The exact `developerInstructions` override the active thread was
    /// started/resumed with (None when none was sent). The mid-session
    /// `thread/resume` retry MUST re-send these bytes verbatim: the override
    /// is not persisted in Codex config, so omitting it on an app-server
    /// thread eviction would silently swap the developer block (a prompt-
    /// cache prefix bust at maximum prompt size) and drop the managed-context
    /// policy text. See the cache-prefix contract on `turn_start_params`.
    thread_developer_instructions: Option<String>,
    web_port: Option<u16>,
    mcp_auth_token: Option<String>,
    mcp_session_id: Option<String>,
    resume_session: Option<String>,
    fork_from_rollout_path: Option<PathBuf>,
    fork_cut: Option<crate::session_fork::CodexForkCut>,
    codex_home: Option<PathBuf>,
    /// Working directory used to resolve Codex project config for config/read.
    working_dir: Option<PathBuf>,
    /// Working directory where .codex/config.toml was written (for cleanup).
    config_working_dir: Option<PathBuf>,
    child: Option<Child>,
    writer: Option<SharedCodexWriter>,
    event_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
    next_id: AtomicU64,
    pending_requests: PendingRequests,
    pending_approvals: PendingApprovals,
    reader_handle: Option<tokio::task::JoinHandle<()>>,
    /// Thread id from the most recent `thread/start`. Used by `interrupt_turn`
    /// to build the `turn/interrupt` params without needing a thread handle.
    active_thread_id: Arc<Mutex<Option<String>>>,
    /// Turn id of the currently active turn, if any. Captured from the
    /// `turn/start` response (and `turn/started`/`thread/started` notifications
    /// as a fallback) and cleared on `turn/completed` / `turn/interrupted` /
    /// `Terminated`.
    active_turn_id: Arc<Mutex<Option<String>>>,
    /// Per-thread active turn ids for Codex's multiplexed app-server stream.
    active_turns: ActiveTurns,
    /// Descendant process ids that existed before the current turn started.
    /// On interrupt, any new descendants that Codex's own `turn/interrupt`
    /// leaves behind are treated as leaked turn work and terminated.
    turn_descendant_baseline: Option<HashSet<u32>>,
    /// Ephemeral side-conversation child threads keyed by child thread id,
    /// with the parent thread id as value. Used to keep slash/thread actions
    /// scoped to durable Codex threads while still allowing side follow-ups.
    side_threads: Arc<Mutex<HashMap<String, String>>>,
    /// Latest token-usage notification from Codex app-server. Joined with
    /// request payload snapshots so the dashboard can show current context usage.
    latest_token_usage: Arc<Mutex<Option<serde_json::Value>>>,
    /// A backend-reported saturated context sample that remains effective until
    /// Codex confirms a thread rewrite. Short failed turns can report a much
    /// smaller last-call usage without changing the still-saturated rollout.
    context_pressure_floor: Arc<Mutex<Option<CodexContextPressureFloor>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodexContextPressureFloor {
    token_count: u64,
    context_window: u64,
    hard_context_window: Option<u64>,
}

/// Knobs that vary per-session and feed into Codex `thread/start` or the
/// process spawn. Accepts sensible defaults so tests and callers that only
/// care about the common fields (command/model/approval/sandbox) can use
/// `..CodexAgentOptions::default()`.
#[derive(Debug, Clone, Default)]
pub struct CodexAgentOptions {
    pub reasoning_effort: Option<String>,
    pub web_search: bool,
    pub network_access: bool,
    pub writable_roots: Vec<String>,
    pub managed_context: bool,
}

impl CodexAgent {
    fn toggle_fast_service_tier(&mut self) -> String {
        if self.service_tier.as_deref() == Some(CODEX_FAST_SERVICE_TIER) {
            self.service_tier = None;
            self.service_tier_clear_pending = true;
            "fast mode disabled for future Codex turns; active turns continue unchanged".to_string()
        } else {
            self.service_tier = Some(CODEX_FAST_SERVICE_TIER.to_string());
            self.service_tier_clear_pending = false;
            "fast mode enabled for future Codex turns; active turns continue unchanged".to_string()
        }
    }

    fn apply_configured_service_tier(&mut self, service_tier: Option<String>) {
        match crate::project::normalize_codex_service_tier(service_tier.as_deref()) {
            Some(tier) if crate::project::codex_service_tier_is_standard_clear(&tier) => {
                self.service_tier = None;
                self.service_tier_clear_pending = true;
            }
            Some(tier) => {
                self.service_tier = Some(tier);
                self.service_tier_clear_pending = false;
            }
            None => {
                self.service_tier = None;
                self.service_tier_clear_pending = false;
            }
        }
    }

    fn service_tier_override_value(&self) -> Option<serde_json::Value> {
        if let Some(service_tier) = self
            .service_tier
            .as_deref()
            .map(str::trim)
            .filter(|service_tier| !service_tier.is_empty())
        {
            return Some(serde_json::Value::String(service_tier.to_string()));
        }
        if self.service_tier_clear_pending {
            return Some(serde_json::Value::Null);
        }
        None
    }

    fn insert_service_tier_override(
        &self,
        params: &mut serde_json::Map<String, serde_json::Value>,
    ) {
        if let Some(value) = self.service_tier_override_value() {
            params.insert("serviceTier".into(), value);
        }
    }

    fn insert_service_tier_override_consuming_clear(
        &mut self,
        params: &mut serde_json::Map<String, serde_json::Value>,
    ) {
        let consumed_clear = self.service_tier.is_none() && self.service_tier_clear_pending;
        self.insert_service_tier_override(params);
        if consumed_clear {
            self.service_tier_clear_pending = false;
        }
    }

    fn effective_approval_policy(&self) -> &str {
        effective_approval_policy_for_sandbox(&self.sandbox, &self.approval_policy)
    }

    /// Session-config facts from the launch config, emitted once the app
    /// server accepted the thread lifecycle params — `thread/start` /
    /// `thread/resume` carried model + approvalPolicy + sandbox, so a
    /// successful response means those settings are applied (a wire-level
    /// acceptance, not a guess). `model`/`effort` stay absent when
    /// Intendant passes no override: the codex binary's own defaults
    /// apply, and honesty says "not reported" until a wire echo names
    /// them (`thread/settings/updated` does, when it fires).
    fn emit_launch_config_facts(&self) {
        let Some(tx) = &self.event_tx else { return };
        let approval = self.effective_approval_policy().trim().to_string();
        let sandbox = self.sandbox.trim().to_string();
        let permission_mode = match (sandbox.is_empty(), approval.is_empty()) {
            (true, true) => None,
            (false, true) => Some(sandbox.clone()),
            (true, false) => Some(approval.clone()),
            (false, false) => Some(format!("{sandbox} · {approval}")),
        };
        let _ = tx.send(AgentEvent::ConfigFacts {
            facts: crate::types::SessionConfigVitals {
                model: self.model.clone().filter(|m| !m.trim().is_empty()),
                effort: self
                    .reasoning_effort
                    .clone()
                    .filter(|e| !e.trim().is_empty()),
                permission_kind: intendant_core::vitals::codex_permission_kind(&approval, &sandbox)
                    .map(str::to_string),
                permission_mode,
                permission_echoed: true,
                ..Default::default()
            },
        });
    }

    fn update_service_tier_from_thread_response(&mut self, response: &serde_json::Value) {
        let Some(value) = response.get("serviceTier") else {
            return;
        };
        self.service_tier = value
            .as_str()
            .map(str::trim)
            .filter(|tier| !tier.is_empty())
            .map(str::to_string);
        self.service_tier_clear_pending = false;
    }

    fn insert_working_dir_param(&self, params: &mut serde_json::Map<String, serde_json::Value>) {
        if let Some(cwd) = self.working_dir.as_ref() {
            params.insert(
                "cwd".into(),
                serde_json::Value::String(cwd.to_string_lossy().to_string()),
            );
        }
    }

    fn thread_lifecycle_params_with_developer_instructions(
        &mut self,
        developer_instructions: Option<String>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut params = serde_json::Map::new();
        if let Some(ref model) = self.model {
            params.insert("model".into(), serde_json::Value::String(model.clone()));
        }
        params.insert(
            "approvalPolicy".into(),
            serde_json::Value::String(self.effective_approval_policy().to_string()),
        );
        // Codex accepts `read-only`, `workspace-write`, or
        // `danger-full-access`. Pass the configured value through verbatim
        // so all three modes reach Codex's enforcer unchanged; the config
        // layer is responsible for validation (see `normalize_sandbox_mode`
        // in project.rs).
        params.insert(
            "sandbox".into(),
            serde_json::Value::String(self.sandbox.clone()),
        );
        if let Some(developer_instructions) = developer_instructions {
            params.insert(
                "developerInstructions".into(),
                serde_json::Value::String(developer_instructions),
            );
        }
        self.insert_working_dir_param(&mut params);
        self.insert_service_tier_override_consuming_clear(&mut params);
        params
    }

    fn sandbox_permission_profile(&self) -> Option<&'static str> {
        match self.sandbox.trim() {
            "read-only" => Some(":read-only"),
            "workspace-write" => Some(":workspace"),
            "danger-full-access" => Some(":danger-full-access"),
            _ => None,
        }
    }

    fn resumed_thread_settings_update_params(
        &self,
        thread_id: &str,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut params = serde_json::Map::new();
        params.insert(
            "threadId".into(),
            serde_json::Value::String(thread_id.to_string()),
        );
        if let Some(cwd) = self.working_dir.as_ref() {
            params.insert(
                "cwd".into(),
                serde_json::Value::String(cwd.to_string_lossy().to_string()),
            );
        }
        let approval_policy = self.effective_approval_policy().trim();
        if !approval_policy.is_empty() {
            params.insert(
                "approvalPolicy".into(),
                serde_json::Value::String(approval_policy.to_string()),
            );
        }
        if let Some(profile) = self.sandbox_permission_profile() {
            params.insert(
                "permissions".into(),
                serde_json::Value::String(profile.to_string()),
            );
        }
        if let Some(ref model) = self.model {
            params.insert("model".into(), serde_json::Value::String(model.clone()));
        }
        self.insert_service_tier_override(&mut params);
        params
    }

    async fn apply_resumed_thread_settings(&mut self, thread_id: &str) -> Result<(), CallerError> {
        let params = self.resumed_thread_settings_update_params(thread_id);
        if params.len() <= 1 {
            return Ok(());
        }
        self.send_request(
            "thread/settings/update",
            Some(serde_json::Value::Object(params)),
        )
        .await
        .map(|_| ())
        .map_err(|e| CallerError::ExternalAgent(format!("thread/settings/update: {e}")))
    }

    fn emit_resume_cwd_mismatch_if_needed(&self, response: &serde_json::Value) {
        if self.resume_session.is_none() {
            return;
        }
        let Some(requested) = self.working_dir.as_deref() else {
            return;
        };
        let Some(actual) = codex_response_cwd(response) else {
            return;
        };
        if codex_paths_match(requested, actual) {
            return;
        }

        if let Some(event_tx) = self.event_tx.as_ref() {
            let _ = event_tx.send(AgentEvent::Log {
                level: "warn".to_string(),
                message: format!(
                    "Codex resumed thread cwd differs from Intendant requested project root: requested {}; Codex reported {}. Running Codex threads keep their loaded cwd on thread/resume; thread/settings/update only affects subsequent turns once Codex reports it applied.",
                    requested.display(),
                    actual
                ),
            });
        }
    }

    /// Escalate a backend-internal warning to the session (dashboard
    /// activity log via `AgentEvent::Log`, same as the resume-cwd mismatch)
    /// in addition to the daemon's stderr — stderr-only warnings are
    /// invisible to the operator watching the dashboard.
    fn emit_backend_warning(&self, message: String) {
        eprintln!("[codex] Warning: {message}");
        if let Some(event_tx) = self.event_tx.as_ref() {
            let _ = event_tx.send(AgentEvent::Log {
                level: "warn".to_string(),
                message,
            });
        }
    }

    fn intendant_mcp_url(&self, port: u16) -> String {
        super::intendant_bootstrap_mcp_url(
            port,
            self.mcp_session_id.as_deref(),
            Some(self.intendant_managed_context_mode()),
            self.mcp_auth_token.as_deref(),
        )
    }

    /// Token-free URL placed in Codex's `-c` MCP config override. Codex
    /// reads the bearer from [`super::INTENDANT_MCP_BEARER_TOKEN_ENV`], so
    /// `ps` exposes only a variable name and never the session credential.
    fn intendant_mcp_config_url(&self, port: u16) -> String {
        super::intendant_bootstrap_mcp_url(
            port,
            self.mcp_session_id.as_deref(),
            Some(self.intendant_managed_context_mode()),
            None,
        )
    }

    #[allow(dead_code)]
    fn intendant_mcp_base_url(port: u16) -> String {
        format!("http://localhost:{port}/mcp")
    }

    fn intendant_managed_context_mode(&self) -> &'static str {
        if self.managed_context {
            "managed"
        } else {
            "vanilla"
        }
    }

    fn add_intendant_ctl_env(&self, command: &mut tokio::process::Command, port: u16) {
        super::add_intendant_bootstrap_env(
            command,
            &self.intendant_mcp_url(port),
            self.mcp_session_id.as_deref(),
            self.mcp_auth_token.as_deref(),
            // The spawn assigns `working_dir` from the launch config
            // before building the child env, so the coordination-space
            // bind rides the same call (None in unit tests → no bind).
            self.working_dir.as_deref(),
        );
        command.env(
            "INTENDANT_MANAGED_CONTEXT",
            self.intendant_managed_context_mode(),
        );
    }

    fn apply_codex_home_env(command: &mut tokio::process::Command, codex_home: Option<&Path>) {
        if let Some(home) = codex_home {
            command.env("CODEX_HOME", home);
        }
    }

    fn app_server_args(&self, effective_web_port: u16) -> Vec<String> {
        self.app_server_args_with_mcp_inheritance(
            effective_web_port,
            inherit_configured_codex_mcp_servers(),
        )
    }

    fn app_server_args_with_mcp_inheritance(
        &self,
        effective_web_port: u16,
        inherit_configured_mcp_servers: bool,
    ) -> Vec<String> {
        let mcp_url = self.intendant_mcp_config_url(effective_web_port);
        let mut args: Vec<String> = Vec::new();
        if self.sandbox.trim() == CODEX_DANGER_FULL_ACCESS_SANDBOX {
            args.push("--dangerously-bypass-approvals-and-sandbox".to_string());
        }
        args.push("app-server".to_string());
        for override_value in codex_inherited_config_suppression_overrides(
            self.codex_home.as_deref(),
            self.managed_context,
            inherit_configured_mcp_servers,
        ) {
            args.push("-c".to_string());
            args.push(override_value);
        }
        args.extend([
            "-c".to_string(),
            "mcp_servers.intendant.type=\"http\"".to_string(),
            "-c".to_string(),
            format!("mcp_servers.intendant.url=\"{}\"", mcp_url),
        ]);
        if super::intendant_mcp_bearer_token(
            self.mcp_auth_token.as_deref(),
            self.mcp_session_id.as_deref(),
        )
        .is_some()
        {
            args.push("-c".to_string());
            args.push(format!(
                "mcp_servers.intendant.bearer_token_env_var=\"{}\"",
                super::INTENDANT_MCP_BEARER_TOKEN_ENV
            ));
        }
        if self.sandbox.trim() == CODEX_DANGER_FULL_ACCESS_SANDBOX {
            args.push("-c".to_string());
            args.push(format!(
                "approval_policy=\"{}\"",
                self.effective_approval_policy()
            ));
            args.push("-c".to_string());
            args.push("sandbox_mode=\"danger-full-access\"".to_string());
        }
        if self.managed_context {
            // Intendant owns context rewind/backout policy for managed Codex
            // sessions. Our minimal Codex fork treats this sentinel as
            // disabling automatic compaction; stock Codex treats it as an
            // unreachable body-after-prefix budget instead of compacting
            // eagerly.
            args.push("-c".to_string());
            args.push("model_auto_compact_token_limit=9223372036854775807".to_string());
            args.push("-c".to_string());
            args.push("model_auto_compact_token_limit_scope=\"body_after_prefix\"".to_string());
            // A blocking `fission_control(op="wait")` can hold an Intendant
            // MCP tool call open for up to 300s; raise Codex's per-tool
            // client timeout (`mcp_servers.<name>.tool_timeout_sec`) well
            // above that so long fission waits never trip it.
            args.push("-c".to_string());
            args.push("mcp_servers.intendant.tool_timeout_sec=600".to_string());
        }
        if self.web_search {
            args.push("-c".to_string());
            args.push("tools.web_search=true".to_string());
        }
        if let Some(ref effort) = self.reasoning_effort {
            // TOML-quote the value explicitly; `-c` parses the RHS as TOML.
            args.push("-c".to_string());
            args.push(format!("model_reasoning_effort=\"{}\"", effort));
        }
        if self.network_access && self.sandbox == "workspace-write" {
            args.push("-c".to_string());
            args.push("sandbox_workspace_write.network_access=true".to_string());
        }
        if !self.writable_roots.is_empty() {
            // TOML array of strings. Quote and escape each path so whitespace
            // and backslashes don't break the parse.
            let quoted: Vec<String> = self
                .writable_roots
                .iter()
                .map(|p| format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\"")))
                .collect();
            args.push("-c".to_string());
            args.push(format!(
                "sandbox_workspace_write.writable_roots=[{}]",
                quoted.join(", ")
            ));
        }
        args
    }

    #[allow(dead_code)]
    pub fn new(
        command: String,
        model: Option<String>,
        approval_policy: String,
        sandbox: String,
        web_port: Option<u16>,
    ) -> Self {
        Self::with_options(
            command,
            model,
            approval_policy,
            sandbox,
            web_port,
            CodexAgentOptions::default(),
        )
    }

    pub fn with_options(
        command: String,
        model: Option<String>,
        approval_policy: String,
        sandbox: String,
        web_port: Option<u16>,
        opts: CodexAgentOptions,
    ) -> Self {
        Self {
            command,
            model,
            approval_policy,
            sandbox,
            reasoning_effort: opts.reasoning_effort,
            service_tier: None,
            service_tier_clear_pending: false,
            web_search: opts.web_search,
            network_access: opts.network_access,
            writable_roots: opts.writable_roots,
            managed_context: opts.managed_context,
            thread_developer_instructions: None,
            web_port,
            mcp_auth_token: None,
            mcp_session_id: None,
            resume_session: None,
            fork_from_rollout_path: None,
            fork_cut: None,
            codex_home: None,
            working_dir: None,
            config_working_dir: None,
            child: None,
            writer: None,
            event_tx: None,
            next_id: AtomicU64::new(1),
            pending_requests: Arc::new(Mutex::new(HashMap::new())),
            pending_approvals: Arc::new(Mutex::new(HashMap::new())),
            reader_handle: None,
            active_thread_id: Arc::new(Mutex::new(None)),
            active_turn_id: Arc::new(Mutex::new(None)),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            turn_descendant_baseline: None,
            side_threads: Arc::new(Mutex::new(HashMap::new())),
            latest_token_usage: Arc::new(Mutex::new(None)),
            context_pressure_floor: Arc::new(Mutex::new(None)),
        }
    }

    // -- internal helpers ---------------------------------------------------

    async fn send_request(
        &mut self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, CallerError> {
        self.send_request_bounded(method, params, None).await
    }

    async fn send_request_with_timeout(
        &mut self,
        method: &str,
        params: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<serde_json::Value, CallerError> {
        self.send_request_bounded(method, params, Some(timeout))
            .await
    }

    async fn send_request_bounded(
        &mut self,
        method: &str,
        params: Option<serde_json::Value>,
        timeout: Option<Duration>,
    ) -> Result<serde_json::Value, CallerError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id,
            method: method.to_string(),
            params,
        };
        let line = serde_json::to_string(&request)?;
        let (tx, rx) = oneshot::channel();

        let writer = self
            .writer
            .clone()
            .ok_or_else(|| CallerError::ExternalAgent("Not initialized".into()))?;
        self.pending_requests.lock().await.insert(id, tx);
        let (result, remove_pending) = {
            let request_fut = async {
                {
                    let mut writer = writer.lock().await;
                    writer.write_all(line.as_bytes()).await?;
                    writer.write_all(b"\n").await?;
                    writer.flush().await?;
                }
                let result = rx
                    .await
                    .map_err(|_| CallerError::ExternalAgent("Request channel closed".into()))?;
                result.map_err(CallerError::ExternalAgent)
            };

            match timeout {
                Some(timeout) => match tokio::time::timeout(timeout, request_fut).await {
                    Ok(result) => (result, false),
                    Err(_) => (
                        Err(CallerError::ExternalAgent(format!(
                            "{method} request timed out after {}ms",
                            timeout.as_millis()
                        ))),
                        true,
                    ),
                },
                None => (request_fut.await, false),
            }
        };
        if remove_pending || result.is_err() {
            self.pending_requests.lock().await.remove(&id);
        }
        result
    }

    async fn send_notification(
        &mut self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<(), CallerError> {
        let notification = JsonRpcNotification {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
        };
        let line = serde_json::to_string(&notification)?;

        let writer = self
            .writer
            .clone()
            .ok_or_else(|| CallerError::ExternalAgent("Not initialized".into()))?;
        let mut writer = writer.lock().await;
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        Ok(())
    }

    /// Send a raw JSON-RPC response (used for approval replies to
    /// server-initiated requests).
    async fn send_response(
        &mut self,
        id: u64,
        result: serde_json::Value,
    ) -> Result<(), CallerError> {
        let response = JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id,
            result,
        };
        let line = serde_json::to_string(&response)?;

        let writer = self
            .writer
            .clone()
            .ok_or_else(|| CallerError::ExternalAgent("Not initialized".into()))?;
        let mut writer = writer.lock().await;
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        Ok(())
    }

    async fn send_error_response(
        &mut self,
        id: u64,
        code: i64,
        message: &str,
    ) -> Result<(), CallerError> {
        let writer = self
            .writer
            .clone()
            .ok_or_else(|| CallerError::ExternalAgent("Not initialized".into()))?;
        send_codex_error_response(&writer, id, code, message).await
    }

    fn capture_turn_descendant_baseline(&mut self) {
        self.turn_descendant_baseline =
            self.child.as_ref().and_then(|child| child.id()).map(|pid| {
                crate::platform::process_descendants(pid)
                    .into_iter()
                    .collect::<HashSet<_>>()
            });
    }

    async fn reset_context_pressure_after_thread_rewrite(&self) {
        self.latest_token_usage.lock().await.take();
        self.context_pressure_floor.lock().await.take();
    }

    async fn active_thread_and_turn(&self, action: &str) -> Result<(String, String), CallerError> {
        let fallback_turn_id = self.active_turn_id.lock().await.clone();
        let has_any_active_turn =
            fallback_turn_id.is_some() || !self.active_turns.lock().await.is_empty();
        let thread_id = match self.active_thread_id.lock().await.clone() {
            Some(thread_id) => thread_id,
            None if has_any_active_turn => {
                return Err(CallerError::ExternalAgent(format!(
                    "no active thread to {action}"
                )));
            }
            None => {
                return Err(CallerError::ExternalAgent(format!(
                    "no active turn to {action}"
                )));
            }
        };
        let turn_id = {
            let active_turns = self.active_turns.lock().await;
            active_turns.get(&thread_id).cloned()
        };
        let turn_id = match turn_id {
            Some(turn_id) => turn_id,
            None => fallback_turn_id
                .ok_or_else(|| CallerError::ExternalAgent(format!("no active turn to {action}")))?,
        };
        Ok((thread_id, turn_id))
    }

    async fn active_turn_interrupt_targets(
        &self,
        action: &str,
    ) -> Result<Vec<(String, String)>, CallerError> {
        let active_thread_id = self.active_thread_id.lock().await.clone();
        let fallback_turn_id = self.active_turn_id.lock().await.clone();
        let active_turns = self.active_turns.lock().await.clone();
        if active_thread_id.is_none() && active_turns.is_empty() {
            if fallback_turn_id.is_some() {
                return Err(CallerError::ExternalAgent(format!(
                    "no active thread to {action}"
                )));
            }
            return Err(CallerError::ExternalAgent(format!(
                "no active turn to {action}"
            )));
        }

        let mut targets = Vec::new();
        if let Some(thread_id) = active_thread_id.as_deref() {
            if let Some(turn_id) = active_turns
                .get(thread_id)
                .cloned()
                .or_else(|| fallback_turn_id.clone())
            {
                targets.push((thread_id.to_string(), turn_id));
            }
        }
        for (thread_id, turn_id) in active_turns {
            if targets
                .iter()
                .any(|(seen_thread_id, _)| seen_thread_id == &thread_id)
            {
                continue;
            }
            targets.push((thread_id, turn_id));
        }

        if targets.is_empty() {
            return Err(CallerError::ExternalAgent(format!(
                "no active turn to {action}"
            )));
        }
        Ok(targets)
    }

    async fn remember_active_turn_for_thread(&self, thread_id: &str, turn_id: &str) {
        self.active_turns
            .lock()
            .await
            .insert(thread_id.to_string(), turn_id.to_string());
        let active_thread_matches =
            self.active_thread_id.lock().await.as_deref() == Some(thread_id);
        if active_thread_matches {
            *self.active_turn_id.lock().await = Some(turn_id.to_string());
        }
    }

    async fn refresh_active_turn_after_expected_mismatch(
        &self,
        thread_id: &str,
        stale_turn_id: &str,
        err: &CallerError,
    ) -> Option<String> {
        let actual_turn_id = codex_expected_active_turn_mismatch_actual_turn_id(err)?;
        if actual_turn_id == stale_turn_id {
            return None;
        }
        self.remember_active_turn_for_thread(thread_id, &actual_turn_id)
            .await;
        Some(actual_turn_id)
    }

    /// Params for the mid-session `thread/resume` retry issued when
    /// `turn/start` reports the thread is no longer loaded (app-server
    /// eviction). Re-sends the cached `developerInstructions` override
    /// byte-identically: the override is not in Codex config, so a bare
    /// resume would rebuild the thread with the config-default developer
    /// block — silently dropping the managed-context policy AND rewriting
    /// the prompt prefix at maximum prompt size (cache-prefix contract on
    /// `turn_start_params`).
    fn followup_resume_params(
        &mut self,
        thread_id: &str,
    ) -> serde_json::Map<String, serde_json::Value> {
        let developer_instructions = self.thread_developer_instructions.clone();
        let mut params =
            self.thread_lifecycle_params_with_developer_instructions(developer_instructions);
        params.insert(
            "threadId".into(),
            serde_json::Value::String(thread_id.to_string()),
        );
        params.insert("excludeTurns".into(), serde_json::Value::Bool(true));
        params
    }

    /// Per-turn `turn/start` params.
    ///
    /// ── Cache prefix contract (prompt-cache prefix stability) ─────────────
    /// Every Codex turn re-sends the full request prefix (base instructions +
    /// developer block + tool specs + persisted history) to the model API;
    /// prompt caching only pays off when that prefix stays byte-stable
    /// between turns — and the managed gate zone sits at maximum prompt size,
    /// where a prefix miss is most expensive. Supervisor-side, the following
    /// must hold:
    ///
    /// 1. Per-turn params here are append-only: `threadId` + `input`, plus a
    ///    `serviceTier` override that is constant for the session (set at
    ///    launch or by an explicit user `/fast` toggle; it parameterizes API
    ///    routing, not prompt bytes). Do not add per-turn params that the
    ///    fork folds into instructions, the developer block, or tool config —
    ///    those rewrite content before the history suffix.
    /// 2. The developer block is fixed at `thread/start`
    ///    (`developerInstructions`, cached in
    ///    `thread_developer_instructions`) and re-sent byte-identically by
    ///    the mid-session `thread/resume` retry (`followup_resume_params`).
    ///    The override is not persisted in Codex config, so a bare resume
    ///    after an app-server thread eviction would swap the developer block
    ///    for the config default — busting the prefix and silently dropping
    ///    the managed-context policy.
    /// 3. Everything the supervisor adds mid-session appends after the
    ///    existing history: recovery kickstarts, density handoffs, and
    ///    held-follow-up replays are new user messages; `turn/steer` items
    ///    append into the active turn; primer injection
    ///    (`thread/inject_items`) appends developer items; `turn/interrupt`
    ///    mutates nothing supervisor-side (fork-side the abort marker is
    ///    recorded as an appended history item).
    /// 4. Settings churn (`thread/settings/update` with model / approval /
    ///    permissions / cwd) is confined to session-resume setup before the
    ///    first turn (`apply_resumed_thread_settings`); never issue it
    ///    between turns of a live session.
    ///
    /// Known structural exception, fork-side and out of supervisor control:
    /// the managed recovery turn swaps the request's tool surface (normal
    /// specs ↔ the five rewind-only specs), which rewrites the tools block —
    /// a full prefix miss on every gate entry/exit at maximum prompt size.
    /// That fix belongs to the fork (a stable tool surface across recovery
    /// turns); the supervisor side is deliberately kept append-only so the
    /// fork fix is sufficient on its own.
    fn turn_start_params(
        &mut self,
        thread_id: &str,
        input: Vec<serde_json::Value>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut params_obj = serde_json::Map::new();
        params_obj.insert(
            "threadId".into(),
            serde_json::Value::String(thread_id.to_string()),
        );
        params_obj.insert("input".into(), serde_json::Value::Array(input));
        self.insert_service_tier_override_consuming_clear(&mut params_obj);
        params_obj
    }

    async fn resume_thread_for_followup(&mut self, thread_id: &str) -> Result<(), CallerError> {
        let params = self.followup_resume_params(thread_id);

        let response = self
            .send_request("thread/resume", Some(serde_json::Value::Object(params)))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/resume: {e}")))?;
        let resumed_thread_id = response
            .pointer("/thread/id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CallerError::ExternalAgent(
                    "thread/resume response missing 'thread.id' field".into(),
                )
            })?;
        if resumed_thread_id != thread_id {
            return Err(CallerError::ExternalAgent(format!(
                "thread/resume returned thread {resumed_thread_id}, expected {thread_id}"
            )));
        }

        let active_turn = self.active_turns.lock().await.get(thread_id).cloned();
        *self.active_turn_id.lock().await = active_turn;
        *self.active_thread_id.lock().await = Some(thread_id.to_string());
        Ok(())
    }
}

fn codex_turn_start_thread_not_found(err: &CallerError) -> bool {
    let CallerError::ExternalAgent(message) = err else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    message.contains("thread not found")
}

fn codex_expected_active_turn_mismatch_actual_turn_id(err: &CallerError) -> Option<String> {
    let CallerError::ExternalAgent(message) = err else {
        return None;
    };
    let prefix = "expected active turn id";
    let separator = " but found ";
    let lower = message.to_ascii_lowercase();
    let mismatch_start = lower.find(prefix)?;
    let found_start = mismatch_start + lower[mismatch_start..].find(separator)? + separator.len();
    let found = message[found_start..].trim_start();
    let mut chars = found.chars();
    let first = chars.next()?;
    let actual = if matches!(first, '`' | '"' | '\'') {
        let delimiter = first;
        found[delimiter.len_utf8()..]
            .split_once(delimiter)
            .map(|(actual, _)| actual)?
    } else {
        found
            .split(|c: char| c.is_whitespace() || matches!(c, ')' | ',' | ';'))
            .next()?
    };
    let actual = actual.trim();
    (!actual.is_empty()).then(|| actual.to_string())
}

#[async_trait]
impl ExternalAgent for CodexAgent {
    fn name(&self) -> &str {
        "codex"
    }

    fn service_tier(&self) -> Option<&str> {
        self.service_tier.as_deref()
    }

    async fn initialize(
        &mut self,
        config: AgentConfig,
    ) -> Result<mpsc::UnboundedReceiver<AgentEvent>, CallerError> {
        let dns_credential_env = config.dns_credential_env.clone();
        let dns_credential_store = config.dns_credential_store.clone();
        self.model = config.model.or_else(|| self.model.clone());
        self.approval_policy = config.approval_policy.clone();
        self.sandbox = config.sandbox;
        self.reasoning_effort = config.reasoning_effort;
        self.apply_configured_service_tier(config.service_tier);
        self.web_search = config.web_search;
        self.network_access = config.network_access;
        self.writable_roots = config.writable_roots;
        self.managed_context = false;
        self.mcp_auth_token = config.mcp_auth_token;
        self.mcp_session_id = config.mcp_session_id;
        self.resume_session = config.resume_session;
        self.fork_from_rollout_path = config.fork_from_rollout_path;
        self.fork_cut = config.fork_cut;
        self.codex_home = config.codex_home;
        self.working_dir = Some(config.working_dir.clone());

        // The Intendant MCP server is wired exclusively via per-process
        // `-c mcp_servers.intendant.{type,url,bearer_token_env_var}`
        // overrides (see app_server_args). The URL on argv carries only
        // session/profile routing; the session-scoped bearer rides an
        // explicitly injected child env var. A legacy code path also
        // wrote `<working_dir>/.codex/config.toml` — a location Codex does
        // not read config from — which stomped the user's real
        // `~/.codex/config.toml` whenever a session's working dir was
        // `$HOME`, raced between concurrent sessions sharing a workspace,
        // and never restored its backup when the daemon died. Removed.
        let web_port = config.web_port.or(self.web_port);

        // Pass MCP server config via -c flag so Codex connects to intendant's MCP.
        // Any additional knobs the user toggled in the Control tab (web search,
        // network access inside workspace-write, extra writable roots) are
        // appended here as `-c key=value` overrides so Codex's app-server picks
        // them up exactly as if they had been written to `~/.codex/config.toml`
        // before launch.
        let effective_web_port = web_port.unwrap_or(8765);
        let args = self.app_server_args(effective_web_port);
        // Detection's resolution ladder, not the daemon's inherited PATH:
        // a CLI that reports installed must spawn.
        let mut command = super::spawn_backend_command(&super::AgentBackend::Codex, &self.command);
        command
            .args(&args)
            .current_dir(&config.working_dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::platform::die_with_parent(&mut command);
        // Reset to the external-child env allowlist FIRST: the deliberate
        // `.env()` injections below survive the clear; inherited provider
        // keys and ambient credentials do not.
        super::apply_external_child_env_policy(&mut command);
        self.add_intendant_ctl_env(&mut command, effective_web_port);
        // An active oauth:codex lease materializes a synthesized
        // CODEX_HOME (auth.json + carried-over config.toml) that shadows
        // both the configured home and ~/.codex — the vault fuels this
        // spawn, not whatever auth happens to be on disk.
        let leased_codex_home = crate::credential_leases::materialized_codex_home();
        Self::apply_codex_home_env(
            &mut command,
            leased_codex_home.as_deref().or(self.codex_home.as_deref()),
        );
        // Preflight the same home the child resolves (leased materialization
        // → configured home → inherited CODEX_HOME/~/.codex): a stdio-shaped
        // `[mcp_servers.intendant]` entry there deep-merges with the
        // `-c mcp_servers.intendant.*` overrides above into an entry Codex
        // rejects wholesale — surfaced only as `JSON-RPC error -32600: url
        // is not supported for stdio` when the first thread starts. Fail
        // before spawn with the remedy instead.
        let preflight_home = leased_codex_home
            .clone()
            .or_else(|| self.codex_home.clone())
            .or_else(|| {
                crate::session_config::effective_codex_home().map(std::path::PathBuf::from)
            });
        if let Some(home) = preflight_home {
            if let Some(stale_command) = codex_home_conflicting_intendant_stdio_command(&home) {
                return Err(CallerError::ExternalAgent(format!(
                    "Codex config conflict: {} declares [mcp_servers.intendant] as a stdio server \
                     (command = {stale_command:?}). Intendant registers its session MCP server \
                     under that name over HTTP, and Codex config overrides merge instead of \
                     replacing, so the session cannot start. Remove the stale entry \
                     (`codex mcp remove intendant`) and retry.",
                    home.join("config.toml").display()
                )));
            }
        }
        #[cfg(target_os = "linux")]
        crate::linux_display_env::apply_to_tokio_command(&mut command);
        let mut child = crate::credential_leases::spawn_with_dns_credential_scrub(
            &mut command,
            dns_credential_env.as_deref(),
            dns_credential_store.as_deref(),
        )
        .map_err(|e| {
            CallerError::ExternalAgent(format!("Failed to spawn '{}': {}", self.command, e))
        })?;
        let child_pid = child.id();

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CallerError::ExternalAgent("Failed to capture child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CallerError::ExternalAgent("Failed to capture child stdout".into()))?;
        let stderr = child.stderr.take();

        if let Some(pid) = child_pid {
            super::register_child_process(pid);
        }
        self.child = Some(child);
        let writer = Arc::new(Mutex::new(BufWriter::new(stdin)));
        self.writer = Some(Arc::clone(&writer));

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        self.event_tx = Some(event_tx.clone());
        if let Some(stderr) = stderr {
            super::spawn_stderr_forwarder("codex", stderr, event_tx.clone());
        }

        // Spawn reader task
        let pending_requests = Arc::clone(&self.pending_requests);
        let pending_approvals = Arc::clone(&self.pending_approvals);
        let approval_counter = Arc::new(AtomicU64::new(1));
        let active_turn_id = Arc::clone(&self.active_turn_id);
        let active_turns = Arc::clone(&self.active_turns);
        let active_thread_id = Arc::clone(&self.active_thread_id);
        let latest_token_usage = Arc::clone(&self.latest_token_usage);
        let context_pressure_floor = Arc::clone(&self.context_pressure_floor);
        let model = self.model.clone();

        let handle = tokio::spawn(reader_task(
            stdout,
            event_tx,
            pending_requests,
            pending_approvals,
            approval_counter,
            active_thread_id,
            active_turn_id,
            active_turns,
            latest_token_usage,
            context_pressure_floor,
            model,
            writer,
        ));
        self.reader_handle = Some(handle);

        // Cold debug builds and auth-backed app-server startup can take more
        // than a few seconds, but this must still fail boundedly if Codex hangs.
        let init_params = serde_json::json!({
            "clientInfo": {
                "name": "intendant",
                "title": "Intendant",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {
                "experimentalApi": true,
            },
        });

        let init_future = self.send_request("initialize", Some(init_params));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(CODEX_INITIALIZE_TIMEOUT_SECS),
            init_future,
        )
        .await;

        let _initialize_result = match result {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => {
                return Err(CallerError::ExternalAgent(format!(
                    "initialize request failed: {}",
                    e
                )));
            }
            Err(_) => {
                return Err(CallerError::ExternalAgent(format!(
                    "initialize request timed out ({CODEX_INITIALIZE_TIMEOUT_SECS}s)"
                )));
            }
        };

        // Send initialized notification
        self.send_notification("initialized", None).await?;

        Ok(event_rx)
    }

    async fn start_thread(&mut self) -> Result<AgentThread, CallerError> {
        self.thread_developer_instructions = None;
        let mut params = self.thread_lifecycle_params_with_developer_instructions(None);

        // Anchor fork: seed a NEW thread from the staged rollout copy
        // instead of resuming the parent; the trim to the anchor happens
        // right after the thread id is known, before any turn runs. The
        // lifecycle params are skipped deliberately — the forked thread
        // carries its history from the seed file.
        let (method, params) = if let Some(fork_path) = self.fork_from_rollout_path.clone() {
            let mut fork_params = serde_json::Map::new();
            fork_params.insert("threadId".into(), serde_json::Value::String(String::new()));
            fork_params.insert(
                "path".into(),
                serde_json::Value::String(fork_path.to_string_lossy().into_owned()),
            );
            self.insert_service_tier_override(&mut fork_params);
            ("thread/fork", fork_params)
        } else if let Some(ref thread_id) = self.resume_session {
            params.insert(
                "threadId".into(),
                serde_json::Value::String(thread_id.clone()),
            );
            ("thread/resume", params)
        } else {
            ("thread/start", params)
        };

        let result = self
            .send_request(method, Some(serde_json::Value::Object(params)))
            .await?;
        self.update_service_tier_from_thread_response(&result);
        self.emit_resume_cwd_mismatch_if_needed(&result);

        let thread_id = result
            .pointer("/thread/id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CallerError::ExternalAgent("thread/start response missing 'thread.id' field".into())
            })?
            .to_string();

        // Cache the thread id so interrupt_turn() can build the
        // `turn/interrupt` params without requiring a thread handle.
        *self.active_thread_id.lock().await = Some(thread_id.clone());

        // The thread accepted its lifecycle params — surface the applied
        // config as session facts for the vitals hub.
        self.emit_launch_config_facts();

        if self.fork_from_rollout_path.is_some() {
            match self.fork_cut.clone() {
                Some(crate::session_fork::CodexForkCut::Turns(turns)) => {
                    self.rollback_turns_inner(
                        &serde_json::json!({ "threadId": thread_id.clone() }),
                        turns,
                    )
                    .await?;
                }
                Some(crate::session_fork::CodexForkCut::ItemAnchor { item_id, position }) => {
                    let position = match position.as_str() {
                        "before" => RollbackAnchorPosition::Before,
                        _ => RollbackAnchorPosition::After,
                    };
                    self.rollback_item_anchor_rpc(&thread_id, &item_id, position)
                        .await?;
                }
                Some(crate::session_fork::CodexForkCut::None) | None => {}
            }
        }

        if self.resume_session.is_some() {
            self.apply_resumed_thread_settings(&thread_id).await?;
            let rollout_path = match extract_thread_path(&result) {
                Some(path) => Some(path),
                None => match self.read_thread_snapshot(&thread_id).await {
                    Ok(snapshot) => snapshot.rollout_path,
                    Err(e) => {
                        self.emit_backend_warning(format!(
                            "failed to read resumed thread metadata for token usage seed: {e}; \
                             the context meter starts unseeded until the next turn reports usage"
                        ));
                        None
                    }
                },
            };
            if let Some(rollout_path) = rollout_path {
                match latest_codex_token_usage_from_rollout(&rollout_path).await {
                    Ok(Some(usage)) => {
                        let mut latest = self.latest_token_usage.lock().await;
                        let usage =
                            codex_usage_preserving_hard_context_window(usage, latest.as_ref());
                        *latest = Some(usage.clone());
                        drop(latest);
                        update_codex_context_pressure_floor(&self.context_pressure_floor, &usage)
                            .await;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.emit_backend_warning(format!(
                            "failed to seed token usage from rollout {}: {}",
                            rollout_path.display(),
                            e
                        ));
                    }
                }
            }
        }

        Ok(AgentThread { thread_id })
    }

    async fn send_message(
        &mut self,
        thread: &AgentThread,
        message: &str,
    ) -> Result<(), CallerError> {
        self.send_message_with_images(thread, message, &[]).await
    }

    fn supports_image_input(&self) -> bool {
        true
    }

    async fn send_message_with_images(
        &mut self,
        thread: &AgentThread,
        message: &str,
        images: &[AgentImageAttachment],
    ) -> Result<(), CallerError> {
        // Codex v2 `UserInput` enum (camelCase): { type: "text" | "localImage" | "image" }.
        // Prefer `localImage` (file path) when we have one — keeps base64 out of the
        // JSON-RPC stream. Fall back to `image` with a data URL only if we don't.
        let mut input: Vec<serde_json::Value> = Vec::with_capacity(images.len() + 1);
        input.push(serde_json::json!({"type": "text", "text": message}));
        for img in images {
            if let Some(ref path) = img.local_path {
                input.push(serde_json::json!({
                    "type": "localImage",
                    "path": path.to_string_lossy(),
                }));
            } else {
                let data_url = format!("data:{};base64,{}", img.mime_type, img.base64);
                input.push(serde_json::json!({
                    "type": "image",
                    "url": data_url,
                }));
            }
        }
        let params = serde_json::Value::Object(self.turn_start_params(&thread.thread_id, input));
        self.turn_descendant_baseline =
            self.child.as_ref().and_then(|child| child.id()).map(|pid| {
                crate::platform::process_descendants(pid)
                    .into_iter()
                    .collect::<HashSet<_>>()
            });
        // turn/start is a request — Codex v2 requires an id to start processing.
        // The response carries the turn id; cache it so interrupt_turn() can
        // target this specific turn. Fall back to the reader task's
        // turn/started notification hook if the response shape differs.
        let response = match self.send_request("turn/start", Some(params.clone())).await {
            Ok(response) => response,
            Err(err) if codex_turn_start_thread_not_found(&err) => {
                self.resume_thread_for_followup(&thread.thread_id).await?;
                self.send_request("turn/start", Some(params)).await?
            }
            Err(err) => return Err(err),
        };
        if let Some(id) = extract_turn_id(&response) {
            self.active_turns
                .lock()
                .await
                .insert(thread.thread_id.clone(), id.clone());
            *self.active_turn_id.lock().await = Some(id);
        }
        // Also make sure the thread id cache matches the thread we were handed
        // (start_thread normally seeds it, but send_message can be called with
        // any thread in principle).
        *self.active_thread_id.lock().await = Some(thread.thread_id.clone());
        Ok(())
    }

    async fn resolve_approval(
        &mut self,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), CallerError> {
        let pending = self
            .pending_approvals
            .lock()
            .await
            .remove(request_id)
            .ok_or_else(|| {
                CallerError::ExternalAgent(format!(
                    "No pending approval for request_id '{}'",
                    request_id
                ))
            })?;

        if !codex_server_request_is_supported(&pending.method) {
            return self
                .send_error_response(
                    pending.jsonrpc_id,
                    -32601,
                    "Unsupported server request method",
                )
                .await;
        }

        // MCP tool-call / elicitation requests use the
        // {"action": "accept"/"decline"} shape. Permissions requests use a
        // granted-permissions response. Command/file approval requests use
        // {"decision": "accept"/"decline"/…}. The MCP test MUST be the same
        // predicate the reader classified with — a request classified as MCP
        // but answered in the {"decision"} shape is silently ignored by
        // Codex and the tool call hangs.
        let result = if is_codex_mcp_approval_method(&pending.method) {
            let action = match decision {
                ApprovalDecision::Accept | ApprovalDecision::AcceptForSession => "accept",
                ApprovalDecision::Decline | ApprovalDecision::Cancel => "decline",
            };
            serde_json::json!({ "action": action, "content": {} })
        } else if pending.method == "item/permissions/requestApproval" {
            codex_permissions_approval_response(&pending.params, decision)
        } else {
            let decision_str = match decision {
                ApprovalDecision::Accept => "accept",
                ApprovalDecision::AcceptForSession => "acceptForSession",
                ApprovalDecision::Decline => "decline",
                ApprovalDecision::Cancel => "cancel",
            };
            serde_json::json!({ "decision": decision_str })
        };

        self.send_response(pending.jsonrpc_id, result).await
    }

    async fn interrupt_turn(&mut self) -> Result<(), CallerError> {
        let targets = self.active_turn_interrupt_targets("interrupt").await?;
        let mut first_error: Option<CallerError> = None;
        for (thread_id, turn_id) in targets {
            let params = serde_json::json!({
                "threadId": thread_id,
                "turnId": turn_id,
            });
            // turn/interrupt is a JSON-RPC request; Codex responds with `{}`
            // and emits a `turn/completed` notification with
            // status="interrupted" shortly after. The reader task handles that
            // notification like any other turn completion.
            let interrupt_result = self
                .send_request_with_timeout(
                    "turn/interrupt",
                    Some(params),
                    CODEX_INTERRUPT_REQUEST_TIMEOUT,
                )
                .await;
            match interrupt_result {
                Ok(_) => {}
                Err(err) => {
                    let Some(actual_turn_id) = self
                        .refresh_active_turn_after_expected_mismatch(&thread_id, &turn_id, &err)
                        .await
                    else {
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                        continue;
                    };
                    let params = serde_json::json!({
                        "threadId": thread_id,
                        "turnId": actual_turn_id,
                    });
                    if let Err(err) = self
                        .send_request_with_timeout(
                            "turn/interrupt",
                            Some(params),
                            CODEX_INTERRUPT_REQUEST_TIMEOUT,
                        )
                        .await
                    {
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                    }
                }
            }
        }
        if let Some(pid) = self.child.as_ref().and_then(|child| child.id()) {
            let protected = self.turn_descendant_baseline.clone().unwrap_or_default();
            let _ = crate::platform::terminate_unprotected_descendants(pid, &protected).await;
        }
        self.turn_descendant_baseline = None;
        // Clear pending approvals — the caller is also expected to resolve
        // them, but clearing here makes the agent's state consistent if the
        // caller forgets.
        self.pending_approvals.lock().await.clear();
        if let Some(err) = first_error {
            return Err(err);
        }
        Ok(())
    }

    async fn steer_turn(&mut self, text: &str) -> Result<(), CallerError> {
        // Mirror `interrupt_turn`'s precondition checks so the error
        // messages are consistent: "no active turn to steer" /
        // "no active thread to steer" both map to typed ExternalAgent
        // errors that `drain_external_agent_events` can fall back on.
        let (thread_id, turn_id) = self.active_thread_and_turn("steer").await?;
        let params = serde_json::json!({
            "threadId": thread_id,
            "input": [{"type": "text", "text": text}],
            "expectedTurnId": turn_id,
        });
        // `turn/steer` is a JSON-RPC request; Codex replies with
        // `{"turnId": "..."}` on success. We don't care about the returned
        // id — the active turn id hasn't changed, and the active_turn_id
        // cache is still valid for the next interrupt/steer call.
        let steer_result = self.send_request("turn/steer", Some(params)).await;
        match steer_result {
            Ok(_) => {}
            Err(err) => {
                let Some(actual_turn_id) = self
                    .refresh_active_turn_after_expected_mismatch(&thread_id, &turn_id, &err)
                    .await
                else {
                    return Err(err);
                };
                let params = serde_json::json!({
                    "threadId": thread_id,
                    "input": [{"type": "text", "text": text}],
                    "expectedTurnId": actual_turn_id,
                });
                let _ = self.send_request("turn/steer", Some(params)).await?;
            }
        }
        Ok(())
    }

    async fn thread_action(
        &mut self,
        op: &str,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        CodexAgent::dispatch_thread_action(self, op, params).await
    }

    async fn pause_autonomous_goal(
        &mut self,
        thread_id: &str,
    ) -> Result<AutonomousGoalPauseResult, CallerError> {
        self.pause_active_goal_for_thread(thread_id).await
    }

    fn supports_user_message_rewind(&self) -> bool {
        true
    }

    fn supports_item_anchor_rewind(&self) -> bool {
        self.managed_context
    }

    /// Native implementation of conversation rollback. Reuses the
    /// `thread/rollback` RPC under `numTurns` — same as `/undo`,
    /// just without the status string and with a guard allowing 0 to be
    /// a no-op (the HTTP handler may issue rollback with 0 turns when
    /// the target round is already the head).
    async fn rollback_turns(&mut self, turns_to_drop: u32) -> Result<(), CallerError> {
        if turns_to_drop == 0 {
            return Ok(());
        }
        let _status = self
            .rollback_turns_inner(&serde_json::Value::Null, turns_to_drop)
            .await?;
        Ok(())
    }

    async fn rollback_thread_turns(
        &mut self,
        thread_id: &str,
        turns_to_drop: u32,
    ) -> Result<(), CallerError> {
        if turns_to_drop == 0 {
            return Ok(());
        }
        let params = serde_json::json!({ "threadId": thread_id });
        let _status = self.rollback_turns_inner(&params, turns_to_drop).await?;
        Ok(())
    }

    async fn rollback_thread_to_item_anchor(
        &mut self,
        thread_id: &str,
        item_id: &str,
        position: RollbackAnchorPosition,
    ) -> Result<(), CallerError> {
        self.rollback_item_anchor_rpc(thread_id, item_id, position)
            .await
    }

    async fn read_thread_snapshot(
        &mut self,
        thread_id: &str,
    ) -> Result<AgentThreadSnapshot, CallerError> {
        let thread_id = thread_id.trim();
        if thread_id.is_empty() {
            return Err(CallerError::ExternalAgent(
                "thread metadata read requires a thread id".into(),
            ));
        }
        let params = serde_json::json!({
            "threadId": thread_id,
            "includeTurns": false,
        });
        let response = self
            .send_request("thread/read", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/read: {e}")))?;
        Ok(AgentThreadSnapshot {
            thread_id: extract_thread_id(&response).unwrap_or_else(|| thread_id.to_string()),
            rollout_path: extract_thread_path(&response),
        })
    }

    async fn fork_thread_from_rollout_path(
        &mut self,
        rollout_path: &Path,
        name: Option<&str>,
    ) -> Result<AgentThread, CallerError> {
        let path = rollout_path.to_string_lossy();
        if path.trim().is_empty() {
            return Err(CallerError::ExternalAgent(
                "rollout-path fork requires a path".into(),
            ));
        }
        let mut params_obj = serde_json::Map::new();
        params_obj.insert("threadId".into(), serde_json::Value::String(String::new()));
        params_obj.insert(
            "path".into(),
            serde_json::Value::String(path.as_ref().to_string()),
        );
        self.insert_service_tier_override(&mut params_obj);
        let params = serde_json::Value::Object(params_obj);
        let response = self
            .send_request("thread/fork", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/fork: {e}")))?;
        let thread_id = extract_thread_id(&response).ok_or_else(|| {
            CallerError::ExternalAgent("thread/fork response missing thread id".into())
        })?;
        self.reset_context_pressure_after_thread_rewrite().await;
        if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
            let request = serde_json::json!({ "threadId": thread_id.clone(), "name": name });
            self.send_request("thread/name/set", Some(request))
                .await
                .map_err(|e| CallerError::ExternalAgent(format!("thread/name/set: {e}")))?;
        }
        Ok(AgentThread { thread_id })
    }

    async fn fork_thread_with_options(
        &mut self,
        thread_id: &str,
        name: Option<&str>,
        cwd: Option<&Path>,
    ) -> Result<AgentThread, CallerError> {
        let thread_id = thread_id.trim();
        if thread_id.is_empty() {
            return Err(CallerError::ExternalAgent(
                "live-thread fork requires a thread id".into(),
            ));
        }
        let params = self.fork_thread_with_options_params(thread_id, cwd);
        let response = self
            .send_request("thread/fork", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/fork: {e}")))?;
        let forked_thread_id = extract_thread_id(&response).ok_or_else(|| {
            CallerError::ExternalAgent("thread/fork response missing thread id".into())
        })?;
        // Unlike rollback/restore/rollout-path forks — which rewrite or stand
        // in for the active thread — a fission fork leaves the parent thread
        // untouched, so its context-pressure floor must persist.
        if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
            let request = serde_json::json!({ "threadId": forked_thread_id.clone(), "name": name });
            self.send_request("thread/name/set", Some(request))
                .await
                .map_err(|e| CallerError::ExternalAgent(format!("thread/name/set: {e}")))?;
        }
        Ok(AgentThread {
            thread_id: forked_thread_id,
        })
    }

    async fn restore_thread_from_rollout_path(
        &mut self,
        thread_id: &str,
        rollout_path: &Path,
        record_id: Option<&str>,
    ) -> Result<(), CallerError> {
        let thread_id = thread_id.trim();
        if thread_id.is_empty() {
            return Err(CallerError::ExternalAgent(
                "same-thread restore requires a thread id".into(),
            ));
        }
        let path = rollout_path.to_string_lossy();
        if path.trim().is_empty() {
            return Err(CallerError::ExternalAgent(
                "same-thread restore requires a rollout path".into(),
            ));
        }
        let mut params = serde_json::Map::new();
        params.insert(
            "threadId".to_string(),
            serde_json::Value::String(thread_id.to_string()),
        );
        params.insert(
            "rolloutPath".to_string(),
            serde_json::Value::String(path.to_string()),
        );
        if let Some(record_id) = record_id.map(str::trim).filter(|id| !id.is_empty()) {
            params.insert(
                "recordId".to_string(),
                serde_json::Value::String(record_id.to_string()),
            );
        }
        self.send_request("thread/restore", Some(serde_json::Value::Object(params)))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/restore: {e}")))?;
        *self.active_thread_id.lock().await = Some(thread_id.to_string());
        self.reset_context_pressure_after_thread_rewrite().await;
        Ok(())
    }

    async fn inject_thread_developer_message(
        &mut self,
        thread_id: &str,
        message: &str,
    ) -> Result<(), CallerError> {
        let thread_id = thread_id.trim();
        if thread_id.is_empty() {
            return Err(CallerError::ExternalAgent(
                "developer-message injection requires a thread id".into(),
            ));
        }
        let message = message.trim();
        if message.is_empty() {
            return Err(CallerError::ExternalAgent(
                "developer-message injection requires non-empty content".into(),
            ));
        }
        let params = serde_json::json!({
            "threadId": thread_id,
            "items": [{
                "type": "message",
                "role": "developer",
                "content": [{
                    "type": "input_text",
                    "text": message,
                }],
            }],
        });
        self.send_request("thread/inject_items", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/inject_items: {e}")))?;
        Ok(())
    }

    async fn activate_thread(&mut self, thread_id: &str) -> Result<(), CallerError> {
        let active_turn = self.active_turns.lock().await.get(thread_id).cloned();
        *self.active_turn_id.lock().await = active_turn;
        *self.active_thread_id.lock().await = Some(thread_id.to_string());
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), CallerError> {
        // Abort reader task
        if let Some(handle) = self.reader_handle.take() {
            handle.abort();
            let _ = handle.await;
        }

        // Kill child process
        if let Some(ref mut child) = self.child {
            let child_pid = child.id();
            if let Some(pid) = child_pid {
                let protected = HashSet::new();
                let _ = crate::platform::terminate_unprotected_descendants(pid, &protected).await;
            }
            let _ = child.kill().await;
            if let Some(pid) = child_pid {
                super::unregister_child_process(pid);
            }
        }

        // One-time hygiene for configs the removed legacy writer left
        // behind: an "Auto-generated by Intendant" config.toml in this
        // working dir is restored from its backup (or deleted when it was
        // created fresh). Never touches user-authored configs.
        if let Some(ref wd) = self
            .config_working_dir
            .take()
            .or_else(|| self.working_dir.clone())
        {
            let codex_dir = wd.join(".codex");
            let config_path = codex_dir.join("config.toml");
            let backup_path = codex_dir.join("config.toml.intendant-backup");
            let ours = std::fs::read_to_string(&config_path)
                .map(|existing| existing.contains("# Auto-generated by Intendant"))
                .unwrap_or(false);
            if ours {
                if backup_path.exists() {
                    let _ = std::fs::rename(&backup_path, &config_path);
                } else {
                    let _ = std::fs::remove_file(&config_path);
                }
            }
        }

        // Drop handles
        self.writer = None;
        self.event_tx = None;
        self.child = None;
        self.turn_descendant_baseline = None;
        self.active_turn_id.lock().await.take();
        self.active_thread_id.lock().await.take();

        Ok(())
    }
}

impl Drop for CodexAgent {
    fn drop(&mut self) {
        // Kill the child process synchronously to prevent orphans.
        if let Some(ref mut child) = self.child {
            let child_pid = child.id();
            if let Some(pid) = child_pid {
                let protected = HashSet::new();
                let _ = crate::platform::terminate_unprotected_descendants_now(pid, &protected);
            }
            let _ = child.start_kill();
            if let Some(pid) = child_pid {
                super::unregister_child_process(pid);
            }
        }
        if let Some(handle) = self.reader_handle.take() {
            handle.abort();
        }
    }
}

// ---------------------------------------------------------------------------
// Codex token-usage and CWD helpers (relocated from retired context_trace.rs)
// ---------------------------------------------------------------------------

pub(crate) fn first_u64_at(value: &serde_json::Value, paths: &[&str]) -> Option<u64> {
    paths
        .iter()
        .find_map(|path| value.pointer(path).and_then(|v| v.as_u64()))
}

pub(crate) fn codex_usage_bucket<'a>(
    value: &'a serde_json::Value,
    names: &[&str],
) -> Option<&'a serde_json::Value> {
    for name in names {
        if let Some(v) = value.get(*name) {
            return Some(v);
        }
        if let Some(info) = value.get("info") {
            if let Some(v) = info.get(*name) {
                return Some(v);
            }
        }
    }
    None
}

pub(crate) fn codex_usage_total_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(
        value,
        &[
            "/last/totalTokens",
            "/last/total_tokens",
            "/last_token_usage/totalTokens",
            "/last_token_usage/total_tokens",
            "/total/totalTokens",
            "/total/total_tokens",
            "/total_token_usage/totalTokens",
            "/total_token_usage/total_tokens",
            "/info/last/totalTokens",
            "/info/last/total_tokens",
            "/info/last_token_usage/totalTokens",
            "/info/last_token_usage/total_tokens",
            "/info/total/totalTokens",
            "/info/total/total_tokens",
            "/info/total_token_usage/totalTokens",
            "/info/total_token_usage/total_tokens",
            "/totalTokens",
            "/total_tokens",
        ],
    )
}

pub(crate) fn codex_usage_component_tokens(value: &serde_json::Value) -> u64 {
    first_u64_at(value, &["/inputTokens", "/input_tokens"])
        .unwrap_or(0)
        .saturating_add(
            first_u64_at(value, &["/cachedInputTokens", "/cached_input_tokens"]).unwrap_or(0),
        )
        .saturating_add(first_u64_at(value, &["/outputTokens", "/output_tokens"]).unwrap_or(0))
        .saturating_add(
            first_u64_at(
                value,
                &["/reasoningOutputTokens", "/reasoning_output_tokens"],
            )
            .unwrap_or(0),
        )
}

pub(crate) fn codex_usage_token_count_kind(
    value: &serde_json::Value,
) -> Option<AgentContextTokenCountKind> {
    if let Some(last) = codex_usage_bucket(value, &["last", "last_token_usage"]) {
        let total = first_u64_at(last, &["/totalTokens", "/total_tokens"])?;
        return Some(if total > 0 && codex_usage_component_tokens(last) > 0 {
            AgentContextTokenCountKind::BackendReported
        } else {
            AgentContextTokenCountKind::LocalEstimate
        });
    }

    let total = first_u64_at(value, &["/totalTokens", "/total_tokens"])?;
    Some(if total > 0 && codex_usage_component_tokens(value) > 0 {
        AgentContextTokenCountKind::BackendReported
    } else {
        AgentContextTokenCountKind::Unknown
    })
}

pub(crate) fn codex_usage_context_window(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(
        value,
        &[
            "/modelContextWindow",
            "/model_context_window",
            "/contextWindow",
            "/context_window",
            "/info/modelContextWindow",
            "/info/model_context_window",
            "/info/contextWindow",
            "/info/context_window",
        ],
    )
}

pub(crate) fn codex_usage_hard_context_window(value: &serde_json::Value) -> Option<u64> {
    let hard_context_window = first_u64_at(
        value,
        &[
            "/modelHardContextWindow",
            "/model_hard_context_window",
            "/hardContextWindow",
            "/hard_context_window",
            "/info/modelHardContextWindow",
            "/info/model_hard_context_window",
            "/info/hardContextWindow",
            "/info/hard_context_window",
        ],
    )?;
    let context_window = codex_usage_context_window(value);
    Some(normalize_codex_hard_context_window(
        context_window,
        hard_context_window,
    ))
}

pub(crate) fn normalize_codex_hard_context_window(
    context_window: Option<u64>,
    hard_context_window: u64,
) -> u64 {
    const GPT_5_4_CODEX_SOFT_CONTEXT_WINDOW: u64 = 258_400;
    const GPT_5_4_CODEX_HARD_CONTEXT_WINDOW: u64 = 272_000;

    if context_window == Some(GPT_5_4_CODEX_SOFT_CONTEXT_WINDOW)
        && hard_context_window <= GPT_5_4_CODEX_SOFT_CONTEXT_WINDOW
    {
        GPT_5_4_CODEX_HARD_CONTEXT_WINDOW
    } else {
        hard_context_window
    }
}

pub(crate) fn codex_usage_preserving_hard_context_window(
    mut usage: serde_json::Value,
    previous: Option<&serde_json::Value>,
) -> serde_json::Value {
    let Some(previous_hard) = previous.and_then(codex_usage_hard_context_window) else {
        return usage;
    };
    if previous_hard == 0 {
        return usage;
    }

    let context_window = codex_usage_context_window(&usage);
    let should_preserve = match codex_usage_hard_context_window(&usage) {
        Some(current_hard) if current_hard > 0 => context_window.is_some_and(|context_window| {
            current_hard <= context_window && previous_hard > current_hard
        }),
        _ => true,
    };
    if !should_preserve {
        return usage;
    }

    if let Some(object) = usage.as_object_mut() {
        object.insert(
            "model_hard_context_window".to_string(),
            serde_json::Value::from(previous_hard),
        );
    }
    usage
}

pub(crate) fn codex_context_pressure_floor_from_usage(
    usage: &serde_json::Value,
) -> Option<CodexContextPressureFloor> {
    if codex_usage_token_count_kind(usage) != Some(AgentContextTokenCountKind::BackendReported) {
        return None;
    }
    let token_count = codex_usage_total_tokens(usage)?;
    let context_window = codex_usage_context_window(usage)?;
    if context_window == 0 || token_count < context_window {
        return None;
    }
    Some(CodexContextPressureFloor {
        token_count,
        context_window,
        hard_context_window: codex_usage_hard_context_window(usage),
    })
}

pub(crate) async fn update_codex_context_pressure_floor(
    context_pressure_floor: &Arc<Mutex<Option<CodexContextPressureFloor>>>,
    usage: &serde_json::Value,
) {
    let Some(new_floor) = codex_context_pressure_floor_from_usage(usage) else {
        return;
    };
    let mut floor = context_pressure_floor.lock().await;
    match *floor {
        Some(existing)
            if existing.context_window == new_floor.context_window
                && existing.token_count >= new_floor.token_count => {}
        _ => *floor = Some(new_floor),
    }
}

pub(crate) fn codex_response_cwd(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/cwd")
        .or_else(|| value.pointer("/thread/cwd"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn codex_thread_settings_cwd(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/threadSettings/cwd")
        .or_else(|| value.pointer("/thread_settings/cwd"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn codex_paths_match(requested: &Path, actual: &str) -> bool {
    codex_path_compare_key(requested) == codex_path_compare_key(Path::new(actual))
}

pub(crate) fn codex_path_compare_key(path: &Path) -> String {
    let normalized = codex_lexically_normalize_path(path);
    let mut key = normalized.to_string_lossy().replace('\\', "/");
    while key.len() > 1 && key.ends_with('/') && !key.ends_with(":/") {
        key.pop();
    }
    key
}

pub(crate) fn codex_lexically_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn codex_usage_input_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(value, &["/inputTokens", "/input_tokens"])
}

pub(crate) fn codex_usage_output_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(value, &["/outputTokens", "/output_tokens"])
}

pub(crate) fn codex_usage_cached_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(
        value,
        &[
            "/cachedInputTokens",
            "/cached_input_tokens",
            "/cachedTokens",
            "/cached_tokens",
        ],
    )
}

pub(crate) fn codex_usage_cache_write_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(
        value,
        &[
            "/cacheWriteTokens",
            "/cache_write_tokens",
            "/cacheCreationTokens",
            "/cache_creation_tokens",
            "/inputTokensDetails/cacheWriteTokens",
            "/input_tokens_details/cache_write_tokens",
        ],
    )
}

pub(crate) fn codex_usage_snapshot(
    value: &serde_json::Value,
    model: &str,
) -> Option<AgentUsageSnapshot> {
    if codex_usage_token_count_kind(value) != Some(AgentContextTokenCountKind::BackendReported) {
        return None;
    }

    let total = codex_usage_bucket(value, &["total", "total_token_usage"]).unwrap_or(value);
    let last = codex_usage_bucket(value, &["last", "last_token_usage"]);

    let prompt_tokens = codex_usage_input_tokens(total)?;
    let completion_tokens = codex_usage_output_tokens(total).unwrap_or(0);
    let cached_tokens = codex_usage_cached_tokens(total).unwrap_or(0);
    let cache_creation_tokens = codex_usage_cache_write_tokens(total).unwrap_or(0);
    let total_tokens = first_u64_at(total, &["/totalTokens", "/total_tokens"])
        .unwrap_or_else(|| prompt_tokens + completion_tokens);
    let tokens_used = last
        .and_then(|u| first_u64_at(u, &["/totalTokens", "/total_tokens"]))
        .unwrap_or(total_tokens);
    let context_window = codex_usage_context_window(value).unwrap_or(0);
    let hard_context_window = codex_usage_hard_context_window(value);
    let usage_pct = if context_window > 0 {
        tokens_used as f64 / context_window as f64 * 100.0
    } else {
        0.0
    };

    let last_cache_read_tokens = last.and_then(codex_usage_cached_tokens).unwrap_or(0);
    let last_cache_creation_tokens = last.and_then(codex_usage_cache_write_tokens).unwrap_or(0);
    let last_uncached_input_tokens = last
        .and_then(codex_usage_input_tokens)
        .unwrap_or(0)
        .saturating_sub(last_cache_read_tokens.saturating_add(last_cache_creation_tokens));

    Some(AgentUsageSnapshot {
        provider: "openai".to_string(),
        model: model.to_string(),
        tokens_used,
        context_window,
        hard_context_window,
        usage_pct,
        prompt_tokens,
        completion_tokens,
        cached_tokens,
        cache_creation_tokens,
        last_cache_read_tokens,
        last_cache_creation_tokens,
        last_uncached_input_tokens,
        cache_ttl_seconds: (last_cache_creation_tokens > 0).then_some(30 * 60),
        limits: Vec::new(),
    })
}
