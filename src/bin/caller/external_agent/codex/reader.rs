//! The reader task: consumes the codex app-server's stdout JSON-RPC stream,
//! classifies notifications/approvals against the active thread and turn,
//! and translates items into AgentEvents (file changes, web searches, collab
//! agents, plans, rate limits, command output hygiene).

use super::*;

/// Runs on a background tokio task, reading JSONL from the Codex process
/// stdout and dispatching events / resolving pending requests.
#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
pub(crate) async fn reader_task(
    stdout: tokio::process::ChildStdout,
    event_tx: mpsc::UnboundedSender<AgentEvent>,
    pending_requests: PendingRequests,
    pending_approvals: PendingApprovals,
    approval_counter: Arc<AtomicU64>,
    active_thread_id: Arc<Mutex<Option<String>>>,
    active_turn_id: Arc<Mutex<Option<String>>>,
    active_turns: ActiveTurns,
    latest_token_usage: Arc<Mutex<Option<serde_json::Value>>>,
    context_pressure_floor: Arc<Mutex<Option<CodexContextPressureFloor>>>,
    model: Option<String>,
    protocol_watch: Option<crate::external_agent::protocol_watch::ProtocolWatchHandle>,
    writer: SharedCodexWriter,
) {
    let reader = BufReader::new(stdout);
    let mut lines = reader.lines();
    let mut terminal_turns_observed = CodexTerminalObserved::default();
    // Configured effort/model/permission facts ride the config-facts lane
    // (emitted by the adapter after thread start, echoed here via
    // thread/settings/updated) — the activity machine is liveness only.
    let mut notification_state = CodexNotificationState::default();

    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => {
                // EOF — clear any active turn so a later interrupt_turn
                // doesn't fire against a dead process.
                if let Some(watch) = protocol_watch.as_ref() {
                    watch.flush_async().await;
                }
                active_turn_id.lock().await.take();
                active_turns.lock().await.clear();
                // A dead process never settles its turn — retire the
                // activity claim so no phantom "thinking" survives it.
                if let Some(activity) = notification_state.activity.observe(
                    crate::session_activity::ActivityObservation::TurnSettled,
                    crate::session_activity::epoch_seconds(),
                ) {
                    let _ = event_tx.send(AgentEvent::ActivityUpdate { activity });
                }
                let _ = event_tx.send(AgentEvent::Terminated {
                    reason: "Process stdout closed".into(),
                    exit_code: None,
                });
                return;
            }
            Err(e) => {
                if let Some(watch) = protocol_watch.as_ref() {
                    watch.flush_async().await;
                }
                active_turn_id.lock().await.take();
                active_turns.lock().await.clear();
                if let Some(activity) = notification_state.activity.observe(
                    crate::session_activity::ActivityObservation::TurnSettled,
                    crate::session_activity::epoch_seconds(),
                ) {
                    let _ = event_tx.send(AgentEvent::ActivityUpdate { activity });
                }
                let _ = event_tx.send(AgentEvent::Terminated {
                    reason: format!("IO error reading stdout: {}", e),
                    exit_code: None,
                });
                return;
            }
        };

        // Borrow the trimmed view — re-allocating the line (including
        // multi-hundred-KB aggregatedOutput payloads) doubled every read.
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let raw: serde_json::Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(e) => {
                if let Some(watch) = protocol_watch.as_ref() {
                    if let Some(message) = watch.observe(
                        crate::external_agent::protocol_watch::ProtocolFinding::malformed(),
                    ) {
                        let _ = event_tx.send(AgentEvent::Log {
                            level: "warn".to_string(),
                            message,
                        });
                    }
                }
                eprintln!("[codex] failed to parse JSON-RPC message: {e}");
                continue;
            }
        };
        if let Some(watch) = protocol_watch.as_ref() {
            for message in
                watch.observe_all(crate::external_agent::protocol_watch::codex_findings(&raw))
            {
                let _ = event_tx.send(AgentEvent::Log {
                    level: "warn".to_string(),
                    message,
                });
            }
        }
        // Second pass of the settled two-pass protocol-watch design: extract
        // the five envelope fields directly instead of round-tripping the
        // whole parsed tree through serde again (O(fields), not O(tree)).
        let msg = match decode_jsonrpc_message(raw) {
            Some(message) => message,
            None => {
                eprintln!("[codex] failed to decode JSON-RPC message shape");
                continue;
            }
        };

        // 1. Response to our request (has id + result/error, no method)
        if msg.method.is_none() {
            if let Some(id) = msg.id {
                let mut pending = pending_requests.lock().await;
                if let Some(tx) = pending.remove(&id) {
                    if let Some(err) = msg.error {
                        let _ =
                            tx.send(Err(format!("JSON-RPC error {}: {}", err.code, err.message)));
                    } else {
                        let _ = tx.send(Ok(msg.result.unwrap_or(serde_json::Value::Null)));
                    }
                }
            }
            continue;
        }

        let method = msg.method.as_deref().unwrap_or("");

        // 2. Server-to-client request (has method AND id) -- approval requests
        if let Some(jsonrpc_id) = msg.id {
            let params = msg.params.unwrap_or(serde_json::Value::Null);
            if reject_unsupported_server_request(&writer, &event_tx, method, jsonrpc_id).await {
                // Reject on the reader path itself. During initialize the
                // event receiver has not been returned to the supervisor yet,
                // so routing this through the approval drain can deadlock an
                // upgraded app-server that waits for our response.
                continue;
            }

            let request_id = format!(
                "approval-{}",
                approval_counter.fetch_add(1, Ordering::Relaxed)
            );

            pending_approvals.lock().await.insert(
                request_id.clone(),
                PendingApproval {
                    jsonrpc_id,
                    method: method.to_string(),
                    params: params.clone(),
                },
            );

            let (thread_id, turn_id) = codex_event_scope(&params);

            if is_codex_mcp_approval_method(method) {
                // Tool / MCP call approval (e.g. Codex invoking Intendant's
                // own MCP server tools, or an MCP elicitation). Resolved with
                // the `{"action": ...}` shape in `resolve_approval`, which uses
                // the same predicate. Build a best-effort human-readable
                // label — never the bare "<unknown>" placeholder.
                let label = params
                    .pointer("/params/message")
                    .or_else(|| params.pointer("/message"))
                    .or_else(|| params.pointer("/item/name"))
                    .or_else(|| params.pointer("/item/tool"))
                    .or_else(|| params.pointer("/item/toolName"))
                    .or_else(|| params.pointer("/item/title"))
                    .or_else(|| params.pointer("/tool"))
                    .or_else(|| params.pointer("/name"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("MCP tool call ({method})"));
                send_scoped_agent_event(
                    &event_tx,
                    thread_id.as_deref(),
                    turn_id.as_deref(),
                    AgentEvent::ApprovalRequest {
                        request_id,
                        command: label,
                        category: ApprovalCategory::McpTool,
                    },
                );
            } else if method == "item/permissions/requestApproval" {
                send_scoped_agent_event(
                    &event_tx,
                    thread_id.as_deref(),
                    turn_id.as_deref(),
                    AgentEvent::ApprovalRequest {
                        request_id,
                        command: codex_permissions_approval_label(&params),
                        category: ApprovalCategory::PermissionGrant,
                    },
                );
            } else if method == "item/fileChange/requestApproval" {
                let path = params
                    .pointer("/item/path")
                    .or_else(|| params.pointer("/path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("<unknown>")
                    .to_string();
                let diff = params
                    .pointer("/item/diff")
                    .or_else(|| params.pointer("/diff"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                send_scoped_agent_event(
                    &event_tx,
                    thread_id.as_deref(),
                    turn_id.as_deref(),
                    AgentEvent::FileApprovalRequest {
                        request_id,
                        path,
                        diff,
                    },
                );
            } else {
                // item/commandExecution/requestApproval or unknown server requests
                let command = params
                    .pointer("/item/command")
                    .or_else(|| params.pointer("/command"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("<unknown>")
                    .to_string();
                send_scoped_agent_event(
                    &event_tx,
                    thread_id.as_deref(),
                    turn_id.as_deref(),
                    AgentEvent::ApprovalRequest {
                        request_id,
                        command,
                        category: ApprovalCategory::CommandExecution,
                    },
                );
            }
            continue;
        }

        // 3. Notification (has method, no id)
        let params = msg.params.unwrap_or(serde_json::Value::Null);

        // Track active turn id so interrupt_turn() has a target to cancel.
        // Codex emits turn_id in several shapes across versions; accept any
        // top-level `turnId` / `turn_id` / `turn.id` / `thread.lastTurnId`.
        //
        // The app-server stream can include notifications for Codex collab
        // subagent threads. Child or stale scoped notifications must not
        // appear in the active parent turn, mutate parent usage, or complete
        // the parent drain.
        let (thread_id, turn_id) = codex_event_scope(&params);
        let active_thread_snapshot = active_thread_id.lock().await.clone();
        let active_turn_for_thread = if let Some(thread_id) = thread_id.as_deref() {
            active_turns.lock().await.get(thread_id).cloned()
        } else {
            active_turn_id.lock().await.clone()
        };
        let final_answer_completed =
            method == "item/completed" && codex_item_completed_final_answer(&params);
        let terminal_keys = codex_terminal_observation_keys(
            &params,
            turn_id.as_deref(),
            active_turn_for_thread.as_deref(),
            thread_id.as_deref(),
            final_answer_completed,
        );
        let turn_terminal_observed =
            codex_any_terminal_observed(&terminal_turns_observed, &terminal_keys);

        if codex_notification_stale_for_active_turn(
            turn_id.as_deref(),
            active_turn_for_thread.as_deref(),
        ) {
            continue;
        }

        if codex_terminal_notification_already_observed(
            method,
            final_answer_completed,
            turn_terminal_observed,
        ) {
            continue;
        }

        let status_can_complete_turn = method != "thread/status/changed"
            || codex_thread_status_can_complete_turn(
                &params,
                active_turn_for_thread.as_deref(),
                turn_terminal_observed,
            );
        if method == "thread/status/changed" && !status_can_complete_turn {
            continue;
        }

        if method == "thread/tokenUsage/updated" {
            let usage = params
                .get("tokenUsage")
                .cloned()
                .unwrap_or_else(|| params.clone());
            let usage_targets_active_thread = thread_id
                .as_deref()
                .is_none_or(|thread_id| active_thread_snapshot.as_deref() == Some(thread_id));
            let usage = if usage_targets_active_thread {
                let mut latest = latest_token_usage.lock().await;
                let usage = codex_usage_preserving_hard_context_window(usage, latest.as_ref());
                *latest = Some(usage.clone());
                drop(latest);
                update_codex_context_pressure_floor(&context_pressure_floor, &usage).await;
                usage
            } else {
                usage
            };
            let snapshot = codex_usage_snapshot(&usage, model.as_deref().unwrap_or("codex"));
            if let Some(mut snapshot) = snapshot {
                snapshot.limits = notification_state.limit_windows.clone();
                notification_state.latest_usage = Some(snapshot.clone());
                send_scoped_agent_event(
                    &event_tx,
                    thread_id.as_deref(),
                    turn_id.as_deref(),
                    AgentEvent::Usage { usage: snapshot },
                );
            }
        }

        if method == "account/rateLimits/updated" {
            let windows =
                codex_rate_limit_windows(&params, crate::session_activity::epoch_seconds());
            if !windows.is_empty() {
                notification_state.limit_windows = windows.clone();
                // Deliver the report itself (dedicated vitals event, never
                // a bare zero-usage snapshot that would stomp the dashboard
                // meter): the gauges refresh between turns and before the
                // first usage snapshot exists at all.
                send_scoped_agent_event(
                    &event_tx,
                    thread_id.as_deref(),
                    turn_id.as_deref(),
                    AgentEvent::RateLimitWindows { windows },
                );
            }
        }

        match method {
            "turn/started" | "thread/started" => {
                codex_clear_terminal_observed(&mut terminal_turns_observed, &terminal_keys);
                if let (Some(thread_id), Some(turn_id)) = (thread_id.as_deref(), turn_id.as_deref())
                {
                    active_turns
                        .lock()
                        .await
                        .insert(thread_id.to_string(), turn_id.to_string());
                    if active_thread_snapshot.as_deref() == Some(thread_id) {
                        *active_turn_id.lock().await = Some(turn_id.to_string());
                    }
                }
            }
            "turn/completed" | "turn/interrupted" | "turn/failed" => {
                codex_mark_terminal_observed(&mut terminal_turns_observed, &terminal_keys);
                if let Some(thread_id) = thread_id.as_deref() {
                    active_turns.lock().await.remove(thread_id);
                    if active_thread_snapshot.as_deref() == Some(thread_id) {
                        active_turn_id.lock().await.take();
                    }
                } else {
                    active_turn_id.lock().await.take();
                }
            }
            "thread/status/changed" => {
                if codex_thread_status_type(&params)
                    .is_some_and(|status| matches!(status, "completed" | "idle"))
                {
                    codex_mark_terminal_observed(&mut terminal_turns_observed, &terminal_keys);
                    if let Some(thread_id) = thread_id.as_deref() {
                        active_turns.lock().await.remove(thread_id);
                        if active_thread_snapshot.as_deref() == Some(thread_id) {
                            active_turn_id.lock().await.take();
                        }
                    } else {
                        active_turn_id.lock().await.take();
                    }
                }
            }
            "item/completed" if final_answer_completed => {
                codex_mark_terminal_observed(&mut terminal_turns_observed, &terminal_keys);
                if let Some(thread_id) = thread_id.as_deref() {
                    active_turns.lock().await.remove(thread_id);
                    if active_thread_snapshot.as_deref() == Some(thread_id) {
                        active_turn_id.lock().await.take();
                    }
                } else {
                    active_turn_id.lock().await.take();
                }
            }
            _ => {}
        }

        // Activity machine: primary-thread notifications only (the stale
        // and terminal guards above already dropped out-of-turn noise;
        // child collab threads say nothing about this session's phase).
        let targets_primary_thread = match (thread_id.as_deref(), active_thread_snapshot.as_deref())
        {
            (None, _) | (_, None) => true,
            (Some(thread), Some(active)) => thread == active,
        };
        if targets_primary_thread {
            if let Some(activity) = observe_codex_activity(
                &mut notification_state,
                method,
                &params,
                crate::session_activity::epoch_seconds(),
            ) {
                send_scoped_agent_event(
                    &event_tx,
                    thread_id.as_deref(),
                    turn_id.as_deref(),
                    AgentEvent::ActivityUpdate { activity },
                );
            }
        }

        translate_notification_with_scope(
            method,
            &params,
            &event_tx,
            &mut notification_state,
            thread_id.as_deref(),
            turn_id.as_deref(),
            protocol_watch.as_ref(),
        );
    }
}

/// Extract a turn id from a Codex response or notification payload.
///
/// Codex v2 has emitted turn ids under several names across versions; accept
/// the common shapes: `turnId`, `turn_id`, `turn.id`, `thread.lastTurnId`.
pub(crate) fn extract_turn_id(value: &serde_json::Value) -> Option<String> {
    for path in [
        "/turnId",
        "/turn_id",
        "/turn/id",
        "/thread/lastTurnId",
        "/thread/last_turn_id",
    ] {
        if let Some(s) = value.pointer(path).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

pub(crate) fn codex_event_scope(params: &serde_json::Value) -> (Option<String>, Option<String>) {
    (extract_thread_id(params), extract_turn_id(params))
}

/// Single source of truth for "this Codex approval request is an MCP
/// tool-call / elicitation" — used by BOTH the reader (to pick the
/// approval category) and `resolve_approval` (to pick the response
/// shape). The two sides once used different substring sets, so
/// `mcpTool…` requests were classified as MCP but answered in the
/// `{"decision"}` shape, which Codex ignores.
pub(crate) fn is_codex_mcp_approval_method(method: &str) -> bool {
    method.contains("mcpServer") || method.contains("elicit") || method.contains("mcpTool")
}

pub(crate) fn codex_permissions_approval_label(params: &serde_json::Value) -> String {
    let reason = params
        .pointer("/reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cwd = params
        .pointer("/cwd")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let permissions = params
        .pointer("/permissions")
        .unwrap_or(&serde_json::Value::Null);

    let mut requested = Vec::new();
    if permissions
        .pointer("/network/enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        requested.push("network");
    }
    if permissions
        .pointer("/fileSystem")
        .or_else(|| permissions.pointer("/file_system"))
        .is_some()
    {
        requested.push("filesystem");
    }
    let requested = if requested.is_empty() {
        "permissions".to_string()
    } else {
        requested.join(", ")
    };

    match (reason, cwd) {
        (Some(reason), Some(cwd)) => format!("permission grant: {requested}; {reason}; cwd {cwd}"),
        (Some(reason), None) => format!("permission grant: {requested}; {reason}"),
        (None, Some(cwd)) => format!("permission grant: {requested}; cwd {cwd}"),
        (None, None) => format!("permission grant: {requested}"),
    }
}

pub(crate) fn codex_permissions_approval_response(
    params: &serde_json::Value,
    decision: ApprovalDecision,
) -> serde_json::Value {
    match decision {
        ApprovalDecision::Accept | ApprovalDecision::AcceptForSession => {
            let permissions = params
                .pointer("/permissions")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let scope = match decision {
                ApprovalDecision::AcceptForSession => "session",
                _ => "turn",
            };
            serde_json::json!({
                "permissions": permissions,
                "scope": scope,
                "strictAutoReview": false,
            })
        }
        ApprovalDecision::Decline | ApprovalDecision::Cancel => serde_json::json!({
            "permissions": {},
            "scope": "turn",
            "strictAutoReview": false,
        }),
    }
}

pub(crate) fn send_scoped_agent_event(
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
    thread_id: Option<&str>,
    turn_id: Option<&str>,
    event: AgentEvent,
) {
    let _ = event_tx.send(AgentEvent::scoped(
        thread_id.map(str::to_string),
        turn_id.map(str::to_string),
        event,
    ));
}

pub(crate) fn codex_thread_status_type(params: &serde_json::Value) -> Option<&str> {
    match params.get("status")? {
        serde_json::Value::String(status) => Some(status.as_str()),
        serde_json::Value::Object(status) => status.get("type").and_then(|v| v.as_str()),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn codex_notification_targets_active_thread(
    params: &serde_json::Value,
    active_thread_id: Option<&str>,
) -> bool {
    match (extract_thread_id(params), active_thread_id) {
        (Some(event_thread_id), Some(active_thread_id)) => event_thread_id == active_thread_id,
        _ => true,
    }
}

#[cfg(test)]
pub(crate) fn codex_notification_targets_active_turn(
    params: &serde_json::Value,
    active_thread_id: Option<&str>,
    active_turn_id: Option<&str>,
) -> bool {
    if let (Some(event_thread_id), Some(active_thread_id)) =
        (extract_thread_id(params), active_thread_id)
    {
        if event_thread_id != active_thread_id {
            return false;
        }
    }

    if let (Some(event_turn_id), Some(active_turn_id)) = (extract_turn_id(params), active_turn_id) {
        if event_turn_id != active_turn_id {
            return false;
        }
    }

    true
}

pub(crate) fn codex_thread_status_can_complete_turn(
    params: &serde_json::Value,
    active_turn_id: Option<&str>,
    turn_terminal_observed: bool,
) -> bool {
    let Some(status) = codex_thread_status_type(params) else {
        return false;
    };
    if !matches!(status, "completed" | "idle") {
        return false;
    }
    if turn_terminal_observed {
        return false;
    }

    active_turn_id.is_some() || extract_turn_id(params).is_some()
}

pub(crate) fn codex_notification_stale_for_active_turn(
    event_turn_id: Option<&str>,
    active_turn_id: Option<&str>,
) -> bool {
    match (event_turn_id, active_turn_id) {
        (Some(event_turn_id), Some(active_turn_id)) => event_turn_id != active_turn_id,
        _ => false,
    }
}

pub(crate) fn codex_terminal_notification_already_observed(
    method: &str,
    final_answer_completed: bool,
    turn_terminal_observed: bool,
) -> bool {
    if !turn_terminal_observed {
        return false;
    }

    matches!(
        method,
        "turn/completed" | "turn/interrupted" | "turn/failed"
    ) || (method == "item/completed" && final_answer_completed)
}

pub(crate) fn codex_final_answer_item_id(params: &serde_json::Value) -> Option<String> {
    let item = params.get("item").unwrap_or(params);
    item.get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

pub(crate) fn codex_terminal_observation_keys(
    params: &serde_json::Value,
    turn_id: Option<&str>,
    active_turn_id: Option<&str>,
    thread_id: Option<&str>,
    final_answer_completed: bool,
) -> Vec<String> {
    let mut keys = Vec::new();
    if final_answer_completed {
        if let Some(item_id) = codex_final_answer_item_id(params) {
            keys.push(format!("item:{item_id}"));
        }
    }
    if let Some(turn_id) = turn_id.map(str::trim).filter(|id| !id.is_empty()) {
        keys.push(format!("turn:{turn_id}"));
    } else if let Some(active_turn_id) = active_turn_id.map(str::trim).filter(|id| !id.is_empty()) {
        keys.push(format!("turn:{active_turn_id}"));
    } else if let Some(thread_id) = thread_id.map(str::trim).filter(|id| !id.is_empty()) {
        keys.push(format!("thread:{thread_id}"));
    }
    keys.sort();
    keys.dedup();
    keys
}

/// Upper bound on retained terminal-observation keys. Turn/item ids never
/// recur, so an unbounded set grew for the app-server's whole life.
///
/// Why eviction is safe for the turnId-less replay shape
/// (`final_answer_item_id_dedupes_stale_completion_without_turn_id`): the
/// known replay source is Codex re-emitting the thread's LATEST final
/// answer around thread/resume — its `item:` key is at most a couple of
/// turns old (each turn marks ≤ 2 keys), while this cap covers thousands of
/// turns. No in-process mechanism replays items old enough to be evicted;
/// and across an app-server restart the set was ALWAYS empty (it is
/// reader-task state), so pre-eviction code never suppressed ancient
/// replays either — that case is owned by the stale-turn drop for
/// turnId-carrying events and was never this set's contract. If a replay
/// source deeper than this horizon ever appears, a per-thread
/// latest-final-answer map would be the structure to reach for, not a
/// larger cap.
const CODEX_TERMINAL_OBSERVED_CAP: usize = 4096;

/// Insertion-ordered set of observed terminal-event keys, bounded by
/// [`CODEX_TERMINAL_OBSERVED_CAP`]: inserting past the cap evicts the oldest
/// key.
#[derive(Default)]
pub(crate) struct CodexTerminalObserved {
    set: HashSet<String>,
    order: std::collections::VecDeque<String>,
}

impl CodexTerminalObserved {
    fn contains(&self, key: &str) -> bool {
        self.set.contains(key)
    }

    fn insert(&mut self, key: &str) {
        if self.set.contains(key) {
            return;
        }
        while self.order.len() >= CODEX_TERMINAL_OBSERVED_CAP {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        self.set.insert(key.to_string());
        self.order.push_back(key.to_string());
    }

    fn remove(&mut self, key: &str) {
        if self.set.remove(key) {
            self.order.retain(|existing| existing != key);
        }
    }
}

pub(crate) fn codex_any_terminal_observed(
    observed: &CodexTerminalObserved,
    keys: &[String],
) -> bool {
    keys.iter().any(|key| observed.contains(key))
}

pub(crate) fn codex_mark_terminal_observed(observed: &mut CodexTerminalObserved, keys: &[String]) {
    for key in keys {
        observed.insert(key);
    }
}

pub(crate) fn codex_clear_terminal_observed(observed: &mut CodexTerminalObserved, keys: &[String]) {
    for key in keys {
        observed.remove(key);
    }
}

pub(crate) fn codex_item_completed_final_answer(params: &serde_json::Value) -> bool {
    let item = params.get("item").unwrap_or(params);
    if item.get("type").and_then(|v| v.as_str()) != Some("agentMessage") {
        return false;
    }
    if item.get("phase").and_then(|v| v.as_str()) != Some("final_answer") {
        return false;
    }
    !matches!(
        item.get("status").and_then(|v| v.as_str()),
        Some("failed" | "cancelled")
    )
}

pub(crate) fn non_empty_string_at(value: &serde_json::Value, paths: &[&str]) -> Option<String> {
    paths.iter().find_map(|path| {
        value
            .pointer(path)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    })
}

/// Structured file paths of a Codex `fileChange` item, verbatim as the wire
/// item stated them (single-path fields, `paths`/`files` arrays, or the
/// `changes` map's keys — same precedence the preview always used). Feeds
/// both the human preview and `AgentEvent::FileActivity`.
pub(crate) fn codex_file_change_paths(params: &serde_json::Value) -> Vec<String> {
    if let Some(path) = non_empty_string_at(
        params,
        &[
            "/item/path",
            "/item/filePath",
            "/item/file_path",
            "/item/name",
            "/path",
            "/filePath",
            "/file_path",
        ],
    ) {
        return vec![path];
    }

    let item = params.get("item").unwrap_or(params);
    for key in ["paths", "files"] {
        if let Some(values) = item.get(key).and_then(|v| v.as_array()) {
            let mut paths = Vec::new();
            for value in values {
                if let Some(path) = value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| {
                        non_empty_string_at(value, &["/path", "/filePath", "/file_path", "/name"])
                    })
                {
                    paths.push(path);
                }
            }
            if !paths.is_empty() {
                return paths;
            }
        }
    }

    if let Some(changes) = item.get("changes").and_then(|v| v.as_object()) {
        let mut paths: Vec<String> = changes.keys().cloned().collect();
        paths.sort();
        if !paths.is_empty() {
            return paths;
        }
    }

    Vec::new()
}

pub(crate) fn codex_web_search_preview(params: &serde_json::Value) -> String {
    if let Some(query) = non_empty_string_at(
        params,
        &[
            "/item/query",
            "/item/searchQuery",
            "/item/search_query",
            "/item/userQuery",
            "/item/user_query",
            "/item/text",
            "/item/action/query",
            "/item/action/searchQuery",
            "/item/action/search_query",
            "/item/input/query",
            "/item/input/searchQuery",
            "/item/input/search_query",
            "/item/arguments/query",
            "/item/arguments/searchQuery",
            "/item/arguments/search_query",
            "/item/args/query",
            "/item/args/searchQuery",
            "/item/args/search_query",
            "/query",
            "/searchQuery",
            "/search_query",
        ],
    ) {
        return query;
    }

    let item = params.get("item").unwrap_or(params);
    for key in ["queries", "searchQueries", "search_queries"] {
        if let Some(values) = item.get(key).and_then(|v| v.as_array()) {
            let mut queries = Vec::new();
            for value in values {
                if let Some(query) = value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| {
                        non_empty_string_at(
                            value,
                            &["/query", "/searchQuery", "/search_query", "/text"],
                        )
                    })
                {
                    queries.push(query);
                }
            }
            if !queries.is_empty() {
                return queries.join(", ");
            }
        }
    }

    if let Some(url) = non_empty_string_at(
        params,
        &[
            "/item/url",
            "/item/source",
            "/item/action/url",
            "/item/input/url",
            "/item/arguments/url",
            "/item/args/url",
            "/url",
        ],
    ) {
        return url;
    }

    "web search".to_string()
}

pub(crate) fn string_array_at(value: &serde_json::Value, paths: &[&str]) -> Vec<String> {
    paths
        .iter()
        .find_map(|path| {
            value.pointer(path).and_then(|v| v.as_array()).map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    })
                    .collect::<Vec<_>>()
            })
        })
        .unwrap_or_default()
}

pub(crate) fn codex_collab_agent_states(item: &serde_json::Value) -> Vec<SubAgentState> {
    let Some(states) = item
        .get("agentsStates")
        .or_else(|| item.get("agents_states"))
        .and_then(|v| v.as_object())
    else {
        return Vec::new();
    };

    let mut out: Vec<SubAgentState> = states
        .iter()
        .filter_map(|(thread_id, state)| {
            let status = state
                .get("status")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let message = state
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            Some(SubAgentState {
                thread_id: thread_id.clone(),
                status: status.to_string(),
                message,
            })
        })
        .collect();
    out.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
    out
}

pub(crate) fn codex_collab_agent_tool_call(params: &serde_json::Value) -> Option<AgentEvent> {
    let item = params.get("item").unwrap_or(params);
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if item_type != "collabAgentToolCall" {
        return None;
    }

    let item_id = non_empty_string_at(item, &["/id"]).unwrap_or_default();
    let tool = non_empty_string_at(item, &["/tool"]).unwrap_or_else(|| "collabAgent".to_string());
    let status =
        non_empty_string_at(item, &["/status"]).unwrap_or_else(|| "inProgress".to_string());
    let sender_thread_id =
        non_empty_string_at(item, &["/senderThreadId", "/sender_thread_id"]).unwrap_or_default();
    let receiver_thread_ids =
        string_array_at(item, &["/receiverThreadIds", "/receiver_thread_ids"]);
    let prompt = non_empty_string_at(item, &["/prompt"]);
    let model = non_empty_string_at(item, &["/model"]);
    let reasoning_effort = non_empty_string_at(item, &["/reasoningEffort", "/reasoning_effort"]);
    let agents = codex_collab_agent_states(item);

    Some(AgentEvent::SubAgentToolCall {
        item_id,
        tool,
        status,
        sender_thread_id,
        receiver_thread_ids,
        prompt,
        model,
        reasoning_effort,
        agents,
    })
}

/// The command-ish label for a wire `dynamicToolCall` item, derived through
/// the catalog lane's rollout mapping (`rollout::codex_function_call_command`)
/// so live rows and hydrated rows agree: `exec_command`-style calls surface
/// their command argument, every other dynamic tool surfaces its tool name.
/// Freeform custom tools deliver their raw string input as `arguments` — for
/// the exec-shaped ones (codex 0.145's `exec` custom tool) that string IS the
/// command.
pub(crate) fn codex_dynamic_tool_command(item: &serde_json::Value) -> Option<String> {
    let tool = item
        .get("tool")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let arguments = item
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if matches!(tool, "exec" | "exec_command" | "shell" | "bash" | "sh") {
        // Exec-shaped dynamic tools: prefer the command argument whatever
        // the envelope — object arguments ({cmd}/{command}/{script}, via the
        // rollout mapping's exec_command path), else a freeform string input
        // that IS the command.
        let payload = serde_json::json!({ "name": "exec_command", "arguments": arguments.clone() });
        if let Some(command) = rollout::codex_function_call_command(&payload)
            .filter(|command| command != "exec_command")
        {
            return Some(command);
        }
        if let Some(raw) = arguments.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(raw.to_string());
        }
        return Some(tool.to_string());
    }
    let payload = serde_json::json!({ "name": tool, "arguments": arguments });
    rollout::codex_function_call_command(&payload).or_else(|| Some(tool.to_string()))
}

/// Text output of a completed `dynamicToolCall` item: the concatenated
/// `inputText` content items (image/audio entries surface nothing textual).
pub(crate) fn codex_dynamic_tool_output_text(item: &serde_json::Value) -> String {
    let Some(items) = item
        .get("contentItems")
        .or_else(|| item.get("content_items"))
        .and_then(|v| v.as_array())
    else {
        return String::new();
    };
    let mut out = String::new();
    for entry in items {
        if let Some(text) = entry.get("text").and_then(|v| v.as_str()) {
            if !text.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
    }
    out
}

/// A wire `subAgentActivity` item names a collab child thread. codex 0.145
/// multi-agent-v2 spawns announce receivers ONLY here — the accompanying
/// `collabAgentToolCall` items carry empty `receiverThreadIds` (captured
/// live 2026-07-26) — so this is the reader's registration signal for
/// child-thread event routing. Surfaced as a `SubAgentToolCall` whose
/// `receiver_thread_ids` carries the child; the status stays the activity
/// kind verbatim (never "inProgress"), so the drain registers and announces
/// the child without minting a synthetic tool-call activity row.
pub(crate) fn codex_sub_agent_activity_event(
    params: &serde_json::Value,
    thread_id: Option<&str>,
) -> Option<AgentEvent> {
    let item = params.get("item").unwrap_or(params);
    if item.get("type").and_then(|v| v.as_str()) != Some("subAgentActivity") {
        return None;
    }
    let child_thread_id = non_empty_string_at(item, &["/agentThreadId", "/agent_thread_id"])?;
    let item_id = non_empty_string_at(item, &["/id"]).unwrap_or_default();
    let kind = non_empty_string_at(item, &["/kind"]).unwrap_or_else(|| "started".to_string());
    let sender_thread_id = non_empty_string_at(params, &["/threadId", "/thread_id"])
        .or_else(|| thread_id.map(str::to_string))
        .unwrap_or_default();
    Some(AgentEvent::SubAgentToolCall {
        item_id,
        tool: "subAgentActivity".to_string(),
        status: kind,
        sender_thread_id,
        receiver_thread_ids: vec![child_thread_id],
        prompt: None,
        model: None,
        reasoning_effort: None,
        agents: Vec::new(),
    })
}

/// Config-facts echo from a `thread/settings/updated` notification: the
/// applied model / reasoning effort — and, when both halves are present,
/// the approval+sandbox pair — in the server's own words. `None` when the
/// settings carry none of them (e.g. a cwd-only update). A lone
/// approval or sandbox half is dropped rather than guessed into a pair.
pub(crate) fn codex_thread_settings_config_facts(
    params: &serde_json::Value,
) -> Option<crate::types::SessionConfigVitals> {
    let settings = params
        .get("threadSettings")
        .or_else(|| params.get("thread_settings"))?;
    let string_at = |keys: [&str; 2]| -> Option<String> {
        keys.iter()
            .filter_map(|key| settings.get(*key))
            .find_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let model = string_at(["model", "model"]);
    let effort = string_at(["reasoningEffort", "reasoning_effort"]);
    let approval = string_at(["approvalPolicy", "approval_policy"]);
    let sandbox = string_at(["sandbox", "sandbox_mode"]);
    let (permission_mode, permission_kind, permission_echoed) = match (&approval, &sandbox) {
        (Some(approval), Some(sandbox)) => (
            Some(format!("{sandbox} · {approval}")),
            intendant_core::vitals::codex_permission_kind(approval, sandbox).map(str::to_string),
            true,
        ),
        _ => (None, None, false),
    };
    let facts = crate::types::SessionConfigVitals {
        model,
        effort,
        permission_mode,
        permission_kind,
        permission_echoed,
        ..Default::default()
    };
    (facts != crate::types::SessionConfigVitals::default()).then_some(facts)
}

pub(crate) fn codex_plan_entries(params: &serde_json::Value) -> Vec<(String, String, String)> {
    let Some(plan) = params.get("plan").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    plan.iter()
        .filter_map(|entry| {
            let content = entry
                .get("step")
                .or_else(|| entry.get("content"))
                .or_else(|| entry.get("text"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let priority = entry
                .get("priority")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let status = entry
                .get("status")
                .and_then(|v| v.as_str())
                .map(normalize_plan_status)
                .unwrap_or_default();
            Some((content.to_string(), priority, status))
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct CodexNotificationState {
    goal_known_active: bool,
    latest_usage: Option<AgentUsageSnapshot>,
    /// Latest windows from `account/rateLimits/updated`, attached to
    /// outgoing usage snapshots for the vitals limit gauges.
    limit_windows: Vec<crate::types::SessionLimitWindow>,
    command_output_hygiene: HashMap<String, CodexCommandOutputHygiene>,
    /// Wire-fact activity machine for the primary conversation thread
    /// (vitals `activity` section) — fed by [`observe_codex_activity`].
    activity: crate::session_activity::ActivityMachine,
    /// Item ids of the primary thread's currently executing tool items,
    /// so `item/completed` can tell "a tool settled, more still run" from
    /// "all tools settled → awaiting the model again".
    open_tool_items: HashSet<String>,
}

/// Parse an `account/rateLimits/updated` payload (app-server v2 shape:
/// `rateLimits.{primary,secondary}.{usedPercent,windowDurationMins,
/// resetsAt}`, camelCase with snake_case tolerated) into vitals windows,
/// stamped with `observed_at_epoch = now_epoch` (the report is fresh at
/// parse time).
pub(crate) fn codex_rate_limit_windows(
    params: &serde_json::Value,
    now_epoch: u64,
) -> Vec<crate::types::SessionLimitWindow> {
    let snapshot = params
        .get("rateLimits")
        .or_else(|| params.get("rate_limits"))
        .unwrap_or(params);
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(window) = snapshot.get(key) else {
            continue;
        };
        let Some(used) = window
            .get("usedPercent")
            .or_else(|| window.get("used_percent"))
            .and_then(|v| v.as_f64())
        else {
            continue;
        };
        let minutes = window
            .get("windowDurationMins")
            .or_else(|| window.get("window_duration_mins"))
            .or_else(|| window.get("window_minutes"))
            .and_then(|v| v.as_u64());
        windows.push(crate::types::SessionLimitWindow {
            label: codex_rate_limit_label(minutes, key),
            used_pct: Some(used.round().clamp(0.0, 100.0) as u8),
            resets_at_epoch: window
                .get("resetsAt")
                .or_else(|| window.get("resets_at"))
                .and_then(|v| v.as_u64()),
            status: None,
            observed_at_epoch: Some(now_epoch),
            // The wire carries no account identity; the vitals hub stamps
            // the reporting session's credential era at the fold (and
            // prior-ness only on the per-session mirror).
            account: None,
            account_prior: false,
        });
    }
    windows
}

/// Map one app-server notification onto the primary thread's activity
/// machine (vitals `activity` section). Callers pre-filter to the primary
/// thread and the active turn — child collab threads say nothing about
/// this session's phase.
///
/// Wire evidence per state: `turn/started` dispatches;
/// `item/started type=reasoning` opens a reasoning claim — the observed
/// app-server vocabulary has NO mid-item reasoning deltas (no
/// `item/reasoning/*` method exists here or in the protocol references),
/// so the claim carries no delta heartbeat and never degrades to
/// "stalled" (honest item-level evidence over guessing); message deltas
/// are response bytes; command/mcp/webSearch/fileChange items run tools;
/// turn terminals settle. Liveness rides every notification's arrival
/// timestamp — the "last-received-notification" clock.
pub(crate) fn observe_codex_activity(
    state: &mut CodexNotificationState,
    method: &str,
    params: &serde_json::Value,
    now_epoch: u64,
) -> Option<crate::types::SessionActivityVitals> {
    use crate::session_activity::ActivityObservation as Obs;
    let item = params.get("item").unwrap_or(params);
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let obs = match method {
        "turn/started" => {
            state.open_tool_items.clear();
            Obs::TurnDispatched
        }
        "item/started" => match item_type {
            "reasoning" => Obs::ReasoningStarted {
                delta_heartbeat: false,
            },
            "agentMessage" => Obs::ResponseDelta,
            "commandExecution"
            | "fileChange"
            | "mcpToolCall"
            | "webSearch"
            | "collabAgentToolCall" => {
                if let Some(id) = codex_item_event_id(params, item) {
                    state.open_tool_items.insert(id.to_string());
                }
                Obs::ToolsRunning
            }
            _ => Obs::StreamByte,
        },
        "item/agentMessage/delta" => Obs::ResponseDelta,
        "item/commandExecution/outputDelta" => Obs::ToolsRunning,
        "item/completed" => {
            let was_open_tool = codex_item_event_id(params, item)
                .map(|id| state.open_tool_items.remove(id))
                .unwrap_or(false);
            if item_type == "agentMessage" && codex_item_completed_final_answer(params) {
                state.open_tool_items.clear();
                Obs::TurnSettled
            } else if item_type == "reasoning"
                || (was_open_tool && state.open_tool_items.is_empty())
            {
                // The segment settled and the model must produce the next
                // item — honestly back to awaiting the API.
                Obs::SegmentSettled
            } else {
                Obs::StreamByte
            }
        }
        "turn/completed" | "turn/interrupted" | "turn/failed" => {
            state.open_tool_items.clear();
            Obs::TurnSettled
        }
        "thread/status/changed" => {
            if codex_thread_status_type(params)
                .is_some_and(|status| matches!(status, "completed" | "idle"))
            {
                state.open_tool_items.clear();
                Obs::TurnSettled
            } else {
                Obs::StreamByte
            }
        }
        // Rate-limit pauses surface as error notifications carrying the
        // backend's own classification label — first-hand evidence; the
        // periodic `account/rateLimits/updated` gauges carry no status and
        // never claim a pause on their own.
        "error" => {
            let label = params
                .pointer("/error/codexErrorInfo")
                .or_else(|| params.pointer("/error/codex_error_info"))
                .and_then(codex_error_info_label)
                .unwrap_or_default()
                .to_ascii_lowercase()
                .replace(['_', '-'], "");
            if label.contains("ratelimit") || label.contains("usagelimit") {
                // Countdown from the backend's own gauges: the fullest
                // window's reported reset is the binding one.
                let resets_at_epoch = state
                    .limit_windows
                    .iter()
                    .max_by_key(|w| w.used_pct.unwrap_or(0))
                    .and_then(|w| w.resets_at_epoch);
                Obs::RateLimited { resets_at_epoch }
            } else {
                Obs::StreamByte
            }
        }
        _ => Obs::StreamByte,
    };
    state.activity.observe(obs, now_epoch)
}

/// Compact gauge label for a Codex rate-limit window duration.
pub(crate) fn codex_rate_limit_label(minutes: Option<u64>, bucket: &str) -> String {
    match minutes {
        Some(300) => "5h".to_string(),
        Some(10080) => "7d".to_string(),
        Some(m) if m > 0 && m % 1440 == 0 => format!("{}d", m / 1440),
        Some(m) if m > 0 && m % 60 == 0 => format!("{}h", m / 60),
        Some(m) if m > 0 => format!("{m}m"),
        _ => bucket.to_string(),
    }
}

pub(crate) const CODEX_WARNING_DIAGNOSTIC_INLINE_LIMIT: usize = 3;
pub(crate) const CODEX_BUILD_PROGRESS_INLINE_LIMIT: usize = 4;
pub(crate) const CODEX_COMMAND_PREVIEW_LIMIT: usize = 700;
pub(crate) const CODEX_COMMAND_OUTPUT_LINE_LIMIT: usize = 1200;
pub(crate) const CODEX_COMMAND_OUTPUT_INLINE_LIMIT: usize = 8 * 1024;
pub(crate) const CODEX_COMMAND_OUTPUT_HEAD_LIMIT: usize = 4 * 1024;
pub(crate) const CODEX_COMMAND_OUTPUT_TAIL_LIMIT: usize = 2 * 1024;
pub(crate) const CODEX_COMMAND_SOURCE_OUTPUT_INLINE_LIMIT: usize = 4 * 1024;
pub(crate) const CODEX_COMMAND_SOURCE_OUTPUT_HEAD_LIMIT: usize = 2 * 1024;
pub(crate) const CODEX_COMMAND_SOURCE_OUTPUT_TAIL_LIMIT: usize = 2 * 1024;
pub(crate) const CODEX_COMMAND_SOURCE_OUTPUT_DETECTION_MIN_BYTES: usize = 2 * 1024;
pub(crate) const CODEX_COMMAND_SOURCE_OUTPUT_DETECTION_LINE_LIMIT: usize = 200;

#[derive(Default)]
pub(crate) struct CodexCommandOutputHygiene {
    pending: String,
    warning_diagnostics_seen: usize,
    suppressing_warning_diagnostic: bool,
    suppression_notice_emitted: bool,
    build_progress_seen: usize,
    build_progress_suppressed: usize,
    build_progress_notice_emitted: bool,
    last_suppressed_build_progress: String,
    source_seen_bytes: usize,
    filtered_seen_bytes: usize,
    emitted_head_bytes: usize,
    tail: String,
    omitting_large_output: bool,
    source_like: bool,
    source_signals: CodexCommandSourceSignals,
}

#[derive(Default)]
pub(crate) struct CodexCommandSourceSignals {
    observed_lines: usize,
    non_empty_lines: usize,
    code_like_lines: usize,
    markup_like_lines: usize,
    style_like_lines: usize,
    structural_lines: usize,
    source_hint_lines: usize,
}

impl CodexCommandOutputHygiene {
    pub(crate) fn observe_command(&mut self, command: &str) {
        if codex_command_likely_source_output(command) {
            self.source_like = true;
        }
    }

    pub(crate) fn filter(&mut self, text: &str, flush: bool) -> Option<String> {
        if text.is_empty() && !(flush && (!self.pending.is_empty() || self.omitting_large_output)) {
            return None;
        }

        let mut combined = String::new();
        if !self.pending.is_empty() {
            combined.push_str(&self.pending);
            self.pending.clear();
        }
        combined.push_str(text);
        let combined = normalize_codex_command_output_record_separators(&combined);
        self.source_seen_bytes = self.source_seen_bytes.saturating_add(combined.len());
        self.source_signals.observe(&combined);
        if self
            .source_signals
            .looks_like_large_source(self.source_seen_bytes)
        {
            self.source_like = true;
        }

        let mut out = String::new();
        let mut start = 0;
        for (idx, ch) in combined.char_indices() {
            if ch == '\n' {
                let end = idx + ch.len_utf8();
                self.push_filtered_line(&combined[start..end], &mut out);
                start = end;
            }
        }

        if start < combined.len() {
            let tail = &combined[start..];
            if flush || !self.should_buffer_potential_warning_tail(tail) {
                self.push_filtered_line(tail, &mut out);
            } else {
                self.pending.push_str(tail);
            }
        }
        if flush {
            self.push_build_progress_summary(&mut out);
        }

        if out.is_empty() {
            self.filter_large_output(String::new(), flush)
        } else {
            self.filter_large_output(out, flush)
        }
    }

    pub(crate) fn push_filtered_line(&mut self, line: &str, out: &mut String) {
        if is_codex_warning_diagnostic_start(line) {
            self.warning_diagnostics_seen += 1;
            if self.warning_diagnostics_seen > CODEX_WARNING_DIAGNOSTIC_INLINE_LIMIT {
                self.suppressing_warning_diagnostic = true;
                if !self.suppression_notice_emitted {
                    if !out.ends_with('\n') && !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str("[Intendant suppressed additional repeated warning diagnostics from Codex command output]\n");
                    self.suppression_notice_emitted = true;
                }
                return;
            }
            self.suppressing_warning_diagnostic = false;
            push_compact_codex_output_line(out, line);
            return;
        }

        if self.suppressing_warning_diagnostic {
            if is_codex_warning_diagnostic_continuation(line) {
                // Codex can replay only the source excerpt after Rust's blank
                // diagnostic separator. Keep suppression active until a real
                // non-continuation line arrives so split tails like `59 ` are
                // buffered and completed before classification.
                return;
            }
            self.suppressing_warning_diagnostic = false;
        }

        if self.warning_diagnostics_seen > CODEX_WARNING_DIAGNOSTIC_INLINE_LIMIT
            && is_codex_detached_warning_diagnostic_tail_start(line)
        {
            self.suppressing_warning_diagnostic = true;
            return;
        }

        if is_codex_build_progress_line(line) {
            self.build_progress_seen += 1;
            if self.build_progress_seen > CODEX_BUILD_PROGRESS_INLINE_LIMIT {
                self.build_progress_suppressed += 1;
                self.last_suppressed_build_progress = compact_codex_output_line(line);
                if !self.build_progress_notice_emitted {
                    if !out.ends_with('\n') && !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str("[Intendant suppressed repetitive build progress from Codex command output]\n");
                    self.build_progress_notice_emitted = true;
                }
                return;
            }
        }

        push_compact_codex_output_line(out, line);
    }

    pub(crate) fn push_build_progress_summary(&mut self, out: &mut String) {
        if self.build_progress_suppressed == 0 {
            return;
        }
        if !out.ends_with('\n') && !out.is_empty() {
            out.push('\n');
        }
        let last = self.last_suppressed_build_progress.trim();
        if last.is_empty() {
            out.push_str(&format!(
                "[Intendant suppressed {} repetitive build progress lines]\n",
                self.build_progress_suppressed
            ));
        } else {
            out.push_str(&format!(
                "[Intendant suppressed {} repetitive build progress lines; last: {}]\n",
                self.build_progress_suppressed, last
            ));
        }
        self.build_progress_suppressed = 0;
        self.last_suppressed_build_progress.clear();
    }

    pub(crate) fn filter_large_output(&mut self, text: String, flush: bool) -> Option<String> {
        if text.is_empty() && !(flush && self.omitting_large_output) {
            return None;
        }

        self.filtered_seen_bytes = self.filtered_seen_bytes.saturating_add(text.len());
        let mut out = String::new();
        if self.omitting_large_output {
            self.push_tail(&text);
        } else {
            let inline_limit = self.inline_limit();
            if self.filtered_seen_bytes <= inline_limit {
                self.emitted_head_bytes = self.emitted_head_bytes.saturating_add(text.len());
                out.push_str(&text);
            } else {
                let head_limit = self.head_limit();
                let remaining_for_head = head_limit.saturating_sub(self.emitted_head_bytes);
                let split_at = codex_char_boundary_at_or_before(&text, remaining_for_head);
                out.push_str(&text[..split_at]);
                self.emitted_head_bytes = self.emitted_head_bytes.saturating_add(split_at);
                self.omitting_large_output = true;
                self.push_tail(&text[split_at..]);
                out.push_str(&codex_command_output_omission_start_notice(
                    self.emitted_head_bytes,
                ));
            }
        }

        if flush && self.omitting_large_output {
            out.push_str(&self.finish_large_output());
        }

        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    pub(crate) fn finish_large_output(&mut self) -> String {
        let tail = std::mem::take(&mut self.tail);
        let tail_bytes = tail.len();
        let omitted_middle_bytes = self
            .filtered_seen_bytes
            .saturating_sub(self.emitted_head_bytes)
            .saturating_sub(tail_bytes);
        self.omitting_large_output = false;
        let mut out = codex_command_output_omission_tail_notice(
            self.filtered_seen_bytes,
            self.emitted_head_bytes,
            tail_bytes,
            omitted_middle_bytes,
        );
        out.push_str(&tail);
        out
    }

    pub(crate) fn inline_limit(&self) -> usize {
        if self.source_like {
            CODEX_COMMAND_SOURCE_OUTPUT_INLINE_LIMIT
        } else {
            CODEX_COMMAND_OUTPUT_INLINE_LIMIT
        }
    }

    pub(crate) fn head_limit(&self) -> usize {
        if self.source_like {
            CODEX_COMMAND_SOURCE_OUTPUT_HEAD_LIMIT
        } else {
            CODEX_COMMAND_OUTPUT_HEAD_LIMIT
        }
    }

    pub(crate) fn tail_limit(&self) -> usize {
        if self.source_like {
            CODEX_COMMAND_SOURCE_OUTPUT_TAIL_LIMIT
        } else {
            CODEX_COMMAND_OUTPUT_TAIL_LIMIT
        }
    }

    pub(crate) fn push_tail(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.tail.push_str(text);
        let tail_limit = self.tail_limit();
        if self.tail.len() <= tail_limit {
            return;
        }
        let trim_to = self.tail.len().saturating_sub(tail_limit);
        let split_at = codex_char_boundary_at_or_after(&self.tail, trim_to);
        self.tail.drain(..split_at);
    }

    pub(crate) fn should_buffer_potential_warning_tail(&self, tail: &str) -> bool {
        self.suppressing_warning_diagnostic
            || is_potential_codex_warning_prefix(tail)
            || (self.warning_diagnostics_seen > CODEX_WARNING_DIAGNOSTIC_INLINE_LIMIT
                && is_potential_codex_detached_warning_diagnostic_tail_prefix(tail))
    }
}

impl CodexCommandSourceSignals {
    pub(crate) fn observe(&mut self, text: &str) {
        if text.is_empty()
            || self.observed_lines >= CODEX_COMMAND_SOURCE_OUTPUT_DETECTION_LINE_LIMIT
        {
            return;
        }

        for line in text.lines() {
            if self.observed_lines >= CODEX_COMMAND_SOURCE_OUTPUT_DETECTION_LINE_LIMIT {
                break;
            }
            self.observed_lines += 1;
            let trimmed = codex_command_output_strip_source_line_prefix(line.trim());
            if trimmed.is_empty() {
                continue;
            }

            self.non_empty_lines += 1;
            let code_like = codex_source_line_has_code_token(trimmed);
            let markup_like = codex_source_line_has_markup_token(trimmed);
            let style_like = codex_source_line_has_style_token(trimmed);
            if code_like {
                self.code_like_lines += 1;
            }
            if markup_like {
                self.markup_like_lines += 1;
            }
            if style_like {
                self.style_like_lines += 1;
            }
            if code_like || markup_like || style_like {
                self.source_hint_lines += 1;
            }
            if codex_source_line_has_structural_token(trimmed) {
                self.structural_lines += 1;
            }
        }
    }

    pub(crate) fn looks_like_large_source(&self, seen_bytes: usize) -> bool {
        if seen_bytes <= CODEX_COMMAND_SOURCE_OUTPUT_DETECTION_MIN_BYTES
            || self.non_empty_lines < 24
        {
            return false;
        }

        let code_density = self.code_like_lines * 100 / self.non_empty_lines;
        let hint_density = self.source_hint_lines * 100 / self.non_empty_lines;
        let structural_density = self.structural_lines * 100 / self.non_empty_lines;
        (self.code_like_lines >= 8 && self.structural_lines >= 8 && code_density >= 20)
            || (self.markup_like_lines >= 8 && self.structural_lines >= 8)
            || (self.style_like_lines >= 8 && self.structural_lines >= 16)
            || (self.source_hint_lines >= 16
                && self.structural_lines >= 16
                && hint_density >= 35
                && structural_density >= 35)
    }
}

pub(crate) fn compact_codex_command_preview(command: &str) -> String {
    let compact = command.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_middle_chars_with_notice(
        &compact,
        CODEX_COMMAND_PREVIEW_LIMIT,
        "long command preview",
    )
}

pub(crate) fn codex_command_likely_source_output(command: &str) -> bool {
    if command.trim().is_empty() {
        return false;
    }

    codex_command_mentions_source_reader(command) && codex_command_mentions_code_path(command)
}

pub(crate) fn codex_command_mentions_source_reader(command: &str) -> bool {
    command
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
        .any(|token| {
            matches!(
                token.to_ascii_lowercase().as_str(),
                "awk" | "cat" | "grep" | "head" | "nl" | "rg" | "ripgrep" | "sed" | "tail"
            )
        })
}

pub(crate) fn codex_command_mentions_code_path(command: &str) -> bool {
    const CODE_PATH_HINTS: &[&str] = &[
        ".c",
        ".cc",
        ".cjs",
        ".cpp",
        ".cs",
        ".css",
        ".go",
        ".h",
        ".hpp",
        ".html",
        ".java",
        ".js",
        ".json",
        ".jsx",
        ".kt",
        ".mjs",
        ".php",
        ".py",
        ".rb",
        ".rs",
        ".sass",
        ".scss",
        ".sh",
        ".sql",
        ".svelte",
        ".swift",
        ".toml",
        ".ts",
        ".tsx",
        ".vue",
        ".xml",
        ".yaml",
        ".yml",
        ".zsh",
        "app/",
        "crates/",
        "lib/",
        "packages/",
        "src/",
    ];

    command.split_whitespace().any(|token| {
        let token = token
            .trim_matches(|ch: char| {
                matches!(
                    ch,
                    '\'' | '"' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
                )
            })
            .trim_end_matches([':', '|']);
        let lower = token.to_ascii_lowercase();
        CODE_PATH_HINTS.iter().any(|hint| lower.contains(hint))
    })
}

pub(crate) fn normalize_codex_command_output_record_separators(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }

    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if !normalized.is_empty() && !normalized.ends_with('\n') {
                normalized.push('\n');
            }
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else {
            normalized.push(ch);
        }
    }
    Cow::Owned(normalized)
}

pub(crate) fn push_compact_codex_output_line(out: &mut String, line: &str) {
    out.push_str(&compact_codex_output_line(line));
}

pub(crate) fn compact_codex_output_line(line: &str) -> String {
    let (body, ending) = if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    };
    let compact = truncate_middle_chars_with_notice(
        body,
        CODEX_COMMAND_OUTPUT_LINE_LIMIT,
        "long command-output line",
    );
    if ending.is_empty() {
        compact
    } else {
        format!("{compact}{ending}")
    }
}

pub(crate) fn truncate_middle_chars_with_notice(
    text: &str,
    max_chars: usize,
    label: &str,
) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }

    let mut omitted = total.saturating_sub(max_chars);
    let mut marker = String::new();
    let mut head = 0;
    let mut tail = 0;
    for _ in 0..4 {
        marker = format!(" ...[Intendant truncated {label}; {omitted} chars omitted]... ");
        let available = max_chars.saturating_sub(marker.chars().count());
        if available == 0 {
            return text.chars().take(max_chars).collect();
        }
        head = available.saturating_mul(3) / 5;
        tail = available.saturating_sub(head);
        let next_omitted = total.saturating_sub(head + tail);
        if next_omitted == omitted {
            break;
        }
        omitted = next_omitted;
    }

    let prefix: String = text.chars().take(head).collect();
    let suffix: String = text.chars().skip(total.saturating_sub(tail)).collect();
    format!("{prefix}{marker}{suffix}")
}

pub(crate) fn codex_command_output_omission_start_notice(shown_head_bytes: usize) -> String {
    format!(
        "\n\n[Intendant is omitting additional large command output; shown first {shown_head_bytes} bytes, final tail will be shown when the command completes]\n",
    )
}

pub(crate) fn codex_command_output_omission_tail_notice(
    total_bytes: usize,
    head_bytes: usize,
    tail_bytes: usize,
    omitted_middle_bytes: usize,
) -> String {
    format!(
        "\n\n[Intendant omitted {omitted_middle_bytes} bytes from the middle of {total_bytes} bytes of command output; shown head {head_bytes} bytes, final tail {tail_bytes} bytes]\n",
    )
}

pub(crate) fn codex_command_output_strip_source_line_prefix(line: &str) -> &str {
    let Some(rest) = codex_command_output_strip_numeric_line_prefix(line) else {
        return codex_command_output_strip_path_line_prefix(line).unwrap_or(line);
    };
    rest
}

pub(crate) fn codex_command_output_strip_path_line_prefix(line: &str) -> Option<&str> {
    let colon = line.find(':')?;
    let prefix = &line[..colon];
    if !(prefix.contains('/') || prefix.contains('.') || prefix.contains('\\')) {
        return None;
    }
    let rest = &line[colon + 1..];
    codex_command_output_strip_numeric_line_prefix(rest)
}

pub(crate) fn codex_command_output_strip_numeric_line_prefix(line: &str) -> Option<&str> {
    let digit_count = line.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 || digit_count > 8 || digit_count >= line.len() {
        return None;
    }
    let separator = line.as_bytes()[digit_count];
    if !matches!(separator, b':' | b'\t' | b' ') {
        return None;
    }
    Some(line[digit_count + 1..].trim_start())
}

pub(crate) fn is_codex_build_progress_line(line: &str) -> bool {
    let trimmed = trim_codex_output_classification_prefix(line);
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("warning:")
        || lower.starts_with("warn:")
        || lower.starts_with("error:")
        || lower.starts_with("finished ")
    {
        return false;
    }
    if let Some(first) = trimmed.split_whitespace().next() {
        if matches!(
            first,
            "Adding"
                | "Building"
                | "Checking"
                | "Compiling"
                | "Downloaded"
                | "Downloading"
                | "Fetching"
                | "Fresh"
                | "Installing"
                | "Locking"
                | "Updating"
        ) {
            return true;
        }
    }
    trimmed.starts_with("[INFO]:")
        && (lower.contains("compiling")
            || lower.contains("checking")
            || lower.contains("installing wasm-bindgen"))
}

pub(crate) fn trim_codex_output_classification_prefix(mut line: &str) -> &str {
    line = line.trim_start();
    loop {
        let Some(after_escape) = line.strip_prefix('\u{1b}') else {
            return line;
        };
        let Some(after_csi) = after_escape.strip_prefix('[') else {
            return line;
        };
        let Some((idx, ch)) = after_csi
            .char_indices()
            .find(|(_, ch)| matches!(ch, '@'..='~'))
        else {
            return line;
        };
        line = after_csi[idx + ch.len_utf8()..].trim_start();
    }
}

pub(crate) fn codex_source_line_has_code_token(line: &str) -> bool {
    const TOKENS: &[&str] = &[
        "fn ",
        "impl ",
        "pub ",
        "struct ",
        "enum ",
        "use ",
        "mod ",
        "let ",
        "const ",
        "static ",
        "async ",
        "await",
        "match ",
        "if ",
        "else",
        "for ",
        "while ",
        "return ",
        "function ",
        "class ",
        "import ",
        "export ",
        "type ",
        "interface ",
        "var ",
        "=>",
        "document.",
        "window.",
        "querySelector",
        "addEventListener",
    ];
    TOKENS.iter().any(|token| line.contains(token))
}

pub(crate) fn codex_source_line_has_markup_token(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with('<') && trimmed.contains('>') {
        return true;
    }
    trimmed.contains("</")
        || trimmed.contains("<div")
        || trimmed.contains("<span")
        || trimmed.contains("<button")
        || trimmed.contains("<script")
        || trimmed.contains("<style")
        || trimmed.contains("class=")
        || trimmed.contains(" id=")
}

pub(crate) fn codex_source_line_has_style_token(line: &str) -> bool {
    let trimmed = line.trim_start();
    (trimmed.contains(':') && trimmed.ends_with(';'))
        || (trimmed.ends_with('{')
            && (trimmed.starts_with('.')
                || trimmed.starts_with('#')
                || trimmed.starts_with('@')
                || trimmed.starts_with(":root")
                || trimmed.contains(" .")
                || trimmed.contains(" #")
                || trimmed.contains(" {")))
}

pub(crate) fn codex_source_line_has_structural_token(line: &str) -> bool {
    line.contains('{')
        || line.contains('}')
        || line.ends_with(';')
        || line.ends_with(',')
        || line.contains("=>")
        || (line.contains('<') && line.contains('>'))
}

pub(crate) fn codex_char_boundary_at_or_before(text: &str, max_bytes: usize) -> usize {
    if max_bytes >= text.len() {
        return text.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(crate) fn codex_char_boundary_at_or_after(text: &str, min_bytes: usize) -> usize {
    if min_bytes >= text.len() {
        return text.len();
    }
    let mut idx = min_bytes;
    while idx < text.len() && !text.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

pub(crate) fn codex_command_output_hygiene_key(item_id: &str) -> String {
    if item_id.is_empty() {
        "<unknown>".to_string()
    } else {
        item_id.to_string()
    }
}

pub(crate) fn filter_codex_command_output(
    state: &mut CodexNotificationState,
    item_id: &str,
    text: &str,
    flush: bool,
) -> Option<String> {
    let normalized = strip_codex_tool_output_envelope(text);
    let key = codex_command_output_hygiene_key(item_id);
    state
        .command_output_hygiene
        .entry(key)
        .or_default()
        .filter(&normalized, flush)
}

pub(crate) fn observe_codex_command_output_command(
    state: &mut CodexNotificationState,
    item_id: &str,
    command: &str,
) {
    let key = codex_command_output_hygiene_key(item_id);
    state
        .command_output_hygiene
        .entry(key)
        .or_default()
        .observe_command(command);
}

pub(crate) fn finish_codex_command_output(
    state: &mut CodexNotificationState,
    item_id: &str,
) -> Option<String> {
    let key = codex_command_output_hygiene_key(item_id);
    let mut hygiene = state.command_output_hygiene.remove(&key)?;
    hygiene.filter("", true)
}

pub(crate) fn strip_codex_tool_output_envelope(text: &str) -> String {
    let Some(first_end) = next_line_end(text, 0) else {
        return text.to_string();
    };
    let first = trim_line_ending(&text[..first_end]);
    if !first.starts_with("Chunk ID:") {
        return text.to_string();
    }

    let mut pos = first_end;
    let mut saw_metadata = false;
    while let Some(end) = next_line_end(text, pos) {
        let line = trim_line_ending(&text[pos..end]);
        if line == "Output:" {
            pos = end;
            return strip_codex_tool_output_body_preamble(&text[pos..]).to_string();
        }
        if is_codex_tool_output_envelope_metadata_line(line) {
            saw_metadata = true;
            pos = end;
            continue;
        }
        break;
    }

    if saw_metadata && text[pos..].trim().is_empty() {
        String::new()
    } else {
        text.to_string()
    }
}

pub(crate) fn next_line_end(text: &str, start: usize) -> Option<usize> {
    if start >= text.len() {
        return None;
    }
    text[start..]
        .find('\n')
        .map(|idx| start + idx + 1)
        .or(Some(text.len()))
}

pub(crate) fn trim_line_ending(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

pub(crate) fn is_codex_tool_output_envelope_metadata_line(line: &str) -> bool {
    line.starts_with("Wall time:")
        || line.starts_with("Process running with session ID")
        || line.starts_with("Process exited with code")
        || line.starts_with("Process killed")
        || line.starts_with("Process timed out")
        || line.starts_with("Original token count:")
}

pub(crate) fn strip_codex_tool_output_body_preamble(mut body: &str) -> &str {
    if let Some(end) = next_line_end(body, 0) {
        let line = trim_line_ending(&body[..end]);
        if line.starts_with("Total output lines:")
            && line["Total output lines:".len()..]
                .trim()
                .chars()
                .all(|ch| ch.is_ascii_digit())
        {
            body = &body[end..];
            if let Some(blank_end) = next_line_end(body, 0) {
                if trim_line_ending(&body[..blank_end]).trim().is_empty() {
                    body = &body[blank_end..];
                }
            }
        }
    }
    body
}

pub(crate) fn is_codex_warning_diagnostic_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("warning:") || lower.starts_with("warn:")
}

pub(crate) fn is_potential_codex_warning_prefix(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.len() >= "warning:".len() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    "warning:".starts_with(&lower) || "warn:".starts_with(&lower)
}

pub(crate) fn is_codex_warning_diagnostic_continuation(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.is_empty()
        || trimmed.starts_with("-->")
        || trimmed.starts_with('|')
        || trimmed.starts_with('=')
        || trimmed.starts_with("...")
        || trimmed.starts_with(":::")
        || is_codex_warning_diagnostic_source_excerpt(trimmed)
        || trimmed.to_ascii_lowercase().starts_with("note:")
        || trimmed.to_ascii_lowercase().starts_with("help:")
}

pub(crate) fn is_codex_detached_warning_diagnostic_tail_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("-->") || is_codex_warning_diagnostic_source_excerpt(trimmed)
}

pub(crate) fn is_potential_codex_detached_warning_diagnostic_tail_prefix(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("-->") || "-->".starts_with(trimmed) {
        return true;
    }

    let digit_count = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 {
        return false;
    }
    if digit_count >= trimmed.len() {
        return true;
    }

    let rest = trimmed[digit_count..].trim_start();
    rest.is_empty() || rest.starts_with('|')
}

pub(crate) fn is_codex_warning_diagnostic_source_excerpt(trimmed: &str) -> bool {
    let digit_count = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 || digit_count >= trimmed.len() {
        return false;
    }
    trimmed[digit_count..].trim_start().starts_with('|')
}

pub(crate) fn codex_backend_error_event(
    params: &serde_json::Value,
    latest_usage: Option<&AgentUsageSnapshot>,
) -> Option<AgentEvent> {
    let error = params.get("error")?;
    let message = error
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("Codex backend error")
        .to_string();
    let details = error
        .get("additionalDetails")
        .or_else(|| error.get("additional_details"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let code = error
        .get("codexErrorInfo")
        .or_else(|| error.get("codex_error_info"))
        .and_then(codex_error_info_label);
    let will_retry = params
        .get("willRetry")
        .or_else(|| params.get("will_retry"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let likely_generation_starvation = !will_retry
        && codex_error_near_context_limit(
            &message,
            details.as_deref(),
            code.as_deref(),
            latest_usage,
        );
    let recovery_hint =
        likely_generation_starvation.then(|| GENERATION_STARVATION_HINT.to_string());

    Some(AgentEvent::BackendError {
        message,
        code,
        details,
        will_retry,
        likely_generation_starvation,
        recovery_hint,
    })
}

pub(crate) fn codex_error_info_label(value: &serde_json::Value) -> Option<String> {
    if let Some(label) = value.as_str() {
        return Some(label.to_string());
    }
    value
        .as_object()
        .and_then(|object| object.keys().next().cloned())
}

pub(crate) fn codex_error_near_context_limit(
    message: &str,
    details: Option<&str>,
    code: Option<&str>,
    latest_usage: Option<&AgentUsageSnapshot>,
) -> bool {
    let mut text = message.to_ascii_lowercase();
    if let Some(details) = details {
        text.push('\n');
        text.push_str(&details.to_ascii_lowercase());
    }
    let incomplete = text.contains("incomplete response returned")
        || text.contains("response.incomplete")
        || text.contains("incomplete_details");
    let context_limit = text.contains("context window")
        || text.contains("context length")
        || text.contains("maximum context")
        || matches!(code, Some("contextWindowExceeded"));
    if context_limit {
        return true;
    }

    let at_reported_limit = latest_usage
        .is_some_and(|usage| usage.context_window > 0 && usage.tokens_used >= usage.context_window);
    if !at_reported_limit {
        return false;
    }

    let terminal_stream_failure = matches!(
        code,
        Some("responseStreamDisconnected" | "responseTooManyFailedAttempts")
    );

    incomplete || terminal_stream_failure
}

pub(crate) fn is_codex_noop_tool_wait_message(text: &str) -> bool {
    let normalized = text
        .trim()
        .trim_matches(|ch: char| ch.is_ascii_punctuation() || ch.is_whitespace())
        .to_ascii_lowercase();
    if normalized.is_empty() || normalized.len() > 240 {
        return false;
    }

    let material_markers = [
        "failed",
        "failure",
        "error:",
        "completed",
        "finished",
        "succeeded",
        "success",
        "done",
        "next",
        "found",
        "changed",
        "fixed",
    ];
    if material_markers
        .iter()
        .any(|needle| normalized.contains(needle))
    {
        return false;
    }

    let standalone_wait_status = [
        "polling",
        "still active",
        "still polling",
        "still running",
        "still waiting",
        "waiting",
        "awaiting output",
        "waiting for output",
        "polling for output",
        "ongoing",
        "in progress",
    ]
    .iter()
    .any(|status| normalized == *status);
    if standalone_wait_status {
        return true;
    }

    let no_new_output_status = [
        "no output",
        "no new output",
        "nothing new",
        "no update",
        "no updates",
    ]
    .iter()
    .any(|needle| normalized.contains(needle));
    if no_new_output_status && normalized.split_whitespace().count() <= 6 {
        return true;
    }

    let waiting = [
        "still",
        "waiting",
        "awaiting",
        "continuing",
        "ongoing",
        "in progress",
        "running",
        "building",
        "compiling",
    ]
    .iter()
    .any(|needle| normalized.contains(needle));
    if !waiting {
        return false;
    }

    let tool_context = [
        "tool",
        "command",
        "process",
        "build",
        "building",
        "compile",
        "compiling",
        "cargo",
        "test",
        "tests",
        "check",
        "release",
    ]
    .iter()
    .any(|needle| normalized.contains(needle));
    if !tool_context {
        return false;
    }

    if normalized.split_whitespace().count() <= 12 {
        return true;
    }

    let no_material_output = [
        "no output",
        "no new output",
        "no error output",
        "no errors",
        "no error",
        "nothing new",
        "no update",
        "no updates",
        "quiet",
    ]
    .iter()
    .any(|needle| normalized.contains(needle));
    if !no_material_output {
        return false;
    }

    true
}

/// Translate a Codex notification into one or more `AgentEvent`s.
#[cfg(test)]
pub(crate) fn translate_notification(
    method: &str,
    params: &serde_json::Value,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) {
    let mut state = CodexNotificationState::default();
    translate_notification_with_state(method, params, event_tx, &mut state);
}

#[cfg(test)]
pub(crate) fn translate_notification_with_state(
    method: &str,
    params: &serde_json::Value,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
    state: &mut CodexNotificationState,
) {
    translate_notification_with_scope(method, params, event_tx, state, None, None, None);
}

pub(crate) fn codex_item_event_id<'a>(
    params: &'a serde_json::Value,
    item: &'a serde_json::Value,
) -> Option<&'a str> {
    [
        item.get("id"),
        item.get("call_id"),
        item.get("callId"),
        params.get("itemId"),
        params.get("call_id"),
        params.get("callId"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|value| value.as_str().map(str::trim))
    .find(|value| !value.is_empty())
}

pub(crate) fn translate_notification_with_scope(
    method: &str,
    params: &serde_json::Value,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
    state: &mut CodexNotificationState,
    thread_id: Option<&str>,
    turn_id: Option<&str>,
    protocol_watch: Option<&crate::external_agent::protocol_watch::ProtocolWatchHandle>,
) {
    match method {
        "error" => {
            if let Some(event) = codex_backend_error_event(params, state.latest_usage.as_ref()) {
                send_scoped_agent_event(event_tx, thread_id, turn_id, event);
            }
        }
        "item/agentMessage/delta" => {
            let text = params
                .get("delta")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if is_codex_noop_tool_wait_message(&text) {
                return;
            }
            send_scoped_agent_event(
                event_tx,
                thread_id,
                turn_id,
                AgentEvent::MessageDelta { text },
            );
        }

        "item/started" => {
            let item = params.get("item").unwrap_or(params);
            let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let item_id = codex_item_event_id(params, item)
                .unwrap_or_default()
                .to_string();

            match item_type {
                "commandExecution" => {
                    let command = params
                        .pointer("/item/command")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    observe_codex_command_output_command(state, &item_id, &command);
                    send_scoped_agent_event(
                        event_tx,
                        thread_id,
                        turn_id,
                        AgentEvent::ToolStarted {
                            item_id,
                            tool_name: "command".to_string(),
                            preview: compact_codex_command_preview(&command),
                            message_uuid: None,
                        },
                    );
                }
                "fileChange" => {
                    // Codex can emit a fileChange item before the concrete
                    // path metadata is attached. Avoid showing a blank
                    // "file_change:" activity row; the filesystem watcher
                    // will still report the actual changed files.
                    let paths = codex_file_change_paths(params);
                    if !paths.is_empty() {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::ToolStarted {
                                item_id,
                                tool_name: "file_change".to_string(),
                                preview: paths.join(", "),
                                message_uuid: None,
                            },
                        );
                        // Same paths, structured — the drain forwards them
                        // to the git-vitals activity-locus tracker.
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::FileActivity { paths },
                        );
                    }
                }
                "agentMessage" | "userMessage" | "reasoning" | "imageView" => {
                    // agentMessage: deltas will follow via item/agentMessage/delta.
                    // userMessage: final text normally arrives on item/completed.
                    // reasoning: model reasoning trace; nothing to emit.
                    // imageView: Codex UI bookkeeping, not a tool.
                }
                "contextCompaction" => {
                    let detail = if item_id.is_empty() {
                        "Codex compacted context".to_string()
                    } else {
                        format!("Codex compacted context ({item_id})")
                    };
                    send_scoped_agent_event(
                        event_tx,
                        thread_id,
                        turn_id,
                        AgentEvent::Log {
                            level: "info".to_string(),
                            message: detail,
                        },
                    );
                }
                "mcpToolCall" => {
                    // Codex is calling an MCP tool (e.g. spawn_live_audio, take_screenshot).
                    // `/item/tool` is the current app-server v2 wire field; the
                    // others cover older payload shapes. Getting the real name
                    // matters beyond cosmetics: the managed-context rewind-only
                    // and density tool gates match the preview against the
                    // recovery-tool allowlist, and an anonymous "mcp_tool"
                    // fallback would block-and-interrupt the very recovery
                    // tools (get_status, list_rewind_anchors, rewind_context,
                    // ...) the model needs under pressure.
                    let tool_name = params
                        .pointer("/item/tool")
                        .or_else(|| params.pointer("/item/name"))
                        .or_else(|| params.pointer("/item/toolName"))
                        .or_else(|| params.pointer("/item/serverLabel"))
                        .or_else(|| params.pointer("/item/arguments/name"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("mcp_tool")
                        .to_string();
                    let server = params
                        .pointer("/item/serverName")
                        .or_else(|| params.pointer("/item/server"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let preview = if server.is_empty() {
                        tool_name.clone()
                    } else {
                        format!("{}:{}", server, tool_name)
                    };
                    send_scoped_agent_event(
                        event_tx,
                        thread_id,
                        turn_id,
                        AgentEvent::ToolStarted {
                            item_id,
                            tool_name: "mcp".to_string(),
                            preview,
                            message_uuid: None,
                        },
                    );
                }
                "webSearch" => {
                    send_scoped_agent_event(
                        event_tx,
                        thread_id,
                        turn_id,
                        AgentEvent::ToolStarted {
                            item_id,
                            tool_name: "web_search".to_string(),
                            preview: codex_web_search_preview(params),
                            message_uuid: None,
                        },
                    );
                }
                "collabAgentToolCall" => {
                    if let Some(event) = codex_collab_agent_tool_call(params) {
                        send_scoped_agent_event(event_tx, thread_id, turn_id, event);
                    }
                }
                // Dynamic tool calls carry codex 0.145's custom/freeform tools
                // (the unified-exec `exec` custom tool among them). Mirror the
                // catalog lane's function-call mapping so live rows and
                // hydrated rows agree: exec-style calls surface their command
                // argument, every other dynamic tool surfaces its tool name.
                // Observing the command keys the output echo filter to the
                // same call_* id its output events ride.
                "dynamicToolCall" => {
                    if let Some(command) = codex_dynamic_tool_command(item) {
                        observe_codex_command_output_command(state, &item_id, &command);
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::ToolStarted {
                                item_id,
                                tool_name: "command".to_string(),
                                preview: compact_codex_command_preview(&command),
                                message_uuid: None,
                            },
                        );
                    }
                }
                "subAgentActivity" => {
                    if let Some(event) = codex_sub_agent_activity_event(params, thread_id) {
                        send_scoped_agent_event(event_tx, thread_id, turn_id, event);
                    }
                }
                other => {
                    if let Some(watch) = protocol_watch {
                        if let Some(message) = watch.observe(
                            crate::external_agent::protocol_watch::codex_unhandled_item_type_finding(
                                other,
                            ),
                        ) {
                            send_scoped_agent_event(
                                event_tx,
                                thread_id,
                                turn_id,
                                AgentEvent::Log {
                                    level: "warn".to_string(),
                                    message,
                                },
                            );
                        }
                    }
                }
            }
        }

        "item/commandExecution/outputDelta" => {
            let item_id = params
                .get("itemId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let raw_text = params.get("delta").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(text) = filter_codex_command_output(state, &item_id, raw_text, false) {
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::ToolOutputDelta {
                        item_id,
                        text,
                        message_uuid: None,
                    },
                );
            }
        }

        // codex 0.145 unified exec: `write_stdin` calls announce no item pair
        // — this notification's typed stdin IS the command announcement,
        // keyed to the owning exec session's call_* id (the same id its
        // outputDelta stream rides). Without a begin here, live Activity
        // shows the session's streamed output with no command lines (the
        // rollout records the paired `write_stdin` function_call, so reload
        // showed them — the live/hydration drift of 2026-07-26). Observing
        // the typed line also keys the echo filter so the PTY's own echo of
        // it is stripped from the output stream. Empty stdin is an output
        // poll, not a command — stays silent.
        "item/commandExecution/terminalInteraction" => {
            let item_id = params
                .get("itemId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let command = params
                .get("stdin")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if !item_id.is_empty() && !command.is_empty() {
                observe_codex_command_output_command(state, &item_id, command);
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::ToolStarted {
                        item_id,
                        tool_name: "command".to_string(),
                        preview: compact_codex_command_preview(command),
                        message_uuid: None,
                    },
                );
            }
        }

        "item/completed" => {
            let item = params.get("item").unwrap_or(params);
            let item_id = codex_item_event_id(params, item)
                .unwrap_or_default()
                .to_string();
            let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");

            // Reasoning items: surface the chain-of-thought text via a
            // dedicated event so it renders at "detail" verbosity (Verbose +
            // Debug). Skip the ToolCompleted marker — reasoning is not a tool.
            if item_type == "reasoning" {
                if let Some(text) = extract_reasoning_text(item) {
                    if !text.is_empty() {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::Reasoning { text },
                        );
                    }
                }
                return;
            }

            // agentMessage items: content arrives via either streaming deltas
            // (item/agentMessage/delta → Message) or the completed item's
            // text field. Emit Message on completion if the deltas didn't
            // already produce one. Skip the ToolCompleted marker — the
            // final message is not a tool.
            if item_type == "agentMessage" {
                let text = item.get("text").and_then(|v| v.as_str());
                if text.is_some_and(is_codex_noop_tool_wait_message) {
                    if codex_item_completed_final_answer(params) {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::TurnCompleted { message: None },
                        );
                    }
                    return;
                }
                if let Some(text) = text {
                    if !text.is_empty() {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::Message {
                                text: text.to_string(),
                            },
                        );
                    }
                }
                if codex_item_completed_final_answer(params) {
                    let message = text.map(str::to_string).filter(|text| !text.is_empty());
                    send_scoped_agent_event(
                        event_tx,
                        thread_id,
                        turn_id,
                        AgentEvent::TurnCompleted { message },
                    );
                }
                return;
            }

            if item_type == "userMessage" {
                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::UserMessage {
                                text: text.to_string(),
                            },
                        );
                    }
                }
                return;
            }

            if item_type == "collabAgentToolCall" {
                if let Some(event) = codex_collab_agent_tool_call(item) {
                    send_scoped_agent_event(event_tx, thread_id, turn_id, event);
                }
                return;
            }

            // A completed subAgentActivity still names its child thread —
            // forward it for routing registration, and skip the generic
            // ToolCompleted tail (the announcement is not a tool row).
            if item_type == "subAgentActivity" {
                if let Some(event) = codex_sub_agent_activity_event(params, thread_id) {
                    send_scoped_agent_event(event_tx, thread_id, turn_id, event);
                }
                return;
            }

            // The remaining types are Codex UI/bookkeeping records, not tools.
            if matches!(item_type, "contextCompaction" | "imageView") {
                return;
            }

            // Extract command output from commandExecution items
            if item_type == "commandExecution" {
                if let Some(command) = item.get("command").and_then(|v| v.as_str()) {
                    observe_codex_command_output_command(state, &item_id, command);
                }
                if let Some(output) = item.get("aggregatedOutput").and_then(|v| v.as_str()) {
                    if let Some(text) = filter_codex_command_output(state, &item_id, output, true) {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::ToolOutputDelta {
                                item_id: item_id.clone(),
                                text,
                                message_uuid: None,
                            },
                        );
                    }
                    state
                        .command_output_hygiene
                        .remove(&codex_command_output_hygiene_key(&item_id));
                } else if let Some(text) = finish_codex_command_output(state, &item_id) {
                    send_scoped_agent_event(
                        event_tx,
                        thread_id,
                        turn_id,
                        AgentEvent::ToolOutputDelta {
                            item_id: item_id.clone(),
                            text,
                            message_uuid: None,
                        },
                    );
                }
            }

            if item_type == "function_call_output" {
                if let Some(output) = item.get("output").and_then(|v| v.as_str()) {
                    if let Some(text) = filter_codex_command_output(state, &item_id, output, true) {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::ToolOutputDelta {
                                item_id: item_id.clone(),
                                text,
                                message_uuid: None,
                            },
                        );
                    }
                    state
                        .command_output_hygiene
                        .remove(&codex_command_output_hygiene_key(&item_id));
                }
            }

            // Dynamic tool results carry their output as content items.
            if item_type == "dynamicToolCall" {
                if let Some(command) = codex_dynamic_tool_command(item) {
                    observe_codex_command_output_command(state, &item_id, &command);
                }
                let output = codex_dynamic_tool_output_text(item);
                if !output.is_empty() {
                    if let Some(text) = filter_codex_command_output(state, &item_id, &output, true)
                    {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::ToolOutputDelta {
                                item_id: item_id.clone(),
                                text,
                                message_uuid: None,
                            },
                        );
                    }
                }
                state
                    .command_output_hygiene
                    .remove(&codex_command_output_hygiene_key(&item_id));
            }

            // Extract MCP tool call results
            if item_type == "mcpToolCall" {
                // MCP results may contain structured data; surface as output
                if let Some(result) = item.get("result") {
                    let text = codex_mcp_tool_result_text(result);
                    if !text.is_empty() {
                        send_scoped_agent_event(
                            event_tx,
                            thread_id,
                            turn_id,
                            AgentEvent::ToolOutputDelta {
                                item_id: item_id.clone(),
                                text,
                                message_uuid: None,
                            },
                        );
                    }
                }
            }

            let status_str = item
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("completed");
            let status = match status_str {
                "failed" => {
                    let message = extract_failure_message(item);
                    ToolCompletionStatus::Failed { message }
                }
                "cancelled" => ToolCompletionStatus::Cancelled,
                _ => ToolCompletionStatus::Success,
            };
            if item_type == "commandExecution" {
                state
                    .command_output_hygiene
                    .remove(&codex_command_output_hygiene_key(&item_id));
            }
            send_scoped_agent_event(
                event_tx,
                thread_id,
                turn_id,
                AgentEvent::ToolCompleted {
                    item_id,
                    status,
                    message_uuid: None,
                },
            );
        }

        "turn/completed" => {
            let message = params
                .get("message")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            send_scoped_agent_event(
                event_tx,
                thread_id,
                turn_id,
                AgentEvent::TurnCompleted { message },
            );
        }

        // Interrupted and failed turns terminate WITHOUT a `turn/completed`.
        // They must still complete the drain: the terminal-observation dedup
        // upstream marks the turn terminal on these methods and from then on
        // suppresses the `thread/status/changed: idle` fallback, so a missing
        // arm here strands the session in a running/thinking phase forever
        // (stale dashboard status, follow-ups misrouted as steers).
        "turn/interrupted" | "turn/failed" => {
            if method == "turn/failed" {
                let message = params
                    .pointer("/error/message")
                    .or_else(|| params.get("message"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("codex reported the turn as failed")
                    .to_string();
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::Log {
                        level: "error".to_string(),
                        message: format!("Codex turn failed: {message}"),
                    },
                );
            }
            send_scoped_agent_event(
                event_tx,
                thread_id,
                turn_id,
                AgentEvent::TurnCompleted { message: None },
            );
        }

        "turn/diff/updated" => {
            let unified_diff = params
                .get("diff")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let files_changed = params
                .get("files")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            send_scoped_agent_event(
                event_tx,
                thread_id,
                turn_id,
                AgentEvent::DiffUpdated {
                    files_changed,
                    unified_diff,
                },
            );
        }

        "turn/plan/updated" => {
            let entries = codex_plan_entries(params);
            if !entries.is_empty() {
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::PlanUpdate { entries },
                );
            }
        }

        "thread/goal/updated" => {
            let goal = params.get("goal").unwrap_or(params);
            if goal.is_null() {
                if state.goal_known_active {
                    send_scoped_agent_event(event_tx, thread_id, turn_id, AgentEvent::GoalCleared);
                }
                state.goal_known_active = false;
                return;
            }
            // Codex refreshes active goal metadata frequently. Keep those
            // updates structured-only so normal activity logs do not fill with
            // status churn.
            if let Some(goal) = session_goal_from_value(goal) {
                state.goal_known_active = true;
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::GoalUpdated { goal },
                );
            }
        }

        "thread/goal/cleared" => {
            if state.goal_known_active {
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::Log {
                        level: "info".to_string(),
                        message: "Codex goal cleared".to_string(),
                    },
                );
                send_scoped_agent_event(event_tx, thread_id, turn_id, AgentEvent::GoalCleared);
            }
            state.goal_known_active = false;
        }

        "thread/name/updated" => {
            let name = params
                .get("threadName")
                .or_else(|| params.get("thread_name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("<unnamed>");
            send_scoped_agent_event(
                event_tx,
                thread_id,
                turn_id,
                AgentEvent::Log {
                    level: "info".to_string(),
                    message: format!("Codex thread renamed: {}", name),
                },
            );
        }

        "thread/compacted" => {
            let compacted_turn_id = params
                .get("turnId")
                .or_else(|| params.get("turn_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let message = if compacted_turn_id.is_empty() {
                "Codex compacted context".to_string()
            } else {
                format!("Codex compacted context for turn {compacted_turn_id}")
            };
            send_scoped_agent_event(
                event_tx,
                thread_id,
                turn_id,
                AgentEvent::Log {
                    level: "info".to_string(),
                    message,
                },
            );
        }

        // Warnings carry user-relevant state (e.g. the managed-context
        // recovery turn announcement and its step-limit bailout). Surface
        // them as warn-level logs instead of dropping them as unknown.
        "warning" => {
            let message = params
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("<empty warning>");
            send_scoped_agent_event(
                event_tx,
                thread_id,
                turn_id,
                AgentEvent::Log {
                    level: "warn".to_string(),
                    message: format!("Codex warning: {message}"),
                },
            );
        }

        // Informational Codex v2 notifications — no action needed.
        // `serverRequest/resolved` is bookkeeping for server-initiated
        // requests the app server answered itself.
        "turn/started"
        | "thread/started"
        | "thread/closed"
        | "thread/tokenUsage/updated"
        | "account/rateLimits/updated"
        | "configWarning"
        | "serverRequest/resolved"
        | "remoteControl/status/changed" => {}

        "thread/settings/updated" => {
            if let Some(cwd) = codex_thread_settings_cwd(params) {
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::Log {
                        level: "info".to_string(),
                        message: format!("Codex thread settings applied: cwd {cwd}"),
                    },
                );
                // The server's own statement of the thread's effective
                // working directory — the authoritative git-vitals locus
                // confirmation (mirrors Claude Code's `system:init` cwd
                // echo).
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::CwdAnnounced {
                        cwd: cwd.to_string(),
                    },
                );
            }
            // The applied settings are the server's own config echo —
            // model / reasoning effort / approval+sandbox ride the
            // config-facts lane when the notification carries them.
            if let Some(facts) = codex_thread_settings_config_facts(params) {
                send_scoped_agent_event(
                    event_tx,
                    thread_id,
                    turn_id,
                    AgentEvent::ConfigFacts { facts },
                );
            }
        }

        "mcpServer/startupStatus/updated" => {
            let status = params.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(error) = params.get("error").and_then(|v| v.as_str()) {
                if !error.is_empty() {
                    eprintln!("[codex] MCP server '{}' {}: {}", name, status, error);
                }
            }
        }

        // thread/status/changed may signal turn or thread completion.
        // Codex v2 uses this alongside (or instead of) turn/completed.
        "thread/status/changed" => {
            if let Some(status) = codex_thread_status_type(params) {
                if status == "completed" || status == "idle" {
                    send_scoped_agent_event(
                        event_tx,
                        thread_id,
                        turn_id,
                        AgentEvent::TurnCompleted { message: None },
                    );
                }
            }
        }

        // codex-cli 0.142+ announces changes to its skills catalog on every
        // app-server spawn. Intendant doesn't consume the catalog; ignore the
        // notification instead of logging it as unknown.
        "skills/changed" => {}

        other => {
            // Methods that reach here were dropped without a translation.
            // `codex_findings` only flags tokens missing from the pinned
            // vocabulary, so a pinned-but-unhandled method (the class the
            // 0.145 unified-exec begins fell into) needs its own finding to
            // become visible drift instead of a silent Activity gap.
            if let Some(watch) = protocol_watch {
                if let Some(message) = watch.observe(
                    crate::external_agent::protocol_watch::codex_unhandled_notification_finding(
                        other,
                    ),
                ) {
                    send_scoped_agent_event(
                        event_tx,
                        thread_id,
                        turn_id,
                        AgentEvent::Log {
                            level: "warn".to_string(),
                            message,
                        },
                    );
                }
            }
        }
    }
}

pub(crate) fn codex_mcp_tool_result_text(result: &serde_json::Value) -> String {
    let sanitized = sanitize_codex_mcp_tool_result_for_text(result);
    if let Some(s) = sanitized.as_str() {
        s.to_string()
    } else {
        serde_json::to_string_pretty(&sanitized).unwrap_or_default()
    }
}

pub(crate) fn sanitize_codex_mcp_tool_result_for_text(
    value: &serde_json::Value,
) -> serde_json::Value {
    match value {
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(sanitize_codex_mcp_tool_result_for_text)
                .collect(),
        ),
        serde_json::Value::Object(map) => {
            if codex_mcp_result_object_is_image(map) {
                let mut out = serde_json::Map::new();
                if let Some(value) = map.get("type") {
                    out.insert("type".to_string(), value.clone());
                } else {
                    out.insert(
                        "type".to_string(),
                        serde_json::Value::String("image".to_string()),
                    );
                }
                if let Some(value) = map.get("mimeType").or_else(|| map.get("mime_type")) {
                    out.insert("mimeType".to_string(), value.clone());
                }
                if let Some(value) = map.get("screenshot_path").or_else(|| map.get("path")) {
                    out.insert("artifact_path".to_string(), value.clone());
                }
                for key in ["data", "image_url", "imageUrl"] {
                    if let Some(bytes) = map
                        .get(key)
                        .and_then(|value| value.as_str())
                        .map(|value| value.len())
                    {
                        out.insert(format!("{key}_omitted_bytes"), serde_json::json!(bytes));
                    }
                }
                out.insert(
                    "image_content".to_string(),
                    serde_json::Value::String("omitted_for_intendant_text_history".to_string()),
                );
                return serde_json::Value::Object(out);
            }

            let sanitized = map
                .iter()
                .map(|(key, value)| (key.clone(), sanitize_codex_mcp_tool_result_for_text(value)))
                .collect();
            serde_json::Value::Object(sanitized)
        }
        _ => value.clone(),
    }
}

pub(crate) fn codex_mcp_result_object_is_image(
    map: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    let type_text = map
        .get("type")
        .or_else(|| map.get("mimeType"))
        .or_else(|| map.get("mime_type"))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    type_text.contains("image")
        || map
            .get("image_url")
            .or_else(|| map.get("imageUrl"))
            .and_then(|value| value.as_str())
            .is_some_and(|value| value.starts_with("data:image/"))
}

/// Build a failure message for a Codex `item/completed` item with
/// `status: "failed"`. Codex fills `error` for MCP tool faults and internal
/// failures, but for `commandExecution` items that ran to completion with a
/// non-zero exit it omits `error` — the diagnostic sits in `aggregatedOutput`
/// and `exitCode` instead. Prefer the structured `error` when present, else
/// synthesize something informative so downstream logs don't read
/// "unknown error" next to a real Python traceback.
pub(crate) fn extract_failure_message(item: &serde_json::Value) -> String {
    if let Some(err) = item.get("error") {
        match err {
            serde_json::Value::String(s) if !s.is_empty() => return s.clone(),
            serde_json::Value::Object(obj) => {
                if let Some(s) = obj.get("message").and_then(|v| v.as_str()) {
                    if !s.is_empty() {
                        return s.to_string();
                    }
                }
            }
            serde_json::Value::Null => {}
            other => return other.to_string(),
        }
    }

    let exit_code = item
        .get("exitCode")
        .and_then(|v| v.as_i64())
        .or_else(|| item.get("exit_code").and_then(|v| v.as_i64()));
    let output_tail = item
        .get("aggregatedOutput")
        .and_then(|v| v.as_str())
        .map(|s| {
            let trimmed = s.trim_end();
            const MAX: usize = 400;
            if trimmed.chars().count() > MAX {
                let start = trimmed.chars().count() - MAX;
                let tail: String = trimmed.chars().skip(start).collect();
                format!("…{}", tail)
            } else {
                trimmed.to_string()
            }
        })
        .filter(|s| !s.is_empty());

    match (exit_code, output_tail) {
        (Some(code), Some(tail)) => format!("command exited {}: {}", code, tail),
        (Some(code), None) => format!("command exited {} (no output)", code),
        (None, Some(tail)) => tail,
        (None, None) => "unknown error".to_string(),
    }
}

/// Extract the chain-of-thought text from a Codex `reasoning` item.
///
/// Codex v2 wraps the OpenAI Responses API reasoning shape, which has
/// historically varied: `text` (single string), `summary` (array of
/// `{type: "summary_text", text: "..."}` entries), or `content` (similar
/// array). Walk all three and concatenate whatever we find.
pub(crate) fn extract_reasoning_text(item: &serde_json::Value) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();

    if let Some(s) = item.get("text").and_then(|v| v.as_str()) {
        if !s.is_empty() {
            parts.push(s.to_string());
        }
    }

    for key in ["summary", "content"] {
        if let Some(arr) = item.get(key).and_then(|v| v.as_array()) {
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    if !s.is_empty() {
                        parts.push(s.to_string());
                    }
                } else if let Some(s) = entry.get("text").and_then(|v| v.as_str()) {
                    if !s.is_empty() {
                        parts.push(s.to_string());
                    }
                }
            }
        } else if let Some(s) = item.get(key).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                parts.push(s.to_string());
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

// ---------------------------------------------------------------------------
// ExternalAgent trait implementation
// ---------------------------------------------------------------------------
