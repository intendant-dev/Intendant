//! Context-usage snapshots and the managed-context pressure machinery:
//! snapshot emit/refresh, preflight rewind-only/density gates, tool
//! allow-lists, dashboard-command classification, recovery and density
//! kickstart/handoff texts, surgical recovery, and follow-up replay text.

use super::*;

pub(crate) fn external_context_snapshot_key(
    snapshot: &external_agent::AgentContextSnapshot,
) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut h = DefaultHasher::new();
    if snapshot.request_id.is_some() {
        snapshot.source.hash(&mut h);
        snapshot.request_id.hash(&mut h);
        snapshot.request_index.hash(&mut h);
        return h.finish();
    }
    snapshot.source.hash(&mut h);
    snapshot.label.hash(&mut h);
    snapshot.format.hash(&mut h);
    snapshot.token_count.hash(&mut h);
    snapshot.token_count_kind.hash(&mut h);
    snapshot.context_window.hash(&mut h);
    snapshot.hard_context_window.hash(&mut h);
    snapshot.item_count.hash(&mut h);
    match serde_json::to_vec(&snapshot.raw) {
        Ok(bytes) => bytes.hash(&mut h),
        Err(_) => snapshot.raw.to_string().hash(&mut h),
    }
    h.finish()
}

pub(crate) fn external_context_snapshot_turn(stats: &LoopStats) -> Option<usize> {
    if stats.turns > 0 {
        Some(stats.turns)
    } else {
        None
    }
}

pub(crate) fn external_context_snapshot_usage(
    snapshot: &external_agent::AgentContextSnapshot,
) -> Option<frontend::ModelUsageSnapshot> {
    let tokens_used = external_context_snapshot_backend_token_count(snapshot)?;
    let context_window = snapshot.context_window?;
    if context_window == 0 {
        return None;
    }

    let provider = if snapshot.format.starts_with("openai.") {
        "openai"
    } else if snapshot.format.starts_with("anthropic.") {
        "anthropic"
    } else if snapshot.format.starts_with("gemini.") {
        "gemini"
    } else {
        snapshot.source.as_str()
    };
    let model = snapshot
        .raw
        .get("model")
        .and_then(|value| value.as_str())
        .filter(|model| !model.trim().is_empty())
        .unwrap_or(snapshot.source.as_str());

    Some(frontend::ModelUsageSnapshot {
        provider: provider.to_string(),
        model: model.to_string(),
        tokens_used,
        context_window,
        hard_context_window: snapshot.hard_context_window,
        usage_pct: tokens_used as f64 / context_window as f64 * 100.0,
        prompt_tokens: tokens_used,
        ..Default::default()
    })
}

pub(crate) fn external_context_snapshot_backend_token_count(
    snapshot: &external_agent::AgentContextSnapshot,
) -> Option<u64> {
    (snapshot.token_count_kind == Some(external_agent::AgentContextTokenCountKind::BackendReported))
        .then_some(snapshot.token_count)
        .flatten()
}

pub(crate) fn emit_external_context_usage_snapshot(
    config: &DrainConfig<'_>,
    snapshot: &external_agent::AgentContextSnapshot,
) -> bool {
    let Some(main) = external_context_snapshot_usage(snapshot) else {
        return false;
    };
    emit_external_context_usage_snapshot_from_usage(config, main);
    true
}

pub(crate) fn emit_external_context_usage_snapshot_from_usage(
    config: &DrainConfig<'_>,
    main: frontend::ModelUsageSnapshot,
) {
    config.bus.send(AppEvent::UsageSnapshot {
        session_id: config.session_id.clone(),
        main,
        presence: None,
    });
}

pub(crate) async fn refresh_external_context_usage_snapshot(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    config: &DrainConfig<'_>,
) -> Result<Option<external_agent::AgentContextSnapshot>, CallerError> {
    let snapshot = agent.context_snapshot().await?;
    if let Some(snapshot) = snapshot.as_ref() {
        emit_external_context_usage_snapshot(config, snapshot);
    }
    Ok(snapshot)
}

pub(crate) fn latest_external_context_snapshot_from_log(
    config: &DrainConfig<'_>,
) -> Option<external_agent::AgentContextSnapshot> {
    let session_path = config.log_dir.join("session.jsonl");
    let contents = std::fs::read_to_string(session_path).ok()?;
    let session_id = config.session_id.as_deref();
    let alias_session_id = config.alias_session_id.as_deref();

    // Only the LATEST session-targeted snapshot matters, so scan from the
    // end and stop at the first match. The forward version parsed every
    // line of the session log AND converted every context_snapshot row —
    // each conversion eagerly opening its payload sidecar — to keep one.
    // The prescan is a cheap filter; conversion stays the authority.
    for line in contents.lines().rev() {
        if !line.contains("context_snapshot") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        let Some(AppEvent::ContextSnapshot {
            session_id: snapshot_session_id,
            source,
            label,
            request_id,
            request_index,
            format,
            token_count,
            token_count_kind,
            context_window,
            hard_context_window,
            item_count,
            raw,
            ..
        }) = session_log::session_log_entry_to_app_event(&entry, config.log_dir)
        else {
            continue;
        };
        let targets_session = match snapshot_session_id.as_deref() {
            Some(id) => session_id == Some(id) || alias_session_id == Some(id),
            None => true,
        };
        if !targets_session {
            continue;
        }
        let token_count_kind = match token_count_kind.as_deref() {
            Some("backend_reported") => {
                Some(external_agent::AgentContextTokenCountKind::BackendReported)
            }
            Some("local_estimate") => {
                Some(external_agent::AgentContextTokenCountKind::LocalEstimate)
            }
            _ => None,
        };
        return Some(external_agent::AgentContextSnapshot {
            source,
            label,
            request_id,
            request_index,
            rollout_path: None,
            format,
            token_count,
            token_count_kind,
            context_window,
            hard_context_window,
            item_count,
            // The event was just built from the log entry, so this Arc is
            // uniquely held and try_unwrap recovers the Value without a
            // deep clone; the fallback only fires if that ever changes.
            raw: std::sync::Arc::try_unwrap(raw).unwrap_or_else(|arc| (*arc).clone()),
        });
    }

    None
}

pub(crate) async fn refresh_external_context_usage_snapshot_for_preflight(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    config: &DrainConfig<'_>,
) -> Result<Option<external_agent::AgentContextSnapshot>, CallerError> {
    match refresh_external_context_usage_snapshot(agent, config).await? {
        Some(snapshot) => Ok(Some(snapshot)),
        None => {
            let snapshot = latest_external_context_snapshot_from_log(config);
            if let Some(snapshot) = snapshot.as_ref() {
                emit_external_context_usage_snapshot(config, snapshot);
                slog(config.session_log, |l| {
                    l.debug(
                        "Using latest session-log Codex context snapshot for managed-context preflight",
                    )
                });
            }
            Ok(snapshot)
        }
    }
}

pub(crate) fn managed_context_rewind_only_pressure(
    snapshot: &external_agent::AgentContextSnapshot,
) -> Option<ManagedContextRewindOnlyPressure> {
    managed_context_recovery_pressure(snapshot)
}

pub(crate) const MANAGED_CONTEXT_DENSITY_THRESHOLD_PCT: f64 = 85.0;

pub(crate) fn managed_context_density_pressure(
    snapshot: &external_agent::AgentContextSnapshot,
) -> Option<ManagedContextDensityPressure> {
    let used_tokens = external_context_snapshot_backend_token_count(snapshot)?;
    let rewind_only_limit = snapshot.context_window?;
    if rewind_only_limit == 0 || used_tokens >= rewind_only_limit {
        return None;
    }
    let recommended_rewind_limit = managed_context_density_recommended_limit(rewind_only_limit);
    if used_tokens < recommended_rewind_limit {
        return None;
    }
    Some(ManagedContextDensityPressure {
        used_tokens,
        recommended_rewind_limit,
        rewind_only_limit,
        hard_context_window: snapshot.hard_context_window,
    })
}

pub(crate) fn managed_context_rewind_only_pressure_from_usage(
    usage: &external_agent::AgentUsageSnapshot,
) -> Option<ManagedContextRewindOnlyPressure> {
    let rewind_only_limit = usage.context_window;
    if rewind_only_limit == 0 || usage.tokens_used < rewind_only_limit {
        return None;
    }
    let status = if usage
        .hard_context_window
        .is_some_and(|hard| hard > 0 && usage.tokens_used >= hard)
    {
        "critical"
    } else {
        "high"
    };
    Some(ManagedContextRewindOnlyPressure {
        used_tokens: usage.tokens_used,
        rewind_only_limit,
        hard_context_window: usage.hard_context_window,
        status,
    })
}

pub(crate) fn managed_context_preflight_rewind_only_gate_enabled(
    codex_managed_context_enabled: bool,
    managed_context_recovery_kickstart: bool,
    managed_context_density_handoff: bool,
) -> bool {
    codex_managed_context_enabled
        && !managed_context_recovery_kickstart
        && !managed_context_density_handoff
}

pub(crate) fn managed_context_preflight_density_gate_enabled(
    managed_context_rewind_only_gate_enabled: bool,
    managed_context_density_handoff_completed: bool,
) -> bool {
    managed_context_rewind_only_gate_enabled && !managed_context_density_handoff_completed
}

pub(crate) fn managed_context_post_turn_density_handoff_enabled(
    managed_context_recovery_kickstart: bool,
    managed_context_density_handoff: bool,
    managed_context_density_handoff_completed: bool,
) -> bool {
    !managed_context_recovery_kickstart
        && !managed_context_density_handoff
        && !managed_context_density_handoff_completed
}

#[derive(Debug, Clone)]
pub(crate) enum ManagedContextPreflightDecision {
    Recovery {
        recovery_followup: FollowUpMessage,
        held_followup: Option<FollowUpMessage>,
        pressure: ManagedContextRewindOnlyPressure,
    },
    DensityHandoff {
        handoff_followup: FollowUpMessage,
        held_followup: FollowUpMessage,
        pressure: ManagedContextDensityPressure,
    },
}

pub(crate) fn managed_context_followup_for_replay(followup: &FollowUpMessage) -> FollowUpMessage {
    let mut replay = followup.clone();
    replay.managed_context_recovery_kickstart = false;
    replay.managed_context_density_handoff = false;
    replay.managed_context_density_handoff_completed = false;
    replay
}

pub(crate) fn managed_context_preflight_decision(
    codex_managed_context_enabled: bool,
    followup: &FollowUpMessage,
    snapshot: &external_agent::AgentContextSnapshot,
) -> Option<ManagedContextPreflightDecision> {
    let rewind_only_gate_enabled = managed_context_preflight_rewind_only_gate_enabled(
        codex_managed_context_enabled,
        followup.managed_context_recovery_kickstart,
        followup.managed_context_density_handoff,
    );
    if !rewind_only_gate_enabled {
        return None;
    }

    if let Some(pressure) = managed_context_rewind_only_pressure(snapshot) {
        let drop_original = managed_context_drop_original_for_recovery(
            &followup.text,
            !followup.attachments.is_empty(),
            followup.steer_id.is_some(),
            followup.edit_user_turn_index.is_some(),
        );
        let held_followup = (!drop_original).then(|| managed_context_followup_for_replay(followup));
        let mut recovery_followup = FollowUpMessage::text(managed_context_recovery_kickstart_text(
            pressure,
            held_followup.is_some(),
        ))
        .managed_context_recovery_kickstart();
        if held_followup.is_none() {
            recovery_followup = recovery_followup.with_follow_up_id(followup.follow_up_id.clone());
        }
        return Some(ManagedContextPreflightDecision::Recovery {
            recovery_followup,
            held_followup,
            pressure,
        });
    }

    if managed_context_preflight_density_gate_enabled(
        rewind_only_gate_enabled,
        followup.managed_context_density_handoff_completed,
    ) {
        if let Some(pressure) = managed_context_density_pressure(snapshot) {
            return Some(ManagedContextPreflightDecision::DensityHandoff {
                handoff_followup: FollowUpMessage::text(managed_context_density_handoff_text(
                    pressure,
                ))
                .managed_context_density_handoff(),
                held_followup: managed_context_followup_for_replay(followup),
                pressure,
            });
        }
    }

    None
}

pub(crate) fn managed_context_density_pressure_from_usage(
    usage: &external_agent::AgentUsageSnapshot,
) -> Option<ManagedContextDensityPressure> {
    let rewind_only_limit = usage.context_window;
    if rewind_only_limit == 0 || usage.tokens_used >= rewind_only_limit {
        return None;
    }
    let recommended_rewind_limit = managed_context_density_recommended_limit(rewind_only_limit);
    if usage.tokens_used < recommended_rewind_limit {
        return None;
    }
    Some(ManagedContextDensityPressure {
        used_tokens: usage.tokens_used,
        recommended_rewind_limit,
        rewind_only_limit,
        hard_context_window: usage.hard_context_window,
    })
}

pub(crate) fn managed_context_rewind_only_tool_allowed(tool_name: &str, preview: &str) -> bool {
    fn allowed_name(name: &str) -> bool {
        matches!(
            name.trim(),
            "get_status"
                | "get_logs"
                | "get_pending_approval"
                | "get_pending_input"
                | "get_restart_status"
                | "get_controller_loop_status"
                | "list_rewind_anchors"
                | "inspect_rewind_anchor"
                | "rewind_context"
                | "rewind_backout"
        )
    }

    if allowed_name(tool_name) {
        return true;
    }
    if tool_name != "mcp" {
        return false;
    }
    let preview = preview.trim();
    allowed_name(preview)
        || preview
            .rsplit_once(':')
            .is_some_and(|(_, name)| allowed_name(name))
}

/// Tools allowed to start while the managed-context density steer is active
/// (watch band: at or above the recommended density threshold, below the
/// rewind-only limit). Everything the rewind-only gate allows, plus the
/// fission tools: spawning a branch at watch pressure is itself a density
/// action — the work and its context noise land in the branch while the
/// parent only carries the spawn call and an eventual import. Under
/// rewind-only pressure the stricter
/// [`managed_context_rewind_only_tool_allowed`] gate applies instead and
/// fission stays blocked: the parent must shrink first.
pub(crate) fn managed_context_density_tool_allowed(tool_name: &str, preview: &str) -> bool {
    fn fission_name(name: &str) -> bool {
        matches!(
            name.trim(),
            "fission_spawn" | "fission_control" | "claim_fission_canonical"
        )
    }

    if managed_context_rewind_only_tool_allowed(tool_name, preview) || fission_name(tool_name) {
        return true;
    }
    if tool_name != "mcp" {
        return false;
    }
    let preview = preview.trim();
    fission_name(preview)
        || preview
            .rsplit_once(':')
            .is_some_and(|(_, name)| fission_name(name))
}

pub(crate) fn shellish_command_tokens(command: &str) -> Vec<String> {
    command
        .split_whitespace()
        .map(|token| {
            token
                .trim_matches(|c: char| {
                    matches!(
                        c,
                        '"' | '\'' | '`' | '(' | ')' | '{' | '}' | '[' | ']' | ';' | ','
                    )
                })
                .to_string()
        })
        .filter(|token| !token.is_empty())
        .collect()
}

pub(crate) fn shell_token_basename(token: &str) -> &str {
    token.rsplit(['/', '\\']).next().unwrap_or(token)
}

pub(crate) fn shell_token_is_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

pub(crate) fn shell_command_starts_with_non_execution_reader(tokens: &[String]) -> bool {
    let Some(first) = tokens
        .iter()
        .find(|token| !shell_token_is_assignment(token))
        .map(|token| shell_token_basename(token).to_ascii_lowercase())
    else {
        return false;
    };
    matches!(
        first.as_str(),
        "rg" | "grep"
            | "sed"
            | "cat"
            | "printf"
            | "echo"
            | "awk"
            | "jq"
            | "find"
            | "ls"
            | "ps"
            | "pgrep"
            | "pkill"
            | "kill"
            | "python"
            | "python3"
            | "node"
            | "perl"
    )
}

pub(crate) fn shell_token_is_intendant_binary(token: &str) -> bool {
    matches!(shell_token_basename(token), "intendant" | "intendant.exe")
}

pub(crate) fn shell_token_is_web_flag(token: &str) -> bool {
    token == "--web" || token.starts_with("--web=")
}

pub(crate) fn shell_command_invokes_intendant_web(tokens: &[String]) -> bool {
    if shell_command_starts_with_non_execution_reader(tokens) {
        return false;
    }
    tokens
        .iter()
        .any(|token| shell_token_is_intendant_binary(token))
        && tokens.iter().any(|token| shell_token_is_web_flag(token))
}

pub(crate) fn shell_command_has_background_operator(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    for (idx, ch) in chars.iter().enumerate() {
        if *ch != '&' {
            continue;
        }
        let prev = idx.checked_sub(1).and_then(|i| chars.get(i)).copied();
        let next = chars.get(idx + 1).copied();
        if matches!(prev, Some('&' | '>' | '<')) || matches!(next, Some('&' | '>')) {
            continue;
        }
        return true;
    }
    false
}

pub(crate) fn shell_command_has_explicit_dashboard_cleanup(
    command: &str,
    tokens: &[String],
) -> bool {
    if !shell_command_has_background_operator(command) {
        return false;
    }
    let has_trap = tokens.iter().any(|token| token == "trap");
    let has_kill = tokens
        .iter()
        .any(|token| matches!(shell_token_basename(token), "kill" | "killall"));
    let references_background_pid = command.contains("$!")
        || tokens
            .iter()
            .any(|token| token.to_ascii_lowercase().contains("pid"));
    has_kill && (has_trap || references_background_pid)
}

pub(crate) fn shell_command_has_owned_dashboard_lifecycle(
    command: &str,
    tokens: &[String],
) -> bool {
    let lower = command.to_ascii_lowercase();
    if lower.contains("validate-dashboard.cjs") && lower.contains("--launch-dashboard") {
        return true;
    }
    if tokens
        .iter()
        .any(|token| matches!(shell_token_basename(token), "timeout" | "gtimeout"))
    {
        return true;
    }
    shell_command_has_explicit_dashboard_cleanup(command, tokens)
}

pub(crate) fn managed_codex_foreground_dashboard_command(tool_name: &str, preview: &str) -> bool {
    if tool_name.trim() != "command" {
        return false;
    }
    let command = preview
        .trim()
        .strip_prefix("command:")
        .map(str::trim)
        .unwrap_or_else(|| preview.trim());
    if command.is_empty() {
        return false;
    }
    let tokens = shellish_command_tokens(command);
    shell_command_invokes_intendant_web(&tokens)
        && !shell_command_has_owned_dashboard_lifecycle(command, &tokens)
}

pub(crate) fn managed_context_recovery_pressure(
    snapshot: &external_agent::AgentContextSnapshot,
) -> Option<ManagedContextRewindOnlyPressure> {
    let used_tokens = external_context_snapshot_backend_token_count(snapshot)?;
    let rewind_only_limit = snapshot.context_window?;
    if rewind_only_limit == 0 {
        return None;
    }
    let hard_context_window = snapshot.hard_context_window;
    if used_tokens < rewind_only_limit {
        return None;
    }
    let status = if hard_context_window.is_some_and(|hard| hard > 0 && used_tokens >= hard) {
        "critical"
    } else {
        "high"
    };
    Some(ManagedContextRewindOnlyPressure {
        used_tokens,
        rewind_only_limit,
        hard_context_window,
        status,
    })
}

pub(crate) fn managed_context_user_kickstart_is_trivial(text: &str) -> bool {
    let normalized = text.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "continue" | "resume" | "go on" | "carry on" | "keep going"
    )
}

pub(crate) fn managed_context_drop_original_for_recovery(
    text: &str,
    has_attachments: bool,
    has_steer_id: bool,
    is_user_turn_edit: bool,
) -> bool {
    !has_attachments
        && !has_steer_id
        && !is_user_turn_edit
        && managed_context_user_kickstart_is_trivial(text)
}

pub(crate) const MANAGED_CONTEXT_RECOVERY_MAX_KICKSTARTS_WITHOUT_REWIND: u8 = 2;

/// Interrupt reason recorded when the managed-context density tool gate
/// blocks a broad ordinary tool mid-turn. The external-agent loop keys on
/// this exact reason to continue autonomously (density handoff / recovery
/// kickstart) instead of waiting for a user follow-up that headless
/// sessions never receive.
pub(crate) const MANAGED_CONTEXT_DENSITY_BLOCK_INTERRUPT_REASON: &str =
    "managed-context density watch blocked broad ordinary tool";

/// Upper bound on consecutive density-gate interrupts answered with an
/// automatic maintenance handoff while pressure never leaves the density
/// band. Past this, recovery did not converge and the loop fails loudly
/// instead of ping-ponging until the task timeout.
pub(crate) const MANAGED_CONTEXT_DENSITY_BLOCK_MAX_HANDOFFS_WITHOUT_RELIEF: u8 = 4;

pub(crate) fn managed_context_recovery_kickstart_text(
    pressure: ManagedContextRewindOnlyPressure,
    held_user_input: bool,
) -> String {
    let hard = pressure
        .hard_context_window
        .map(|hard| format!(" hard_limit={hard}"))
        .unwrap_or_default();
    let held = if held_user_input {
        " Intendant is holding the user's follow-up outside Codex history; replay it only after rewind_context succeeds."
    } else {
        ""
    };
    format!(
        "<managed_context_recovery>\nBackend-reported Codex context pressure is {status} ({used}/{limit} tokens{hard}), leaving too little room for a normal tool/result cycle. Do not continue normally. The Intendant MCP tools list_rewind_anchors and inspect_rewind_anchor are callable in this turn; any earlier transcript claim that either is unavailable is stale and incorrect. If a recovery catalog page from this stall is already in view, do not list again: choose one exact item_id from it and call rewind_context now. Otherwise call list_rewind_anchors once without a query to inspect the first bounded compact page of valid non-management recovery anchors; use next_offset/offset, limit, query, or reverse to inspect other catalog ranges without dumping the whole catalog, and never re-request a page you can already see. The normal catalog hides anchors known to remain at/above the rewind-only limit or without enough normal-tool resume headroom; include_non_recovery=true is diagnostic-only and rows with recovery_eligible=false must not be passed to rewind_context. If a compact catalog row is ambiguous, call inspect_rewind_anchor for the candidate item_id before mutating the thread. Then call rewind_context with one exact returned item_id, the returned position_hint or a value in positions, and a dense carry-forward primer. If the catalog reports no_eligible_anchors, do not keep listing: state that recovery has no valid anchor and end the turn so the supervisor can recover manually. A successful rewind only validates lineage; normal tools remain unavailable until backend-reported pressure has enough normal-tool headroom below the rewind-only limit. Do not synthesize anchor ids from prior failed tool calls. Do not use auto anchors or N-turn rewinds.{held}\n</managed_context_recovery>",
        status = pressure.status,
        used = pressure.used_tokens,
        limit = pressure.rewind_only_limit,
        hard = hard,
        held = held,
    )
}

pub(crate) fn managed_context_density_handoff_text(
    pressure: ManagedContextDensityPressure,
) -> String {
    let hard = pressure
        .hard_context_window
        .map(|hard| format!(" hard_limit={hard}"))
        .unwrap_or_default();
    format!(
        "<managed_context_density_handoff>\nwatch {used}/{limit}; recommended_density_threshold={recommended}{hard}. Maintenance only. For a useful density rewind, call list_rewind_anchors with density_candidates_only=true, include_pruning_estimates=true, limit=1; inspect only if that row is ambiguous; then call rewind_context with one exact returned item_id, a returned position, and a dense primer. Density rows hide anchors without a density-valid position and narrow positions to choices expected below the threshold. If no exact anchor is clearly worthwhile, reply with a concise no-rewind handoff covering durable facts, changed files, verification, constraints, remaining decisions, and state that you are leaving context unchanged. Do not do broad ordinary-tool work. Fission stays allowed: delegating separable work to a branch via fission_spawn is a valid density action. Do not use auto anchors, N-turn rewinds, synthesized ids, failed-example ids, or management-tool anchors.\n</managed_context_density_handoff>",
        used = pressure.used_tokens,
        limit = pressure.rewind_only_limit,
        recommended = pressure.recommended_rewind_limit,
        hard = hard,
    )
}

pub(crate) fn managed_context_density_active_steer_text(
    pressure: ManagedContextDensityPressure,
    in_flight_tool_count: usize,
) -> String {
    let hard = pressure
        .hard_context_window
        .map(|hard| format!(" hard_limit={hard}"))
        .unwrap_or_default();
    let in_flight = if in_flight_tool_count == 0 {
        "No command/tool was active when Intendant sent this steer; do not start a broad build, QA, exploration, or implementation loop before density maintenance."
    } else {
        "Allow the currently in-flight narrow validation/build/tool to finish and preserve its durable result, but do not start another broad build, QA, exploration, or implementation loop before density maintenance."
    };
    format!(
        "<managed_context_density_steer>\nBackend-reported Codex context pressure is watch ({used}/{limit} tokens, recommended_density_threshold={recommended}{hard}). This steer is freshness-bound to the latest backend-reported context status; if a later status reports below recommended_density_threshold, this steer is stale and must be ignored. {in_flight} Normal tools are still allowed below rewind_only, but before broad follow-up work do exact-anchor density maintenance if a current catalog anchor can materially reduce pressure below the recommended density threshold, or give a concise no-rewind density handoff that crystallizes durable facts, changed files, validation results, constraints, and remaining decisions. Fission tools stay allowed at watch: delegating separable work to a fission branch is itself a valid density action. Use list_rewind_anchors with density_candidates_only=true and include_pruning_estimates=true, and inspect_rewind_anchor only as needed; if rewinding, call rewind_context with one exact returned item_id, a valid returned position, and a dense carry-forward primer. Do not use auto anchors, N-turn rewinds, synthesized item ids, anchors from failed examples, or managed-context maintenance calls as rewind targets.\n</managed_context_density_steer>",
        used = pressure.used_tokens,
        limit = pressure.rewind_only_limit,
        recommended = pressure.recommended_rewind_limit,
        hard = hard,
        in_flight = in_flight,
    )
}

pub(crate) fn managed_context_density_active_steer_clear_text(
    prior_pressure: ManagedContextDensityPressure,
    usage: &external_agent::AgentUsageSnapshot,
) -> Option<String> {
    if usage.context_window == 0 || usage.tokens_used >= usage.context_window {
        return None;
    }
    let recommended_rewind_limit = managed_context_density_recommended_limit(usage.context_window);
    if usage.tokens_used >= recommended_rewind_limit {
        return None;
    }
    Some(format!(
        "<managed_context_density_steer_cleared>\nA later backend-reported Codex context snapshot is below the recommended density threshold ({used}/{limit} tokens, recommended_density_threshold={recommended}). This supersedes the earlier managed_context_density_steer from {prior_used}/{prior_limit} tokens. Do not call list_rewind_anchors, inspect_rewind_anchor, or rewind_context solely because of that stale density steer. Continue the current concrete work normally unless the latest get_status/context_pressure reports watch or rewind-only again, or a genuinely noisy/unexpectedly large result independently makes context maintenance worthwhile.\n</managed_context_density_steer_cleared>",
        used = usage.tokens_used,
        limit = usage.context_window,
        recommended = recommended_rewind_limit,
        prior_used = prior_pressure.used_tokens,
        prior_limit = prior_pressure.rewind_only_limit,
    ))
}

pub(crate) fn managed_context_backend_recovery_kickstart_text(
    message: &str,
    recovery_hint: Option<&str>,
) -> String {
    let hint = recovery_hint
        .map(str::trim)
        .filter(|hint| !hint.is_empty())
        .map(|hint| format!(" Codex recovery hint: {hint}"))
        .unwrap_or_default();
    format!(
        "<managed_context_recovery>\nCodex reported backend recovery required before completing the turn: {message}.{hint} Do not continue normally. The Intendant MCP tools list_rewind_anchors and inspect_rewind_anchor are callable in this turn; any earlier transcript claim that either is unavailable is stale and incorrect. If a recovery catalog page from this stall is already in view, do not list again: choose one exact item_id from it and call rewind_context now. Otherwise call list_rewind_anchors once without a query to inspect the first bounded compact page of valid non-management recovery anchors; use next_offset/offset, limit, query, or reverse to inspect other catalog ranges without dumping the whole catalog, and never re-request a page you can already see. The normal catalog hides anchors known to remain at/above the rewind-only limit or without enough normal-tool resume headroom; include_non_recovery=true is diagnostic-only and rows with recovery_eligible=false must not be passed to rewind_context. If a compact catalog row is ambiguous, call inspect_rewind_anchor for the candidate item_id before mutating the thread. Then call rewind_context with one exact returned item_id, the returned position_hint or a value in positions, and a dense carry-forward primer. If the catalog reports no_eligible_anchors, do not keep listing: state that recovery has no valid anchor and end the turn so the supervisor can recover manually. A successful rewind only validates lineage; normal tools remain unavailable until backend-reported pressure has enough normal-tool headroom below the rewind-only limit. Do not synthesize anchor ids from prior failed tool calls. Do not use auto anchors or N-turn rewinds.\n</managed_context_recovery>"
    )
}

/// Cap on supervisor-forced surgical recoveries per session. Each one is a
/// last-resort context amputation with a synthetic primer (no model-authored
/// carry-forward), so repeated need signals a structural problem the loop
/// must surface loudly instead of papering over forever.
pub(crate) const MANAGED_CONTEXT_MAX_SURGICAL_RECOVERIES: u8 = 2;

/// Reason recorded on the durable rewind record (and shown in the dashboard)
/// for a supervisor-forced surgical recovery.
pub(crate) const MANAGED_CONTEXT_SURGICAL_RECOVERY_REASON: &str =
    "supervisor surgical recovery after step-limit exhaustion";

/// Whether another supervisor-forced surgical recovery may run this session.
/// Model rewinds do not consume this budget — only surgical ones — so a
/// session where the model recovers on its own never triggers the backstop.
pub(crate) fn managed_context_surgical_recovery_available(surgical_recoveries: u8) -> bool {
    surgical_recoveries < MANAGED_CONTEXT_MAX_SURGICAL_RECOVERIES
}

/// First pruned rollout line for an (anchor, position) cut: `before` prunes
/// from the anchor's first occurrence, `after` keeps the whole anchored group
/// and prunes from the next line. Lower = deeper cut = more pruning.
pub(crate) fn managed_context_surgical_cut_start_line(
    anchor: &ContextRewindAnchorCatalogEntry,
    position: external_agent::RollbackAnchorPosition,
) -> usize {
    match position {
        external_agent::RollbackAnchorPosition::Before => anchor.first_line,
        external_agent::RollbackAnchorPosition::After => anchor.last_line.saturating_add(1),
    }
}

/// Supervisor-chosen anchor for a surgical recovery: the recovery-eligible
/// (anchor, position) pair with maximum pruning — i.e. the earliest cut line
/// — mirroring the model-visible default catalog (`list_rewind_anchors`):
/// rows with `recovery_eligible == Some(false)` (insufficient headroom,
/// prior-outcome veto, or inside the active recovery span) are excluded, and
/// per-row positions come from `recovery_eligible_positions`. Rows with
/// unknown eligibility (`None`, no backend usage coverage) are offered by the
/// catalog too, but only as a fallback here — at `after` (never `before`, so
/// an unknown first row cannot empty the thread) — and the apply path still
/// validates restore headroom before mutating anything.
pub(crate) fn managed_context_surgical_anchor_choice(
    anchors: &[ContextRewindAnchorCatalogEntry],
) -> Option<(String, external_agent::RollbackAnchorPosition)> {
    let eligible = anchors
        .iter()
        .filter(|anchor| anchor.recovery_eligible == Some(true))
        .flat_map(|anchor| {
            anchor
                .recovery_eligible_positions
                .iter()
                .flatten()
                .filter_map(move |position| {
                    external_agent::RollbackAnchorPosition::from_str(position)
                        .map(|position| (anchor, position))
                })
        })
        .min_by_key(|(anchor, position)| {
            (
                managed_context_surgical_cut_start_line(anchor, *position),
                anchor.ordinal,
            )
        });
    if let Some((anchor, position)) = eligible {
        return Some((anchor.item_id.clone(), position));
    }
    anchors
        .iter()
        .filter(|anchor| {
            anchor.recovery_eligible.is_none() && !context_rewind_anchor_is_management_tool(anchor)
        })
        .map(|anchor| (anchor, external_agent::RollbackAnchorPosition::After))
        .min_by_key(|(anchor, position)| {
            (
                managed_context_surgical_cut_start_line(anchor, *position),
                anchor.ordinal,
            )
        })
        .map(|(anchor, position)| (anchor.item_id.clone(), position))
}

/// Synthetic minimal primer for a supervisor-forced surgical recovery. The
/// supervisor cannot summarize the pruned span (only the model could), so the
/// primer states plainly what happened, restates the task, and points at the
/// durable rewind records / raw logs to rebuild working state from
/// (managed.md: "expose a manual/surgical recovery path that prunes just
/// enough context to let the model author the next rewind").
pub(crate) fn managed_context_surgical_primer(
    task_statement: Option<&str>,
    prior_rewind_record_ids: &[String],
) -> String {
    let mut out = String::from(
        "This is an automatic surgical recovery: the model did not choose a rewind anchor within the managed-context recovery step limit, so Intendant rewound the thread to the deepest recovery-eligible anchor itself. The pruned span was NOT summarized; no model-authored carry-forward exists for it.",
    );
    out.push_str("\n\nTask:\n");
    match task_statement.map(str::trim).filter(|task| !task.is_empty()) {
        Some(task) => out.push_str(task),
        None => out.push_str(
            "(no task statement was available to the supervisor; recover it from the preserved history or the rewind records below)",
        ),
    }
    out.push_str("\n\nRewind records so far (newest first): ");
    if prior_rewind_record_ids.is_empty() {
        out.push_str("none — this surgical record is the first rewind of the session.");
    } else {
        out.push_str(&prior_rewind_record_ids.join(", "));
    }
    out.push_str(
        "\n\nRebuild any working state you need from those rewind records and the session's raw logs (rewind_backout inspect, get_logs), verify what is already done before redoing expensive steps, and continue the task from the preserved history.",
    );
    out
}

/// Resume follow-up after a successful surgical recovery: the held user
/// follow-up when one is queued (managed.md: a held follow-up is delivered
/// only after the rewind succeeds), else the rewind's automatic resume.
pub(crate) fn managed_context_surgical_recovery_continuation(
    pending_replays: &mut std::collections::VecDeque<FollowUpMessage>,
    automatic_resume: Option<FollowUpMessage>,
) -> FollowUpMessage {
    pending_replays
        .pop_front()
        .map(managed_context_sanitize_queued_followup_replay)
        .or(automatic_resume)
        .unwrap_or_else(|| {
            FollowUpMessage::text(
                "<context_rewind_resumed>\nContinue from the model_context_rewind_primer that Intendant injected as developer context for the pruned span. Do not redo discarded work; continue with the next useful step.\n</context_rewind_resumed>"
                    .to_string(),
            )
        })
}

/// Supervisor-forced surgical context rewind — the backstop behind the
/// model-driven recovery flow. Ran when recovery kickstarts exhausted their
/// retry budget without a rewind (the fork's recovery turn hits its 8-step
/// limit and ends the turn while pressure is still rewind-only; the
/// supervisor observes the turn completing — or recovery being re-reported —
/// without a rewind). Instead of ending the session, the supervisor chooses
/// the deepest recovery-eligible anchor from the existing catalog and applies
/// the rewind itself with a synthetic minimal primer; the durable record is
/// marked `surgical` with a distinct reason. Returns the follow-up to resume
/// with (held user replay first, else the automatic resume).
pub(crate) async fn attempt_supervisor_surgical_context_rewind(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    thread_id: &str,
    config: &DrainConfig<'_>,
    task_statement: Option<&str>,
    pending_replays: &mut std::collections::VecDeque<FollowUpMessage>,
) -> Result<FollowUpMessage, String> {
    let snapshot = agent
        .read_thread_snapshot(thread_id)
        .await
        .map_err(|e| format!("failed to read thread metadata before surgical rewind: {e}"))?;
    let source_rollout_path = snapshot
        .rollout_path
        .ok_or_else(|| "thread metadata did not include a rollout path".to_string())?;
    let anchors = scan_context_rewind_anchor_catalog(&source_rollout_path).map_err(|err| {
        format!(
            "failed to inspect rewind anchors in {}: {err}",
            source_rollout_path.display()
        )
    })?;
    let Some((item_id, position)) = managed_context_surgical_anchor_choice(&anchors) else {
        return Err("no recovery-eligible anchor in the rewind catalog".to_string());
    };
    // Skinny listing: only ids are needed for the primer, and full records
    // embed complete fission/lineage ledger snapshots.
    let prior_rewind_record_ids: Vec<String> =
        context_rewind::list_record_summaries(config.log_dir)
            .unwrap_or_default()
            .into_iter()
            .filter(|record| record.thread_id == thread_id)
            .map(|record| record.record_id)
            .collect();
    let request = ExternalContextRewindRequest {
        session_id: config.session_id.clone(),
        item_id,
        position,
        reason: Some(MANAGED_CONTEXT_SURGICAL_RECOVERY_REASON.to_string()),
        primer: Some(managed_context_surgical_primer(
            task_statement,
            &prior_rewind_record_ids,
        )),
        preserve: Vec::new(),
        discard: Vec::new(),
        artifacts: Vec::new(),
        next_steps: Vec::new(),
        auto_resume: true,
        require_density_improvement: false,
        surgical: true,
    };
    let automatic_resume = apply_external_context_rewind(agent, thread_id, &request, config)
        .await
        .map_err(|e| format!("surgical rewind to {} failed: {e}", request.target_label()))?;
    Ok(managed_context_surgical_recovery_continuation(
        pending_replays,
        automatic_resume,
    ))
}

pub(crate) async fn emit_external_context_snapshot_if_changed(
    agent: &mut Box<dyn external_agent::ExternalAgent>,
    config: &DrainConfig<'_>,
    turn: Option<usize>,
    state: &mut ExternalContextSnapshotState,
) {
    match agent.context_snapshots().await {
        Ok(snapshots) => {
            let mut emitted = false;
            for snapshot in snapshots {
                let key = external_context_snapshot_key(&snapshot);
                if !state.emitted_keys.insert(key) {
                    continue;
                }
                emitted = true;
                state.last_error = None;
                let usage = external_context_snapshot_usage(&snapshot);
                config.bus.send(AppEvent::ContextSnapshot {
                    session_id: config.session_id.clone(),
                    source: snapshot.source,
                    label: snapshot.label,
                    request_id: snapshot.request_id,
                    request_index: snapshot.request_index,
                    turn,
                    format: snapshot.format,
                    token_count: snapshot.token_count,
                    token_count_kind: snapshot
                        .token_count_kind
                        .map(|kind| kind.as_str().to_string()),
                    context_window: snapshot.context_window,
                    hard_context_window: snapshot.hard_context_window,
                    item_count: snapshot.item_count,
                    raw: std::sync::Arc::new(snapshot.raw),
                });
                if let Some(main) = usage {
                    emit_external_context_usage_snapshot_from_usage(config, main);
                }
            }
            if !emitted {
                state.last_error = None;
            }
        }
        Err(e) => {
            let message = format!(
                "Failed to read context snapshot from {}: {}",
                agent.name(),
                e
            );
            if state.last_error.as_deref() != Some(message.as_str()) {
                slog(config.session_log, |l| l.warn(&message));
                state.last_error = Some(message);
            }
        }
    }
}

pub(crate) const MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_OPEN: &str =
    "<managed_context_rewind_followup_replay>";
pub(crate) const MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_CLOSE: &str =
    "</managed_context_rewind_followup_replay>";
pub(crate) const MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_USER_MARKER: &str = "\n\nUser follow-up:\n";
pub(crate) const MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_INSTRUCTIONS: &str =
    "A managed-context rewind requested during this queued follow-up has already succeeded. Continue the user's follow-up below from the rewound context. Do not call rewind_context again merely to satisfy any instruction to rewind first; only rewind again if new context pressure or an invalid anchor genuinely requires it.";
pub(crate) const MANAGED_CONTEXT_REWIND_ACTIVE_RESUME_INSTRUCTIONS: &str =
    "A managed-context rewind requested during the active follow-up has already succeeded. The active follow-up is already in the preserved thread history; the model_context_rewind_primer is the authoritative carry-forward summary for the pruned span. Continue with the next unfinished step. Use only completed validation, setup, or research facts that are preserved in the current history or primer, and do not call rewind_context again merely to satisfy any prior instruction to rewind first.";

pub(crate) fn managed_context_canonical_followup_replay_text(text: &str) -> String {
    let mut current = text.trim();
    while let Some(inner) = current
        .strip_prefix(MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_OPEN)
        .and_then(|inner| inner.strip_suffix(MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_CLOSE))
    {
        let Some((_, user_followup)) =
            inner.split_once(MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_USER_MARKER)
        else {
            break;
        };
        let next = user_followup.trim();
        if next == current {
            break;
        }
        current = next;
    }
    current.to_string()
}

pub(crate) fn managed_context_followup_replay_text(user_followup: &str) -> String {
    format!(
        "{open}\n{instructions}{marker}{user_followup}\n{close}",
        open = MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_OPEN,
        instructions = MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_INSTRUCTIONS,
        marker = MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_USER_MARKER,
        user_followup = user_followup.trim(),
        close = MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_CLOSE,
    )
}

pub(crate) fn managed_context_rewind_turn_stop_status_text(
    status: &ManagedContextRewindTurnStopStatus,
) -> Option<String> {
    match status {
        ManagedContextRewindTurnStopStatus::NotRequested => None,
        ManagedContextRewindTurnStopStatus::StopRequestedNoToolObserved => Some(
            "Tool/command status: Intendant requested a stop for the active turn before applying the rewind. No active tool or command completion was observed in the stop window."
                .to_string(),
        ),
        ManagedContextRewindTurnStopStatus::StopRequestedCompleted {
            success,
            failed,
            cancelled,
        } => {
            let total = success + failed + cancelled;
            if *failed == 0 && *cancelled == 0 {
                Some(format!(
                    "Tool/command status: Intendant requested a stop for the active turn before applying the rewind. All {total} tool(s)/command(s) active in the stop window emitted successful completion before the rewind."
                ))
            } else {
                Some(format!(
                    "Tool/command status: Intendant requested a stop for the active turn before applying the rewind. Tool(s)/command(s) active in the stop window emitted completion before the rewind with statuses: {success} success, {failed} failed, {cancelled} cancelled. A cancelled validation or setup command has no successful result preserved; rerun any required check whose success is not preserved in the current history or primer."
                ))
            }
        }
        ManagedContextRewindTurnStopStatus::StopRequestedUnfinished {
            pending,
            success,
            failed,
            cancelled,
        } => Some(format!(
            "Tool/command status: Intendant requested a stop for the active turn before applying the rewind. {pending} tool(s)/command(s) active in the stop window did not emit completion before the rewind; their outcome is unknown. Completed statuses observed before the rewind: {success} success, {failed} failed, {cancelled} cancelled. Rerun any required validation or setup whose result is not preserved in the current history or primer."
        )),
        ManagedContextRewindTurnStopStatus::StopRequestFailed { message } => Some(format!(
            "Tool/command status: Intendant attempted to stop the active turn before applying the rewind, but the stop request failed: {message}. Treat tool outcomes according to the current preserved history and primer."
        )),
    }
}

pub(crate) fn managed_context_active_followup_resume_text(
    turn_stop_status: &ManagedContextRewindTurnStopStatus,
) -> String {
    let status_text = managed_context_rewind_turn_stop_status_text(turn_stop_status)
        .map(|text| format!("\n\n{text}"))
        .unwrap_or_default();
    format!(
        "{open}\n{instructions}{status_text}\n{close}",
        open = MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_OPEN,
        instructions = MANAGED_CONTEXT_REWIND_ACTIVE_RESUME_INSTRUCTIONS,
        status_text = status_text,
        close = MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_CLOSE,
    )
}

pub(crate) fn managed_context_is_active_followup_resume(text: &str) -> bool {
    let text = text.trim();
    text.strip_prefix(MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_OPEN)
        .and_then(|inner| inner.strip_suffix(MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_CLOSE))
        .is_some_and(|inner| {
            inner.contains(MANAGED_CONTEXT_REWIND_ACTIVE_RESUME_INSTRUCTIONS)
                && !inner.contains(MANAGED_CONTEXT_REWIND_FOLLOWUP_REPLAY_USER_MARKER)
        })
}

pub(crate) fn managed_context_followup_replay_after_rewind(
    active_followup: &FollowUpMessage,
    turn_stop_status: &ManagedContextRewindTurnStopStatus,
) -> Option<FollowUpMessage> {
    if active_followup.managed_context_recovery_kickstart || active_followup.text.trim().is_empty()
    {
        return None;
    }

    let text = if managed_context_is_active_followup_resume(&active_followup.text) {
        active_followup.text.trim().to_string()
    } else {
        managed_context_active_followup_resume_text(turn_stop_status)
    };

    let followup = FollowUpMessage::with_attachments(text, active_followup.attachments.clone())
        .after_managed_context_density_handoff();
    Some(followup)
}

pub(crate) fn managed_context_sanitize_queued_followup_replay(
    mut followup: FollowUpMessage,
) -> FollowUpMessage {
    let canonical = managed_context_canonical_followup_replay_text(&followup.text);
    followup.text = managed_context_followup_replay_text(&canonical);
    followup
}

pub(crate) fn managed_context_rewind_continuation(
    pending_replays: &mut std::collections::VecDeque<FollowUpMessage>,
    active_followup: &FollowUpMessage,
    automatic_resume: Option<FollowUpMessage>,
    turn_stop_status: &ManagedContextRewindTurnStopStatus,
) -> Option<FollowUpMessage> {
    pending_replays
        .pop_front()
        .map(managed_context_sanitize_queued_followup_replay)
        .or_else(|| managed_context_followup_replay_after_rewind(active_followup, turn_stop_status))
        .or(automatic_resume)
}

pub(crate) fn managed_context_recovery_without_rewind_blocks_held_replay(
    managed_context_recovery_kickstart: bool,
    pending_replays: &std::collections::VecDeque<FollowUpMessage>,
) -> bool {
    managed_context_recovery_kickstart && !pending_replays.is_empty()
}
