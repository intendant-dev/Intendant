//! Sub-agent delegation: the running-children count, dashboard/native
//! delegation entry points, and the worktree-aware sub-agent session
//! starter.

use super::*;

fn delegate_backend(agent: Option<&str>) -> Result<Option<external_agent::AgentBackend>, String> {
    match agent.map(str::trim).unwrap_or("internal") {
        "internal" | "" | "intendant" => Ok(None),
        value => external_agent::AgentBackend::from_str_loose(value)
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "unknown sub-agent backend `{value}`; use internal, codex, claude-code, kimi, or pi"
                )
            }),
    }
}

impl SessionSupervisor {
    /// Count of still-running sub-agent children of `parent_session_id`.
    pub(crate) async fn running_sub_agent_children(&self, parent_session_id: &str) -> usize {
        let state = self.state.lock().await;
        state
            .related_sessions
            .iter()
            .filter(|(child, rel)| {
                rel.relationship == "subagent"
                    && rel.parent_session_id == parent_session_id
                    && state.sessions.contains_key(child.as_str())
            })
            .count()
    }

    /// Dashboard "delegate" action (`ControlMsg::SpawnSubAgent`): spawn a
    /// sub-agent under a managed native session on the user's behalf. The
    /// child lands in the same children registry the parent's
    /// wait_sub_agents tool reads, and the parent is woken with a
    /// notification follow-up so the model knows the delegation happened
    /// and can collect the result exactly like one of its own spawns.
    pub(crate) async fn delegate_sub_agent(
        &self,
        parent_session_id: String,
        task: String,
        name: Option<String>,
        role: Option<String>,
        agent: Option<String>,
        worktree: Option<bool>,
    ) {
        let parent = {
            let state = self.state.lock().await;
            state.resolve_session_id(&parent_session_id).map(|id| {
                let session = state
                    .sessions
                    .get(&id)
                    .expect("resolve_session_id returns live keys");
                (
                    id.clone(),
                    session.project_root.clone(),
                    session.depth,
                    session.sub_agent_children.clone(),
                )
            })
        };
        let Some((parent_id, parent_root, parent_depth, children)) = parent else {
            self.loop_error(format!(
                "Delegate failed: session {} is not managed by this daemon",
                short_session(&parent_session_id)
            ));
            return;
        };
        let Some(children) = children else {
            self.loop_error(format!(
                "Delegate failed: session {} runs an external agent, which manages its \
                 own sub-agents — send it a follow-up asking it to delegate instead",
                short_session(&parent_id)
            ));
            return;
        };
        let backend = match delegate_backend(agent.as_deref()) {
            Ok(backend) => backend,
            Err(error) => {
                self.loop_error(format!("Delegate failed: {error}"));
                return;
            }
        };
        let parent_project = match Project::from_root(parent_root) {
            Ok(project) => project,
            Err(e) => {
                self.loop_error(format!("Delegate failed: parent project load failed: {e}"));
                return;
            }
        };
        let params = SubAgentSpawnParams {
            task: task.clone(),
            role: sub_agent::SubAgentRole::from_str(
                role.as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .unwrap_or("worker"),
            ),
            system_prompt: None,
            backend,
            worktree: worktree.unwrap_or(false),
            name,
        };
        let started = match self
            .start_sub_agent_session(&parent_id, &parent_project, parent_depth, params)
            .await
        {
            Ok(started) => started,
            Err(e) => {
                self.loop_error(format!("Delegate failed: {e}"));
                return;
            }
        };
        {
            let mut children = children.lock().unwrap_or_else(|e| e.into_inner());
            children.insert(
                started.child_session_id.clone(),
                SubAgentChild {
                    name: started.child_name.clone(),
                    rx: Some(started.completion_rx),
                    completed: None,
                    delivered: false,
                },
            );
        }
        self.config.bus.send(AppEvent::LogEntry {
            session_id: Some(parent_id.clone()),
            level: "info".to_string(),
            source: "session-supervisor".to_string(),
            content: format!(
                "Delegated sub-agent {} (session {}) under session {}",
                started.child_name,
                short_session(&started.child_session_id),
                short_session(&parent_id)
            ),
            turn: None,
        });
        let mut notice = format!(
            "[dashboard] The user delegated a task to a new sub-agent of this session:\n\
             - name: {}\n- child_session_id: {}\n- task: {}",
            started.child_name, started.child_session_id, task
        );
        if let Some(path) = &started.worktree_path {
            notice.push_str(&format!("\n- worktree: {}", path.display()));
        }
        notice.push_str(
            "\nIt is already running as its own supervised session. Collect its result \
             with wait_sub_agents when you need it and fold it into your work.",
        );
        self.route_follow_up(Some(parent_id), notice, None, Vec::new(), None)
            .await;
    }

    /// Spawn a supervised child session on behalf of `parent_session_id`
    /// (the spawn_sub_agent tool). The child is a full managed session —
    /// dashboard row, approvals, steering, lineage — linked to its parent
    /// with the same "subagent" relationship Codex-spawned children get.
    /// Returns the child's identity plus a receiver that resolves with the
    /// child's terminal result.
    ///
    /// Returns a boxed future (not an `async fn`) to break the opaque-type
    /// cycle: this future contains `spawn_agent_session`, whose child loop's
    /// spawn_sub_agent handler calls back into this method.
    pub fn start_sub_agent_session<'a>(
        &'a self,
        parent_session_id: &'a str,
        parent_project: &'a Project,
        parent_depth: usize,
        params: SubAgentSpawnParams,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SubAgentSpawnStarted, String>> + Send + 'a>,
    > {
        Box::pin(self.start_sub_agent_session_inner(
            parent_session_id,
            parent_project,
            parent_depth,
            params,
        ))
    }

    pub(crate) async fn start_sub_agent_session_inner(
        &self,
        parent_session_id: &str,
        parent_project: &Project,
        parent_depth: usize,
        params: SubAgentSpawnParams,
    ) -> Result<SubAgentSpawnStarted, String> {
        let child_depth = parent_depth.saturating_add(1);
        if child_depth > MAX_SUB_AGENT_DEPTH {
            return Err(format!(
                "sub-agent depth cap reached: this session is already {parent_depth} delegation \
                 level(s) below the root and cannot spawn further sub-agents. Do the task \
                 yourself and report with submit_result."
            ));
        }
        let cap = parent_project
            .config
            .orchestrator
            .max_parallel_agents
            .unwrap_or(DEFAULT_MAX_PARALLEL_SUB_AGENTS)
            .max(1);
        let running = self.running_sub_agent_children(parent_session_id).await;
        if running >= cap {
            return Err(format!(
                "sub-agent cap reached: {running} of {cap} children of this session are still \
                 running. Call wait_sub_agents to collect one before spawning more \
                 (cap: [orchestrator] max_parallel_agents)."
            ));
        }
        // Capacity gate: a sub-agent is an additional resident session,
        // and this lane answers its caller synchronously — an honest
        // refusal the parent can adapt to (do the work itself, wait, or
        // retry when headroom returns), never a silent queue.
        if let Some(controller) = self.config.capacity.as_ref() {
            let resident = self.state.lock().await.sessions.len();
            if let crate::capacity::AdmissionCheck::Gate {
                stage,
                reasons,
                bound,
                resident,
                queued,
            } = controller.admission_check(resident)
            {
                return Err(crate::capacity::refusal_text(
                    "sub-agent spawn",
                    stage,
                    &reasons,
                    resident,
                    bound,
                    queued,
                ));
            }
        }
        if params.task.trim().is_empty() {
            return Err("sub-agent task must not be empty".to_string());
        }

        let session_name = normalize_session_name_option(params.name.as_deref())
            .map_err(|e| format!("invalid sub-agent name: {e}"))?;

        let log_dir = session_log::SessionLog::resolve_path_in_home(&self.logs_home(), None);
        let session_log = session_log::SessionLog::open(log_dir.clone())
            .map(|log| Arc::new(std::sync::Mutex::new(log)))
            .map_err(|e| format!("sub-agent session log failed: {e}"))?;
        let child_session_id = session_log
            .lock()
            .map(|log| log.session_id().to_string())
            .unwrap_or_else(|_| path_file_name(&log_dir));
        let child_name = session_name.clone().unwrap_or_else(|| {
            format!(
                "{}-{}",
                params.role.as_str(),
                short_session(&child_session_id)
            )
        });

        // Worktree isolation: branch off the parent project's HEAD, same
        // machinery fission branches use. `git worktree add` materializes a
        // full checkout, so it runs on the blocking pool (worker not
        // pinned; a panic fails this spawn, not the caller's task) under
        // the daemon-wide git-ops bound.
        let worktree_path = if params.worktree {
            let permit = worktree::git_ops_semaphore()
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| format!("worktree git-ops slot unavailable: {e}"))?;
            let blocking_root = parent_project.root.clone();
            let branch = format!("subagent-{}", short_session(&child_session_id));
            let wt = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                worktree::create(&blocking_root, &branch, "HEAD")
            })
            .await
            .map_err(|e| format!("sub-agent worktree task failed: {e}"))?
            .map_err(|e| format!("sub-agent worktree creation failed: {e}"))?;
            Some(wt.path)
        } else {
            None
        };
        let child_root = worktree_path
            .clone()
            .unwrap_or_else(|| parent_project.root.clone());
        let project = Project::from_root(child_root)
            .map_err(|e| format!("sub-agent project load failed: {e}"))?;
        let project = self
            .project_with_runtime_config(project.root.clone(), params.backend.as_ref())
            .await
            .map_err(|e| format!("sub-agent project load failed: {e}"))?;
        let mut codex_home = None;
        if let Some(backend) = params.backend.as_ref() {
            let config = crate::session_config::from_project(backend, &project);
            if matches!(backend, external_agent::AgentBackend::Codex) {
                codex_home = config.codex_home.clone();
            }
            if let Err(e) = crate::session_config::write_log_dir_config(&log_dir, &config) {
                self.warn(&format!(
                    "Session launch config was not persisted for sub-agent {}: {}",
                    short_session(&child_session_id),
                    e
                ));
            }
        }

        write_session_meta(
            &session_log,
            &project.root,
            Some(params.task.as_str()),
            session_name.as_deref(),
        );

        // Record the parent link before the child runs: synchronously in
        // supervisor state (the spawn cap counts it), in the child's own
        // session log (relationship rehydration on daemon restart reads
        // from there), and on the bus for frontends — the same
        // "subagent" relationship kind Codex children use, so the
        // dashboard treats both identically.
        {
            let mut state = self.state.lock().await;
            state.apply_related_session(parent_session_id, &child_session_id, "subagent");
        }
        slog(&session_log, |l| {
            l.session_relationship(parent_session_id, &child_session_id, "subagent", false);
        });
        self.config.bus.send(AppEvent::SessionRelationship {
            parent_session_id: parent_session_id.to_string(),
            child_session_id: child_session_id.clone(),
            relationship: "subagent".to_string(),
            ephemeral: false,
        });

        let emit_session_started_after_identity = params.backend.is_some();
        if !emit_session_started_after_identity {
            self.config.bus.send(AppEvent::SessionStarted {
                session_id: child_session_id.clone(),
                task: Some(params.task.clone()),
            });
        }
        emit_task_dispatched_log(&self.config.bus, &session_log, &params.task, 0);

        let (completion_tx, completion_rx) = oneshot::channel();
        let wiring = SubAgentWiring {
            completion_tx,
            submitted_result: Arc::new(std::sync::Mutex::new(None)),
            child_name: child_name.clone(),
            role: params.role,
            system_prompt: params.system_prompt,
            depth: child_depth,
        };
        let source = params
            .backend
            .as_ref()
            .map(|b| b.as_short_str().to_string())
            .unwrap_or_else(|| "intendant".to_string());
        self.spawn_agent_session(
            child_session_id.clone(),
            source,
            params.task,
            project,
            session_log,
            log_dir,
            params.backend,
            true,
            UserAttachments::default(),
            session_name,
            None,
            None,
            emit_session_started_after_identity,
            None,
            None,
            codex_home,
            Some(wiring),
        )
        .await;

        Ok(SubAgentSpawnStarted {
            child_session_id,
            child_name,
            worktree_path,
            completion_rx,
        })
    }
}
