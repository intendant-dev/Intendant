//! External thread actions: codex fork/undo/rename and side threads,
//! subagent state emits, and the thread-action dispatcher.

use crate::event::{self, AppEvent, EventBus};
use crate::external_agent;
use crate::project::{self, Project};
use crate::types;
use crate::{
    drain_external_agent_events, emit_child_turn_complete, emit_child_turn_complete_for_session,
    emit_external_session_identity, external_agent_log_source, external_tool_failure_content,
    external_tool_preview_text, unanswered_question_answers, user_question_preview, DrainOutcome,
    ExternalDiffDeltaTracker, LoopStats, PendingRuntimeSteer, UserTurnRevisionState,
};
use crate::{platform, provider};
use crate::{slog, DrainConfig};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub(crate) struct CodexThreadActionDedupe {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl CodexThreadActionDedupe {
    const MAX_SEEN: usize = 512;

    pub(crate) fn mark_seen(&mut self, request_id: &str) -> bool {
        if self.seen.contains(request_id) {
            return false;
        }
        let request_id = request_id.to_string();
        self.seen.insert(request_id.clone());
        self.order.push_back(request_id);
        while self.order.len() > Self::MAX_SEEN {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }
}

pub(crate) fn forked_thread_id_from_message(message: &str) -> Option<String> {
    message
        .strip_prefix("forked into thread ")
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "(unknown)")
        .map(str::to_string)
}

pub(crate) enum ExternalThreadActionEffect {
    None,
    SideTurnStarted {
        parent_thread_id: String,
        child_thread_id: String,
        prompt: Option<String>,
    },
    SideTurnClosed {
        child_thread_id: String,
    },
}

pub(crate) fn side_thread_ids_from_message(message: &str) -> Option<(String, String)> {
    let rest = message.strip_prefix("side conversation started in thread ")?;
    let (child, parent) = rest.split_once(" from parent ")?;
    let child = child.trim();
    let parent = parent.trim();
    if child.is_empty() || parent.is_empty() {
        return None;
    }
    Some((parent.to_string(), child.to_string()))
}

pub(crate) fn fork_session_name_from_params(params: &serde_json::Value) -> Option<String> {
    params
        .get("name")
        .or_else(|| params.get("title"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn external_thread_rename_name_from_result(
    backend: &external_agent::AgentBackend,
    params: &serde_json::Value,
    message: &str,
) -> Option<String> {
    fork_session_name_from_params(params).or_else(|| {
        let prefix = match backend {
            external_agent::AgentBackend::Codex => "Codex thread renamed to ",
            external_agent::AgentBackend::Kimi => "Kimi session renamed to ",
            external_agent::AgentBackend::ClaudeCode => "Claude Code session renamed to ",
            external_agent::AgentBackend::Pi => "Pi session renamed to ",
            external_agent::AgentBackend::Agy => return None,
        };
        message
            .strip_prefix(prefix)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
    })
}

#[cfg(test)]
pub(crate) fn codex_thread_rename_name_from_result(
    params: &serde_json::Value,
    message: &str,
) -> Option<String> {
    external_thread_rename_name_from_result(&external_agent::AgentBackend::Codex, params, message)
}

fn persist_external_thread_rename_overlay(
    home: &Path,
    backend: &external_agent::AgentBackend,
    session_id: Option<&str>,
    params: &serde_json::Value,
    message: &str,
) -> Result<Option<String>, String> {
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let Some(name) = external_thread_rename_name_from_result(backend, params, message) else {
        return Ok(None);
    };
    crate::session_names::rename_session(home, backend.as_short_str(), session_id, &name).map(Some)
}

#[cfg(test)]
pub(crate) fn persist_codex_thread_rename_overlay(
    home: &Path,
    session_id: Option<&str>,
    params: &serde_json::Value,
    message: &str,
) -> Result<Option<String>, String> {
    persist_external_thread_rename_overlay(
        home,
        &external_agent::AgentBackend::Codex,
        session_id,
        params,
        message,
    )
}

pub(crate) fn codex_thread_action_capabilities() -> Vec<String> {
    [
        "compact",
        "fast",
        "fork",
        "side",
        "side-close",
        "undo",
        "review",
        "rename",
        "goal",
        "goal-set",
        "goal-edit",
        "goal-get",
        "goal-clear",
        "goal-pause",
        "goal-resume",
        "goal-complete",
        "goal-budget-limited",
        "memory-reset",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

pub(crate) fn codex_service_tier_is_fast(service_tier: Option<&str>) -> bool {
    service_tier
        .map(str::trim)
        .filter(|tier| !tier.is_empty())
        .is_some_and(|tier| {
            tier.eq_ignore_ascii_case(external_agent::codex::CODEX_FAST_SERVICE_TIER)
                || tier.eq_ignore_ascii_case("fast")
        })
}

pub(crate) fn codex_service_tier_value(service_tier: Option<&str>) -> Option<String> {
    project::normalize_codex_service_tier(service_tier)
        .filter(|tier| !project::codex_service_tier_is_standard_clear(tier))
}

pub(crate) fn codex_external_session_capabilities(
    project: &Project,
    service_tier: Option<&str>,
) -> types::SessionCapabilities {
    types::SessionCapabilities {
        follow_up: true,
        steer: true,
        interrupt: true,
        thread_actions: codex_thread_action_capabilities(),
        codex_thread_actions: codex_thread_action_capabilities(),
        codex_managed_context: Some(project::normalize_codex_managed_context(
            &project.config.agent.codex.managed_context,
        )),
        codex_sandbox: Some(project::normalize_sandbox_mode(
            &project.config.agent.codex.sandbox,
        )),
        codex_approval_policy: Some(project::normalize_approval_policy(
            &project.config.agent.codex.approval_policy,
        )),
        codex_context_archive: Some(project::normalize_codex_context_archive(
            &project.config.agent.codex.context_archive,
        )),
        // Report what this session actually spawns: managed sessions
        // resolve to `managed_command` (the Intendant-aware fork) when set.
        codex_command: Some(project.config.agent.codex.effective_command(
            project::codex_managed_context_enabled(&project.config.agent.codex.managed_context),
        )),
        codex_fast_mode: Some(codex_service_tier_is_fast(service_tier)),
        codex_service_tier: codex_service_tier_value(service_tier),
    }
}

pub(crate) fn emit_codex_session_capabilities_for_project(
    bus: &EventBus,
    session_id: Option<&str>,
    project: &Project,
    service_tier: Option<&str>,
) {
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    bus.send(AppEvent::SessionCapabilities {
        session_id: session_id.to_string(),
        capabilities: codex_external_session_capabilities(project, service_tier),
    });
}

pub(crate) fn codex_drain_session_capabilities(
    config: &DrainConfig<'_>,
    service_tier: Option<&str>,
) -> types::SessionCapabilities {
    let launch = crate::session_config::read_log_dir_config(config.log_dir);
    let effective_service_tier = service_tier.or_else(|| {
        launch
            .as_ref()
            .and_then(|cfg| cfg.codex_service_tier.as_deref())
    });
    types::SessionCapabilities {
        follow_up: true,
        steer: true,
        interrupt: true,
        thread_actions: codex_thread_action_capabilities(),
        codex_thread_actions: codex_thread_action_capabilities(),
        codex_managed_context: launch
            .as_ref()
            .and_then(|cfg| cfg.codex_managed_context.clone()),
        codex_sandbox: launch.as_ref().and_then(|cfg| cfg.codex_sandbox.clone()),
        codex_approval_policy: launch
            .as_ref()
            .and_then(|cfg| cfg.codex_approval_policy.clone()),
        codex_context_archive: launch
            .as_ref()
            .and_then(|cfg| cfg.codex_context_archive.clone()),
        codex_command: launch.as_ref().and_then(|cfg| cfg.agent_command.clone()),
        codex_fast_mode: Some(codex_service_tier_is_fast(effective_service_tier)),
        codex_service_tier: codex_service_tier_value(effective_service_tier),
    }
}

pub(crate) fn persist_codex_service_tier_for_drain(
    config: &DrainConfig<'_>,
    session_id: Option<&str>,
    service_tier: Option<&str>,
) {
    let mut launch = crate::session_config::read_log_dir_config(config.log_dir).unwrap_or_default();
    if launch.source.is_none() {
        launch.source = Some("codex".to_string());
    }
    launch.codex_service_tier = codex_service_tier_value(service_tier);
    if let Err(e) = crate::session_config::write_log_dir_config(config.log_dir, &launch) {
        slog(config.session_log, |l| {
            l.debug(&format!("Persist Codex service tier failed: {e}"))
        });
    }

    let home = crate::platform::home_dir();
    for id in [
        session_id,
        config.session_id.as_deref(),
        config.alias_session_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|id| !id.is_empty())
    {
        if let Err(e) = crate::session_config::write_external_overlay(&home, "codex", id, &launch) {
            slog(config.session_log, |l| {
                l.debug(&format!(
                    "Persist Codex service tier overlay for {} failed: {e}",
                    short_external_session_id(id)
                ))
            });
        }
    }
}

pub(crate) fn emit_codex_session_capabilities_for_drain(
    config: &DrainConfig<'_>,
    session_id: Option<&str>,
    service_tier: Option<&str>,
) {
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    config.bus.send(AppEvent::SessionCapabilities {
        session_id: session_id.to_string(),
        capabilities: codex_drain_session_capabilities(config, service_tier),
    });
}

/// The `goal*` op family served by the shared wrapper-level
/// `external_agent::GoalEngine` — advertised identically by every host
/// that runs the engine (the Claude Code adapter, the native session
/// loop) so frontends see one goal dialect.
pub(crate) const GOAL_THREAD_ACTION_OPS: [&str; 9] = [
    "goal",
    "goal-set",
    "goal-edit",
    "goal-get",
    "goal-clear",
    "goal-pause",
    "goal-resume",
    "goal-complete",
    "goal-budget-limited",
];

/// Kimi's native goal API supports completion and enforced budget limits, but
/// has no direct "mark budget-limited" transition. Exhausted native limits
/// instead produce `blocked` plus reached/over-budget facts, which the adapter
/// derives to the universal display status without advertising a fake setter.
pub(crate) const KIMI_GOAL_THREAD_ACTION_OPS: [&str; 8] = [
    "goal",
    "goal-set",
    "goal-edit",
    "goal-get",
    "goal-clear",
    "goal-pause",
    "goal-resume",
    "goal-complete",
];

/// Kimi operations that its server can scope to an in-process child agent.
/// This is the single capability/routing allow-list for both `:btw` sides
/// and native Kimi subagents. Side teardown is relation-specific and is
/// added by `kimi_child_thread_action_capabilities`.
pub(crate) const KIMI_CHILD_THREAD_ACTION_OPS: [&str; 4] =
    ["context-clear", "tools", "tools-set", "tools-all"];

pub(crate) fn kimi_child_thread_action_allowed(op: &str, relationship: &str) -> bool {
    let op = op.trim().to_ascii_lowercase().replace('_', "-");
    KIMI_CHILD_THREAD_ACTION_OPS.contains(&op.as_str())
        || (relationship == "side" && op == "side-close")
}

pub(crate) fn kimi_child_thread_action_capabilities(relationship: &str) -> Vec<String> {
    let mut actions = KIMI_CHILD_THREAD_ACTION_OPS
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    if relationship == "side" {
        actions.push("side-close".to_string());
    }
    actions
}

pub(crate) fn goal_thread_action_op(op: &str) -> bool {
    op == "goal" || op.starts_with("goal-")
}

/// Budget currency for goal engines: fresh tokens = uncached input +
/// output. Cache reads are excluded so a budget measures real work, not
/// re-reads — the same currency the Claude Code wrapper engine uses.
pub(crate) fn goal_fresh_tokens(usage: &provider::TokenUsage) -> u64 {
    usage
        .prompt_tokens
        .saturating_sub(usage.cached_tokens)
        .saturating_add(usage.completion_tokens)
}

/// Thread actions the Claude Code adapter supports: `compact` dispatches a
/// native `/compact` user message through `ClaudeCodeAgent::thread_action`;
/// `fork` respawns a resumed process with `--fork-session` via the drain's
/// `ForkHandling::RespawnResume` path; `side` (`/btw`) rides the same
/// respawn with the side boundary + question as the child's first prompt
/// (CC's native `/btw` is interactive-only — over stream-json the CLI
/// answers with a synthetic "isn't available in this environment" result,
/// probed on 2.1.206); the `goal*` family runs the wrapper-level goal
/// engine (adapter-owned state riding the universal
/// `GoalUpdated`/`GoalCleared` rails); `model` / `permission-mode`
/// reconfigure the RUNNING process live via `set_model` /
/// `set_permission_mode` control requests (verified on CC 2.1.201).
pub(crate) fn claude_code_thread_action_capabilities() -> Vec<String> {
    ["compact", "fork", "side"]
        .into_iter()
        .chain(GOAL_THREAD_ACTION_OPS)
        .chain(["model", "permission-mode"])
        .map(str::to_string)
        .collect()
}

/// Kimi's server API exposes native session lifecycle, goal, and live profile
/// controls beyond the common external-agent surface.
pub(crate) fn kimi_thread_action_capabilities() -> Vec<String> {
    [
        "compact",
        "fork",
        "side",
        "side-close",
        "undo",
        "rename",
        "archive",
        "restore",
        "review",
        "fast",
    ]
    .into_iter()
    .chain(KIMI_CHILD_THREAD_ACTION_OPS)
    .chain(KIMI_GOAL_THREAD_ACTION_OPS)
    .chain([
        "model",
        "thinking",
        "permission-mode",
        "plan-mode",
        "swarm-mode",
        "tasks",
        "task-output",
        "task-cancel",
        "models",
    ])
    .map(str::to_string)
    .collect()
}

/// Pi RPC exposes native compaction, abort/steer, live model and thinking
/// controls, plus durable session resume. Fork and side sessions use the
/// common respawn-resume rail with Pi's `--fork` support.
pub(crate) fn pi_thread_action_capabilities() -> Vec<String> {
    ["compact", "fork", "side", "rename", "model", "thinking"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// Capabilities of the primary NATIVE session: follow-up turns, mid-turn
/// steering (the context-injection queue), interrupts, and the `goal*`
/// family served by the shared `GoalEngine` running in the presence loop.
/// The Codex-specific knobs stay unset so frontends keep those controls
/// hidden.
pub(crate) fn native_session_capabilities() -> types::SessionCapabilities {
    types::SessionCapabilities {
        follow_up: true,
        steer: true,
        interrupt: true,
        thread_actions: GOAL_THREAD_ACTION_OPS
            .into_iter()
            .map(str::to_string)
            .collect(),
        codex_thread_actions: Vec::new(),
        codex_managed_context: None,
        codex_sandbox: None,
        codex_approval_policy: None,
        codex_context_archive: None,
        codex_command: None,
        codex_fast_mode: None,
        codex_service_tier: None,
    }
}

pub(crate) fn emit_native_session_capabilities(bus: &EventBus, session_id: Option<&str>) {
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    bus.send(AppEvent::SessionCapabilities {
        session_id: session_id.to_string(),
        capabilities: native_session_capabilities(),
    });
}

/// Capabilities of a supervised Claude Code session: follow-up turns,
/// native mid-turn steering (a user message written mid-turn is absorbed
/// into the running turn), and native interrupts (stream-json
/// `control_request`). The Codex-specific knobs stay unset so frontends
/// keep those controls hidden.
pub(crate) fn claude_code_external_session_capabilities() -> types::SessionCapabilities {
    types::SessionCapabilities {
        follow_up: true,
        steer: true,
        interrupt: true,
        thread_actions: claude_code_thread_action_capabilities(),
        codex_thread_actions: Vec::new(),
        codex_managed_context: None,
        codex_sandbox: None,
        codex_approval_policy: None,
        codex_context_archive: None,
        codex_command: None,
        codex_fast_mode: None,
        codex_service_tier: None,
    }
}

pub(crate) fn emit_claude_code_session_capabilities(bus: &EventBus, session_id: Option<&str>) {
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    bus.send(AppEvent::SessionCapabilities {
        session_id: session_id.to_string(),
        capabilities: claude_code_external_session_capabilities(),
    });
}

pub(crate) fn kimi_external_session_capabilities() -> types::SessionCapabilities {
    types::SessionCapabilities {
        follow_up: true,
        steer: true,
        interrupt: true,
        thread_actions: kimi_thread_action_capabilities(),
        codex_thread_actions: Vec::new(),
        codex_managed_context: None,
        codex_sandbox: None,
        codex_approval_policy: None,
        codex_context_archive: None,
        codex_command: None,
        codex_fast_mode: None,
        codex_service_tier: None,
    }
}

pub(crate) fn emit_kimi_session_capabilities(bus: &EventBus, session_id: Option<&str>) {
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    bus.send(AppEvent::SessionCapabilities {
        session_id: session_id.to_string(),
        capabilities: kimi_external_session_capabilities(),
    });
}

pub(crate) fn pi_external_session_capabilities() -> types::SessionCapabilities {
    types::SessionCapabilities {
        follow_up: true,
        steer: true,
        interrupt: true,
        thread_actions: pi_thread_action_capabilities(),
        codex_thread_actions: Vec::new(),
        codex_managed_context: None,
        codex_sandbox: None,
        codex_approval_policy: None,
        codex_context_archive: None,
        codex_command: None,
        codex_fast_mode: None,
        codex_service_tier: None,
    }
}

pub(crate) fn emit_agy_session_capabilities(bus: &EventBus, session_id: Option<&str>) {
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    bus.send(AppEvent::SessionCapabilities {
        session_id: session_id.to_string(),
        capabilities: types::SessionCapabilities {
            follow_up: true,
            interrupt: true,
            ..Default::default()
        },
    });
}

pub(crate) fn emit_pi_session_capabilities(bus: &EventBus, session_id: Option<&str>) {
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    bus.send(AppEvent::SessionCapabilities {
        session_id: session_id.to_string(),
        capabilities: pi_external_session_capabilities(),
    });
}

pub(crate) fn side_session_prompt_from_params(params: &serde_json::Value) -> Option<String> {
    ["prompt", "question", "message", "text", "task"]
        .iter()
        .find_map(|key| params.get(*key).and_then(|v| v.as_str()))
        .or_else(|| params.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn side_child_thread_id_from_params(params: &serde_json::Value) -> Option<String> {
    params
        .get("threadId")
        .or_else(|| params.get("thread_id"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// Ops served by the respawn path on `ForkHandling::RespawnResume`
/// backends: `fork` respawns bare; `side`/`btw` respawns with the side
/// boundary + question as the child's first prompt.
pub(crate) fn respawn_resume_thread_action_op(op: &str) -> bool {
    matches!(op, "fork" | "side" | "btw")
}

/// Marker line separating the side-conversation contract from the
/// operator's question in a respawned side child's first prompt.
/// `side_respawn_display_task` splits on it to recover the bare question
/// for display surfaces; the child still receives the full prologue.
const SIDE_QUESTION_MARKER: &str = "The side question:";

/// Prologue of a respawned side conversation's first prompt: the
/// backend-neutral side contract (shared verbatim with Codex's in-process
/// side threads) plus the question marker.
fn side_respawn_prologue() -> String {
    format!(
        "{}\n\n{SIDE_QUESTION_MARKER}\n",
        external_agent::SIDE_CONVERSATION_CONTRACT
    )
}

/// First prompt of a respawned side conversation: contract + question.
pub(crate) fn side_respawn_prompt(question: &str) -> String {
    format!("{}{question}", side_respawn_prologue())
}

/// Recover the bare side question from a respawn-composed first prompt, for
/// display surfaces (session meta, `SessionStarted`). `None` when the task
/// is not one — the match is exact-prefix, so an arbitrary task can never
/// be mistaken for a side prompt.
pub(crate) fn side_respawn_display_task(task: &str) -> Option<String> {
    task.strip_prefix(&side_respawn_prologue())
        .map(|question| question.trim().to_string())
        .filter(|question| !question.is_empty())
}

/// Build the shared respawn `ControlMsg` for `fork`/`side` on backends
/// without an in-process fork, returning `(success, outcome message)`.
/// Both dispatch sites (the drain handler and the presence loop's inline
/// mirror) call this so the two stay in sync by construction.
pub(crate) fn respawn_resume_thread_action(
    bus: &EventBus,
    agent_name: &str,
    thread_id: Option<String>,
    op: &str,
    params: &serde_json::Value,
    project_root: &std::path::Path,
    agent_command: Option<String>,
) -> (bool, String) {
    let Some(parent_thread_id) = thread_id else {
        return (
            false,
            format!("{op} needs a native session id — run a turn in this session first"),
        );
    };
    let side = op != "fork";
    let task = if side {
        let Some(prompt) = side_session_prompt_from_params(params) else {
            return (false, format!("Usage: /{op} <question>"));
        };
        Some(side_respawn_prompt(&prompt))
    } else {
        None
    };
    bus.send(AppEvent::ControlCommand(event::ControlMsg::ResumeSession {
        source: agent_name.to_string(),
        session_id: parent_thread_id.clone(),
        resume_id: Some(parent_thread_id.clone()),
        project_root: Some(project_root.to_string_lossy().to_string()),
        task,
        direct: Some(true),
        attachments: Vec::new(),
        fork: true,
        relationship_kind: side.then(|| "side".to_string()),
        auto_attach: false,
        agent_command,
        codex_sandbox: None,
        codex_approval_policy: None,
        codex_managed_context: None,
        codex_context_archive: None,
    }));
    let message = if side {
        format!(
            "side conversation forking thread {} — it answers in its own session window",
            short_external_session_id(&parent_thread_id)
        )
    } else {
        format!(
            "forking thread {} — the fork announces its own session id on its first turn",
            short_external_session_id(&parent_thread_id)
        )
    };
    (true, message)
}

pub(crate) fn thread_id_from_action_params(params: &serde_json::Value) -> Option<String> {
    params
        .pointer("/thread/id")
        .and_then(|value| value.as_str())
        .or_else(|| params.pointer("/threadId").and_then(|value| value.as_str()))
        .or_else(|| {
            params
                .pointer("/thread_id")
                .and_then(|value| value.as_str())
        })
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

pub(crate) fn thread_action_params_with_thread_id(
    op: &str,
    params: serde_json::Value,
    thread_id: Option<&str>,
) -> serde_json::Value {
    if thread_id_from_action_params(&params).is_some() {
        return params;
    }

    let Some(thread_id) = thread_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return params;
    };

    match params {
        serde_json::Value::Object(mut obj) => {
            obj.insert(
                "threadId".to_string(),
                serde_json::Value::String(thread_id.to_string()),
            );
            serde_json::Value::Object(obj)
        }
        serde_json::Value::Null => serde_json::json!({ "threadId": thread_id }),
        serde_json::Value::String(prompt) if matches!(op, "side" | "btw") => {
            serde_json::json!({
                "threadId": thread_id,
                "prompt": prompt,
            })
        }
        other => other,
    }
}

pub(crate) fn thread_action_params_for_target(
    op: &str,
    params: serde_json::Value,
    target_session_id: &Option<String>,
    config: &DrainConfig<'_>,
) -> serde_json::Value {
    if thread_id_from_action_params(&params).is_some() {
        return params;
    }

    let target = target_session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or(config.session_id.as_deref());
    let thread_id = target.map(|target| {
        let names_this_conversation = config.session_id.as_deref() == Some(target)
            || config.alias_session_id.as_deref() == Some(target);
        if names_this_conversation {
            // The action targets this conversation (by either of its names);
            // the backend thread id is authoritative when the caller supplied
            // it. Without one, fall back to the legacy alias→session mapping
            // (correct for paths where `session_id` is the thread id).
            if let Some(backend_thread_id) = config.backend_thread_id.as_deref() {
                backend_thread_id
            } else if config.alias_session_id.as_deref() == Some(target) {
                config.session_id.as_deref().unwrap_or(target)
            } else {
                target
            }
        } else {
            target
        }
    });

    thread_action_params_with_thread_id(op, params, thread_id)
}

pub(crate) fn emit_session_relationship(
    bus: &EventBus,
    parent_session_id: Option<&str>,
    child_session_id: &str,
    relationship: &str,
    ephemeral: bool,
) {
    let Some(parent_session_id) = parent_session_id.map(str::trim).filter(|id| !id.is_empty())
    else {
        return;
    };
    if parent_session_id == child_session_id {
        return;
    }
    bus.send(AppEvent::SessionRelationship {
        parent_session_id: parent_session_id.to_string(),
        child_session_id: child_session_id.to_string(),
        relationship: relationship.to_string(),
        ephemeral,
    });
}

pub(crate) fn emit_external_fork_session_name(
    bus: &EventBus,
    backend: &external_agent::AgentBackend,
    child_id: &str,
    params: &serde_json::Value,
) {
    let Some(name) = fork_session_name_from_params(params) else {
        return;
    };
    bus.send(AppEvent::ControlCommand(event::ControlMsg::RenameSession {
        source: Some(backend.as_short_str().to_string()),
        session_id: child_id.to_string(),
        backend_session_id: Some(child_id.to_string()),
        name,
    }));
}

fn clear_fork_staging_and_lineage(config: &mut crate::session_config::SessionAgentConfig) {
    config.forked_from = None;
    config.fork_relationship = None;
    config.fork_anchor = None;
    config.codex_fork_rollout_path = None;
    config.codex_fork_rollback_turns = None;
    config.codex_fork_rollback_item_id = None;
    config.codex_fork_rollback_position = None;
    config.kimi_fork_rollback_turns = None;
    config.kimi_fork_expected_horizon = None;
}

fn current_external_launch_config(
    agent: &dyn external_agent::ExternalAgent,
    config: &DrainConfig<'_>,
    backend: &external_agent::AgentBackend,
) -> Option<crate::session_config::SessionAgentConfig> {
    let existing = crate::session_config::read_log_dir_config(config.log_dir);
    let mut launch = agent
        .launch_config_snapshot()
        .or_else(|| existing.clone())?;
    if let Some(existing) = existing {
        // Adapter snapshots own the live launch-affecting fields. Preserve
        // controller-owned lineage and project metadata that the adapter
        // cannot observe.
        launch.merge_missing_from(existing);
    }
    launch.source = Some(backend.as_short_str().to_string());
    if launch.project_root.is_none() {
        launch.project_root = Some(config.project_root.to_string_lossy().to_string());
    }
    Some(launch)
}

/// Persist a backend-owned in-place profile change under every live address
/// for the session. Kimi uses this after model/fast/thinking/permission/
/// plan/swarm/tool mutations so a restart or native fork reproduces the exact
/// active profile, including an explicitly empty tool set.
pub(crate) fn persist_live_external_launch_config(
    agent: &dyn external_agent::ExternalAgent,
    config: &DrainConfig<'_>,
    backend: &external_agent::AgentBackend,
    result_session_id: Option<&str>,
) -> Result<(), String> {
    let Some(mut launch) = agent.launch_config_snapshot() else {
        return Err(format!(
            "{} adapter did not provide a live launch snapshot",
            backend
        ));
    };
    if let Some(existing) = crate::session_config::read_log_dir_config(config.log_dir) {
        launch.merge_missing_from(existing);
    }
    launch.source = Some(backend.as_short_str().to_string());
    if launch.project_root.is_none() {
        launch.project_root = Some(config.project_root.to_string_lossy().to_string());
    }
    crate::session_config::write_log_dir_config(config.log_dir, &launch).map_err(|error| {
        format!(
            "persist {} live launch config failed: {error}",
            backend.as_short_str()
        )
    })?;

    let home = crate::platform::home_dir();
    let mut seen = std::collections::HashSet::new();
    for id in [
        result_session_id,
        config.session_id.as_deref(),
        config.alias_session_id.as_deref(),
        config.backend_thread_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|id| !id.is_empty())
    {
        if !seen.insert(id.to_string()) {
            continue;
        }
        crate::session_config::write_external_overlay(&home, backend.as_short_str(), id, &launch)
            .map_err(|error| {
            format!(
                "persist {} live launch overlay for {} failed: {error}",
                backend.as_short_str(),
                short_external_session_id(id)
            )
        })?;
    }
    Ok(())
}

/// Seed the already-created native fork's backend overlay before asking the
/// supervisor to attach it. This prevents a Kimi fork from being relaunched
/// with today's global profile instead of the exact live parent profile.
pub(crate) fn persist_external_fork_child_launch_overlay(
    agent: &dyn external_agent::ExternalAgent,
    config: &DrainConfig<'_>,
    backend: &external_agent::AgentBackend,
    child_id: &str,
) -> Result<crate::session_config::SessionAgentConfig, String> {
    persist_external_child_launch_overlay_at(agent, config, backend, child_id, config.project_root)
}

fn persist_external_child_launch_overlay_at(
    agent: &dyn external_agent::ExternalAgent,
    config: &DrainConfig<'_>,
    backend: &external_agent::AgentBackend,
    child_id: &str,
    project_root: &Path,
) -> Result<crate::session_config::SessionAgentConfig, String> {
    let mut launch = current_external_launch_config(agent, config, backend).ok_or_else(|| {
        format!(
            "{} adapter did not provide launch state for fork child {}",
            backend,
            short_external_session_id(child_id)
        )
    })?;
    clear_fork_staging_and_lineage(&mut launch);
    launch.project_root = Some(project_root.to_string_lossy().to_string());
    crate::session_config::replace_external_overlay(
        &crate::platform::home_dir(),
        backend.as_short_str(),
        child_id,
        &launch,
    )
    .map_err(|error| {
        format!(
            "persist {} fork-child launch overlay for {} failed: {error}",
            backend.as_short_str(),
            short_external_session_id(child_id)
        )
    })?;
    Ok(launch)
}

/// Build the attach request for a backend-native fork that already exists.
///
/// Codex still carries its legacy resume-time fields directly on the control
/// message. Kimi and Claude rehydrate their complete per-session overlay from
/// the external overlay store, so only their executable override rides here.
pub(crate) fn resume_existing_external_fork_control(
    backend: &external_agent::AgentBackend,
    child_id: &str,
    project_root: &Path,
    launch: Option<&crate::session_config::SessionAgentConfig>,
) -> event::ControlMsg {
    let codex = matches!(backend, external_agent::AgentBackend::Codex);
    event::ControlMsg::ResumeSession {
        source: backend.as_short_str().to_string(),
        session_id: child_id.to_string(),
        resume_id: Some(child_id.to_string()),
        project_root: Some(project_root.to_string_lossy().to_string()),
        task: None,
        direct: Some(true),
        fork: false,
        relationship_kind: None,
        auto_attach: false,
        attachments: Vec::new(),
        agent_command: launch.and_then(|config| config.agent_command.clone()),
        codex_sandbox: codex
            .then(|| launch.and_then(|config| config.codex_sandbox.clone()))
            .flatten(),
        codex_approval_policy: codex
            .then(|| launch.and_then(|config| config.codex_approval_policy.clone()))
            .flatten(),
        codex_managed_context: codex
            .then(|| launch.and_then(|config| config.codex_managed_context.clone()))
            .flatten(),
        codex_context_archive: codex
            .then(|| launch.and_then(|config| config.codex_context_archive.clone()))
            .flatten(),
    }
}

pub(crate) fn kimi_launch_mutating_thread_action(op: &str) -> bool {
    matches!(
        op,
        "fast"
            | "model"
            | "model-set"
            | "set-model"
            | "thinking"
            | "thinking-set"
            | "effort"
            | "permission-mode"
            | "permission_mode"
            | "permissions"
            | "plan-mode"
            | "plan_mode"
            | "swarm-mode"
            | "swarm_mode"
            | "tools-set"
            | "tool-set"
            | "tools-all"
            | "tools_set"
            | "tools_all"
    )
}

pub(crate) fn pi_launch_mutating_thread_action(op: &str) -> bool {
    matches!(
        op,
        "model"
            | "model-set"
            | "set-model"
            | "thinking"
            | "effort"
            | "reasoning-effort"
            | "reasoning_effort"
    )
}

pub(crate) async fn handle_external_thread_action(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    op: String,
    params: serde_json::Value,
    target_session_id: Option<String>,
    config: &DrainConfig<'_>,
) -> ExternalThreadActionEffect {
    let params = thread_action_params_for_target(&op, params, &target_session_id, config);
    let action_thread_id = thread_id_from_action_params(&params);
    let result_session_id = target_session_id.or_else(|| config.session_id.clone());
    let action_backend = external_backend_of_config(config)
        .or_else(|| external_agent::AgentBackend::from_str_loose(agent.name()));
    // Backends without an in-process fork (Claude Code and Pi) fork by respawning:
    // a NEW supervisor session resumes the current thread with the backend's
    // fork flag, and the child announces its own native id on its first turn
    // (the lineage relationship is emitted at that identity upgrade). The
    // same respawn carries `/side` (`/btw`) conversations there, with the
    // side boundary + question as the child's first prompt.
    if respawn_resume_thread_action_op(&op) {
        if let external_agent::ForkHandling::RespawnResume { thread_id } = agent.fork_handling() {
            let launch = crate::session_config::read_log_dir_config(config.log_dir);
            let (success, message) = respawn_resume_thread_action(
                config.bus,
                agent.name(),
                thread_id,
                &op,
                &params,
                config.project_root,
                launch.and_then(|cfg| cfg.agent_command),
            );
            slog(config.session_log, |l| {
                l.info(&format!(
                    "{} thread action /{}: {} — {}",
                    agent.name(),
                    op,
                    if success { "ok" } else { "FAILED" },
                    message
                ))
            });
            config.bus.send(AppEvent::CodexThreadActionResult {
                session_id: result_session_id.clone(),
                action: op.clone(),
                success,
                message,
                record_id: None,
            });
            return ExternalThreadActionEffect::None;
        }
    }
    let result = agent
        .thread_action(&op, &params)
        .await
        .map_err(|e| e.to_string());
    let (success, mut message) = match result {
        Ok(msg) => (true, msg),
        Err(e) => (false, e),
    };
    if success && op == "rename" {
        if let (Some(home), Some(backend)) = (dirs::home_dir(), action_backend.as_ref()) {
            let overlay_session_id = if *backend == external_agent::AgentBackend::Kimi {
                action_thread_id.as_deref().or(result_session_id.as_deref())
            } else {
                result_session_id.as_deref()
            };
            match persist_external_thread_rename_overlay(
                &home,
                backend,
                overlay_session_id,
                &params,
                &message,
            ) {
                Ok(Some(name)) => {
                    message = match backend {
                        external_agent::AgentBackend::Codex => {
                            format!("Codex thread renamed to {name}")
                        }
                        _ => format!("{backend} session renamed to {name}"),
                    };
                }
                Ok(None) => {}
                Err(err) => slog(config.session_log, |l| {
                    l.warn(&format!(
                        "Failed to persist {} thread rename: {err}",
                        backend.as_short_str()
                    ))
                }),
            }
        }
    }
    let action_label = action_backend
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| "External agent".to_string());
    slog(config.session_log, |l| {
        l.info(&format!(
            "{action_label} thread action /{}: {} — {}",
            op,
            if success { "ok" } else { "FAILED" },
            codex_thread_action_log_message(&op, &message)
        ))
    });
    config.bus.send(AppEvent::CodexThreadActionResult {
        session_id: result_session_id.clone(),
        action: op.clone(),
        success,
        message: message.clone(),
        record_id: None,
    });

    if success && op == "fast" && action_backend == Some(external_agent::AgentBackend::Codex) {
        let service_tier = agent.service_tier().map(str::to_string);
        persist_codex_service_tier_for_drain(
            config,
            result_session_id.as_deref(),
            service_tier.as_deref(),
        );
        emit_codex_session_capabilities_for_drain(
            config,
            result_session_id.as_deref(),
            service_tier.as_deref(),
        );
    }
    if success
        && action_backend == Some(external_agent::AgentBackend::Kimi)
        && kimi_launch_mutating_thread_action(&op)
    {
        if let Err(error) = persist_live_external_launch_config(
            agent.as_ref(),
            config,
            &external_agent::AgentBackend::Kimi,
            result_session_id.as_deref(),
        ) {
            slog(config.session_log, |log| log.warn(&error));
            config.bus.send(AppEvent::LogEntry {
                session_id: result_session_id.clone(),
                level: "error".into(),
                source: "Kimi".into(),
                content: format!(
                    "Live Kimi profile changed, but its restart/fork configuration was not persisted: {error}"
                ),
                turn: None,
            });
        }
    }
    if success
        && action_backend == Some(external_agent::AgentBackend::Pi)
        && pi_launch_mutating_thread_action(&op)
    {
        if let Err(error) = persist_live_external_launch_config(
            agent.as_ref(),
            config,
            &external_agent::AgentBackend::Pi,
            result_session_id.as_deref(),
        ) {
            slog(config.session_log, |log| log.warn(&error));
            config.bus.send(AppEvent::LogEntry {
                session_id: result_session_id.clone(),
                level: "error".into(),
                source: "Pi".into(),
                content: format!(
                    "Live Pi profile changed, but its restart/fork configuration was not persisted: {error}"
                ),
                turn: None,
            });
        }
    }

    if success && op == "fork" {
        if let (Some(child_id), Some(backend)) = (
            forked_thread_id_from_message(&message),
            action_backend.as_ref(),
        ) {
            emit_external_fork_session_name(config.bus, backend, &child_id, &params);
            emit_session_relationship(
                config.bus,
                action_thread_id
                    .as_deref()
                    .or(result_session_id.as_deref())
                    .or(config.session_id.as_deref()),
                &child_id,
                "fork",
                false,
            );
            match persist_external_fork_child_launch_overlay(
                agent.as_ref(),
                config,
                backend,
                &child_id,
            ) {
                Ok(launch) => {
                    config.bus.send(AppEvent::ControlCommand(
                        resume_existing_external_fork_control(
                            backend,
                            &child_id,
                            config.project_root,
                            Some(&launch),
                        ),
                    ));
                }
                Err(error) => {
                    slog(config.session_log, |log| log.warn(&error));
                    config.bus.send(AppEvent::CodexThreadActionResult {
                        session_id: Some(child_id),
                        action: "fork-attach".into(),
                        success: false,
                        message: format!(
                            "native fork exists, but Intendant refused to attach it without an exact persisted launch profile: {error}"
                        ),
                        record_id: None,
                    });
                }
            }
        }
    }

    if success && op == "side" {
        if let Some((parent_thread_id, child_thread_id)) = side_thread_ids_from_message(&message) {
            return ExternalThreadActionEffect::SideTurnStarted {
                parent_thread_id,
                child_thread_id,
                prompt: side_session_prompt_from_params(&params),
            };
        }
    }

    if success && matches!(op.as_str(), "side-close" | "side_close") {
        if let Some(child_thread_id) = side_child_thread_id_from_params(&params) {
            return ExternalThreadActionEffect::SideTurnClosed { child_thread_id };
        }
    }

    ExternalThreadActionEffect::None
}

pub(crate) fn emit_side_session_closed(bus: &EventBus, child_thread_id: String) {
    bus.send(AppEvent::SessionEnded {
        session_id: child_thread_id,
        reason: "side conversation closed".to_string(),
        error_kind: None,
    });
}

pub(crate) fn codex_thread_action_log_message(_op: &str, message: &str) -> String {
    message.to_string()
}

pub(crate) fn parse_codex_fast_slash_command(
    text: &str,
) -> Option<Result<(&'static str, serde_json::Value), String>> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix('/')?;
    let mut split = rest.splitn(2, char::is_whitespace);
    let name = split.next()?.trim().to_ascii_lowercase();
    if name != "fast" {
        return None;
    }
    let args = split.next().unwrap_or("").trim();
    if !args.is_empty() {
        return Some(Err("/fast does not accept arguments".to_string()));
    }
    Some(Ok(("fast", serde_json::json!({}))))
}

pub(crate) async fn maybe_handle_codex_fast_slash_steer(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    text: &str,
    target_session_id: Option<String>,
    steer_id: String,
    config: &DrainConfig<'_>,
) -> bool {
    if agent.name() != "codex" {
        return false;
    }
    // Codex app-server `turn/steer` is text-only; service-tier changes must
    // be routed as thread actions and applied to future supported requests.
    let Some(parsed) = parse_codex_fast_slash_command(text) else {
        return false;
    };
    match parsed {
        Ok((op, params)) => {
            handle_external_thread_action(
                agent,
                op.to_string(),
                params,
                target_session_id.clone(),
                config,
            )
            .await;
        }
        Err(message) => {
            config.bus.send(AppEvent::CodexThreadActionResult {
                session_id: target_session_id
                    .clone()
                    .or_else(|| config.session_id.clone()),
                action: "fast".to_string(),
                success: false,
                message,
                record_id: None,
            });
        }
    }
    if !steer_id.trim().is_empty() {
        config.bus.send(AppEvent::SteerDelivered {
            session_id: target_session_id,
            id: steer_id,
            mid_turn: false,
        });
    }
    true
}

pub(crate) fn undo_turns_from_params(params: &serde_json::Value) -> u32 {
    params
        .get("turns")
        .or_else(|| params.get("count"))
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as u32
}

pub(crate) fn side_rewind_first_turn_for_undo(
    current_turn_count: usize,
    turns: u32,
    side_thread_id: &str,
) -> Result<u32, String> {
    if turns == 0 {
        return Err("rollback count must be at least 1".to_string());
    }
    if turns as usize > current_turn_count {
        return Err(format!(
            "Cannot /undo {} turn(s) in side conversation {}; only {} side turn(s) exist after the /side boundary",
            turns, side_thread_id, current_turn_count
        ));
    }
    Ok(current_turn_count as u32 - turns + 1)
}

pub(crate) fn parent_rewind_first_turn_for_undo(
    current_turn_count: usize,
    turns: u32,
) -> Result<u32, String> {
    if turns == 0 {
        return Err("rollback count must be at least 1".to_string());
    }
    if turns as usize > current_turn_count {
        return Err(format!(
            "Cannot /undo {} turn(s); only {} user turn(s) are active",
            turns, current_turn_count
        ));
    }
    Ok(current_turn_count as u32 - turns + 1)
}

pub(crate) async fn rollback_parent_thread_from_turn(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    round: &mut usize,
    user_turn_revisions: &mut UserTurnRevisionState,
    first_user_turn_index: u32,
    config: &DrainConfig<'_>,
) -> Result<u32, String> {
    if first_user_turn_index == 0 {
        return Err("Cannot rewind user turn 0".to_string());
    }
    // Bounds and rollback depth come from the prompt-ordinal state, not
    // `round`: rounds also count spontaneous backend turns (and restart on
    // resume for unseeded backends), so a round-based depth over-rolls
    // the backend. `round` is reset below purely as the round counter.
    let active_user_turns = user_turn_revisions.active_count();
    if first_user_turn_index > active_user_turns {
        return Err(format!(
            "Cannot rewind to user turn {}; current user turn count is {}",
            first_user_turn_index, active_user_turns
        ));
    }

    let turns_to_drop = active_user_turns - first_user_turn_index + 1;
    agent
        .rollback_turns(turns_to_drop)
        .await
        .map_err(|e| format!("thread rollback failed: {}", e))?;

    user_turn_revisions.rewind_from_turn(first_user_turn_index);
    *round = first_user_turn_index.saturating_sub(1) as usize;
    config.bus.send(AppEvent::UserMessageRewind {
        session_id: config.session_id.clone(),
        user_turn_index: first_user_turn_index,
        turns_removed: turns_to_drop,
    });
    Ok(turns_to_drop)
}

pub(crate) async fn handle_parent_undo_thread_action(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    round: &mut usize,
    user_turn_revisions: &mut UserTurnRevisionState,
    params: serde_json::Value,
    config: &DrainConfig<'_>,
) {
    let turns = undo_turns_from_params(&params);
    let result =
        match parent_rewind_first_turn_for_undo(user_turn_revisions.active_count() as usize, turns)
        {
            Ok(first_user_turn_index) => rollback_parent_thread_from_turn(
                agent,
                round,
                user_turn_revisions,
                first_user_turn_index,
                config,
            )
            .await
            .map(|turns_removed| format!("rolled back {} turn(s)", turns_removed)),
            Err(message) => Err(message),
        };

    let (success, message) = match result {
        Ok(message) => (true, message),
        Err(message) => (false, message),
    };
    let label = external_backend_of_config(config)
        .map(|backend| backend.to_string())
        .unwrap_or_else(|| "External agent".to_string());
    slog(config.session_log, |l| {
        l.info(&format!(
            "{label} thread action /undo: {} — {}",
            if success { "ok" } else { "FAILED" },
            message
        ))
    });
    config.bus.send(AppEvent::CodexThreadActionResult {
        session_id: config.session_id.clone(),
        action: "undo".to_string(),
        success,
        message,
        record_id: None,
    });
}

pub(crate) async fn rollback_side_thread_from_turn(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    side_rounds: &mut HashMap<String, usize>,
    side_turn_revisions: &mut HashMap<String, UserTurnRevisionState>,
    side_thread_id: &str,
    first_user_turn_index: u32,
    config: &DrainConfig<'_>,
) -> Result<u32, String> {
    if first_user_turn_index == 0 {
        return Err(format!(
            "Cannot rewind side conversation {}; user turn index must be at least 1",
            side_thread_id
        ));
    }

    let current_turn_count = *side_rounds.entry(side_thread_id.to_string()).or_insert(1);
    if first_user_turn_index as usize > current_turn_count {
        return Err(format!(
            "Cannot rewind side conversation {} to user turn {}; current side user turn count is {}",
            side_thread_id, first_user_turn_index, current_turn_count
        ));
    }

    let turns_to_drop = current_turn_count as u32 - first_user_turn_index + 1;
    agent
        .rollback_thread_turns(side_thread_id, turns_to_drop)
        .await
        .map_err(|e| format!("thread rollback failed: {}", e))?;

    let revisions = side_turn_revisions
        .entry(side_thread_id.to_string())
        .or_default();
    revisions.seed_active_turns_to(current_turn_count as u32);
    revisions.rewind_from_turn(first_user_turn_index);
    side_rounds.insert(
        side_thread_id.to_string(),
        first_user_turn_index.saturating_sub(1) as usize,
    );
    config.bus.send(AppEvent::UserMessageRewind {
        session_id: Some(side_thread_id.to_string()),
        user_turn_index: first_user_turn_index,
        turns_removed: turns_to_drop,
    });
    Ok(turns_to_drop)
}

pub(crate) async fn handle_side_undo_thread_action(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    side_rounds: &mut HashMap<String, usize>,
    side_turn_revisions: &mut HashMap<String, UserTurnRevisionState>,
    side_thread_id: &str,
    params: serde_json::Value,
    config: &DrainConfig<'_>,
) {
    let turns = undo_turns_from_params(&params);
    let current_turn_count = *side_rounds.entry(side_thread_id.to_string()).or_insert(1);
    let result = match side_rewind_first_turn_for_undo(current_turn_count, turns, side_thread_id) {
        Ok(first_user_turn_index) => rollback_side_thread_from_turn(
            agent,
            side_rounds,
            side_turn_revisions,
            side_thread_id,
            first_user_turn_index,
            config,
        )
        .await
        .map(|turns_removed| format!("rolled back {} turn(s)", turns_removed)),
        Err(message) => Err(message),
    };

    let (success, message) = match result {
        Ok(message) => (true, message),
        Err(message) => (false, message),
    };
    let label = external_backend_of_config(config)
        .map(|backend| backend.to_string())
        .unwrap_or_else(|| "External agent".to_string());
    slog(config.session_log, |l| {
        l.info(&format!(
            "{label} side thread action /undo: {} — {}",
            if success { "ok" } else { "FAILED" },
            message
        ))
    });
    config.bus.send(AppEvent::CodexThreadActionResult {
        session_id: Some(side_thread_id.to_string()),
        action: "undo".to_string(),
        success,
        message,
        record_id: None,
    });
}

pub(crate) fn emit_side_session_started(
    config: &DrainConfig<'_>,
    parent_thread_id: &str,
    child_thread_id: &str,
    prompt: Option<&str>,
) {
    let backend = external_backend_of_config(config);
    let source = backend
        .as_ref()
        .map(external_agent::AgentBackend::as_short_str)
        .unwrap_or("codex");
    let label = backend
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| "External agent".to_string());
    slog(config.session_log, |l| {
        l.info(&format!(
            "{label} /side: side conversation started in thread {child_thread_id} from parent \
             {parent_thread_id}"
        ))
    });
    config.bus.send(AppEvent::SessionStarted {
        session_id: child_thread_id.to_string(),
        task: Some(
            prompt
                .filter(|text| !text.trim().is_empty())
                .unwrap_or("Side conversation")
                .to_string(),
        ),
    });
    config.bus.send(AppEvent::SessionIdentity {
        session_id: child_thread_id.to_string(),
        source: source.to_string(),
        backend_session_id: child_thread_id.to_string(),
    });
    let parent_session_id = config.session_id.as_deref().unwrap_or(parent_thread_id);
    emit_session_relationship(
        config.bus,
        Some(parent_session_id),
        child_thread_id,
        "side",
        true,
    );
    if matches!(backend, Some(external_agent::AgentBackend::Kimi)) {
        config.bus.send(AppEvent::SessionCapabilities {
            session_id: child_thread_id.to_string(),
            capabilities: types::SessionCapabilities {
                follow_up: true,
                steer: false,
                interrupt: false,
                thread_actions: kimi_child_thread_action_capabilities("side"),
                codex_thread_actions: Vec::new(),
                codex_managed_context: None,
                codex_sandbox: None,
                codex_approval_policy: None,
                codex_context_archive: None,
                codex_command: None,
                codex_fast_mode: None,
                codex_service_tier: None,
            },
        });
    }
}

/// Which external backend this drain supervises, from its display source
/// ("Codex", "Claude Code", "Kimi", "Pi"). None for unknown/legacy sources.
pub(crate) fn external_backend_of_config(
    config: &DrainConfig<'_>,
) -> Option<external_agent::AgentBackend> {
    config
        .agent_source
        .as_deref()
        .and_then(external_agent::AgentBackend::from_str_loose)
}

/// Announce a backend-native sub-agent as a synthetic child session:
/// identity, parent relationship, capability ceiling, and the started log
/// line. Backend-neutral — the universal sub-agent rail. Codex collab
/// children accept follow-ups (injected via collab tools); Claude Code's
/// in-band tasks are fire-and-forget, so their windows expose none.
pub(crate) fn emit_external_subagent_started(
    config: &DrainConfig<'_>,
    parent_thread_id: &str,
    child_thread_id: &str,
    prompt: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) {
    let child_thread_id = child_thread_id.trim();
    if child_thread_id.is_empty() {
        return;
    }
    let parent_thread_id = parent_thread_id.trim();
    let parent_session_id = if parent_thread_id.is_empty() {
        config.session_id.as_deref().unwrap_or("")
    } else {
        parent_thread_id
    };
    if parent_session_id.is_empty() || parent_session_id == child_thread_id {
        return;
    }

    let backend = external_backend_of_config(config);
    let source_label = external_agent_log_source(config.agent_source.as_deref());
    config.bus.send(AppEvent::SessionIdentity {
        session_id: child_thread_id.to_string(),
        source: backend
            .as_ref()
            .map(|b| b.as_short_str().to_string())
            .unwrap_or_else(|| "codex".to_string()),
        backend_session_id: child_thread_id.to_string(),
    });
    emit_session_relationship(
        config.bus,
        Some(parent_session_id),
        child_thread_id,
        "subagent",
        false,
    );
    let thread_actions = if matches!(backend, Some(external_agent::AgentBackend::Kimi)) {
        kimi_child_thread_action_capabilities("subagent")
    } else {
        Vec::new()
    };
    config.bus.send(AppEvent::SessionCapabilities {
        session_id: child_thread_id.to_string(),
        capabilities: types::SessionCapabilities {
            follow_up: !matches!(backend, Some(external_agent::AgentBackend::ClaudeCode)),
            steer: false,
            interrupt: false,
            thread_actions,
            codex_thread_actions: Vec::new(),
            codex_managed_context: None,
            codex_sandbox: None,
            codex_approval_policy: None,
            codex_context_archive: None,
            codex_command: None,
            codex_fast_mode: None,
            codex_service_tier: None,
        },
    });
    config.bus.send(AppEvent::SessionStarted {
        session_id: child_thread_id.to_string(),
        task: Some(
            prompt
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{source_label} subagent")),
        ),
    });

    let mut details = Vec::new();
    if let Some(model) = model.map(str::trim).filter(|s| !s.is_empty()) {
        details.push(format!("model {model}"));
    }
    if let Some(effort) = reasoning_effort.map(str::trim).filter(|s| !s.is_empty()) {
        details.push(format!("reasoning {effort}"));
    }
    let suffix = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    let content = prompt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|prompt| format!("{source_label} subagent started{suffix}: {prompt}"))
        .unwrap_or_else(|| format!("{source_label} subagent started{suffix}"));
    config.bus.send(AppEvent::LogEntry {
        session_id: Some(child_thread_id.to_string()),
        level: "agent".to_string(),
        source: source_label,
        content,
        turn: None,
    });
}

/// Register a `SubAgentToolCall`'s children in the routing tables and
/// announce the new ones. Shared by the active drain and the idle listener
/// so children spawned in either state get windows and scoped-event
/// routing.
pub(crate) fn register_external_subagent_children(
    config: &DrainConfig<'_>,
    stats: &mut LoopStats,
    sender_thread_id: &str,
    subagent_thread_ids: &[String],
    prompt: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) {
    for child_thread_id in subagent_thread_ids {
        let child_thread_id = child_thread_id.trim();
        if child_thread_id.is_empty() || child_thread_id == sender_thread_id.trim() {
            continue;
        }
        let sender_thread_id = sender_thread_id.trim();
        if !sender_thread_id.is_empty() {
            stats
                .codex_subagent_parent_threads
                .entry(child_thread_id.to_string())
                .or_insert_with(|| sender_thread_id.to_string());
        }
        if stats
            .codex_subagent_sessions
            .insert(child_thread_id.to_string())
        {
            emit_external_subagent_started(
                config,
                sender_thread_id,
                child_thread_id,
                prompt,
                model,
                reasoning_effort,
            );
        }
        emit_codex_subagent_transcript_updates(config, stats, child_thread_id);
    }
}

pub(crate) fn emit_external_subagent_state(
    config: &DrainConfig<'_>,
    state: &external_agent::SubAgentState,
) {
    let thread_id = state.thread_id.trim();
    if thread_id.is_empty() {
        return;
    }
    let label = external_agent_log_source(config.agent_source.as_deref());
    let status = state.status.trim();
    let message = state
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (level, content) = match status {
        "completed" => (
            "info",
            message
                .map(|message| format!("Task complete: {label} subagent completed: {message}"))
                .unwrap_or_else(|| format!("Task complete: {label} subagent completed")),
        ),
        "interrupted" => (
            "warn",
            message
                .map(|message| {
                    format!("Agent interrupted: {label} subagent interrupted: {message}")
                })
                .unwrap_or_else(|| format!("Agent interrupted: {label} subagent interrupted")),
        ),
        "errored" => (
            "warn",
            message
                .map(|message| format!("Session ended: {label} subagent errored: {message}"))
                .unwrap_or_else(|| format!("Session ended: {label} subagent errored")),
        ),
        "shutdown" => (
            "info",
            message
                .map(|message| format!("Session ended: {label} subagent shut down: {message}"))
                .unwrap_or_else(|| format!("Session ended: {label} subagent shut down")),
        ),
        "notFound" => (
            "warn",
            message
                .map(|message| format!("Session ended: {label} subagent not found: {message}"))
                .unwrap_or_else(|| format!("Session ended: {label} subagent not found")),
        ),
        "pendingInit" | "running" => return,
        other => (
            "info",
            message
                .map(|message| format!("{label} subagent {other}: {message}"))
                .unwrap_or_else(|| format!("{label} subagent {other}")),
        ),
    };
    config.bus.send(AppEvent::LogEntry {
        session_id: Some(thread_id.to_string()),
        level: level.to_string(),
        source: label,
        content,
        turn: None,
    });
}

pub(crate) fn external_subagent_terminal_reason(
    label: &str,
    state: &external_agent::SubAgentState,
) -> Option<String> {
    let status = state.status.trim();
    let message = state
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match status {
        "interrupted" => Some(
            message
                .map(|message| format!("{label} subagent interrupted: {message}"))
                .unwrap_or_else(|| format!("{label} subagent interrupted")),
        ),
        "errored" => Some(
            message
                .map(|message| format!("{label} subagent errored: {message}"))
                .unwrap_or_else(|| format!("{label} subagent errored")),
        ),
        "shutdown" => Some(
            message
                .map(|message| format!("{label} subagent shut down: {message}"))
                .unwrap_or_else(|| format!("{label} subagent shut down")),
        ),
        "notFound" => Some(
            message
                .map(|message| format!("{label} subagent not found: {message}"))
                .unwrap_or_else(|| format!("{label} subagent not found")),
        ),
        _ => None,
    }
}

pub(crate) fn emit_external_subagent_terminal(
    config: &DrainConfig<'_>,
    stats: &mut LoopStats,
    state: &external_agent::SubAgentState,
) {
    let thread_id = state.thread_id.trim();
    if thread_id.is_empty() {
        return;
    }
    let label = external_agent_log_source(config.agent_source.as_deref());
    let Some(reason) = external_subagent_terminal_reason(&label, state) else {
        return;
    };
    if !stats
        .codex_subagent_terminal_sessions
        .insert(thread_id.to_string())
    {
        return;
    }

    if state.status.trim() == "interrupted" {
        config.bus.send(AppEvent::Interrupted {
            session_id: Some(thread_id.to_string()),
            reason,
        });
    } else {
        config.bus.send(AppEvent::SessionEnded {
            session_id: thread_id.to_string(),
            reason,
            error_kind: None,
        });
    }
}

/// The supervised backend is going away with sub-agent children still
/// open: close every child this drain announced that never reported a
/// terminal state, so frontends don't show them running forever. In-band
/// children die with their backend process, so at drain end "no terminal
/// seen" IS the terminal fact.
///
/// This is the supervisor-side twin of the reader's
/// `close_open_task_children`: the reader's sweep only runs when its task
/// survives to see stdout EOF, and `shutdown()` aborts the reader first —
/// on every orderly stop/restart the reader sweep never runs (the
/// 2026-07-22 strand: nine children left at "running" across wrapper
/// rotations). `LoopStats` lives for the whole supervised span, so this
/// sweep sees children across every process the wrapper cycled through.
/// A child genuinely resumed by the NEXT wrapper re-arms through its own
/// stream (`note_external_subagent_liveness` clears the terminal dedupe),
/// so closing here never strands a real resume.
pub(crate) fn sweep_stranded_external_subagents(config: &DrainConfig<'_>, stats: &mut LoopStats) {
    let mut open: Vec<String> = stats
        .codex_subagent_sessions
        .iter()
        .filter(|child| !stats.codex_subagent_terminal_sessions.contains(*child))
        .cloned()
        .collect();
    open.sort();
    for child in open {
        let state = external_agent::SubAgentState {
            thread_id: child,
            status: "shutdown".to_string(),
            message: Some("backend ended before the sub-agent reported a result".to_string()),
        };
        emit_external_subagent_state(config, &state);
        emit_external_subagent_terminal(config, stats, &state);
    }
}

/// A substantive scoped event from a child thread already marked terminal
/// proves the thread is alive again — a Claude Code Task resume streams new
/// envelopes into the same child window — so clear the terminal dedupe and
/// let the resumed run's own terminal emit `SessionEnded`/`Interrupted`
/// again. Only fresh-conversation kinds (and an explicit `inProgress`
/// sub-agent state) count: state-carrying `SubAgentToolCall` events must
/// NOT clear it, because a repeated terminal state is exactly what the
/// dedupe suppresses, and trailing bookkeeping (tool results, logs, usage)
/// after a terminal is a straggler, not a resurrection.
pub(crate) fn note_external_subagent_liveness(
    stats: &mut LoopStats,
    child_thread_id: &str,
    event: &external_agent::AgentEvent,
) {
    let alive = match event {
        external_agent::AgentEvent::Message { .. }
        | external_agent::AgentEvent::MessageDelta { .. }
        | external_agent::AgentEvent::Reasoning { .. }
        | external_agent::AgentEvent::UserMessage { .. }
        | external_agent::AgentEvent::ToolStarted { .. }
        | external_agent::AgentEvent::PlanUpdate { .. } => true,
        external_agent::AgentEvent::SubAgentToolCall { status, .. } => status == "inProgress",
        _ => false,
    };
    if alive {
        stats
            .codex_subagent_terminal_sessions
            .remove(child_thread_id.trim());
    }
}

pub(crate) fn json_u32_field(value: &serde_json::Value, key: &str) -> Option<u32> {
    value
        .get(key)
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
}

pub(crate) fn emit_codex_subagent_transcript_entry(
    config: &DrainConfig<'_>,
    child_thread_id: &str,
    entry: &serde_json::Value,
) {
    let content = entry
        .get("content")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(content) = content else {
        return;
    };
    let source = entry
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("codex");
    if source.eq_ignore_ascii_case("user") {
        config.bus.send(AppEvent::UserMessageLog {
            session_id: Some(child_thread_id.to_string()),
            content: content.to_string(),
            user_turn_index: json_u32_field(entry, "user_turn_index"),
            user_turn_revision: json_u32_field(entry, "user_turn_revision"),
            replacement_for_user_turn_index: json_u32_field(
                entry,
                "replacement_for_user_turn_index",
            ),
            attachments: Vec::new(),
        });
        return;
    }

    config.bus.send(AppEvent::LogEntry {
        session_id: Some(child_thread_id.to_string()),
        level: entry
            .get("level")
            .and_then(|v| v.as_str())
            .unwrap_or("info")
            .to_string(),
        source: source.to_string(),
        content: content.to_string(),
        turn: None,
    });
}

pub(crate) fn emit_codex_subagent_transcript_updates(
    config: &DrainConfig<'_>,
    stats: &mut LoopStats,
    child_thread_id: &str,
) {
    // Reads Codex's on-disk session transcripts; other backends' children
    // stream their transcript in-band as scoped events.
    if !matches!(
        external_backend_of_config(config),
        None | Some(external_agent::AgentBackend::Codex)
    ) {
        return;
    }
    let child_thread_id = child_thread_id.trim();
    if child_thread_id.is_empty() {
        return;
    }
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()));
    let Some(entries) =
        crate::web_gateway::external_session_entries_from_home(&home, "codex", child_thread_id)
    else {
        return;
    };

    let offset = stats
        .codex_subagent_transcript_offsets
        .entry(child_thread_id.to_string())
        .or_insert(0);
    if *offset > entries.len() {
        *offset = 0;
    }
    for entry in entries.iter().skip(*offset) {
        emit_codex_subagent_transcript_entry(config, child_thread_id, entry);
    }
    *offset = entries.len();
}

pub(crate) fn codex_subagent_thread_ids(
    receiver_thread_ids: &[String],
    agents: &[external_agent::SubAgentState],
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut ids = Vec::new();
    for id in receiver_thread_ids
        .iter()
        .map(String::as_str)
        .chain(agents.iter().map(|state| state.thread_id.as_str()))
    {
        let id = id.trim();
        if !id.is_empty() && seen.insert(id.to_string()) {
            ids.push(id.to_string());
        }
    }
    ids
}

pub(crate) fn short_external_session_id(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

pub(crate) fn collab_agent_tool_preview(
    tool: &str,
    receiver_thread_ids: &[String],
    prompt: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    let receivers: Vec<String> = receiver_thread_ids
        .iter()
        .map(|id| short_external_session_id(id))
        .collect();
    if !receivers.is_empty() {
        parts.push(format!("target {}", receivers.join(", ")));
    }
    if let Some(prompt) = prompt.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(prompt.chars().take(120).collect());
    }
    if parts.is_empty() {
        tool.to_string()
    } else {
        format!("{}: {}", tool, parts.join(" - "))
    }
}

#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
pub(crate) async fn drain_external_child_turn(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    event_rx: &mut tokio::sync::mpsc::UnboundedReceiver<external_agent::AgentEvent>,
    bus_rx: &mut tokio::sync::broadcast::Receiver<AppEvent>,
    config: &DrainConfig<'_>,
    stats: &mut LoopStats,
    diff_tracker: &mut ExternalDiffDeltaTracker,
    pending_runtime_steers: &mut std::collections::VecDeque<PendingRuntimeSteer>,
    handled_steer_ids: &mut std::collections::HashSet<String>,
    cancelled_follow_ups: &mut HashSet<String>,
    codex_thread_action_dedupe: &mut CodexThreadActionDedupe,
    child_thread_id: String,
    conversation_kind: &str,
) {
    let backend_label = external_agent_log_source(config.agent_source.as_deref());
    slog(config.session_log, |l| {
        l.info(&format!(
            "Draining {backend_label} {} conversation {}",
            conversation_kind, child_thread_id
        ))
    });

    let child_session_id = Some(child_thread_id.clone());
    let child_config = DrainConfig {
        bus: config.bus,
        web_port: config.web_port,
        session_id: child_session_id.clone(),
        alias_session_id: None,
        backend_thread_id: Some(child_thread_id.clone()),
        autonomy: config.autonomy.clone(),
        session_log: config.session_log,
        project_root: config.project_root,
        log_dir: config.log_dir,
        approval_registry: config.approval_registry,
        json_approval: config.json_approval,
        agent_source: config.agent_source.clone(),
        suppress_agent_started: config.suppress_agent_started,
        persist_model_responses_inline: config.persist_model_responses_inline,
        headless: config.headless,
        context_injection: config.context_injection,
        reload_credentials: config.reload_credentials,
        // Child activity heartbeats the parent session's declaration.
        coordination_declaration: config.coordination_declaration,
    };

    match drain_external_agent_events(
        agent,
        event_rx,
        bus_rx,
        &child_config,
        stats,
        diff_tracker,
        pending_runtime_steers,
        handled_steer_ids,
        cancelled_follow_ups,
        codex_thread_action_dedupe,
        None,
        // Child drains never own the primary session's ordinal state.
        None,
    )
    .await
    {
        DrainOutcome::TurnCompleted { message, .. } => {
            emit_child_turn_complete(&child_config, conversation_kind, message);
        }
        DrainOutcome::TurnFailed { reason, .. } => {
            // A zero-turn fatal error inside a child conversation: report
            // the cause; no child completion is emitted for a turn that
            // never ran.
            child_config.bus.send(AppEvent::LogEntry {
                session_id: child_config.session_id.clone(),
                level: "error".to_string(),
                source: backend_label.clone(),
                content: format!(
                    "{} conversation turn failed before any work: {}",
                    conversation_kind, reason
                ),
                turn: None,
            });
        }
        DrainOutcome::SafeguardsFlagged { reason, .. } => {
            // The provider's safeguards flagged the child conversation:
            // terminal for those bytes — report the law (no retry, no
            // model switch, recast is the remedy) and emit no child
            // completion; the flag is the turn's honest outcome.
            child_config.bus.send(AppEvent::LogEntry {
                session_id: child_config.session_id.clone(),
                level: "error".to_string(),
                source: backend_label.clone(),
                content: format!(
                    "{} conversation ended on a provider safeguards flag ({}); never \
                     auto-retried and never switched to another model — recast the request \
                     in a fresh conversation",
                    conversation_kind, reason
                ),
                turn: None,
            });
        }
        DrainOutcome::LimitRejected {
            resets_at_epoch,
            message,
            ..
        } => {
            // The child turn ended rejected at a provider limit. Child
            // conversations have no park machinery — report honestly and
            // end the child turn like a completion.
            child_config.bus.send(AppEvent::LogEntry {
                session_id: child_config.session_id.clone(),
                level: "warn".to_string(),
                source: external_agent_log_source(child_config.agent_source.as_deref()),
                content: format!(
                    "Rate-limited — the {} conversation turn was rejected; {}",
                    conversation_kind,
                    external_agent::limit_reset_phrase(
                        resets_at_epoch,
                        crate::session_activity::epoch_seconds()
                    )
                ),
                turn: None,
            });
            emit_child_turn_complete(&child_config, conversation_kind, message);
        }
        DrainOutcome::TransientRoundDeath { reason, .. } => {
            // A temporary service condition killed the child turn. Child
            // conversations have no park machinery — report honestly and
            // end the child turn like a completion; the primary lane owns
            // recovery scheduling.
            child_config.bus.send(AppEvent::LogEntry {
                session_id: child_config.session_id.clone(),
                level: "warn".to_string(),
                source: external_agent_log_source(child_config.agent_source.as_deref()),
                content: format!(
                    "Temporary service condition ended the {} conversation turn: {}",
                    conversation_kind, reason
                ),
                turn: None,
            });
            emit_child_turn_complete(&child_config, conversation_kind, Some(reason));
        }
        DrainOutcome::RecoveryRequired {
            message,
            recovery_hint,
            ..
        } => {
            let mut content = format!(
                "Agent recovery required: {} conversation stopped after backend error: {}",
                conversation_kind, message
            );
            if let Some(hint) = recovery_hint {
                content.push_str("\nRecovery: ");
                content.push_str(&hint);
            }
            child_config.bus.send(AppEvent::LogEntry {
                session_id: child_config.session_id.clone(),
                level: "error".to_string(),
                source: backend_label.clone(),
                content,
                turn: None,
            });
        }
        DrainOutcome::Interrupted { reason } => {
            child_config.bus.send(AppEvent::LogEntry {
                session_id: child_config.session_id.clone(),
                level: "warn".to_string(),
                source: backend_label.clone(),
                content: format!(
                    "Agent interrupted: {} conversation stopped: {}",
                    conversation_kind, reason
                ),
                turn: None,
            });
        }
        DrainOutcome::Terminated { reason, exit_code } => {
            slog(config.session_log, |l| {
                l.warn(&format!(
                    "{backend_label} terminated during {} conversation: {} (exit code: {:?})",
                    conversation_kind, reason, exit_code
                ))
            });
        }
        DrainOutcome::ChannelClosed => {
            slog(config.session_log, |l| {
                l.warn(&format!(
                    "{backend_label} {} conversation event channel closed",
                    conversation_kind,
                ))
            });
        }
    }
}

pub(crate) fn persist_external_model_response_if_needed(
    config: &DrainConfig<'_>,
    content: &str,
    reasoning: Option<&str>,
) {
    persist_external_model_response_for_session_if_needed(
        config,
        config.session_id.as_deref(),
        content,
        reasoning,
    );
}

pub(crate) fn persist_external_model_response_for_session_if_needed(
    config: &DrainConfig<'_>,
    session_id: Option<&str>,
    content: &str,
    reasoning: Option<&str>,
) {
    if !config.persist_model_responses_inline {
        return;
    }
    if !content.is_empty() {
        slog(config.session_log, |l| {
            let _ = l.model_response_for_session(
                session_id,
                content,
                0,
                0,
                0,
                0,
                0,
                config.agent_source.as_deref(),
            );
        });
    }
    if let Some(reasoning) = reasoning.filter(|text| !text.is_empty()) {
        slog(config.session_log, |l| {
            l.reasoning_content_for_session(
                session_id,
                config.agent_source.as_deref(),
                Some(reasoning),
                None,
            )
        });
    }
}

pub(crate) fn emit_external_tool_output(
    config: &DrainConfig<'_>,
    session_id: Option<&str>,
    stdout: String,
    item_id: Option<&str>,
    message_uuid: Option<&str>,
) {
    if stdout.is_empty() {
        return;
    }
    let item_id = item_id.map(str::trim).filter(|id| !id.is_empty());
    let message_uuid = message_uuid.map(str::trim).filter(|id| !id.is_empty());
    let output_id = event::next_agent_output_id();
    slog(config.session_log, |l| {
        l.agent_output_with_session_id(
            session_id,
            &stdout,
            "",
            config.agent_source.as_deref(),
            Some(&output_id),
            item_id,
            message_uuid,
        )
    });
    config.bus.send(AppEvent::AgentOutput {
        session_id: session_id.map(str::to_string),
        stdout: stdout.into(),
        stderr: "".into(),
        source: config.agent_source.clone(),
        output_id: Some(output_id),
        item_id: item_id.map(str::to_string),
        message_uuid: message_uuid.map(str::to_string),
    });
}

pub(crate) fn scoped_event_codex_subagent_thread_id(
    event_thread_id: &Option<String>,
    stats: &LoopStats,
) -> Option<String> {
    event_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|thread_id| !thread_id.is_empty())
        .filter(|thread_id| stats.codex_subagent_parent_threads.contains_key(*thread_id))
        .map(str::to_string)
}

pub(crate) fn is_idle_external_child_interaction(event: &external_agent::AgentEvent) -> bool {
    matches!(
        event,
        external_agent::AgentEvent::ApprovalRequest { .. }
            | external_agent::AgentEvent::FileApprovalRequest { .. }
            | external_agent::AgentEvent::UserQuestionRequest { .. }
    )
}

pub(crate) fn should_route_idle_external_child_interaction(
    backend: &external_agent::AgentBackend,
    event: &external_agent::AgentEvent,
) -> bool {
    *backend == external_agent::AgentBackend::Kimi && is_idle_external_child_interaction(event)
}

fn arm_idle_child_response(
    config: &DrainConfig<'_>,
    id: u64,
) -> tokio::sync::oneshot::Receiver<event::ApprovalResponse> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    if let Some(slot) = config.json_approval {
        *slot.lock().unwrap() = Some((id, tx));
    } else {
        config.approval_registry.lock().unwrap().insert(id, tx);
    }
    rx
}

fn disarm_idle_child_response(config: &DrainConfig<'_>, id: u64) {
    if let Some(slot) = config.json_approval {
        let mut slot = slot.lock().unwrap();
        if slot.as_ref().is_some_and(|(armed_id, _)| *armed_id == id) {
            slot.take();
        }
    } else {
        config.approval_registry.lock().unwrap().remove(&id);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IdleExternalChildInteractionOutcome {
    Resolved,
    StopRequested { reason: String },
}

enum IdleChildResponse {
    Response(Result<event::ApprovalResponse, tokio::sync::oneshot::error::RecvError>),
    StopRequested { reason: String },
}

fn idle_child_stop_reason(
    event: &AppEvent,
    config: &DrainConfig<'_>,
    child_thread_id: &str,
) -> Option<String> {
    // SessionEnded follows SessionStopRequested on the supervisor's lossless
    // intent lane. Waiting on that lifecycle event avoids losing Stop behind
    // high-volume model deltas in the best-effort broadcast ring.
    let AppEvent::SessionEnded {
        session_id, reason, ..
    } = event
    else {
        return None;
    };
    let targets_interaction = session_id == child_thread_id
        || config.session_id.as_deref() == Some(session_id)
        || config.alias_session_id.as_deref() == Some(session_id);
    if targets_interaction {
        Some(reason.clone())
    } else {
        None
    }
}

async fn wait_for_idle_child_response(
    mut response_rx: tokio::sync::oneshot::Receiver<event::ApprovalResponse>,
    lifecycle_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    config: &DrainConfig<'_>,
    child_thread_id: &str,
    approval_id: u64,
    child_session_id: &Option<String>,
) -> IdleChildResponse {
    loop {
        tokio::select! {
            biased;
            lifecycle_event = lifecycle_rx.recv() => {
                match lifecycle_event {
                    Some(event) => {
                        if let Some(reason) =
                            idle_child_stop_reason(&event, config, child_thread_id)
                        {
                            disarm_idle_child_response(config, approval_id);
                            config.bus.send(AppEvent::ApprovalResolved {
                                session_id: child_session_id.clone(),
                                id: approval_id,
                                action: "skip".to_string(),
                            });
                            return IdleChildResponse::StopRequested { reason };
                        }
                    }
                    None => return IdleChildResponse::Response(response_rx.await),
                }
            }
            response = &mut response_rx => {
                return IdleChildResponse::Response(response);
            }
        }
    }
}

fn emit_idle_child_resolution_error(
    config: &DrainConfig<'_>,
    child_thread_id: &str,
    kind: &str,
    error: &crate::error::CallerError,
) {
    let content = format!("Failed to resolve idle child {kind}: {error}");
    slog(config.session_log, |log| log.warn(&content));
    config.bus.send(AppEvent::LogEntry {
        session_id: Some(child_thread_id.to_string()),
        level: "warn".to_string(),
        source: external_agent_log_source(config.agent_source.as_deref()),
        content,
        turn: None,
    });
}

/// Resolve a human-interaction request emitted by a background external
/// child while its parent conversation is idle.
///
/// Kimi's child agents share the parent's backend session and therefore the
/// parent's `ExternalAgent` answer channel, but the dashboard/control event
/// must carry the composite child id. The ordinary active-turn drain already
/// builds that child scope; this is its idle-loop counterpart.
pub(crate) async fn handle_idle_external_child_interaction(
    agent: &mut dyn external_agent::ExternalAgent,
    config: &DrainConfig<'_>,
    stats: &mut LoopStats,
    child_thread_id: String,
    event: external_agent::AgentEvent,
    lifecycle_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> IdleExternalChildInteractionOutcome {
    note_external_subagent_liveness(stats, &child_thread_id, &event);
    let child_session_id = Some(child_thread_id.clone());
    let child_turn = stats
        .codex_subagent_rounds
        .get(&child_thread_id)
        .copied()
        .unwrap_or(0);

    match event {
        external_agent::AgentEvent::ApprovalRequest {
            request_id,
            command,
            category,
        } => {
            let action_category = match category {
                external_agent::ApprovalCategory::CommandExecution
                | external_agent::ApprovalCategory::PermissionGrant => {
                    crate::autonomy::ActionCategory::CommandExec
                }
                external_agent::ApprovalCategory::FileChange => {
                    crate::autonomy::ActionCategory::FileWrite
                }
                external_agent::ApprovalCategory::McpTool => {
                    crate::autonomy::ActionCategory::ToolCall
                }
            };
            resolve_idle_child_approval(
                agent,
                config,
                &child_thread_id,
                child_session_id,
                child_turn,
                request_id,
                command,
                action_category,
                lifecycle_rx,
            )
            .await
        }
        external_agent::AgentEvent::FileApprovalRequest {
            request_id,
            path,
            diff,
        } => {
            let preview = format!("file change: {path}");
            let display = if diff.trim().is_empty() {
                preview.clone()
            } else {
                format!("{preview}\n{diff}")
            };
            resolve_idle_child_approval(
                agent,
                config,
                &child_thread_id,
                child_session_id,
                child_turn,
                request_id,
                display,
                crate::autonomy::ActionCategory::FileWrite,
                lifecycle_rx,
            )
            .await
        }
        external_agent::AgentEvent::UserQuestionRequest {
            request_id,
            questions,
        } => {
            let preview = user_question_preview(&questions);
            if config.headless && config.json_approval.is_none() && config.web_port.is_none() {
                let content = format!("No user available to answer: {preview}");
                config.bus.send(AppEvent::LogEntry {
                    session_id: child_session_id,
                    level: "warn".to_string(),
                    source: external_agent_log_source(config.agent_source.as_deref()),
                    content,
                    turn: None,
                });
                let answers = unanswered_question_answers(
                    &questions,
                    "No user is connected to answer right now. Proceed using your best judgment \
                     based on the context so far; you can re-ask later if it is still relevant.",
                );
                if let Err(error) = agent.resolve_user_question(&request_id, &answers).await {
                    emit_idle_child_resolution_error(config, &child_thread_id, "question", &error);
                }
                return IdleExternalChildInteractionOutcome::Resolved;
            }

            let id = event::next_approval_id();
            let rx = arm_idle_child_response(config, id);
            config.bus.send(AppEvent::UserQuestionRequired {
                session_id: child_session_id.clone(),
                id,
                questions: questions.clone(),
                // External backends own their wait lifecycle, so the daemon
                // has no deadline to expose or suspend.
                expires_at_ms: None,
                held: false,
            });
            crate::emit_external_turn_status(
                config.bus,
                &config.autonomy,
                Some(&child_thread_id),
                child_turn,
                "waiting_human",
                format!(
                    "Awaiting answer: {}",
                    preview.chars().take(80).collect::<String>()
                ),
            )
            .await;

            let response = match wait_for_idle_child_response(
                rx,
                lifecycle_rx,
                config,
                &child_thread_id,
                id,
                &child_session_id,
            )
            .await
            {
                IdleChildResponse::Response(response) => response,
                IdleChildResponse::StopRequested { reason } => {
                    return IdleExternalChildInteractionOutcome::StopRequested { reason };
                }
            };
            let (action, result) = match response {
                Ok(event::ApprovalResponse::Answer { answers }) => (
                    "answer",
                    agent.resolve_user_question(&request_id, &answers).await,
                ),
                Ok(event::ApprovalResponse::Approve | event::ApprovalResponse::ApproveAll) => {
                    let answers = unanswered_question_answers(
                        &questions,
                        "The supervisor let this question through without selecting an option. \
                         Proceed using your best judgment.",
                    );
                    (
                        "approve",
                        agent.resolve_user_question(&request_id, &answers).await,
                    )
                }
                Ok(event::ApprovalResponse::Deny) => (
                    "deny",
                    agent
                        .resolve_approval(&request_id, external_agent::ApprovalDecision::Decline)
                        .await,
                ),
                Ok(event::ApprovalResponse::Skip) => (
                    "skip",
                    agent
                        .resolve_approval(&request_id, external_agent::ApprovalDecision::Decline)
                        .await,
                ),
                Err(_) => (
                    "deny",
                    agent
                        .resolve_approval(&request_id, external_agent::ApprovalDecision::Decline)
                        .await,
                ),
            };
            config.bus.send(AppEvent::ApprovalResolved {
                session_id: child_session_id,
                id,
                action: action.to_string(),
            });
            if let Err(error) = result {
                emit_idle_child_resolution_error(config, &child_thread_id, "question", &error);
            }
            crate::emit_external_turn_status(
                config.bus,
                &config.autonomy,
                Some(&child_thread_id),
                child_turn,
                "running",
                "Question resolved — continuing".to_string(),
            )
            .await;
            IdleExternalChildInteractionOutcome::Resolved
        }
        _ => IdleExternalChildInteractionOutcome::Resolved,
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_idle_child_approval(
    agent: &mut dyn external_agent::ExternalAgent,
    config: &DrainConfig<'_>,
    child_thread_id: &str,
    child_session_id: Option<String>,
    child_turn: usize,
    request_id: String,
    preview: String,
    category: crate::autonomy::ActionCategory,
    lifecycle_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> IdleExternalChildInteractionOutcome {
    let policy = config
        .autonomy
        .read()
        .await
        .external_approval_decision(child_session_id.as_deref(), category);
    let immediate = if policy == crate::autonomy::ExternalApprovalDecision::AutoApprove {
        config.bus.send(AppEvent::AutoApproved {
            preview: preview.clone(),
        });
        Some((external_agent::ApprovalDecision::Accept, "approve"))
    } else if policy == crate::autonomy::ExternalApprovalDecision::Reject
        || (config.headless && config.json_approval.is_none() && config.web_port.is_none())
    {
        Some((external_agent::ApprovalDecision::Decline, "deny"))
    } else {
        None
    };

    if let Some((decision, action)) = immediate {
        let result = agent.resolve_approval(&request_id, decision).await;
        config.bus.send(AppEvent::ApprovalResolved {
            session_id: child_session_id,
            id: 0,
            action: action.to_string(),
        });
        if let Err(error) = result {
            emit_idle_child_resolution_error(config, child_thread_id, "approval", &error);
        }
        return IdleExternalChildInteractionOutcome::Resolved;
    }

    let id = event::next_approval_id();
    let rx = arm_idle_child_response(config, id);
    config.bus.send(AppEvent::ApprovalRequired {
        session_id: child_session_id.clone(),
        id,
        command_preview: preview.clone(),
        category,
    });
    crate::emit_external_turn_status(
        config.bus,
        &config.autonomy,
        Some(child_thread_id),
        child_turn,
        "waiting_approval",
        format!(
            "Awaiting approval: {}",
            preview.chars().take(80).collect::<String>()
        ),
    )
    .await;

    let response = match wait_for_idle_child_response(
        rx,
        lifecycle_rx,
        config,
        child_thread_id,
        id,
        &child_session_id,
    )
    .await
    {
        IdleChildResponse::Response(response) => response,
        IdleChildResponse::StopRequested { reason } => {
            return IdleExternalChildInteractionOutcome::StopRequested { reason };
        }
    };
    let (decision, action) = match response {
        Ok(event::ApprovalResponse::Approve) => {
            (external_agent::ApprovalDecision::Accept, "approve")
        }
        Ok(event::ApprovalResponse::ApproveAll) => (
            external_agent::ApprovalDecision::AcceptForSession,
            "approve_all",
        ),
        Ok(event::ApprovalResponse::Deny) => (external_agent::ApprovalDecision::Decline, "deny"),
        Ok(event::ApprovalResponse::Skip) => (external_agent::ApprovalDecision::Cancel, "skip"),
        Ok(event::ApprovalResponse::Answer { .. }) | Err(_) => {
            (external_agent::ApprovalDecision::Decline, "deny")
        }
    };
    let result = agent.resolve_approval(&request_id, decision).await;
    config.bus.send(AppEvent::ApprovalResolved {
        session_id: child_session_id,
        id,
        action: action.to_string(),
    });
    if let Err(error) = result {
        emit_idle_child_resolution_error(config, child_thread_id, "approval", &error);
    }
    crate::emit_external_turn_status(
        config.bus,
        &config.autonomy,
        Some(child_thread_id),
        child_turn,
        "running",
        "Approval resolved — continuing".to_string(),
    )
    .await;
    IdleExternalChildInteractionOutcome::Resolved
}

pub(crate) fn emit_external_session_goal(
    config: &DrainConfig<'_>,
    session_id: Option<String>,
    goal: Option<types::SessionGoal>,
) {
    if let Some(session_id) = session_id.or_else(|| config.session_id.clone()) {
        config.bus.send(AppEvent::SessionGoal { session_id, goal });
    }
}

/// Validate a backend-reported PR URL for hyperlinking: https with a
/// host, nothing else. The backend gates on GitHub/GHE shapes already,
/// but its output is agent-adjacent data — a prompt-injected session
/// could emit an arbitrary string through this channel, so the dashboard
/// only ever links what passed this check (`None` keeps the chip
/// renderable without a link).
pub(crate) fn validated_pr_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "https" || parsed.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(parsed.into())
}

/// Fold a backend PR-publication notice into the session's sticky
/// display state (`SessionGoal`-shaped: log-persisted, replayed, chip in
/// the dashboard header).
pub(crate) fn emit_external_pr_published(
    config: &DrainConfig<'_>,
    session_id: Option<String>,
    provider: String,
    url: String,
    repo: String,
    identifier: String,
) {
    if let Some(session_id) = session_id.or_else(|| config.session_id.clone()) {
        config.bus.send(AppEvent::SessionPrPublished {
            session_id,
            pr: types::SessionPublishedPr {
                provider,
                repo,
                number: identifier,
                url: validated_pr_url(&url),
            },
        });
    }
}

/// A backend announced its native conversation id after thread start
/// (Claude Code reveals it on the first stdout message of the first turn).
/// Upgrade Intendant's identity and resume records from the placeholder
/// thread id: frontends re-key via `AppEvent::SessionIdentity` and the
/// external overlay makes `--continue`/resume find the native id.
pub(crate) fn persist_native_backend_session_id(config: &DrainConfig<'_>, native_id: &str) {
    let native_id = native_id.trim();
    let Some(backend) = config
        .agent_source
        .as_deref()
        .and_then(external_agent::AgentBackend::from_str_loose)
    else {
        return;
    };
    if !backend.thread_id_is_canonical(native_id) {
        return;
    }
    emit_external_session_identity(
        config.bus,
        config
            .session_id
            .clone()
            .or_else(|| config.alias_session_id.clone()),
        backend.as_short_str(),
        native_id,
    );
    // The bus tee only writes into the daemon-main log; supervisor-spawned
    // session loops never see their own identity event teed back. Record it
    // directly in the owning log — resume resolution
    // (`persisted_external_identity_for_session`) and the wrapper index
    // read THIS session's log, and a forked child whose identity only
    // exists in the main log cannot be resumed. (Main-loop sessions get a
    // duplicate row from the tee; readers take any matching record.)
    if let Ok(mut log) = config.session_log.lock() {
        let wrapper_id = config
            .session_id
            .clone()
            .or_else(|| config.alias_session_id.clone())
            .unwrap_or_else(|| native_id.to_string());
        log.session_identity(&wrapper_id, backend.as_short_str(), native_id);
    }
    if backend == external_agent::AgentBackend::ClaudeCode {
        // Frontends may address the session by either id after the
        // identity upgrade; advertise capabilities under the native id too.
        emit_claude_code_session_capabilities(config.bus, Some(native_id));
    } else if backend == external_agent::AgentBackend::Kimi {
        emit_kimi_session_capabilities(config.bus, Some(native_id));
    } else if backend == external_agent::AgentBackend::Pi {
        emit_pi_session_capabilities(config.bus, Some(native_id));
    } else if backend == external_agent::AgentBackend::Agy {
        emit_agy_session_capabilities(config.bus, Some(native_id));
    }
    let mut launch = crate::session_config::read_log_dir_config(config.log_dir).unwrap_or_default();
    if launch.source.is_none() {
        launch.source = Some(backend.as_short_str().to_string());
    }
    // The codex anchor-fork staging parameters are one-shot spawn inputs:
    // the announced child must never carry them into its durable overlay,
    // or a later resume could observe stale staging paths. The lineage
    // fields (`forked_from`/`fork_relationship`/`fork_anchor`) stay — they
    // document the edge.
    launch.codex_fork_rollout_path = None;
    launch.codex_fork_rollback_turns = None;
    launch.codex_fork_rollback_item_id = None;
    launch.codex_fork_rollback_position = None;
    launch.kimi_fork_rollback_turns = None;
    launch.kimi_fork_expected_horizon = None;
    if let Err(e) = crate::session_config::write_external_overlay(
        &platform::home_dir(),
        backend.as_short_str(),
        native_id,
        &launch,
    ) {
        slog(config.session_log, |l| {
            l.debug(&format!(
                "Persist external overlay for native session id {} failed: {e}",
                short_external_session_id(native_id)
            ))
        });
    }
    // A forked child announcing its own id is the first moment both ends of
    // the lineage edge exist — materialize the lineage relationship now
    // (`fork`, or the persisted kind: `side` for /btw conversations).
    if let Some(parent) = launch
        .forked_from
        .as_deref()
        .map(str::trim)
        .filter(|parent| !parent.is_empty() && *parent != native_id)
    {
        let kind = launch
            .fork_relationship
            .as_deref()
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .unwrap_or("fork");
        // Side children are ephemeral Q&A surfaces — same flag Codex's
        // in-process side start emits; plain forks are durable sessions.
        emit_session_relationship(config.bus, Some(parent), native_id, kind, kind == "side");
    }
}

pub(crate) fn handle_idle_codex_subagent_event(
    config: &DrainConfig<'_>,
    stats: &mut LoopStats,
    child_thread_id: String,
    event: external_agent::AgentEvent,
) {
    note_external_subagent_liveness(stats, &child_thread_id, &event);
    let session_id = Some(child_thread_id.clone());
    match event {
        external_agent::AgentEvent::NativeSessionId { .. } => {
            // Native-id announcements describe the primary conversation;
            // a Codex subagent child never re-keys the session.
        }
        external_agent::AgentEvent::MessageDelta { text } => {
            config.bus.send(AppEvent::ModelResponseDelta {
                session_id,
                text: text.into(),
            });
        }
        external_agent::AgentEvent::Message { text } => {
            persist_external_model_response_for_session_if_needed(
                config,
                Some(&child_thread_id),
                &text,
                None,
            );
            config.send_model_response(AppEvent::ModelResponse {
                session_id,
                turn: stats
                    .codex_subagent_rounds
                    .get(&child_thread_id)
                    .copied()
                    .unwrap_or(0),
                content: text,
                usage: provider::TokenUsage::default(),
                reasoning: None,
                source: config.agent_source.clone(),
            });
        }
        external_agent::AgentEvent::UserMessage { text } => {
            config.bus.send(AppEvent::UserMessageLog {
                session_id,
                content: text,
                user_turn_index: None,
                user_turn_revision: None,
                replacement_for_user_turn_index: None,
                attachments: Vec::new(),
            });
        }
        external_agent::AgentEvent::Reasoning { text } => {
            persist_external_model_response_for_session_if_needed(
                config,
                Some(&child_thread_id),
                "",
                Some(&text),
            );
            config.send_model_response(AppEvent::ModelResponse {
                session_id,
                turn: stats
                    .codex_subagent_rounds
                    .get(&child_thread_id)
                    .copied()
                    .unwrap_or(0),
                content: String::new(),
                usage: provider::TokenUsage::default(),
                reasoning: Some(text),
                source: config.agent_source.clone(),
            });
        }
        external_agent::AgentEvent::Log { level, message } => {
            config.bus.send(AppEvent::LogEntry {
                session_id,
                level,
                source: config
                    .agent_source
                    .clone()
                    .unwrap_or_else(|| "worker".to_string()),
                content: message,
                turn: None,
            });
        }
        external_agent::AgentEvent::BackendError {
            message,
            code,
            details,
            recovery_hint,
            ..
        } => {
            let label = external_agent_log_source(config.agent_source.as_deref());
            let mut content = if let Some(code) = code {
                format!("{label} subagent backend error ({code}): {message}")
            } else {
                format!("{label} subagent backend error: {message}")
            };
            if let Some(details) = details.filter(|s| !s.trim().is_empty()) {
                content.push('\n');
                content.push_str(details.trim());
            }
            if let Some(hint) = recovery_hint {
                content.push_str("\nRecovery: ");
                content.push_str(&hint);
            }
            config.bus.send(AppEvent::LogEntry {
                session_id,
                level: "error".to_string(),
                source: external_agent_log_source(config.agent_source.as_deref()),
                content,
                turn: None,
            });
        }
        external_agent::AgentEvent::ToolStarted {
            item_id,
            tool_name,
            preview,
            message_uuid,
        } => {
            let commands_preview = external_tool_preview_text(&tool_name, &preview)
                .unwrap_or_else(|| tool_name.clone());
            let turn = stats
                .codex_subagent_rounds
                .entry(child_thread_id.clone())
                .or_insert(0);
            *turn += 1;
            config.bus.send(AppEvent::AgentStarted {
                session_id,
                turn: *turn,
                commands_preview,
                item_id: Some(item_id),
                source: config.agent_source.clone(),
                message_uuid,
            });
        }
        external_agent::AgentEvent::FileActivity { .. } => {
            // Git-vitals activity-locus signal: an idle Codex subagent's
            // writes must not retarget any supervising session's git chip
            // (mirrors the drain's primary-conversation-only gating).
        }
        external_agent::AgentEvent::CwdAnnounced { .. } => {
            // Same gating as FileActivity: a subagent thread's working
            // directory is not the supervising session's locus.
        }
        external_agent::AgentEvent::VcsActivity { .. } => {
            // Same gating as FileActivity: a subagent thread's commit
            // must not retarget or wake the supervising session's git
            // probes.
        }
        external_agent::AgentEvent::CodeChangePublished { .. } => {
            // Same gating: a subagent thread's PR must not decorate the
            // supervising session's chip.
        }
        external_agent::AgentEvent::ToolOutputDelta {
            item_id,
            text,
            message_uuid,
        } => {
            let tool_output_limiter = stats
                .codex_subagent_tool_output_limiters
                .entry(child_thread_id.clone())
                .or_default();
            let Some(stdout) = tool_output_limiter.filter(&item_id, text) else {
                return;
            };
            emit_external_tool_output(
                config,
                Some(&child_thread_id),
                stdout,
                Some(&item_id),
                message_uuid.as_deref(),
            );
        }
        external_agent::AgentEvent::ToolCompleted {
            item_id,
            status,
            message_uuid,
        } => {
            if let Some(limiter) = stats
                .codex_subagent_tool_output_limiters
                .get_mut(&child_thread_id)
            {
                if let Some(stdout) = limiter.complete(&item_id) {
                    emit_external_tool_output(
                        config,
                        Some(&child_thread_id),
                        stdout,
                        Some(&item_id),
                        message_uuid.as_deref(),
                    );
                }
            }
            if let external_agent::ToolCompletionStatus::Failed { message } = status {
                let content = external_tool_failure_content(&item_id, &message, None);
                let limiter = stats
                    .codex_subagent_tool_failure_limiters
                    .entry(child_thread_id.clone())
                    .or_default();
                let Some(content) = limiter.filter(content) else {
                    return;
                };
                config.bus.send(AppEvent::LogEntry {
                    session_id,
                    level: "warn".to_string(),
                    source: external_agent_log_source(config.agent_source.as_deref()),
                    content,
                    turn: None,
                });
            }
        }
        external_agent::AgentEvent::TurnCompleted { message } => {
            stats
                .codex_subagent_tool_output_limiters
                .remove(&child_thread_id);
            stats
                .codex_subagent_tool_failure_limiters
                .remove(&child_thread_id);
            emit_child_turn_complete_for_session(config.bus, session_id, "subagent", message);
        }
        external_agent::AgentEvent::TurnLimitRejected { message, .. } => {
            // A limit-rejected child turn ends like a completion; the
            // park machinery is a primary-conversation concern.
            emit_child_turn_complete_for_session(config.bus, session_id, "subagent", message);
        }
        external_agent::AgentEvent::SubAgentToolCall {
            item_id: _,
            tool: _,
            status: _,
            sender_thread_id,
            receiver_thread_ids,
            prompt,
            model,
            reasoning_effort,
            agents,
        } => {
            let subagent_thread_ids = codex_subagent_thread_ids(&receiver_thread_ids, &agents);
            register_external_subagent_children(
                config,
                stats,
                &sender_thread_id,
                &subagent_thread_ids,
                prompt.as_deref(),
                model.as_deref(),
                reasoning_effort.as_deref(),
            );
            for state in &agents {
                emit_external_subagent_state(config, state);
                emit_external_subagent_terminal(config, stats, state);
            }
        }
        external_agent::AgentEvent::Usage { usage } => {
            config.bus.send(AppEvent::UsageSnapshot {
                session_id,
                main: usage.into_model_snapshot(),
                presence: None,
            });
        }
        external_agent::AgentEvent::RateLimitWindows { windows } => {
            config.bus.send(AppEvent::SessionRateLimits {
                session_id,
                windows,
            });
        }
        external_agent::AgentEvent::ActivityUpdate { activity } => {
            // Side/child-thread activity rides the child's session id into
            // the vitals hub, same keying as its usage snapshots.
            config.bus.send(AppEvent::SessionActivity {
                session_id,
                activity,
            });
        }
        external_agent::AgentEvent::ConfigFacts { facts } => {
            config
                .bus
                .send(AppEvent::SessionConfigFacts { session_id, facts });
        }
        external_agent::AgentEvent::GoalUpdated { goal } => {
            emit_external_session_goal(config, Some(child_thread_id), Some(goal));
        }
        external_agent::AgentEvent::GoalCleared => {
            emit_external_session_goal(config, Some(child_thread_id), None);
        }
        // NativeWakeupMarker is emitted for the main thread only — a
        // child-scoped copy would be an adapter bug, never marker truth.
        external_agent::AgentEvent::PlanUpdate { .. }
        | external_agent::AgentEvent::ApprovalRequest { .. }
        | external_agent::AgentEvent::FileApprovalRequest { .. }
        | external_agent::AgentEvent::UserQuestionRequest { .. }
        | external_agent::AgentEvent::DiffUpdated { .. }
        | external_agent::AgentEvent::Terminated { .. }
        | external_agent::AgentEvent::NativeWakeupMarker { .. }
        | external_agent::AgentEvent::Scoped { .. } => {}
    }
}
