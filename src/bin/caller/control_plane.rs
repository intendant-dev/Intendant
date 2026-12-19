//! Centralized control plane for shared state updates.
//!
//! Subscribes to the EventBus and handles ControlMsg events that update
//! shared state (autonomy level, external agent backend, etc.). This ensures
//! state is updated regardless of which frontend (TUI, web, MCP) is active.
//! Frontends remain display-only — they render state changes but never write
//! to shared state from ControlMsg handlers.

use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::autonomy::SharedAutonomy;
use crate::event::{AppEvent, ControlMsg, EventBus};
use crate::external_agent;

/// Runtime Codex configuration shared between the daemon loop and the
/// control plane. The daemon loop re-reads this at the start of every task;
/// the control plane writes here (and to `intendant.toml`) when a frontend
/// dispatches `SetCodex*` messages. Changes to any field take effect on the
/// NEXT task — an existing Codex thread keeps these values for the rest of
/// its life because Codex locks sandbox / approval / model / tool config at
/// `thread/start`.
#[derive(Debug, Clone)]
pub struct CodexRuntimeConfig {
    pub command: String,
    /// Managed-capable (Intendant-aware fork) binary; managed-context
    /// sessions spawn it instead of `command`.
    pub managed_command: Option<String>,
    pub sandbox: String,
    pub approval_policy: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub web_search: bool,
    pub network_access: bool,
    pub writable_roots: Vec<String>,
    pub managed_context: String,
    pub context_archive: String,
}

pub type SharedCodexConfig = Arc<RwLock<CodexRuntimeConfig>>;

/// Runtime-adjustable Claude Code launch settings. Like the Codex config,
/// these map to claude CLI flags latched at process spawn (`--model`,
/// `--effort`, `--permission-mode`, `--allowedTools`), so a change forces
/// the daemon loop to tear down the persistent agent before the next task.
#[derive(Debug, Clone)]
pub struct ClaudeRuntimeConfig {
    pub auth_mode: crate::project::ClaudeAuthMode,
    pub model: Option<String>,
    /// Daemon-default reasoning effort. Per-create `claude_effort` pins
    /// override it; `None` lets the CLI pick the model default.
    pub effort: Option<String>,
    pub permission_mode: String,
    pub allowed_tools: Vec<String>,
}

pub type SharedClaudeConfig = Arc<RwLock<ClaudeRuntimeConfig>>;

/// Runtime-adjustable Kimi launch settings. The server adapter applies these
/// when it creates or resumes a Kimi session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KimiRuntimeConfig {
    pub command: String,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub permission_mode: String,
    pub plan_mode: bool,
    pub swarm_mode: bool,
    /// `None` preserves Kimi's native profile defaults; `Some([])` disables
    /// every optional tool; a non-empty list is the exact active-tool set.
    pub allowed_tools: Option<Vec<String>>,
}

pub type SharedKimiConfig = Arc<RwLock<KimiRuntimeConfig>>;

pub struct ControlPlaneState {
    pub autonomy: SharedAutonomy,
    pub external_agent: Arc<RwLock<Option<external_agent::AgentBackend>>>,
    pub codex_config: SharedCodexConfig,
    pub claude_config: SharedClaudeConfig,
    pub kimi_config: SharedKimiConfig,
    pub bus: EventBus,
    /// Config root for `intendant.toml` writes: the project root on a
    /// rooted daemon, or the daemon state root when projectless. This is
    /// persistence scope only and never grants project/sandbox access.
    /// `None` is reserved for isolated tests or modes with no durable store.
    pub project_root: Option<PathBuf>,
}

/// Spawn the control plane as a background task. Returns a JoinHandle.
///
/// Consumes the bus's lossless intent lane
/// ([`EventBus::subscribe_intents`]), not the lossy broadcast ring: every
/// event this loop acts on — user intents plus the session-end /
/// display-revoke hygiene — rides that lane, in emission order, immune to
/// `RecvError::Lagged` drops during model-stream floods.
pub fn spawn(state: ControlPlaneState) -> tokio::task::JoinHandle<()> {
    let mut intent_rx = state.bus.subscribe_intents();
    tokio::spawn(async move {
        // Shared-view focus-annotation lifecycle (CU-05): fold the ordered
        // shared-view stream so a display revoke or the owning session's
        // end auto-clears an annotation that outlived its content. The
        // emitted `focus_clear` re-enters this loop and folds to a no-op.
        let mut shared_view_annotations =
            crate::shared_view_lifecycle::SharedViewAnnotations::new();
        while let Some(event) = intent_rx.recv().await {
            match event {
                AppEvent::ControlCommand(msg) => {
                    handle_control_msg(&msg, &state).await;
                }
                // Display-request rail hygiene (single-writer side effects):
                // a session's end cancels its pending doorbell request and
                // auto-revokes a this-session grant it originated; any
                // revoke ends the rail's timed/this-session arrangement.
                AppEvent::SessionEnded { session_id, .. } => {
                    apply_display_request_session_end(
                        crate::display_requests::registry(),
                        &session_id,
                        &state.bus,
                    );
                    if let Some(clear) = shared_view_annotations.on_session_ended(&session_id) {
                        state.bus.send(clear);
                    }
                }
                AppEvent::UserDisplayRevoked { display_id, .. } => {
                    crate::display_requests::registry().note_revoked();
                    if let Some(clear) = shared_view_annotations.on_user_display_revoked(display_id)
                    {
                        state.bus.send(clear);
                    }
                }
                AppEvent::SharedView { .. } => {
                    shared_view_annotations.observe(&event);
                }
                // Other intent-lane events (identity/relationship
                // bookkeeping) belong to the session supervisor.
                _ => {}
            }
        }
    })
}

/// Session-end hygiene for the display-request rail: notify the waiting
/// tool + dashboards that a pending request died with its session, and
/// route a this-session grant's auto-revocation through the EXISTING
/// revoke path (`ControlMsg::RevokeUserDisplay` back onto the bus — the
/// same guard clear + `UserDisplayRevoked` event every other revoke takes).
/// The registry is a parameter (production passes the process global) so
/// tests run against isolated instances.
fn apply_display_request_session_end(
    registry: &crate::display_requests::DisplayRequestRegistry,
    session_id: &str,
    bus: &EventBus,
) {
    let actions = registry.on_session_ended(session_id);
    if let Some(id) = actions.cancelled_request_id {
        bus.send(AppEvent::DisplayRequestResolved {
            session_id: Some(session_id.to_string()),
            id,
            outcome: "cancelled".to_string(),
            access: None,
            duration: None,
        });
    }
    if let Some(display_id) = actions.revoke_display_id {
        bus.send(AppEvent::ControlCommand(ControlMsg::RevokeUserDisplay {
            display_id: Some(display_id),
            note: Some("display request grant ended with its session".to_string()),
        }));
    }
}

async fn handle_control_msg(msg: &ControlMsg, state: &ControlPlaneState) {
    match msg {
        ControlMsg::SetAutonomy { level } => {
            use crate::autonomy::AutonomyLevel;
            let new_level = AutonomyLevel::from_str_loose(level);
            let mut guard = state.autonomy.write().await;
            guard.level = new_level;
            drop(guard);
            state.bus.send(AppEvent::AutonomyChanged {
                autonomy: new_level.to_string(),
            });
        }
        ControlMsg::SetApprovalRule { category, rule } => {
            use crate::autonomy::ApprovalRule;
            let Some(parsed) = ApprovalRule::from_str_loose(rule) else {
                eprintln!(
                    "[control_plane] ignoring SetApprovalRule with invalid rule {rule:?} (expected auto/ask/deny)"
                );
                return;
            };
            // Update the LIVE shared autonomy state so the change takes
            // effect immediately for the running agent loop.
            let updated = {
                let mut guard = state.autonomy.write().await;
                guard.rules.set_rule_by_name(category, parsed)
            };
            if !updated {
                eprintln!(
                    "[control_plane] ignoring SetApprovalRule with unknown category {category:?}"
                );
                return;
            }
            // Persist to intendant.toml [approval] so the rule survives
            // daemon restarts. Mirrors the Codex persistence helpers:
            // re-read, mutate, save (avoids racing concurrent writers).
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_approval_rule(root, category, parsed) {
                    eprintln!(
                        "[control_plane] failed to persist approval.{category} to intendant.toml: {e}"
                    );
                }
            }
        }
        ControlMsg::SetExternalAgent { agent } => {
            let parsed = agent
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(external_agent::AgentBackend::from_str_loose);
            *state.external_agent.write().await = parsed.clone();
            // Persist to intendant.toml so the setting survives daemon
            // restarts. Any frontend (dashboard, TUI, MCP) that sends
            // this control message gets persistence for free. Always
            // write the canonical SHORT form ("codex" | "claude-code" | "kimi" | "pi") —
            // the TOML round-trip must preserve identity, and
            // from_str_loose needs a form it'll parse back. The Display
            // form ("Claude Code") used to slip through here, which broke
            // the next daemon startup because from_str_loose didn't match
            // the spaced lowercase variant.
            if let Some(ref root) = state.project_root {
                let canonical = parsed.as_ref().map(|b| b.as_short_str().to_string());
                if let Err(e) = persist_external_agent(root, canonical.as_deref()) {
                    eprintln!(
                        "[control_plane] failed to persist external_agent to intendant.toml: {e}"
                    );
                }
            }
            // Broadcast so frontends can update their status bars. The
            // Display form is intentional here — the dashboard uses it
            // as human-readable badge text.
            state.bus.send(AppEvent::ExternalAgentChanged {
                agent: parsed.map(|b| b.to_string()),
            });
        }
        ControlMsg::SetCodexCommand { command } => {
            let normalized = normalize_codex_command(command.as_deref());
            {
                let mut guard = state.codex_config.write().await;
                guard.command = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.command = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.command to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                command: Some(normalized),
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexManagedCommand { command } => {
            // Empty / missing clears the override: managed sessions then
            // fall back to `command` (legacy fork-as-command setups).
            let normalized = command
                .as_deref()
                .map(str::trim)
                .filter(|cmd| !cmd.is_empty())
                .map(str::to_string);
            {
                let mut guard = state.codex_config.write().await;
                guard.managed_command = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.managed_command = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.managed_command to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                managed_command: normalized.clone(),
                managed_command_cleared: normalized.is_none(),
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexSandbox { mode } => {
            let normalized = crate::project::normalize_sandbox_mode(mode);
            {
                let mut guard = state.codex_config.write().await;
                guard.sandbox = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.sandbox = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.sandbox to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                sandbox: Some(normalized),
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexApprovalPolicy { policy } => {
            let normalized = crate::project::normalize_approval_policy(policy);
            {
                let mut guard = state.codex_config.write().await;
                guard.approval_policy = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.approval_policy = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.approval_policy to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                approval_policy: Some(normalized),
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexModel { model } => {
            // Treat empty/whitespace string as "clear the override" — matches
            // the dashboard input semantics where an empty text field means
            // "let Codex pick its default".
            let normalized: Option<String> = model
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            {
                let mut guard = state.codex_config.write().await;
                guard.model = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.model = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.model to intendant.toml: {e}"
                    );
                }
            }
            let cleared = normalized.is_none();
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                model: normalized,
                model_cleared: cleared,
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexReasoningEffort { effort } => {
            let normalized = crate::project::normalize_reasoning_effort(effort.as_deref());
            {
                let mut guard = state.codex_config.write().await;
                guard.reasoning_effort = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.reasoning_effort = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.reasoning_effort to intendant.toml: {e}"
                    );
                }
            }
            let cleared = normalized.is_none();
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                reasoning_effort: normalized,
                reasoning_effort_cleared: cleared,
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexServiceTier { service_tier } => {
            let normalized = crate::project::normalize_codex_service_tier(service_tier.as_deref());
            {
                let mut guard = state.codex_config.write().await;
                guard.service_tier = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.service_tier = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.service_tier to intendant.toml: {e}"
                    );
                }
            }
            let cleared = normalized.is_none();
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                service_tier: normalized,
                service_tier_cleared: cleared,
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexWebSearch { enabled } => {
            {
                let mut guard = state.codex_config.write().await;
                guard.web_search = *enabled;
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.web_search = *enabled;
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.web_search to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                web_search: Some(*enabled),
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexNetworkAccess { enabled } => {
            {
                let mut guard = state.codex_config.write().await;
                guard.network_access = *enabled;
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.network_access = *enabled;
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.network_access to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                network_access: Some(*enabled),
                ..Default::default()
            }));
        }
        ControlMsg::CodexThreadAction {
            session_id,
            op,
            params,
            origin,
        } => {
            if session_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .is_none()
            {
                state.bus.send(AppEvent::CodexThreadActionResult {
                    session_id: None,
                    action: op.clone(),
                    success: false,
                    message: "Codex thread action requires a target session".to_string(),
                    record_id: None,
                });
                return;
            }
            // Republish as an AppEvent so the daemon-side watcher (which
            // owns the persistent Codex agent) can pick it up and run the
            // RPC. We don't own the agent here, so we only translate.
            state.bus.send(AppEvent::CodexThreadActionRequested {
                request_id: uuid::Uuid::new_v4().simple().to_string(),
                session_id: session_id.clone(),
                action: op.clone(),
                params: params.clone(),
                origin: origin.clone(),
            });
        }
        ControlMsg::SetCodexWritableRoots { roots } => {
            let normalized = normalize_writable_roots(roots);
            {
                let mut guard = state.codex_config.write().await;
                guard.writable_roots = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.writable_roots = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.writable_roots to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                writable_roots: Some(normalized),
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexManagedContext { mode } => {
            // Normalization maps unrecognized values to "vanilla", which
            // would silently disable the feature on a typo — warn first.
            if !crate::project::codex_managed_context_is_recognized(mode) {
                eprintln!(
                    "[control_plane] unrecognized codex managed_context {mode:?}; treating it as \"vanilla\" (expected \"managed\" or \"vanilla\")"
                );
            }
            let normalized = crate::project::normalize_codex_managed_context(mode);
            {
                let mut guard = state.codex_config.write().await;
                guard.managed_context = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.managed_context = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.managed_context to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                managed_context: Some(normalized),
                ..Default::default()
            }));
        }
        ControlMsg::SetCodexContextArchive { mode } => {
            // Same typo guard as SetCodexManagedContext: unrecognized values
            // normalize to "summary" silently otherwise.
            if !crate::project::codex_context_archive_is_recognized(mode) {
                eprintln!(
                    "[control_plane] unrecognized codex context_archive {mode:?}; treating it as \"summary\" (expected \"summary\", \"exact\", or \"off\")"
                );
            }
            let normalized = crate::project::normalize_codex_context_archive(mode);
            {
                let mut guard = state.codex_config.write().await;
                guard.context_archive = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_codex_field(root, |cfg| {
                    cfg.context_archive = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist codex.context_archive to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(codex_config_changed_event(CodexConfigDelta {
                context_archive: Some(normalized),
                ..Default::default()
            }));
        }
        ControlMsg::SetClaudeModel { model } => {
            // Empty/whitespace clears the override — matches the dashboard
            // input semantics for the Codex model field. Values canonicalize
            // (dropped-prefix repair) like the settings lane.
            let normalized: Option<String> =
                crate::project::normalize_claude_model(model.as_deref());
            {
                let mut guard = state.claude_config.write().await;
                guard.model = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_claude_field(root, |cfg| {
                    cfg.model = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist claude_code.model to intendant.toml: {e}"
                    );
                }
            }
            state
                .bus
                .send(claude_config_changed_event(ClaudeConfigDelta {
                    model: normalized.clone(),
                    model_cleared: normalized.is_none(),
                    ..Default::default()
                }));
        }
        ControlMsg::SetClaudeEffort { effort } => {
            // Same normalizer as every other effort funnel: empty /
            // "default" / "inherit" clear the daemon default (the CLI then
            // picks per model), canonical levels lowercase, unknown values
            // pass through for newer CLIs.
            let normalized = crate::project::normalize_claude_effort(effort.as_deref());
            {
                let mut guard = state.claude_config.write().await;
                guard.effort = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_claude_field(root, |cfg| {
                    cfg.effort = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist claude_code.effort to intendant.toml: {e}"
                    );
                }
            }
            state
                .bus
                .send(claude_config_changed_event(ClaudeConfigDelta {
                    effort: normalized.clone(),
                    effort_cleared: normalized.is_none(),
                    ..Default::default()
                }));
        }
        ControlMsg::SetClaudePermissionMode { mode } => {
            let normalized = crate::project::normalize_claude_permission_mode(mode);
            // Unknown values deliberately pass through to `--permission-mode`
            // (future CLI modes stay usable without an Intendant update), but
            // a typo would only surface at the NEXT spawn — warn at ingestion.
            if !crate::project::CLAUDE_PERMISSION_MODES.contains(&normalized.as_str()) {
                eprintln!(
                    "[control_plane] claude_code.permission_mode {normalized:?} is not a known mode; passing it to the CLI as-is (known: {})",
                    crate::project::CLAUDE_PERMISSION_MODES.join(", ")
                );
            }
            {
                let mut guard = state.claude_config.write().await;
                guard.permission_mode = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_claude_field(root, |cfg| {
                    cfg.permission_mode = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist claude_code.permission_mode to intendant.toml: {e}"
                    );
                }
            }
            state
                .bus
                .send(claude_config_changed_event(ClaudeConfigDelta {
                    permission_mode: Some(normalized),
                    ..Default::default()
                }));
        }
        ControlMsg::SetClaudeAllowedTools { tools } => {
            let normalized: Vec<String> = tools
                .iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
            {
                let mut guard = state.claude_config.write().await;
                guard.allowed_tools = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_claude_field(root, |cfg| {
                    cfg.allowed_tools = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist claude_code.allowed_tools to intendant.toml: {e}"
                    );
                }
            }
            state
                .bus
                .send(claude_config_changed_event(ClaudeConfigDelta {
                    allowed_tools: Some(normalized),
                    ..Default::default()
                }));
        }
        ControlMsg::SetKimiCommand { command } => {
            let normalized = normalize_kimi_command(Some(command));
            {
                let mut guard = state.kimi_config.write().await;
                guard.command = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_kimi_field(root, |cfg| {
                    cfg.command = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist kimi.command to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(kimi_config_changed_event(KimiConfigDelta {
                command: Some(normalized),
                ..Default::default()
            }));
        }
        ControlMsg::SetKimiModel { model } => {
            let normalized = model
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string);
            {
                let mut guard = state.kimi_config.write().await;
                guard.model = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_kimi_field(root, |cfg| cfg.model = normalized.clone()) {
                    eprintln!(
                        "[control_plane] failed to persist kimi.model to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(kimi_config_changed_event(KimiConfigDelta {
                model: normalized.clone(),
                model_cleared: normalized.is_none(),
                ..Default::default()
            }));
        }
        ControlMsg::SetKimiThinking { thinking } => {
            let normalized = crate::project::normalize_kimi_thinking(thinking.as_deref());
            {
                let mut guard = state.kimi_config.write().await;
                guard.thinking = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_kimi_field(root, |cfg| cfg.thinking = normalized.clone()) {
                    eprintln!(
                        "[control_plane] failed to persist kimi.thinking to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(kimi_config_changed_event(KimiConfigDelta {
                thinking: normalized.clone(),
                thinking_cleared: normalized.is_none(),
                ..Default::default()
            }));
        }
        ControlMsg::SetKimiPermissionMode { mode } => {
            let normalized = crate::project::normalize_kimi_permission_mode(mode);
            {
                let mut guard = state.kimi_config.write().await;
                guard.permission_mode = normalized.clone();
            }
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_kimi_field(root, |cfg| {
                    cfg.permission_mode = normalized.clone();
                }) {
                    eprintln!(
                        "[control_plane] failed to persist kimi.permission_mode to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(kimi_config_changed_event(KimiConfigDelta {
                permission_mode: Some(normalized),
                ..Default::default()
            }));
        }
        ControlMsg::SetKimiPlanMode { enabled } => {
            state.kimi_config.write().await.plan_mode = *enabled;
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_kimi_field(root, |cfg| cfg.plan_mode = *enabled) {
                    eprintln!(
                        "[control_plane] failed to persist kimi.plan_mode to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(kimi_config_changed_event(KimiConfigDelta {
                plan_mode: Some(*enabled),
                ..Default::default()
            }));
        }
        ControlMsg::SetKimiSwarmMode { enabled } => {
            state.kimi_config.write().await.swarm_mode = *enabled;
            if let Some(ref root) = state.project_root {
                if let Err(e) = persist_kimi_field(root, |cfg| cfg.swarm_mode = *enabled) {
                    eprintln!(
                        "[control_plane] failed to persist kimi.swarm_mode to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(kimi_config_changed_event(KimiConfigDelta {
                swarm_mode: Some(*enabled),
                ..Default::default()
            }));
        }
        ControlMsg::SetKimiAllowedTools { tools } => {
            let normalized = normalize_kimi_allowed_tools(tools.as_deref());
            state.kimi_config.write().await.allowed_tools = normalized.clone();
            if let Some(ref root) = state.project_root {
                if let Err(e) =
                    persist_kimi_field(root, |cfg| cfg.allowed_tools = normalized.clone())
                {
                    eprintln!(
                        "[control_plane] failed to persist kimi.allowed_tools to intendant.toml: {e}"
                    );
                }
            }
            state.bus.send(kimi_config_changed_event(KimiConfigDelta {
                allowed_tools: normalized.clone(),
                allowed_tools_cleared: normalized.is_none(),
                ..Default::default()
            }));
        }
        ControlMsg::ResumeSession { .. }
        | ControlMsg::RestartSession { .. }
        | ControlMsg::StopSession { .. }
        | ControlMsg::CancelFollowUp { .. } => {
            // Routed by the daemon loop; there is no persistent config state
            // to update here.
        }
        ControlMsg::ConfigureSessionAgent { .. } => {
            // Routed by the daemon loop because it persists per-session files
            // and external-session overlays.
        }
        ControlMsg::CreateBrowserWorkspace {
            url,
            label,
            provider,
            peer_id,
            owner_session_id,
            display_target,
            profile_dir,
            viewport,
            extension_archive_path,
            extension_archive_sha256,
            extension_archive_byte_length,
            extension_manifest_version,
            extension_version,
        } => {
            let request = crate::browser_workspace::CreateBrowserWorkspaceRequest {
                url: url.clone(),
                label: label.clone(),
                provider: provider.clone(),
                peer_id: peer_id.clone(),
                owner_session_id: owner_session_id.clone(),
                display_target: display_target.clone(),
                profile_dir: profile_dir.clone(),
                viewport: viewport.clone(),
                extension_archive_path: extension_archive_path.clone(),
                extension_archive_sha256: extension_archive_sha256.clone(),
                extension_archive_byte_length: *extension_archive_byte_length,
                extension_manifest_version: *extension_manifest_version,
                extension_version: extension_version.clone(),
                profile_template_archive_path: None,
                profile_template_archive_sha256: None,
                profile_template_archive_byte_length: None,
            };
            // This legacy bus message does not carry authenticated caller trust.
            // Do not infer owner authority from a display selector. macOS-bound
            // workspaces enter through the caller-aware MCP route.
            match crate::browser_workspace::create_workspace(request, &state.bus, None).await {
                Ok(_) => {}
                Err(err) => state.bus.send(AppEvent::BrowserWorkspaceChanged {
                    kind: "error".to_string(),
                    workspace: None,
                    workspace_id: None,
                    message: Some(err.to_string()),
                }),
            }
        }
        ControlMsg::CloseBrowserWorkspace {
            workspace_id,
            reason,
        } => match crate::browser_workspace::close_workspace(
            workspace_id,
            reason.clone(),
            &state.bus,
            None,
        )
        .await
        {
            Ok(workspace) => state.bus.send(AppEvent::BrowserWorkspaceChanged {
                kind: "closed".to_string(),
                workspace_id: Some(workspace.id.clone()),
                workspace: Some(workspace),
                message: None,
            }),
            Err(err) => state.bus.send(AppEvent::BrowserWorkspaceChanged {
                kind: "error".to_string(),
                workspace: None,
                workspace_id: Some(workspace_id.clone()),
                message: Some(err.to_string()),
            }),
        },
        ControlMsg::AcquireBrowserWorkspace {
            workspace_id,
            holder_id,
            holder_kind,
            note,
            force,
        } => {
            let request = crate::browser_workspace::AcquireBrowserWorkspaceRequest {
                workspace_id: workspace_id.clone(),
                holder_id: holder_id.clone(),
                holder_kind: holder_kind.clone(),
                note: note.clone(),
                force: *force,
            };
            match crate::browser_workspace::acquire_workspace(request, &state.bus).await {
                Ok(_) => {}
                Err(err) => state.bus.send(AppEvent::BrowserWorkspaceChanged {
                    kind: "error".to_string(),
                    workspace: None,
                    workspace_id: Some(workspace_id.clone()),
                    message: Some(err.to_string()),
                }),
            }
        }
        ControlMsg::ReleaseBrowserWorkspace {
            workspace_id,
            holder_id,
            note,
        } => {
            let request = crate::browser_workspace::ReleaseBrowserWorkspaceRequest {
                workspace_id: workspace_id.clone(),
                holder_id: holder_id.clone(),
                note: note.clone(),
            };
            match crate::browser_workspace::release_workspace(request, &state.bus).await {
                Ok(_) => {}
                Err(err) => state.bus.send(AppEvent::BrowserWorkspaceChanged {
                    kind: "error".to_string(),
                    workspace: None,
                    workspace_id: Some(workspace_id.clone()),
                    message: Some(err.to_string()),
                }),
            }
        }
        ControlMsg::GrantUserDisplay {
            display_id,
            agent_visible,
        } => {
            if display_id.is_some_and(crate::macos_monitor::reserved_id) {
                state.bus.send(AppEvent::PresenceLog {
                    message: crate::macos_monitor::UNSUPPORTED.into(),
                    level: Some(crate::types::LogLevel::Error),
                    turn: None,
                });
                return;
            }
            // Owned here (not by any frontend) so the display-control path
            // never depends on a rendering loop to process revokes/grants.
            // Historically this lived in the TUI's control handler, where a
            // grant/revoke dispatched to a web-only daemon had to wait
            // behind the WebTui render cadence — the asymmetric 60-second
            // lag on revoke that dashboard toggles experienced. Grant was
            // hitting the same code path but usually
            // appeared instant because the first grant typically arrives
            // before any web terminal connects; subsequent grants after
            // churn would have shown the same lag.
            let did = display_id.unwrap_or(0);
            // Wire absence means the pre-split message: share with the
            // agent. `Some(false)` is the dashboard's "View this machine"
            // — a private view that must never mint agent authority.
            let agent_visible = agent_visible.unwrap_or(true);
            // A manual owner grant supersedes any request-rail arrangement
            // (timed / this-session auto-revoke must not fire on it).
            crate::display_requests::registry().note_manual_grant();
            apply_user_display_grant(state, did, agent_visible, agent_visible).await;
        }
        ControlMsg::ResolveDisplayRequest {
            session_id,
            id,
            decision,
            duration,
        } => {
            resolve_display_request(
                state,
                crate::display_requests::registry(),
                session_id.as_deref(),
                *id,
                decision,
                duration.as_deref().unwrap_or(""),
            )
            .await;
        }
        ControlMsg::RevokeUserDisplay { display_id, note } => {
            if display_id.is_some_and(crate::macos_monitor::reserved_id) {
                state.bus.send(AppEvent::PresenceLog {
                    message: crate::macos_monitor::UNSUPPORTED.into(),
                    level: Some(crate::types::LogLevel::Error),
                    turn: None,
                });
                return;
            }
            let did = display_id.unwrap_or(0);
            {
                // Cleared unconditionally: the grant is a single per-daemon
                // flag, and dropping agent authority on any user-display
                // revoke (even of a private view that never set it) is the
                // fail-closed direction.
                let mut guard = state.autonomy.write().await;
                guard.user_display_granted = false;
            }
            state.bus.send(AppEvent::UserDisplayRevoked {
                display_id: did,
                note: note.clone(),
            });
        }
        _ => {} // Other control messages don't update shared state
    }
}

/// The single legitimate user-display mint: flip the autonomy guard (when
/// the grant carries computer-use reach) and announce the activation. The
/// direct `GrantUserDisplay` arm and the display-request rail's approve
/// path both come through here — derive, don't mirror.
///
/// `grant_cu_reach` is what separates the rail's "view" access from the
/// full grant: a view shares the display stream with the agent
/// (`agent_visible: true` activates capture + frames) while the guard —
/// the `computer_use::execute_actions` chokepoint's single input — stays
/// untouched, so CU input/screenshots against `user_session` remain denied.
async fn apply_user_display_grant(
    state: &ControlPlaneState,
    display_id: u32,
    agent_visible: bool,
    grant_cu_reach: bool,
) {
    if grant_cu_reach {
        // The autonomy guard is the single holder of the grant; runtime
        // children observe it via the env derivation at the spawn
        // boundary (agent_runner). A private view leaves the guard
        // untouched: viewing your own machine grants the agent nothing.
        let mut guard = state.autonomy.write().await;
        guard.user_display_granted = true;
    }
    state.bus.send(AppEvent::UserDisplayGranted {
        display_id,
        agent_visible,
    });
}

/// Resolve a pending display request: the owner's popup click arrived as
/// `ControlMsg::ResolveDisplayRequest`. Approve mints the grant through
/// [`apply_user_display_grant`] (the same path `GrantUserDisplay` takes)
/// and arms the duration's auto-revocation; deny/deny_session only update
/// the registry (cooldown / suppression). Every outcome is announced as
/// `DisplayRequestResolved` so dashboards drop the popup and the
/// attention chain clears. The registry is a parameter (`'static` because
/// the timed auto-revoke task holds it) — production passes the process
/// global; tests pass leaked isolated instances.
async fn resolve_display_request(
    state: &ControlPlaneState,
    registry: &'static crate::display_requests::DisplayRequestRegistry,
    session_id: Option<&str>,
    id: u64,
    decision: &str,
    duration: &str,
) {
    use crate::display_requests::{
        self, DisplayGrantDuration, DisplayRequestDecision, ResolveAction,
        DISPLAY_REQUEST_TIMED_GRANT_SECS,
    };

    let Some(decision) = DisplayRequestDecision::parse(decision) else {
        eprintln!("[control_plane] ignoring resolve_display_request with invalid decision {decision:?} (expected approve/deny/deny_session)");
        return;
    };
    let Some(duration) = DisplayGrantDuration::parse(duration) else {
        eprintln!("[control_plane] ignoring resolve_display_request with invalid duration {duration:?} (expected this_session/15m/until_revoked)");
        return;
    };
    let session_key = display_requests::session_key(session_id);
    let action = match registry.resolve(
        &session_key,
        id,
        decision,
        duration,
        display_requests::now_unix_ms(),
    ) {
        Ok(action) => action,
        Err(_) => {
            // Already resolved / timed out / never existed: nothing to
            // mint, nothing to announce (the earlier resolution already
            // cleared the popup).
            state.bus.send(AppEvent::PresenceLog {
                message: format!(
                    "[display-request] resolution for {session_key}#{id} ignored: not pending"
                ),
                level: Some(crate::types::LogLevel::Detail),
                turn: None,
            });
            return;
        }
    };

    let event_session_id = session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    match action {
        ResolveAction::MintGrant {
            access,
            duration,
            grant_token,
        } => {
            let grant_cu_reach = access == display_requests::DisplayRequestAccess::ViewAndControl;
            apply_user_display_grant(state, 0, true, grant_cu_reach).await;
            // Foreground the freshly shared display in connected
            // dashboards — the user just granted it; show them what the
            // agent now sees (the shared-view presentation rail).
            state.bus.send(AppEvent::SharedView {
                session_id: event_session_id.clone(),
                action: "show".to_string(),
                display_target: Some("user_session".to_string()),
                display_id: Some(0),
                reason: None,
                region: None,
                note: Some("display request approved".to_string()),
            });
            if duration == DisplayGrantDuration::Timed {
                // Auto-revocation goes through the EXISTING revoke path
                // (guard clear + UserDisplayRevoked) via the bus; the
                // compare-and-take on the token means a manual grant or
                // revoke in the meantime disarms this timer.
                let bus = state.bus.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(
                        DISPLAY_REQUEST_TIMED_GRANT_SECS,
                    ))
                    .await;
                    if let Some(display_id) = registry.take_grant_if_current(grant_token) {
                        bus.send(AppEvent::ControlCommand(ControlMsg::RevokeUserDisplay {
                            display_id: Some(display_id),
                            note: Some("15-minute display request grant expired".to_string()),
                        }));
                    }
                });
            }
            state.bus.send(AppEvent::PresenceLog {
                message: format!(
                    "[display-request] approved for {session_key}#{id}: {} ({})",
                    access.as_str(),
                    duration.as_str()
                ),
                level: Some(crate::types::LogLevel::Info),
                turn: None,
            });
            state.bus.send(AppEvent::DisplayRequestResolved {
                session_id: event_session_id,
                id,
                outcome: "approved".to_string(),
                access: Some(access.as_str().to_string()),
                duration: Some(duration.as_str().to_string()),
            });
        }
        ResolveAction::NoGrant => {
            let outcome = match decision {
                DisplayRequestDecision::Deny => "denied",
                DisplayRequestDecision::DenyForSession => "denied_for_session",
                DisplayRequestDecision::Approve => unreachable!("approve always mints"),
            };
            state.bus.send(AppEvent::PresenceLog {
                message: format!("[display-request] {outcome} for {session_key}#{id}"),
                level: Some(crate::types::LogLevel::Info),
                turn: None,
            });
            state.bus.send(AppEvent::DisplayRequestResolved {
                session_id: event_session_id,
                id,
                outcome: outcome.to_string(),
                access: None,
                duration: None,
            });
        }
    }
}

/// Normalize a list of names (extension IDs, MCP server names, etc.): trim
/// whitespace, drop empty entries, dedupe while preserving order.
#[allow(dead_code)]
fn normalize_name_list(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let s = trimmed.to_string();
        if !out.iter().any(|existing| existing == &s) {
            out.push(s);
        }
    }
    out
}

/// Drop blank entries and duplicates (case-preserving but order-preserving)
/// so the persisted TOML + the broadcast event both reflect a clean list.
fn normalize_writable_roots(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let s = trimmed.to_string();
        if !out.iter().any(|existing| existing == &s) {
            out.push(s);
        }
    }
    out
}

/// Delta describing which Codex config fields changed. Everything defaults
/// to "unchanged" so callers can populate only the field they touched.
#[derive(Debug, Default)]
struct CodexConfigDelta {
    command: Option<String>,
    managed_command: Option<String>,
    managed_command_cleared: bool,
    sandbox: Option<String>,
    approval_policy: Option<String>,
    model: Option<String>,
    model_cleared: bool,
    reasoning_effort: Option<String>,
    reasoning_effort_cleared: bool,
    service_tier: Option<String>,
    service_tier_cleared: bool,
    web_search: Option<bool>,
    network_access: Option<bool>,
    writable_roots: Option<Vec<String>>,
    managed_context: Option<String>,
    context_archive: Option<String>,
}

fn codex_config_changed_event(delta: CodexConfigDelta) -> AppEvent {
    AppEvent::CodexConfigChanged {
        command: delta.command,
        managed_command: delta.managed_command,
        managed_command_cleared: delta.managed_command_cleared,
        sandbox: delta.sandbox,
        approval_policy: delta.approval_policy,
        model: delta.model,
        model_cleared: delta.model_cleared,
        reasoning_effort: delta.reasoning_effort,
        reasoning_effort_cleared: delta.reasoning_effort_cleared,
        service_tier: delta.service_tier,
        service_tier_cleared: delta.service_tier_cleared,
        web_search: delta.web_search,
        network_access: delta.network_access,
        writable_roots: delta.writable_roots,
        managed_context: delta.managed_context,
        context_archive: delta.context_archive,
    }
}

fn normalize_codex_command(input: Option<&str>) -> String {
    let trimmed = input.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        "codex".to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_kimi_command(input: Option<&str>) -> String {
    let trimmed = input.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        "kimi".to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_kimi_allowed_tools(input: Option<&[String]>) -> Option<Vec<String>> {
    input.map(|tools| {
        let mut normalized = Vec::new();
        for tool in tools {
            let tool = tool.trim();
            if !tool.is_empty() && !normalized.iter().any(|candidate| candidate == tool) {
                normalized.push(tool.to_string());
            }
        }
        normalized
    })
}

/// Re-read `intendant.toml`, apply a closure to the `[agent.codex]` section,
/// and save. Re-reading (rather than mutating a cached config) is the
/// simplest way to avoid stepping on concurrent writes from other parts of
/// the daemon. Mirrors `persist_external_agent` below.
fn persist_codex_field<F>(
    project_root: &std::path::Path,
    mutate: F,
) -> Result<(), crate::error::CallerError>
where
    F: FnOnce(&mut crate::project::CodexConfig),
{
    let mut proj = crate::project::Project::from_root(project_root.to_path_buf())?;
    mutate(&mut proj.config.agent.codex);
    proj.save_config()
}

fn persist_claude_field<F>(
    project_root: &std::path::Path,
    mutate: F,
) -> Result<(), crate::error::CallerError>
where
    F: FnOnce(&mut crate::project::ClaudeCodeConfig),
{
    let mut proj = crate::project::Project::from_root(project_root.to_path_buf())?;
    mutate(&mut proj.config.agent.claude_code);
    proj.save_config()
}

fn persist_kimi_field<F>(
    project_root: &std::path::Path,
    mutate: F,
) -> Result<(), crate::error::CallerError>
where
    F: FnOnce(&mut crate::project::KimiConfig),
{
    let mut proj = crate::project::Project::from_root(project_root.to_path_buf())?;
    mutate(&mut proj.config.agent.kimi);
    proj.save_config()
}

/// Delta describing which Claude Code config fields changed. Mirrors
/// `CodexConfigDelta`; `Option::None` across the board means "no change".
#[derive(Debug, Default)]
struct ClaudeConfigDelta {
    model: Option<String>,
    model_cleared: bool,
    effort: Option<String>,
    effort_cleared: bool,
    permission_mode: Option<String>,
    allowed_tools: Option<Vec<String>>,
}

fn claude_config_changed_event(delta: ClaudeConfigDelta) -> AppEvent {
    AppEvent::ClaudeConfigChanged {
        model: delta.model,
        model_cleared: delta.model_cleared,
        effort: delta.effort,
        effort_cleared: delta.effort_cleared,
        permission_mode: delta.permission_mode,
        allowed_tools: delta.allowed_tools,
    }
}

#[derive(Debug, Default)]
struct KimiConfigDelta {
    command: Option<String>,
    model: Option<String>,
    model_cleared: bool,
    thinking: Option<String>,
    thinking_cleared: bool,
    permission_mode: Option<String>,
    plan_mode: Option<bool>,
    swarm_mode: Option<bool>,
    allowed_tools: Option<Vec<String>>,
    allowed_tools_cleared: bool,
}

fn kimi_config_changed_event(delta: KimiConfigDelta) -> AppEvent {
    AppEvent::KimiConfigChanged {
        command: delta.command,
        model: delta.model,
        model_cleared: delta.model_cleared,
        thinking: delta.thinking,
        thinking_cleared: delta.thinking_cleared,
        permission_mode: delta.permission_mode,
        plan_mode: delta.plan_mode,
        swarm_mode: delta.swarm_mode,
        allowed_tools: delta.allowed_tools,
        allowed_tools_cleared: delta.allowed_tools_cleared,
    }
}

/// Re-read intendant.toml, update `[agent] default_backend`, and save
/// it back. Re-reading (instead of caching a mutable ProjectConfig) is
/// the simplest way to avoid races with other writers to the TOML.
fn persist_external_agent(
    project_root: &std::path::Path,
    backend: Option<&str>,
) -> Result<(), crate::error::CallerError> {
    let mut proj = crate::project::Project::from_root(project_root.to_path_buf())?;
    proj.config.agent.default_backend = backend.map(|s| s.to_string());
    proj.save_config()
}

/// Re-read intendant.toml, set one `[approval]` category rule, and save it
/// back. Re-reading (rather than mutating a cached config) avoids racing
/// concurrent writers to the TOML. Mirrors `persist_external_agent`.
fn persist_approval_rule(
    project_root: &std::path::Path,
    category: &str,
    rule: crate::autonomy::ApprovalRule,
) -> Result<(), crate::error::CallerError> {
    let mut proj = crate::project::Project::from_root(project_root.to_path_buf())?;
    proj.config.approval.set_rule_by_name(category, rule);
    proj.save_config()
}
