//! Control-plane intake: the intake dispatcher (`dispatch_control_msg` —
//! fast arms inline, slow launch bodies onto the per-session executor),
//! the ControlMsg match (handle_control_msg), the should-handle gate for
//! targeted session commands, and the unattached codex thread-action
//! fallback responder.

use super::*;

/// How the intake disposes of a task-shaped message (`CreateSession` /
/// untargeted `StartTask`): a codex slash command routes as a follow-up
/// into the active session (fast), everything else — including `/fast`,
/// which creates an idle Codex session — is a session-create body (slow).
/// Mirrors the branch structure inside the arms exactly; the arms remain
/// the single source of behavior, this only decides WHERE they run.
pub(super) enum CreateDisposition {
    SlowCreate,
    FastFollowUp,
}

pub(super) fn classify_create_task(task: &str) -> CreateDisposition {
    match parse_codex_slash_command(task) {
        None => CreateDisposition::SlowCreate,
        Some(Ok(command)) if command.op == "fast" => CreateDisposition::SlowCreate,
        Some(Ok(_)) | Some(Err(_)) => CreateDisposition::FastFollowUp,
    }
}

/// The ids a FAST arm's ordering is keyed by, mirroring each arm's own
/// target resolution: `(explicit ids, falls back to the active session
/// when none)`. Distinct from [`control_target_session_id`], which feeds
/// the resume listener's should-handle gate — this one exists to answer
/// "which session's queue must this command stay ordered with?", so it
/// also names the arms' secondary ids and their active-session fallback.
fn fast_control_queue_ids(msg: &event::ControlMsg) -> (Vec<String>, bool) {
    use event::ControlMsg as C;
    match msg {
        // Slash-command paths of the task-shaped arms: route_follow_up
        // into the active session.
        C::CreateSession { .. }
        | C::StartTask {
            session_id: None, ..
        } => (Vec::new(), true),
        C::StartTask {
            session_id: Some(id),
            ..
        } => (vec![id.clone()], false),
        C::FollowUp { session_id, .. }
        | C::EditUserMessage { session_id, .. }
        | C::Interrupt { session_id, .. }
        | C::Steer { session_id, .. }
        | C::CancelSteer { session_id, .. }
        | C::CancelFollowUp { session_id, .. }
        | C::Approve { session_id, .. }
        | C::Deny { session_id, .. }
        | C::Skip { session_id, .. }
        | C::ApproveAll { session_id, .. }
        | C::AnswerQuestion { session_id, .. }
        | C::HoldQuestion { session_id, .. } => {
            (session_id.iter().cloned().collect(), session_id.is_none())
        }
        C::StopSession { session_id } | C::ReloadCredentials { session_id } => {
            (vec![session_id.clone()], false)
        }
        C::RenameSession {
            session_id,
            backend_session_id,
            ..
        } => (
            std::iter::once(session_id.clone())
                .chain(backend_session_id.iter().cloned())
                .collect(),
            false,
        ),
        C::ConfigureSessionAgent {
            session_id,
            backend_session_id,
            intendant_session_id,
            ..
        } => (
            std::iter::once(session_id.clone())
                .chain(backend_session_id.iter().cloned())
                .chain(intendant_session_id.iter().cloned())
                .collect(),
            false,
        ),
        // The fallback responder takes no active-session fallback (it
        // returns early for a missing id).
        C::CodexThreadAction { session_id, .. } => (session_id.iter().cloned().collect(), false),
        _ => (Vec::new(), false),
    }
}

impl SessionSupervisor {
    /// Intake dispatcher: run one ControlMsg either inline (fast arms for
    /// idle sessions) or on the per-session executor. The intake loop
    /// stays sequential and lossless; this only decides WHERE each body
    /// runs:
    ///
    /// - Slow launch bodies (create / resume / restart / fork / dashboard
    ///   delegation) are enqueued per session, with identity minted and
    ///   routes/delegation dedup reserved synchronously HERE — so a
    ///   targeted command that arrives while the body is still executing
    ///   defers behind it instead of failing "not managed", and a
    ///   duplicate peer delegation routes to the original launch instead
    ///   of starting a second task.
    /// - Fast arms run inline unless their session's queue is busy, in
    ///   which case they defer onto it so one session's commands always
    ///   execute in arrival order (the serial-intake ordering, kept
    ///   per-session).
    ///
    /// `handle_control_msg` remains the single behavioral source: jobs
    /// and the inline path both run it verbatim, so calling it directly
    /// (tests, embedded flows) keeps the exact serial semantics.
    ///
    /// Returns a boxed future (not an `async fn`) to break the
    /// opaque-type cycle: the inline path contains `handle_control_msg`,
    /// whose edit-attach arm dispatches back through this method (the
    /// `start_sub_agent_session` precedent).
    pub(crate) fn dispatch_control_msg<'a>(
        &'a self,
        msg: event::ControlMsg,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(self.dispatch_control_msg_inner(msg))
    }

    async fn dispatch_control_msg_inner(&self, msg: event::ControlMsg) {
        use event::ControlMsg as C;
        match &msg {
            C::CreateSession { task, .. } => match classify_create_task(task) {
                CreateDisposition::FastFollowUp => self.dispatch_fast_control(msg).await,
                CreateDisposition::SlowCreate => self.enqueue_create_control(msg, None).await,
            },
            C::StartTask {
                session_id: None,
                task,
                delegation_id,
                ..
            } => match classify_create_task(task) {
                CreateDisposition::FastFollowUp => self.dispatch_fast_control(msg).await,
                CreateDisposition::SlowCreate => {
                    let delegation_id = delegation_id.clone();
                    self.enqueue_create_control(msg, delegation_id).await;
                }
            },
            C::SpawnSubAgent { session_id, .. } => {
                let ids = vec![session_id.clone()];
                self.enqueue_slow_control(msg, ids).await;
            }
            C::ResumeSession {
                session_id,
                resume_id,
                ..
            }
            | C::RestartSession {
                session_id,
                resume_id,
                ..
            }
            | C::ForkSessionAtAnchor {
                session_id,
                resume_id,
                ..
            } => {
                let ids = std::iter::once(session_id.clone())
                    .chain(resume_id.iter().cloned())
                    .collect();
                self.enqueue_slow_control(msg, ids).await;
            }
            _ => self.dispatch_fast_control(msg).await,
        }
    }

    /// Run a fast arm inline — unless the session it targets has a busy
    /// queue (a launch body executing, or commands already deferred
    /// behind one), in which case it defers onto that queue to keep the
    /// session's command order.
    async fn dispatch_fast_control(&self, msg: event::ControlMsg) {
        let (mut candidates, falls_back_to_active) = fast_control_queue_ids(&msg);
        if candidates.is_empty() && falls_back_to_active {
            // The legacy untargeted shape resolves to "the active
            // session". While a launch body is pending, the session it
            // will register is the one a serial intake would have
            // resolved to — chase the newest pending launch's queue so
            // the deferred arm re-resolves after registration.
            if let Some(key) = self.exec.latest_pending_heavy_key() {
                candidates.push(key);
            } else {
                let state = self.state.lock().await;
                if let Some(active) = state.active_session_id.clone() {
                    candidates.push(active);
                }
            }
        }
        match self.busy_queue_key_for(&candidates).await {
            Some(key) => {
                let supervisor = self.clone();
                self.exec.enqueue(
                    &key,
                    exec::IntakeJob::light(Box::pin(async move {
                        supervisor.handle_control_msg(msg).await;
                    })),
                );
            }
            None => self.handle_control_msg(msg).await,
        }
    }

    /// The busy queue this command must stay ordered with, if any: probe
    /// each candidate id raw (pending route, then live queue), then its
    /// canonical resolution the same way.
    async fn busy_queue_key_for(&self, ids: &[String]) -> Option<String> {
        let ids: Vec<&str> = ids
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .collect();
        if ids.is_empty() {
            return None;
        }
        for id in &ids {
            if let Some(key) = self.exec.route_key(id) {
                return Some(key);
            }
            if self.exec.queue_busy(id) {
                return Some(id.to_string());
            }
        }
        let canonical: Vec<String> = {
            let state = self.state.lock().await;
            ids.iter()
                .filter_map(|id| state.resolve_session_id(id))
                .collect()
        };
        for id in canonical {
            if let Some(key) = self.exec.route_key(&id) {
                return Some(key);
            }
            if self.exec.queue_busy(&id) {
                return Some(id);
            }
        }
        None
    }

    /// Reserve and enqueue a session-create body (`CreateSession`, or an
    /// untargeted `StartTask` that is not a slash command). The session
    /// id is minted synchronously here so it is routable — via the
    /// pending route — before the slow body runs; a peer delegation id is
    /// reserved in the same step so duplicate deliveries order behind the
    /// original launch (the re-ack contract: the receipt fires only after
    /// dispatch, duplicates re-ack the ORIGINAL session, failed launches
    /// stay unacked and release the reservation for a fresh retry).
    async fn enqueue_create_control(&self, msg: event::ControlMsg, delegation_id: Option<String>) {
        if let Some(id) = delegation_id.as_deref() {
            let recorded = self
                .state
                .lock()
                .await
                .recorded_delegation_session(id)
                .is_some();
            if recorded {
                // Already dispatched: the arm's own duplicate branch
                // re-acks with the original session and returns — fast,
                // safe inline. (The arm re-checks, so even a ledger
                // eviction between here and there only costs running the
                // create inline, never a wrong ack.)
                self.handle_control_msg(msg).await;
                return;
            }
        }
        let reserved = self.reserve_session_launch();
        // A duplicate delivery of a still-launching delegation joins the
        // ORIGINAL launch's queue: it runs after the original settles, so
        // its arm either re-acks the recorded session or — if the launch
        // failed and released the reservation — performs the fresh retry
        // a serial intake would have (its own reservation keeps that
        // retry's session routable too).
        let key = delegation_id
            .as_deref()
            .and_then(|id| self.exec.pending_delegation_key(id))
            .unwrap_or_else(|| reserved.session_id.clone());
        let routes = vec![reserved.session_id.clone()];
        let supervisor = self.clone();
        self.exec.enqueue(
            &key,
            exec::IntakeJob::heavy(
                Box::pin(async move {
                    supervisor
                        .handle_control_msg_with_reservation(msg, Some(reserved))
                        .await;
                }),
                routes,
                delegation_id,
            ),
        );
    }

    /// Enqueue a slow non-create body (resume / restart / fork /
    /// dashboard delegation) keyed and routed by the ids the request
    /// addresses, so later commands for the same session defer behind it.
    async fn enqueue_slow_control(&self, msg: event::ControlMsg, requested_ids: Vec<String>) {
        let (key, routes) = self.slow_key_and_routes(requested_ids).await;
        let supervisor = self.clone();
        self.exec.enqueue(
            &key,
            exec::IntakeJob::heavy(
                Box::pin(async move {
                    supervisor.handle_control_msg(msg).await;
                }),
                routes,
                None,
            ),
        );
    }

    /// Pick the ordering key for a slow body: an existing pending route
    /// for any addressed id wins (merge onto the launch already in
    /// flight), then a managed session's canonical id (so commands
    /// addressed by its other aliases key the same), then the first
    /// addressed id.
    async fn slow_key_and_routes(&self, requested_ids: Vec<String>) -> (String, Vec<String>) {
        let mut ids: Vec<String> = Vec::new();
        for id in requested_ids {
            let id = id.trim().to_string();
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        let canonical: Vec<String> = {
            let state = self.state.lock().await;
            ids.iter()
                .filter_map(|id| state.resolve_session_id(id))
                .filter(|id| !ids.contains(id))
                .collect()
        };
        let key = ids
            .iter()
            .chain(canonical.iter())
            .find_map(|id| self.exec.route_key(id))
            .or_else(|| canonical.first().cloned())
            .or_else(|| ids.first().cloned())
            // Defensive: a request with no usable id at all still needs
            // an ordering domain; the arm will narrate its own failure.
            .unwrap_or_else(|| "unaddressed".to_string());
        let mut routes = ids;
        for id in canonical {
            if !routes.contains(&id) {
                routes.push(id);
            }
        }
        (key, routes)
    }

    pub(crate) async fn handle_control_msg(&self, msg: event::ControlMsg) {
        self.handle_control_msg_with_reservation(msg, None).await
    }

    /// The ControlMsg behavior match. `reserved` carries the session
    /// identity `dispatch_control_msg` minted at intake for a queued
    /// create body (None mints internally — the serial path direct
    /// callers and tests use); only the create-shaped arms consume it.
    pub(crate) async fn handle_control_msg_with_reservation(
        &self,
        msg: event::ControlMsg,
        reserved: Option<ReservedSessionLaunch>,
    ) {
        // Track HS3: the drain refusal gate — THE funnel every surface's
        // session-creating intent passes through (bus emitters: HTTP
        // routes, tunnel twins, MCP tools, peer delegation, the agenda
        // scheduler). The classification is `ControlMsg::creates_session`
        // (one declaration, Q5 derive pin); everything else — targeted
        // StartTask, follow-ups, steers, interrupts, approvals, sub-agent
        // spawns of running orchestrators — serves, because draining
        // exists to protect in-flight work. Uniform across caller
        // provenance (Q2 pin: local, peer, and hosted alike).
        if msg.creates_session() {
            if let Some(refusal) = self.drain_refusal_message() {
                self.loop_error(refusal);
                return;
            }
        }
        // The capacity admission gate (drain outranks it): additional-
        // session creates queue or refuse honestly while admissions are
        // deferred — over the resident bound, or under memory pressure.
        // Everything else serves; see capacity_gate.rs.
        let (msg, reserved) = match self.capacity_gate(msg, reserved).await {
            Some(admitted) => admitted,
            None => return,
        };
        match msg {
            event::ControlMsg::CreateSession {
                task,
                name,
                project_root,
                agent,
                agent_command,
                claude_model,
                claude_permission_mode,
                claude_effort,
                claude_auth_mode,
                kimi_model,
                kimi_thinking,
                kimi_permission_mode,
                kimi_allowed_tools,
                kimi_plan_mode,
                kimi_swarm_mode,
                agy_model,
                pi_model,
                pi_thinking,
                pi_allowed_tools,
                codex_model,
                codex_reasoning_effort,
                codex_sandbox,
                codex_approval_policy,
                codex_managed_context,
                codex_context_archive,
                codex_service_tier,
                dial,
                orchestrate,
                direct,
                reference_frame_ids,
                display_target,
                attachments,
                worktree,
                worktree_branch,
                hosted_lease_id,
            } => {
                let worktree_request =
                    worktree.unwrap_or(false).then_some(SessionWorktreeRequest {
                        branch: worktree_branch,
                    });
                // Bundle the one-shot launch config once; both the /fast
                // projection and the main create thread it through THE
                // shared launch path (start_new_session).
                let launch = event::AgentLaunchConfig {
                    agent,
                    agent_command,
                    claude_model,
                    claude_permission_mode,
                    claude_effort,
                    claude_auth_mode,
                    kimi_model,
                    kimi_thinking,
                    kimi_permission_mode,
                    kimi_allowed_tools,
                    kimi_plan_mode,
                    kimi_swarm_mode,
                    agy_model,
                    pi_model,
                    pi_thinking,
                    pi_allowed_tools,
                    codex_model,
                    codex_reasoning_effort,
                    codex_sandbox,
                    codex_approval_policy,
                    codex_managed_context,
                    codex_context_archive,
                    codex_service_tier,
                    dial,
                };
                if let Some(parsed) = parse_codex_slash_command(&task) {
                    match parsed {
                        Ok(command) if command.op == "fast" => {
                            let agent = match codex_fast_new_session_agent(launch.agent.as_deref())
                            {
                                Ok(agent) => Some(agent),
                                Err(message) => {
                                    self.loop_error(message);
                                    return;
                                }
                            };
                            if !reference_frame_ids.is_empty()
                                || display_target.is_some()
                                || !attachments.is_empty()
                            {
                                self.warn(
                                    "/fast creates an idle Codex session; attachments and display metadata were ignored",
                                );
                            }
                            let _ = self
                                .start_new_session(
                                    String::new(),
                                    name,
                                    project_root,
                                    codex_fast_launch(&launch, agent),
                                    orchestrate,
                                    direct,
                                    Vec::new(),
                                    None,
                                    Vec::new(),
                                    worktree_request,
                                    hosted_lease_id,
                                    reserved,
                                )
                                .await;
                            return;
                        }
                        Ok(_) | Err(_) => {}
                    }
                    if !reference_frame_ids.is_empty()
                        || display_target.is_some()
                        || !launch.is_empty()
                        || name.is_some()
                        || worktree_request.is_some()
                    {
                        self.warn(
                            "Slash command dropped new-session metadata; routing to active Codex session",
                        );
                    }
                    self.route_follow_up(None, task, direct, attachments, None)
                        .await;
                    return;
                }
                let _ = self
                    .start_new_session(
                        task,
                        name,
                        project_root,
                        launch,
                        orchestrate,
                        direct,
                        reference_frame_ids,
                        display_target,
                        attachments,
                        worktree_request,
                        hosted_lease_id,
                        reserved,
                    )
                    .await;
            }
            event::ControlMsg::StartTask {
                session_id: Some(session_id),
                task,
                direct,
                reference_frame_ids,
                display_target,
                attachments,
                follow_up_id,
                launch_config,
                ..
            } => {
                if !reference_frame_ids.is_empty() || display_target.is_some() {
                    self.warn(&format!(
                        "Targeted StartTask for {} dropped reference frame/display metadata; routing text as follow-up",
                        short_session(&session_id)
                    ));
                }
                // Launch config is create-time only: a targeted StartTask
                // routes into an existing session whose config latched at
                // spawn, so silently honoring it would lie.
                if !launch_config.is_empty() {
                    self.warn(&format!(
                        "Targeted StartTask for {} dropped agent launch config; it applies only when creating a session",
                        short_session(&session_id)
                    ));
                }
                self.route_follow_up(Some(session_id), task, direct, attachments, follow_up_id)
                    .await;
            }
            event::ControlMsg::StartTask {
                session_id: None,
                task,
                orchestrate,
                direct,
                project_root,
                reference_frame_ids,
                display_target,
                attachments,
                follow_up_id: _,
                delegation_id,
                session_name,
                launch_config,
            } => {
                // Peer-delegation dedup: the delegating daemon re-sends
                // the same delegation_id after a connection drop
                // (at-least-once delivery). An id this supervisor
                // already dispatched re-acks with the ORIGINAL session
                // identity instead of starting a duplicate task.
                if let Some(id) = delegation_id.as_deref() {
                    let already = self.state.lock().await.recorded_delegation_session(id);
                    if let Some(session_id) = already {
                        self.info(&format!(
                            "Duplicate peer delegation {} re-acknowledged as session {}",
                            id,
                            short_session(&session_id)
                        ));
                        self.config.bus.send(AppEvent::TaskReceived {
                            delegation_id: id.to_string(),
                            session_id,
                        });
                        return;
                    }
                }
                if let Some(parsed) = parse_codex_slash_command(&task) {
                    match parsed {
                        Ok(command) if command.op == "fast" => {
                            let agent = match codex_fast_new_session_agent(
                                launch_config.agent.as_deref(),
                            ) {
                                Ok(agent) => Some(agent),
                                Err(message) => {
                                    self.loop_error(message);
                                    return;
                                }
                            };
                            if !reference_frame_ids.is_empty()
                                || display_target.is_some()
                                || !attachments.is_empty()
                            {
                                self.warn(
                                    "/fast creates an idle Codex session; attachments and display metadata were ignored",
                                );
                            }
                            let started = self
                                .start_new_session(
                                    String::new(),
                                    session_name,
                                    project_root,
                                    codex_fast_launch(&launch_config, agent),
                                    orchestrate,
                                    direct,
                                    Vec::new(),
                                    None,
                                    Vec::new(),
                                    None,
                                    None,
                                    reserved,
                                )
                                .await;
                            if let (Some(id), Some(session_id)) =
                                (delegation_id.as_deref(), started.as_deref())
                            {
                                self.acknowledge_delegation(id, session_id).await;
                            }
                            return;
                        }
                        Ok(_) | Err(_) => {}
                    }
                    if !reference_frame_ids.is_empty()
                        || display_target.is_some()
                        || !launch_config.is_empty()
                    {
                        self.warn(
                            "Slash command dropped reference frame/display metadata; routing to active Codex session",
                        );
                    }
                    // Slash commands route as follow-ups into an existing
                    // session — there is no fresh dispatch identity to
                    // acknowledge, so a delegated slash command is NOT
                    // acked and the delegating side reports its
                    // fire-and-forget fallback after the grace window.
                    self.route_follow_up(None, task, direct, attachments, None)
                        .await;
                    return;
                }
                // The create-shaped StartTask threads its launch config
                // — and its optional source-derived session name — through
                // the SAME path CreateSession uses: the agenda's
                // scheduled/start-now spawns, ctl task, and peer
                // delegations all get the identical resolution chain and
                // recorded launch provenance. The name only ever seeds a
                // FRESH session (a duplicate delegation re-acks above
                // without re-launching), so an owner rename is never
                // overwritten by a redelivery.
                let started = self
                    .start_new_session(
                        task,
                        session_name,
                        project_root,
                        launch_config,
                        orchestrate,
                        direct,
                        reference_frame_ids,
                        display_target,
                        attachments,
                        None,
                        None,
                        reserved,
                    )
                    .await;
                // Acknowledge acceptance only once the task is actually
                // dispatched (start_new_session returned the launched
                // session): the receipt means "running here as this
                // session", never "frame parsed". Failed launches return
                // None and stay unacked — the delegating side reports
                // the delegation unconfirmed instead of pointing at a
                // session that never existed.
                if let (Some(id), Some(session_id)) = (delegation_id.as_deref(), started.as_deref())
                {
                    self.acknowledge_delegation(id, session_id).await;
                }
            }
            event::ControlMsg::SpawnSubAgent {
                session_id,
                task,
                name,
                role,
                agent,
                worktree,
            } => {
                self.delegate_sub_agent(session_id, task, name, role, agent, worktree)
                    .await;
            }
            event::ControlMsg::ResumeSession {
                source,
                session_id,
                resume_id,
                project_root,
                task,
                direct,
                attachments,
                fork,
                relationship_kind,
                auto_attach,
                agent_command,
                codex_sandbox,
                codex_approval_policy,
                codex_managed_context,
                codex_context_archive,
            } => {
                self.resume_session(
                    source,
                    session_id,
                    resume_id,
                    project_root,
                    task,
                    direct,
                    attachments,
                    fork,
                    relationship_kind,
                    LaunchOverrides {
                        agent_command,
                        codex_sandbox,
                        codex_approval_policy,
                        codex_managed_context,
                        codex_context_archive,
                        ..Default::default()
                    },
                    false,
                    auto_attach,
                )
                .await;
            }
            event::ControlMsg::ForkSessionAtAnchor {
                source,
                session_id,
                resume_id,
                anchor,
                name,
                task,
                project_root,
                request_id,
            } => {
                self.fork_session_at_anchor(
                    source,
                    session_id,
                    resume_id,
                    anchor,
                    name,
                    task,
                    project_root,
                    request_id,
                )
                .await;
            }
            event::ControlMsg::StopSession { session_id } => {
                self.stop_managed_session(Some(session_id), "stopped by user")
                    .await;
            }
            event::ControlMsg::ReloadCredentials { session_id } => {
                self.route_reload_credentials(session_id).await;
            }
            event::ControlMsg::ReloadCredentialsAll { source } => {
                self.route_reload_credentials_all(source).await;
            }
            event::ControlMsg::RestartSession {
                source,
                session_id,
                resume_id,
                project_root,
                task,
                direct,
                attachments,
                agent_command,
                codex_sandbox,
                codex_approval_policy,
                codex_managed_context,
                codex_context_archive,
                claude_model,
                claude_permission_mode,
                claude_allowed_tools,
                claude_effort,
                claude_auth_mode,
                kimi_model,
                kimi_thinking,
                kimi_permission_mode,
                kimi_allowed_tools,
                kimi_plan_mode,
                kimi_swarm_mode,
                pi_model,
                pi_thinking,
                pi_allowed_tools,
            } => {
                self.restart_session(
                    source,
                    session_id,
                    resume_id,
                    project_root,
                    task,
                    direct,
                    attachments,
                    LaunchOverrides {
                        agent_command,
                        codex_sandbox,
                        codex_approval_policy,
                        codex_managed_context,
                        codex_context_archive,
                        claude_model,
                        claude_permission_mode,
                        claude_allowed_tools,
                        claude_effort,
                        claude_auth_mode,
                        kimi_model,
                        kimi_thinking,
                        kimi_permission_mode,
                        kimi_allowed_tools,
                        kimi_plan_mode,
                        kimi_swarm_mode,
                        pi_model,
                        pi_thinking,
                        pi_allowed_tools,
                        ..Default::default()
                    },
                )
                .await;
            }
            event::ControlMsg::FollowUp {
                session_id,
                text,
                direct,
                follow_up_id,
            } => {
                self.route_follow_up(session_id, text, direct, vec![], follow_up_id)
                    .await;
            }
            event::ControlMsg::EditUserMessage {
                session_id,
                source,
                resume_id,
                project_root,
                direct,
                user_turn_index,
                user_turn_revision,
                original_text,
                text,
                attachments,
            } => {
                self.route_edit_user_message(
                    session_id,
                    source,
                    resume_id,
                    project_root,
                    direct,
                    user_turn_index,
                    user_turn_revision,
                    original_text,
                    text,
                    attachments,
                )
                .await;
            }
            event::ControlMsg::Interrupt {
                session_id,
                expected_turn: _,
            } => {
                self.route_interrupt(session_id).await;
            }
            event::ControlMsg::Steer {
                session_id,
                text,
                id,
                attachments,
            } => {
                self.route_steer(session_id, text, id, attachments).await;
            }
            event::ControlMsg::CancelSteer {
                session_id,
                id,
                reason,
            } => {
                self.route_cancel_steer(session_id, id, reason).await;
            }
            event::ControlMsg::CancelFollowUp {
                session_id,
                id,
                reason,
            } => {
                self.route_cancel_follow_up(session_id, id, reason).await;
            }
            event::ControlMsg::Approve { session_id, id } => {
                self.resolve_approval(session_id, id, event::ApprovalResponse::Approve, "approve")
                    .await;
            }
            event::ControlMsg::Deny { session_id, id } => {
                self.resolve_approval(session_id, id, event::ApprovalResponse::Deny, "deny")
                    .await;
            }
            event::ControlMsg::Skip { session_id, id } => {
                self.resolve_approval(session_id, id, event::ApprovalResponse::Skip, "skip")
                    .await;
            }
            event::ControlMsg::ApproveAll { session_id, id } => {
                self.resolve_approval(
                    session_id,
                    id,
                    event::ApprovalResponse::ApproveAll,
                    "approve_all",
                )
                .await;
            }
            event::ControlMsg::AnswerQuestion {
                session_id,
                id,
                answers,
                // Structured selections/follow-ups/annotations serve the
                // MCP ask waiter's per-question result; the supervisor's
                // registry answer channel speaks the joined-answers map
                // only (external backends have no protocol slot for them).
                selections: _,
                followups: _,
                annotations: _,
            } => {
                self.resolve_approval(
                    session_id,
                    id,
                    event::ApprovalResponse::Answer { answers },
                    "answer",
                )
                .await;
            }
            event::ControlMsg::RenameSession {
                session_id,
                backend_session_id,
                source,
                name,
            } => {
                self.rename_session(session_id, backend_session_id, source, name)
                    .await;
            }
            event::ControlMsg::ConfigureSessionAgent {
                session_id,
                request_id,
                source,
                backend_session_id,
                intendant_session_id,
                agent_command,
                codex_sandbox,
                codex_approval_policy,
                codex_managed_context,
                codex_context_archive,
                claude_model,
                claude_permission_mode,
                claude_allowed_tools,
                claude_effort,
                claude_auth_mode,
                kimi_model,
                kimi_thinking,
                kimi_permission_mode,
                kimi_allowed_tools,
                kimi_plan_mode,
                kimi_swarm_mode,
                pi_model,
                pi_thinking,
                pi_allowed_tools,
            } => {
                self.configure_session_agent(
                    session_id,
                    request_id,
                    source,
                    backend_session_id,
                    intendant_session_id,
                    LaunchOverrides {
                        agent_command,
                        codex_sandbox,
                        codex_approval_policy,
                        codex_managed_context,
                        codex_context_archive,
                        claude_model,
                        claude_permission_mode,
                        claude_allowed_tools,
                        claude_effort,
                        claude_auth_mode,
                        kimi_model,
                        kimi_thinking,
                        kimi_permission_mode,
                        kimi_allowed_tools,
                        kimi_plan_mode,
                        kimi_swarm_mode,
                        pi_model,
                        pi_thinking,
                        pi_allowed_tools,
                        ..Default::default()
                    },
                )
                .await;
            }
            event::ControlMsg::CodexThreadAction {
                session_id,
                op,
                params,
                origin,
            } => {
                if self
                    .route_kimi_subagent_thread_action(session_id.as_deref(), &op, params, origin)
                    .await
                {
                    return;
                }
                self.report_unattached_codex_thread_action(session_id, op)
                    .await;
            }
            _ => {}
        }
    }

    /// Record an accepted peer delegation in the dedup ledger and
    /// broadcast the delivery receipt (`AppEvent::TaskReceived` →
    /// `OutboundEvent::TaskReceived` on every connected client,
    /// including the delegating daemon's federation transport).
    /// Duplicate deliveries are answered at the dispatch site via
    /// [`SupervisorState::recorded_delegation_session`] without
    /// re-recording.
    pub(crate) async fn acknowledge_delegation(&self, delegation_id: &str, session_id: &str) {
        self.state
            .lock()
            .await
            .record_delegation(delegation_id, session_id);
        self.info(&format!(
            "Accepted peer delegation {} as session {}",
            delegation_id,
            short_session(session_id)
        ));
        self.config.bus.send(AppEvent::TaskReceived {
            delegation_id: delegation_id.to_string(),
            session_id: session_id.to_string(),
        });
    }

    pub(crate) async fn should_handle_session_control(&self, msg: &event::ControlMsg) -> bool {
        match msg {
            event::ControlMsg::CreateSession { .. } => true,
            // Always claimed so an unmanaged parent gets an explicit
            // "Delegate failed" instead of a silently dropped message.
            event::ControlMsg::SpawnSubAgent { .. } => true,
            event::ControlMsg::ResumeSession { .. } => true,
            event::ControlMsg::RestartSession { .. } => true,
            // The foreground/headless resume listener does not register the
            // startup session in its own supervisor state. Anchor forks are
            // nevertheless self-resolving from persisted backend history and
            // activate a fresh managed child, just like ResumeSession.
            event::ControlMsg::ForkSessionAtAnchor { .. } => true,
            event::ControlMsg::StopSession { .. } => true,
            event::ControlMsg::RenameSession { .. } => true,
            event::ControlMsg::ConfigureSessionAgent { .. } => true,
            event::ControlMsg::CodexThreadAction { .. } => true,
            msg if control_msg_can_attach_unmanaged_session(msg) => true,
            _ => {
                if let Some(session_id) = control_target_session_id(msg) {
                    // A pending launch route counts as "managed": the
                    // session's create/resume body is still executing off
                    // the intake loop, and the command must defer behind
                    // it rather than be skipped here.
                    self.session_is_managed(session_id).await || self.exec.has_route(session_id)
                } else {
                    false
                }
            }
        }
    }

    pub(crate) async fn report_unattached_codex_thread_action(
        &self,
        session_id: Option<String>,
        op: String,
    ) {
        let Some(target_id) = session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return;
        };

        let failure = {
            let state = self.state.lock().await;
            let unattached = || {
                Some(format!(
                    "target session {} is not attached to this daemon; attach it before /{}",
                    short_session(target_id),
                    op
                ))
            };
            // A live loop advertised this exact op for this session (e.g.
            // the native presence loop's goal* family): it answers; a
            // failure here would race a real result.
            let op_advertised = |id: &str| {
                state
                    .advertised_thread_actions
                    .get(id)
                    .is_some_and(|ops| ops.contains(&op))
            };
            if op_advertised(target_id) {
                None
            } else {
                match state.resolve_session_id(target_id) {
                    Some(managed_id) if op_advertised(&managed_id) => None,
                    Some(managed_id) => match state.sessions.get(&managed_id) {
                        // Any live external backend: the owning drain dispatches
                        // (and answers) the action — stay silent here.
                        Some(session)
                            if external_agent::AgentBackend::from_str_loose(&session.source)
                                .is_some() =>
                        {
                            None
                        }
                        Some(session) => Some(format!(
                            "target session {} is a {} session that does not advertise /{} — thread actions need a loop that answers them",
                            short_session(target_id),
                            session.source,
                            op
                        )),
                        None => unattached(),
                    },
                    // Not supervisor-managed, but a live session on this bus
                    // announced this id (e.g. the CLI main loop's own agent):
                    // its drain answers; a failure here would race a real result.
                    None if state.known_external_sessions.contains(target_id) => None,
                    None => unattached(),
                }
            }
        };

        if let Some(message) = failure {
            self.config.bus.send(AppEvent::CodexThreadActionResult {
                session_id,
                action: op,
                success: false,
                message,
                record_id: None,
            });
        }
    }

    /// Direct dashboard/control-plane thread actions are first republished
    /// with the child id as their event target. A Kimi native subagent is
    /// not an independently drained session, so that event cannot reach
    /// the parent-owned adapter. Re-emit the child-safe operation against
    /// the managed parent with the child id embedded in params.
    ///
    /// Side threads are deliberately excluded: the external drain already
    /// tracks them in its live side-thread map, so the original event is
    /// routable and republishing it here would execute it twice.
    async fn route_kimi_subagent_thread_action(
        &self,
        requested_id: Option<&str>,
        op: &str,
        params: serde_json::Value,
        origin: Option<String>,
    ) -> bool {
        let Some(requested_id) = requested_id
            .map(str::trim)
            .filter(|requested_id| !requested_id.is_empty())
        else {
            return false;
        };
        let route = {
            let state = self.state.lock().await;
            let Some(relation) = state.related_sessions.get(requested_id) else {
                return false;
            };
            if relation.relationship != "subagent" {
                return false;
            }
            let Some(parent) = state.sessions.get(&relation.parent_session_id) else {
                return false;
            };
            if external_agent::AgentBackend::from_str_loose(&parent.source)
                != Some(external_agent::AgentBackend::Kimi)
            {
                return false;
            }
            relation.parent_session_id.clone()
        };

        if !kimi_child_thread_action_allowed(op, "subagent") {
            self.config.bus.send(AppEvent::CodexThreadActionResult {
                session_id: Some(requested_id.to_string()),
                action: op.to_string(),
                success: false,
                message: format!(
                    "Kimi subagent session {} does not support /{}; use the parent session instead",
                    short_session(requested_id),
                    op
                ),
                record_id: None,
            });
            return true;
        }

        self.config.bus.send(AppEvent::CodexThreadActionRequested {
            request_id: uuid::Uuid::new_v4().simple().to_string(),
            session_id: Some(route),
            action: op.to_string(),
            params: thread_action_params_with_thread_id(op, params, Some(requested_id)),
            origin,
        });
        true
    }
}

pub(crate) fn control_target_session_id(msg: &event::ControlMsg) -> Option<&str> {
    match msg {
        event::ControlMsg::Status { session_id }
        | event::ControlMsg::Approve { session_id, .. }
        | event::ControlMsg::Deny { session_id, .. }
        | event::ControlMsg::Skip { session_id, .. }
        | event::ControlMsg::ApproveAll { session_id, .. }
        | event::ControlMsg::AnswerQuestion { session_id, .. }
        | event::ControlMsg::HoldQuestion { session_id, .. }
        | event::ControlMsg::Interrupt { session_id, .. }
        | event::ControlMsg::Steer { session_id, .. }
        | event::ControlMsg::CancelSteer { session_id, .. }
        | event::ControlMsg::StartTask { session_id, .. }
        | event::ControlMsg::EditUserMessage { session_id, .. }
        | event::ControlMsg::FollowUp { session_id, .. }
        | event::ControlMsg::CancelFollowUp { session_id, .. } => session_id.as_deref(),
        event::ControlMsg::RenameSession { session_id, .. } => Some(session_id.as_str()),
        event::ControlMsg::ConfigureSessionAgent { session_id, .. } => Some(session_id.as_str()),
        event::ControlMsg::SpawnSubAgent { session_id, .. } => Some(session_id.as_str()),
        event::ControlMsg::StopSession { session_id } => Some(session_id.as_str()),
        event::ControlMsg::ResumeSession { .. } | event::ControlMsg::RestartSession { .. } => None,
        _ => None,
    }
}

pub(crate) fn control_msg_can_attach_unmanaged_session(msg: &event::ControlMsg) -> bool {
    match msg {
        event::ControlMsg::EditUserMessage {
            source: Some(source),
            ..
        } => external_agent::AgentBackend::from_str_loose(source)
            .is_some_and(|backend| backend.supports_user_message_rewind()),
        _ => false,
    }
}
