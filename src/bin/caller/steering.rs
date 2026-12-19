//! External-agent steering: resolving steer targets (primary vs side
//! threads), the pending/queued runtime-steer bookkeeping, and draining
//! queued steers into follow-up messages.

use crate::error::CallerError;
use crate::event::{self, AppEvent, EventBus};
use crate::{event_targets_session_or_alias, slog, DrainConfig};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExternalSteerTargetKind {
    Primary,
    Side,
}

pub(crate) fn resolve_external_steer_target_session(
    target: &Option<String>,
    session_id: &Option<String>,
    alias_session_id: &Option<String>,
    side_threads: Option<&HashMap<String, String>>,
) -> Option<(Option<String>, ExternalSteerTargetKind)> {
    match target.as_deref() {
        Some(target) if side_threads.is_some_and(|threads| threads.contains_key(target)) => {
            Some((Some(target.to_string()), ExternalSteerTargetKind::Side))
        }
        Some(_) if event_targets_session_or_alias(target, session_id, alias_session_id) => {
            Some((session_id.clone(), ExternalSteerTargetKind::Primary))
        }
        Some(_) => None,
        None => Some((session_id.clone(), ExternalSteerTargetKind::Primary)),
    }
}

pub(crate) fn external_steer_queue_reason(agent_name: &str, err: &CallerError) -> String {
    let unsupported = match err {
        CallerError::ExternalAgent(message) => {
            message.contains("mid-turn steering not supported")
                || message.contains("steering not supported")
        }
        _ => false,
    };
    if unsupported {
        // The expected path for backends without mid-turn injection
        // (Claude Code) — say what happens next, not why it "failed".
        format!("{agent_name} applies messages between turns — delivers when this turn ends")
    } else {
        format!("{agent_name} native mid-turn steering failed ({err}); queued as follow-up")
    }
}

pub(crate) fn external_steer_error_is_no_active_turn(err: &CallerError) -> bool {
    match err {
        CallerError::ExternalAgent(message) => message.contains("no active turn"),
        _ => false,
    }
}

pub(crate) fn external_steer_targets_idle_side_thread(
    target_kind: ExternalSteerTargetKind,
    target_session_id: Option<&str>,
    active_side_turns: &HashSet<String>,
) -> bool {
    target_kind == ExternalSteerTargetKind::Side
        && target_session_id.is_some_and(|id| !active_side_turns.contains(id))
}

pub(crate) struct PendingRuntimeSteer {
    pub(crate) session_id: Option<String>,
    pub(crate) id: String,
    pub(crate) text: String,
}

pub(crate) fn steer_id_has_been_handled(
    handled_steer_ids: &std::collections::HashSet<String>,
    id: &str,
) -> bool {
    !id.trim().is_empty() && handled_steer_ids.contains(id)
}

pub(crate) fn mark_steer_id_handled(
    handled_steer_ids: &mut std::collections::HashSet<String>,
    id: &str,
) {
    if !id.trim().is_empty() {
        handled_steer_ids.insert(id.to_string());
    }
}

pub(crate) fn pending_runtime_steer_targets_session(
    pending: &PendingRuntimeSteer,
    session_id: &Option<String>,
) -> bool {
    pending.session_id.as_deref() == session_id.as_deref()
}

pub(crate) fn queued_steer_targets_session(
    injection: &event::ContextInjection,
    session_id: Option<&str>,
    alias_session_id: Option<&str>,
) -> bool {
    if injection.steer_id.is_none() {
        return false;
    }
    let Some(target) = injection
        .target_session_id
        .as_deref()
        .map(str::trim)
        .filter(|target| !target.is_empty())
    else {
        return true;
    };
    session_id == Some(target) || alias_session_id == Some(target)
}

/// A system injection explicitly TARGETED at this external session —
/// today only the coordination radar's §2.8 between-turns ALERT
/// fallback pushes these. Only explicitly targeted entries qualify:
/// untargeted system injections (display take/release, presence
/// annotations) belong to the native drain path and stay queued. These
/// entries merge verbatim (their text carries its own `[System] …`
/// provenance marker) and never trigger empty flush turns
/// ([`has_queued_steers_for_session`] deliberately ignores them — an
/// advisory radar line waits for the next real turn).
pub(crate) fn queued_system_injection_targets_session(
    injection: &event::ContextInjection,
    session_id: Option<&str>,
    alias_session_id: Option<&str>,
) -> bool {
    if injection.steer_id.is_some() || injection.source != event::InjectionSource::System {
        return false;
    }
    injection
        .target_session_id
        .as_deref()
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .is_some_and(|target| session_id == Some(target) || alias_session_id == Some(target))
}

pub(crate) fn has_queued_steers_for_session(
    context_injection: &event::ContextInjectionQueue,
    session_id: Option<&str>,
    alias_session_id: Option<&str>,
) -> bool {
    context_injection
        .lock()
        .map(|queue| {
            queue.iter().any(|injection| {
                queued_steer_targets_session(injection, session_id, alias_session_id)
            })
        })
        .unwrap_or(false)
}

pub(crate) fn queued_steer_matches_cancel(
    injection: &event::ContextInjection,
    session_id: Option<&str>,
    alias_session_id: Option<&str>,
    steer_id: Option<&str>,
) -> bool {
    if !queued_steer_targets_session(injection, session_id, alias_session_id) {
        return false;
    }
    match steer_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(steer_id) => injection.steer_id.as_deref() == Some(steer_id),
        None => true,
    }
}

pub(crate) fn cancel_queued_steers_for_session(
    context_injection: &event::ContextInjectionQueue,
    bus: &EventBus,
    session_id: Option<&str>,
    alias_session_id: Option<&str>,
    steer_id: Option<&str>,
    reason: &str,
) -> usize {
    let mut cancelled = 0usize;
    if let Ok(mut q) = context_injection.lock() {
        let mut kept = Vec::with_capacity(q.len());
        for inj in q.drain(..) {
            if queued_steer_matches_cancel(&inj, session_id, alias_session_id, steer_id) {
                cancelled += 1;
                bus.send(AppEvent::SteerCancelled {
                    session_id: inj
                        .target_session_id
                        .as_deref()
                        .map(str::to_string)
                        .or_else(|| session_id.map(str::to_string)),
                    id: inj.steer_id.clone().unwrap_or_default(),
                    reason: reason.to_string(),
                });
            } else {
                kept.push(inj);
            }
        }
        *q = kept;
    }
    cancelled
}

pub(crate) fn flush_pending_runtime_steers_for_session(
    bus: &EventBus,
    pending_runtime_steers: &mut std::collections::VecDeque<PendingRuntimeSteer>,
    session_id: &Option<String>,
) -> usize {
    let mut delivered = 0usize;
    let mut retained = std::collections::VecDeque::with_capacity(pending_runtime_steers.len());
    while let Some(pending) = pending_runtime_steers.pop_front() {
        if pending_runtime_steer_targets_session(&pending, session_id) {
            delivered += 1;
            bus.send(AppEvent::SteerDelivered {
                session_id: pending.session_id,
                id: pending.id,
                mid_turn: true,
            });
        } else {
            retained.push_back(pending);
        }
    }
    *pending_runtime_steers = retained;
    delivered
}

pub(crate) fn cancel_pending_runtime_steers_for_session(
    bus: &EventBus,
    pending_runtime_steers: &mut std::collections::VecDeque<PendingRuntimeSteer>,
    session_id: Option<&str>,
    alias_session_id: Option<&str>,
    steer_id: Option<&str>,
    reason: &str,
) -> usize {
    let mut cancelled = 0usize;
    let mut retained = std::collections::VecDeque::with_capacity(pending_runtime_steers.len());
    while let Some(pending) = pending_runtime_steers.pop_front() {
        let target_matches = match session_id {
            Some(session_id) => {
                pending.session_id.as_deref() == Some(session_id)
                    || pending.session_id.as_deref() == alias_session_id
            }
            None => true,
        };
        let id_matches = match steer_id.map(str::trim).filter(|id| !id.is_empty()) {
            Some(steer_id) => pending.id == steer_id,
            None => true,
        };
        if target_matches && id_matches {
            cancelled += 1;
            bus.send(AppEvent::SteerCancelled {
                session_id: pending.session_id,
                id: pending.id,
                reason: reason.to_string(),
            });
        } else {
            retained.push_back(pending);
        }
    }
    *pending_runtime_steers = retained;
    cancelled
}

/// Reason attached to `SteerCancelFailed` when a cancel matched nothing in
/// an external-agent lane: the steer already delivered, drained into a
/// follow-up at a turn boundary, or was handed to the runtime.
pub(crate) const STEER_CANCEL_UNMATCHED_EXTERNAL_REASON: &str =
    "nothing pending to clear — the message already delivered or converted to a follow-up";

/// Native-loop variant: the only steer queue is `context_injection`, drained
/// at the top of every turn, so an unmatched cancel means the text already
/// entered the conversation at a model checkpoint.
pub(crate) const STEER_CANCEL_UNMATCHED_NATIVE_REASON: &str =
    "nothing pending to clear — the message already delivered at a model checkpoint";

/// A cancel that removed nothing must NOT fabricate `SteerCancelled` — the
/// steer text reached or will reach the model, and reporting a successful
/// clear here is how the dashboard lied about it (the pre-#293 handlers).
/// Emits the terminal `SteerCancelFailed` row instead, so the pending UI
/// retires without claiming a clear that did not happen. Blank ids are
/// skipped: a blanket "clear everything" that found nothing has no row to
/// retire.
pub(crate) fn emit_steer_cancel_failed_for_unmatched(
    bus: &EventBus,
    session_id: Option<String>,
    id: Option<String>,
    reason: &str,
) {
    let Some(id) = id.filter(|id| !id.trim().is_empty()) else {
        return;
    };
    bus.send(AppEvent::SteerCancelFailed {
        session_id,
        id,
        reason: reason.to_string(),
    });
}

/// Queue an idle-lane steer for an external session, preserving the
/// RESOLVED target so a side-thread steer never flushes into the parent
/// conversation. Primary-targeted steers ride the caller's synthesized
/// empty-turn flush and deliver immediately; side-targeted steers wait in
/// `context_injection` for the side conversation's next turn
/// (`start_external_side_followup_turn` / the mid-turn side drain both
/// merge queued entries for their own session id) — the emitted
/// `SteerQueued` reason says which, so the dashboard never promises an
/// immediate send that the side lane cannot perform.
pub(crate) fn queue_idle_external_steer(
    context_injection: &event::ContextInjectionQueue,
    bus: &EventBus,
    target_session_id: Option<String>,
    target_kind: ExternalSteerTargetKind,
    text: String,
    id: String,
) {
    if let Ok(mut queue) = context_injection.lock() {
        queue.push(event::ContextInjection::text_with_steer_id_for_target(
            text,
            id.clone(),
            target_session_id.clone(),
        ));
    }
    let reason = match target_kind {
        ExternalSteerTargetKind::Primary => {
            "session is idle — sending as its own message now".to_string()
        }
        ExternalSteerTargetKind::Side => {
            "side conversation is idle — queued for its next turn".to_string()
        }
    };
    bus.send(AppEvent::SteerQueued {
        session_id: target_session_id,
        id,
        reason,
    });
}

pub(crate) fn flush_pending_runtime_steers_for_model_checkpoint(
    bus: &EventBus,
    pending_runtime_steers: &mut std::collections::VecDeque<PendingRuntimeSteer>,
    session_id: &Option<String>,
) -> usize {
    flush_pending_runtime_steers_for_session(bus, pending_runtime_steers, session_id)
}

pub(crate) fn mark_pending_runtime_steers_delivered_at_model_checkpoint(
    config: &DrainConfig<'_>,
    pending_runtime_steers: &mut std::collections::VecDeque<PendingRuntimeSteer>,
    agent_name: &str,
) {
    // Codex records turn/steer input in its conversation log, but does not
    // reliably echo it back through the app-server stream as a userMessage.
    // Once the model produces new output, the runtime checkpoint happened and
    // the accepted steer should no longer stay pinned in the dashboard queue.
    let delivered = flush_pending_runtime_steers_for_model_checkpoint(
        config.bus,
        pending_runtime_steers,
        &config.session_id,
    );
    if delivered > 0 {
        slog(config.session_log, |l| {
            l.info(&format!(
                "Marked {} accepted {} steer(s) delivered at model checkpoint",
                delivered, agent_name
            ))
        });
    }
}

/// Drain queued steer items from `context_injection` and merge them into a
/// follow-up user message bound for an external agent.
///
/// Two entry classes drain here:
/// - items whose `steer_id` is `Some(_)` — the entries the steer fallback
///   path pushed. Each emits `AppEvent::SteerDelivered { mid_turn: false }`
///   so the dashboard can retire its pending-steer UI row, and merges
///   prefixed with `[User]`;
/// - system items explicitly TARGETED at this session
///   ([`queued_system_injection_targets_session`] — today the coordination
///   radar's §2.8 between-turns ALERT fallback). These merge VERBATIM
///   (their text carries its own `[System] …` provenance marker) and emit
///   no steer lifecycle events — a supervisor-originated radar line is not
///   a user steer.
///
/// Untargeted non-steer entries (display takeover, presence annotations)
/// are left in place for the native drain-between-turns path used by the
/// internal agent loop.
///
/// The returned string interleaves the drained lines above the caller's
/// `followup` text — the result is sent as a single external agent
/// message so the agent sees both in the same turn's input.
///
/// When `followup` is empty and queued text exists, the queued text
/// becomes the whole follow-up. When both are empty, the return is
/// `None`, meaning "nothing to send".
pub(crate) fn drain_steer_queue_as_followup(
    context_injection: &event::ContextInjectionQueue,
    followup: &str,
    bus: &EventBus,
    session_id: Option<&str>,
    alias_session_id: Option<&str>,
) -> Option<String> {
    let mut prefix_lines: Vec<String> = Vec::new();
    if let Ok(mut q) = context_injection.lock() {
        // Partition: keep foreign/untargeted entries, pull out this
        // session's steers and targeted system injections.
        let mut kept = Vec::with_capacity(q.len());
        for inj in q.drain(..) {
            if queued_steer_targets_session(&inj, session_id, alias_session_id) {
                prefix_lines.push(format!("[User] {}", inj.text));
                let id = inj.steer_id.clone().unwrap_or_default();
                bus.send(AppEvent::SteerDelivered {
                    session_id: inj
                        .target_session_id
                        .as_deref()
                        .map(str::to_string)
                        .or_else(|| session_id.map(str::to_string)),
                    id,
                    mid_turn: false,
                });
            } else if queued_system_injection_targets_session(&inj, session_id, alias_session_id) {
                prefix_lines.push(inj.text.clone());
            } else {
                kept.push(inj);
            }
        }
        *q = kept;
    }
    if prefix_lines.is_empty() && followup.is_empty() {
        return None;
    }
    if prefix_lines.is_empty() {
        Some(followup.to_string())
    } else if followup.is_empty() {
        Some(prefix_lines.join("\n"))
    } else {
        Some(format!("{}\n{}", prefix_lines.join("\n"), followup))
    }
}
