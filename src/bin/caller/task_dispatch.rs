//! Backend task dispatcher.
//!
//! Listens on the EventBus for `AppEvent::ControlCommand` and handles the
//! legacy single-session command set: task/follow-up dispatch plus interrupt,
//! steer, and cancellation fanout. Targeted managed sessions are owned by
//! `SessionSupervisor`; this dispatcher only routes commands for the channels
//! it already owns.
//!
//! This module replaces the routing logic that previously lived in the TUI's
//! `handle_control_command`. The TUI is now display-only — it observes phase
//! changes and renders updates, but no longer owns dispatch authority.
//!
//! Routing policy for a task {text, direct, metadata}:
//!   1. If `direct != true` AND `presence_tx` is available: send text to
//!      `presence_tx`. The presence LLM decides whether to forward as a real
//!      task (via its own `submit_task` tool -> task_tx) or respond in-line.
//!   2. Else if `task_tx` is available: wrap in `TaskEnvelope` and send.
//!      `force_direct` is derived from the `direct` flag (plus legacy
//!      `orchestrate == Some(false)` for StartTask).
//!   3. Else if `follow_up_tx` is available: send a follow-up message. Metadata is
//!      dropped (non-presence mode has no CU-first routing anyway).
//!   4. Else: warn and drop.
//!
//! Presence's own `submit_task` tool keeps direct `task_tx` access for
//! synchronous tool-result semantics — the dispatcher coordinates frontend
//! → backend routing, not presence-internal LLM tool calls.

use std::collections::HashSet;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::event::{AppEvent, ControlMsg, EventBus};
use crate::FollowUpMessage;

/// Senders the dispatcher owns. Clone to populate these from the channels
/// already created in `main.rs` (e.g. for presence task loop / agent loop).
#[derive(Clone)]
pub struct Dispatcher {
    /// Presence user-input channel. When `Some`, non-direct tasks route here
    /// so the presence LLM can mediate.
    pub presence_tx: Option<mpsc::Sender<String>>,
    /// Task envelope channel consumed by `run_with_presence`. When `Some`,
    /// direct tasks go here (full metadata preserved).
    pub task_tx: Option<mpsc::Sender<presence_core::TaskEnvelope>>,
    /// Follow-up channel consumed by `run_direct_mode` /
    /// `run_external_agent_mode` in non-presence mode.
    pub follow_up_tx: Option<mpsc::Sender<FollowUpMessage>>,
    /// Session id owned by the legacy single-session loop. When set, targeted
    /// commands for any other session are left for the session supervisor.
    ///
    /// External backends upgrade their session address mid-flight
    /// (`persist_native_backend_session_id`): frontends may target the session
    /// by either the wrapper/log id or the backend-native id afterwards. The
    /// spawned dispatcher watches `SessionIdentity` events and accepts every
    /// id in the primary session's identity group — an exact-match here used
    /// to silently drop every post-upgrade Steer/Interrupt/StartTask from the
    /// dashboard.
    pub primary_session_id: Option<String>,
}

impl Dispatcher {
    /// Spawn a background task that consumes the bus's lossless intent lane
    /// ([`EventBus::subscribe_intents`]) and routes task dispatch commands.
    /// A primary-session dispatcher drains every intent before its ordered
    /// `SessionEnded` marker, then exits without observing anything after it;
    /// this is the foreground-to-supervisor exactly-once handoff boundary.
    ///
    /// The lane — not the lossy broadcast ring — because a dropped
    /// `StartTask`/`FollowUp`/`Interrupt` is an unrecoverable lost user
    /// action: the dispatcher is the only consumer that acts on it.
    pub fn spawn(self, bus: EventBus) -> JoinHandle<()> {
        let mut intent_rx = bus.subscribe_intents();
        let bus_for_log = bus.clone();
        let mut accepted = self
            .primary_session_id
            .iter()
            .cloned()
            .collect::<HashSet<String>>();

        tokio::spawn(async move {
            while let Some(event) = intent_rx.recv().await {
                match event {
                    AppEvent::ControlCommand(msg) => {
                        self.route(msg, &bus_for_log, &accepted).await;
                    }
                    AppEvent::SessionIdentity {
                        session_id,
                        backend_session_id,
                        ..
                    } if self.primary_session_id.is_some()
                        && (accepted.contains(&session_id)
                            || accepted.contains(&backend_session_id)) =>
                    {
                        accepted.insert(session_id);
                        accepted.insert(backend_session_id);
                    }
                    AppEvent::SessionEnded { session_id, .. }
                        if self.primary_session_id.is_some() && accepted.contains(&session_id) =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
        })
    }

    async fn route(&self, msg: ControlMsg, bus: &EventBus, accepted: &HashSet<String>) {
        if let Some(target_session_id) = control_target_session_id(&msg) {
            if !self.handles_target_session_in(target_session_id, accepted) {
                return;
            }
        }

        match msg {
            ControlMsg::CreateSession { .. } => {
                // New sessions are owned by SessionSupervisor. The legacy
                // single-session dispatcher only routes work into channels it
                // already owns, so accepting this here would collapse a
                // parallel-session request back into the active session.
            }

            ControlMsg::StartTask {
                session_id: _,
                task,
                orchestrate,
                direct,
                reference_frame_ids,
                display_target,
                attachments,
                follow_up_id,
                // The legacy single-session dispatcher routes into an
                // existing loop, so a create-time project root does not
                // apply here.
                project_root: _,
                // The legacy single-session dispatcher deliberately does
                // NOT acknowledge peer delegations: it routes into an
                // existing loop (presence/task/follow-up channels), so
                // there is no fresh dispatch identity to report. A
                // delegating daemon falls back to its fire-and-forget
                // path exactly as against a pre-receipt build — see the
                // compatibility matrix in peer::transport::intendant.
                delegation_id: _,
                // Launch config and the create-time session name are
                // create-time only; this dispatcher routes into an
                // already-running loop whose config and name latched at
                // spawn (same reasoning as project_root).
                session_name: _,
                launch_config: _,
            } => {
                let is_direct = direct.unwrap_or(false) || orchestrate == Some(false);
                let has_metadata = !reference_frame_ids.is_empty()
                    || display_target.is_some()
                    || !attachments.is_empty();

                // If the task has metadata (attachments, frame refs, display
                // target), it MUST go via task_tx to preserve that data. Non-
                // direct is overridden in that case — presence can't carry
                // metadata through its text channel.
                let prefer_task_tx = is_direct || has_metadata;

                if !prefer_task_tx {
                    if let Some(ref tx) = self.presence_tx {
                        if tx.try_send(task.clone()).is_ok() {
                            return;
                        }
                    }
                }

                if let Some(ref tx) = self.task_tx {
                    let envelope = presence_core::TaskEnvelope {
                        task: task.clone(),
                        force_direct: is_direct,
                        context_hints: vec![],
                        reference_frame_ids,
                        display_target,
                        attachment_frame_ids: attachments,
                        steer_id: None,
                    };
                    if tx.try_send(envelope).is_ok() {
                        return;
                    }
                }

                if let Some(ref tx) = self.follow_up_tx {
                    if tx
                        .try_send(
                            FollowUpMessage::text(task.clone())
                                .with_follow_up_id(follow_up_id.clone()),
                        )
                        .is_ok()
                    {
                        return;
                    }
                }

                self.warn_drop(bus, "StartTask", &task);
            }

            ControlMsg::ResumeSession { .. } => {
                // The daemon loop owns session reattachment because it needs
                // to choose the log dir, project root, and backend-native id.
            }

            ControlMsg::FollowUp {
                text,
                direct,
                follow_up_id,
                ..
            } => {
                let is_direct = direct.unwrap_or(false);

                if !is_direct {
                    if let Some(ref tx) = self.presence_tx {
                        if tx.try_send(text.clone()).is_ok() {
                            return;
                        }
                    }
                }

                if let Some(ref tx) = self.task_tx {
                    let envelope = presence_core::TaskEnvelope {
                        task: text.clone(),
                        force_direct: is_direct,
                        context_hints: vec![],
                        reference_frame_ids: vec![],
                        display_target: None,
                        attachment_frame_ids: vec![],
                        steer_id: None,
                    };
                    if tx.try_send(envelope).is_ok() {
                        return;
                    }
                }

                if let Some(ref tx) = self.follow_up_tx {
                    if tx
                        .try_send(
                            FollowUpMessage::text(text.clone())
                                .with_follow_up_id(follow_up_id.clone()),
                        )
                        .is_ok()
                    {
                        return;
                    }
                }

                self.warn_drop(bus, "FollowUp", &text);
            }

            ControlMsg::CancelFollowUp {
                session_id,
                id,
                reason,
            } => {
                bus.send(AppEvent::FollowUpCancelRequested {
                    session_id,
                    id,
                    reason: reason.unwrap_or_else(|| "cleared by user".to_string()),
                });
            }

            ControlMsg::Interrupt {
                session_id,
                expected_turn: _,
            } => {
                // Re-emit as AppEvent::InterruptRequested so agent loops can subscribe
                // and cancel their own work. The dispatcher itself doesn't hold loop
                // handles — loops register interest via the bus.
                bus.send(AppEvent::InterruptRequested { session_id });
            }

            ControlMsg::Steer {
                session_id,
                text,
                id,
                attachments,
            } => {
                if !attachments.is_empty() {
                    let steer_id = id.unwrap_or_default();
                    if let Some(ref tx) = self.task_tx {
                        let envelope = presence_core::TaskEnvelope {
                            task: text.clone(),
                            force_direct: true,
                            context_hints: vec![],
                            reference_frame_ids: vec![],
                            display_target: None,
                            attachment_frame_ids: attachments.clone(),
                            steer_id: if steer_id.is_empty() {
                                None
                            } else {
                                Some(steer_id.clone())
                            },
                        };
                        if tx.try_send(envelope).is_ok() {
                            bus.send(AppEvent::SteerQueued {
                                session_id,
                                id: steer_id,
                                reason: "attachments are queued for the next turn".to_string(),
                            });
                            return;
                        }
                    }
                    // External-agent shape: no task channel, but the
                    // follow-up lane carries attachments (as unresolved
                    // frame ids) and keeps the steer id so cancel and
                    // delivery receipts stay addressable. Dropping the
                    // steer here lost attachment steers on every external
                    // session.
                    if let Some(ref tx) = self.follow_up_tx {
                        let mut follow_up = FollowUpMessage::steer(
                            text.clone(),
                            Default::default(),
                            steer_id.clone(),
                        );
                        follow_up.unresolved_attachment_ids = attachments;
                        follow_up.target_session_id = session_id.clone();
                        if tx.try_send(follow_up).is_ok() {
                            bus.send(AppEvent::SteerQueued {
                                session_id,
                                id: steer_id,
                                reason: "attachments are queued for the next turn".to_string(),
                            });
                            return;
                        }
                    }
                    self.warn_drop(bus, "Steer", &text);
                    return;
                }
                // Re-emit as AppEvent::SteerRequested so agent loops can
                // subscribe and either inject the text into the active turn
                // (native mid-turn steering) or queue it onto
                // `context_injection` for the next turn. `id` defaults to
                // "" so downstream consumers never have to handle an Option.
                bus.send(AppEvent::SteerRequested {
                    session_id,
                    text,
                    id: id.unwrap_or_default(),
                });
            }

            ControlMsg::CancelSteer {
                session_id,
                id,
                reason,
            } => {
                bus.send(AppEvent::SteerCancelRequested {
                    session_id,
                    id,
                    reason: reason.unwrap_or_else(|| "cleared by user".to_string()),
                });
            }

            ControlMsg::StopSession { session_id } if self.primary_session_id.is_some() => {
                // The foreground/headless startup session is not registered
                // in SessionSupervisor. Its dispatcher owns the primary
                // identity group, so route Stop directly to the running loop;
                // otherwise the supervisor truthfully reports "not managed"
                // while the foreground backend keeps running forever.
                bus.send(AppEvent::SessionStopRequested {
                    session_id: Some(session_id),
                    reason: "stopped by user".to_string(),
                });
            }

            _ => {
                // Not a task-dispatch command — ignore.
            }
        }
    }

    fn warn_drop(&self, bus: &EventBus, kind: &str, preview: &str) {
        let trunc: String = preview.chars().take(80).collect();
        bus.send(AppEvent::LogEntry {
            session_id: None,
            level: "warn".to_string(),
            source: "system".to_string(),
            content: format!("{} dropped (no dispatch target available): {}", kind, trunc),
            turn: None,
        });
    }

    fn handles_target_session_in(&self, session_id: &str, accepted: &HashSet<String>) -> bool {
        if self.primary_session_id.is_none() {
            return true;
        }
        accepted.contains(session_id)
    }
}

fn control_target_session_id(msg: &ControlMsg) -> Option<&str> {
    match msg {
        ControlMsg::Status { session_id }
        | ControlMsg::Approve { session_id, .. }
        | ControlMsg::Deny { session_id, .. }
        | ControlMsg::Skip { session_id, .. }
        | ControlMsg::ApproveAll { session_id, .. }
        | ControlMsg::AnswerQuestion { session_id, .. }
        | ControlMsg::HoldQuestion { session_id, .. }
        | ControlMsg::Interrupt { session_id, .. }
        | ControlMsg::Steer { session_id, .. }
        | ControlMsg::CancelSteer { session_id, .. }
        | ControlMsg::StartTask { session_id, .. }
        | ControlMsg::FollowUp { session_id, .. }
        | ControlMsg::CancelFollowUp { session_id, .. } => session_id.as_deref(),
        ControlMsg::ConfigureSessionAgent { session_id, .. } => Some(session_id.as_str()),
        ControlMsg::StopSession { session_id } => Some(session_id.as_str()),
        ControlMsg::ResumeSession { .. } | ControlMsg::RestartSession { .. } => None,
        _ => None,
    }
}
