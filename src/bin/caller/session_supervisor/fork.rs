//! `ForkSessionAtAnchor` orchestration: resolve the parent, run the
//! per-backend copy-only fork engine, announce the lineage edge and the
//! `session_fork_result`, then activate the child through the normal
//! resume funnel (v1 always activates). Fork lineage never rides wire
//! overrides — the engines persist it into the child's own artifacts, and
//! the codex one-shot staging parameters travel on internal-only
//! `LaunchOverrides` fields the wire cannot set.

use super::*;
use crate::session_fork::{CodexForkCut, ForkAnchorSpec, NativeForkOutcome};

impl SessionSupervisor {
    #[allow(clippy::too_many_arguments)] // mirrors the resume funnel's established signature style
    pub(crate) async fn fork_session_at_anchor(
        &self,
        source: String,
        session_id: String,
        resume_id: Option<String>,
        anchor: ForkAnchorSpec,
        name: Option<String>,
        task: Option<String>,
        project_root: Option<String>,
        request_id: Option<String>,
    ) {
        let token = resume_id
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .unwrap_or(session_id.trim())
            .to_string();

        let error = match source.as_str() {
            "intendant" => {
                match self
                    .fork_native_session(&token, &anchor, name.as_deref())
                    .await
                {
                    Ok(outcome) => {
                        self.announce_native_fork(
                            &source,
                            &token,
                            &anchor,
                            name,
                            task,
                            project_root,
                            request_id,
                            outcome,
                        )
                        .await;
                        return;
                    }
                    Err(error) => error,
                }
            }
            "codex" => match self.fork_codex_session(&token, &anchor).await {
                Ok((backend_id, staged_path, cut)) => {
                    self.spawn_codex_fork(
                        &source,
                        backend_id,
                        &anchor,
                        task,
                        project_root,
                        request_id,
                        staged_path,
                        cut,
                    )
                    .await;
                    return;
                }
                Err(error) => error,
            },
            "claude-code" => match self.fork_claude_session(&token, &anchor).await {
                Ok((backend_id, child_uuid, kept_lines, parent_project_root)) => {
                    self.announce_claude_fork(
                        &source,
                        backend_id,
                        &anchor,
                        name,
                        task,
                        Vec::new(),
                        project_root.or(parent_project_root),
                        request_id,
                        child_uuid,
                        kept_lines,
                    )
                    .await;
                    return;
                }
                Err(error) => error,
            },
            "kimi" => match self.plan_kimi_fork(&token, &anchor).await {
                Ok((backend_id, rollback_turns, expected_horizon)) => {
                    self.spawn_kimi_fork(
                        &source,
                        backend_id,
                        &anchor,
                        task,
                        project_root,
                        request_id,
                        rollback_turns,
                        expected_horizon,
                    )
                    .await;
                    return;
                }
                Err(error) => error,
            },
            other => format!("fork is not supported for {other} sessions"),
        };

        self.config.bus.send(AppEvent::SessionForkResult {
            request_id,
            parent_session_id: token,
            child_session_id: None,
            source,
            relationship: "anchor-fork".to_string(),
            anchor_summary: anchor.summary(),
            error: Some(error),
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn announce_native_fork(
        &self,
        source: &str,
        parent: &str,
        anchor: &ForkAnchorSpec,
        name: Option<String>,
        task: Option<String>,
        project_root: Option<String>,
        request_id: Option<String>,
        outcome: NativeForkOutcome,
    ) {
        self.config.bus.send(AppEvent::SessionRelationship {
            parent_session_id: parent.to_string(),
            child_session_id: outcome.child_session_id.clone(),
            relationship: "anchor-fork".to_string(),
            ephemeral: false,
        });
        self.config.bus.send(AppEvent::SessionForkResult {
            request_id,
            parent_session_id: parent.to_string(),
            child_session_id: Some(outcome.child_session_id.clone()),
            source: source.to_string(),
            relationship: "anchor-fork".to_string(),
            anchor_summary: format!(
                "{} ({} messages kept)",
                anchor.summary(),
                outcome.kept_messages
            ),
            error: None,
        });
        if let Some(name) = name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            self.rename_session(
                outcome.child_session_id.clone(),
                None,
                Some(source.to_string()),
                name.to_string(),
            )
            .await;
        }
        // v1 always activates: attach the child through the normal resume
        // funnel, which also delivers the optional first task.
        self.resume_session(
            source.to_string(),
            outcome.child_session_id.clone(),
            Some(outcome.child_session_id),
            project_root,
            task,
            Some(true),
            Vec::new(),
            false,
            None,
            LaunchOverrides::default(),
            false,
            false,
        )
        .await;
    }

    async fn fork_native_session(
        &self,
        token: &str,
        anchor: &ForkAnchorSpec,
        name: Option<&str>,
    ) -> Result<NativeForkOutcome, String> {
        let home = self.logs_home();
        let parent_dir =
            crate::session_log::SessionLog::find_session_by_id_in_home(&home, token)
                .ok_or_else(|| format!("session {token} not found in the native session store"))?;
        let logs_root = crate::platform::intendant_home_in(&home).join("logs");
        let token = token.to_string();
        let anchor = anchor.clone();
        let name = name.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            crate::session_fork::fork_native_session_at_seq(
                &logs_root,
                &token,
                &parent_dir,
                &anchor,
                name.as_deref(),
            )
        })
        .await
        .map_err(|err| format!("fork task failed: {err}"))?
    }

    /// Resolve the parent's rollout, stage a copy, and compute the trim.
    /// Returns `(backend_id, staged_path, cut)`; `cut: None` means the
    /// anchor is the head (fork with no trim).
    async fn fork_codex_session(
        &self,
        token: &str,
        anchor: &ForkAnchorSpec,
    ) -> Result<(String, String, Option<CodexForkCut>), String> {
        let home = self.logs_home();
        let backend_id = match persisted_external_identity_for_session_in_home(&home, token) {
            Some((source, id)) if source == "codex" => id,
            Some((source, _)) => {
                return Err(format!("session {token} is a {source} session, not codex"));
            }
            None => token.to_string(),
        };
        let rollout = crate::codex_history::find_codex_session_file_for_main(&home, &backend_id)
            .ok_or_else(|| {
                format!(
                    "rollout for codex session {backend_id} not found in the codex session store"
                )
            })?;
        // Item anchors cut exactly only on the managed binary; the session's
        // persisted pin decides which trim form the child gets.
        let managed =
            crate::session_config::load_for_resume(&home, "codex", &backend_id, Some(&backend_id))
                .and_then(|cfg| cfg.codex_managed_context)
                .is_some_and(|mode| mode == "managed");
        let staging_root = crate::platform::intendant_home_in(&home).join("fork_staging");
        let anchor = anchor.clone();
        let staged = tokio::task::spawn_blocking(move || {
            let staged = crate::session_fork::stage_codex_rollout_copy(&staging_root, &rollout)
                .map_err(|err| format!("failed to stage the rollout copy: {err}"))?;
            let cut = crate::session_fork::codex_anchor_turn_cut(&staged, &anchor, managed)?;
            Ok::<_, String>((staged, cut))
        })
        .await
        .map_err(|err| format!("fork staging task failed: {err}"))?;
        let (staged, cut) = staged?;
        let cut = match cut {
            CodexForkCut::None => None,
            other => Some(other),
        };
        Ok((backend_id, staged.to_string_lossy().into_owned(), cut))
    }

    /// Spawn the forked codex child through the resume funnel: a fresh
    /// wrapper session whose spawn seeds from the staged rollout and trims
    /// to the anchor. The child's backend id is only known at its identity
    /// announce, which also emits the `anchor-fork` relationship — the
    /// result event therefore carries no child id yet.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_codex_fork(
        &self,
        source: &str,
        backend_id: String,
        anchor: &ForkAnchorSpec,
        task: Option<String>,
        project_root: Option<String>,
        request_id: Option<String>,
        staged_path: String,
        cut: Option<CodexForkCut>,
    ) {
        self.config.bus.send(AppEvent::SessionForkResult {
            request_id,
            parent_session_id: backend_id.clone(),
            child_session_id: None,
            source: source.to_string(),
            relationship: "anchor-fork".to_string(),
            anchor_summary: anchor.summary(),
            error: None,
        });
        let overrides = LaunchOverrides {
            fork_relationship: Some("anchor-fork".to_string()),
            fork_anchor: serde_json::to_string(anchor).ok(),
            codex_fork_rollout_path: Some(staged_path),
            codex_fork_rollback_turns: match &cut {
                Some(CodexForkCut::Turns(turns)) => Some(*turns),
                _ => None,
            },
            codex_fork_rollback_item_id: match &cut {
                Some(CodexForkCut::ItemAnchor { item_id, .. }) => Some(item_id.clone()),
                _ => None,
            },
            codex_fork_rollback_position: match &cut {
                Some(CodexForkCut::ItemAnchor { position, .. }) => Some(position.clone()),
                _ => None,
            },
            ..Default::default()
        };
        self.resume_session(
            source.to_string(),
            backend_id.clone(),
            Some(backend_id),
            project_root,
            task,
            Some(true),
            Vec::new(),
            true,
            None,
            overrides,
            false,
            false,
        )
        .await;
    }

    /// Resolve a Kimi main session and translate an exact turn-boundary
    /// anchor into the one-shot atomic undo count applied after Kimi's native
    /// fork-at-head. Child-agent composite ids are deliberately rejected:
    /// Kimi 0.27's fork and undo REST endpoints address the main session.
    async fn plan_kimi_fork(
        &self,
        token: &str,
        anchor: &ForkAnchorSpec,
    ) -> Result<
        (
            String,
            u32,
            crate::web_gateway::session_catalog::kimi_history::KimiTurnHorizon,
        ),
        String,
    > {
        let home = self.logs_home();
        let backend_id = match persisted_external_identity_for_session_in_home(&home, token) {
            Some((source, id)) if source == "kimi" => id,
            Some((source, _)) => {
                return Err(format!("session {token} is a {source} session, not kimi"));
            }
            None => token.to_string(),
        };
        let Some((_, child_agent)) =
            crate::web_gateway::session_catalog::kimi_history::split_kimi_session_id(&backend_id)
        else {
            return Err(format!(
                "session {backend_id} is not a canonical Kimi session id"
            ));
        };
        if child_agent.is_some() {
            return Err(
                "Kimi child-agent sessions cannot be forked independently; fork the main session"
                    .to_string(),
            );
        }

        let horizon =
            crate::web_gateway::session_catalog::kimi_history::kimi_turn_horizon_from_history(
                &home,
                &backend_id,
            )
            .ok_or_else(|| format!("session {backend_id} not found in the Kimi session store"))?;
        let turns = horizon.active_turns;

        let rollback = match anchor.kind.trim() {
            "head" => 0,
            "turn-boundary" => {
                let kept = anchor
                    .turn
                    .ok_or_else(|| "a Kimi turn-boundary anchor needs `turn`".to_string())?;
                if kept == 0 || kept > turns {
                    return Err(format!(
                        "Kimi turn boundary {kept} is outside the session's 1..={turns} history"
                    ));
                }
                let rollback = turns - kept;
                if rollback > horizon.undoable_turns {
                    let earliest = turns.saturating_sub(horizon.undoable_turns);
                    let boundary = if horizon.has_boundary {
                        "latest compaction/clear boundary"
                    } else {
                        "native undo horizon"
                    };
                    return Err(format!(
                        "Kimi turn boundary {kept} is before the {boundary}; the earliest \
                         native-undo-reachable boundary keeps turn {earliest}"
                    ));
                }
                rollback
            }
            other => {
                return Err(format!(
                    "Kimi anchor kind `{other}` is unsupported; use `head` or `turn-boundary`"
                ));
            }
        };
        Ok((backend_id, rollback, horizon))
    }

    /// Activate a Kimi anchor fork through the ordinary resume funnel.
    /// Kimi creates the child at the parent's head, then the adapter applies
    /// `kimi_fork_rollback_turns` atomically before subscribing or accepting
    /// the optional first task. The child id arrives on the normal identity
    /// event, so this immediate result intentionally carries no child id.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_kimi_fork(
        &self,
        source: &str,
        backend_id: String,
        anchor: &ForkAnchorSpec,
        task: Option<String>,
        project_root: Option<String>,
        request_id: Option<String>,
        rollback_turns: u32,
        expected_horizon: crate::web_gateway::session_catalog::kimi_history::KimiTurnHorizon,
    ) {
        let expected_horizon = match serde_json::to_string(&expected_horizon) {
            Ok(expected_horizon) => expected_horizon,
            Err(error) => {
                self.config.bus.send(AppEvent::SessionForkResult {
                    request_id,
                    parent_session_id: backend_id,
                    child_session_id: None,
                    source: source.to_string(),
                    relationship: "anchor-fork".to_string(),
                    anchor_summary: anchor.summary(),
                    error: Some(format!(
                        "failed to encode Kimi expected-head horizon: {error}"
                    )),
                });
                return;
            }
        };
        self.config.bus.send(AppEvent::SessionForkResult {
            request_id,
            parent_session_id: backend_id.clone(),
            child_session_id: None,
            source: source.to_string(),
            relationship: "anchor-fork".to_string(),
            anchor_summary: anchor.summary(),
            error: None,
        });
        let overrides = LaunchOverrides {
            fork_relationship: Some("anchor-fork".to_string()),
            fork_anchor: serde_json::to_string(anchor).ok(),
            kimi_fork_rollback_turns: (rollback_turns > 0).then_some(rollback_turns),
            kimi_fork_expected_horizon: Some(expected_horizon),
            ..Default::default()
        };
        self.resume_session(
            source.to_string(),
            backend_id.clone(),
            Some(backend_id),
            project_root,
            task,
            Some(true),
            Vec::new(),
            true,
            None,
            overrides,
            false,
            false,
        )
        .await;
    }

    /// The fork rung with a pre-resolved anchor: emits the honest
    /// "running" reason (why the edit is branching instead of rewinding
    /// in place), chain-slices the parent, and activates the child with
    /// the edited prompt.
    pub(crate) async fn fork_claude_edit_branch_from_anchor(
        &self,
        request: super::EditUserMessageRequest,
        session_token: String,
        anchor: ForkAnchorSpec,
        running_reason: String,
    ) {
        let sid = Some(session_token.clone());
        let turn = request.user_turn_index;
        self.emit_edit_user_message_status(sid.clone(), turn, "running", running_reason);
        match self.fork_claude_session(&session_token, &anchor).await {
            Ok((resolved_backend_id, child_uuid, kept_lines, parent_project_root)) => {
                let child_short: String = child_uuid.chars().take(8).collect();
                // Edit semantics are REPLACE even on this last-resort
                // rung: the parent's continuation past the edited turn is
                // semantically dead, so stop its live wrapper and retire
                // the lineage to the child BEFORE activation — leaving
                // both branches alive is how the 2026-07-27 duplicate
                // orchestrators happened. The explicit fork verb
                // (`fork_session_at_anchor`) deliberately does neither.
                if let Some(live) = self
                    .live_external_wrapper_for(
                        "claude-code",
                        &[&session_token, &resolved_backend_id],
                    )
                    .await
                {
                    if let Some(stopped) = self
                        .stop_managed_session(Some(live), super::CLAUDE_EDIT_SUPERSEDED_STOP_REASON)
                        .await
                    {
                        self.wait_for_stopped_session(stopped).await;
                    }
                }
                if let Err(error) = crate::external_wrapper_index::record_lineage_retired(
                    &self.logs_home(),
                    "claude-code",
                    &resolved_backend_id,
                    &child_uuid,
                ) {
                    self.warn(&format!(
                        "could not retire claude-code lineage {} to its edit branch {}: {}",
                        short_session(&resolved_backend_id),
                        child_short,
                        error
                    ));
                }
                self.announce_claude_fork(
                    "claude-code",
                    resolved_backend_id,
                    &anchor,
                    None,
                    Some(request.text.clone()),
                    request.attachments.clone(),
                    parent_project_root,
                    Some(format!("edit-{}", request.requested_id)),
                    child_uuid,
                    kept_lines,
                )
                .await;
                self.emit_edit_user_message_status(
                    sid,
                    turn,
                    "ok",
                    format!(
                        "branched to {child_short} — the edited prompt runs there ({kept_lines} lines kept; the parent's subagents stay resumable from the parent session only)"
                    ),
                );
            }
            Err(error) => {
                self.emit_edit_user_message_status(
                    sid,
                    turn,
                    "failed",
                    format!("edit branch fork failed: {error}"),
                );
            }
        }
    }

    /// Chain-slice the parent transcript into a fresh child uuid in the
    /// same project dir. Returns `(parent_backend_id, child_uuid,
    /// kept_lines, parent_project_root)`.
    async fn fork_claude_session(
        &self,
        token: &str,
        anchor: &ForkAnchorSpec,
    ) -> Result<(String, String, usize, Option<String>), String> {
        let home = self.logs_home();
        let backend_id = match persisted_external_identity_for_session_in_home(&home, token) {
            Some((source, id)) if source == "claude-code" => id,
            Some((source, _)) => {
                return Err(format!(
                    "session {token} is a {source} session, not claude-code"
                ));
            }
            None => token.to_string(),
        };
        let transcript = crate::web_gateway::find_claude_session_file(&home, &backend_id)
            .ok_or_else(|| {
                format!(
                    "transcript for claude-code session {backend_id} not found in the claude session store"
                )
            })?;
        // The child must spawn in the parent's project (claude resolves a
        // resumed id inside the cwd's project dir).
        let parent_project_root = crate::session_config::load_for_resume(
            &home,
            "claude-code",
            &backend_id,
            Some(&backend_id),
        )
        .and_then(|cfg| cfg.project_root);
        let anchor = anchor.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let plan = crate::session_fork::plan_claude_fork(&transcript, &anchor)?;
            let outcome = crate::session_fork::execute_claude_fork_copy(&plan)?;
            Ok::<_, String>((plan.child_uuid, outcome.kept_lines))
        })
        .await
        .map_err(|err| format!("fork surgery task failed: {err}"))?;
        let (child_uuid, kept_lines) = outcome?;
        Ok((backend_id, child_uuid, kept_lines, parent_project_root))
    }

    /// Announce a claude-code fork (the child uuid is minted by the
    /// surgery, so both edge and result carry it immediately) and activate
    /// the child through the resume funnel — a PLAIN resume of the child's
    /// own id; `forked_from` rides the internal overrides so the identity
    /// announce emits the `anchor-fork` edge durably. `attachments` are
    /// the caller's raw attachment ids (`upload:`/`frame:` refs), handed
    /// to the resume funnel verbatim — resolution happens at delivery
    /// time against the child's own session dir and project scopes,
    /// exactly like a plain resume-with-task.
    #[allow(clippy::too_many_arguments)]
    async fn announce_claude_fork(
        &self,
        source: &str,
        backend_id: String,
        anchor: &ForkAnchorSpec,
        name: Option<String>,
        task: Option<String>,
        attachments: Vec<String>,
        project_root: Option<String>,
        request_id: Option<String>,
        child_uuid: String,
        kept_lines: usize,
    ) {
        self.config.bus.send(AppEvent::SessionRelationship {
            parent_session_id: backend_id.clone(),
            child_session_id: child_uuid.clone(),
            relationship: "anchor-fork".to_string(),
            ephemeral: false,
        });
        self.config.bus.send(AppEvent::SessionForkResult {
            request_id,
            parent_session_id: backend_id.clone(),
            child_session_id: Some(child_uuid.clone()),
            source: source.to_string(),
            relationship: "anchor-fork".to_string(),
            anchor_summary: format!("{} ({} lines kept)", anchor.summary(), kept_lines),
            error: None,
        });
        if let Some(name) = name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            self.rename_session(
                child_uuid.clone(),
                Some(child_uuid.clone()),
                Some(source.to_string()),
                name.to_string(),
            )
            .await;
        }
        let overrides = LaunchOverrides {
            forked_from: Some(backend_id),
            fork_relationship: Some("anchor-fork".to_string()),
            fork_anchor: serde_json::to_string(anchor).ok(),
            ..Default::default()
        };
        self.resume_session(
            source.to_string(),
            child_uuid.clone(),
            Some(child_uuid),
            project_root,
            task,
            Some(true),
            attachments,
            false,
            None,
            overrides,
            false,
            false,
        )
        .await;
    }
}
