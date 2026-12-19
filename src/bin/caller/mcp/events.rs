//! AppEvent observation: the bus listener that folds events into
//! `McpAppState`, session-capability and context-snapshot appliers, and the
//! persisted-log hydration for sessions this process never observed live.

use super::*;

pub(crate) fn apply_session_capabilities_to_mcp_state(
    s: &mut McpAppState,
    session_id: &str,
    capabilities: &crate::types::SessionCapabilities,
) -> bool {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return false;
    }
    let Some(mode) = capabilities.codex_managed_context.as_deref() else {
        return false;
    };
    let enabled = crate::project::codex_managed_context_enabled(mode);
    s.session_codex_managed_context
        .insert(session_id.to_string(), enabled);
    if s.session_id == session_id {
        s.codex_managed_context = enabled;
    }
    true
}

pub(crate) fn usage_snapshot_from_context_snapshot_event(
    source: &str,
    format: &str,
    token_count: Option<u64>,
    token_count_kind: Option<&str>,
    context_window: Option<u64>,
    hard_context_window: Option<u64>,
    raw: &serde_json::Value,
) -> Option<frontend::ModelUsageSnapshot> {
    if token_count_kind != Some("backend_reported") {
        return None;
    }
    let tokens_used = token_count?;
    let context_window = context_window?;
    if context_window == 0 {
        return None;
    }

    let provider = if format.starts_with("openai.") {
        "openai"
    } else if format.starts_with("anthropic.") {
        "anthropic"
    } else if format.starts_with("gemini.") {
        "gemini"
    } else {
        source
    };
    let model = raw
        .get("model")
        .and_then(|value| value.as_str())
        .filter(|model| !model.trim().is_empty())
        .unwrap_or(source);

    Some(frontend::ModelUsageSnapshot {
        provider: provider.to_string(),
        model: model.to_string(),
        tokens_used,
        context_window,
        hard_context_window,
        usage_pct: tokens_used as f64 / context_window as f64 * 100.0,
        prompt_tokens: tokens_used,
        ..Default::default()
    })
}

#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
pub(crate) fn apply_context_snapshot_usage_to_mcp_state(
    s: &mut McpAppState,
    session_id: Option<&str>,
    source: &str,
    format: &str,
    token_count: Option<u64>,
    token_count_kind: Option<&str>,
    context_window: Option<u64>,
    hard_context_window: Option<u64>,
    raw: &serde_json::Value,
) -> bool {
    let Some(main) = usage_snapshot_from_context_snapshot_event(
        source,
        format,
        token_count,
        token_count_kind,
        context_window,
        hard_context_window,
        raw,
    ) else {
        return false;
    };
    let main = s.normalize_main_usage_snapshot(session_id, main);
    s.record_session_usage_snapshot(session_id, main.clone());
    if s.session_id_applies_to_current_session(session_id) {
        s.apply_main_usage_snapshot(main);
    }
    s.complete_pending_rewind_pressure_check_for(session_id);
    true
}

pub(crate) fn context_rewind_record_id_from_message(message: &str) -> Option<String> {
    message
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | ')' | '('))
        .map(|part| {
            part.trim_matches(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')))
        })
        .find(|part| part.starts_with("rewind-") && part.len() > "rewind-".len())
        .map(str::to_string)
}

pub(crate) fn codex_thread_action_result_targets_session(
    requested_session_id: &Option<String>,
    result_session_id: &Option<String>,
) -> bool {
    match requested_session_id {
        Some(requested) => result_session_id.as_deref() == Some(requested.as_str()),
        None => true,
    }
}

/// Spawn a background task that consumes AppEvents and mirrors them into
/// [`McpAppState`], exactly as the TUI's `handle_event` does.
///
/// Returns a handle for cleanup.
/// How long resource-update notifications are coalesced before flushing.
/// During output bursts every fold-loop event used to produce an immediate
/// per-event stdout JSON-RPC write (and a conforming client re-reads the
/// resource per notification); one debounced notification per URI per window
/// carries the same information.
const RESOURCE_NOTIFY_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

/// Upper bound on one notification flush. Notifications are best-effort by
/// design: an open-but-not-draining peer (a wedged stdio reader) must not
/// park the listener — and especially not a teardown flush — indefinitely;
/// on expiry the remaining notifications are dropped.
const RESOURCE_NOTIFY_FLUSH_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// Send `notifications/resources/updated` for every dirty URI the client
/// subscribed to, then clear the dirty set. Unsubscribed URIs are dropped:
/// resource notifications are subscription-scoped in MCP, so a client that
/// never subscribes no longer receives (and re-reads on) unsolicited spam.
/// Bounded by [`RESOURCE_NOTIFY_FLUSH_BUDGET`] — best effort, never a park.
async fn flush_resource_notifications(
    state: &SharedMcpState,
    peer: &Arc<Mutex<Option<rmcp::Peer<RoleServer>>>>,
    dirty: &mut std::collections::HashSet<String>,
) {
    if dirty.is_empty() {
        return;
    }
    let mut subscribed: Vec<String> = {
        let s = state.read().await;
        dirty
            .iter()
            .filter(|uri| s.subscribed_resource_uris.contains(*uri))
            .cloned()
            .collect()
    };
    dirty.clear();
    if subscribed.is_empty() {
        return;
    }
    subscribed.sort();
    let send_all = async {
        let peer_guard = peer.lock().await;
        let Some(ref p) = *peer_guard else {
            return;
        };
        for uri in subscribed {
            let _ = p
                .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri))
                .await;
        }
    };
    let _ = tokio::time::timeout(RESOURCE_NOTIFY_FLUSH_BUDGET, send_all).await;
}

pub fn spawn_event_listener(
    state: SharedMcpState,
    mut event_rx: tokio::sync::broadcast::Receiver<AppEvent>,
    peer: Arc<Mutex<Option<rmcp::Peer<RoleServer>>>>,
    bus: EventBus,
    human_question_path: Option<crate::event::SharedQuestionPath>,
    control_tx: Option<broadcast::Sender<String>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut dirty_resources: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut flush_deadline: Option<tokio::time::Instant> = None;
        loop {
            let event = tokio::select! {
                event = event_rx.recv() => match event {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        // Liveness note: this arm is UNREACHABLE in the
                        // production wiring. This task owns `bus` (an
                        // EventBus holding a `broadcast::Sender<AppEvent>`)
                        // for its whole life to serve deferred control
                        // commands, and a broadcast receiver only reports
                        // Closed once every sender is dropped — our own
                        // clone keeps the channel open. Real teardown is
                        // process exit (`run_mcp_server` detaches the
                        // JoinHandle), where the stdio peer is gone anyway;
                        // the reachable final-flush seam is the should_quit
                        // check after control commands below. Kept as
                        // defense in depth for a future wiring where the
                        // listener no longer holds a sender.
                        flush_resource_notifications(&state, &peer, &mut dirty_resources).await;
                        break;
                    }
                },
                // NOTE: the async expression is evaluated even when the
                // precondition is false, so the disabled arm must not
                // unwrap a missing deadline.
                _ = tokio::time::sleep_until(
                    flush_deadline.unwrap_or_else(tokio::time::Instant::now),
                ), if flush_deadline.is_some() => {
                    flush_resource_notifications(&state, &peer, &mut dirty_resources).await;
                    flush_deadline = None;
                    continue;
                }
            };
            let mut resource_changed: Option<&str> = None;
            let mut deferred_control_msg: Option<ControlMsg> = None;

            {
                let mut s = state.write().await;
                // Exhaustive match — no wildcard. Adding a new AppEvent variant
                // will cause a compile error here, enforcing parity.
                match event {
                    AppEvent::LogEntry { .. }
                    | AppEvent::CuActionExecuted { .. }
                    | AppEvent::SessionNote { .. }
                    | AppEvent::UserNotification { .. }
                    | AppEvent::UserMessageRewind { .. }
                    | AppEvent::UserMessageEditStatus { .. }
                    | AppEvent::UserMessageLog { .. }
                    | AppEvent::ExternalAgentChanged { .. }
                    | AppEvent::AutonomyChanged { .. }
                    | AppEvent::CapacityState { .. }
                    | AppEvent::CodexThreadActionRequested { .. }
                    | AppEvent::ExternalFollowUpRequested { .. }
                    | AppEvent::FollowUpCancelRequested { .. }
                    | AppEvent::SessionStopRequested { .. }
                    | AppEvent::ReloadBackendCredentials { .. }
                    | AppEvent::BackendCredentialsReloadProgress { .. }
                    | AppEvent::BackendCredentialAccount { .. }
                    | AppEvent::SessionRelationship { .. }
                    | AppEvent::SessionForkResult { .. }
                    | AppEvent::TaskReceived { .. }
                    | AppEvent::SessionGoal { .. }
                    | AppEvent::SessionPrPublished { .. }
                    | AppEvent::SessionVitals { .. }
                    | AppEvent::SessionActivity { .. }
                    | AppEvent::SessionRateLimits { .. }
                    | AppEvent::SessionClaudeAuthMode { .. }
                    | AppEvent::SessionConfigFacts { .. }
                    | AppEvent::SessionRecoveredFacts { .. }
                    | AppEvent::SessionRenameResult { .. }
                    | AppEvent::SessionAgentConfigResult { .. }
                    | AppEvent::ClaudeConfigChanged { .. }
                    | AppEvent::KimiConfigChanged { .. }
                    | AppEvent::SharedView { .. }
                    | AppEvent::DisplayRequestRaised { .. }
                    | AppEvent::DisplayRequestResolved { .. }
                    | AppEvent::BrowserWorkspaceChanged { .. }
                    | AppEvent::AgendaChanged { .. }
                    | AppEvent::AgendaAskOutcome { .. }
                    | AppEvent::MemoryChanged { .. }
                    | AppEvent::ExternalAgentsChanged { .. }
                    | AppEvent::CoordinationRadar { .. } => {} // Derived events — handled by outbound broadcaster
                    AppEvent::CodexConfigChanged {
                        managed_context, ..
                    } => {
                        if let Some(mode) = managed_context {
                            s.configured_codex_managed_context =
                                crate::project::codex_managed_context_enabled(&mode);
                            if !s.is_active_codex_session() {
                                s.codex_managed_context = s.configured_codex_managed_context;
                            }
                            resource_changed = Some("intendant://status");
                        }
                    }
                    AppEvent::SessionCapabilities {
                        ref session_id,
                        ref capabilities,
                    } => {
                        if apply_session_capabilities_to_mcp_state(&mut s, session_id, capabilities)
                        {
                            resource_changed = Some("intendant://status");
                        }
                    }
                    AppEvent::ContextSnapshot {
                        ref session_id,
                        ref source,
                        ref format,
                        token_count,
                        ref token_count_kind,
                        context_window,
                        hard_context_window,
                        ref raw,
                        ..
                    } => {
                        if apply_context_snapshot_usage_to_mcp_state(
                            &mut s,
                            session_id.as_deref(),
                            source,
                            format,
                            token_count,
                            token_count_kind.as_deref(),
                            context_window,
                            hard_context_window,
                            raw,
                        ) {
                            resource_changed = Some("intendant://status");
                        }
                    }
                    AppEvent::SessionIdentity {
                        ref session_id,
                        ref source,
                        ref backend_session_id,
                    } => {
                        s.link_session_aliases(session_id, backend_session_id);
                        // Custody hook (live pump only — hydration replays
                        // must not touch lease state): an external session
                        // announcing itself while its source's oauth lease
                        // is active runs on the materialized home, so its
                        // expiry cleanup must wait for the session's end.
                        crate::credential_leases::note_leased_session_running(
                            source,
                            &[session_id.as_str(), backend_session_id.as_str()],
                        );
                        if !session_id.is_empty() {
                            s.session_sources.insert(session_id.clone(), source.clone());
                        }
                        if !backend_session_id.is_empty() {
                            s.session_sources
                                .insert(backend_session_id.clone(), source.clone());
                        }
                        if source.eq_ignore_ascii_case("codex") {
                            if let Some(enabled) =
                                s.session_codex_managed_context.get(session_id).copied()
                            {
                                s.session_codex_managed_context
                                    .insert(backend_session_id.clone(), enabled);
                            } else if let Some(enabled) = s
                                .session_codex_managed_context
                                .get(backend_session_id)
                                .copied()
                            {
                                s.session_codex_managed_context
                                    .insert(session_id.clone(), enabled);
                            }
                        }
                        if s.session_id.is_empty()
                            || s.session_id == session_id.as_str()
                            || s.session_id == backend_session_id.as_str()
                        {
                            s.active_session_source = Some(source.clone());
                        }
                        resource_changed = Some("intendant://status");
                    }
                    AppEvent::CodexThreadActionResult {
                        session_id,
                        action,
                        success,
                        message,
                        record_id,
                    } => {
                        if action == "rewind_context" {
                            s.note_context_rewind_result_for(
                                session_id.as_deref(),
                                success,
                                record_id.as_deref(),
                                &message,
                            );
                            resource_changed = Some("intendant://status");
                        }
                    }
                    AppEvent::UsageSnapshot {
                        session_id,
                        main,
                        presence,
                    } => {
                        let main =
                            s.normalize_main_usage_snapshot(session_id.as_deref(), main.clone());
                        s.record_session_usage_snapshot(session_id.as_deref(), main.clone());
                        let applies_to_current_session =
                            s.session_id_applies_to_current_session(session_id.as_deref());
                        if applies_to_current_session {
                            s.apply_main_usage_snapshot(main);
                            if let Some(presence) = presence {
                                s.presence_provider_name = Some(presence.provider);
                                s.presence_model_name = Some(presence.model);
                                s.presence_tokens = presence.tokens_used;
                                s.presence_context_window = presence.context_window;
                                s.presence_usage_pct = presence.usage_pct;
                            }
                        }
                        s.complete_pending_rewind_pressure_check_for(session_id.as_deref());
                        resource_changed = Some("intendant://status");
                    }
                    AppEvent::Tick => {
                        // Detect stuck phases — warn every 30s after 120s
                        if matches!(
                            s.phase,
                            Phase::Thinking | Phase::RunningAgent | Phase::Orchestrating
                        ) {
                            let elapsed = s.phase_entered_at.elapsed().as_secs();
                            if elapsed >= 120 && elapsed % 30 == 0 {
                                let phase_name = phase_to_str(&s.phase).to_string();
                                s.push_log(
                                    LogLevel::Warn,
                                    format!(
                                        "Phase '{}' active for {}s (possible stuck state)",
                                        phase_name, elapsed
                                    ),
                                );
                                resource_changed = Some("intendant://logs");
                            }
                        }
                    }
                    AppEvent::StatusUpdate {
                        turn,
                        ref phase,
                        ref session_id,
                        ref task,
                        ..
                    } => {
                        s.note_session_phase(
                            Some(session_id),
                            Some(turn),
                            phase_from_status_str(phase),
                            Some(task),
                        );
                        if status_task_is_external_turn_progress(task) {
                            s.note_session_round(Some(session_id), turn);
                        }
                        resource_changed = Some("intendant://status");
                    }
                    AppEvent::TurnStarted {
                        turn,
                        budget_pct,
                        ref session_id,
                        remaining: _,
                    } => {
                        s.turn = turn;
                        s.budget_pct = budget_pct;
                        s.set_phase(Phase::Thinking);
                        s.note_session_phase(
                            session_id.as_deref(),
                            Some(turn),
                            Phase::Thinking,
                            None,
                        );
                        s.push_log(
                            LogLevel::Detail,
                            format!("Turn {} started (budget: {:.1}%)", turn, budget_pct),
                        );
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::ModelResponse {
                        turn,
                        content,
                        usage,
                        reasoning,
                        ..
                    } => {
                        s.session_tokens += usage.total_tokens;
                        let preview = if content.len() > 500 {
                            format!("{}...", truncate_str(&content, 500))
                        } else {
                            content
                        };
                        s.push_log(LogLevel::Model, format!("[T{}] {}", turn, preview));
                        if let Some(r) = reasoning {
                            s.push_log(
                                LogLevel::Debug,
                                format!("[T{}] reasoning: {}...", turn, truncate_str(&r, 100)),
                            );
                        }
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::ModelResponseDelta { .. } => {
                        // Streaming deltas: MCP doesn't need to handle incremental text
                    }

                    AppEvent::JsonExtracted { preview } => {
                        s.push_log(LogLevel::Debug, format!("JSON: {}", preview));
                    }

                    AppEvent::DoneSignal {
                        ref session_id,
                        message,
                    } => {
                        s.note_live_session_lifecycle_change();
                        s.set_phase(Phase::Done);
                        s.note_session_phase(session_id.as_deref(), None, Phase::Done, None);
                        s.push_log(
                            LogLevel::Info,
                            format!("Done: {}", message.as_deref().unwrap_or("task complete")),
                        );
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::AgentStarted {
                        turn,
                        commands_preview,
                        ref session_id,
                        ..
                    } => {
                        s.set_phase(Phase::RunningAgent);
                        s.note_session_phase(
                            session_id.as_deref(),
                            Some(turn),
                            Phase::RunningAgent,
                            None,
                        );
                        s.push_log(LogLevel::Agent, format!("[T{}] {}", turn, commands_preview));
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::AgentOutput {
                        ref session_id,
                        stdout,
                        stderr,
                        ..
                    } => {
                        s.note_session_phase(
                            session_id.as_deref(),
                            None,
                            Phase::RunningAgent,
                            None,
                        );
                        let formatted = format_agent_output_with_stderr(&stdout, &stderr);
                        if !formatted.is_empty() {
                            let level = if !stderr.is_empty() {
                                LogLevel::Warn
                            } else {
                                LogLevel::Agent
                            };
                            s.push_log(level, formatted);
                        }
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::SubAgentResult { formatted } => {
                        s.push_log(LogLevel::SubAgent, formatted);
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::ContextManagement { turn } => {
                        s.push_log(LogLevel::Detail, format!("[T{}] Context management", turn));
                    }

                    AppEvent::TaskComplete {
                        ref session_id,
                        reason,
                        ..
                    } => {
                        s.note_live_session_lifecycle_change();
                        s.set_phase(Phase::Done);
                        s.note_session_phase(session_id.as_deref(), None, Phase::Done, None);
                        s.push_log(LogLevel::Info, format!("Task complete: {}", reason));
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::BudgetWarning { pct, remaining } => {
                        s.budget_pct = pct;
                        s.push_log(
                            LogLevel::Warn,
                            format!(
                                "Budget warning: {:.1}% used ({} tokens remaining)",
                                pct, remaining
                            ),
                        );
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::BudgetExhausted { remaining } => {
                        s.budget_pct = 100.0;
                        s.push_log(
                            LogLevel::Error,
                            format!("Budget exhausted ({} tokens remaining)", remaining),
                        );
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::SafetyCapReached => {
                        s.note_live_session_lifecycle_change();
                        s.set_phase(Phase::Done);
                        s.push_log(
                            LogLevel::Error,
                            "Safety cap reached (500 turns)".to_string(),
                        );
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::LoopError(msg) => {
                        s.note_live_session_lifecycle_change();
                        s.set_phase(Phase::Done);
                        s.push_log(LogLevel::Error, format!("Error: {}", msg));
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::HumanQuestionDetected { question } => {
                        s.set_phase(Phase::WaitingHuman);
                        s.human_question = Some(question.clone());
                        s.push_log(LogLevel::Info, format!("Human question: {}", question));
                        resource_changed = Some("intendant://pending-input");
                    }

                    AppEvent::HumanResponseSent => {
                        s.human_question = None;
                        s.set_phase(Phase::RunningAgent);
                        s.push_log(LogLevel::Detail, "Human response sent".to_string());
                        resource_changed = Some("intendant://pending-input");
                    }

                    AppEvent::ApprovalRequired {
                        ref session_id,
                        id,
                        command_preview,
                        category,
                    } => {
                        s.set_phase(Phase::WaitingApproval);
                        s.note_session_phase(
                            session_id.as_deref(),
                            None,
                            Phase::WaitingApproval,
                            None,
                        );
                        s.push_log(
                            LogLevel::Info,
                            format!("Approval required [{}]: {}", category, command_preview),
                        );
                        s.pending_approvals.insert(
                            id,
                            PendingApprovalState {
                                id,
                                command_preview,
                                category: category.to_string(),
                                session_id: session_id.clone(),
                            },
                        );
                        resource_changed = Some("intendant://pending-approval");
                    }

                    // Questions carry structured options MCP tools can't
                    // render yet; log them (with the id an `answer_question`
                    // control command needs) without arming the
                    // pending-approval slot — approve/deny must not look
                    // like valid replies.
                    AppEvent::UserQuestionRequired {
                        ref session_id,
                        id,
                        ref questions,
                        ..
                    } => {
                        s.set_phase(Phase::WaitingHuman);
                        s.note_session_phase(
                            session_id.as_deref(),
                            None,
                            Phase::WaitingHuman,
                            None,
                        );
                        s.push_log(
                            LogLevel::Info,
                            format!(
                                "Question for the user (id {}): {}",
                                id,
                                crate::external_output::user_question_preview(questions)
                            ),
                        );
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::DisplayReady { display_id, .. } => {
                        s.note_display_capture_ready(display_id);
                        s.push_log(LogLevel::Detail, format!("Display :{}", display_id));
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::DisplayResize {
                        display_id,
                        width,
                        height,
                    } => {
                        s.push_log(
                            LogLevel::Detail,
                            format!("Display :{} resized to {}x{}", display_id, width, height),
                        );
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::DisplayTaken { display_id } => {
                        s.push_log(
                            LogLevel::Warn,
                            format!("User took control of display :{}", display_id),
                        );
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::DisplayReleased {
                        display_id,
                        ref note,
                    } => {
                        let msg = format!(
                            "User released control of display :{}{}",
                            display_id,
                            note.as_ref()
                                .map(|n| format!(". Note: {}", n))
                                .unwrap_or_default()
                        );
                        s.push_log(LogLevel::Info, msg);
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::UserDisplayGranted {
                        display_id,
                        agent_visible,
                    } => {
                        let active_resolution = s.display_session_resolution_now(display_id);
                        let msg = if agent_visible {
                            user_display_grant_result_message(display_id, active_resolution)
                        } else {
                            format!(
                                "User display {display_id} opened as a private view \
                                 (dashboard-only; not agent-visible)"
                            )
                        };
                        s.push_log(LogLevel::Warn, msg);
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::UserDisplayRevoked {
                        display_id,
                        ref note,
                    } => {
                        s.note_display_capture_lost(display_id);
                        let msg = format!(
                            "User display access revoked (display_id: {}){}",
                            display_id,
                            note.as_ref()
                                .map(|n| format!(". Note: {}", n))
                                .unwrap_or_default()
                        );
                        s.push_log(LogLevel::Info, msg);
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::SessionDirChanged { ref path } => {
                        s.log_dir = path.clone();
                        persist_restart_state(&s.log_dir, &s.controller_restart);
                        // Update the human question monitor's watched path
                        if let Some(ref hqp) = human_question_path {
                            if let Ok(mut p) = hqp.try_write() {
                                *p = path.join("human_question");
                            }
                        }
                    }

                    AppEvent::AutoApproved { ref preview } => {
                        s.push_log(LogLevel::Detail, format!("auto-approved: {}", preview));
                        resource_changed = Some("intendant://logs");
                    }

                    AppEvent::ApprovalResolved { id, ref action, .. } => {
                        s.pending_approvals.remove(&id);
                        if !s.pending_approvals.is_empty() {
                            s.set_phase(Phase::WaitingApproval);
                        } else if action == "deny" {
                            s.set_phase(Phase::Done);
                        } else {
                            s.set_phase(Phase::RunningAgent);
                        }
                        s.push_log(LogLevel::Info, format!("Approval {} (turn {})", action, id));
                        resource_changed = Some(RESOURCE_APPROVAL_URI);
                    }

                    AppEvent::RoundComplete {
                        ref session_id,
                        round,
                        turns_in_round,
                        ..
                    } => {
                        s.round = round;
                        s.set_phase(Phase::WaitingFollowUp);
                        if let Some(session_id) = session_id.as_deref() {
                            s.remove_density_maintenance_satisfied_for_key(session_id);
                        }
                        s.note_session_round(session_id.as_deref(), round);
                        s.note_session_phase(
                            session_id.as_deref(),
                            Some(round),
                            Phase::WaitingFollowUp,
                            None,
                        );
                        s.push_log(
                            LogLevel::Info,
                            format!(
                                "Round {} complete ({} turns). Awaiting follow-up.",
                                round, turns_in_round
                            ),
                        );
                        resource_changed = Some("intendant://status");
                    }

                    AppEvent::ControlCommand(msg) => deferred_control_msg = Some(msg),
                    AppEvent::PresenceUsageUpdate {
                        total_tokens,
                        context_window,
                        usage_pct,
                        provider,
                        model,
                        ..
                    } => {
                        s.presence_tokens = total_tokens;
                        s.presence_context_window = context_window;
                        s.presence_usage_pct = usage_pct;
                        if s.presence_provider_name.is_none() {
                            s.presence_provider_name = Some(provider);
                            s.presence_model_name = Some(model);
                        }
                    }
                    AppEvent::PresenceLog { message, level, .. } => {
                        s.push_log(
                            level.unwrap_or(LogLevel::Info),
                            format!("[presence] {}", message),
                        );
                    }
                    AppEvent::PresenceReady => {
                        if !matches!(s.phase, Phase::WaitingApproval) {
                            s.set_phase(Phase::WaitingFollowUp);
                        }
                    }
                    AppEvent::PresenceConnected { .. } => {
                        s.push_log(
                            LogLevel::Detail,
                            "Browser presence connected — server presence paused".to_string(),
                        );
                    }
                    AppEvent::PresenceDisconnected => {
                        s.push_log(
                            LogLevel::Detail,
                            "Browser presence disconnected — server presence resumed".to_string(),
                        );
                    }
                    AppEvent::VoiceLog { ref text, seq, .. } => {
                        s.push_log(
                            LogLevel::Detail,
                            format!("[presence voice #{}] {}", seq, text),
                        );
                    }
                    AppEvent::PresenceCheckpointReceived { .. } => {
                        // Detail-level, no user-visible log
                    }
                    AppEvent::VoiceDiagnostic { kind, detail } => {
                        s.push_log(LogLevel::Warn, format!("[voice:{}] {}", kind, detail));
                    }
                    AppEvent::VoiceModelRerouted {
                        ref from_model,
                        ref to_model,
                        ..
                    } => {
                        s.push_log(
                            LogLevel::Warn,
                            format!("[voice] backing model rerouted: {from_model} -> {to_model}"),
                        );
                    }
                    AppEvent::UserTranscript { ref text, seq } => {
                        s.push_log(LogLevel::Info, format!("[transcript #{}] {}", seq, text));
                    }
                    AppEvent::LiveUsageUpdate { .. } => {
                        // Broadcast-only — handled by outbound event converter.
                    }
                    AppEvent::RecordingStarted { ref stream_name } => {
                        s.push_log(
                            LogLevel::Detail,
                            format!("Recording started: {}", stream_name),
                        );
                    }
                    AppEvent::RecordingStopped { ref stream_name } => {
                        s.push_log(
                            LogLevel::Detail,
                            format!("Recording stopped: {}", stream_name),
                        );
                    }
                    AppEvent::RecordingError {
                        ref stream_name,
                        ref message,
                    } => {
                        s.push_log(
                            LogLevel::Warn,
                            format!("Recording error ({}): {}", stream_name, message),
                        );
                    }
                    AppEvent::RecordingDeleted { ref stream_name } => {
                        s.push_log(
                            LogLevel::Info,
                            format!("Recording deleted: {}", stream_name),
                        );
                    }
                    AppEvent::SessionStarted {
                        ref session_id,
                        ref task,
                    } => {
                        s.note_live_session_lifecycle_change();
                        s.session_id = session_id.clone();
                        s.task_description = task.clone().unwrap_or_default();
                        s.turn = 0;
                        s.session_tokens = 0;
                        s.session_prompt_tokens = 0;
                        s.session_completion_tokens = 0;
                        s.session_cached_tokens = 0;
                        s.session_cache_creation_tokens = 0;
                        s.active_session_source = s.session_sources.get(session_id).cloned();
                        if s.is_active_codex_session() {
                            let enabled = s
                                .session_codex_managed_context
                                .get(session_id)
                                .copied()
                                .unwrap_or(s.configured_codex_managed_context);
                            s.session_codex_managed_context
                                .insert(session_id.clone(), enabled);
                            s.codex_managed_context = enabled;
                        }
                        s.set_phase(Phase::Thinking);
                        s.note_session_phase(
                            Some(session_id),
                            Some(0),
                            Phase::Thinking,
                            task.as_deref(),
                        );
                        s.push_log(
                            LogLevel::Info,
                            format!(
                                "Session started: {} — {}",
                                session_id,
                                task.as_deref().unwrap_or("(no task)")
                            ),
                        );
                    }
                    AppEvent::SessionAttached {
                        ref session_id,
                        ref source,
                    } => {
                        s.push_log(
                            LogLevel::Info,
                            format!("Session attached: {} ({})", session_id, source),
                        );
                    }
                    AppEvent::SessionEnded {
                        ref session_id,
                        ref reason,
                        ..
                    } => {
                        // Custody hook (live pump only): release the
                        // session's leased-home registration under every
                        // alias BEFORE note_session_ended may prune the
                        // alias table; a deferred expired home is deleted
                        // at this exit instead of the next timer sweep.
                        let related = s.session_related_ids(session_id);
                        let related: Vec<&str> = related.iter().map(String::as_str).collect();
                        crate::credential_leases::note_session_ended_for_leases(&related);
                        s.note_session_ended(session_id);
                        s.push_log(
                            LogLevel::Info,
                            format!("Session ended: {} — {}", session_id, reason),
                        );
                    }
                    AppEvent::DebugScreenReady { display_id } => {
                        s.push_log(
                            LogLevel::Info,
                            format!("Debug screen ready on :{}", display_id),
                        );
                    }
                    AppEvent::DebugScreenTornDown { display_id } => {
                        s.push_log(
                            LogLevel::Info,
                            format!("Debug screen :{} torn down", display_id),
                        );
                    }
                    AppEvent::LiveAudioStarted { id, provider } => {
                        s.push_log(
                            LogLevel::Info,
                            format!("Live audio '{}' started ({})", id, provider),
                        );
                    }
                    AppEvent::LiveAudioProgress {
                        id,
                        state,
                        elapsed_secs,
                        ..
                    } => {
                        s.push_log(
                            LogLevel::Detail,
                            format!("Live audio '{}': {} ({:.0}s)", id, state, elapsed_secs),
                        );
                    }
                    AppEvent::LiveAudioCompleted {
                        id,
                        status,
                        quarantine_count,
                    } => {
                        let q_note = if quarantine_count > 0 {
                            format!(" ({} quarantined)", quarantine_count)
                        } else {
                            String::new()
                        };
                        s.push_log(
                            LogLevel::Info,
                            format!("Live audio '{}': {}{}", id, status, q_note),
                        );
                    }
                    AppEvent::DisplayMetrics { .. }
                    | AppEvent::FileChanged { .. }
                    | AppEvent::UploadReady { .. }
                    | AppEvent::UploadDeleted { .. }
                    | AppEvent::SnapshotCreated { .. }
                    | AppEvent::RolledBack { .. }
                    | AppEvent::Redone { .. }
                    | AppEvent::HistoryPruned { .. }
                    | AppEvent::ConversationRollbackRequested { .. }
                    | AppEvent::ConversationRolledBack { .. } => {
                        // Broadcast-only — handled by outbound event converter.
                    }
                    AppEvent::SessionFileActivity { .. }
                    | AppEvent::SessionCwdAnnounced { .. }
                    | AppEvent::SessionVcsActivity { .. } => {
                        // Internal git-vitals activity-locus/freshness
                        // signals — no MCP surface.
                    }
                    AppEvent::DisplayCaptureLost {
                        display_id,
                        ref reason,
                        ..
                    } => {
                        s.note_display_capture_lost(display_id);
                        s.push_log(
                            LogLevel::Warn,
                            format!("Display :{} capture lost: {}", display_id, reason),
                        );
                    }
                    AppEvent::VirtualDisplayCreateFailed { ref reason } => {
                        s.push_log(LogLevel::Warn, reason.clone());
                    }
                    AppEvent::VirtualDisplayCaptureLost { .. }
                    | AppEvent::VirtualDisplayCaptureReadiness { .. } => {
                        // Internal generation-bound lifecycle input. The
                        // display owner emits the public retirement only
                        // after validating the active generation.
                    }
                    AppEvent::DisplayApprovalPending {
                        display_id,
                        backend,
                    } => {
                        if s.note_display_approval_pending(display_id, backend) {
                            resource_changed = Some("intendant://logs");
                        }
                    }
                    AppEvent::InterruptRequested { ref session_id } => {
                        s.set_phase(Phase::Interrupting);
                        s.note_session_phase(
                            session_id.as_deref(),
                            None,
                            Phase::Interrupting,
                            None,
                        );
                        s.push_log(LogLevel::Info, "Interrupt requested".to_string());
                        resource_changed = Some("intendant://status");
                    }
                    AppEvent::Interrupted {
                        ref session_id,
                        ref reason,
                        ..
                    } => {
                        s.note_live_session_lifecycle_change();
                        s.set_phase(Phase::Interrupted);
                        s.note_session_phase(session_id.as_deref(), None, Phase::Interrupted, None);
                        s.push_log(LogLevel::Info, format!("Interrupted: {}", reason));
                        resource_changed = Some("intendant://status");
                    }
                    AppEvent::SteerRequested {
                        ref text, ref id, ..
                    } => {
                        let preview: String = text.chars().take(80).collect();
                        let suffix = if text.chars().count() > 80 { "..." } else { "" };
                        let id_part = if id.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", id)
                        };
                        s.push_log(
                            LogLevel::Info,
                            format!("Steer requested{}: {}{}", id_part, preview, suffix),
                        );
                        resource_changed = Some("intendant://logs");
                    }
                    AppEvent::SteerQueued {
                        ref id, ref reason, ..
                    } => {
                        let id_part = if id.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", id)
                        };
                        s.push_log(
                            LogLevel::Info,
                            format!("Steer queued{}: {}", id_part, reason),
                        );
                        resource_changed = Some("intendant://logs");
                    }
                    AppEvent::SteerAccepted {
                        ref id, ref reason, ..
                    } => {
                        let id_part = if id.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", id)
                        };
                        s.push_log(
                            LogLevel::Info,
                            format!("Steer accepted{}: {}", id_part, reason),
                        );
                        resource_changed = Some("intendant://logs");
                    }
                    AppEvent::SteerDelivered {
                        ref id, mid_turn, ..
                    } => {
                        let id_part = if id.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", id)
                        };
                        let mode = if mid_turn {
                            "mid-turn"
                        } else {
                            "turn boundary"
                        };
                        s.push_log(
                            LogLevel::Info,
                            format!("Steer delivered{} ({})", id_part, mode),
                        );
                        resource_changed = Some("intendant://logs");
                    }
                    AppEvent::SteerCancelRequested { .. } => {}
                    AppEvent::SteerCancelled {
                        ref id, ref reason, ..
                    } => {
                        let id_part = if id.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", id)
                        };
                        s.push_log(
                            LogLevel::Info,
                            format!("Steer cancelled{}: {}", id_part, reason),
                        );
                        resource_changed = Some("intendant://logs");
                    }
                    AppEvent::SteerCancelFailed {
                        ref id, ref reason, ..
                    } => {
                        let id_part = if id.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", id)
                        };
                        s.push_log(
                            LogLevel::Warn,
                            format!("Steer cancel failed{}: {}", id_part, reason),
                        );
                        resource_changed = Some("intendant://logs");
                    }
                    AppEvent::FollowUpStatus {
                        ref id,
                        ref status,
                        ref reason,
                        ..
                    } => {
                        let id_part = if id.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", id)
                        };
                        let suffix = reason
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map(|s| format!(": {}", s))
                            .unwrap_or_default();
                        s.push_log(
                            LogLevel::Info,
                            format!("Follow-up {}{}{}", status, id_part, suffix),
                        );
                        resource_changed = Some("intendant://logs");
                    }
                }
            }

            // Mark changed resources dirty and coalesce the notifications:
            // both the event's own resource and a control command's are
            // recorded (the historical single slot dropped the first when a
            // deferred control command followed in the same iteration).
            if let Some(uri) = resource_changed {
                dirty_resources.insert(uri.to_string());
            }
            let mut control_processed = false;
            if let Some(msg) = deferred_control_msg {
                control_processed = true;
                if let Some(uri) = handle_control_command_mcp(&state, &bus, &control_tx, msg).await
                {
                    dirty_resources.insert(uri.to_string());
                }
            }
            // The Quit control command is the only in-process teardown seam
            // this task can observe (the channel cannot close under us —
            // see the Closed-arm note): flush pending notifications now
            // instead of letting the process exit inside the debounce
            // window.
            if control_processed && state.read().await.should_quit {
                flush_resource_notifications(&state, &peer, &mut dirty_resources).await;
                flush_deadline = None;
            } else if !dirty_resources.is_empty() && flush_deadline.is_none() {
                flush_deadline = Some(tokio::time::Instant::now() + RESOURCE_NOTIFY_DEBOUNCE);
            }
        }
    })
}

pub(crate) fn apply_observed_event_to_mcp_state(s: &mut McpAppState, event: &AppEvent) -> bool {
    match event {
        AppEvent::ExternalAgentChanged { agent } => {
            s.external_agent = agent
                .as_deref()
                .and_then(crate::external_agent::AgentBackend::from_str_loose);
            true
        }
        AppEvent::CodexConfigChanged {
            managed_context, ..
        } => {
            if let Some(mode) = managed_context {
                s.configured_codex_managed_context =
                    crate::project::codex_managed_context_enabled(mode);
                if !s.is_active_codex_session() {
                    s.codex_managed_context = s.configured_codex_managed_context;
                }
                return true;
            }
            false
        }
        AppEvent::SessionIdentity {
            session_id,
            source,
            backend_session_id,
        } => {
            s.link_session_aliases(session_id, backend_session_id);
            if !session_id.is_empty() {
                s.session_sources.insert(session_id.clone(), source.clone());
            }
            if !backend_session_id.is_empty() {
                s.session_sources
                    .insert(backend_session_id.clone(), source.clone());
            }
            if source.eq_ignore_ascii_case("codex") {
                if let Some(enabled) = s.session_codex_managed_context.get(session_id).copied() {
                    s.session_codex_managed_context
                        .insert(backend_session_id.clone(), enabled);
                } else if let Some(enabled) = s
                    .session_codex_managed_context
                    .get(backend_session_id)
                    .copied()
                {
                    s.session_codex_managed_context
                        .insert(session_id.clone(), enabled);
                }
            }
            if s.session_id.is_empty()
                || s.session_id == session_id.as_str()
                || s.session_id == backend_session_id.as_str()
            {
                s.active_session_source = Some(source.clone());
            }
            true
        }
        AppEvent::SessionCapabilities {
            session_id,
            capabilities,
        } => apply_session_capabilities_to_mcp_state(s, session_id, capabilities),
        AppEvent::ContextSnapshot {
            session_id,
            source,
            format,
            token_count,
            token_count_kind,
            context_window,
            hard_context_window,
            raw,
            ..
        } => apply_context_snapshot_usage_to_mcp_state(
            s,
            session_id.as_deref(),
            source,
            format,
            *token_count,
            token_count_kind.as_deref(),
            *context_window,
            *hard_context_window,
            raw,
        ),
        AppEvent::SessionStarted { session_id, task } => {
            s.note_live_session_lifecycle_change();
            s.session_id = session_id.clone();
            s.task_description = task.clone().unwrap_or_default();
            s.turn = 0;
            s.session_tokens = 0;
            s.session_prompt_tokens = 0;
            s.session_completion_tokens = 0;
            s.session_cached_tokens = 0;
            s.session_cache_creation_tokens = 0;
            s.active_session_source = s.session_sources.get(session_id).cloned();
            if s.is_active_codex_session() {
                let enabled = s
                    .session_codex_managed_context
                    .get(session_id)
                    .copied()
                    .unwrap_or(s.configured_codex_managed_context);
                s.session_codex_managed_context
                    .insert(session_id.clone(), enabled);
                s.codex_managed_context = enabled;
            }
            s.set_phase(Phase::Thinking);
            s.note_session_phase(Some(session_id), Some(0), Phase::Thinking, task.as_deref());
            true
        }
        AppEvent::StatusUpdate {
            turn,
            phase,
            session_id,
            task,
            ..
        } => {
            s.note_session_phase(
                Some(session_id),
                Some(*turn),
                phase_from_status_str(phase),
                Some(task),
            );
            if status_task_is_external_turn_progress(task) {
                s.note_session_round(Some(session_id), *turn);
            }
            true
        }
        AppEvent::UsageSnapshot {
            session_id,
            main,
            presence,
        } => {
            let main = s.normalize_main_usage_snapshot(session_id.as_deref(), main.clone());
            if let Some(id) = session_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                s.record_session_usage_snapshot(Some(id), main.clone());
                if s.session_id.is_empty() {
                    s.session_id = id.to_string();
                }
                if let Some(source) = s.session_sources.get(id).cloned() {
                    s.active_session_source = Some(source);
                }
            }
            let applies_to_current_session =
                s.session_id_applies_to_current_session(session_id.as_deref());
            if applies_to_current_session {
                s.apply_main_usage_snapshot(main.clone());
                if let Some(presence) = presence {
                    s.presence_provider_name = Some(presence.provider.clone());
                    s.presence_model_name = Some(presence.model.clone());
                    s.presence_tokens = presence.tokens_used;
                    s.presence_context_window = presence.context_window;
                    s.presence_usage_pct = presence.usage_pct;
                }
                s.complete_pending_rewind_pressure_check_for(session_id.as_deref());
                return true;
            }
            s.complete_pending_rewind_pressure_check_for(session_id.as_deref());
            session_id.is_some()
        }
        AppEvent::CodexThreadActionResult {
            session_id,
            action,
            success,
            message,
            record_id,
        } => {
            if action == "rewind_context" {
                s.note_context_rewind_result_for(
                    session_id.as_deref(),
                    *success,
                    record_id.as_deref(),
                    message,
                );
            }
            true
        }
        AppEvent::SessionEnded { session_id, .. } => {
            s.note_session_ended(session_id);
            true
        }
        AppEvent::SessionDirChanged { path } => {
            s.log_dir = path.clone();
            true
        }
        AppEvent::TurnStarted {
            session_id,
            turn,
            budget_pct,
            ..
        } => {
            s.turn = *turn;
            s.budget_pct = *budget_pct;
            s.set_phase(Phase::Thinking);
            s.note_session_phase(session_id.as_deref(), Some(*turn), Phase::Thinking, None);
            true
        }
        AppEvent::AgentStarted {
            session_id, turn, ..
        } => {
            s.note_session_phase(
                session_id.as_deref(),
                Some(*turn),
                Phase::RunningAgent,
                None,
            );
            true
        }
        AppEvent::AgentOutput { session_id, .. } => {
            s.note_session_phase(session_id.as_deref(), None, Phase::RunningAgent, None);
            true
        }
        AppEvent::DoneSignal { session_id, .. } | AppEvent::TaskComplete { session_id, .. } => {
            s.note_live_session_lifecycle_change();
            s.set_phase(Phase::Done);
            s.note_session_phase(session_id.as_deref(), None, Phase::Done, None);
            true
        }
        AppEvent::ApprovalRequired { session_id, .. } => {
            s.set_phase(Phase::WaitingApproval);
            s.note_session_phase(session_id.as_deref(), None, Phase::WaitingApproval, None);
            true
        }
        AppEvent::RoundComplete {
            session_id, round, ..
        } => {
            s.round = *round;
            s.set_phase(Phase::WaitingFollowUp);
            s.note_session_round(session_id.as_deref(), *round);
            s.note_session_phase(
                session_id.as_deref(),
                Some(*round),
                Phase::WaitingFollowUp,
                None,
            );
            true
        }
        AppEvent::InterruptRequested { session_id } => {
            s.set_phase(Phase::Interrupting);
            s.note_session_phase(session_id.as_deref(), None, Phase::Interrupting, None);
            true
        }
        AppEvent::Interrupted { session_id, .. } => {
            s.note_live_session_lifecycle_change();
            s.set_phase(Phase::Interrupted);
            s.note_session_phase(session_id.as_deref(), None, Phase::Interrupted, None);
            true
        }
        AppEvent::LoopError(_) => {
            s.note_live_session_lifecycle_change();
            s.set_phase(Phase::Done);
            true
        }
        _ => false,
    }
}

pub(crate) fn session_log_dir_matches_requested_session(
    log_dir: &std::path::Path,
    session_id: &str,
) -> bool {
    if log_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == session_id)
    {
        return true;
    }

    let Ok(contents) = std::fs::read_to_string(log_dir.join("session_meta.json")) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&contents)
        .ok()
        .and_then(|meta| {
            meta.get("session_id")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
        .is_some_and(|id| id == session_id)
}

pub(crate) fn requested_session_log_dirs(
    home: &std::path::Path,
    current_log_dir: &std::path::Path,
    session_id: &str,
) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if current_log_dir.join("session.jsonl").is_file()
        && session_log_dir_matches_requested_session(current_log_dir, session_id)
    {
        dirs.push(current_log_dir.to_path_buf());
    }
    if let Some(dir) = crate::session_log::SessionLog::find_session_by_id_in_home(home, session_id)
    {
        if !dirs.iter().any(|existing| existing == &dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Candidate session log dirs whose ledgers may describe `session_id`: the
/// server's primary log dir first (preserving the pre-merge `get_status`
/// behavior), then any dirs [`requested_session_log_dirs`] resolves for the
/// session — supervised parents log under `~/.intendant/logs/<id>/`, which is
/// not necessarily the MCP server's own log dir.
pub(crate) fn status_ledger_candidate_dirs(
    home: &std::path::Path,
    primary_log_dir: &std::path::Path,
    session_id: &str,
) -> Vec<std::path::PathBuf> {
    let mut dirs = vec![primary_log_dir.to_path_buf()];
    let session_id = session_id.trim();
    if !session_id.is_empty() {
        for dir in requested_session_log_dirs(home, primary_log_dir, session_id) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Merge the session's lineage ledger across candidate log dirs: the first
/// dir with a ledger seeds the result and later dirs contribute only groups
/// not already present (keyed by `group_id`), so the primary dir's view wins
/// on conflict.
pub(crate) fn merged_lineage_ledger_for_session(
    dirs: &[std::path::PathBuf],
    session_id: &str,
) -> Option<crate::lineage_ledger::LineageLedger> {
    let mut merged: Option<crate::lineage_ledger::LineageLedger> = None;
    for dir in dirs {
        let Ok(Some(ledger)) = crate::lineage_ledger::read_lineage_ledger(dir, session_id) else {
            continue;
        };
        match merged.as_mut() {
            None => merged = Some(ledger),
            Some(merged) => {
                for group in ledger.groups {
                    if !merged
                        .groups
                        .iter()
                        .any(|existing| existing.group_id == group.group_id)
                    {
                        merged.groups.push(group);
                    }
                }
            }
        }
    }
    merged
}

/// Merge the session's fission ledger DOCUMENT (groups + extension state)
/// across candidate log dirs, with the same first-dir-wins-per-group rule as
/// [`merged_lineage_ledger_for_session`]. Uses the document reader so detach,
/// import, and charter extension state is visible to status consumers.
pub(crate) fn merged_fission_ledger_document_for_session(
    dirs: &[std::path::PathBuf],
    session_id: &str,
) -> Option<crate::fission_ledger::FissionLedgerDocument> {
    let mut merged: Option<crate::fission_ledger::FissionLedgerDocument> = None;
    for dir in dirs {
        let Ok(Some(document)) =
            crate::fission_ledger::read_fission_ledger_document_for_session(dir, session_id)
        else {
            continue;
        };
        match merged.as_mut() {
            None => merged = Some(document),
            Some(merged) => {
                for group in document.groups {
                    if !merged
                        .groups
                        .iter()
                        .any(|existing| existing.group_id == group.group_id)
                    {
                        merged.groups.push(group);
                    }
                }
                for group_ext in document.ext.groups {
                    if !merged
                        .ext
                        .groups
                        .iter()
                        .any(|existing| existing.group_id == group_ext.group_id)
                    {
                        merged.ext.groups.push(group_ext);
                    }
                }
            }
        }
    }
    merged
}

pub(crate) fn hydrate_requested_session_status_from_logs(
    home: &std::path::Path,
    s: &mut McpAppState,
    session_id: &str,
) -> bool {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return false;
    }
    let dirs = requested_session_log_dirs(home, &s.log_dir, session_id);
    if dirs.is_empty() {
        return false;
    }

    // Snapshot/restore bracket for the daemon-global scalars a replay fold
    // can write. Audited against every AppEvent the replay converter can
    // produce whose applier arm writes globals (SessionIdentity,
    // SessionCapabilities, ContextSnapshot, SessionStarted, TurnStarted,
    // AgentStarted/AgentOutput, DoneSignal/TaskComplete, ApprovalRequired,
    // RoundComplete, SessionEnded): turn, ROUND (both RoundComplete's
    // direct write and note_session_round), budget_pct, phase (+
    // phase_entered_at via set_phase), task_description, session_id,
    // active_session_source, codex_managed_context, provider/model names,
    // and the usage scalars (tokens x5, context/hard windows). Two other
    // buckets are safe WITHOUT this bracket, each with its own re-audit
    // trigger: globals the applier can write but no replayable row reaches
    // (presence_*, external_agent, configured_codex_managed_context,
    // log_dir) — re-audit when the replay converter grows a producer; and
    // fields with replayable producers that the hydration applier never
    // writes (pending_approvals, human_question — ApprovalRequired's arm
    // writes only phase state, HumanQuestionDetected has no applier arm) —
    // re-audit when the applier grows a write to them.
    let provider_name = s.provider_name.clone();
    let model_name = s.model_name.clone();
    let turn = s.turn;
    let round = s.round;
    let budget_pct = s.budget_pct;
    let phase = s.phase.clone();
    let phase_entered_at = s.phase_entered_at;
    let session_tokens = s.session_tokens;
    let session_prompt_tokens = s.session_prompt_tokens;
    let session_completion_tokens = s.session_completion_tokens;
    let session_cached_tokens = s.session_cached_tokens;
    let session_cache_creation_tokens = s.session_cache_creation_tokens;
    let context_window = s.context_window;
    let hard_context_window = s.hard_context_window;
    let active_session_id = s.session_id.clone();
    let task_description = s.task_description.clone();
    let active_session_source = s.active_session_source.clone();
    let codex_managed_context = s.codex_managed_context;

    let mut changed = false;
    for dir in dirs {
        // Replay only the tail appended since the last hydration of this
        // log: the fold is a pure last-write-wins state fold (no log-ring
        // pushes), so folding just the new lines lands on the same state
        // as a full replay — without re-reading and re-parsing a growing
        // multi-MB log on every session-scoped `get_status` poll. The
        // cursor is validated against the live file and never advances
        // past an unterminated final line, so partially flushed writes are
        // re-read (and re-applied, idempotently) once complete.
        let path = dir.join("session.jsonl");
        let mut prior = s.session_log_hydration_cursors.get(&path).copied();
        // Coherence backstop: a cursor is only meaningful together with the
        // folded state its consumed prefix produced. If this session has no
        // folded status (pruned bookkeeping, or a cursor left behind by a
        // dir whose basename didn't match the pruned ids), skipping the
        // prefix would answer the query from absent state — force a full
        // replay instead.
        if prior.is_some_and(|cursor| cursor.bytes > 0)
            && s.session_status_for_id(session_id).is_none()
        {
            prior = None;
            s.session_log_hydration_cursors.remove(&path);
        }
        let Some((tail, base)) = read_session_jsonl_tail(&path, prior) else {
            continue;
        };
        // Ordering contract (bounded skew, self-healing): the session log
        // is a LOSSLESS, order-preserving serialization of the same event
        // stream the live listener folds (EventBus::send feeds both lanes
        // the same objects; the broadcast lane may drop under lag, the log
        // lane may not). Rows therefore apply UNGATED, and folding to the
        // log's final state is permanently correct — including through
        // stale terminal rows (Done/Interrupted are resumable here: a
        // later resume row supersedes them in the fold, so suppressing
        // "regressions" by phase kind wedges resumed sessions; proven
        // wrong twice). The only divergence this allows is TRANSIENT: the
        // log-sink consumer lags the live fold by its queue depth, so a
        // replay can land on a state a few events older than live. The
        // window is the sink lag, it self-heals on the next appended rows
        // or live event, and it is strictly narrower than the pre-cursor
        // semantics (which re-folded the whole log on every call).
        // Eliminating even the transient window needs an emission-stamped
        // ordering token on lifecycle events — a cross-lane follow-up
        // noted on PR #343, not patchable here without one.
        //
        // Enter the replay scope (RAII — a panic mid-fold must not leave
        // the state stuck in "hydrating" mode), carrying the hydration
        // TARGET: replays never trigger the over-cap prune, never
        // invalidate the controller-loop cache, and rows lacking a session
        // id (round_complete predates stamping) attribute to the target —
        // never to the daemon's active session (see
        // note_session_ended / note_live_session_lifecycle_change /
        // unattributed_event_session_id).
        let mut replay = s.begin_hydration_replay(session_id);
        let advanced = walk_session_jsonl_tail(&tail, base, |_, line| {
            let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
                return true;
            };
            let Some(event) = crate::session_log::session_log_entry_to_app_event(&entry, &dir)
            else {
                return true;
            };
            changed |= apply_observed_event_to_mcp_state(replay.state(), &event);
            true
        });
        drop(replay);
        s.session_log_hydration_cursors.insert(path, advanced);
    }

    s.provider_name = provider_name;
    s.model_name = model_name;
    s.turn = turn;
    s.round = round;
    s.budget_pct = budget_pct;
    s.phase = phase;
    s.phase_entered_at = phase_entered_at;
    s.session_tokens = session_tokens;
    s.session_prompt_tokens = session_prompt_tokens;
    s.session_completion_tokens = session_completion_tokens;
    s.session_cached_tokens = session_cached_tokens;
    s.session_cache_creation_tokens = session_cache_creation_tokens;
    s.context_window = context_window;
    s.hard_context_window = hard_context_window;
    s.session_id = active_session_id;
    s.task_description = task_description;
    s.active_session_source = active_session_source;
    s.codex_managed_context = codex_managed_context;

    changed
}

fn apply_http_observed_event_to_mcp_state(s: &mut McpAppState, event: &AppEvent) -> bool {
    let mut changed = apply_observed_event_to_mcp_state(s, event);
    match event {
        AppEvent::ApprovalRequired {
            session_id,
            id,
            command_preview,
            category,
        } => {
            s.pending_approvals.insert(
                *id,
                PendingApprovalState {
                    id: *id,
                    command_preview: command_preview.clone(),
                    category: category.to_string(),
                    session_id: session_id.clone(),
                },
            );
            s.push_log(
                LogLevel::Info,
                format!("Approval required [{}]: {}", category, command_preview),
            );
            changed = true;
        }
        AppEvent::ApprovalResolved { id, action, .. } => {
            s.pending_approvals.remove(id);
            if !s.pending_approvals.is_empty() {
                s.set_phase(Phase::WaitingApproval);
            } else if action == "deny" {
                s.set_phase(Phase::Done);
            } else {
                s.set_phase(Phase::RunningAgent);
            }
            s.push_log(LogLevel::Info, format!("Approval {} (turn {})", action, id));
            changed = true;
        }
        _ => {}
    }
    changed
}

/// Lightweight event mirror for the stateless HTTP MCP endpoint used by
/// external agents and `intendant ctl`. It observes pending approval identity
/// as well as status: decisions are dispatched by the HTTP server as
/// session-targeted `ControlMsg`s, while the normal control plane remains the
/// single writer and owns the real responder registry.
pub fn spawn_http_observation_listener(
    state: SharedMcpState,
    mut event_rx: tokio::sync::broadcast::Receiver<AppEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let event = match event_rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let mut s = state.write().await;
            apply_http_observed_event_to_mcp_state(&mut s, &event);
        }
    })
}

// ---------------------------------------------------------------------------
// Tool parameter types
// ---------------------------------------------------------------------------
