//! Codex thread actions and their prompt/goal vocabulary: compact, fork,
//! side threads, rollback, review, thread naming, and the goal CRUD methods,
//! plus the managed-context/side-prompt developer-instruction builders and
//! goal formatting helpers they lean on.

use super::*;

/// Codex-specific thread-action helpers. Each wraps one of Codex's app-server
/// JSON-RPC methods (`thread/compact/start`, `thread/fork`, `thread/inject_items`,
/// `thread/rollback`, `review/start`, `thread/name/set`, `thread/goal/*`, `memory/reset`) with the
/// `threadId` lookup boilerplate where the upstream method requires it.
/// All return a short human-readable status string on success for the
/// dashboard toast.
impl CodexAgent {
    pub(crate) async fn require_active_thread(&self) -> Result<String, CallerError> {
        let guard = self.active_thread_id.lock().await;
        guard
            .clone()
            .ok_or_else(|| CallerError::ExternalAgent("no active Codex thread".into()))
    }

    pub(crate) async fn thread_id_for_action(
        &self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        if let Some(thread_id) = extract_thread_id(params) {
            Ok(thread_id)
        } else {
            self.require_active_thread().await
        }
    }

    pub(crate) async fn ensure_thread_action_allowed(
        &self,
        op: &str,
        params: &serde_json::Value,
    ) -> Result<(), CallerError> {
        if matches!(op, "side-close" | "side_close") {
            return Ok(());
        }
        let thread_id = match extract_thread_id(params) {
            Some(thread_id) => Some(thread_id),
            None if matches!(op, "memory-reset" | "memory_reset") => None,
            None => self.active_thread_id.lock().await.clone(),
        };
        let Some(thread_id) = thread_id else {
            return Ok(());
        };
        let side_threads = self.side_threads.lock().await;
        if let Some(parent_thread_id) = side_threads.get(&thread_id) {
            return Err(CallerError::ExternalAgent(format!(
                "cannot /{} a /side conversation {}; use the parent thread {} instead",
                op, thread_id, parent_thread_id
            )));
        }
        Ok(())
    }

    pub(super) async fn dispatch_thread_action(
        &mut self,
        op: &str,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        self.ensure_thread_action_allowed(op, params).await?;
        match op {
            "compact" => self.compact_thread(params).await,
            "fork" => {
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                self.fork_thread(params, name).await
            }
            "side" | "btw" => self.start_side_thread(params).await,
            "side-close" | "side_close" => self.close_side_thread(params).await,
            "undo" => {
                let turns = params.get("turns").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                self.rollback_turns_inner(params, turns).await
            }
            "rewind-anchor" | "rewind_anchor" | "rewind-to-item" | "rewind_to_item"
            | "rollback-anchor" | "rollback_anchor" | "rollback-to-item" | "rollback_to_item" => {
                // Enforce the managed-context capability at the backend, matching
                // `supports_item_anchor_rewind`, so no dispatch route can perform an
                // item-anchor rollback when managed context is disabled.
                if !self.managed_context {
                    return Err(CallerError::ExternalAgent(format!(
                        "/{op} item-anchor rewind requires Codex managed-context mode"
                    )));
                }
                self.rollback_anchor_inner(params).await
            }
            "review" => {
                let prompt = params
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                self.start_review(params, prompt).await
            }
            "rename" | "name-set" | "name_set" | "thread-name-set" | "thread_name_set" => {
                self.set_thread_name(params).await
            }
            "goal" | "goal-set" | "goal-edit" | "goal_get" | "goal-get" | "goal-status" => {
                self.dispatch_goal_action(op, params).await
            }
            "goal-clear" | "goal_clear" => self.clear_goal(params).await,
            "goal-pause" | "goal_pause" => self.update_goal_status(params, "paused").await,
            "goal-resume" | "goal_resume" => self.update_goal_status(params, "active").await,
            "goal-complete" | "goal_complete" => self.update_goal_status(params, "complete").await,
            "goal-budget-limited" | "goal_budget_limited" => {
                self.update_goal_status(params, "budgetLimited").await
            }
            "memory-reset" | "memory_reset" => self.reset_memory().await,
            "fast" => Ok(self.toggle_fast_service_tier()),
            other => Err(CallerError::ExternalAgent(format!(
                "unsupported Codex thread action: /{}",
                other
            ))),
        }
    }

    pub(crate) async fn compact_thread(
        &mut self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let thread_id = self.thread_id_for_action(params).await?;
        let params = serde_json::json!({ "threadId": thread_id });
        let _ = self
            .send_request("thread/compact/start", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/compact/start: {e}")))?;
        Ok("conversation compaction started".to_string())
    }

    pub(crate) async fn fork_thread(
        &mut self,
        params: &serde_json::Value,
        name: Option<String>,
    ) -> Result<String, CallerError> {
        let thread_id = self.thread_id_for_action(params).await?;
        let mut obj = serde_json::Map::new();
        obj.insert("threadId".into(), serde_json::Value::String(thread_id));
        if let Some(n) = name.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert(
                "name".into(),
                serde_json::Value::String(n.trim().to_string()),
            );
        }
        self.insert_service_tier_override(&mut obj);
        let response = self
            .send_request("thread/fork", Some(serde_json::Value::Object(obj)))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/fork: {e}")))?;
        let new_id = response
            .pointer("/thread/id")
            .and_then(|v| v.as_str())
            .or_else(|| response.pointer("/threadId").and_then(|v| v.as_str()))
            .unwrap_or("(unknown)");
        // Do not retarget this running agent here. The dashboard control
        // plane attaches the forked thread as its own managed session so the
        // parent thread remains controllable from its original window.
        Ok(format!("forked into thread {}", new_id))
    }

    pub(crate) async fn start_side_thread(
        &mut self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let parent_thread_id = self.thread_id_for_action(params).await?;
        let prompt = side_prompt_from_params(params)?;

        let developer_instructions = self.effective_side_developer_instructions().await;
        let fork_params = self.side_fork_params(&parent_thread_id, developer_instructions);
        let fork_response = self
            .send_request("thread/fork", Some(fork_params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/fork: {e}")))?;
        let child_thread_id = extract_thread_id(&fork_response).ok_or_else(|| {
            CallerError::ExternalAgent("thread/fork response missing thread id".into())
        })?;

        let inject_params = serde_json::json!({
            "threadId": child_thread_id.clone(),
            "items": [side_boundary_prompt_item()],
        });
        if let Err(err) = self
            .send_request("thread/inject_items", Some(inject_params))
            .await
        {
            let _ = self
                .send_request(
                    "thread/unsubscribe",
                    Some(serde_json::json!({ "threadId": child_thread_id.clone() })),
                )
                .await;
            return Err(CallerError::ExternalAgent(format!(
                "thread/inject_items: {err}"
            )));
        }

        let mut turn_obj = serde_json::Map::new();
        turn_obj.insert(
            "threadId".into(),
            serde_json::Value::String(child_thread_id.clone()),
        );
        turn_obj.insert(
            "input".into(),
            serde_json::Value::Array(vec![serde_json::json!({"type": "text", "text": prompt})]),
        );
        self.insert_service_tier_override_consuming_clear(&mut turn_obj);
        let turn_params = serde_json::Value::Object(turn_obj);
        self.capture_turn_descendant_baseline();
        match self.send_request("turn/start", Some(turn_params)).await {
            Ok(response) => {
                if let Some(id) = extract_turn_id(&response) {
                    self.active_turns
                        .lock()
                        .await
                        .insert(child_thread_id.clone(), id);
                }
                self.side_threads
                    .lock()
                    .await
                    .insert(child_thread_id.clone(), parent_thread_id.clone());
                Ok(format!(
                    "side conversation started in thread {} from parent {}",
                    child_thread_id, parent_thread_id
                ))
            }
            Err(err) => {
                let _ = self
                    .send_request(
                        "thread/unsubscribe",
                        Some(serde_json::json!({ "threadId": child_thread_id.clone() })),
                    )
                    .await;
                Err(CallerError::ExternalAgent(format!("turn/start: {err}")))
            }
        }
    }

    pub(crate) async fn close_side_thread(
        &mut self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let child_thread_id = params
            .get("threadId")
            .or_else(|| params.get("thread_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| CallerError::ExternalAgent("side thread id is required".into()))?;
        let parent_thread_id = params
            .get("parentThreadId")
            .or_else(|| params.get("parent_thread_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                CallerError::ExternalAgent("side parent thread id is required".into())
            })?;

        let parent_turn_id = {
            let mut active_turns = self.active_turns.lock().await;
            active_turns.remove(&child_thread_id);
            active_turns.get(&parent_thread_id).cloned()
        };
        *self.active_turn_id.lock().await = parent_turn_id;
        *self.active_thread_id.lock().await = Some(parent_thread_id.clone());
        let _ = self
            .send_request(
                "thread/unsubscribe",
                Some(serde_json::json!({ "threadId": child_thread_id.clone() })),
            )
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/unsubscribe: {e}")))?;
        self.side_threads.lock().await.remove(&child_thread_id);
        Ok(format!(
            "side conversation {} closed; returned to parent {}",
            child_thread_id, parent_thread_id
        ))
    }

    pub(crate) async fn effective_side_developer_instructions(&mut self) -> String {
        match self.current_codex_developer_instructions().await {
            Ok(existing_instructions) => {
                side_developer_instructions(existing_instructions.as_deref())
            }
            Err(_) => side_developer_instructions(None),
        }
    }

    pub(crate) async fn effective_managed_context_developer_instructions(
        &mut self,
    ) -> Option<String> {
        if !self.managed_context {
            return None;
        }
        let existing_instructions = self
            .current_codex_developer_instructions()
            .await
            .ok()
            .flatten();
        Some(managed_context_developer_instructions_for_project(
            existing_instructions.as_deref(),
            self.working_dir.as_deref(),
        ))
    }

    pub(crate) async fn current_codex_developer_instructions(
        &mut self,
    ) -> Result<Option<String>, CallerError> {
        if self.writer.is_none() {
            return Ok(None);
        }

        let mut params = serde_json::Map::new();
        params.insert("includeLayers".into(), serde_json::Value::Bool(false));
        self.insert_working_dir_param(&mut params);
        let response = self
            .send_request("config/read", Some(serde_json::Value::Object(params)))
            .await?;
        Ok(response
            .pointer("/config/developer_instructions")
            .and_then(|v| v.as_str())
            .or_else(|| {
                response
                    .pointer("/config/developerInstructions")
                    .and_then(|v| v.as_str())
            })
            .map(str::to_string))
    }

    pub(crate) fn side_fork_params(
        &self,
        parent_thread_id: &str,
        developer_instructions: String,
    ) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "threadId".into(),
            serde_json::Value::String(parent_thread_id.to_string()),
        );
        obj.insert("ephemeral".into(), serde_json::Value::Bool(true));
        obj.insert(
            "developerInstructions".into(),
            serde_json::Value::String(developer_instructions),
        );
        if let Some(ref model) = self.model {
            obj.insert("model".into(), serde_json::Value::String(model.clone()));
        }
        let approval_policy = self.effective_approval_policy().trim();
        if !approval_policy.is_empty() {
            obj.insert(
                "approvalPolicy".into(),
                serde_json::Value::String(approval_policy.to_string()),
            );
        }
        if !self.sandbox.trim().is_empty() {
            obj.insert(
                "sandbox".into(),
                serde_json::Value::String(self.sandbox.clone()),
            );
        }
        self.insert_working_dir_param(&mut obj);
        self.insert_service_tier_override(&mut obj);
        serde_json::Value::Object(obj)
    }

    /// Build `thread/fork` params for a live-thread fission fork: `threadId`
    /// selects the source thread (the fork inherits its full conversation
    /// context and lineage prompt-cache key) and `cwd`, when given, moves the
    /// branch into its own checkout — typically a git worktree of the parent
    /// project.
    ///
    /// Worktree sandbox consideration: under Codex's `workspace-write`
    /// sandbox the branch may write inside its cwd, but a linked git
    /// worktree's git metadata lives under the MAIN repository's `.git`
    /// (private dir `<main>/.git/worktrees/<name>` plus the shared object and
    /// ref stores), so branch commits would be blocked. `thread/fork` accepts
    /// per-fork `config` overrides applied as dotted-key CLI config
    /// overrides, so when `cwd` is a linked worktree the main repository's
    /// common `.git` directory is added to
    /// `sandbox_workspace_write.writable_roots`. Launch-level extra roots are
    /// re-included because a per-fork value for the same key replaces — not
    /// extends — the launch-arg value.
    pub(crate) fn fork_thread_with_options_params(
        &self,
        thread_id: &str,
        cwd: Option<&Path>,
    ) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "threadId".into(),
            serde_json::Value::String(thread_id.to_string()),
        );
        if let Some(cwd) = cwd {
            obj.insert(
                "cwd".into(),
                serde_json::Value::String(cwd.to_string_lossy().to_string()),
            );
            if let Some(common_git_dir) = git_worktree_common_git_dir(cwd) {
                let roots: Vec<serde_json::Value> = self
                    .writable_roots
                    .iter()
                    .cloned()
                    .chain(std::iter::once(
                        common_git_dir.to_string_lossy().to_string(),
                    ))
                    .map(serde_json::Value::String)
                    .collect();
                let mut config = serde_json::Map::new();
                config.insert(
                    "sandbox_workspace_write.writable_roots".into(),
                    serde_json::Value::Array(roots),
                );
                obj.insert("config".into(), serde_json::Value::Object(config));
            }
        }
        self.insert_service_tier_override(&mut obj);
        serde_json::Value::Object(obj)
    }

    /// Inner implementation of the `/undo` thread action. Returns a
    /// human-readable status string for the dashboard toast. The
    /// `ExternalAgent::rollback_turns` trait method (impl below) wraps
    /// this same RPC without the status string — callers just need
    /// to know success/failure.
    pub(crate) async fn rollback_turns_inner(
        &mut self,
        params: &serde_json::Value,
        turns: u32,
    ) -> Result<String, CallerError> {
        if turns == 0 {
            return Err(CallerError::ExternalAgent(
                "rollback count must be at least 1".into(),
            ));
        }
        let thread_id = self.thread_id_for_action(params).await?;
        // Codex's `ThreadRollbackParams` accepts `numTurns`; the event it
        // emits after rollback currently uses `num_turns`.
        let params = serde_json::json!({
            "threadId": thread_id,
            "numTurns": turns,
        });
        let _ = self
            .send_request("thread/rollback", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/rollback: {e}")))?;
        self.reset_context_pressure_after_thread_rewrite().await;
        Ok(format!("rolled back {} turn(s)", turns))
    }

    pub(crate) async fn rollback_anchor_inner(
        &mut self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let thread_id = self.thread_id_for_action(params).await?;
        let item_id = rollback_anchor_item_id(params)?;
        let position = rollback_anchor_position(params)?;
        self.rollback_item_anchor_rpc(&thread_id, &item_id, position)
            .await?;
        Ok(format!(
            "rolled back to {} item {}",
            position.as_str(),
            item_id
        ))
    }

    pub(crate) async fn rollback_item_anchor_rpc(
        &mut self,
        thread_id: &str,
        item_id: &str,
        position: RollbackAnchorPosition,
    ) -> Result<(), CallerError> {
        let item_id = item_id.trim();
        if item_id.is_empty() {
            return Err(CallerError::ExternalAgent(
                "rollback anchor item id is required".into(),
            ));
        }
        let params = serde_json::json!({
            "threadId": thread_id,
            "numTurns": 0,
            "anchor": {
                "itemId": item_id,
                "position": position.as_str(),
            },
        });
        let _ = self
            .send_request("thread/rollback", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/rollback: {e}")))?;
        self.reset_context_pressure_after_thread_rewrite().await;
        Ok(())
    }

    pub(crate) async fn start_review(
        &mut self,
        params: &serde_json::Value,
        prompt: Option<String>,
    ) -> Result<String, CallerError> {
        let thread_id = self.thread_id_for_action(params).await?;
        let mut obj = serde_json::Map::new();
        obj.insert("threadId".into(), serde_json::Value::String(thread_id));
        if let Some(p) = prompt.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert(
                "prompt".into(),
                serde_json::Value::String(p.trim().to_string()),
            );
        }
        let _ = self
            .send_request("review/start", Some(serde_json::Value::Object(obj)))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("review/start: {e}")))?;
        Ok(match prompt {
            Some(p) if !p.trim().is_empty() => format!("review started with prompt: {}", p),
            _ => "review started on current changes".to_string(),
        })
    }

    pub(crate) async fn reset_memory(&mut self) -> Result<String, CallerError> {
        let _ = self
            .send_request("memory/reset", None)
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("memory/reset: {e}")))?;
        Ok("Codex memory reset".to_string())
    }

    pub(crate) async fn set_thread_name(
        &mut self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let thread_id = self.thread_id_for_action(params).await?;
        let name = params
            .get("name")
            .or_else(|| params.get("threadName"))
            .or_else(|| params.get("thread_name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CallerError::ExternalAgent("thread name cannot be empty".into()))?;
        let request = serde_json::json!({ "threadId": thread_id, "name": name });
        let _ = self
            .send_request("thread/name/set", Some(request))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/name/set: {e}")))?;
        Ok(format!("Codex thread renamed to {}", name))
    }

    pub(crate) async fn dispatch_goal_action(
        &mut self,
        op: &str,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        if params
            .get("clear")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return self.clear_goal(params).await;
        }

        let status = params
            .get("status")
            .and_then(|v| v.as_str())
            .map(normalize_goal_status)
            .transpose()?;
        let objective = params
            .get("objective")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(objective) = objective {
            validate_goal_objective(objective)?;
        }
        let token_budget = parse_goal_token_budget(params)?;

        if objective.is_some()
            || status.is_some()
            || token_budget.is_some()
            || matches!(op, "goal-set")
        {
            return self
                .set_goal(params, objective, status.as_deref(), token_budget)
                .await;
        }

        self.get_goal(params).await
    }

    pub(crate) async fn set_goal(
        &mut self,
        params: &serde_json::Value,
        objective: Option<&str>,
        status: Option<&str>,
        token_budget: Option<Option<u64>>,
    ) -> Result<String, CallerError> {
        let thread_id = self.thread_id_for_action(params).await?;
        let mut obj = serde_json::Map::new();
        obj.insert("threadId".into(), serde_json::Value::String(thread_id));
        if let Some(objective) = objective {
            obj.insert(
                "objective".into(),
                serde_json::Value::String(objective.to_string()),
            );
        }
        if let Some(status) = status {
            obj.insert(
                "status".into(),
                serde_json::Value::String(status.to_string()),
            );
        }
        if let Some(token_budget) = token_budget {
            obj.insert(
                "tokenBudget".into(),
                token_budget
                    .map(serde_json::Value::from)
                    .unwrap_or(serde_json::Value::Null),
            );
        }

        let response = self
            .send_request("thread/goal/set", Some(serde_json::Value::Object(obj)))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/goal/set: {e}")))?;
        Ok(format_goal_response("goal updated", &response))
    }

    pub(crate) async fn get_goal(
        &mut self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let thread_id = self.thread_id_for_action(params).await?;
        let params = serde_json::json!({ "threadId": thread_id });
        let response = self
            .send_request("thread/goal/get", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/goal/get: {e}")))?;
        Ok(format_goal_response("current goal", &response))
    }

    pub(crate) async fn clear_goal(
        &mut self,
        params: &serde_json::Value,
    ) -> Result<String, CallerError> {
        let thread_id = self.thread_id_for_action(params).await?;
        let params = serde_json::json!({ "threadId": thread_id });
        let response = self
            .send_request("thread/goal/clear", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/goal/clear: {e}")))?;
        let cleared = response
            .get("cleared")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Ok(if cleared {
            "goal cleared".to_string()
        } else {
            "no goal to clear".to_string()
        })
    }

    pub(crate) async fn update_goal_status(
        &mut self,
        params: &serde_json::Value,
        status: &str,
    ) -> Result<String, CallerError> {
        self.set_goal(params, None, Some(status), None).await
    }

    pub(crate) async fn pause_active_goal_for_thread(
        &mut self,
        thread_id: &str,
    ) -> Result<AutonomousGoalPauseResult, CallerError> {
        let thread_id = thread_id.trim();
        if thread_id.is_empty() {
            return Ok(AutonomousGoalPauseResult::default());
        }
        let params = serde_json::json!({ "threadId": thread_id });
        let response = self
            .send_request("thread/goal/get", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/goal/get: {e}")))?;
        let Some(current_goal) = response.get("goal").and_then(session_goal_from_value) else {
            return Ok(AutonomousGoalPauseResult {
                goal_absent: true,
                ..Default::default()
            });
        };
        if !current_goal
            .status
            .as_deref()
            .is_some_and(|status| status.eq_ignore_ascii_case("active"))
        {
            return Ok(AutonomousGoalPauseResult {
                goal: Some(current_goal),
                goal_absent: false,
                paused: false,
            });
        }

        let params = serde_json::json!({
            "threadId": thread_id,
            "status": "paused",
        });
        let response = self
            .send_request("thread/goal/set", Some(params))
            .await
            .map_err(|e| CallerError::ExternalAgent(format!("thread/goal/set: {e}")))?;
        let goal = response
            .get("goal")
            .and_then(session_goal_from_value)
            .or_else(|| {
                let mut goal = current_goal;
                goal.status = Some("paused".to_string());
                Some(goal)
            });
        Ok(AutonomousGoalPauseResult {
            goal,
            goal_absent: false,
            paused: true,
        })
    }
}

pub(crate) fn rollback_anchor_item_id(params: &serde_json::Value) -> Result<String, CallerError> {
    let item_id = params
        .get("itemId")
        .or_else(|| params.get("item_id"))
        .or_else(|| params.pointer("/anchor/itemId"))
        .or_else(|| params.pointer("/anchor/item_id"))
        .and_then(|v| v.as_str())
        .or_else(|| params.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CallerError::ExternalAgent("rollback anchor item id is required".into()))?;
    Ok(item_id.to_string())
}

pub(crate) fn rollback_anchor_position(
    params: &serde_json::Value,
) -> Result<RollbackAnchorPosition, CallerError> {
    let raw = params
        .get("position")
        .or_else(|| params.pointer("/anchor/position"))
        .and_then(|v| v.as_str())
        .unwrap_or("after");
    RollbackAnchorPosition::from_str(raw).ok_or_else(|| {
        CallerError::ExternalAgent(format!(
            "rollback anchor position must be before or after, got {raw}"
        ))
    })
}

pub(crate) fn side_prompt_from_params(params: &serde_json::Value) -> Result<String, CallerError> {
    let prompt = ["prompt", "message", "text", "task"]
        .iter()
        .find_map(|key| params.get(*key).and_then(|v| v.as_str()))
        .or_else(|| params.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CallerError::ExternalAgent(
                "/side requires a prompt in Intendant; use `/side <question>`".into(),
            )
        })?;
    Ok(prompt.to_string())
}

pub(crate) fn side_developer_instructions(existing_instructions: Option<&str>) -> String {
    match existing_instructions {
        Some(existing_instructions) if !existing_instructions.trim().is_empty() => {
            format!("{existing_instructions}\n\n{SIDE_DEVELOPER_INSTRUCTIONS}")
        }
        _ => SIDE_DEVELOPER_INSTRUCTIONS.to_string(),
    }
}

pub(crate) fn managed_context_developer_instructions(
    existing_instructions: Option<&str>,
) -> String {
    match existing_instructions {
        Some(existing_instructions) if !existing_instructions.trim().is_empty() => {
            format!("{existing_instructions}\n\n{MANAGED_CONTEXT_DEVELOPER_INSTRUCTIONS}")
        }
        _ => MANAGED_CONTEXT_DEVELOPER_INSTRUCTIONS.to_string(),
    }
}

pub(crate) fn project_managed_context_instructions_path(working_dir: &Path) -> PathBuf {
    working_dir
        .join(MANAGED_CONTEXT_PROJECT_INSTRUCTIONS_DIR)
        .join(MANAGED_CONTEXT_PROJECT_INSTRUCTIONS_FILE)
}

/// Read the project's managed-context instructions extension, if any.
/// Returns `None` when the file is absent, empty, or unreadable — read
/// failures are logged and non-fatal so a bad project file can never block a
/// managed launch. Contents beyond
/// `MANAGED_CONTEXT_PROJECT_INSTRUCTIONS_MAX_BYTES` are truncated (on a char
/// boundary) with an explicit marker.
pub(crate) fn project_managed_context_instructions(working_dir: Option<&Path>) -> Option<String> {
    let path = project_managed_context_instructions_path(working_dir?);
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "[codex] Warning: failed to read project managed-context instructions {}: {}",
                    path.display(),
                    e
                );
            }
            return None;
        }
    };
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= MANAGED_CONTEXT_PROJECT_INSTRUCTIONS_MAX_BYTES {
        return Some(trimmed.to_string());
    }
    let mut end = MANAGED_CONTEXT_PROJECT_INSTRUCTIONS_MAX_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!(
        "{}\n{}",
        trimmed[..end].trim_end(),
        MANAGED_CONTEXT_PROJECT_INSTRUCTIONS_TRUNCATION_MARKER
    ))
}

/// Full managed-context developer instructions for one project: any existing
/// Codex developer instructions, then the generic managed-context block, then
/// the optional per-project extension from
/// `<working_dir>/.intendant/codex-managed-instructions.md`.
pub(crate) fn managed_context_developer_instructions_for_project(
    existing_instructions: Option<&str>,
    working_dir: Option<&Path>,
) -> String {
    let base = managed_context_developer_instructions(existing_instructions);
    match project_managed_context_instructions(working_dir) {
        Some(project_instructions) => format!(
            "{base}\n\n{MANAGED_CONTEXT_PROJECT_INSTRUCTIONS_HEADING}\n\n{project_instructions}"
        ),
        None => base,
    }
}

/// When `cwd` is a linked git worktree — its `.git` is a *file* containing
/// `gitdir: <path>` — resolve the main repository's common `.git` directory.
///
/// A linked worktree's private git dir lives at `<main>/.git/worktrees/<name>`
/// and commits made inside the worktree write through it into the shared
/// object/ref stores under `<main>/.git`. The `commondir` file inside the
/// private dir points at that shared directory (usually `../..`); when it is
/// missing, fall back to the structural `worktrees/<name>` layout. Returns
/// `None` for ordinary checkouts (`.git` directory), non-repos, or malformed
/// `.git` files.
pub(crate) fn git_worktree_common_git_dir(cwd: &Path) -> Option<PathBuf> {
    let dot_git = cwd.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let contents = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = contents
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    let gitdir = if Path::new(gitdir).is_absolute() {
        PathBuf::from(gitdir)
    } else {
        cwd.join(gitdir)
    };
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(commondir) => {
            let commondir = commondir.trim();
            if commondir.is_empty() {
                return None;
            }
            if Path::new(commondir).is_absolute() {
                PathBuf::from(commondir)
            } else {
                gitdir.join(commondir)
            }
        }
        Err(_) => {
            if gitdir.parent().and_then(Path::file_name) != Some(std::ffi::OsStr::new("worktrees"))
            {
                return None;
            }
            gitdir.parent()?.parent()?.to_path_buf()
        }
    };
    // `commondir` is usually relative (`../..`); canonicalize so the sandbox
    // writable root is a clean absolute path without `..` segments. Keep the
    // joined path as a best-effort fallback when canonicalization fails.
    Some(std::fs::canonicalize(&common).unwrap_or(common))
}

pub(crate) fn side_boundary_prompt_item() -> serde_json::Value {
    serde_json::json!({
        "type": "message",
        "role": "user",
        "content": [{
            "type": "input_text",
            "text": SIDE_BOUNDARY_PROMPT,
        }],
    })
}

pub(crate) fn effective_approval_policy_for_sandbox<'a>(
    sandbox: &str,
    approval_policy: &'a str,
) -> &'a str {
    if sandbox.trim() == CODEX_DANGER_FULL_ACCESS_SANDBOX {
        CODEX_NEVER_APPROVAL_POLICY
    } else {
        approval_policy
    }
}

pub(crate) fn extract_thread_id(value: &serde_json::Value) -> Option<String> {
    value
        .pointer("/thread/id")
        .and_then(|v| v.as_str())
        .or_else(|| value.pointer("/threadId").and_then(|v| v.as_str()))
        .or_else(|| value.pointer("/thread_id").and_then(|v| v.as_str()))
        .map(str::to_string)
}

pub(crate) fn extract_thread_path(value: &serde_json::Value) -> Option<PathBuf> {
    value
        .pointer("/thread/path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

const CODEX_ROLLOUT_TOKEN_USAGE_TAIL_BYTES: u64 = 2 * 1024 * 1024;
const CODEX_ROLLOUT_TOKEN_USAGE_FALLBACK_MAX_BYTES: u64 = 64 * 1024 * 1024;

fn parse_codex_token_usage_line(line: &str) -> Option<serde_json::Value> {
    if !line.contains("token_count") {
        return None;
    }
    let event = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if event.get("type").and_then(|v| v.as_str()) != Some("event_msg") {
        return None;
    }
    let payload = event.get("payload")?;
    if payload.get("type").and_then(|v| v.as_str()) != Some("token_count") {
        return None;
    }
    payload
        .get("info")
        .filter(|value| !value.is_null())
        .cloned()
}

pub(crate) async fn latest_codex_token_usage_from_rollout(
    path: &Path,
) -> Result<Option<serde_json::Value>, CallerError> {
    use std::io::SeekFrom;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(CallerError::ExternalAgent(format!(
                "open Codex rollout {}: {}",
                path.display(),
                e
            )));
        }
    };
    let file_len = file
        .metadata()
        .await
        .map_err(|e| {
            CallerError::ExternalAgent(format!("stat Codex rollout {}: {}", path.display(), e))
        })?
        .len();
    if file_len == 0 {
        return Ok(None);
    }

    // Fast path for files larger than the tail window: seek to the last 2 MiB,
    // skip the torn first line, and scan backwards for the latest token_count.
    if file_len > CODEX_ROLLOUT_TOKEN_USAGE_TAIL_BYTES {
        let seek_offset = -(CODEX_ROLLOUT_TOKEN_USAGE_TAIL_BYTES as i64);
        let pos = match file.seek(SeekFrom::End(seek_offset)).await {
            Ok(pos) => pos,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                file.seek(SeekFrom::Start(0)).await.map_err(|e| {
                    CallerError::ExternalAgent(format!(
                        "seek Codex rollout {}: {}",
                        path.display(),
                        e
                    ))
                })?
            }
            Err(e) => {
                return Err(CallerError::ExternalAgent(format!(
                    "seek Codex rollout {}: {}",
                    path.display(),
                    e
                )));
            }
        };
        let mut tail = Vec::new();
        (&mut file)
            .take(CODEX_ROLLOUT_TOKEN_USAGE_TAIL_BYTES.saturating_add(1024 * 1024))
            .read_to_end(&mut tail)
            .await
            .map_err(|e| {
                CallerError::ExternalAgent(format!("read Codex rollout {}: {}", path.display(), e))
            })?;
        let tail_slice: &[u8] = if pos > 0 {
            match tail.iter().position(|&b| b == b'\n') {
                Some(nl) => &tail[nl + 1..],
                None => &[],
            }
        } else {
            &tail
        };
        let tail_text = String::from_utf8_lossy(tail_slice);
        if let Some(latest) = tail_text
            .lines()
            .rev()
            .find_map(parse_codex_token_usage_line)
        {
            return Ok(Some(latest));
        }
        if file_len > CODEX_ROLLOUT_TOKEN_USAGE_FALLBACK_MAX_BYTES {
            return Ok(None);
        }
        // Tail had no token_count and file is <= 64 MiB: fall back to a
        // bounded streaming scan from byte 0.
        file.seek(SeekFrom::Start(0)).await.map_err(|e| {
            CallerError::ExternalAgent(format!("seek Codex rollout {}: {}", path.display(), e))
        })?;
    }

    let mut reader = BufReader::new(file.take(CODEX_ROLLOUT_TOKEN_USAGE_FALLBACK_MAX_BYTES));
    let mut line = String::new();
    let mut latest = None;

    loop {
        line.clear();
        let read = reader.read_line(&mut line).await.map_err(|e| {
            CallerError::ExternalAgent(format!("read Codex rollout {}: {}", path.display(), e))
        })?;
        if read == 0 {
            break;
        }
        if let Some(info) = parse_codex_token_usage_line(&line) {
            latest = Some(info);
        }
    }

    Ok(latest)
}

pub(crate) fn format_goal_response(prefix: &str, response: &serde_json::Value) -> String {
    match response.get("goal") {
        Some(serde_json::Value::Null) | None => "no goal set".to_string(),
        Some(goal) => format_goal(goal)
            .map(|goal| format!("{}: {}", prefix, goal))
            .unwrap_or_else(|| "no goal set".to_string()),
    }
}

pub(crate) fn goal_objective(goal: &serde_json::Value) -> Option<&str> {
    goal.get("objective")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn format_goal(goal: &serde_json::Value) -> Option<String> {
    let objective = goal_objective(goal)?;
    let status = goal
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let tokens_used = goal.get("tokensUsed").and_then(|v| v.as_u64());
    let token_budget = goal.get("tokenBudget").and_then(|v| v.as_u64());
    let time_used = goal.get("timeUsedSeconds").and_then(|v| v.as_u64());

    let mut details = vec![format!("status {}", status)];
    if let Some(tokens_used) = tokens_used {
        match token_budget {
            Some(budget) => details.push(format!("{} / {} tokens", tokens_used, budget)),
            None => details.push(format!("{} tokens", tokens_used)),
        }
    } else if let Some(budget) = token_budget {
        details.push(format!("budget {} tokens", budget));
    }
    if let Some(seconds) = time_used {
        details.push(format!("elapsed {}", format_duration_short(seconds)));
    }

    Some(format!("{} ({})", objective, details.join(", ")))
}

pub(crate) fn session_goal_from_value(
    goal: &serde_json::Value,
) -> Option<crate::types::SessionGoal> {
    let objective = goal_objective(goal)?.to_string();

    Some(crate::types::SessionGoal {
        objective,
        status: goal
            .get("status")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        elapsed_seconds: goal
            .get("timeUsedSeconds")
            .or_else(|| goal.get("elapsedSeconds"))
            .or_else(|| goal.get("elapsed_seconds"))
            .and_then(|v| v.as_u64()),
        tokens_used: goal
            .get("tokensUsed")
            .or_else(|| goal.get("tokens_used"))
            .and_then(|v| v.as_u64()),
        token_budget: goal
            .get("tokenBudget")
            .or_else(|| goal.get("token_budget"))
            .and_then(|v| v.as_u64()),
    })
}

pub(crate) fn format_duration_short(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    if days > 0 {
        format!("{}d {}h", days, hours)
    } else if hours > 0 {
        format!("{}h {}m", hours, minutes)
    } else if minutes > 0 {
        format!("{}m {}s", minutes, secs)
    } else {
        format!("{}s", secs)
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC wire types
// ---------------------------------------------------------------------------
