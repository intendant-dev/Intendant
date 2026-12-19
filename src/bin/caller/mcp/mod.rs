//! MCP (Model Context Protocol) server for Intendant.
//!
//! This module implements an MCP server that exposes Intendant's full state and
//! controls via the standard protocol. It is architecturally a frontend peer of
//! the web dashboard and the control socket: all of them consume the same
//! [`EventBus`] events, and control intents arrive as
//! [`ControlMsg`](crate::event::ControlMsg). The approval/input tools and the
//! matching `ControlMsg` arms feed the same state helpers
//! ([`resolve_pending_approval`] & co.), so both entry points stay in lockstep.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock as Content, Implementation, ListResourcesResult,
        PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
        ReadResourceResult, Resource, ResourceContents, ResourceUpdatedNotificationParam,
        ServerCapabilities, ServerInfo, SubscribeRequestParams, UnsubscribeRequestParams,
    },
    schemars,
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

use crate::autonomy::{AutonomyLevel, SharedAutonomy};
use crate::control;
use crate::event::{AppEvent, ApprovalRegistry, ApprovalResponse, ControlMsg, EventBus};
use crate::frontend::{
    self, ApprovalSnapshot, HumanQuestionSnapshot, LogEntrySnapshot, StateResult, StatusSnapshot,
};
use crate::types::OutboundEvent;
use crate::types::{truncate_str, LogLevel, Phase, Verbosity};
use crate::FollowUpMessage;

mod controller_loop;
pub(crate) use controller_loop::*;
mod commands;
pub(crate) use commands::*;
mod events;
pub(crate) use events::*;
mod state;
pub(crate) use state::*;
mod facade;
mod tool_gate;
pub(crate) use facade::{facade_gate_operation, facade_resolved_tool, facade_tool_advertised};
pub(crate) use tool_gate::*;
mod tool_params;
pub(crate) use tool_params::*;
// tools_managed / tools_display / tools_peer contribute impl-block
// methods only — nothing importable, so no re-export. tools_notes also
// exports the session-note caps, which `intendant ctl session note`
// enforces client-side (derive, don't mirror); tools_ask likewise exports
// its caps for `intendant ctl ask` / `ctl notify`, plus the pending-ask
// probe the session supervisor's approval routing consults.
mod tools_ask;
pub(crate) use tools_ask::{
    ask_user_question_pending, build_ask_user_questions, register_pending_ask,
    DecodedPreviewSource, ASK_USER_DEFAULT_WAIT_SECS, ASK_USER_MAX_HTML_BYTES,
    ASK_USER_MAX_OPTIONS, ASK_USER_MAX_PREVIEWS, ASK_USER_MAX_QUESTIONS,
    ASK_USER_MAX_TEXT_PREVIEW_BYTES, ASK_USER_MAX_WAIT_SECS, NOTIFY_USER_MAX_TEXT_BYTES,
};
// Test-support seam: production unregistration lives inside the waiter
// guards; cross-module tests (the agenda handle's inline-waiter stamps)
// clean the process-global registry through this.
#[cfg(test)]
pub(crate) use tools_ask::unregister_pending_ask;
mod tools_bounded_cu;
pub(crate) use tools_bounded_cu::CuSessionParams;
mod tools_codex_cloud;
mod tools_display;
mod tools_events;
mod tools_feedback;
mod tools_macos_monitor;
pub(crate) use tools_feedback::DogfoodReportParams;
mod tools_task_browser;
mod tools_terminal;
pub(crate) use tools_terminal::{
    TerminalCloseParams, TerminalOpenParams, TerminalReadParams, TerminalResizeParams,
    TerminalWriteParams,
};
mod sdk_tasks;
pub(crate) use sdk_tasks::RemoteTasks;
mod tools_managed;
mod tools_notes;
mod tools_remote_compute;
mod tools_whoami;
pub(crate) use tools_notes::{
    note_image_extension, SESSION_NOTE_MAX_IMAGES, SESSION_NOTE_MAX_IMAGE_BYTES,
    SESSION_NOTE_MAX_TEXT_BYTES, SESSION_NOTE_MAX_TOTAL_IMAGE_BYTES,
};
mod tools_peer;

const CONTEXT_PRESSURE_REWIND_THRESHOLD_PCT: f64 = 85.0;
const DENSITY_MAINTENANCE_ANCHOR_LIST_LIMIT: usize = 1;

/// Formats agent stdout/stderr into one log entry for the MCP log surface.
///
/// Delegates parsing to the shared `presence_core::format_agent_output`
/// (which replaces embedded base64 images with `[mime/type N KB]` markers),
/// then appends a `[stderr] ...` tail if the raw stderr is non-empty.
fn format_agent_output_with_stderr(stdout: &str, stderr: &str) -> String {
    let mut text = presence_core::format_agent_output(stdout).text;
    if !stderr.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[stderr] ");
        text.push_str(stderr.trim());
    }
    text
}

// ---------------------------------------------------------------------------
// Task launcher: allows MCP to start agent loops on demand
// ---------------------------------------------------------------------------

/// The Intendant MCP server. Exposes tools (actions) and resources (observations)
/// that mirror the TUI exactly.
#[derive(Clone)]
pub struct IntendantServer {
    state: SharedMcpState,
    bus: EventBus,
    /// HTTP/ctl is an observer and control-plane client, not the owner of a
    /// task launcher or managed sessions' approval responders. Route daemon
    /// actions through `ControlMsg` so the session supervisor remains the
    /// single writer and resolves the exact session-owned registry.
    http_control_plane_facade: bool,
    /// Restart-only developer opt-in, captured at the transport edge. Neither
    /// IAM root authority nor a request field can enable dogfooding.
    dev_dogfood_enabled: bool,
    /// The home dir persisted-session lookups resolve against. Resolved
    /// once at construction (the MCP transport edge); tests inject a temp
    /// home via [`IntendantServer::new_with_home`] so fixtures never read
    /// or write the machine's real `~/.intendant` store.
    home: std::path::PathBuf,
    tool_router: ToolRouter<Self>,
}

impl IntendantServer {
    pub fn new(state: SharedMcpState, bus: EventBus) -> Self {
        Self::new_with_home(state, bus, crate::platform::home_dir())
            .with_dev_dogfood_enabled(tools_feedback::developer_opt_in_from_env())
    }

    pub fn new_with_home(state: SharedMcpState, bus: EventBus, home: std::path::PathBuf) -> Self {
        Self {
            state,
            bus,
            http_control_plane_facade: false,
            dev_dogfood_enabled: false,
            home,
            tool_router: Self::tool_router(),
        }
    }

    pub fn new_http(state: SharedMcpState, bus: EventBus) -> Self {
        Self::new_http_with_home(state, bus, crate::platform::home_dir())
            .with_dev_dogfood_enabled(tools_feedback::developer_opt_in_from_env())
    }

    fn with_dev_dogfood_enabled(mut self, enabled: bool) -> Self {
        self.dev_dogfood_enabled = enabled;
        self
    }

    pub(crate) fn new_http_with_home(
        state: SharedMcpState,
        bus: EventBus,
        home: std::path::PathBuf,
    ) -> Self {
        spawn_http_observation_listener(state.clone(), bus.subscribe());
        let mut server = Self::new_with_home(state, bus, home);
        server.http_control_plane_facade = true;
        server
    }

    /// The daemon's agenda ledger handle, when this server shape carries
    /// one (set by the gateway/daemon wiring; `None` on bare stdio
    /// servers, where agenda surfaces answer "unavailable").
    pub(crate) async fn agenda_handle(
        &self,
    ) -> Option<std::sync::Arc<crate::agenda::AgendaHandle>> {
        self.state.read().await.agenda.clone()
    }

    pub(crate) async fn handover_runtime(
        &self,
    ) -> Option<std::sync::Arc<crate::handover::HandoverRuntime>> {
        self.state.read().await.handover.clone()
    }

    /// The gateway's shell PTY registry, when this server shape carries
    /// one (`None` on bare stdio servers — terminal tools answer
    /// "unavailable").
    pub(crate) async fn terminal_registry(
        &self,
    ) -> Option<std::sync::Arc<crate::terminal::TerminalRegistry>> {
        self.state.read().await.terminal.clone()
    }

    /// Sync best-effort boot wiring for the terminal registry (the
    /// gateway's setup path is not async — same pattern as
    /// [`Self::handover_runtime_now`]). Returns whether the handle landed;
    /// at boot the state lock is uncontended, so a `false` is loud news.
    pub(crate) fn set_terminal_registry_now(
        &self,
        registry: std::sync::Arc<crate::terminal::TerminalRegistry>,
    ) -> bool {
        match self.state.try_write() {
            Ok(mut state) => {
                state.terminal = Some(registry);
                true
            }
            Err(_) => false,
        }
    }

    /// Sync best-effort read for boot-time wiring in non-async spawn
    /// paths (uncontended at boot; `None` on contention is the safe
    /// degrade — the consumer treats it as "no handover shape").
    pub(crate) fn handover_runtime_now(
        &self,
    ) -> Option<std::sync::Arc<crate::handover::HandoverRuntime>> {
        self.state
            .try_read()
            .ok()
            .and_then(|state| state.handover.clone())
    }

    async fn agenda_list_inner(
        &self,
        params: AgendaListParams,
    ) -> Result<serde_json::Value, String> {
        let Some(agenda) = self.agenda_handle().await else {
            return Err("agenda unavailable on this daemon".to_string());
        };
        let status = params
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                serde_json::from_value::<crate::agenda::AgendaStatus>(serde_json::Value::String(
                    s.to_ascii_lowercase(),
                ))
                .map_err(|_| format!("unknown status '{s}' (open, done, or retired)"))
            })
            .transpose()?;
        // The additive filters compose: delta cursor, then search, then
        // status; `shape` picks the item grain last. Absent all = the
        // frozen bare full-ledger shape (ruling R-AS1).
        let summary = match params.shape.as_deref().map(str::trim) {
            None | Some("") | Some("full") => false,
            Some("summary") => true,
            Some(other) => return Err(format!("unknown shape '{other}' (full or summary)")),
        };
        let window = crate::agenda::AgendaWindow::parse(params.window.as_deref())?;
        let read = agenda.serving_read(params.since_seq);
        let mut items = read.served;
        if let Some(q) = params.q.as_deref().filter(|q| !q.trim().is_empty()) {
            items.retain(|item| crate::agenda::matches_query(item, q));
        }
        // One shared window/paging implementation with the HTTP core
        // (S6); the page cursor rides back as `next_page`.
        let next_page = crate::agenda::apply_window(
            &mut items,
            window,
            Some(crate::agenda::AgendaArchivePage {
                before: params.before,
                before_id: params.before_id.clone(),
                limit: params.limit,
            }),
            crate::agenda::now_ms(),
        );
        if let Some(status) = status {
            items.retain(|item| item.status == status);
        }
        let items_value = if summary {
            serde_json::to_value(crate::agenda::summarize(&read.all, &items))
        } else {
            serde_json::to_value(&items)
        }
        .map_err(|err| format!("encoding agenda items: {err}"))?;
        let mut body = serde_json::json!({
            "items": items_value,
            "counts": read.counts,
            "skipped_lines": read.skipped_lines,
            "seq": read.seq,
        });
        if let Some((before, before_id)) = next_page {
            body.as_object_mut().expect("object body").insert(
                "next_page".to_string(),
                serde_json::json!({ "before": before, "before_id": before_id }),
            );
        }
        Ok(body)
    }

    /// One item at full decorated grain by exact id or unique prefix
    /// (Track AS S7 — the tool twin of `GET /api/agenda/items/{id}`,
    /// ruling Q5 semantics): exact wins; an ambiguous prefix refuses by
    /// name with a bounded candidate list; single-item watchers stop
    /// polling the world.
    async fn agenda_item_inner(
        &self,
        params: AgendaItemParams,
    ) -> Result<serde_json::Value, String> {
        let Some(agenda) = self.agenda_handle().await else {
            return Err("agenda unavailable on this daemon".to_string());
        };
        let id = params.id.trim();
        match agenda.resolve_prefix(id) {
            crate::agenda::AgendaPrefixResolution::One(item) => {
                let mut body = serde_json::json!({ "item": *item });
                // Derived territory sibling — same block the item route
                // serves, so `ctl agenda show` (the supervised adoption
                // lane) sees the working set too.
                if let Some(working_set) = agenda.working_set(&item.id) {
                    if working_set.total > 0 {
                        body.as_object_mut().expect("object body").insert(
                            "working_set".to_string(),
                            serde_json::to_value(&working_set).expect("working set serializes"),
                        );
                    }
                }
                Ok(body)
            }
            crate::agenda::AgendaPrefixResolution::Ambiguous(candidates) => Err(format!(
                "ambiguous agenda id prefix '{id}': {}",
                candidates
                    .into_iter()
                    .map(|(id, title)| format!("{id} ({title})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            crate::agenda::AgendaPrefixResolution::None => {
                Err(format!("no agenda item matches '{id}'"))
            }
        }
    }

    async fn agenda_op_inner(
        &self,
        cmd: crate::agenda::AgendaCommand,
        actor: &crate::access::actor::ActorBinding,
    ) -> Result<serde_json::Value, String> {
        let Some(agenda) = self.agenda_handle().await else {
            return Err("agenda unavailable on this daemon".to_string());
        };
        // Attribution comes from the gate-resolved actor the dispatch
        // carried in — never from tool arguments or query echoes.
        match agenda.apply(cmd, crate::agenda::AgendaActor::from_binding(actor)) {
            Ok(item) => Ok(serde_json::json!({ "item": item })),
            Err(err) => Err(err.to_string()),
        }
    }

    /// The daemon's Memory service handle, if this server carries one
    /// (set by the gateway/daemon wiring; `None` on bare stdio servers,
    /// where memory surfaces answer "unavailable").
    pub(crate) async fn memory_handle(
        &self,
    ) -> Option<std::sync::Arc<crate::memory::MemoryHandle>> {
        self.state.read().await.memory.clone()
    }

    async fn memory_search_inner(
        &self,
        params: MemorySearchParams,
    ) -> Result<serde_json::Value, String> {
        let Some(memory) = self.memory_handle().await else {
            return Err("memory service unavailable on this daemon".to_string());
        };
        let args = crate::memory::SearchArgs {
            query: params.query.unwrap_or_default(),
            limit: params.limit.unwrap_or(10),
            include_candidates: params.include_candidates.unwrap_or(false),
        };
        Ok(serde_json::json!({
            "results": memory.search(&args),
            "durability": memory.durability_label(),
        }))
    }

    async fn memory_read_inner(
        &self,
        params: MemoryReadParams,
    ) -> Result<serde_json::Value, String> {
        let Some(memory) = self.memory_handle().await else {
            return Err("memory service unavailable on this daemon".to_string());
        };
        match memory.read(&params.id) {
            Ok(claim) => Ok(serde_json::json!({ "claim": claim })),
            Err(err) => Err(err.to_string()),
        }
    }

    async fn memory_judge_inner(
        &self,
        args: crate::memory::JudgeArgs,
        actor: &crate::access::actor::ActorBinding,
    ) -> Result<serde_json::Value, String> {
        let Some(memory) = self.memory_handle().await else {
            return Err("memory service unavailable on this daemon".to_string());
        };
        match memory.judge(args, actor) {
            Ok(claim) => Ok(serde_json::json!({ "claim": claim })),
            Err(err) => Err(err.to_string()),
        }
    }

    async fn memory_propose_inner(
        &self,
        args: crate::memory::ProposeArgs,
        actor: &crate::access::actor::ActorBinding,
    ) -> Result<serde_json::Value, String> {
        let Some(memory) = self.memory_handle().await else {
            return Err("memory service unavailable on this daemon".to_string());
        };
        // Attribution comes from the gate-resolved actor the dispatch
        // carried in — never from tool arguments or the dispatch
        // session parameter (which tokenless lanes fill from query
        // echoes). The service maps the binding into the claim's own
        // provenance fields and defaults unstated session CONTEXT
        // from the gate-bound session.
        match memory.propose(args, actor) {
            Ok(claim) => Ok(serde_json::json!({ "claim": claim })),
            Err(err) => Err(err.to_string()),
        }
    }

    async fn start_task_internal(
        &self,
        task: String,
        source: &str,
        orchestrate: Option<bool>,
    ) -> Result<(), String> {
        start_task_with_state(&self.state, &self.bus, task, source, orchestrate).await
    }

    async fn run_scheduled_controller_restart(&self) -> Result<String, String> {
        run_scheduled_controller_restart_with_state(&self.state, &self.bus).await
    }

    async fn dispatch_codex_thread_action_and_wait(
        &self,
        session_id: Option<String>,
        op: String,
        params: serde_json::Value,
        timeout_message: String,
    ) -> String {
        let mut result_rx = self.bus.subscribe();
        self.bus
            .send(AppEvent::ControlCommand(ControlMsg::CodexThreadAction {
                session_id: session_id.clone(),
                op: op.clone(),
                params,
                origin: Some("mcp".to_string()),
            }));

        match tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                match result_rx.recv().await {
                    Ok(AppEvent::CodexThreadActionResult {
                        session_id: result_session_id,
                        action,
                        success,
                        message,
                        ..
                    }) if action == op
                        && codex_thread_action_result_targets_session(
                            &session_id,
                            &result_session_id,
                        ) =>
                    {
                        if success {
                            return message;
                        }
                        return format!("{op} failed: {message}");
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return format!("{timeout_message}; event bus closed before result");
                    }
                }
            }
        })
        .await
        {
            Ok(message) => message,
            Err(_) => format!("{timeout_message}; timed out waiting for result"),
        }
    }

    /// Return MCP tool definitions as JSON for the HTTP transport.
    /// Schemas are flattened (all `$ref`/`$defs` inlined) for compatibility
    /// with clients that don't resolve JSON Schema references (e.g. Codex).
    #[allow(dead_code)]
    pub async fn list_tools_json(&self) -> serde_json::Value {
        self.list_tools_json_for_session(None, None, None).await
    }

    pub async fn list_tools_json_for_session(
        &self,
        session_id: Option<&str>,
        managed_context_override: Option<bool>,
        tool_profile: Option<&str>,
    ) -> serde_json::Value {
        let managed_context = self
            .state
            .read()
            .await
            .exposed_codex_managed_context_enabled_for(session_id, managed_context_override);
        if let Some(profile) = tool_profile.map(str::trim).filter(|p| !p.is_empty()) {
            if !known_tool_profile(profile) {
                eprintln!(
                    "[mcp] unknown tool_profile {profile:?} — advertising the core bootstrap \
                     set (hidden tools stay callable; known profiles: {})",
                    known_tool_profile_names()
                );
            }
        }
        // Router tool definitions are static per process, but every call
        // used to re-serialize and ref-inline all ~50 schemas. Build the
        // unfiltered set once; per-request work is the name-keyed
        // profile/managed-context filter plus a clone of the surviving
        // definitions.
        let router_definitions: &'static [serde_json::Value] = {
            static DEFINITIONS: std::sync::OnceLock<Vec<serde_json::Value>> =
                std::sync::OnceLock::new();
            DEFINITIONS.get_or_init(|| {
                self.tool_router
                    .list_all()
                    .iter()
                    .map(|tool| {
                        let mut schema =
                            serde_json::to_value(&*tool.input_schema).unwrap_or_default();
                        inline_schema_refs(&mut schema);
                        ensure_object_typed_schema_root(&mut schema);
                        serde_json::json!({
                            "name": tool.name,
                            "description": tool.description,
                            "inputSchema": schema,
                        })
                    })
                    .collect()
            })
        };
        let mut tools: Vec<serde_json::Value> = router_definitions
            .iter()
            .filter(|tool| {
                tool.get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| {
                        tool_allowed_for_profile(name, managed_context, tool_profile)
                    })
            })
            .cloned()
            .collect();
        append_manual_http_tool_definitions(&mut tools, managed_context, tool_profile);
        // Feature availability is separate from profile shaping and IAM. Apply
        // it after both definition sources so full/unprofiled listings, cached
        // schemas and every transport using this listing obey the same opt-in.
        tools.retain(|tool| self.dev_dogfood_enabled || tool["name"].as_str() != Some("report"));
        serde_json::json!({ "tools": tools })
    }

    /// Dispatch a tool call by name for the HTTP transport.
    #[allow(dead_code)]
    pub async fn call_tool_by_name(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<CallToolResult, String> {
        self.call_tool_by_name_for_session(name, args, None, None)
            .await
    }

    pub async fn call_tool_by_name_for_session(
        &self,
        name: &str,
        args: serde_json::Value,
        session_id: Option<&str>,
        managed_context_override: Option<bool>,
    ) -> Result<CallToolResult, String> {
        // Fail-closed default: a dispatch path that doesn't state its surface
        // is scoped (internal self-calls, tests) and its actor is explicitly
        // unattributed. The HTTP gate and the dashboard tunnel pass their
        // bound principal's surface via `call_tool_by_name_as_caller`.
        self.call_tool_by_name_as_caller(
            name,
            args,
            session_id,
            managed_context_override,
            ToolCaller::scoped_unattributed(),
        )
        .await
    }

    pub async fn call_tool_by_name_as_caller(
        &self,
        name: &str,
        args: serde_json::Value,
        session_id: Option<&str>,
        managed_context_override: Option<bool>,
        caller: ToolCaller,
    ) -> Result<CallToolResult, String> {
        // Trust keeps the historical `caller` name (it rides into display
        // and shared-view tools); the actor feeds attribution-recording
        // tools (agenda ops, Memory P1 proposals next).
        let ToolCaller {
            trust: caller,
            actor,
            session_credential_epoch,
            fs_scope,
        } = caller;
        if let Some(epoch) = session_credential_epoch.as_deref() {
            let current = actor
                .session_id
                .as_deref()
                .and_then(crate::web_gateway::supervised_mcp_registration_epoch);
            if actor.kind != crate::access::actor::ActorKind::AgentSession
                || current.as_deref() != Some(epoch)
            {
                return Ok(text_tool_error(
                    "supervised session credential changed; no action dispatched",
                ));
            }
        }
        fn parse_params<T: serde::de::DeserializeOwned>(
            args: serde_json::Value,
        ) -> Result<Parameters<T>, String> {
            serde_json::from_value(args)
                .map(Parameters)
                .map_err(|e| e.to_string())
        }

        // The rewind-only pressure gate applies to the RESOLVED tool for
        // the facade executors: they recurse with the resolved name and
        // meet this same gate there, so recovery commands (`context
        // rewind` et al.) stay reachable through the facade while every
        // other resolved command still gets the pressure guidance.
        // `help`/`docs` answer directly (no recursion), so they stay
        // behind the envelope gate — under pressure they would only add
        // context.
        if !facade::is_facade_executor(name) {
            if let Some(message) = self.state.read().await.rewind_only_gate_message_for(
                name,
                session_id,
                managed_context_override,
            ) {
                return Ok(text_tool_error(message));
            }
        }
        if (managed_context_tool(name) || fission_tool(name))
            && !self
                .state
                .read()
                .await
                .exposed_codex_managed_context_enabled_for(session_id, managed_context_override)
        {
            return Ok(text_tool_error(
                "Codex managed context is disabled for this session. Set `[agent.codex] managed_context = \"managed\"` before starting the task, or choose Managed context = managed in the dashboard, to enable list_rewind_anchors/inspect_rewind_anchor/rewind_context/rewind_backout and the fission tools fission_spawn/fission_control/claim_fission_canonical.".to_string(),
            ));
        }

        match name {
            // The facade's risk-lane executors. The live ingress gates
            // already authorized the RESOLVED command's operation via
            // `facade_gate_operation` (resolve-before-authorize); this arm
            // re-plans — pure and deterministic over the same inputs, so
            // both resolutions name the same command — and executes it
            // under the caller's own principal. The facade is a router,
            // not a privilege: a parse failure is a tool error, never a
            // dispatch.
            "inspect" | "act" | "authorize" => {
                match facade::plan_for_meta(name, &args).and_then(|mut planned| {
                    // Seed-declared identity defaults (carried out-of-band
                    // on the plan) become THIS caller's identity: the
                    // gate-bound session when one exists, else the
                    // principal, else the facade label — so two facade
                    // sessions never collide as one holder.
                    // When-vocabulary values (`--at +2h`) resolve here
                    // too, so their parse failures land as tool errors
                    // exactly like plan failures.
                    let identity = actor
                        .session_id
                        .as_deref()
                        .or(actor.principal_id.as_deref())
                        .unwrap_or("facade");
                    facade::substitute_dispatch_sentinels(&mut planned, identity)?;
                    Ok(planned)
                }) {
                    Ok(planned) => {
                        Box::pin(self.call_tool_by_name_as_caller(
                            planned.tool,
                            planned.args,
                            session_id,
                            managed_context_override,
                            ToolCaller {
                                trust: caller,
                                actor,
                                session_credential_epoch,
                                fs_scope,
                            },
                        ))
                        .await
                    }
                    Err(message) => {
                        // Parse failures still respect rewind-only pressure:
                        // probed with the envelope name (a non-recovery tool),
                        // so a malformed call under pressure gets the recovery
                        // guidance instead of registry-shaped error output.
                        if let Some(pressure) =
                            self.state.read().await.rewind_only_gate_message_for(
                                name,
                                session_id,
                                managed_context_override,
                            )
                        {
                            return Ok(text_tool_error(pressure));
                        }
                        Ok(text_tool_error(message))
                    }
                }
            }
            "help" => Ok(text_tool_result(facade::render_help(&args))),
            "docs" => Ok(text_tool_result(facade::render_docs(&args))),
            "report" => {
                let Parameters(params) = parse_params::<DogfoodReportParams>(args)?;
                Ok(match self.report_dogfood_inner(params, &actor).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("report failed: {message}")),
                })
            }
            "events" => {
                let Parameters(params) = parse_params::<tools_events::EventsParams>(args)?;
                Ok(text_tool_result(
                    self.events_tool(params, caller, &actor).await,
                ))
            }
            "get_status" => Ok(text_tool_result(
                self.get_status_for_session(session_id, managed_context_override)
                    .await,
            )),
            // Identity is answered from the gate-resolved actor alone — the
            // lane's default session id is deliberately not consulted, so
            // the report never claims a session the caller didn't
            // authenticate as.
            "whoami" => Ok(text_tool_result(self.whoami_for_caller(&actor).await)),
            "get_logs" => {
                let Parameters(params) = parse_params::<GetLogsParams>(args)?;
                Ok(text_tool_result(
                    self.get_logs_for_session(params, session_id).await,
                ))
            }
            "get_pending_approval" => Ok(text_tool_result(
                self.get_pending_approval_scoped(McpToolScope::from_actor(&actor))
                    .await,
            )),
            "get_pending_input" => Ok(text_tool_result(self.get_pending_input().await)),
            "approve" => {
                let Parameters(params) = parse_params::<ApproveParams>(args)?;
                Ok(text_tool_result(
                    self.approve_scoped(params, McpToolScope::from_actor(&actor))
                        .await,
                ))
            }
            "deny" => {
                let Parameters(params) = parse_params::<DenyParams>(args)?;
                Ok(text_tool_result(
                    self.deny_scoped(params, McpToolScope::from_actor(&actor))
                        .await,
                ))
            }
            "skip" => {
                let Parameters(params) = parse_params::<SkipParams>(args)?;
                Ok(text_tool_result(
                    self.skip_scoped(params, McpToolScope::from_actor(&actor))
                        .await,
                ))
            }
            "approve_all" => {
                let Parameters(params) = parse_params::<ApproveAllParams>(args)?;
                Ok(text_tool_result(
                    self.approve_all_scoped(params, McpToolScope::from_actor(&actor))
                        .await,
                ))
            }
            "respond" => {
                let params = parse_params::<RespondParams>(args)?;
                Ok(text_tool_result(self.respond(params).await))
            }
            "post_session_note" => {
                let Parameters(params) = parse_params::<PostSessionNoteParams>(
                    with_default_mcp_session_id(args, session_id),
                )?;
                Ok(match self.post_session_note_inner(params).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("post_session_note failed: {message}")),
                })
            }
            "ask_user" => {
                let Parameters(params) =
                    parse_params::<AskUserParams>(with_default_mcp_session_id(args, session_id))?;
                // The gate-resolved binding rides along so a parked (or
                // agenda-backed blocking) question records its provenance
                // — the asking session is what late-answer delivery
                // targets.
                Ok(match self.ask_user_inner_as_actor(params, &actor).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("ask_user failed: {message}")),
                })
            }
            "notify_user" => {
                let Parameters(params) = parse_params::<NotifyUserParams>(
                    with_default_mcp_session_id(args, session_id),
                )?;
                Ok(match self.notify_user_inner(params).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("notify_user failed: {message}")),
                })
            }
            "agenda_list" => {
                let Parameters(params) = parse_params::<AgendaListParams>(args)?;
                Ok(match self.agenda_list_inner(params).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("agenda_list failed: {message}")),
                })
            }
            "agenda_item" => {
                let Parameters(params) = parse_params::<AgendaItemParams>(args)?;
                Ok(match self.agenda_item_inner(params).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("agenda_item failed: {message}")),
                })
            }
            "agenda_op" => {
                // The tool args ARE the one agenda command vocabulary —
                // the same shape the HTTP body and tunnel params carry.
                let cmd: crate::agenda::AgendaCommand =
                    serde_json::from_value(args).map_err(|e| e.to_string())?;
                Ok(match self.agenda_op_inner(cmd, &actor).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("agenda_op failed: {message}")),
                })
            }
            "memory_search" => {
                let Parameters(params) = parse_params::<MemorySearchParams>(args)?;
                Ok(match self.memory_search_inner(params).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("memory_search failed: {message}")),
                })
            }
            "memory_read" => {
                let Parameters(params) = parse_params::<MemoryReadParams>(args)?;
                Ok(match self.memory_read_inner(params).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("memory_read failed: {message}")),
                })
            }
            "memory_propose" => {
                // The tool args ARE the propose vocabulary — the same
                // shape the HTTP body and tunnel params carry.
                let args: crate::memory::ProposeArgs =
                    serde_json::from_value(args).map_err(|e| e.to_string())?;
                Ok(match self.memory_propose_inner(args, &actor).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("memory_propose failed: {message}")),
                })
            }
            "memory_judge" => {
                // The tool args ARE the judge vocabulary — the same
                // shape the HTTP body and tunnel params carry. The
                // service's judgment choke (ruling R1) decides from
                // the gate-resolved actor; agent sessions get the
                // named actor-not-permitted denial here.
                let args: crate::memory::JudgeArgs =
                    serde_json::from_value(args).map_err(|e| e.to_string())?;
                Ok(match self.memory_judge_inner(args, &actor).await {
                    Ok(value) => text_tool_result(value.to_string()),
                    Err(message) => text_tool_error(format!("memory_judge failed: {message}")),
                })
            }
            "set_autonomy" => {
                let Parameters(params) = parse_params::<SetAutonomyParams>(args)?;
                Ok(text_tool_result(
                    self.set_autonomy_scoped(params, McpToolScope::from_actor(&actor))
                        .await,
                ))
            }
            "set_verbosity" => {
                let params = parse_params::<SetVerbosityParams>(args)?;
                Ok(text_tool_result(self.set_verbosity(params).await))
            }
            "quit" => Ok(text_tool_result(
                self.quit_scoped(McpToolScope::from_actor(&actor)).await,
            )),
            "start_task" => {
                let params =
                    parse_params::<StartTaskParams>(with_default_mcp_session_id(args, session_id))?;
                Ok(text_tool_result(self.start_task(params).await))
            }
            "rewind_context" => {
                let params = parse_params::<RewindContextParams>(with_default_mcp_session_id(
                    args, session_id,
                ))?;
                Ok(text_tool_result(self.rewind_context(params).await))
            }
            "list_rewind_anchors" => {
                let Parameters(params) = parse_params::<ListRewindAnchorsParams>(
                    with_default_mcp_session_id(args, session_id),
                )?;
                Ok(text_tool_result(
                    self.list_rewind_anchors_with_context(params, managed_context_override)
                        .await,
                ))
            }
            "inspect_rewind_anchor" => {
                let params = parse_params::<InspectRewindAnchorParams>(
                    with_default_mcp_session_id(args, session_id),
                )?;
                Ok(text_tool_result(self.inspect_rewind_anchor(params).await))
            }
            "rewind_backout" => {
                let params = parse_params::<RewindBackoutParams>(with_default_mcp_session_id(
                    args, session_id,
                ))?;
                Ok(text_tool_result(self.rewind_backout(params).await))
            }
            "claim_fission_canonical" => {
                let params = parse_params::<ClaimFissionCanonicalParams>(args)?;
                Ok(text_tool_result(self.claim_fission_canonical(params).await))
            }
            "fission_spawn" => {
                let params = parse_params::<FissionSpawnParams>(with_default_mcp_session_id(
                    args, session_id,
                ))?;
                Ok(text_tool_result(self.fission_spawn(params).await))
            }
            "fission_control" => {
                let params = parse_params::<FissionControlParams>(with_default_mcp_session_id(
                    args, session_id,
                ))?;
                Ok(text_tool_result(self.fission_control(params).await))
            }
            "schedule_controller_restart" => {
                let Parameters(params) = parse_params::<ScheduleControllerRestartParams>(args)?;
                Ok(text_tool_result(
                    self.schedule_controller_restart_scoped(
                        params,
                        McpToolScope::from_actor(&actor),
                    )
                    .await,
                ))
            }
            "controller_turn_complete" => {
                let params = parse_params::<ControllerTurnCompleteParams>(args)?;
                Ok(text_tool_result(
                    self.controller_turn_complete(params).await,
                ))
            }
            "get_restart_status" => Ok(text_tool_result(self.get_restart_status().await)),
            "cancel_controller_restart" => {
                let Parameters(params) = parse_params::<CancelControllerRestartParams>(args)?;
                Ok(text_tool_result(
                    self.cancel_controller_restart_scoped(params, McpToolScope::from_actor(&actor))
                        .await,
                ))
            }
            "request_controller_loop_halt" => {
                let params = parse_params::<RequestControllerLoopHaltParams>(args)?;
                Ok(text_tool_result(
                    self.request_controller_loop_halt(params).await,
                ))
            }
            "clear_controller_loop_halt" => {
                Ok(text_tool_result(self.clear_controller_loop_halt().await))
            }
            "intervene_controller_loop" => {
                let params = parse_params::<InterveneControllerLoopParams>(args)?;
                Ok(text_tool_result(
                    self.intervene_controller_loop(params).await,
                ))
            }
            "get_controller_loop_status" => {
                Ok(text_tool_result(self.get_controller_loop_status().await))
            }
            "list_codex_cloud_workers" => {
                let params = parse_params::<ListCodexCloudWorkersParams>(args)?;
                Ok(text_tool_result(
                    self.list_codex_cloud_workers(params).await,
                ))
            }
            "submit_codex_cloud_task" => {
                let params = parse_params::<SubmitCodexCloudTaskParams>(args)?;
                Ok(text_tool_result(self.submit_codex_cloud_task(params).await))
            }
            "follow_up_codex_cloud_task" => {
                let params = parse_params::<FollowUpCodexCloudTaskParams>(args)?;
                Ok(text_tool_result(
                    self.follow_up_codex_cloud_task(params).await,
                ))
            }
            "remote_command" => {
                let Parameters(params) = parse_params::<RemoteCommandParams>(args)?;
                Ok(text_tool_result(
                    self.remote_command_scoped(params, McpToolScope::from_actor(&actor))
                        .await,
                ))
            }
            "inspect_task_browser" => {
                let Parameters(params) = parse_params::<tools_task_browser::InspectRequest>(args)?;
                Ok(self
                    .task_browser_as_session(params.into(), actor, session_credential_epoch)
                    .await)
            }
            "task_browser" => {
                let Parameters(params) =
                    parse_params::<crate::browser_workspace::task_access::Request>(args)?;
                Ok(self
                    .task_browser_as_session(params, actor, session_credential_epoch)
                    .await)
            }
            "browser_workspace_providers" => {
                Ok(text_tool_result(self.browser_workspace_providers().await))
            }
            "list_browser_workspaces" => Ok(text_tool_result(
                self.list_browser_workspaces_as_caller(caller).await,
            )),
            "execute_browser_workspace_keyboard" => {
                let Parameters(params) =
                    parse_params::<crate::browser_workspace::managed_keyboard::Request>(args)?;
                let authority = self.macos_monitor_authority(caller).await;
                let result = crate::browser_workspace::managed_keyboard::execute(
                    params, &self.bus, authority,
                )
                .await;
                Ok(text_tool_result(
                    serde_json::to_string(&result).unwrap_or_default(),
                ))
            }
            "create_browser_workspace" => {
                let Parameters(params) = parse_params::<CreateBrowserWorkspaceParams>(args)?;
                Ok(text_tool_result(
                    self.create_browser_workspace_as_caller(params, caller)
                        .await,
                ))
            }
            "close_browser_workspace" => {
                let Parameters(params) = parse_params::<CloseBrowserWorkspaceParams>(args)?;
                Ok(text_tool_result(
                    self.close_browser_workspace_as_caller(params, caller).await,
                ))
            }
            "acquire_browser_workspace" => {
                if caller != ToolCallerTrust::OwnerSurface
                    && crate::browser_workspace::macos_workspace_request(name, &args).await
                {
                    return Ok(text_tool_error(
                        "macOS-bound browser workspaces require an owner surface",
                    ));
                }
                let params = parse_params::<AcquireBrowserWorkspaceParams>(args)?;
                Ok(text_tool_result(
                    self.acquire_browser_workspace(params).await,
                ))
            }
            "release_browser_workspace" => {
                if caller != ToolCallerTrust::OwnerSurface
                    && crate::browser_workspace::macos_workspace_request(name, &args).await
                {
                    return Ok(text_tool_error(
                        "macOS-bound browser workspaces require an owner surface",
                    ));
                }
                let params = parse_params::<ReleaseBrowserWorkspaceParams>(args)?;
                Ok(text_tool_result(
                    self.release_browser_workspace(params).await,
                ))
            }
            // Deprecated wire alias shares actor resolution, authorization and executor.
            "external_cu_session" | "external_cu_proof" => {
                let Parameters(params) = parse_params::<CuSessionParams>(args)?;
                Ok(text_tool_result(
                    self.external_cu_session_as_caller(params, caller, &actor)
                        .await,
                ))
            }
            "run_bounded_cu_task" => {
                let Parameters(params) = parse_params::<RunBoundedCuTaskParams>(args)?;
                Ok(text_tool_result(
                    self.run_bounded_cu_task_as_caller(params, caller).await,
                ))
            }
            "terminal_list" => Ok(text_tool_result(
                self.terminal_list_tool(caller, &actor).await,
            )),
            "terminal_open" => {
                let Parameters(params) = parse_params::<TerminalOpenParams>(args)?;
                Ok(text_tool_result(
                    self.terminal_open_tool(params, caller, &actor, fs_scope)
                        .await,
                ))
            }
            "terminal_read" => {
                let Parameters(params) = parse_params::<TerminalReadParams>(args)?;
                Ok(text_tool_result(
                    self.terminal_read_tool(params, caller, &actor, fs_scope)
                        .await,
                ))
            }
            "terminal_write" => {
                let Parameters(params) = parse_params::<TerminalWriteParams>(args)?;
                Ok(text_tool_result(
                    self.terminal_write_tool(params, caller, &actor, fs_scope)
                        .await,
                ))
            }
            "terminal_resize" => {
                let Parameters(params) = parse_params::<TerminalResizeParams>(args)?;
                Ok(text_tool_result(
                    self.terminal_resize_tool(params, caller, &actor, fs_scope)
                        .await,
                ))
            }
            "terminal_close" => {
                let Parameters(params) = parse_params::<TerminalCloseParams>(args)?;
                Ok(text_tool_result(
                    self.terminal_close_tool(params, caller, &actor).await,
                ))
            }
            "list_displays" => Ok(text_tool_result(self.list_displays().await)),
            "list_macos_windows" => {
                let Parameters(p) = parse_params::<ListMacosWindowsParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::List { pid: p.pid },
                        caller,
                    )
                    .await,
                ))
            }
            "bind_macos_window" => {
                let Parameters(p) = parse_params::<BindMacosWindowParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::Bind {
                            selector: p.display_target,
                            identity: p.identity,
                            candidate: p.candidate,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "place_macos_window" => {
                let Parameters(p) = parse_params::<PlaceMacosWindowParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::Place {
                            binding: p.binding,
                            bounds: p.bounds,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "read_macos_window_elements" => {
                let Parameters(p) = parse_params::<ReadMacosWindowElementsParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::ReadElements { binding: p.binding },
                        caller,
                    )
                    .await,
                ))
            }
            "read_macos_window_keyboard_target" => {
                let Parameters(p) = parse_params::<ReadMacosWindowKeyboardTargetParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::ReadKeyboardTarget {
                            binding: p.binding,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "act_macos_window_element" => {
                let Parameters(p) = parse_params::<ActMacosWindowElementParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::ActElement {
                            binding: p.binding,
                            element: p.element,
                            action: p.action,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "prepare_macos_window_click" => {
                let Parameters(p) = parse_params::<PrepareMacosWindowClickParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::PrepareClick {
                            binding: p.binding,
                            point: p.point,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "click_macos_window" => {
                let Parameters(p) = parse_params::<ClickMacosWindowParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::Click {
                            binding: p.binding,
                            token: p.token,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "prepare_macos_window_arrowleft" => {
                let Parameters(p) = parse_params::<PrepareMacosWindowArrowleftParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::PrepareArrowLeft { binding: p.binding },
                        caller,
                    )
                    .await,
                ))
            }
            "press_macos_window_arrowleft" => {
                let Parameters(p) = parse_params::<PressMacosWindowArrowleftParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::PressArrowLeft {
                            binding: p.binding,
                            token: p.token,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "prepare_macos_window_arrowright" => {
                let Parameters(p) = parse_params::<PrepareMacosWindowArrowrightParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::PrepareArrow { binding: p.binding },
                        caller,
                    )
                    .await,
                ))
            }
            "press_macos_window_arrowright" => {
                let Parameters(p) = parse_params::<PressMacosWindowArrowrightParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::PressArrow {
                            binding: p.binding,
                            token: p.token,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "prepare_macos_window_scroll" => {
                let Parameters(p) = parse_params::<PrepareMacosWindowScrollParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::PrepareScroll {
                            binding: p.binding,
                            point: p.point,
                            delta_y: p.delta_y,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "scroll_macos_window" => {
                let Parameters(p) = parse_params::<ScrollMacosWindowParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::Scroll {
                            binding: p.binding,
                            token: p.token,
                        },
                        caller,
                    )
                    .await,
                ))
            }
            "unbind_macos_window" => {
                let Parameters(p) = parse_params::<UnbindMacosWindowParams>(args)?;
                Ok(text_tool_result(
                    self.macos_window_as_caller(
                        crate::macos_monitor::WindowAction::Unbind { binding: p.binding },
                        caller,
                    )
                    .await,
                ))
            }
            "list_macos_monitors" => Ok(text_tool_result(
                self.list_macos_monitors_as_caller(caller).await,
            )),
            "create_virtual_display" => {
                let Parameters(params) = parse_params::<CreateVirtualDisplayParams>(args)?;
                if cfg!(target_os = "macos") {
                    return Ok(text_tool_result(
                        self.create_macos_monitor(params, caller).await,
                    ));
                }
                Ok(text_tool_result(
                    self.create_virtual_display(Parameters(params)).await,
                ))
            }
            "destroy_virtual_display" => {
                let Parameters(params) = parse_params::<DestroyVirtualDisplayParams>(args)?;
                if cfg!(target_os = "macos") {
                    return Ok(text_tool_result(
                        self.destroy_macos_monitor(params, caller).await,
                    ));
                }
                Ok(text_tool_result(
                    self.destroy_virtual_display(Parameters(params)).await,
                ))
            }
            "take_display" => {
                let params = parse_params::<TakeDisplayParams>(args)?;
                Ok(text_tool_result(self.take_display(params).await))
            }
            "release_display" => {
                let params = parse_params::<ReleaseDisplayParams>(args)?;
                Ok(text_tool_result(self.release_display(params).await))
            }
            "grant_user_display" => {
                let Parameters(params) = parse_params::<GrantUserDisplayParams>(args)?;
                Ok(text_tool_result(
                    self.grant_user_display_as_caller(params, caller).await,
                ))
            }
            "revoke_user_display" => {
                let params = parse_params::<RevokeUserDisplayParams>(args)?;
                Ok(text_tool_result(self.revoke_user_display(params).await))
            }
            "request_user_display" => {
                // The doorbell: callable by Scoped callers by design — the
                // tool only asks; the user's dashboard click is what mints
                // the grant (control plane ResolveDisplayRequest arm).
                let Parameters(params) = parse_params::<RequestUserDisplayParams>(
                    with_default_mcp_session_id(args, session_id),
                )?;
                Ok(text_tool_result(
                    self.request_user_display_for_session(params, session_id)
                        .await,
                ))
            }
            "show_shared_view" => {
                let Parameters(params) = parse_params::<ShowSharedViewParams>(args)?;
                Ok(text_tool_result(
                    self.show_shared_view_for_session(params, session_id, caller)
                        .await,
                ))
            }
            "hide_shared_view" => {
                let Parameters(params) = parse_params::<HideSharedViewParams>(args)?;
                Ok(text_tool_result(
                    self.hide_shared_view_for_session(params, session_id).await,
                ))
            }
            "clear_shared_view_focus" => {
                let Parameters(params) = parse_params::<ClearSharedViewFocusParams>(args)?;
                Ok(text_tool_result(
                    self.clear_shared_view_focus_for_session(params, session_id)
                        .await,
                ))
            }
            "focus_shared_view" => {
                let Parameters(params) = parse_params::<FocusSharedViewParams>(args)?;
                Ok(text_tool_result(
                    self.focus_shared_view_for_session(params, session_id, caller)
                        .await,
                ))
            }
            "request_shared_view_input" => {
                let Parameters(params) = parse_params::<RequestSharedViewInputParams>(args)?;
                Ok(text_tool_result(
                    self.request_shared_view_input_for_session(params, session_id, caller)
                        .await,
                ))
            }
            "capture_shared_view_frame" => {
                let Parameters(params) = parse_params::<CaptureSharedViewFrameParams>(args)?;
                self.capture_shared_view_frame_for_session(
                    params,
                    session_id,
                    managed_context_override == Some(true),
                    caller,
                )
                .await
                .map_err(|e| e.to_string())
            }
            "take_screenshot" => {
                let params = parse_params::<TakeScreenshotParams>(args)?;
                self.take_screenshot_with_output(
                    params,
                    managed_context_override == Some(true),
                    caller,
                )
                .await
                .map_err(|e| e.to_string())
            }
            "read_screen" => {
                let params = parse_params::<ReadScreenParams>(args)?;
                self.read_screen_as_caller(params, caller)
                    .await
                    .map_err(|e| e.to_string())
            }
            "display_readiness" => {
                let params = parse_params::<DisplayReadinessParams>(args)?;
                self.display_readiness_as_caller(params, caller)
                    .await
                    .map_err(|e| e.to_string())
            }
            "execute_cu_actions" => {
                let params = parse_params::<ExecuteCuActionsParams>(args)?;
                self.execute_cu_actions_with_output(
                    params,
                    managed_context_override == Some(true),
                    caller,
                )
                .await
                .map_err(|e| e.to_string())
            }
            "list_frames" => {
                let params = parse_params::<ListFramesParams>(args)?;
                Ok(text_tool_result(self.list_frames(params).await))
            }
            "read_frame" => {
                let params = parse_params::<ReadFrameParams>(args)?;
                Ok(text_tool_result(self.read_frame(params).await))
            }
            "spawn_live_audio" => {
                let Parameters(params) = parse_params::<SpawnLiveAudioParams>(args)?;
                Ok(text_tool_result(
                    self.spawn_live_audio_for_session(params, session_id).await,
                ))
            }
            "list_peers" => Ok(text_tool_result(self.list_peers().await)),
            "peer_send_message" => {
                let params = parse_params::<PeerSendMessageParams>(args)?;
                Ok(text_tool_result(self.peer_send_message(params).await))
            }
            "peer_delegate_task" => {
                let params = parse_params::<PeerDelegateTaskParams>(args)?;
                Ok(text_tool_result(self.peer_delegate_task(params).await))
            }
            "peer_list_displays" => {
                let params = parse_params::<PeerListDisplaysParams>(args)?;
                Ok(text_tool_result(self.peer_list_displays(params).await))
            }
            "peer_take_screenshot" => {
                let params = parse_params::<PeerTakeScreenshotParams>(args)?;
                self.peer_take_screenshot(params)
                    .await
                    .map_err(|e| e.to_string())
            }
            "peer_execute_cu_actions" => {
                let params = parse_params::<PeerExecuteCuActionsParams>(args)?;
                self.peer_execute_cu_actions(params)
                    .await
                    .map_err(|e| e.to_string())
            }
            _ => Err(format!("Unknown tool: {}", name)),
        }
    }
}

/// Outcome of an MCP-surface state action.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ActionOutcome {
    /// Action was accepted and applied.
    Ok,
    /// Action was not applicable (e.g. no pending approval when approving).
    NoOp { reason: String },
    /// Action was refused for this caller (containment, not applicability).
    Denied { reason: String },
}

/// How much daemon-global authority the caller of an approval/settings MCP
/// tool carries. Owner surfaces, the stdio transport (the owner's own
/// client config), and non-agent principals keep the full historical
/// behavior; a supervised agent session — bound by MCP token possession —
/// is contained even though its transport-default principal is
/// root-compatible for IAM: it may not rewrite the daemon-global shared
/// autonomy (`set_autonomy`, `approve_all`) or resolve any approval,
/// including one raised by its own session. The same idea as
/// `grant_user_display`'s owner-surface gate, keyed on actor provenance
/// instead of trust posture so deliberately granted scoped humans and
/// federated peers are not caught by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpToolScope<'a> {
    /// Full historical behavior.
    Unrestricted,
    /// A supervised agent session; `session_id` is the id the gate bound
    /// by token possession (None fails closed).
    AgentSession { session_id: Option<&'a str> },
}

impl<'a> McpToolScope<'a> {
    /// Derive the scope from the actor a gate bound. Agent-session
    /// provenance (session-scoped token, or the shared process token
    /// naming a session, or an `agent_session` IAM binding) is contained;
    /// every other actor class keeps the historical behavior.
    pub(crate) fn from_actor(actor: &'a crate::access::actor::ActorBinding) -> Self {
        if actor.kind == crate::access::actor::ActorKind::AgentSession {
            McpToolScope::AgentSession {
                session_id: actor.session_id.as_deref(),
            }
        } else {
            McpToolScope::Unrestricted
        }
    }
}

/// Send `response` to the registry waiter registered under `id`.
///
/// `true` means the exact responder existed and was consumed. Callers must
/// not retire frontend state merely because some other approval is pending.
fn resolve_approval(registry: &ApprovalRegistry, id: u64, response: ApprovalResponse) -> bool {
    if let Ok(mut reg) = registry.lock() {
        if let Some(responder) = reg.remove(&id) {
            let _ = responder.send(response);
            return true;
        }
    }
    false
}

/// Approval decisions are owner acts. A supervised agent may raise a prompt,
/// but possession of its session-scoped MCP token must never let it answer
/// that prompt itself (including always-ask live-audio consent).
fn scope_denies_approval_resolution(scope: McpToolScope<'_>) -> Option<String> {
    let McpToolScope::AgentSession { .. } = scope else {
        return None;
    };
    Some(
        "approval decisions require an owner surface. A supervised agent session cannot resolve \
         approval prompts, including prompts raised by itself; ask the user to decide from the \
         dashboard or `intendant ctl`."
            .to_string(),
    )
}

/// Denial when `scope` may not drive daemon lifecycle (`quit`, scheduling
/// or cancelling controller restarts): a supervised agent session must not
/// stop or bounce the daemon that supervises it — the same H5 class as
/// `set_autonomy`/`approve_all`. `controller_turn_complete` (the session's
/// own completion signal inside an owner-scheduled restart) and the
/// controller-loop halt tools (the autonomous loop's self-stop verbs) stay
/// open.
fn scope_denies_daemon_lifecycle(scope: McpToolScope<'_>, tool: &str) -> Option<String> {
    if matches!(scope, McpToolScope::AgentSession { .. }) {
        Some(format!(
            "{tool} stops or restarts the daemon that supervises you (and every other \
             session it runs) and is not available to supervised agent sessions; ask the \
             user (ask_user) if you believe the daemon should stop or restart."
        ))
    } else {
        None
    }
}

/// Resolve exactly `requested_id` with `response` — the single handler
/// behind the approve/deny/skip/approve_all tools and their `ControlMsg`
/// twins. Phase transition and log line derive from the response kind.
/// Supervised agent sessions are refused outright: approval is an owner act.
/// The exact-id lookup, responder removal, and pending-state removal share
/// one `&mut state`, so another prompt cannot be substituted between them.
fn resolve_pending_approval(
    state: &mut McpAppState,
    requested_id: u64,
    response: ApprovalResponse,
    scope: McpToolScope<'_>,
) -> ActionOutcome {
    if let Some(reason) = scope_denies_approval_resolution(scope) {
        return ActionOutcome::Denied { reason };
    }
    let Some(pending) = state.pending_approvals.get(&requested_id) else {
        return ActionOutcome::NoOp {
            reason: format!("No pending approval with id {requested_id}"),
        };
    };
    debug_assert_eq!(pending.id, requested_id);
    if !resolve_approval(&state.approval_registry, requested_id, response.clone()) {
        return ActionOutcome::NoOp {
            reason: format!("Approval {requested_id} no longer has a pending responder"),
        };
    }
    state.pending_approvals.remove(&requested_id);
    let (resolved_phase, log) = match &response {
        ApprovalResponse::Approve => (Phase::RunningAgent, "Approved by MCP agent"),
        ApprovalResponse::Skip => (Phase::RunningAgent, "Skipped by MCP agent"),
        ApprovalResponse::Deny => (Phase::Done, "Denied by MCP agent"),
        ApprovalResponse::ApproveAll => (
            Phase::RunningAgent,
            "Approved all (autonomy → Full) by MCP agent",
        ),
        ApprovalResponse::Answer { .. } => (Phase::RunningAgent, "Question answered by MCP agent"),
    };
    let phase = if state.pending_approvals.is_empty() {
        resolved_phase
    } else {
        Phase::WaitingApproval
    };
    state.set_phase(phase);
    state.push_log(LogLevel::Info, log.to_string());
    ActionOutcome::Ok
}

impl IntendantServer {
    /// Resolve an approval in standalone stdio mode, or dispatch the same
    /// session-targeted control command used by the dashboard when this is
    /// the HTTP/ctl facade. The HTTP state mirrors prompts but deliberately
    /// owns no responder registry of its own.
    async fn resolve_or_route_pending_approval(
        &self,
        requested_id: u64,
        response: ApprovalResponse,
        scope: McpToolScope<'_>,
    ) -> ActionOutcome {
        if !self.http_control_plane_facade {
            let mut state = self.state.write().await;
            return resolve_pending_approval(&mut state, requested_id, response, scope);
        }
        if let Some(reason) = scope_denies_approval_resolution(scope) {
            return ActionOutcome::Denied { reason };
        }
        let session_id = {
            let state = self.state.read().await;
            let Some(pending) = state.pending_approvals.get(&requested_id) else {
                return ActionOutcome::NoOp {
                    reason: format!("No pending approval with id {requested_id}"),
                };
            };
            debug_assert_eq!(pending.id, requested_id);
            pending.session_id.clone()
        };
        let control = match response {
            ApprovalResponse::Approve => ControlMsg::Approve {
                session_id,
                id: requested_id,
            },
            ApprovalResponse::Deny => ControlMsg::Deny {
                session_id,
                id: requested_id,
            },
            ApprovalResponse::Skip => ControlMsg::Skip {
                session_id,
                id: requested_id,
            },
            ApprovalResponse::ApproveAll => ControlMsg::ApproveAll {
                session_id,
                id: requested_id,
            },
            ApprovalResponse::Answer { .. } => {
                return ActionOutcome::Denied {
                    reason: "structured answers must use answer_question".to_string(),
                };
            }
        };
        self.bus.send(AppEvent::ControlCommand(control));
        ActionOutcome::Ok
    }
}

/// Deliver an askHuman reply by writing the session-scoped response file the
/// agent loop polls.
fn respond_to_human_question(state: &mut McpAppState, text: &str) -> ActionOutcome {
    if state.human_question.is_none() {
        return ActionOutcome::NoOp {
            reason: "No pending human question".to_string(),
        };
    }
    if crate::agent_runner::write_human_response(&state.log_dir, text).is_ok() {
        state.human_question = None;
        state.set_phase(Phase::RunningAgent);
        state.push_log(LogLevel::Info, format!("Human response (MCP): {}", text));
        ActionOutcome::Ok
    } else {
        ActionOutcome::NoOp {
            reason: "Failed to write response file".to_string(),
        }
    }
}

fn apply_verbosity(state: &mut McpAppState, level: Verbosity) -> ActionOutcome {
    state.verbosity = level;
    state.push_log(
        LogLevel::Info,
        format!("Verbosity set to {} by MCP agent", verbosity_to_str(level)),
    );
    ActionOutcome::Ok
}

fn request_quit(state: &mut McpAppState) -> ActionOutcome {
    state.should_quit = true;
    state.push_log(LogLevel::Info, "Quit requested by MCP agent".to_string());
    ActionOutcome::Ok
}

// ---------------------------------------------------------------------------
// Tool implementations
// ---------------------------------------------------------------------------

fn text_tool_result(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![Content::text(text.into())])
}

fn text_tool_error(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![Content::text(text.into())])
}

fn image_tool_result(text: impl Into<String>, base64_png: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![
        Content::text(text.into()),
        Content::image(base64_png.into(), "image/png"),
    ])
}

/// Error twin of [`image_tool_result`]: marks the tool call failed while still
/// attaching the screenshot, so harnesses gating on `is_error` see the failure
/// and the model keeps the visual evidence for diagnosis.
fn image_tool_error(text: impl Into<String>, base64_png: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![
        Content::text(text.into()),
        Content::image(base64_png.into(), "image/png"),
    ])
}

fn compact_image_metadata(mut metadata: serde_json::Value, mime_type: &str) -> String {
    if let serde_json::Value::Object(map) = &mut metadata {
        map.entry("mime_type".to_string())
            .or_insert_with(|| serde_json::Value::String(mime_type.to_string()));
        map.entry("image_content".to_string()).or_insert_with(|| {
            serde_json::Value::String("omitted_for_managed_codex_text_history".to_string())
        });
        if let Some(path) = map.get("screenshot_path").cloned() {
            map.entry("artifact_path".to_string()).or_insert(path);
        }
    }
    metadata.to_string()
}

fn compact_image_tool_result(metadata: serde_json::Value, mime_type: &str) -> CallToolResult {
    text_tool_result(compact_image_metadata(metadata, mime_type))
}

/// Error twin of [`compact_image_tool_result`].
fn compact_image_tool_error(metadata: serde_json::Value, mime_type: &str) -> CallToolResult {
    text_tool_error(compact_image_metadata(metadata, mime_type))
}

fn clamp_shared_view_unit(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn normalize_shared_view_region(region: SharedViewRegionParams) -> crate::types::SharedViewRegion {
    normalize_shared_view_region_xywh(region.x, region.y, region.width, region.height)
}

/// Clamp a raw x/y/width/height quadruple into a valid normalized region.
/// Shared with the native `shared_view` tool handler.
pub(crate) fn normalize_shared_view_region_xywh(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> crate::types::SharedViewRegion {
    let x = clamp_shared_view_unit(x);
    let y = clamp_shared_view_unit(y);
    let width = clamp_shared_view_unit(width).min(1.0 - x);
    let height = clamp_shared_view_unit(height).min(1.0 - y);
    crate::types::SharedViewRegion {
        x,
        y,
        width,
        height,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserSessionDisplayActivationRequest {
    NotApplicable,
    AlreadyActive,
    NeedsGrant,
    Pending,
    Requested,
}

/// How long a user-display activation may sit "pending" before a new CU call
/// is allowed to re-request it. Must cover the full Wayland portal approval
/// window (`WAYLAND_PORTAL_APPROVAL_TIMEOUT_SECS` = 300s in main.rs) plus
/// margin: a shorter TTL let CU calls re-emit `UserDisplayGranted` while the
/// user was still looking at the (up to 300s) portal dialog, queueing a
/// duplicate dialog behind the first. Every real terminal path clears the
/// marker via events (`DisplayReady` / `DisplayCaptureLost`), so the TTL is
/// only a backstop against a lost event.
const WAYLAND_USER_DISPLAY_ACTIVATION_PENDING_STALE_AFTER: std::time::Duration =
    std::time::Duration::from_secs(330);

fn display_id_for_cu_target(target: crate::computer_use::DisplayTarget) -> u32 {
    match target {
        crate::computer_use::DisplayTarget::UserSession => 0,
        crate::computer_use::DisplayTarget::Virtual { id } => id,
    }
}

async fn active_display_session_resolution(
    state: &SharedMcpState,
    display_id: u32,
) -> Option<(u32, u32)> {
    let registry = state.read().await.session_registry.clone()?;
    let session = registry.read().await.get(display_id)?;
    Some(session.resolution())
}

/// Attach the user-session OS readiness gap to a user-display result when
/// any OS layer is not ready (CU-02): Intendant authority (`already_granted`
/// / an approved click) is only one layer — TCC permissions, portal
/// sessions, and display presence can still block actual CU, and the
/// operator must see that in the same answer. No-op when everything is
/// ready. Probes live state; never cached.
async fn attach_os_readiness_gap(
    result: &mut serde_json::Value,
    session_registry: &Option<crate::display::SharedSessionRegistry>,
) {
    let readiness = crate::cu_readiness::probe_user_session_os_readiness(session_registry).await;
    if readiness.ready {
        return;
    }
    result["os_readiness"] = readiness.gap_json();
    result["readiness_note"] = serde_json::json!(
        "the display grant is Intendant authority only — OS layers listed in \
         os_readiness are still blocking; fix them (see each layer's fix) or CU \
         calls will fail. Check again with display_readiness \
         (or `intendant ctl display status`)."
    );
}

async fn clear_wayland_user_session_activation_pending_after_capture(
    state: &SharedMcpState,
    target: crate::computer_use::DisplayTarget,
    backend: crate::computer_use::DisplayBackend,
) {
    if backend == crate::computer_use::DisplayBackend::Wayland
        && target == crate::computer_use::DisplayTarget::UserSession
    {
        state
            .write()
            .await
            .note_display_capture_ready(display_id_for_cu_target(target));
    }
}

fn user_display_grant_result_message(
    display_id: u32,
    active_resolution: Option<(u32, u32)>,
) -> String {
    if let Some((width, height)) = active_resolution {
        return format!(
            "User display capture already active (display_id: {display_id}, {width}x{height})"
        );
    }
    if crate::computer_use::DisplayBackend::detect() == crate::computer_use::DisplayBackend::Wayland
    {
        format!(
            "User display access requested (display_id: {display_id}); waiting for GNOME portal approval with Allow Remote Interaction enabled"
        )
    } else {
        format!(
            "User display access grant recorded (display_id: {display_id}); capture is ready after DisplayReady"
        )
    }
}

impl UserSessionDisplayActivationRequest {
    fn hint(self) -> Option<&'static str> {
        match self {
            UserSessionDisplayActivationRequest::NeedsGrant => Some(
                "User display access is not granted. Call grant_user_display (or `intendant ctl display grant-user`) first, then approve the GNOME portal with Allow Remote Interaction enabled.",
            ),
            UserSessionDisplayActivationRequest::Pending => Some(
                "Wayland user-session display activation is already pending. Approve the GNOME portal with Allow Remote Interaction enabled, then retry the screenshot or Computer Use action.",
            ),
            UserSessionDisplayActivationRequest::Requested => Some(
                "Requested a fresh Wayland user-session display activation. Approve the GNOME portal with Allow Remote Interaction enabled, then retry the screenshot or Computer Use action.",
            ),
            UserSessionDisplayActivationRequest::NotApplicable
            | UserSessionDisplayActivationRequest::AlreadyActive => None,
        }
    }
}

/// Canonical dashboard wire representation for an already-resolved display
/// target. Shared-view callers that omit their target must resolve it before
/// emitting an event: otherwise the browser has to guess among its streamed
/// displays, and `capture` can show one display while screenshotting another.
pub(crate) fn concrete_shared_view_target(
    target: crate::computer_use::DisplayTarget,
) -> (String, u32) {
    match target {
        crate::computer_use::DisplayTarget::UserSession => ("user_session".to_string(), 0),
        crate::computer_use::DisplayTarget::Virtual { id } => (format!(":{id}"), id),
    }
}

/// Resolve the two public shared-view target aliases into one canonical
/// target/id pair. `display_id` is documented as the preferred field, so it
/// wins when both are supplied; deriving both outputs from that one choice
/// prevents dashboard activation and screenshot capture from diverging.
pub(crate) fn resolve_concrete_shared_view_target(
    display_target: Option<String>,
    display_id: Option<u32>,
) -> Result<Option<(String, u32)>, String> {
    crate::macos_monitor::reject_unsupported(display_target.as_deref(), display_id)?;
    if let Some(id) = display_id {
        let target = if id == 0 {
            crate::computer_use::DisplayTarget::UserSession
        } else {
            crate::computer_use::DisplayTarget::Virtual { id }
        };
        return Ok(Some(concrete_shared_view_target(target)));
    }

    let Some(target) = display_target
        .map(|target| target.trim().to_string())
        .filter(|target| !target.is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(concrete_shared_view_target(resolve_display_target(
        &target,
    )?)))
}

pub(crate) fn shared_view_target_label(
    display_id: Option<u32>,
    display_target: Option<&str>,
) -> String {
    if let Some(id) = display_id {
        return if id == 0 {
            "primary display".to_string()
        } else {
            format!("display {}", id)
        };
    }
    let Some(target) = display_target
        .map(str::trim)
        .filter(|target| !target.is_empty())
    else {
        return "default display".to_string();
    };
    if target.eq_ignore_ascii_case("user_session")
        || target.eq_ignore_ascii_case("user")
        || target.eq_ignore_ascii_case("primary")
    {
        return "primary display".to_string();
    }
    let parsed = target
        .strip_prefix(':')
        .or_else(|| target.strip_prefix("display_"))
        .unwrap_or(target)
        .parse::<u32>()
        .ok();
    match parsed {
        Some(0) => "primary display".to_string(),
        Some(id) => format!("display {}", id),
        None => target.to_string(),
    }
}

fn shared_view_user_display_id(
    display_target: Option<&str>,
    display_id: Option<u32>,
) -> Option<u32> {
    if let Some(display_id) = display_id {
        return Some(display_id);
    }
    let Some(target) = display_target
        .map(str::trim)
        .filter(|target| !target.is_empty())
    else {
        // Omission means availability-aware auto-detection, never an
        // implicit user-session request. Shared-view entry points resolve
        // it before reaching this activation helper.
        return None;
    };
    if target.eq_ignore_ascii_case("user_session")
        || target.eq_ignore_ascii_case("user")
        || target.eq_ignore_ascii_case("primary")
        || target == ":0"
        || target == "0"
        || target.eq_ignore_ascii_case("display_0")
    {
        return Some(0);
    }
    None
}

#[tool_router]
impl IntendantServer {
    #[tool(
        description = "Send one browser-page text insertion, paired navigation key, or select-all edit to an exact managed macOS virtual-display workspace. Requires owner authority and display view/input permissions. No OS keyboard posting, activation, clipboard access, arbitrary CDP, held keys, or automatic replay. request_id is a single-use UUID; insertion is not physical typing and acknowledgements do not prove page effects."
    )]
    pub(crate) async fn execute_browser_workspace_keyboard(
        &self,
        Parameters(params): Parameters<crate::browser_workspace::managed_keyboard::Request>,
    ) -> String {
        let authority = self
            .macos_monitor_authority(ToolCallerTrust::OwnerSurface)
            .await;
        serde_json::to_string(
            &crate::browser_workspace::managed_keyboard::execute(params, &self.bus, authority)
                .await,
        )
        .unwrap_or_default()
    }

    #[tool(
        description = "List candidate tokens and macOS AX/CG window identities for one explicit PID, including process start generation. Owner-only DisplayView read; requires an existing monitor helper and existing Accessibility/Screen Recording permissions. One retained inventory of at most 16 windows; any helper listing refresh, including failure, invalidates unbound tokens across callers. No activation or input.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn list_macos_windows(
        &self,
        Parameters(p): Parameters<ListMacosWindowsParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::List { pid: p.pid },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Bind a listed opaque candidate token plus its full macOS window identity to an exact existing daemon-owned monitor selector. Owner-only DisplayInput; scoped user-display grants cannot authorize this. Consumes the selected candidate and retains its exact listed AX object, at most 16 bindings. No movement until explicit place_macos_window; retain binding for unbind."
    )]
    pub(crate) async fn bind_macos_window(
        &self,
        Parameters(p): Parameters<BindMacosWindowParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::Bind {
                selector: p.display_target,
                identity: p.identity,
                candidate: p.candidate,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Place an explicitly bound macOS window at monitor-local logical bounds entirely inside its owned monitor. Owner-only DisplayInput. Rechecks identity, monitor geometry and focus around AX position/size writes; success requires AX/CG readback within one point. Partial application is reported without rollback, retries or focus restoration. No activation, raise, unminimize, input or clipboard APIs."
    )]
    pub(crate) async fn place_macos_window(
        &self,
        Parameters(p): Parameters<PlaceMacosWindowParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::Place {
                binding: p.binding,
                bounds: p.bounds,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Inspect at most 16 actionable controls only within an exact retained macOS bound window wholly on its unchanged owned nonprimary monitor. DisplayView plus OwnerSurface required; no helper startup, document text or values. Roles, short labels, bounds, supported operations and opaque one-use tokens only. Each helper refresh/failure replaces the inventory across all bindings. Secure subtrees omitted; missing required attributes or traversal/wire overflow refuse.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn read_macos_window_elements(
        &self,
        Parameters(p): Parameters<ReadMacosWindowElementsParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::ReadElements { binding: p.binding },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Read the actual application-local focused AX receiver only within an exact retained macOS bound window. DisplayView plus OwnerSurface required. The bounded report contains only native role, receiver bounds, enabled state and keyboard_dispatch_supported:false. It never posts keys, activates, clicks, restores focus, changes privilege, exposes labels/values/document text/native pointers, or returns a receiver/token. It requires unchanged exact process/window/monitor geometry, retained ancestry and human global focus before/after; protected, foreign, replaced, detached, oversized or contradictory observations refuse. This snapshot is not proof of keyboard delivery or durable receiver identity.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn read_macos_window_keyboard_target(
        &self,
        Parameters(p): Parameters<ReadMacosWindowKeyboardTargetParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::ReadKeyboardTarget { binding: p.binding },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "One-shot semantic action on an opaque retained macOS element token AND its exact window binding. DisplayInput plus OwnerSurface always. Tagged action type press or set_value with text <=1024 UTF-8 bytes. Only enabled AXPress buttons/checkboxes/radios or nonsecure editable AXValue text fields/areas. Consumes inventory before native validation. Press reports dispatched/effect-unverified; text requires exact bounded readback without exposing contents. Rechecks identity, ancestry, geometry, existing permissions and focus. No global input, activation, clipboard, retries, rollback or focus restoration. Shared WindowServer is not an isolated seat."
    )]
    pub(crate) async fn act_macos_window_element(
        &self,
        Parameters(p): Parameters<ActMacosWindowElementParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::ActElement {
                binding: p.binding,
                element: p.element,
                action: p.action,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Prepare one left click in window-local top-left logical points on an exact retained window wholly inside its unchanged owned monitor. Owner-only DisplayView. No input is posted. Returns a one-use 10-second token binding point, window geometry and observed focus; refresh or intervening window/control operations invalidate it. This is positional input, not document identity or an isolated seat.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn prepare_macos_window_click(
        &self,
        Parameters(p): Parameters<PrepareMacosWindowClickParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::PrepareClick {
                binding: p.binding,
                point: p.point,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Consume one opaque pointer preparation token and its exact macOS window binding to post one paired left click. Owner-only DisplayInput; fresh identity, geometry, existing permissions and focus checks. No raw PID/display/coordinates at dispatch, global input, activation, keyboard, clipboard, retry or rollback. Dispatched means two posting attempts, not confirmed delivery or effect; lost replies are uncertain and must not be replayed. Shared WindowServer is not an isolated seat."
    )]
    pub(crate) async fn click_macos_window(
        &self,
        Parameters(p): Parameters<ClickMacosWindowParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::Click {
                binding: p.binding,
                token: p.token,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Prepare one bounded vertical scroll at a window-local top-left logical point on an exact retained window wholly inside its unchanged owned monitor. Owner-only DisplayView. delta_y is a signed integer in logical pixel scroll request units, positive down, nonzero abs <=600. No input posted. One-use 10-second token freezes kind, delta, geometry and exact observed focus. Refresh/semantic operations invalidate it. Native constructor is provisional pending independent acceptance.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn prepare_macos_window_scroll(
        &self,
        Parameters(p): Parameters<PrepareMacosWindowScrollParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::PrepareScroll {
                binding: p.binding,
                point: p.point,
                delta_y: p.delta_y,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Consume an exact bound-window scroll preparation once. Owner-only DisplayInput; rechecks retained process/window/monitor, geometry, permissions and exact focus. Cross-kind tokens are consumed/refused. Posts one addressed vertical pixel wheel event; dispatched means one posting attempt, effect_verified is always false. No horizontal input, momentum, keyboard, drag, activation, global posting, corrective input or automatic retry. Lost replies are uncertain; native acceptance remains unverified."
    )]
    pub(crate) async fn scroll_macos_window(
        &self,
        Parameters(p): Parameters<ScrollMacosWindowParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::Scroll {
                binding: p.binding,
                token: p.token,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Owner-only DisplayView. Prepare one unmodified ArrowLeft for the exact enabled nonprotected text receiver in an owned-monitor window. Retains receiver/ancestry, process/window/monitor, geometry and human-focus witness for ten seconds. No keys, clicks or activation. Replaces other input preparations.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn prepare_macos_window_arrowleft(
        &self,
        Parameters(p): Parameters<PrepareMacosWindowArrowleftParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::PrepareArrowLeft { binding: p.binding },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Owner-only DisplayView. Prepare one unmodified ArrowRight for the exact enabled nonprotected text receiver in an owned-monitor window. Retains receiver/ancestry, process/window/monitor, geometry and human-focus witness for ten seconds. No keys, clicks or activation. Replaces other input preparations.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn prepare_macos_window_arrowright(
        &self,
        Parameters(p): Parameters<PrepareMacosWindowArrowrightParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::PrepareArrow { binding: p.binding },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Owner-only DisplayInput. Consume one exact ArrowLeft preparation; recheck receiver, original ancestry, protected state, geometry, identity, permissions and human focus. Only AXTextField/AXTextArea; no text/chords, hidden click, activation or global fallback. Two adjacent posting attempts never prove application effects. Partial/lost replies must not be retried."
    )]
    pub(crate) async fn press_macos_window_arrowleft(
        &self,
        Parameters(p): Parameters<PressMacosWindowArrowleftParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::PressArrowLeft {
                binding: p.binding,
                token: p.token,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Owner-only DisplayInput. Consume one exact ArrowRight preparation; recheck receiver, original ancestry, protected state, geometry, identity, permissions and human focus. Only AXTextField/AXTextArea; no text/chords, hidden click, activation or global fallback. Two adjacent posting attempts never prove application effects. Partial/lost replies must not be retried."
    )]
    pub(crate) async fn press_macos_window_arrowright(
        &self,
        Parameters(p): Parameters<PressMacosWindowArrowrightParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::PressArrow {
                binding: p.binding,
                token: p.token,
            },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }
    #[tool(
        description = "Release one exact macOS window binding. Owner-only DisplayInput. Drops retained AX references without moving or closing the application window. Monitor destruction and helper EOF also release bindings."
    )]
    pub(crate) async fn unbind_macos_window(
        &self,
        Parameters(p): Parameters<UnbindMacosWindowParams>,
    ) -> String {
        self.macos_window_as_caller(
            crate::macos_monitor::WindowAction::Unbind { binding: p.binding },
            ToolCallerTrust::OwnerSurface,
        )
        .await
    }

    #[tool(
        description = "Inspect committed macOS monitor generation handles for recovery and exact cleanup. Owner surfaces only, even with a scoped user-display grant. Never starts a helper or captures pixels; list_displays remains unchanged.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn list_macos_monitors(&self) -> String {
        // Only the generated stdio router uses this owner entry point. HTTP
        // dispatch above always passes the gate-resolved ToolCallerTrust.
        self.list_macos_monitors_as_caller(ToolCallerTrust::OwnerSurface)
            .await
    }

    #[tool(
        description = "Get current status: provider, model, turn, budget, phase, autonomy, verbosity, tokens, and any compact lineage/fission ledger derived from the session log. The fission_ledger section carries each fission branch's charter, live status, import/detach markers, and any canonical-continuation claim."
    )]
    async fn get_status(&self) -> String {
        self.get_status_for_session(None, None).await
    }

    async fn get_status_for_session(
        &self,
        session_id_override: Option<&str>,
        managed_context_override: Option<bool>,
    ) -> String {
        // Pre-warm the controller-loop raw sample OUTSIDE the state locks:
        // the collection spawns `ps` and scans the loop/wrapper stores, and
        // running it under the write lock below would head-of-line-block the
        // event-fold listener and every other MCP tool for its duration. The
        // promote/active/stale checks then consume the warmed cache entry
        // (one shared sample per call instead of two to three collections).
        let needs_collect = {
            let s = self.state.read().await;
            let has_target = session_id_override
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .is_some()
                || !s.session_id.is_empty();
            if has_target && s.controller_loop_status_override.is_none() {
                let loop_dir = mcp_state_controller_loop_dir(&s);
                let (hit, generation) = s.probe_controller_loop_raw_status(&loop_dir);
                hit.is_none()
                    .then(|| (loop_dir, mcp_state_session_logs_home(&s), generation))
            } else {
                None
            }
        };
        if let Some((loop_dir, wrapper_index_home, generation)) = needs_collect {
            let raw = collect_controller_loop_raw_status(&loop_dir, &wrapper_index_home);
            // Store at the pre-collection generation: if a lifecycle or
            // marker mutation invalidated the cache while we collected
            // unlocked, this pre-mutation sample is discarded rather than
            // reinstated.
            self.state
                .read()
                .await
                .store_controller_loop_raw_status_at(generation, raw);
        }
        {
            let mut s = self.state.write().await;
            if let Some(requested_session_id) = session_id_override
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                hydrate_requested_session_status_from_logs(
                    &self.home,
                    &mut s,
                    requested_session_id,
                );
            }
            let target_session_id = session_id_override
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| s.session_id.clone());
            if !target_session_id.is_empty() {
                mcp_state_promote_controller_loop_active_codex_for_session(
                    &mut s,
                    &target_session_id,
                );
                let mut target_phase = s
                    .session_status_for_id(&target_session_id)
                    .map(|status| status.phase.clone())
                    .or_else(|| (s.session_id == target_session_id).then(|| s.phase.clone()));
                if !target_phase
                    .as_ref()
                    .is_some_and(target_phase_is_active_turn)
                    && mcp_state_controller_loop_has_active_codex_for_session(
                        &s,
                        &target_session_id,
                    )
                {
                    s.note_session_phase(Some(&target_session_id), None, Phase::Thinking, None);
                    target_phase = Some(Phase::Thinking);
                }
                if target_phase.as_ref().is_some_and(|phase| {
                    mcp_state_codex_active_phase_has_stale_controller(
                        &mut s,
                        &target_session_id,
                        phase,
                    )
                }) {
                    s.note_session_phase(Some(&target_session_id), None, Phase::Done, None);
                }
            }
        }
        let s = self.state.read().await;
        let mut snap = s.status_snapshot();
        let log_dir = s.log_dir.clone();
        let session_id = session_id_override
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| s.session_id.clone());
        let session_status =
            session_id_override.and_then(|_| s.session_status_for_id(&session_id).cloned());
        let autonomy = s.autonomy.clone();
        // Fill autonomy from shared state
        drop(s);
        let autonomy_level = autonomy.read().await.level;
        snap.autonomy = autonomy_level.to_string().to_lowercase();
        if let Some(status) = session_status {
            snap.turn = status.turn;
            snap.round = status.round;
            snap.phase = phase_to_str(&status.phase).to_string();
            if !status.task.is_empty() {
                snap.task = status.task;
            }
        }
        let mut value = serde_json::to_value(&snap).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(obj) = value.as_object_mut() {
            let s = self.state.read().await;
            let usage = s.usage_snapshot_for(Some(&session_id));
            // Running-binary provenance (EV-02): the daemon's own embedded
            // version line, so `intendant ctl status` can pin the exact
            // revision serving this answer.
            obj.insert(
                "daemon_version".to_string(),
                serde_json::Value::String(crate::build_info::version_line("intendant")),
            );
            // The scheduler-lease view (Track HS): this daemon's boot id
            // and lease role, plus the on-disk sidecar naming whoever
            // holds — how `ctl status`/the dashboard see a handover.
            if let Some(handover) = &s.handover {
                obj.insert("scheduler_lease".to_string(), handover.status_json());
            }
            // The daemon-wide capacity view (memory-headroom stage +
            // admission census) — absent when [capacity] is disabled.
            if let Some(controller) = crate::capacity::published_capacity_controller() {
                obj.insert(
                    "capacity".to_string(),
                    serde_json::to_value(controller.view())
                        .unwrap_or_else(|_| serde_json::json!({})),
                );
            }
            obj.insert(
                "session_id".to_string(),
                serde_json::Value::String(session_id.clone()),
            );
            obj.insert(
                "provider".to_string(),
                serde_json::Value::String(usage.main.provider.clone()),
            );
            obj.insert(
                "model".to_string(),
                serde_json::Value::String(usage.main.model.clone()),
            );
            obj.insert(
                "session_tokens".to_string(),
                serde_json::Value::Number(usage.main.tokens_used.into()),
            );
            obj.insert(
                "budget_pct".to_string(),
                serde_json::Number::from_f64(usage.main.usage_pct)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "usage".to_string(),
                serde_json::to_value(usage).unwrap_or_else(|_| serde_json::json!({})),
            );
            obj.insert(
                "context_pressure".to_string(),
                s.context_pressure_snapshot_for(Some(&session_id), managed_context_override),
            );
        }
        // Supervised parents log under `~/.intendant/logs/<id>/`, which is not
        // necessarily this server's primary log dir, so merge the ledger reads
        // across every candidate dir the requested session is known by.
        //
        // On the blocking pool: candidate resolution can scan the session
        // store on an id miss, and the fission ledger document is a full
        // read + parse of a file observed at ~1 MB — get_status is the
        // model's habitual poll, and this ran inline on the async handler.
        // (The lineage read behind it is incrementally cached; the fission
        // document read is not yet.)
        let ledgers = {
            let home = self.home.clone();
            let ledger_log_dir = log_dir.clone();
            let ledger_session_id = session_id.clone();
            tokio::task::spawn_blocking(move || {
                let ledger_dirs =
                    status_ledger_candidate_dirs(&home, &ledger_log_dir, &ledger_session_id);
                (
                    merged_lineage_ledger_for_session(&ledger_dirs, &ledger_session_id),
                    merged_fission_ledger_document_for_session(&ledger_dirs, &ledger_session_id),
                )
            })
            .await
            .unwrap_or_else(|e| {
                // A JoinError here is a panic (or forced shutdown) inside
                // the merge — answer without ledgers, but never silently:
                // a status payload missing its ledgers looks identical to
                // "no fission activity" to the caller.
                eprintln!("[mcp] get_status ledger merge task failed: {e}");
                (None, None)
            })
        };
        if let Some(ledger) = ledgers.0 {
            if let Some(obj) = value.as_object_mut() {
                obj.insert(
                    "lineage_ledger".to_string(),
                    serde_json::to_value(ledger).unwrap_or_else(|_| serde_json::json!({})),
                );
            }
        }
        // Read the full ledger DOCUMENT (groups + ext) so detach/import
        // markers and branch charters are visible in the status payload; the
        // wire shape stays back-compatible because `ext` serializes only when
        // non-empty.
        if let Some(document) = ledgers.1 {
            if let Some(obj) = value.as_object_mut() {
                obj.insert(
                    "fission_ledger".to_string(),
                    serde_json::to_value(document).unwrap_or_else(|_| serde_json::json!({})),
                );
            }
        }
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string())
    }

    #[tool(
        description = "Get log entries. Supports cursor-based pagination via since_id and filtering by level."
    )]
    async fn get_logs(&self, Parameters(params): Parameters<GetLogsParams>) -> String {
        self.get_logs_for_session(params, None).await
    }

    async fn get_logs_for_session(
        &self,
        params: GetLogsParams,
        session_id: Option<&str>,
    ) -> String {
        let explicit_session_id = params
            .session_id
            .as_deref()
            .or(session_id)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let target_session_id = match explicit_session_id {
            Some(id) => Some(id),
            None => {
                let active = self.state.read().await.session_id.trim().to_string();
                (!active.is_empty()).then_some(active)
            }
        };
        if let Some(entries) = read_persisted_log_entries_for_session(
            &self.home,
            target_session_id.as_deref(),
            &params,
        ) {
            return serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_string());
        }

        let s = self.state.read().await;
        let limit = params.limit.unwrap_or(100);
        let entries: Vec<&LogEntrySnapshot> = s
            .log_entries
            .iter()
            .filter(|e| {
                if let Some(since) = params.since_id {
                    if e.id <= since {
                        return false;
                    }
                }
                if let Some(ref filter) = params.level_filter {
                    if e.level != *filter {
                        return false;
                    }
                }
                true
            })
            .take(limit)
            .collect();
        serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_string())
    }

    #[tool(
        description = "Get the current pending approval request, if any. Returns null if no approval is pending."
    )]
    async fn get_pending_approval(&self) -> String {
        self.get_pending_approval_scoped(McpToolScope::Unrestricted)
            .await
    }

    async fn get_pending_approval_scoped(&self, scope: McpToolScope<'_>) -> String {
        let s = self.state.read().await;
        let snapshot = match scope {
            McpToolScope::Unrestricted => s.approval_snapshot(),
            McpToolScope::AgentSession { session_id } => {
                s.approval_snapshot_for_session(session_id)
            }
        };
        match snapshot {
            Some(snap) => {
                serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "null".to_string())
            }
            None => "null".to_string(),
        }
    }

    #[tool(
        description = "Get the current pending human question, if any. Returns null if no question is pending."
    )]
    async fn get_pending_input(&self) -> String {
        let s = self.state.read().await;
        match s.human_question_snapshot() {
            Some(snap) => {
                serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "null".to_string())
            }
            None => "null".to_string(),
        }
    }

    #[tool(description = "Approve a pending command execution.")]
    async fn approve(&self, Parameters(params): Parameters<ApproveParams>) -> String {
        // Stdio MCP transport: owner surface (the owner's own client config).
        self.approve_scoped(params, McpToolScope::Unrestricted)
            .await
    }

    pub(crate) async fn approve_scoped(
        &self,
        params: ApproveParams,
        scope: McpToolScope<'_>,
    ) -> String {
        let outcome = self
            .resolve_or_route_pending_approval(params.id, ApprovalResponse::Approve, scope)
            .await;
        if outcome == ActionOutcome::Ok && !self.http_control_plane_facade {
            self.bus.send(AppEvent::ApprovalResolved {
                session_id: None,
                id: params.id,
                action: "approve".to_string(),
            });
        }
        format_outcome(outcome)
    }

    #[tool(description = "Deny a pending command execution. Stops the agent loop.")]
    async fn deny(&self, Parameters(params): Parameters<DenyParams>) -> String {
        // Stdio MCP transport: owner surface (the owner's own client config).
        self.deny_scoped(params, McpToolScope::Unrestricted).await
    }

    pub(crate) async fn deny_scoped(&self, params: DenyParams, scope: McpToolScope<'_>) -> String {
        let outcome = self
            .resolve_or_route_pending_approval(params.id, ApprovalResponse::Deny, scope)
            .await;
        if outcome == ActionOutcome::Ok && !self.http_control_plane_facade {
            self.bus.send(AppEvent::ApprovalResolved {
                session_id: None,
                id: params.id,
                action: "deny".to_string(),
            });
        }
        format_outcome(outcome)
    }

    #[tool(
        description = "Skip a pending command execution. The agent continues with the next command."
    )]
    async fn skip(&self, Parameters(params): Parameters<SkipParams>) -> String {
        // Stdio MCP transport: owner surface (the owner's own client config).
        self.skip_scoped(params, McpToolScope::Unrestricted).await
    }

    pub(crate) async fn skip_scoped(&self, params: SkipParams, scope: McpToolScope<'_>) -> String {
        let outcome = self
            .resolve_or_route_pending_approval(params.id, ApprovalResponse::Skip, scope)
            .await;
        if outcome == ActionOutcome::Ok && !self.http_control_plane_facade {
            self.bus.send(AppEvent::ApprovalResolved {
                session_id: None,
                id: params.id,
                action: "skip".to_string(),
            });
        }
        format_outcome(outcome)
    }

    #[tool(description = "Approve this and all future commands (sets autonomy to Full).")]
    async fn approve_all(&self, Parameters(params): Parameters<ApproveAllParams>) -> String {
        // Stdio MCP transport: owner surface (the owner's own client config).
        self.approve_all_scoped(params, McpToolScope::Unrestricted)
            .await
    }

    pub(crate) async fn approve_all_scoped(
        &self,
        params: ApproveAllParams,
        scope: McpToolScope<'_>,
    ) -> String {
        let outcome = self
            .resolve_or_route_pending_approval(params.id, ApprovalResponse::ApproveAll, scope)
            .await;
        if outcome == ActionOutcome::Ok && !self.http_control_plane_facade {
            self.bus.send(AppEvent::ApprovalResolved {
                session_id: None,
                id: params.id,
                action: "approve_all".to_string(),
            });
            // Standalone stdio is a single-session shape: this MCP state
            // fronts exactly one session, so its approve-all IS the whole
            // daemon and keeps the global raise (the session-scoped
            // approve-all lives in `apply_user_approval`, which daemon
            // cards route through with their session id).
            let autonomy = self.state.read().await.autonomy.clone();
            let mut a = autonomy.write().await;
            a.level = AutonomyLevel::Full;
        }
        format_outcome(outcome)
    }

    #[tool(description = "Respond to an askHuman question.")]
    async fn respond(&self, Parameters(params): Parameters<RespondParams>) -> String {
        let mut s = self.state.write().await;
        let outcome = respond_to_human_question(&mut s, &params.text);
        format_outcome(outcome)
    }

    #[tool(description = "Set the autonomy level. Controls how much approval is required.")]
    async fn set_autonomy(&self, Parameters(params): Parameters<SetAutonomyParams>) -> String {
        // Stdio MCP transport: owner surface (the owner's own client config).
        self.set_autonomy_scoped(params, McpToolScope::Unrestricted)
            .await
    }

    pub(crate) async fn set_autonomy_scoped(
        &self,
        params: SetAutonomyParams,
        scope: McpToolScope<'_>,
    ) -> String {
        // The shared autonomy is daemon-global: one write changes the
        // approval policy of every session. Supervised agent sessions must
        // not adjust it — that is self-escalation, not supervision.
        if matches!(scope, McpToolScope::AgentSession { .. }) {
            return "Denied: set_autonomy rewrites this daemon's shared autonomy for every \
                    session and is not available to supervised agent sessions. Ask the user \
                    (ask_user), or let the owner change it from the dashboard or \
                    `intendant ctl settings`."
                .to_string();
        }
        let level = AutonomyLevel::from_str_loose(&params.level);
        let s = self.state.read().await;
        let autonomy = s.autonomy.clone();
        drop(s);
        {
            let mut a = autonomy.write().await;
            a.level = level;
        }
        let mut s = self.state.write().await;
        s.push_log(
            LogLevel::Info,
            format!("Autonomy set to {} by MCP agent", level),
        );
        format!("Autonomy set to {}", level)
    }

    #[tool(description = "Set log verbosity level. Controls which log entries are shown.")]
    async fn set_verbosity(&self, Parameters(params): Parameters<SetVerbosityParams>) -> String {
        match parse_verbosity(&params.level) {
            Some(level) => {
                let mut s = self.state.write().await;
                let outcome = apply_verbosity(&mut s, level);
                format_outcome(outcome)
            }
            None => format!(
                "Invalid verbosity level '{}'. Use: quiet, normal, verbose, debug",
                params.level
            ),
        }
    }

    #[tool(description = "Shut down the Intendant agent.")]
    async fn quit(&self) -> String {
        // Stdio MCP transport: owner surface (the owner's own client config).
        self.quit_scoped(McpToolScope::Unrestricted).await
    }

    pub(crate) async fn quit_scoped(&self, scope: McpToolScope<'_>) -> String {
        if let Some(reason) = scope_denies_daemon_lifecycle(scope, "quit") {
            return format_outcome(ActionOutcome::Denied { reason });
        }
        let mut s = self.state.write().await;
        let outcome = request_quit(&mut s);
        format_outcome(outcome)
    }

    #[tool(
        description = "Start work through Intendant. Without session_id, starts a new agent task when the launcher is available. With session_id, routes the text to that managed session as a follow-up or resumes a persisted external-agent wrapper when possible. With reference_frame_ids or display_target, routes to the computer-use task runner."
    )]
    async fn start_task(&self, Parameters(params): Parameters<StartTaskParams>) -> String {
        let session_id = params
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        if let Some(session_id) = session_id {
            let target_phase = self.target_session_phase(&session_id).await;
            let target_accepts_follow_up = target_phase
                .as_ref()
                .is_some_and(target_phase_accepts_follow_up);
            if !target_accepts_follow_up
                && params.reference_frame_ids.is_empty()
                && params.display_target.is_none()
            {
                let logs_home = mcp_state_session_logs_home(&*self.state.read().await);
                match resolve_persisted_start_target(&logs_home, &session_id) {
                    PersistedStartTarget::External(target) => {
                        // Gate-before-ack (the drainer resume lying-ack):
                        // resuming a persisted wrapper is
                        // `ControlMsg::creates_session`, which the funnel
                        // refuses while draining — AFTER this branch has
                        // already acked "ok (session resume dispatched…)".
                        // Refuse synchronously instead, naming the drain
                        // and what still serves.
                        if let Some(refusal) = self.drain_refusal().await {
                            return format!(
                                "Cannot start task: {refusal}; session {session_id} is not \
                                 live here, so this would resume it into a NEW resident \
                                 session. Targeted follow-ups to live sessions still serve \
                                 on this daemon — resume this session on the successor \
                                 instead."
                            );
                        }
                        self.bus
                            .send(AppEvent::ControlCommand(ControlMsg::ResumeSession {
                                source: target.source.clone(),
                                session_id: session_id.clone(),
                                resume_id: Some(target.resume_id.clone()),
                                project_root: target.project_root,
                                task: Some(params.task),
                                direct: params.orchestrate.map(|orchestrate| !orchestrate),
                                fork: false,
                                relationship_kind: None,
                                auto_attach: false,
                                attachments: vec![],
                                agent_command: target.agent_command,
                                codex_sandbox: target.codex_sandbox,
                                codex_approval_policy: target.codex_approval_policy,
                                codex_managed_context: target.codex_managed_context,
                                codex_context_archive: target.codex_context_archive,
                            }));
                        return format!(
                            "ok (session resume dispatched for {} {})",
                            target.source, target.resume_id
                        );
                    }
                    PersistedStartTarget::ExternalMissingResume { source } => {
                        let source = source.unwrap_or_else(|| "external-agent".to_string());
                        return format!(
                            "Cannot start task: session {} is a persisted {} wrapper, but its backend resume id was not found; use dashboard Resume with an explicit source/resume_id or restart with saved config",
                            session_id, source
                        );
                    }
                    PersistedStartTarget::NonExternal if !target_accepts_follow_up => {
                        return format!(
                            "Cannot start task: session {} is not active in this daemon and is not a persisted external-agent wrapper; use resume/restart from the dashboard or start a new session",
                            session_id
                        );
                    }
                    // An unreadable persisted log is an error, not a
                    // fall-through: the generic start path below discards
                    // the requested session id and would silently launch a
                    // FRESH session in its place.
                    PersistedStartTarget::Unreadable => {
                        return format!(
                            "Cannot start task: session {}'s persisted log exists but could not be read; retry, or resume from the dashboard with an explicit source/resume_id",
                            session_id
                        );
                    }
                    PersistedStartTarget::NotFound | PersistedStartTarget::NonExternal => {}
                }
            }
            if let Some(phase) = target_phase
                .as_ref()
                .filter(|phase| !target_phase_accepts_follow_up(phase))
            {
                return format!(
                    "Cannot start task: session {} is not active (phase {}); use restart/resume before sending a follow-up",
                    session_id,
                    phase_to_str(phase)
                );
            }
            self.bus
                .send(AppEvent::ControlCommand(ControlMsg::StartTask {
                    session_id: Some(session_id.clone()),
                    task: params.task,
                    orchestrate: params.orchestrate,
                    direct: None,
                    project_root: None,
                    reference_frame_ids: params.reference_frame_ids,
                    display_target: params.display_target,
                    attachments: vec![],
                    follow_up_id: None,
                    delegation_id: None,
                    session_name: None,
                    launch_config: Default::default(),
                }));
            if target_phase
                .as_ref()
                .is_some_and(target_phase_is_active_turn)
            {
                let source = self.target_session_source(&session_id).await;
                if source
                    .as_deref()
                    .is_some_and(|source| source.eq_ignore_ascii_case("codex"))
                {
                    return "ok (follow-up queued for next turn; active Codex turn is still running)"
                        .to_string();
                }
                return "ok (follow-up queued for next turn; active turn is still running)"
                    .to_string();
            }
            return "ok (task dispatched)".to_string();
        }

        // If reference_frame_ids are present, dispatch as a CU task via ControlMsg
        // so the main loop can route it to the ephemeral CU runner.
        if !params.reference_frame_ids.is_empty() || params.display_target.is_some() {
            // Gate-before-ack: an untargeted CU task is
            // `ControlMsg::creates_session` (StartTask without a session
            // id) — refuse while draining instead of acking a dispatch
            // the funnel refuses a beat later.
            if let Some(refusal) = self.drain_refusal().await {
                return format!(
                    "Cannot start task: {refusal} (a computer-use task mints a new session)"
                );
            }
            self.bus
                .send(AppEvent::ControlCommand(ControlMsg::StartTask {
                    session_id: None,
                    task: params.task,
                    orchestrate: params.orchestrate,
                    direct: None,
                    project_root: None,
                    reference_frame_ids: params.reference_frame_ids,
                    display_target: params.display_target,
                    attachments: vec![],
                    follow_up_id: None,
                    delegation_id: None,
                    session_name: None,
                    launch_config: Default::default(),
                }));
            return "ok (CU task dispatched)".to_string();
        }

        // The HTTP/ctl facade does not own a launcher: the daemon's session
        // supervisor is the process-wide task dispatcher. Send the same
        // control-plane primitive as the dashboard instead of falling into
        // the standalone MCP launcher's "not configured" error.
        if self.http_control_plane_facade {
            // Gate-before-ack: the same synchronous drain refusal as the
            // standalone launcher lane (`start_task_with_state`) — this
            // untargeted lane creates a session, and the funnel would
            // refuse it a beat after the "ok (new session dispatched)".
            if let Some(refusal) = self.drain_refusal().await {
                return format!("Cannot start task: {refusal}");
            }
            self.bus
                .send(AppEvent::ControlCommand(ControlMsg::StartTask {
                    session_id: None,
                    task: params.task,
                    orchestrate: params.orchestrate,
                    direct: None,
                    project_root: None,
                    reference_frame_ids: vec![],
                    display_target: None,
                    attachments: vec![],
                    follow_up_id: None,
                    delegation_id: None,
                    session_name: None,
                    launch_config: Default::default(),
                }));
            // Honesty twin of the supervisor's capacity gate: this lane
            // acks optimistically, so when admissions are deferred, say
            // where the dispatch actually lands — the capacity queue.
            if let Some(controller) = crate::capacity::published_capacity_controller() {
                let view = controller.view();
                if view.admissions_deferred {
                    let why = if view.reasons.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", view.reasons.join(", "))
                    };
                    return format!(
                        "ok (new session dispatched — capacity is deferring admissions \
                         (stage {}, {} of {} resident, {} queued{why}): it queues and \
                         fires when headroom returns; see `capacity` in get_status)",
                        view.stage.as_str(),
                        view.resident,
                        view.bound,
                        view.queued,
                    );
                }
            }
            return "ok (new session dispatched)".to_string();
        }
        match self
            .start_task_internal(params.task, "MCP", params.orchestrate)
            .await
        {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("Cannot start task: {}", e),
        }
    }

    /// The drain gate consulted BEFORE acking any session-creating
    /// dispatch (`ControlMsg::creates_session`): the supervisor funnel
    /// refuses those intents while draining, so an optimistic
    /// "ok (… dispatched)" from this layer would precede that refusal and
    /// teach the caller the dispatch landed when it never did. `None`
    /// when this server shape carries no handover runtime (bare stdio)
    /// or the daemon is not draining.
    async fn drain_refusal(&self) -> Option<String> {
        self.state
            .read()
            .await
            .handover
            .as_ref()
            .and_then(|runtime| runtime.drain_refusal_message())
    }

    async fn target_session_phase(&self, session_id: &str) -> Option<Phase> {
        let mut s = self.state.write().await;
        let mut phase = s
            .session_status_for_id(session_id)
            .map(|status| status.phase.clone())
            .or_else(|| (s.session_id == session_id).then(|| s.phase.clone()));
        if !phase.as_ref().is_some_and(target_phase_is_active_turn)
            && mcp_state_controller_loop_has_active_codex_for_session(&s, session_id)
        {
            s.note_session_phase(Some(session_id), None, Phase::Thinking, None);
            phase = Some(Phase::Thinking);
        }
        if phase.as_ref().is_some_and(|phase| {
            mcp_state_codex_active_phase_has_stale_controller(&mut s, session_id, phase)
        }) {
            s.note_session_phase(Some(session_id), None, Phase::Done, None);
            return Some(Phase::Done);
        }
        phase
    }

    async fn target_session_source(&self, session_id: &str) -> Option<String> {
        let s = self.state.read().await;
        s.session_source_for_id(session_id)
            .map(str::to_string)
            .or_else(|| {
                (s.session_id == session_id)
                    .then(|| s.active_session_source.clone())
                    .flatten()
            })
            .or_else(|| {
                mcp_state_controller_loop_has_active_codex_for_session(&s, session_id)
                    .then(|| "codex".to_string())
            })
    }
}

fn target_phase_accepts_follow_up(phase: &Phase) -> bool {
    !matches!(phase, Phase::Idle | Phase::Done | Phase::Interrupted)
}

fn target_phase_is_active_turn(phase: &Phase) -> bool {
    matches!(
        phase,
        Phase::Thinking
            | Phase::RunningAgent
            | Phase::Orchestrating
            | Phase::WaitingApproval
            | Phase::WaitingHuman
            | Phase::Interrupting
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PersistedExternalStartTarget {
    source: String,
    resume_id: String,
    project_root: Option<String>,
    agent_command: Option<String>,
    codex_sandbox: Option<String>,
    codex_approval_policy: Option<String>,
    codex_managed_context: Option<String>,
    codex_context_archive: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PersistedStartTarget {
    NotFound,
    NonExternal,
    /// The session's log dir exists but its `session.jsonl` could not be
    /// read (partially materialized, transient I/O failure) and no other
    /// signal named a source. Distinct from both `NotFound` (nothing there)
    /// and `NonExternal` (successfully read, provably native): source
    /// memoization may retry it later (never negative-cached), but an
    /// explicit resume request must surface an error instead of silently
    /// falling through to a fresh session.
    Unreadable,
    External(PersistedExternalStartTarget),
    ExternalMissingResume {
        source: Option<String>,
    },
}

fn resolve_persisted_start_target(
    logs_home: &std::path::Path,
    session_id: &str,
) -> PersistedStartTarget {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return PersistedStartTarget::NotFound;
    }
    let Some(log_dir) =
        crate::session_log::SessionLog::find_session_by_id_in_home(logs_home, session_id)
    else {
        return PersistedStartTarget::NotFound;
    };

    let (canonical_session_id, project_root) = persisted_session_meta(&log_dir);
    let config = crate::session_config::read_log_dir_config(&log_dir);

    // Preference order for identity facts: a structured event naming this
    // wrapper (else the log's sole identity), then the launch config's
    // source, then — pre-2026-07 dirs only — the legacy prose scrape.
    // A read FAILURE is not evidence of anything: a partially materialized
    // or transiently unreadable log must resolve as NotFound-class (which
    // callers never negative-cache), not as NonExternal — otherwise a
    // still-appearing external session gets memoized as native forever.
    let (contents, log_read_failed) = match std::fs::read_to_string(log_dir.join("session.jsonl")) {
        Ok(contents) => (contents, false),
        Err(_) => (String::new(), true),
    };
    let scan = crate::session_identity::scan_session_log(
        &contents,
        session_id,
        canonical_session_id.as_deref(),
    );
    let legacy_source = scan.legacy_source.clone();
    let legacy_resume_id = scan.legacy_resume_id.clone();
    let (source, mut resume_id) = match scan.matching_or_unique() {
        Some(identity) => (Some(identity.source), Some(identity.backend_session_id)),
        None => (
            config
                .as_ref()
                .and_then(|config| config.source.as_deref())
                .and_then(crate::session_identity::normalized_external_source)
                .or(legacy_source),
            legacy_resume_id,
        ),
    };

    let Some(source) = source else {
        return if log_read_failed {
            PersistedStartTarget::Unreadable
        } else {
            PersistedStartTarget::NonExternal
        };
    };
    // The scan above is target DISCOVERY; the supervisor's resolver is the
    // authority on resume identity (canonical backend-id filtering plus the
    // external-wrapper index). Canonicalize through it — this also rescues
    // sessions whose session.jsonl carries no usable identity but whose
    // wrapper index knows the backend session.
    let canonical = crate::session_supervisor::effective_external_resume_token_in_home(
        logs_home,
        &source,
        session_id,
        resume_id.as_deref().unwrap_or(""),
        false,
    );
    if !canonical.trim().is_empty() {
        resume_id = Some(canonical);
    }
    let Some(resume_id) = resume_id.filter(|id| !id.trim().is_empty()) else {
        return PersistedStartTarget::ExternalMissingResume {
            source: Some(source),
        };
    };

    PersistedStartTarget::External(PersistedExternalStartTarget {
        source,
        resume_id,
        project_root,
        agent_command: config
            .as_ref()
            .and_then(|config| config.agent_command.clone()),
        codex_sandbox: config
            .as_ref()
            .and_then(|config| config.codex_sandbox.clone()),
        codex_approval_policy: config
            .as_ref()
            .and_then(|config| config.codex_approval_policy.clone()),
        codex_managed_context: config
            .as_ref()
            .and_then(|config| config.codex_managed_context.clone()),
        codex_context_archive: config
            .as_ref()
            .and_then(|config| config.codex_context_archive.clone()),
    })
}

fn persisted_session_meta(log_dir: &std::path::Path) -> (Option<String>, Option<String>) {
    let raw = std::fs::read_to_string(log_dir.join("session_meta.json")).ok();
    let value = raw.and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let session_id = value
        .as_ref()
        .and_then(|value| json_str_field(value, "session_id"));
    let project_root = value
        .as_ref()
        .and_then(|value| json_str_field(value, "project_root"));
    (session_id, project_root)
}

fn json_str_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

/// Most branches a single `fission_spawn` call may fork.
const FISSION_SPAWN_MAX_BRANCHES: usize = 4;
/// `fission_control(op="wait")` timeout window: requests are clamped to
/// [`FISSION_WAIT_MIN_TIMEOUT_S`, `FISSION_WAIT_MAX_TIMEOUT_S`] with
/// [`FISSION_WAIT_DEFAULT_TIMEOUT_S`] when omitted.
const FISSION_WAIT_DEFAULT_TIMEOUT_S: u64 = 60;
const FISSION_WAIT_MIN_TIMEOUT_S: u64 = 5;
const FISSION_WAIT_MAX_TIMEOUT_S: u64 = 300;

/// Reason recorded on the ledger when `fission_control(op="detach")` severs a
/// group on the operator's behalf.
const FISSION_CONTROL_DETACH_REASON: &str = "operator detach via fission_control";

/// Which surface a tool call arrived from, for user-session display gating.
/// Owner surfaces — the trusted dashboard / enrolled root user clients, local
/// loopback, and the stdio MCP transport the owner wired up — may opt in to
/// the user's real display without the standing grant; every other caller
/// (supervised external agents, scoped grants, federated peers) needs
/// `user_display_granted`. Fail-closed: paths that don't state a surface are
/// `Scoped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCallerTrust {
    OwnerSurface,
    Scoped,
}

impl ToolCallerTrust {
    pub fn from_principal(principal: &crate::access::iam::AccessPrincipal) -> Self {
        if principal.is_owner_surface() || principal.is_enrolled_root_mtls_user_client() {
            ToolCallerTrust::OwnerSurface
        } else {
            ToolCallerTrust::Scoped
        }
    }

    /// Whether this caller may reach the user's real display given the
    /// autonomy guard's grant state.
    pub fn allows_user_session(self, user_display_granted: bool) -> bool {
        user_display_granted || self == ToolCallerTrust::OwnerSurface
    }
}

/// The authenticated caller of a tool dispatch: coarse trust posture plus
/// resolved actor identity, derived together from the same gate output so
/// the two cannot skew (`access::actor` module docs carry the contract:
/// `McpTokenBinding` classifies the token, [`ActorBinding`] is the resolved
/// identity, [`ToolCallerTrust`] is the trust posture).
#[derive(Debug, Clone)]
pub struct ToolCaller {
    pub trust: ToolCallerTrust,
    pub actor: crate::access::actor::ActorBinding,
    /// Epoch matched with the session bearer at ingress. Never filled by looking
    /// up a newer live session, or accepted from a tool request. Not authority.
    pub session_credential_epoch: Option<String>,
    /// The filesystem scope sandboxing any shell this caller spawns
    /// (`terminal_open`): `None` = unrestricted (owner surfaces and
    /// scope-less grants — dashboard-tunnel parity). Constructors default
    /// to the EMPTY policy — fail closed — until a gate resolves the real
    /// scope via [`Self::with_fs_scope`].
    pub fs_scope: Option<crate::peer::access_policy::FilesystemAccessPolicy>,
}

impl ToolCaller {
    /// Fail-closed default for dispatch paths that don't state a surface:
    /// scoped trust, explicitly unattributed actor.
    pub fn scoped_unattributed() -> Self {
        Self {
            trust: ToolCallerTrust::Scoped,
            actor: crate::access::actor::ActorBinding::unattributed(),
            session_credential_epoch: None,
            fs_scope: Some(crate::peer::access_policy::FilesystemAccessPolicy::default()),
        }
    }

    /// Derive both facets from the one principal a gate bound.
    /// `gate_session` is the session identity the gate itself bound by
    /// token possession — never a bare request field (see
    /// `access::actor::ActorBinding::from_principal`).
    pub fn from_gate(
        principal: &crate::access::iam::AccessPrincipal,
        gate_session: Option<String>,
    ) -> Self {
        Self {
            trust: ToolCallerTrust::from_principal(principal),
            session_credential_epoch: gate_session
                .as_ref()
                .and_then(|_| crate::web_gateway::supervised_mcp_epoch_from_principal(principal)),
            actor: crate::access::actor::ActorBinding::from_principal(principal, gate_session),
            // Fail-closed until the gate states the real scope — an
            // ungated ToolCaller sandboxes any shell it spawns to nothing.
            fs_scope: Some(crate::peer::access_policy::FilesystemAccessPolicy::default()),
        }
    }

    /// State the caller's resolved filesystem scope (the gate's job:
    /// `RequestAuthority::fs_scope` on HTTP, `DashboardControlGrant::
    /// filesystem` on the tunnel). `None` = unrestricted.
    pub fn with_fs_scope(
        mut self,
        fs_scope: Option<crate::peer::access_policy::FilesystemAccessPolicy>,
    ) -> Self {
        self.fs_scope = fs_scope;
        self
    }
}

/// Parse an explicit display-target spec. Callers resolve an *omitted*
/// spec with [`crate::computer_use::default_display_target`], which is
/// availability-aware, instead of assuming a virtual display exists.
/// A parsed id of 0 is the user's session, never `Virtual { id: 0 }` —
/// ":00" must not dodge the user-session gate that ":0" gets.
fn resolve_display_target(target: &str) -> Result<crate::computer_use::DisplayTarget, String> {
    if crate::macos_monitor::reserved(target) {
        return Err(crate::macos_monitor::UNSUPPORTED.into());
    }
    use crate::computer_use::DisplayTarget;
    fn virtual_or_user_session(id: u32) -> crate::computer_use::DisplayTarget {
        if id == 0 {
            DisplayTarget::UserSession
        } else {
            DisplayTarget::Virtual { id }
        }
    }
    Ok(match target {
        "user_session" | "user" | "primary" | ":0" | "0" | "display_0" => {
            DisplayTarget::UserSession
        }
        s if s.starts_with(':') => {
            let id: u32 = s[1..].parse().unwrap_or(99);
            virtual_or_user_session(id)
        }
        s if s.starts_with("display_") => {
            let id: u32 = s["display_".len()..].parse().unwrap_or(99);
            virtual_or_user_session(id)
        }
        s => {
            let id: u32 = s.parse().unwrap_or(99);
            virtual_or_user_session(id)
        }
    })
}

fn format_outcome(outcome: ActionOutcome) -> String {
    match outcome {
        ActionOutcome::Ok => "ok".to_string(),
        ActionOutcome::NoOp { reason } => format!("no-op: {}", reason),
        ActionOutcome::Denied { reason } => format!("Denied: {}", reason),
    }
}

// ---------------------------------------------------------------------------
// Resource definitions
// ---------------------------------------------------------------------------

const RESOURCE_STATUS_URI: &str = "intendant://status";
const RESOURCE_USAGE_URI: &str = "intendant://usage";
const RESOURCE_LOGS_URI: &str = "intendant://logs";
const RESOURCE_APPROVAL_URI: &str = "intendant://pending-approval";
const RESOURCE_INPUT_URI: &str = "intendant://pending-input";
const RESOURCE_RESTART_URI: &str = "intendant://controller-restart";
const RESOURCE_LOOP_URI: &str = "intendant://controller-loop";

/// Every resource URI this server serves — the subscription vocabulary.
/// `subscribe` validates against this set (rejecting unknown URIs), which
/// also caps the subscription set at this fixed size; a parity test pins it
/// to [`resource_definitions`].
const RESOURCE_URIS: [&str; 7] = [
    RESOURCE_STATUS_URI,
    RESOURCE_USAGE_URI,
    RESOURCE_LOGS_URI,
    RESOURCE_APPROVAL_URI,
    RESOURCE_INPUT_URI,
    RESOURCE_RESTART_URI,
    RESOURCE_LOOP_URI,
];

fn make_resource(uri: &str, name: &str, description: &str) -> Resource {
    Resource::new(uri, name)
        .with_description(description)
        .with_mime_type("application/json")
}

fn resource_definitions() -> Vec<Resource> {
    vec![
        make_resource(
            RESOURCE_STATUS_URI,
            "status",
            "Current status: session_id, task, provider, model, turn, budget, phase, autonomy",
        ),
        make_resource(
            RESOURCE_USAGE_URI,
            "usage",
            "Token usage for all models: main (provider, model, tokens_used, context_window, usage_pct) and optional presence",
        ),
        make_resource(
            RESOURCE_LOGS_URI,
            "logs",
            "Chronological log entries (same as TUI log panel)",
        ),
        make_resource(
            RESOURCE_APPROVAL_URI,
            "pending-approval",
            "Current pending approval request, if any",
        ),
        make_resource(
            RESOURCE_INPUT_URI,
            "pending-input",
            "Current pending human question, if any",
        ),
        make_resource(
            RESOURCE_RESTART_URI,
            "controller-restart",
            "Controller restart schedule / execution state",
        ),
        make_resource(
            RESOURCE_LOOP_URI,
            "controller-loop",
            "Controller loop health and intervention state",
        ),
    ]
}

// ---------------------------------------------------------------------------
// ServerHandler implementation
// ---------------------------------------------------------------------------

#[tool_handler]
impl ServerHandler for IntendantServer {
    fn get_info(&self) -> ServerInfo {
        let mut implementation = Implementation::new("intendant", env!("CARGO_PKG_VERSION"));
        implementation.title = Some("Intendant AI Agent Runtime".to_string());
        implementation.description =
            Some("MCP interface for controlling and observing the Intendant AI agent".to_string());

        ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .enable_resources_subscribe()
                .enable_resources_list_changed()
                .build(),
        )
        .with_instructions(
            "Intendant AI agent runtime. This MCP server exposes the same controls \
             and observations as the TUI. Use tools to control the agent (approve, \
             deny, respond, set_autonomy, quit), manage controller restarts \
             (schedule_controller_restart, controller_turn_complete, \
             get_restart_status, cancel_controller_restart), manage loop \
             intervention (request_controller_loop_halt, clear_controller_loop_halt, \
             intervene_controller_loop, get_controller_loop_status), and observe state \
             (get_status, get_logs, get_pending_approval, get_pending_input). \
             Resources provide push-based state updates via subscriptions.",
        )
        .with_server_info(implementation)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult {
            meta: None,
            resources: resource_definitions(),
            next_cursor: None,
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if request.uri == RESOURCE_LOOP_URI {
            let value = collect_controller_loop_status(&controller_loop_dir());
            let json = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "null".to_string());
            return Ok(
                ReadResourceResult::new(vec![ResourceContents::text(json, request.uri)]).into(),
            );
        }

        let s = self.state.read().await;
        let json = match request.uri.as_str() {
            RESOURCE_STATUS_URI => {
                let mut snap = s.status_snapshot();
                let autonomy_level = s.autonomy.read().await.level;
                snap.autonomy = autonomy_level.to_string().to_lowercase();
                serde_json::to_string_pretty(&StateResult::Status(snap))
                    .unwrap_or_else(|_| "{}".to_string())
            }
            RESOURCE_USAGE_URI => {
                let usage = s.usage_snapshot();
                serde_json::to_string_pretty(&StateResult::Usage(usage))
                    .unwrap_or_else(|_| "{}".to_string())
            }
            RESOURCE_LOGS_URI => {
                // Return last 100 entries
                let entries: Vec<LogEntrySnapshot> = s
                    .log_entries
                    .iter()
                    .rev()
                    .take(100)
                    .rev()
                    .cloned()
                    .collect();
                serde_json::to_string_pretty(&StateResult::Logs { entries })
                    .unwrap_or_else(|_| "[]".to_string())
            }
            RESOURCE_APPROVAL_URI => {
                let snap = s.approval_snapshot();
                serde_json::to_string_pretty(&StateResult::PendingApproval { approval: snap })
                    .unwrap_or_else(|_| "null".to_string())
            }
            RESOURCE_INPUT_URI => {
                let snap = s.human_question_snapshot();
                serde_json::to_string_pretty(&StateResult::PendingInput { question: snap })
                    .unwrap_or_else(|_| "null".to_string())
            }
            RESOURCE_RESTART_URI => {
                let value = restart_state_public_value(s.controller_restart.as_ref());
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| "null".to_string())
            }
            _ => {
                return Err(McpError::invalid_params(
                    format!("Unknown resource URI: {}", request.uri),
                    None,
                ));
            }
        };

        Ok(ReadResourceResult::new(vec![ResourceContents::text(json, request.uri)]).into())
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        // Record the subscription: the event listener pushes
        // `notifications/resources/updated` only for subscribed URIs
        // (resource notifications are subscription-scoped in MCP; the
        // historical behavior of broadcasting every change to every client
        // regardless made each fold-loop event a stdout JSON-RPC write).
        // Unknown URIs are rejected — nothing would ever notify them, and
        // validating against the served vocabulary keeps the subscription
        // set bounded at the resource count instead of growing with
        // whatever strings a client sends.
        if !RESOURCE_URIS.contains(&request.uri.as_str()) {
            return Err(McpError::invalid_params(
                format!("Unknown resource URI: {}", request.uri),
                Some(serde_json::json!({ "uri": request.uri })),
            ));
        }
        self.state
            .write()
            .await
            .subscribed_resource_uris
            .insert(request.uri);
        Ok(())
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.state
            .write()
            .await
            .subscribed_resource_uris
            .remove(&request.uri);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Public API: start the MCP server on stdio
// ---------------------------------------------------------------------------

/// Run the MCP server on stdio. This replaces the TUI — the external agent
/// communicates via MCP over stdin/stdout.
///
/// The server consumes AppEvents from the bus and exposes them as tools and
/// resources.
pub async fn run_mcp_server(
    state: SharedMcpState,
    bus: EventBus,
    event_rx: tokio::sync::broadcast::Receiver<AppEvent>,
    human_question_path: Option<crate::event::SharedQuestionPath>,
    control_tx: Option<broadcast::Sender<String>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let server = sdk_tasks::StdioTaskServer::new(IntendantServer::new(state.clone(), bus.clone()));
    let tasks = server.tasks.clone();

    let transport = rmcp::transport::io::stdio();
    let running = server.serve(transport).await?;

    // Store the peer for sending notifications
    let peer = Arc::new(Mutex::new(Some(running.peer().clone())));

    // Spawn event listener that mirrors AppEvents into McpAppState
    let _listener = spawn_event_listener(
        state,
        event_rx,
        peer,
        bus.clone(),
        human_question_path,
        control_tx,
    );

    // Wait until the service finishes (client disconnects or quit)
    let result = running.waiting().await;
    tasks.shutdown().await;
    result?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Screenshot click annotation
// ---------------------------------------------------------------------------

/// Denormalize a CU action's coordinates from 0-1000 grid to pixel space.
pub(crate) fn denormalize_action(
    action: &mut crate::computer_use::CuAction,
    screen_w: u32,
    screen_h: u32,
) {
    use crate::computer_use::CuAction;
    let dn_x = |x: &mut i32| *x = (*x as f64 * screen_w as f64 / 1000.0) as i32;
    let dn_y = |y: &mut i32| *y = (*y as f64 * screen_h as f64 / 1000.0) as i32;
    match action {
        CuAction::Click { x, y, .. }
        | CuAction::DoubleClick { x, y, .. }
        | CuAction::TripleClick { x, y, .. }
        | CuAction::MouseDown { x, y, .. }
        | CuAction::MouseUp { x, y, .. } => {
            dn_x(x);
            dn_y(y);
        }
        CuAction::Scroll { x, y, .. } => {
            dn_x(x);
            dn_y(y);
        }
        CuAction::MoveMouse { x, y } => {
            dn_x(x);
            dn_y(y);
        }
        CuAction::Drag {
            start_x,
            start_y,
            end_x,
            end_y,
        } => {
            dn_x(start_x);
            dn_y(start_y);
            dn_x(end_x);
            dn_y(end_y);
        }
        CuAction::Zoom {
            x,
            y,
            width,
            height,
        } => {
            dn_x(x);
            dn_y(y);
            *width = (*width as f64 * screen_w as f64 / 1000.0) as u32;
            *height = (*height as f64 * screen_h as f64 / 1000.0) as u32;
        }
        // Type, Paste, Key, HoldKey, Screenshot, Wait — no coordinates.
        CuAction::Type { .. }
        | CuAction::Paste { .. }
        | CuAction::Key { .. }
        | CuAction::HoldKey { .. }
        | CuAction::Screenshot
        | CuAction::Wait { .. } => {}
    }
}

/// Format a CU action as a short description for logs.
pub(crate) fn format_cu_action_brief(action: &crate::computer_use::CuAction) -> String {
    use crate::computer_use::CuAction;
    match action {
        CuAction::Click { x, y, button } => format!("(click {},{} {:?})", x, y, button),
        CuAction::DoubleClick { x, y, button } => format!("(dblclick {},{} {:?})", x, y, button),
        CuAction::Type { text } => {
            let preview = truncate_str(text, 30);
            format!("(type \"{}\")", preview)
        }
        CuAction::Key { key } => format!("(key {})", key),
        CuAction::Scroll {
            x,
            y,
            direction,
            amount,
        } => {
            format!("(scroll {},{} {:?} {})", x, y, direction, amount)
        }
        CuAction::MoveMouse { x, y } => format!("(move {},{})", x, y),
        CuAction::Drag {
            start_x,
            start_y,
            end_x,
            end_y,
        } => {
            format!("(drag {},{}->{},{})", start_x, start_y, end_x, end_y)
        }
        CuAction::TripleClick { x, y, button } => {
            format!("(tripleclick {},{} {:?})", x, y, button)
        }
        CuAction::MouseDown { x, y, button } => format!("(mousedown {},{} {:?})", x, y, button),
        CuAction::MouseUp { x, y, button } => format!("(mouseup {},{} {:?})", x, y, button),
        CuAction::Paste { text } => {
            let preview = truncate_str(text, 30);
            format!("(paste \"{}\")", preview)
        }
        CuAction::HoldKey { key, ms } => format!("(holdkey {} {}ms)", key, ms),
        CuAction::Zoom {
            x,
            y,
            width,
            height,
        } => format!("(zoom {},{} {}x{})", x, y, width, height),
        CuAction::Screenshot => "(screenshot)".to_string(),
        CuAction::Wait { ms } => format!("(wait {}ms)", ms),
    }
}

/// The per-action status label shown to models: `ok` (effect verified),
/// `injected` (dispatched to the OS, effect unverified — the honest ceiling
/// for most input injection), or `failed`.
pub(crate) fn cu_result_status(result: &crate::computer_use::CuActionResult) -> &'static str {
    result.status.label()
}

// ---------------------------------------------------------------------------
// Schema $ref inlining
// ---------------------------------------------------------------------------

/// Resolve all `$ref`/`$defs` in a JSON Schema by inlining referenced
/// definitions. This produces an equivalent schema with no `$ref` pointers,
/// which is needed for clients that don't resolve references (e.g. Codex).
///
/// The function modifies the schema in place:
/// 1. Collects all definitions from `$defs` (or `definitions`)
/// 2. Recursively replaces every `{"$ref": "#/$defs/Foo"}` with the
///    corresponding definition (also recursively resolved)
/// 3. Removes the top-level `$defs`/`definitions` key
fn inline_schema_refs(schema: &mut serde_json::Value) {
    // Extract $defs / definitions from the top level
    let defs = schema
        .as_object_mut()
        .and_then(|obj| obj.remove("$defs").or_else(|| obj.remove("definitions")))
        .and_then(|v| match v {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();

    if !defs.is_empty() {
        resolve_refs(schema, &defs);
    }
}

/// Recursively walk a JSON value and replace `{"$ref": "#/$defs/Name"}` or
/// `{"$ref": "#/definitions/Name"}` with the corresponding definition.
///
/// Safe from infinite recursion because our MCP schema types are non-recursive
/// (McpFieldType uses McpArrayElement for array elements instead of Box<Self>).
fn resolve_refs(value: &mut serde_json::Value, defs: &serde_json::Map<String, serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(ref_val) = map.get("$ref").and_then(|v| v.as_str()).map(String::from) {
                let name = ref_val
                    .strip_prefix("#/$defs/")
                    .or_else(|| ref_val.strip_prefix("#/definitions/"));
                if let Some(def_name) = name {
                    if let Some(def) = defs.get(def_name) {
                        let mut resolved = def.clone();
                        resolve_refs(&mut resolved, defs);
                        *value = resolved;
                        return;
                    }
                }
            }
            for v in map.values_mut() {
                resolve_refs(v, defs);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                resolve_refs(v, defs);
            }
        }
        _ => {}
    }
}

/// Force a served tool `inputSchema` root to be explicitly object-typed.
///
/// The MCP spec requires every tool `inputSchema` to be a JSON Schema of
/// `"type": "object"`, and real clients enforce it: claude-code validates the
/// whole `tools/list` result client-side and rejects the ENTIRE list when one
/// tool's schema root is not object-typed — one bad schema costs the session
/// every Intendant tool. schemars renders internally-tagged enums (e.g.
/// `agenda_op`'s `AgendaCommand`) as a bare `{"oneOf": [...]}` root with no
/// top-level `"type"`, even though every variant serializes as a JSON object
/// by construction.
///
/// When the root lacks `"type"` and provably describes an object — it carries
/// object-vocabulary keywords, or every `oneOf`/`anyOf`/`allOf` branch is
/// itself object-shaped — inject the top-level `"type": "object"` the spec
/// requires. Roots that already declare a `"type"`, or whose shape cannot be
/// proven object-only, are left untouched: the serving-path pin test
/// (`every_profile_serves_only_object_typed_tool_schemas`) fails on any tool
/// this cannot fix, so a bad schema breaks the suite instead of shipping.
fn ensure_object_typed_schema_root(schema: &mut serde_json::Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    if obj.contains_key("type") {
        return;
    }
    if schema_describes_object(obj) {
        obj.insert(
            "type".to_string(),
            serde_json::Value::String("object".to_string()),
        );
    }
}

/// Whether a typeless JSON Schema provably validates only JSON objects.
fn schema_describes_object(schema: &serde_json::Map<String, serde_json::Value>) -> bool {
    // Object-vocabulary keywords only constrain (and only make sense on)
    // object instances.
    if [
        "properties",
        "required",
        "additionalProperties",
        "patternProperties",
    ]
    .iter()
    .any(|key| schema.contains_key(*key))
    {
        return true;
    }
    // A combinator root is object-only when every branch is: schemars renders
    // internally-tagged enums as `oneOf` over object-typed variants.
    ["oneOf", "anyOf", "allOf"].iter().any(|key| {
        schema
            .get(*key)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|branches| {
                !branches.is_empty()
                    && branches.iter().all(|branch| {
                        branch.as_object().is_some_and(|branch| {
                            match branch.get("type").and_then(serde_json::Value::as_str) {
                                Some(kind) => kind == "object",
                                None => schema_describes_object(branch),
                            }
                        })
                    })
            })
    })
}
