//! Follow-up routing for managed sessions: follow-up and edit delivery
//! (including queue-until-attach), interrupt/stop/restart, steer with the
//! text-steer fallback, approval resolution, and the codex slash-command
//! parser.

use super::*;

impl SessionSupervisor {
    pub(crate) async fn route_follow_up(
        &self,
        session_id: Option<String>,
        text: String,
        _direct: Option<bool>,
        attachments: Vec<String>,
        follow_up_id: Option<String>,
    ) {
        let (target_id, entry) = {
            let mut state = self.state.lock().await;
            let requested_id = session_id.or_else(|| state.active_session_id.clone());
            let Some(requested_id) = requested_id else {
                drop(state);
                self.warn("FollowUp dropped: no active managed session");
                return;
            };
            let target_id = state
                .resolve_session_id(&requested_id)
                .unwrap_or_else(|| requested_id.clone());
            // A fresh prompt aimed at this session supersedes any earlier
            // user halt (route_interrupt documents the mark): the newest
            // intent wins, so this text's own auto-attach escalation may
            // relaunch the session even after an older stop.
            state.clear_unmanaged_user_halts([requested_id.as_str(), target_id.as_str()]);
            let entry = state.sessions.get(&target_id).map(|s| {
                let relation = state.related_sessions.get(&requested_id).cloned();
                (
                    s.session_id.clone(),
                    s.source.clone(),
                    s.project_root.clone(),
                    s.session_dir.clone(),
                    s.follow_up_tx.clone(),
                    requested_id.clone(),
                    relation,
                )
            });
            (target_id, entry)
        };
        let (target_id, entry) = if entry.is_none() {
            if let Some(live_id) = self.resolve_persisted_external_managed_id(&target_id).await {
                let state = self.state.lock().await;
                let target_id = state
                    .resolve_session_id(&live_id)
                    .unwrap_or_else(|| live_id.clone());
                let entry = state.sessions.get(&target_id).map(|s| {
                    let relation = state.related_sessions.get(&target_id).cloned();
                    (
                        s.session_id.clone(),
                        s.source.clone(),
                        s.project_root.clone(),
                        s.session_dir.clone(),
                        s.follow_up_tx.clone(),
                        target_id.clone(),
                        relation,
                    )
                });
                (target_id, entry)
            } else {
                (target_id, entry)
            }
        } else {
            (target_id, entry)
        };

        match entry {
            Some((managed_id, source, project_root, session_dir, tx, requested_id, relation)) => {
                if let Some(parsed) = parse_codex_slash_command(&text) {
                    match parsed {
                        Ok(command) => {
                            // Dispatch for every source — the attached loop
                            // (or the unattached-session responder) reports
                            // per-backend support honestly, so /goal works
                            // wherever a goal engine answers.
                            let blocked_codex_subagent = source == "codex"
                                && relation
                                    .as_ref()
                                    .is_some_and(|rel| rel.relationship == "subagent");
                            let kimi_child = kimi_related_child_thread_action(
                                &source,
                                relation.as_ref(),
                                &requested_id,
                                &managed_id,
                            );
                            let blocked_kimi_child = kimi_child
                                && !relation.as_ref().is_some_and(|relation| {
                                    kimi_child_thread_action_allowed(
                                        &command.op,
                                        &relation.relationship,
                                    )
                                });
                            if blocked_codex_subagent || blocked_kimi_child {
                                let backend = external_agent::AgentBackend::from_str_loose(&source)
                                    .map(|backend| backend.to_string())
                                    .unwrap_or_else(|| source.clone());
                                let relationship = relation
                                    .as_ref()
                                    .map(|rel| rel.relationship.as_str())
                                    .unwrap_or("related");
                                self.warn(&format!(
                                    "Slash command /{} is not supported for {} {} session {}; use the parent session instead",
                                    command.op,
                                    backend,
                                    relationship,
                                    short_session(&requested_id)
                                ));
                                return;
                            }
                            if !attachments.is_empty() {
                                self.warn(&format!(
                                    "Slash command /{} for {} session {} ignored {} attachment(s)",
                                    command.op,
                                    source,
                                    short_session(&managed_id),
                                    attachments.len()
                                ));
                            }
                            let params = if kimi_child {
                                thread_action_params_with_thread_id(
                                    &command.op,
                                    command.params,
                                    Some(&requested_id),
                                )
                            } else {
                                command.params
                            };
                            self.config.bus.send(AppEvent::ControlCommand(
                                event::ControlMsg::CodexThreadAction {
                                    session_id: Some(managed_id),
                                    op: command.op,
                                    params,
                                    origin: None,
                                },
                            ));
                        }
                        Err(message) => self.warn(&message),
                    }
                    return;
                }

                let resolved_attachments = self
                    .resolve_session_attachments(&attachments, &session_dir, &project_root)
                    .await;
                if resolved_attachments.len() < attachments.len() {
                    self.warn(&format!(
                        "Only resolved {} of {} requested attachment(s) for {} session {}",
                        resolved_attachments.len(),
                        attachments.len(),
                        source,
                        short_session(&managed_id)
                    ));
                }
                if relation
                    .as_ref()
                    .is_some_and(|rel| rel.relationship == "side")
                    && source == "codex"
                {
                    if tx.is_closed() {
                        emit_follow_up_status(
                            &self.config.bus,
                            Some(requested_id.clone()),
                            &follow_up_id,
                            None,
                            "failed",
                            Some("target session is not accepting input"),
                        );
                        self.warn(&format!(
                            "FollowUp dropped: {} side session {} in {} is not accepting input",
                            source,
                            short_session(&requested_id),
                            project_root.display()
                        ));
                    } else {
                        self.config.bus.send(AppEvent::ExternalFollowUpRequested {
                            session_id: requested_id.clone(),
                            text: text.clone(),
                            attachments: resolved_attachments,
                            follow_up_id: follow_up_id.clone(),
                        });
                        emit_follow_up_status(
                            &self.config.bus,
                            Some(requested_id),
                            &follow_up_id,
                            Some(&text),
                            "queued",
                            Some("queued for side conversation"),
                        );
                    }
                    return;
                }
                let msg = FollowUpMessage::with_attachments(text.clone(), resolved_attachments)
                    .for_target(Some(requested_id.clone()))
                    .with_follow_up_id(follow_up_id.clone());
                if tx.send(msg).await.is_err() {
                    emit_follow_up_status(
                        &self.config.bus,
                        Some(requested_id.clone()),
                        &follow_up_id,
                        None,
                        "failed",
                        Some("target session is not accepting input"),
                    );
                    let message = format!(
                        "FollowUp dropped: {} session {} in {} is not accepting input",
                        source,
                        short_session(&managed_id),
                        project_root.display()
                    );
                    eprintln!("[supervisor] {}", message);
                    self.warn(&message);
                } else {
                    // Queued and delivered are recorded on both sides of the
                    // channel: this daemon-log line pairs with the session
                    // log's "Follow-up … delivered" — a queued without a
                    // delivered means the session loop stopped draining its
                    // queue. (eprintln reaches the daemon log via the fd tee;
                    // bus log entries are dashboard-only.)
                    eprintln!(
                        "[supervisor] FollowUp {} queued for {} session {}",
                        follow_up_id.as_deref().unwrap_or("(no id)"),
                        source,
                        short_session(&managed_id),
                    );
                    emit_follow_up_status(
                        &self.config.bus,
                        Some(requested_id),
                        &follow_up_id,
                        Some(&text),
                        "queued",
                        Some("queued for next turn"),
                    );
                }
            }
            None => {
                emit_follow_up_status(
                    &self.config.bus,
                    Some(target_id.clone()),
                    &follow_up_id,
                    Some(&text),
                    "failed",
                    Some("target session is not managed by this daemon"),
                );
                let message = format!(
                    "FollowUp dropped: session {} is not managed by this daemon",
                    short_session(&target_id)
                );
                eprintln!("[supervisor] {}", message);
                self.warn(&message);
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
    pub(crate) async fn route_edit_user_message(
        &self,
        session_id: Option<String>,
        source: Option<String>,
        resume_id: Option<String>,
        project_root: Option<String>,
        direct: Option<bool>,
        user_turn_index: u32,
        user_turn_revision: Option<u32>,
        original_text: Option<String>,
        text: String,
        attachments: Vec<String>,
    ) {
        let requested_id = {
            let state = self.state.lock().await;
            let requested_id = session_id.or_else(|| state.active_session_id.clone());
            let Some(requested_id) = requested_id else {
                drop(state);
                self.warn("Edit dropped: no active managed session");
                self.emit_edit_user_message_status(
                    None,
                    user_turn_index,
                    "failed",
                    "no active managed session",
                );
                return;
            };
            requested_id
        };

        self.emit_edit_user_message_status(
            Some(requested_id.clone()),
            user_turn_index,
            "requested",
            format!("edit requested for user turn {}", user_turn_index),
        );

        let request = EditUserMessageRequest {
            requested_id: requested_id.clone(),
            user_turn_index,
            user_turn_revision,
            original_text,
            text,
            attachments,
        };

        let (target_id, entry, relation) = self.lookup_edit_route_target(&requested_id).await;
        if entry.is_none() {
            if let Some(attach) =
                edit_attach_request(source.clone(), resume_id, project_root, direct)
            {
                let lookup_id = attach
                    .resume_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
                    .unwrap_or(&requested_id)
                    .to_string();
                self.emit_edit_user_message_status(
                    Some(requested_id.clone()),
                    user_turn_index,
                    "attaching",
                    format!(
                        "attaching {} session {} before editing user turn {}",
                        attach.source,
                        short_session(&lookup_id),
                        user_turn_index
                    ),
                );
                self.queue_edit_user_message_after_attach(lookup_id.clone(), request);
                // The attach spawn is a slow launch body: dispatch it as
                // the equivalent ResumeSession intent (which the intake
                // dispatcher queues on the session's executor lane)
                // instead of awaiting it here — this arm runs inline on
                // the control intake for the common routed case, and the
                // attach must not stall every other session's commands.
                // The queued edit above delivers via its own bus waiter
                // once the attach registers, exactly as before.
                self.dispatch_control_msg(event::ControlMsg::ResumeSession {
                    source: attach.source,
                    session_id: requested_id.clone(),
                    resume_id: Some(lookup_id.clone()),
                    project_root: attach.project_root,
                    task: None,
                    direct: Some(attach.direct.unwrap_or(true)),
                    attachments: Vec::new(),
                    fork: false,
                    relationship_kind: None,
                    auto_attach: false,
                    agent_command: None,
                    codex_sandbox: None,
                    codex_approval_policy: None,
                    codex_managed_context: None,
                    codex_context_archive: None,
                })
                .await;
                return;
            }
            // A detached claude-code session needs no attach round-trip:
            // with no process on the transcript, the ladder's surgery
            // rung edits the store directly and resumes the same id.
            let claude_detached = source.as_deref() == Some("claude-code") || {
                let home = self.logs_home();
                persisted_external_identity_for_session_in_home(&home, &requested_id)
                    .is_some_and(|(persisted_source, _)| persisted_source == "claude-code")
            };
            if claude_detached {
                self.claude_edit_in_place_ladder(request, None).await;
                return;
            }
        }

        let Some(target) = entry else {
            self.warn(&format!(
                "Edit dropped: session {} is not managed by this daemon",
                short_session(&target_id)
            ));
            self.emit_edit_user_message_status(
                Some(requested_id),
                user_turn_index,
                "failed",
                "target session is not managed by this daemon",
            );
            return;
        };
        self.deliver_edit_user_message(request, target, relation)
            .await;
    }

    pub(crate) fn emit_edit_user_message_status(
        &self,
        session_id: Option<String>,
        user_turn_index: u32,
        status: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.config.bus.send(AppEvent::UserMessageEditStatus {
            session_id,
            user_turn_index,
            status: status.into(),
            message: message.into(),
        });
    }

    pub(crate) fn queue_edit_user_message_after_attach(
        &self,
        lookup_id: String,
        request: EditUserMessageRequest,
    ) {
        self.config.bus.send(AppEvent::LogEntry {
            session_id: Some(request.requested_id.clone()),
            level: "info".to_string(),
            source: "session-supervisor".to_string(),
            content: format!(
                "Edit waiting for session {} to become routable before user turn {}",
                short_session(&lookup_id),
                request.user_turn_index
            ),
            turn: None,
        });
        let supervisor = self.clone();
        let mut attach_rx = self.config.bus.subscribe();
        tokio::spawn(async move {
            let (target_id, entry, relation) = supervisor
                .wait_for_edit_route_target_after_attach(
                    &lookup_id,
                    Some(&request.requested_id),
                    &mut attach_rx,
                )
                .await;
            let Some(target) = entry else {
                supervisor.warn(&format!(
                    "Edit dropped: session {} was not routable after attach",
                    short_session(&target_id)
                ));
                supervisor.emit_edit_user_message_status(
                    Some(request.requested_id),
                    request.user_turn_index,
                    "failed",
                    "session was not routable after attach",
                );
                return;
            };
            supervisor
                .deliver_edit_user_message(request, target, relation)
                .await;
        });
    }

    pub(crate) async fn wait_for_edit_route_target_after_attach(
        &self,
        primary_id: &str,
        fallback_id: Option<&str>,
        attach_rx: &mut tokio::sync::broadcast::Receiver<AppEvent>,
    ) -> (String, Option<EditRouteTarget>, Option<RelatedSession>) {
        let started_at = std::time::Instant::now();
        loop {
            let primary = self.lookup_edit_route_target(primary_id).await;
            if primary.1.is_some() {
                return primary;
            }

            if let Some(fallback_id) = fallback_id.filter(|id| *id != primary_id) {
                let fallback = self.lookup_edit_route_target(fallback_id).await;
                if fallback.1.is_some() {
                    return fallback;
                }
            }

            if started_at.elapsed() >= EDIT_ATTACH_ROUTE_TIMEOUT {
                return if let Some(fallback_id) = fallback_id.filter(|id| *id != primary_id) {
                    let fallback = self.lookup_edit_route_target(fallback_id).await;
                    if fallback.1.is_some() {
                        fallback
                    } else {
                        primary
                    }
                } else {
                    primary
                };
            }

            tokio::select! {
                event = attach_rx.recv() => {
                    match event {
                        Ok(event) if edit_attach_event_matches(&event, primary_id, fallback_id) => {}
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                    }
                }
                _ = tokio::time::sleep(EDIT_ATTACH_ROUTE_POLL_INTERVAL) => {}
            }
        }
    }

    pub(crate) async fn deliver_edit_user_message(
        &self,
        request: EditUserMessageRequest,
        target: EditRouteTarget,
        relation: Option<RelatedSession>,
    ) {
        let Some(backend) = external_agent::AgentBackend::from_str_loose(&target.source) else {
            self.warn(&format!(
                "Edit dropped: unknown external-agent source {} for session {}",
                target.source,
                short_session(&target.managed_id)
            ));
            self.emit_edit_user_message_status(
                Some(request.requested_id),
                request.user_turn_index,
                "failed",
                format!("unknown external-agent source {}", target.source),
            );
            return;
        };
        if backend == external_agent::AgentBackend::ClaudeCode {
            // Claude Code edits rewind the SAME backend session in place
            // (wire rewind → transcript surgery → fork as the labeled
            // last resort) — the ladder owns rung selection and every
            // fallback (`claude_edit.rs`).
            self.claude_edit_in_place_ladder(request, Some(target))
                .await;
            return;
        }
        if !backend.supports_user_message_rewind() {
            self.warn(&format!(
                "Edit dropped: {} session {} does not support user-message rewind yet",
                backend,
                short_session(&target.managed_id)
            ));
            self.emit_edit_user_message_status(
                Some(request.requested_id),
                request.user_turn_index,
                "failed",
                format!("{} does not support user-message rewind yet", backend),
            );
            return;
        }
        if request.user_turn_index == 0 {
            self.warn(&format!(
                "Edit dropped: invalid user turn index 0 for {} session {}",
                backend,
                short_session(&target.managed_id)
            ));
            self.emit_edit_user_message_status(
                Some(request.requested_id),
                request.user_turn_index,
                "failed",
                "invalid user turn index 0",
            );
            return;
        }
        let Some(user_turn_revision) = request.user_turn_revision else {
            self.warn(&format!(
                "Edit dropped: missing active-message revision for {} session {} user turn {}",
                backend,
                short_session(&target.managed_id),
                request.user_turn_index
            ));
            self.emit_edit_user_message_status(
                Some(request.requested_id),
                request.user_turn_index,
                "failed",
                "missing active-message revision",
            );
            return;
        };

        let resolved_attachments = self
            .resolve_session_attachments(
                &request.attachments,
                &target.session_dir,
                &target.project_root,
            )
            .await;
        if resolved_attachments.len() < request.attachments.len() {
            self.warn(&format!(
                "Only resolved {} of {} edit attachment(s) for {} session {}",
                resolved_attachments.len(),
                request.attachments.len(),
                backend,
                short_session(&target.managed_id)
            ));
        }
        let target_session_id = relation
            .as_ref()
            .filter(|rel| matches!(rel.relationship.as_str(), "side" | "subagent"))
            .map(|_| request.requested_id.clone());
        let msg = FollowUpMessage::edit_user_message(
            request.text,
            resolved_attachments,
            request.user_turn_index,
            user_turn_revision,
            request.original_text,
            request.attachments,
        )
        .for_target(target_session_id);
        match target.follow_up_tx.try_send(msg) {
            Ok(()) => {
                self.emit_edit_user_message_status(
                    Some(request.requested_id.clone()),
                    request.user_turn_index,
                    "queued",
                    format!(
                        "edit queued for {} session {} user turn {}",
                        backend,
                        short_session(&target.managed_id),
                        request.user_turn_index
                    ),
                );
                self.config.bus.send(AppEvent::LogEntry {
                    session_id: Some(target.managed_id.clone()),
                    level: "info".to_string(),
                    source: "session-supervisor".to_string(),
                    content: format!(
                        "Edit queued for {} session {} user turn {}",
                        backend,
                        short_session(&target.managed_id),
                        request.user_turn_index
                    ),
                    turn: None,
                });
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                self.warn(&format!(
                    "Edit dropped: {} session {} in {} is not accepting input",
                    backend,
                    short_session(&target.managed_id),
                    target.project_root.display()
                ));
                self.emit_edit_user_message_status(
                    Some(request.requested_id),
                    request.user_turn_index,
                    "failed",
                    format!("{} session is not accepting input", backend),
                );
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                self.warn(&format!(
                    "Edit dropped: {} session {} in {} input queue is full",
                    backend,
                    short_session(&target.managed_id),
                    target.project_root.display()
                ));
                self.emit_edit_user_message_status(
                    Some(request.requested_id),
                    request.user_turn_index,
                    "failed",
                    format!("{} session input queue is full", backend),
                );
            }
        }
    }

    pub(crate) async fn lookup_edit_route_target(
        &self,
        requested_id: &str,
    ) -> (String, Option<EditRouteTarget>, Option<RelatedSession>) {
        let home = self.logs_home();
        self.lookup_edit_route_target_in_home(requested_id, &home)
            .await
    }

    pub(crate) async fn lookup_edit_route_target_in_home(
        &self,
        requested_id: &str,
        home: &Path,
    ) -> (String, Option<EditRouteTarget>, Option<RelatedSession>) {
        let initial = {
            let state = self.state.lock().await;
            lookup_edit_route_target_in_state(&state, requested_id)
        };
        if initial.1.is_some() {
            return initial;
        }

        if let Some(target_id) = self
            .resolve_indexed_external_wrapper_managed_id_in_home(home, requested_id)
            .await
        {
            let state = self.state.lock().await;
            let routed = lookup_edit_route_target_in_state(&state, &target_id);
            if routed.1.is_some() {
                return routed;
            }
        }

        let mut fallback_candidates = vec![requested_id.to_string()];
        if initial.0 != requested_id {
            fallback_candidates.push(initial.0.clone());
        }
        for candidate in fallback_candidates {
            if !may_be_persisted_external_wrapper_id(&candidate) {
                continue;
            }
            if let Some(live_id) = self.resolve_persisted_external_managed_id(&candidate).await {
                let state = self.state.lock().await;
                let routed = lookup_edit_route_target_in_state(&state, &live_id);
                if routed.1.is_some() {
                    return routed;
                }
            }
        }

        initial
    }

    pub(crate) async fn route_interrupt(&self, session_id: Option<String>) {
        let requested_id = session_id.clone();
        let Some(target_id) = self.resolve_target_session_id(session_id).await else {
            self.warn("Interrupt dropped: no active managed session");
            return;
        };
        if let Some(requested_id) = requested_id.as_deref() {
            let state = self.state.lock().await;
            // Related sessions that are managed sessions in their own right
            // (native sub-agents) take interrupts directly; only related
            // backend threads inside a parent's process (Codex subagents)
            // cannot.
            if state
                .related_sessions
                .get(requested_id)
                .is_some_and(|rel| rel.relationship == "subagent")
                && !state.sessions.contains_key(requested_id)
            {
                drop(state);
                self.warn(&format!(
                    "Interrupt dropped: Codex subagent session {} does not support interrupts",
                    short_session(requested_id)
                ));
                return;
            }
        }
        if !self.session_is_managed(&target_id).await {
            // The user said stop for a session nothing is running here.
            // Acknowledge loudly instead of evaporating (verified live
            // 2026-07-15: a silently dropped interrupt left the user's stop
            // doing nothing while a pending dashboard escalation resumed
            // the session with the halted prompt anyway):
            //  - eprintln reaches the daemon log via the fd tee (bus log
            //    entries are dashboard-only) — mirrors the FollowUp drop;
            //  - the halt mark cancels a frontend auto-attach escalation
            //    that arrives after this stop (see `resume_session`);
            //  - `Interrupted` is the ack frontends already render (session
            //    log line + phase reset), honest for a session with no
            //    running turn.
            let message = format!(
                "Interrupt dropped: session {} is not managed by this daemon",
                short_session(&target_id)
            );
            eprintln!("[supervisor] {}", message);
            self.warn(&message);
            {
                let mut state = self.state.lock().await;
                state.mark_unmanaged_user_halts(
                    requested_id
                        .as_deref()
                        .into_iter()
                        .chain([target_id.as_str()]),
                );
            }
            self.config.bus.send(AppEvent::Interrupted {
                session_id: requested_id.or(Some(target_id)),
                reason: "session is not attached to this daemon; nothing is running to interrupt"
                    .to_string(),
            });
            return;
        }
        self.config.bus.send(AppEvent::InterruptRequested {
            session_id: requested_id.or(Some(target_id)),
        });
    }

    /// Session-scoped, user-visible ack for a targeted action that had
    /// nothing to act on. The supervisor's unscoped warns (`session_id:
    /// None`) land in the daemon lane only — invisible next to the window
    /// the user clicked (observed live 2026-07-17: repeated Stop clicks on
    /// an ended session were dropped with zero feedback). Scoped rows
    /// render in that session's window through the ordinary log lane, so a
    /// targeted user action never evaporates silently (`route_interrupt`'s
    /// `Interrupted` ack is the twin of this pattern).
    pub(crate) fn ack_targeted_action_noop(&self, session_id: &str, content: &str) {
        self.config.bus.send(AppEvent::LogEntry {
            session_id: Some(session_id.to_string()),
            level: "warn".to_string(),
            source: "Intendant".to_string(),
            content: content.to_string(),
            turn: None,
        });
    }

    /// Ask a supervised EXTERNAL session's loop to respawn its backend in
    /// place (resume-attach on the same backend id) so the new process
    /// reads the fresh credential store. The loop owns the mechanics:
    /// mid-turn interrupt first, rate-limit-park cancel with the pending
    /// re-send preserved, queued messages flushed after the respawn.
    pub(crate) async fn route_reload_credentials(&self, session_id: String) {
        let requested_id = session_id.clone();
        let Some(target_id) = self.resolve_target_session_id(Some(session_id)).await else {
            self.warn("Reload-credentials dropped: no active managed session");
            return;
        };
        let source = {
            let state = self.state.lock().await;
            state
                .sessions
                .get(&target_id)
                .map(|session| session.source.clone())
        };
        match source.as_deref() {
            None => {
                let message = format!(
                    "Reload-credentials dropped: session {} is not managed by this daemon",
                    short_session(&target_id)
                );
                eprintln!("[supervisor] {}", message);
                self.warn(&message);
                self.ack_targeted_action_noop(
                    &requested_id,
                    "Nothing to reload — this session is not attached to a live backend on this daemon.",
                );
                return;
            }
            Some("intendant") | Some("") => {
                self.warn(&format!(
                    "Reload-credentials dropped: session {} is a native session (nothing to respawn; native provider credentials reload per request)",
                    short_session(&target_id)
                ));
                self.ack_targeted_action_noop(
                    &requested_id,
                    "Nothing to reload — native sessions pick up fresh credentials on their next request.",
                );
                return;
            }
            Some(_) => {}
        }
        // Stamp the daemon-owned lifecycle before emitting: the row shows
        // `requested` from the moment the intent is accepted, and the
        // loop's typed progress events advance it from there
        // (reload_lifecycle_is_daemon_owned_and_served). Latest request
        // wins — a re-request over a terminal state simply restarts the
        // lifecycle; there is deliberately NO dedup here
        // (stale_requests_never_block_a_fresh_ceremony).
        {
            let mut state = self.state.lock().await;
            if let Some(session) = state.sessions.get_mut(&target_id) {
                session.reload = Some(ReloadLifecycle::stamped_now(
                    ReloadLifecycleState::Requested,
                    None,
                ));
            }
        }
        self.config.bus.send(AppEvent::ReloadBackendCredentials {
            session_id: Some(requested_id),
        });
    }

    /// The Vault card's "Reload all": fan the per-session credential
    /// reload out over the supervisor's OWN live registry — the exact set
    /// served as `reload_candidates` — stamping every matching row
    /// `requested` under one lock, atomic with membership (a stale client
    /// list can neither miss a fresh session nor target a dead one), then
    /// emit the per-session event each loop already consumes
    /// (reload_all_rides_the_served_candidate_set). `source` is the
    /// `AgentBackend::as_short_str` vocabulary; native sessions have no
    /// backend process to respawn, so a native/empty source is refused.
    /// Rows already at phase `done` are skipped by name (respawn-after-
    /// close card 01KZ0PRYE7…): their loops are ending or gone, so a
    /// `requested` stamp there is a lifecycle that can never advance and
    /// an event nobody serves — never a respawn of a concluded seat.
    pub(crate) async fn route_reload_credentials_all(&self, source: String) {
        let source = source.trim();
        if source.is_empty() || source == "intendant" {
            self.warn("Reload-all-credentials dropped: not an external backend source");
            return;
        }
        let (mut target_ids, skipped_concluded) = {
            let mut state = self.state.lock().await;
            let mut skipped_concluded = 0usize;
            let ids: Vec<String> = state
                .sessions
                .values()
                .filter(|session| session.source == source)
                .filter(|session| {
                    if session.phase == "done" {
                        skipped_concluded += 1;
                        false
                    } else {
                        true
                    }
                })
                .map(|session| session.session_id.clone())
                .collect();
            for id in &ids {
                if let Some(session) = state.sessions.get_mut(id) {
                    session.reload = Some(ReloadLifecycle::stamped_now(
                        ReloadLifecycleState::Requested,
                        None,
                    ));
                }
            }
            (ids, skipped_concluded)
        };
        if skipped_concluded > 0 {
            self.warn(&format!(
                "Reload-all-credentials: skipped {skipped_concluded} concluded {source} \
                 session(s) — nothing to respawn"
            ));
        }
        if target_ids.is_empty() {
            self.warn(&format!(
                "Reload-all-credentials: no live {source} sessions to reload"
            ));
            return;
        }
        target_ids.sort();
        for session_id in target_ids {
            self.config.bus.send(AppEvent::ReloadBackendCredentials {
                session_id: Some(session_id),
            });
        }
    }

    pub(crate) async fn stop_managed_session(
        &self,
        session_id: Option<String>,
        reason: &str,
    ) -> Option<StoppedManagedSession> {
        let reason = reason.trim();
        let reason = if reason.is_empty() {
            "stopped by user"
        } else {
            reason
        };
        let (removed, target_id) = {
            let mut state = self.state.lock().await;
            let requested_id = session_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .or_else(|| state.active_session_id.clone());
            let Some(requested_id) = requested_id else {
                drop(state);
                self.warn("Stop session dropped: no active managed session");
                return None;
            };
            // Related sessions that are managed sessions in their own right
            // (native sub-agents) can be stopped directly; only related
            // backend threads inside a parent's process (for example Codex
            // forks and Kimi :btw agents)
            // must be stopped via their parent.
            if state.related_sessions.contains_key(&requested_id)
                && !state.sessions.contains_key(&requested_id)
            {
                drop(state);
                self.warn(&format!(
                    "Stop session dropped: {} is a related backend thread; stop the parent session instead",
                    short_session(&requested_id)
                ));
                self.ack_targeted_action_noop(
                    &requested_id,
                    "Nothing to stop here — this backend thread lives inside its parent session; stop the parent session instead.",
                );
                return None;
            }
            let Some(target_id) = state.resolve_session_id(&requested_id) else {
                // Mirror the interrupt treatment: the halt mark cancels a
                // pending frontend auto-attach escalation for this session
                // (see `resume_session`) instead of letting it relaunch
                // stopped work, the eprintln puts the drop in the daemon
                // log (bus warns are dashboard-only), and the scoped ack
                // tells the clicking user the truth (a repeated Stop on an
                // ended session was a silent no-op before, 2026-07-17).
                state.mark_unmanaged_user_halts([requested_id.as_str()]);
                drop(state);
                let message = format!(
                    "Stop session dropped: session {} is not managed by this daemon",
                    short_session(&requested_id)
                );
                eprintln!("[supervisor] {}", message);
                self.warn(&message);
                self.ack_targeted_action_noop(
                    &requested_id,
                    "Session already ended — nothing to stop.",
                );
                // The ack is a log row, not state: a stale card that missed
                // the original SessionEnded (WS reconnect gap, restored
                // browser state) would keep offering Stop forever. Re-emit
                // the terminal event a live stop emits — suffixed so the
                // duplicate is honest about its provenance — and every
                // connected dashboard retires the ghost through the one
                // existing dismissal codepath. Consumers treat a repeated
                // terminal for an unmanaged id as a phase no-op.
                self.config.bus.send(AppEvent::SessionEnded {
                    session_id: requested_id,
                    reason: format!("{} (session had already ended)", reason),
                    error_kind: None,
                });
                return None;
            };
            (state.remove_session(&target_id), target_id)
        };

        let Some((canonical, session)) = removed else {
            self.warn("Stop session dropped: no matching managed session");
            self.ack_targeted_action_noop(&target_id, "Session already ended — nothing to stop.");
            // Same ghost-card treatment as the unresolved-id branch above:
            // the ack alone leaves a stale card offering Stop forever.
            self.config.bus.send(AppEvent::SessionEnded {
                session_id: target_id,
                reason: format!("{} (session had already ended)", reason),
                error_kind: None,
            });
            return None;
        };
        // An owner stop is TERMINAL for the lineage: write the durable
        // tombstone (it survives daemon restarts) so no automatic lane —
        // auto-attach escalation, follow-up-driven resume — stands the
        // lineage back up. Only the owner's deliberate Restart/resume
        // revives it (`external_wrapper_index::admit`). In-memory halt
        // marks stay as the fast secondary for pre-identity sessions.
        if reason == "stopped by user" && session.source != "intendant" {
            if let Some(backend_group_id) =
                self.external_lineage_backend_id(&session.source, &canonical, &canonical)
            {
                if let Err(error) = crate::external_wrapper_index::record_user_stop(
                    &self.logs_home(),
                    &session.source,
                    &backend_group_id,
                ) {
                    self.warn(&format!(
                        "could not record the stop tombstone for {} session {}: {}",
                        session.source,
                        short_session(&backend_group_id),
                        error
                    ));
                }
            }
        }
        self.config.bus.send(AppEvent::SessionStopRequested {
            session_id: Some(canonical.clone()),
            reason: reason.to_string(),
        });
        self.config.bus.send(AppEvent::SessionEnded {
            session_id: canonical.clone(),
            reason: reason.to_string(),
            error_kind: None,
        });
        Some(StoppedManagedSession {
            session_id: canonical,
            source: session.source,
            finished_rx: session.finished_rx,
        })
    }

    pub(crate) async fn wait_for_stopped_session(&self, mut stopped: StoppedManagedSession) {
        let Some(finished_rx) = stopped.finished_rx.take() else {
            return;
        };
        match tokio::time::timeout(SESSION_STOP_WAIT_TIMEOUT, finished_rx).await {
            Ok(Ok(())) | Ok(Err(_)) => {}
            Err(_) => {
                self.warn(&format!(
                    "Restarting {} session {} before the previous backend confirmed shutdown",
                    stopped.source,
                    short_session(&stopped.session_id)
                ));
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
    pub(crate) async fn restart_session(
        &self,
        source: String,
        session_id: String,
        resume_id: Option<String>,
        project_root: Option<String>,
        task: Option<String>,
        direct: Option<bool>,
        attachments: Vec<String>,
        overrides: LaunchOverrides,
    ) {
        if source.trim().eq_ignore_ascii_case("intendant") {
            self.warn("Restart with saved config is only available for external-agent sessions");
            return;
        }
        let Some(backend) = external_agent::AgentBackend::from_str_loose(source.trim()) else {
            self.loop_error(format!("Unsupported session source: {}", source));
            return;
        };
        let source_norm = backend.as_short_str().to_string();
        let mut resume_token = resume_id.unwrap_or_else(|| session_id.clone());
        // A retired lineage (replaced by an edit branch) refuses the
        // restart BEFORE anything is stopped: standing the parent back up
        // beside its replacement is the duplicate-orchestrator shape.
        // Concurrent-restart dedupe is the admission gate's launch
        // reservation inside `resume_session` — the old time-window
        // heuristic (`mark_restart_requested`) is retired.
        if let Some(backend_group_id) =
            self.external_lineage_backend_id(&source_norm, &session_id, &resume_token)
        {
            // Restart creates a fresh wrapper. Resolve a wrapper-only
            // request before stopping the worker, while the mapping is
            // still live. ACP accepts only the native session ID.
            if backend == external_agent::AgentBackend::Agy && resume_token == session_id {
                resume_token.clone_from(&backend_group_id);
            }
            let (_, successor) = crate::external_wrapper_index::lineage_tombstones(
                &self.logs_home(),
                &source_norm,
                &backend_group_id,
            );
            if let Some(successor) = successor {
                let message = format!(
                    "{} session {} was replaced by an edit branch — continue in {} instead",
                    source_norm,
                    short_session(&backend_group_id),
                    short_session(&successor)
                );
                self.warn(&message);
                self.ack_targeted_action_noop(&resume_token, &message);
                return;
            }
        }
        // Preflight before stopping: an unavailable key or invalid billing
        // choice must leave the current Claude process and its saved mode intact.
        let mut auth_config = crate::session_config::from_wire_fields(
            overrides.as_wire_fields(backend.as_short_str()),
        );
        if let Some(saved) = crate::session_config::load_for_resume(
            &self.logs_home(),
            backend.as_short_str(),
            &session_id,
            Some(&resume_token),
        ) {
            auth_config.merge_missing_from(saved);
        }
        let managed = {
            let state = self.state.lock().await;
            state
                .resolve_session_id(&session_id)
                .and_then(|id| state.sessions.get(&id))
                .map(|session| (session.project_root.clone(), session.session_dir.clone()))
        };
        if let Some((_, dir)) = managed.as_ref() {
            if let Some(saved) = crate::session_config::read_log_dir_config(dir) {
                auth_config.merge_missing_from(saved);
            }
        }
        let requested_root = project_root.as_deref().map(PathBuf::from);
        if let Err(error) = self
            .validate_session_auth_config(
                &backend,
                &auth_config,
                requested_root
                    .as_deref()
                    .or_else(|| managed.as_ref().map(|(root, _)| root.as_path())),
            )
            .await
        {
            self.loop_error(format!("Session restart failed: {error}"));
            return;
        }
        // Liveness, never phase: a wrapper whose phase chip says "done"
        // but which still holds its follow-up channel is alive and must
        // be superseded, or the restart mints a duplicate beside it.
        if let Some(existing_id) = self
            .live_external_wrapper_for(&source_norm, &[&session_id, &resume_token])
            .await
        {
            if let Some(stopped) = self
                .stop_managed_session(Some(existing_id), "restarting session")
                .await
            {
                self.wait_for_stopped_session(stopped).await;
            }
        }
        self.resume_session(
            source_norm,
            session_id,
            Some(resume_token),
            project_root,
            task,
            direct,
            attachments,
            false,
            None,
            overrides,
            true,
            false,
        )
        .await;
    }

    pub(crate) async fn route_steer(
        &self,
        session_id: Option<String>,
        text: String,
        id: Option<String>,
        attachments: Vec<String>,
    ) {
        let requested_id = session_id.clone();
        let Some(target_id) = self.resolve_target_session_id(session_id).await else {
            self.warn("Steer dropped: no active managed session");
            return;
        };
        let entry = {
            let state = self.state.lock().await;
            let target_id = state
                .resolve_session_id(&target_id)
                .unwrap_or_else(|| target_id.clone());
            let requested_is_managed = requested_id
                .as_deref()
                .map(|id| state.sessions.contains_key(id))
                .unwrap_or(false);
            state.sessions.get(&target_id).map(|s| {
                let relation = requested_id
                    .as_deref()
                    .and_then(|id| state.related_sessions.get(id))
                    .cloned();
                (
                    s.session_id.clone(),
                    s.source.clone(),
                    s.project_root.clone(),
                    s.session_dir.clone(),
                    s.follow_up_tx.clone(),
                    relation,
                    requested_is_managed,
                )
            })
        };
        let Some((
            managed_id,
            source,
            project_root,
            session_dir,
            tx,
            relation,
            requested_is_managed,
        )) = entry
        else {
            self.warn(&format!(
                "Steer dropped: session {} is not managed by this daemon",
                short_session(&target_id)
            ));
            return;
        };
        let slash_command = parse_codex_slash_command(&text);
        // Related sessions that are managed sessions in their own right
        // (native sub-agents) take steers directly; related backend threads
        // inside a parent's process cannot. Recognized thread actions are
        // handled below before this restriction so Kimi's explicitly
        // child-scoped operations can still use the parent-owned channel.
        if relation
            .as_ref()
            .is_some_and(|rel| rel.relationship == "subagent")
            && !requested_is_managed
            && slash_command.is_none()
        {
            let backend = external_agent::AgentBackend::from_str_loose(&source)
                .map(|backend| backend.to_string())
                .unwrap_or_else(|| source.clone());
            self.warn(&format!(
                "Steer dropped: {} subagent session {} does not support mid-turn steering; send a follow-up instead",
                backend,
                short_session(requested_id.as_deref().unwrap_or(&managed_id))
            ));
            return;
        }

        let steer_id = id.unwrap_or_default();
        let event_session_id = requested_id.clone().or(Some(managed_id.clone()));
        if let Some(parsed) = slash_command {
            match parsed {
                Ok(command) => {
                    // Dispatch for every source — the attached loop (or the
                    // unattached-session responder) reports per-backend
                    // support honestly, so /goal works wherever a goal
                    // engine answers.
                    let blocked_codex_side = source == "codex"
                        && relation
                            .as_ref()
                            .is_some_and(|rel| rel.relationship == "side");
                    let requested = requested_id.as_deref().unwrap_or(&managed_id);
                    let kimi_child = kimi_related_child_thread_action(
                        &source,
                        relation.as_ref(),
                        requested,
                        &managed_id,
                    );
                    let blocked_kimi_child = kimi_child
                        && !relation.as_ref().is_some_and(|relation| {
                            kimi_child_thread_action_allowed(&command.op, &relation.relationship)
                        });
                    if blocked_codex_side || blocked_kimi_child {
                        let backend = external_agent::AgentBackend::from_str_loose(&source)
                            .map(|backend| backend.to_string())
                            .unwrap_or_else(|| source.clone());
                        let relationship = relation
                            .as_ref()
                            .map(|rel| rel.relationship.as_str())
                            .unwrap_or("related");
                        self.warn(&format!(
                            "Slash command /{} is not supported for {} {} session {}; use the parent session instead",
                            command.op,
                            backend,
                            relationship,
                            short_session(requested)
                        ));
                        return;
                    }
                    if !attachments.is_empty() {
                        self.warn(&format!(
                            "Slash command /{} for {} session {} ignored {} steer attachment(s)",
                            command.op,
                            source,
                            short_session(&managed_id),
                            attachments.len()
                        ));
                    }
                    let params = if kimi_child {
                        thread_action_params_with_thread_id(
                            &command.op,
                            command.params,
                            Some(requested),
                        )
                    } else {
                        command.params
                    };
                    self.config.bus.send(AppEvent::ControlCommand(
                        event::ControlMsg::CodexThreadAction {
                            session_id: Some(managed_id),
                            op: command.op,
                            params,
                            origin: None,
                        },
                    ));
                    if !steer_id.trim().is_empty() {
                        self.config.bus.send(AppEvent::SteerDelivered {
                            session_id: event_session_id,
                            id: steer_id,
                            mid_turn: false,
                        });
                    }
                }
                Err(message) => self.warn(&message),
            }
            return;
        }
        let resolved_attachments = if attachments.is_empty() {
            UserAttachments::default()
        } else {
            let resolved = self
                .resolve_session_attachments(&attachments, &session_dir, &project_root)
                .await;
            if resolved.len() < attachments.len() {
                self.warn(&format!(
                    "Only resolved {} of {} steer attachment(s) for {} session {}",
                    resolved.len(),
                    attachments.len(),
                    source,
                    short_session(&managed_id)
                ));
            }
            resolved
        };

        // Attachment-bearing steer without a correlation id: the native
        // mid-turn lane's ack protocol can't be tracked without an id, so
        // the one lane that needs no ack — queue as the next turn — is the
        // only safe carrier for the attachment payload. (Frontends always
        // mint ids; this is the conservative corner.)
        if !resolved_attachments.is_empty() && steer_id.trim().is_empty() {
            let msg = FollowUpMessage::steer(text, resolved_attachments, steer_id.clone())
                .for_target(requested_id.clone().or(Some(managed_id.clone())));
            if tx.send(msg).await.is_err() {
                self.warn(&format!(
                    "Steer dropped: {} session {} in {} is not accepting input",
                    source,
                    short_session(&managed_id),
                    project_root.display()
                ));
                return;
            }
            self.config.bus.send(AppEvent::SteerQueued {
                session_id: requested_id.or(Some(managed_id)),
                id: steer_id,
                reason: "attachments are queued for the next turn".to_string(),
            });
            return;
        }

        // The attachment-bearing steer rule (deliberate, keep coherent with
        // `docs/src/external-agent-orchestration.md` "Attachment delivery"):
        // a steer is a steer — it goes down the native mid-turn lane like
        // any text steer, never parked for the turn boundary just because
        // it carries files. The deliverable text is composed ONCE here —
        // stored-path prelude (`[attachment stored: …]` per file) + the
        // user's text — and every downstream lane carries it verbatim: the
        // native mid-turn injection (text-only wire, so the stored path IS
        // the image delivery mid-turn), the context-injection queue, and
        // the no-active-turn immediate follow-up. Only if no lane acks
        // does the fallback below queue the steer as the next turn, where
        // the resolved attachments additionally ride as content blocks
        // (the boundary lane can carry pixels; the send site re-derives
        // the same prelude from the attachments, so the fallback passes
        // the ORIGINAL text to avoid doubling it).
        let steer_text =
            external_agent::text_with_attachments_prelude(&text, &resolved_attachments.items);
        let ack_rx = self.config.bus.subscribe();
        self.config.bus.send(AppEvent::SteerRequested {
            session_id: event_session_id.clone(),
            text: steer_text,
            id: steer_id.clone(),
        });
        if !steer_id.trim().is_empty() {
            spawn_steer_fallback(
                self.config.bus.clone(),
                ack_rx,
                tx,
                text,
                resolved_attachments,
                steer_id,
                event_session_id,
                Some(managed_id.clone()),
            );
        }
    }

    pub(crate) async fn route_cancel_steer(
        &self,
        session_id: Option<String>,
        id: Option<String>,
        reason: Option<String>,
    ) {
        let requested_id = session_id.clone();
        let event_session_id =
            if let Some(target_id) = self.resolve_target_session_id(session_id).await {
                let state = self.state.lock().await;
                let managed_id = state.resolve_session_id(&target_id).unwrap_or(target_id);
                requested_id.or(Some(managed_id))
            } else {
                requested_id
            };
        self.config.bus.send(AppEvent::SteerCancelRequested {
            session_id: event_session_id,
            id,
            reason: reason.unwrap_or_else(|| "cleared by user".to_string()),
        });
    }

    pub(crate) async fn route_cancel_follow_up(
        &self,
        session_id: Option<String>,
        id: Option<String>,
        reason: Option<String>,
    ) {
        let requested_id = session_id.clone();
        let event_session_id =
            if let Some(target_id) = self.resolve_target_session_id(session_id).await {
                let state = self.state.lock().await;
                let managed_id = state.resolve_session_id(&target_id).unwrap_or(target_id);
                requested_id.or(Some(managed_id))
            } else {
                requested_id
            };
        let reason = reason.unwrap_or_else(|| "cleared by user".to_string());
        self.config.bus.send(AppEvent::FollowUpCancelRequested {
            session_id: event_session_id.clone(),
            id: id.clone(),
            reason: reason.clone(),
        });
        emit_follow_up_status(
            &self.config.bus,
            event_session_id,
            &id,
            None,
            "cancelled",
            Some(&reason),
        );
    }

    /// Deliver a recorded agenda-ask outcome into the still-live ASKING
    /// session (ask↔agenda unification, slice 2).
    ///
    /// The delivered text is user INPUT — it rides the exact follow-up
    /// lane user messages ride (the session's `follow_up_tx`, drained at
    /// turn boundaries: a busy session queues it, an idle session starts
    /// its next turn with it) under the same addressing resolution
    /// `route_follow_up` uses, extended across the asker's RESUME LINEAGE
    /// ([`Self::resolve_ask_delivery_entry`]) so a daemon restart between
    /// park and answer does not orphan the delivery. Nothing here widens
    /// autonomy, and nothing ever delivers to a session that is not the
    /// asker's identity-successor.
    ///
    /// Misses stay off the dashboards' warning surfaces (no LogEntry, no
    /// FollowUpStatus — an answer arriving after its asker ended is a
    /// normal outcome, not an error), but an ANSWER that reached no
    /// session is not silent either: the item's answer is marked
    /// undelivered (`record_ask_delivery` — the "answered · awaiting
    /// pickup" chip) and one info-urgency notification tells the owner it
    /// was recorded unheard. The session-start agenda ritual remains the
    /// pickup path. A live blocking waiter returns the outcome inline
    /// (`inline_waiter`) — that IS delivery, recorded as such.
    pub(crate) async fn deliver_agenda_ask_outcome(
        &self,
        item: crate::agenda::AgendaItem,
        action: &str,
        inline_waiter: bool,
    ) {
        if inline_waiter {
            if action == "answer" {
                self.record_ask_delivery(&item, true, item.provenance.session_id.clone());
            }
            return;
        }
        let Some(text) = crate::agenda::ask_outcome_delivery_text(&item, action) else {
            return;
        };
        let asker = item.provenance.session_id.clone();
        let entry = match asker.as_deref() {
            Some(asker) => self.resolve_ask_delivery_entry(asker).await,
            // An unattributed item has no asker (parked without a session
            // binding): nothing to deliver to, by construction.
            None => None,
        };
        let Some((managed_id, source, tx)) = entry else {
            eprintln!(
                "[supervisor] agenda ask {} resolved ({action}); asking session {} has no \
                 live successor — nothing delivered (the item holds the outcome)",
                item.id,
                asker
                    .as_deref()
                    .map(short_session)
                    .unwrap_or_else(|| "<unattributed>".to_string()),
            );
            self.surface_undelivered_answer(&item, action);
            return;
        };
        let msg = FollowUpMessage::text(text).for_target(Some(managed_id.clone()));
        if tx.send(msg).await.is_err() {
            eprintln!(
                "[supervisor] agenda ask {} resolved ({action}); {} session {} is not \
                 accepting input — nothing delivered (the item holds the outcome)",
                item.id,
                source,
                short_session(&managed_id),
            );
            self.surface_undelivered_answer(&item, action);
        } else {
            eprintln!(
                "[supervisor] agenda ask {} outcome ({action}) queued for {} session {} \
                 (delivers at the next turn boundary)",
                item.id,
                source,
                short_session(&managed_id),
            );
            if action == "answer" {
                self.record_ask_delivery(&item, true, Some(managed_id));
            }
        }
    }

    /// The live managed session an agenda-ask outcome for `asker` delivers
    /// to, in preference order:
    ///
    /// 1. the asker itself under this daemon's alias groups (the exact
    ///    resolution steers and follow-ups use);
    /// 2. the persisted-external re-resolution (`route_follow_up`'s second
    ///    pass): the asker's own dir names its backend conversation, whose
    ///    live wrapper re-registered under an alias;
    /// 3. the resume lineage: the TRANSITIVE successor walk over durable
    ///    state ([`resume_lineage::resolve_resume_lineage`] — the ONE
    ///    walker, shared with the agenda scheduler's occurrence terminal
    ///    classification), probed against live supervisor state in
    ///    candidate order — the successor pass that survives a daemon
    ///    restart, at any chain depth.
    ///
    /// Never an unrelated session: every candidate derives from the
    /// asker's own aliases, its own session dir's identity facts, or
    /// wrapper-index records of its backend conversation's lineage, and
    /// successor candidates must match the recorded source and accept
    /// input.
    async fn resolve_ask_delivery_entry(
        &self,
        asker: &str,
    ) -> Option<(String, String, mpsc::Sender<FollowUpMessage>)> {
        let lookup = |state: &SupervisorState, requested: &str| {
            let target = state
                .resolve_session_id(requested)
                .unwrap_or_else(|| requested.to_string());
            state
                .sessions
                .get(&target)
                .map(|s| (target.clone(), s.source.clone(), s.follow_up_tx.clone()))
        };
        if let Some(entry) = lookup(&*self.state.lock().await, asker) {
            return Some(entry);
        }
        if let Some(live_id) = self.resolve_persisted_external_managed_id(asker).await {
            if let Some(entry) = lookup(&*self.state.lock().await, &live_id) {
                return Some(entry);
            }
        }
        let home = self.logs_home();
        let candidates = resume_lineage::resolve_resume_lineage(&home, &[asker]).candidates;
        if candidates.is_empty() {
            return None;
        }
        let state = self.state.lock().await;
        for (source, candidate) in candidates {
            let Some(target) = state.resolve_session_id(&candidate) else {
                continue;
            };
            let Some(session) = state.sessions.get(&target) else {
                continue;
            };
            if session.source == source && managed_session_accepts_external_input(session) {
                return Some((target, session.source.clone(), session.follow_up_tx.clone()));
            }
        }
        None
    }

    /// Gap-2 surfacing for an answer that reached no session: mark the
    /// item's answer undelivered (the "answered · awaiting pickup" chip)
    /// and tell the owner once, at info urgency, content-free-ish — the
    /// item title rides, the answer text never does. Non-answer outcomes
    /// (dismissals, administrative closes) carry nothing awaiting pickup
    /// and stay daemon-log-only as before.
    fn surface_undelivered_answer(&self, item: &crate::agenda::AgendaItem, action: &str) {
        if action != "answer" {
            return;
        }
        self.record_ask_delivery(item, false, None);
        self.config.bus.send(AppEvent::UserNotification {
            session_id: None,
            id: format!("agenda-answer-pickup-{}", item.id),
            title: Some("Answer recorded — awaiting pickup".to_string()),
            text: format!(
                "\"{}\": no session was listening; the answer is saved on agenda item {} \
                 and the next session's agenda check will find it.",
                item.title, item.id
            ),
            urgency: crate::types::NotificationUrgency::Info,
            ts: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        });
    }

    /// Record the delivery write-back on an answered ask-backed item
    /// (`answer.delivered`), when this process holds the agenda
    /// authority. Best-effort: a failed write logs and never blocks
    /// delivery.
    fn record_ask_delivery(
        &self,
        item: &crate::agenda::AgendaItem,
        delivered: bool,
        session_id: Option<String>,
    ) {
        let Some(agenda) = self.config.agenda.as_ref() else {
            return;
        };
        if item.ask.is_none() {
            return;
        }
        if let Err(err) = agenda.record_ask_delivery(&item.id, delivered, session_id) {
            eprintln!("[supervisor] recording ask delivery for {}: {err}", item.id);
        }
    }

    pub(crate) async fn resolve_approval(
        &self,
        session_id: Option<String>,
        approval_id: u64,
        response: event::ApprovalResponse,
        action: &str,
    ) {
        // An `ask_user` question is armed by the MCP layer, not by any
        // session's approval registry: its own waiter observes the same
        // ControlCommand on the bus, resolves, and emits ApprovalResolved.
        // Nothing for the supervisor to do — and warning here would
        // misreport a first-class flow as an unknown approval id.
        if crate::mcp::ask_user_question_pending(approval_id) {
            return;
        }
        // An agenda-backed (parked) ask has no waiter at all: the daemon's
        // ask resolver observes the same ControlCommand, records the
        // answer/dismissal on the item, and emits ApprovalResolved.
        if crate::agenda::agenda_ask_pending(approval_id) {
            return;
        }
        // A live-audio consent prompt is likewise armed by its own gate
        // waiter (crate::live_audio), which observes the same ControlCommand
        // on the bus, resolves, and emits ApprovalResolved — a native-path
        // prompt also has a registry responder, but the waiter owns it.
        if crate::live_audio::spawn_consent_pending(approval_id) {
            return;
        }
        // A Vault backend-install proposal (crate::backend_install) is the
        // same shape: daemon-scoped, its own bus-observing waiter resolves
        // and emits ApprovalResolved.
        if crate::backend_install::install_pending(approval_id) {
            return;
        }
        // The id is nobody's pending approval. If this process already
        // resolved it, the response is a benign duplicate (a dashboard
        // double-send, a re-click) — or this very check lost the broadcast
        // race to the gate's own waiter, which consumes the pending entry
        // concurrently. Either way the human's decision took effect exactly
        // once; say so quietly instead of falling through to a stale-id
        // warning. Checked before any session resolution because the id may
        // never have belonged to a session (frontends historically attach a
        // fallback session id to daemon-scoped approvals).
        if crate::event::approval_recently_resolved(approval_id) {
            self.info(&format!(
                "Approval {approval_id} was already resolved — duplicate '{action}' response \
                 ignored"
            ));
            return;
        }
        let Some(target_id) = self.resolve_target_session_id(session_id).await else {
            self.warn_stale_approval_response(approval_id);
            return;
        };
        let registry = {
            let state = self.state.lock().await;
            let target_id = state
                .resolve_session_id(&target_id)
                .unwrap_or_else(|| target_id.clone());
            state
                .sessions
                .get(&target_id)
                .map(|session| session.approval_registry.clone())
        };
        let Some(registry) = registry else {
            self.warn_stale_approval_response(approval_id);
            return;
        };
        let responder = registry.lock().unwrap().remove(&approval_id);
        match responder {
            Some(tx) => {
                let _ = tx.send(response);
                self.config.bus.send(AppEvent::ApprovalResolved {
                    session_id: Some(target_id),
                    id: approval_id,
                    action: action.to_string(),
                });
            }
            None => {
                self.warn_stale_approval_response(approval_id);
            }
        }
    }

    /// The honest terminal for an approval response whose id is pending
    /// nowhere and was not recently resolved: the proposal expired (the
    /// install gate's 600s wall, a question deadline), the daemon
    /// restarted (pending sets and approval registries are process
    /// memory), or another surface consumed it longer ago than the
    /// recently-resolved register remembers. Deliberately free of session
    /// vocabulary — the id may belong to a daemon-scoped act (a Vault
    /// install, a live-audio consent), where "no active managed session"
    /// misreports the owner's own approval as a session-routing failure.
    fn warn_stale_approval_response(&self, approval_id: u64) {
        self.warn(&format!(
            "Approval {approval_id} is no longer pending — it may have expired or already been \
             resolved; trigger the action again if it is still needed"
        ));
    }
}

pub(crate) fn lookup_edit_route_target_in_state(
    state: &SupervisorState,
    requested_id: &str,
) -> (String, Option<EditRouteTarget>, Option<RelatedSession>) {
    let relation = state.related_sessions.get(requested_id).cloned();
    let target_id = state
        .resolve_session_id(requested_id)
        .unwrap_or_else(|| requested_id.to_string());
    let entry = state
        .sessions
        .get(&target_id)
        .filter(|session| managed_session_accepts_external_input(session))
        .map(|s| EditRouteTarget {
            managed_id: s.session_id.clone(),
            source: s.source.clone(),
            project_root: s.project_root.clone(),
            session_dir: s.session_dir.clone(),
            follow_up_tx: s.follow_up_tx.clone(),
        });
    (target_id, entry, relation)
}

fn kimi_related_child_thread_action(
    source: &str,
    relation: Option<&RelatedSession>,
    requested_id: &str,
    managed_id: &str,
) -> bool {
    external_agent::AgentBackend::from_str_loose(source) == Some(external_agent::AgentBackend::Kimi)
        && relation
            .is_some_and(|relation| matches!(relation.relationship.as_str(), "side" | "subagent"))
        && requested_id != managed_id
}

pub(crate) fn may_be_persisted_external_wrapper_id(session_id: &str) -> bool {
    uuid::Uuid::parse_str(session_id.trim()).is_ok()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CodexSlashCommand {
    pub(crate) op: String,
    pub(crate) params: serde_json::Value,
}

pub(crate) fn parse_codex_slash_command(text: &str) -> Option<Result<CodexSlashCommand, String>> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix('/')?;
    let mut split = rest.splitn(2, char::is_whitespace);
    let name = split.next()?.trim().to_ascii_lowercase();
    let args = split.next().unwrap_or("").trim();

    match name.as_str() {
        "fork" => {
            let mut params = serde_json::Map::new();
            let fork_name = unquote_slash_value(args);
            if !fork_name.is_empty() {
                params.insert("name".to_string(), serde_json::Value::String(fork_name));
            }
            Some(Ok(CodexSlashCommand {
                op: "fork".to_string(),
                params: serde_json::Value::Object(params),
            }))
        }
        "side" | "btw" => {
            let mut params = serde_json::Map::new();
            let prompt = unquote_slash_value(args);
            if !prompt.is_empty() {
                params.insert("prompt".to_string(), serde_json::Value::String(prompt));
            }
            Some(Ok(CodexSlashCommand {
                op: "side".to_string(),
                params: serde_json::Value::Object(params),
            }))
        }
        "fast" => {
            if !args.is_empty() {
                return Some(Err("/fast does not accept arguments".to_string()));
            }
            Some(Ok(CodexSlashCommand {
                op: "fast".to_string(),
                params: serde_json::json!({}),
            }))
        }
        "context-clear" | "context_clear" | "tools" | "tools-all" | "tools_all" => {
            if !args.is_empty() {
                return Some(Err(format!("/{name} does not accept arguments")));
            }
            Some(Ok(CodexSlashCommand {
                op: name.replace('_', "-"),
                params: serde_json::json!({}),
            }))
        }
        "tools-set" | "tools_set" => {
            let names = args
                .split(|character: char| character == ',' || character.is_whitespace())
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>();
            Some(Ok(CodexSlashCommand {
                op: "tools-set".to_string(),
                params: serde_json::json!({ "names": names }),
            }))
        }
        "goal" => Some(parse_goal_slash_command(args)),
        _ => None,
    }
}

pub(crate) fn parse_goal_slash_command(args: &str) -> Result<CodexSlashCommand, String> {
    let exact = args.trim().to_ascii_lowercase();
    let exact_op = match exact.as_str() {
        "" | "status" | "show" | "get" => Some("goal"),
        "edit" => Some("goal-edit"),
        "clear" | "reset" => Some("goal-clear"),
        "pause" | "paused" => Some("goal-pause"),
        "resume" | "active" => Some("goal-resume"),
        "complete" | "completed" | "done" => Some("goal-complete"),
        "budget-limited" | "budget_limited" => Some("goal-budget-limited"),
        _ => None,
    };
    if let Some(op) = exact_op {
        return Ok(CodexSlashCommand {
            op: op.to_string(),
            params: serde_json::json!({}),
        });
    }

    let mut op = "goal".to_string();
    let mut params = serde_json::Map::new();
    let mut objective_parts = Vec::new();
    let mut parts = args.split_whitespace().peekable();

    while let Some(part) = parts.next() {
        match part {
            "--clear" => {
                return Ok(CodexSlashCommand {
                    op: "goal-clear".to_string(),
                    params: serde_json::json!({}),
                });
            }
            "--pause" => op = "goal-pause".to_string(),
            "--resume" => op = "goal-resume".to_string(),
            "--edit" => op = "goal-edit".to_string(),
            "--complete" => op = "goal-complete".to_string(),
            "--budget-limited" => op = "goal-budget-limited".to_string(),
            "--clear-budget" | "--no-budget" => {
                params.insert("tokenBudget".to_string(), serde_json::Value::Null);
            }
            "--status" => {
                let Some(value) = parts.next() else {
                    return Err("/goal failed: --status requires a value".to_string());
                };
                params.insert(
                    "status".to_string(),
                    serde_json::Value::String(value.to_string()),
                );
            }
            "--budget" | "--token-budget" | "--tokens" => {
                let Some(value) = parts.next() else {
                    return Err("/goal failed: token budget must be a positive integer".to_string());
                };
                let budget = parse_positive_budget(value)?;
                params.insert(
                    "tokenBudget".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            "--turn-budget" | "--turns" => {
                let Some(value) = parts.next() else {
                    return Err("/goal failed: turn budget must be a positive integer".to_string());
                };
                let budget = parse_positive_goal_limit(value, "turn budget")?;
                params.insert(
                    "turnBudget".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            "--wall-clock-budget-ms" | "--wall-clock-ms" | "--wall-ms" => {
                let Some(value) = parts.next() else {
                    return Err(
                        "/goal failed: wall-clock budget milliseconds must be a positive integer"
                            .to_string(),
                    );
                };
                let budget = parse_positive_goal_limit(value, "wall-clock budget milliseconds")?;
                params.insert(
                    "wallClockBudgetMs".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            "--wall-clock-budget"
            | "--wall-clock-budget-seconds"
            | "--wall-clock-seconds"
            | "--wall-seconds" => {
                let Some(value) = parts.next() else {
                    return Err(
                        "/goal failed: wall-clock budget seconds must be a positive integer"
                            .to_string(),
                    );
                };
                let budget = parse_positive_goal_limit(value, "wall-clock budget seconds")?;
                params.insert(
                    "wallClockBudgetSeconds".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            other if other.starts_with("--status=") => {
                let value = other.trim_start_matches("--status=");
                if value.is_empty() {
                    return Err("/goal failed: --status requires a value".to_string());
                }
                params.insert(
                    "status".to_string(),
                    serde_json::Value::String(value.to_string()),
                );
            }
            other if other.starts_with("--budget=") => {
                let budget = parse_positive_budget(other.trim_start_matches("--budget="))?;
                params.insert(
                    "tokenBudget".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            other if other.starts_with("--token-budget=") => {
                let budget = parse_positive_budget(other.trim_start_matches("--token-budget="))?;
                params.insert(
                    "tokenBudget".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            other if other.starts_with("--tokens=") => {
                let budget = parse_positive_budget(other.trim_start_matches("--tokens="))?;
                params.insert(
                    "tokenBudget".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            other if other.starts_with("--turn-budget=") => {
                let budget = parse_positive_goal_limit(
                    other.trim_start_matches("--turn-budget="),
                    "turn budget",
                )?;
                params.insert(
                    "turnBudget".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            other if other.starts_with("--turns=") => {
                let budget =
                    parse_positive_goal_limit(other.trim_start_matches("--turns="), "turn budget")?;
                params.insert(
                    "turnBudget".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            other
                if ["--wall-clock-budget-ms=", "--wall-clock-ms=", "--wall-ms="]
                    .iter()
                    .any(|prefix| other.starts_with(prefix)) =>
            {
                let value = other
                    .split_once('=')
                    .map(|(_, value)| value)
                    .unwrap_or_default();
                let budget = parse_positive_goal_limit(value, "wall-clock budget milliseconds")?;
                params.insert(
                    "wallClockBudgetMs".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            other
                if [
                    "--wall-clock-budget=",
                    "--wall-clock-budget-seconds=",
                    "--wall-clock-seconds=",
                    "--wall-seconds=",
                ]
                .iter()
                .any(|prefix| other.starts_with(prefix)) =>
            {
                let value = other
                    .split_once('=')
                    .map(|(_, value)| value)
                    .unwrap_or_default();
                let budget = parse_positive_goal_limit(value, "wall-clock budget seconds")?;
                params.insert(
                    "wallClockBudgetSeconds".to_string(),
                    serde_json::Value::Number(budget.into()),
                );
            }
            other => objective_parts.push(other),
        }
    }

    if params.contains_key("wallClockBudgetMs") && params.contains_key("wallClockBudgetSeconds") {
        return Err(
            "/goal failed: provide wall-clock budget in milliseconds or seconds, not both"
                .to_string(),
        );
    }

    let objective = unquote_slash_value(&objective_parts.join(" "));
    if !objective.is_empty() {
        let chars = objective.chars().count();
        if chars > 4000 {
            return Err("/goal failed: objective must be 4000 characters or fewer".to_string());
        }
        params.insert(
            "objective".to_string(),
            serde_json::Value::String(objective),
        );
    }

    Ok(CodexSlashCommand {
        op,
        params: serde_json::Value::Object(params),
    })
}

pub(crate) fn parse_positive_budget(value: &str) -> Result<u64, String> {
    parse_positive_goal_limit(value, "token budget")
}

fn parse_positive_goal_limit(value: &str, label: &str) -> Result<u64, String> {
    match value.parse::<u64>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("/goal failed: {label} must be a positive integer")),
    }
}

pub(crate) fn unquote_slash_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return trimmed[1..trimmed.len() - 1].trim().to_string();
        }
    }
    trimmed.to_string()
}

pub(crate) fn edit_attach_request(
    source: Option<String>,
    resume_id: Option<String>,
    project_root: Option<String>,
    direct: Option<bool>,
) -> Option<EditAttachRequest> {
    let backend = source
        .as_deref()
        .and_then(external_agent::AgentBackend::from_str_loose)?;
    if !backend.supports_user_message_rewind() {
        return None;
    }

    Some(EditAttachRequest {
        source: backend.as_short_str().to_string(),
        resume_id: resume_id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty()),
        project_root: project_root
            .map(|root| root.trim().to_string())
            .filter(|root| !root.is_empty()),
        direct,
    })
}

pub(crate) fn edit_attach_event_matches(
    event: &AppEvent,
    primary_id: &str,
    fallback_id: Option<&str>,
) -> bool {
    let AppEvent::SessionAttached { session_id, .. } = event else {
        return false;
    };
    session_id == primary_id || fallback_id.is_some_and(|id| session_id == id)
}

pub(crate) fn emit_follow_up_status(
    bus: &EventBus,
    session_id: Option<String>,
    id: &Option<String>,
    text: Option<&str>,
    status: &str,
    reason: Option<&str>,
) {
    let Some(id) = id.as_deref().map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    bus.send(AppEvent::FollowUpStatus {
        session_id,
        id: id.to_string(),
        text: text.map(str::to_string),
        status: status.to_string(),
        reason: reason.map(str::to_string),
    });
}

/// Arm the steer's queue-as-follow-up fallback: if no delivery lane acks
/// the steer within [`TEXT_STEER_FALLBACK_TIMEOUT`], it becomes the target
/// session's next turn. `text` is the user's ORIGINAL text and
/// `attachments` the resolved attachment payload — the boundary send site
/// derives the stored-path prelude from the attachments itself, so passing
/// the composed steer text here would double the prelude. For a steer that
/// carried attachments, this fallback is also where the pixels ride: the
/// native mid-turn lane is text-only (stored-path lines), the boundary
/// lane delivers the content blocks too.
#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
pub(crate) fn spawn_steer_fallback(
    bus: EventBus,
    mut ack_rx: tokio::sync::broadcast::Receiver<AppEvent>,
    follow_up_tx: mpsc::Sender<FollowUpMessage>,
    text: String,
    attachments: UserAttachments,
    steer_id: String,
    target_session_id: Option<String>,
    resolved_session_id: Option<String>,
) {
    tokio::spawn(async move {
        let timeout = tokio::time::sleep(TEXT_STEER_FALLBACK_TIMEOUT);
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                _ = &mut timeout => break,
                event = ack_rx.recv() => {
                    match event {
                        Ok(AppEvent::SteerAccepted { session_id, id, .. })
                        | Ok(AppEvent::SteerQueued { session_id, id, .. })
                        | Ok(AppEvent::SteerDelivered { session_id, id, .. })
                        | Ok(AppEvent::SteerCancelled { session_id, id, .. })
                            if id == steer_id
                                && steer_ack_targets_session_or_resolved(
                                    &session_id,
                                    &target_session_id,
                                    &resolved_session_id,
                                ) =>
                        {
                            return;
                        }
                        Ok(AppEvent::SteerCancelRequested { session_id, id, .. })
                            if id
                                .as_deref()
                                .map(|id| id == steer_id.as_str())
                                .unwrap_or(true)
                                && steer_ack_targets_session_or_resolved(
                                    &session_id,
                                    &target_session_id,
                                    &resolved_session_id,
                                ) =>
                        {
                            return;
                        }
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }

        let msg = FollowUpMessage::steer(text, attachments, steer_id.clone())
            .for_target(target_session_id.clone());
        match follow_up_tx.send(msg).await {
            Ok(()) => bus.send(AppEvent::SteerQueued {
                session_id: target_session_id,
                id: steer_id,
                reason: "native steer was not acknowledged; queued as follow-up".to_string(),
            }),
            Err(_) => bus.send(AppEvent::LogEntry {
                session_id: target_session_id,
                level: "warn".to_string(),
                source: "Intendant".to_string(),
                content:
                    "Steer dropped: target session stopped before native steer was acknowledged"
                        .to_string(),
                turn: None,
            }),
        }
    });
}

pub(crate) fn steer_ack_targets_session(
    actual: &Option<String>,
    expected: &Option<String>,
) -> bool {
    match (actual.as_deref(), expected.as_deref()) {
        (Some(actual), Some(expected)) => actual == expected,
        (None, _) | (_, None) => true,
    }
}

/// Ack matcher for the text-steer fallback. A steer can be requested under a
/// session's backend-native alias, but the loop that takes it acks under its
/// primary id (drains normalize alias targets before matching, and the
/// resolver returns the primary — see `normalize_native_session_target` and
/// `resolve_external_steer_target_session`). The fallback must therefore
/// accept an ack under either name; matching only the requested form parked a
/// duplicate follow-up for every alias-addressed steer and overwrote the
/// honest queue status with "not acknowledged".
pub(crate) fn steer_ack_targets_session_or_resolved(
    actual: &Option<String>,
    requested: &Option<String>,
    resolved: &Option<String>,
) -> bool {
    steer_ack_targets_session(actual, requested)
        || resolved
            .as_deref()
            .is_some_and(|resolved| actual.as_deref() == Some(resolved))
}
