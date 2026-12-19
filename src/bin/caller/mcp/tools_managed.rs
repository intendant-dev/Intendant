//! The managed-context and controller-lifecycle tool implementations:
//! context rewind + anchors + backout, fission spawn/control/claim (and the
//! fission wait/cancel helpers), and the controller restart/halt/intervention
//! tools over the controller_loop machinery.

use super::*;

pub(crate) fn clamp_fission_wait_timeout_s(requested: Option<u64>) -> u64 {
    requested
        .unwrap_or(FISSION_WAIT_DEFAULT_TIMEOUT_S)
        .clamp(FISSION_WAIT_MIN_TIMEOUT_S, FISSION_WAIT_MAX_TIMEOUT_S)
}

/// Render a [`crate::fission_lifecycle::WaitOutcome`] as the
/// `fission_control(op="wait")` tool result. `Terminal`/`StillRunning` are
/// compact JSON group snapshots tagged with an `outcome` field —
/// `still_running` is a NORMAL result (the wait window simply elapsed), not
/// an error. `Detached` explains why the wait was refused and points at the
/// salvage paths; the not-found variants render as plain errors.
pub(crate) fn render_fission_wait_outcome(
    outcome: crate::fission_lifecycle::WaitOutcome,
    group_id: &str,
    branch_session_id: Option<&str>,
    timeout_s: u64,
) -> String {
    use crate::fission_lifecycle::WaitOutcome;
    let watched = branch_session_id.unwrap_or("any branch");
    let snapshot = |outcome: &str, group: &crate::fission_ledger::FissionGroup, message: String| {
        serde_json::to_string_pretty(&serde_json::json!({
            "op": "wait",
            "outcome": outcome,
            "group_id": group_id,
            "watched": watched,
            "message": message,
            "group": group,
        }))
        .unwrap_or_else(|_| format!("fission_control wait outcome: {outcome}"))
    };
    match outcome {
        WaitOutcome::Terminal(group) => snapshot(
            "terminal",
            &group,
            format!("{watched} reached a terminal status; use fission_control op=import to pull a branch outcome into this context"),
        ),
        WaitOutcome::StillRunning(group) => snapshot(
            "still_running",
            &group,
            format!("{watched} is still running after the {timeout_s}s wait window; this is a normal result, not an error — re-issue fission_control op=wait to keep waiting, or continue other work and check get_status fission_ledger later"),
        ),
        WaitOutcome::Detached(group) => snapshot(
            "detached",
            &group,
            format!("fission group `{group_id}` is detached (its spawn anchor left the effective history or it was explicitly severed), so it cannot be waited on or imported; salvage results manually via each branch's raw_log pointer in the group snapshot, or revisit the parent's pre-rewind state with rewind_backout"),
        ),
        WaitOutcome::GroupNotFound => format!(
            "fission_control wait failed: fission group `{group_id}` was not found in any candidate ledger; check get_status fission_ledger for known groups"
        ),
        WaitOutcome::BranchNotFound(group) => {
            let known: Vec<&str> = group
                .branches
                .iter()
                .map(|branch| branch.session_id.as_str())
                .collect();
            format!(
                "fission_control wait failed: branch `{watched}` is not part of fission group `{group_id}`; known branches: [{}]",
                known.join(", ")
            )
        }
    }
}

/// Flip a fission branch to the sticky `cancelled` status for
/// `fission_control(op="cancel")`. Verified against the ledger's setter rules
/// (`record_fission_observation`): an observation never *overwrites* a sticky
/// `detached`/`cancelled` status and never downgrades a terminal one, but
/// recording `cancelled` on a still-running branch is an allowed terminal
/// upgrade — so this explicit cancel intent can ride the observation path
/// instead of needing a dedicated ledger setter. Branches that already
/// reached a terminal status are left untouched (their recorded result stays
/// real); the terminal guard here is what prevents the one overwrite the
/// observation path WOULD permit (terminal-over-terminal, e.g. `completed`
/// -> `cancelled`).
pub(crate) fn mark_fission_branch_cancelled(
    log_dir: &std::path::Path,
    group_id: &str,
    branch_session_id: &str,
) -> Result<(String, crate::fission_ledger::FissionGroup), String> {
    let document = crate::fission_ledger::read_fission_ledger_document(log_dir)
        .map_err(|err| format!("failed to read fission ledger: {err}"))?
        .ok_or_else(|| format!("no fission ledger at {}", log_dir.display()))?;
    let group = document
        .groups
        .iter()
        .find(|group| group.group_id == group_id)
        .ok_or_else(|| format!("fission group `{group_id}` was not found"))?;
    let branch = group
        .branches
        .iter()
        .find(|branch| branch.session_id == branch_session_id)
        .ok_or_else(|| {
            format!("branch `{branch_session_id}` is not part of fission group `{group_id}`")
        })?;
    if crate::fission_ledger::branch_status_is_terminal(&branch.status) {
        return Ok((
            format!(
                "branch already has terminal status `{}`; ledger unchanged",
                branch.status
            ),
            group.clone(),
        ));
    }
    let observation = crate::fission_ledger::FissionObservation {
        parent_session_id: group.parent_session_id.clone(),
        anchor_item_id: group.anchor_item_id.clone(),
        tool: group.tool.clone(),
        status: "cancelled".to_string(),
        prompt: None,
        model: None,
        reasoning_effort: None,
        branches: vec![crate::fission_ledger::FissionBranchObservation {
            session_id: branch_session_id.to_string(),
            status: "cancelled".to_string(),
            summary: None,
        }],
    };
    match crate::fission_ledger::record_fission_observation(log_dir, observation) {
        Ok(Some(group)) => Ok(("branch marked cancelled".to_string(), group)),
        Ok(None) => Err("ledger observation was dropped (missing ids)".to_string()),
        Err(err) => Err(format!("failed to record cancellation: {err}")),
    }
}

impl IntendantServer {
    #[tool(
        description = "Schedule a Codex context rewind to an exact item/tool-call anchor. Use it for routine noise-triggered hygiene — pruning genuinely noisy/unexpectedly large recent output at any pressure including ok, crystallizing its durable facts in the primer itself — and for managed-context recovery/density handoff guidance, rewind-only context pressure, or a watch-pressure density decision; do not use during ordinary startup/search work when nothing noisy happened. Call list_rewind_anchors once, choose one returned item_id, and rewind in the same turn; call inspect_rewind_anchor only when the compact row is ambiguous. Do not synthesize anchor ids from prior failed tool calls. The current turn will finish, Intendant will roll back Codex to the anchor, inject the primer as developer context, and resume the branch."
    )]
    pub(crate) async fn rewind_context(
        &self,
        Parameters(params): Parameters<RewindContextParams>,
    ) -> String {
        let reason = params.reason.trim();
        if reason.is_empty() {
            return "rewind_context requires a non-empty reason".to_string();
        }
        let primer = params.primer.trim();
        if primer.is_empty() {
            return "rewind_context requires a non-empty primer".to_string();
        }
        let item_id = params.anchor.item_id.trim();
        if item_id.is_empty() {
            return "rewind_context anchor.item_id must not be empty".to_string();
        }
        // Normalize case to match the action layer (RollbackAnchorPosition::from_str
        // lowercases), so `After`/`BEFORE` are accepted consistently end-to-end.
        let position = params.anchor.position.trim().to_ascii_lowercase();
        if !matches!(position.as_str(), "before" | "after") {
            return "rewind_context anchor.position must be `before` or `after`".to_string();
        }

        self.dispatch_codex_thread_action_and_wait(
            params.session_id.clone(),
            "rewind_context".to_string(),
            serde_json::json!({
                "anchor": {
                    "item_id": item_id,
                    "position": position,
                },
                "reason": reason,
                "primer": primer,
                "preserve": params.preserve,
                "discard": params.discard,
                "artifacts": params.artifacts,
                "next_steps": params.next_steps,
            }),
            "rewind_context dispatched but no validation result was observed".to_string(),
        )
        .await
    }

    #[tool(
        description = "List exact Codex rewind anchors for routine noise-triggered hygiene — after genuinely noisy/unexpectedly large output, at any pressure including ok — or after recovery/density guidance or rewind-only/watch pressure. List once, then act on the returned rows via rewind_context in the same turn; do not call repeatedly — re-listing adds noise without surfacing better candidates. Do not call during ordinary startup/status/search turns or after bounded low-output searches when nothing noisy happened. Default output is a compact valid non-management page with exact item_id values, positions, summaries, filtered_total, and next_offset. Under managed density pressure, an omitted limit defaults to a one-anchor density/pruning page. Use offset/limit/query/reverse/detail for deliberate paging. For density, use density_candidates_only=true and include_pruning_estimates=true; rows hide anchors without density-valid positions and narrow positions to rewind_context-valid choices. include_non_recovery=true is diagnostic only; never pass recovery_eligible=false rows. Inspect ambiguous rows, then call rewind_context with an exact returned item_id and position."
    )]
    pub(crate) async fn list_rewind_anchors(
        &self,
        Parameters(params): Parameters<ListRewindAnchorsParams>,
    ) -> String {
        self.list_rewind_anchors_with_context(params, None).await
    }

    pub(crate) async fn list_rewind_anchors_with_context(
        &self,
        params: ListRewindAnchorsParams,
        managed_context_override: Option<bool>,
    ) -> String {
        let state = self.state.read().await;
        let density_watch = state.context_pressure_density_watch_for(
            params.session_id.as_deref(),
            managed_context_override,
        );
        let recovery_candidates_only = state.rewind_anchor_recovery_candidates_only_for(
            params.session_id.as_deref(),
            params.recovery_candidates_only,
            params.include_non_recovery,
        );
        drop(state);
        let density_maintenance_defaults =
            density_watch && !params.include_non_recovery && !params.detail;
        let effective_density_candidates_only =
            params.density_candidates_only || density_maintenance_defaults;
        let effective_include_pruning_estimates =
            params.include_pruning_estimates || density_maintenance_defaults;
        let effective_limit = params.limit.or_else(|| {
            density_maintenance_defaults.then_some(DENSITY_MAINTENANCE_ANCHOR_LIST_LIMIT)
        });
        let mut payload = serde_json::json!({
            "offset": params.offset.unwrap_or(0),
            "reverse": params.reverse,
            "include_management_tools": params.include_management_tools,
            "recovery_candidates_only": recovery_candidates_only,
            "include_non_recovery": params.include_non_recovery,
            "density_candidates_only": effective_density_candidates_only,
            "compact_catalog": !params.detail && params.offset.is_none() && params.limit.is_none() && !params.include_non_recovery,
        });
        if let Some(limit) = effective_limit {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "limit".to_string(),
                    serde_json::Value::Number(serde_json::Number::from(limit)),
                );
            }
        }
        if effective_include_pruning_estimates {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "include_pruning_estimates".to_string(),
                    serde_json::Value::Bool(true),
                );
            }
        }
        if params.detail {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("detail".to_string(), serde_json::Value::Bool(true));
            }
        }
        if let Some(query) = params
            .query
            .as_deref()
            .map(str::trim)
            .filter(|query| !query.is_empty())
        {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "query".to_string(),
                    serde_json::Value::String(query.to_string()),
                );
            }
        }
        self.dispatch_codex_thread_action_and_wait(
            params.session_id.clone(),
            "list_rewind_anchors".to_string(),
            payload,
            "ok (managed-context rewind anchor listing dispatched)".to_string(),
        )
        .await
    }

    #[tool(
        description = "Inspect a single exact Codex rewind anchor with a compact before/after context window. Use only after list_rewind_anchors returns a candidate for an already-needed rewind, when the row is too lossy to choose safely."
    )]
    pub(crate) async fn inspect_rewind_anchor(
        &self,
        Parameters(params): Parameters<InspectRewindAnchorParams>,
    ) -> String {
        let item_id = params.item_id.trim();
        if item_id.is_empty() {
            return "inspect_rewind_anchor item_id must not be empty".to_string();
        }
        let mut payload = serde_json::json!({
            "anchor": {
                "item_id": item_id,
            },
            "radius": params.radius.unwrap_or(2),
        });
        if let Some(obj) = payload.as_object_mut() {
            if let Some(session_id) = params
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|session_id| !session_id.is_empty())
            {
                obj.insert(
                    "session_id".to_string(),
                    serde_json::Value::String(session_id.to_string()),
                );
            }
        }
        self.dispatch_codex_thread_action_and_wait(
            params.session_id.clone(),
            "inspect_rewind_anchor".to_string(),
            payload,
            "ok (managed-context rewind anchor inspection dispatched)".to_string(),
        )
        .await
    }

    #[tool(
        description = "Recover a prior context rewind record. mode=\"inspect\" reports the saved pre-rewind rollout path. mode=\"restore\" restores the active Codex thread in place. mode=\"fork\"/\"backout\" creates a new Codex thread that inherits the lineage prompt-cache key when using the patched managed Codex binary."
    )]
    pub(crate) async fn rewind_backout(
        &self,
        Parameters(params): Parameters<RewindBackoutParams>,
    ) -> String {
        let record_id = params.record_id.trim();
        if record_id.is_empty() {
            return "rewind_backout requires a non-empty record_id".to_string();
        }
        let mode = params
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
            .unwrap_or("inspect");
        if !matches!(mode, "inspect" | "fork" | "backout" | "restore") {
            return "rewind_backout mode must be `inspect`, `fork`, `backout`, or `restore`"
                .to_string();
        }
        let name = params
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let mut payload = serde_json::json!({
            "record_id": record_id,
            "mode": mode,
            "allow_cache_reset": params.allow_cache_reset,
        });
        if let Some(name) = name {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "name".to_string(),
                    serde_json::Value::String(name.to_string()),
                );
            }
        }

        let timeout_message = if mode == "inspect" {
            "ok (managed-context rewind record inspection dispatched)".to_string()
        } else if mode == "restore" {
            "ok (same-thread managed-context restore dispatched)".to_string()
        } else {
            "ok (managed-context lineage fork dispatched)".to_string()
        };
        self.dispatch_codex_thread_action_and_wait(
            params.session_id.clone(),
            "rewind_backout".to_string(),
            payload,
            timeout_message,
        )
        .await
    }

    #[tool(
        description = "Claim a fission group's canonical branch. Omit expected_canonical_session_id for first-writer-wins; provide it to deliberately compare-and-swap from the current canonical branch."
    )]
    pub(crate) async fn claim_fission_canonical(
        &self,
        Parameters(params): Parameters<ClaimFissionCanonicalParams>,
    ) -> String {
        let group_id = params.group_id.trim();
        if group_id.is_empty() {
            return "claim_fission_canonical requires a non-empty group_id".to_string();
        }
        let branch_session_id = params.branch_session_id.trim();
        if branch_session_id.is_empty() {
            return "claim_fission_canonical requires a non-empty branch_session_id".to_string();
        }
        let expected = params
            .expected_canonical_session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let log_dir = self
            .resolve_fission_ledger_log_dir(group_id, Some(branch_session_id), None)
            .await;
        // v1 anchor-reachability semantics: the MCP layer has no independent
        // view of the parent's effective (post-rewind) history, so the
        // ledger's own detached flag IS the reachability proxy — the rewind
        // path detaches every group whose anchor left the effective history
        // (`detach_groups_with_invalid_anchors`), and a still-attached group's
        // anchor is presumed reachable. `claim_canonical_checked` re-checks
        // the same flag internally; evaluating it here as the explicit
        // predicate keeps that v1 choice visible (and replaceable) at the
        // call site.
        let group_is_detached = crate::fission_ledger::read_fission_ledger_document(&log_dir)
            .ok()
            .flatten()
            .is_some_and(|document| document.group_is_detached(group_id));
        match crate::fission_ledger::claim_canonical_checked(
            &log_dir,
            group_id,
            branch_session_id,
            expected,
            |_anchor_item_id| !group_is_detached,
        ) {
            Ok(group) => serde_json::to_string_pretty(&group)
                .unwrap_or_else(|_| "ok (canonical branch claimed)".to_string()),
            Err(err) => format!("claim_fission_canonical failed: {err}"),
        }
    }

    /// Resolve the log dir whose `fission_ledger.json` carries `group_id`.
    /// Tries the in-process branch route registered at spawn time first, then
    /// the server's primary log dir, then every dir the calling session is
    /// known by (supervised parents log under `~/.intendant/logs/<id>/`) —
    /// the same candidate resolution the managed log/status handlers use. The
    /// first candidate whose ledger document knows the group wins; when none
    /// does, the first candidate is returned so the caller surfaces a clean
    /// group-not-found against the most authoritative dir.
    pub(crate) async fn resolve_fission_ledger_log_dir(
        &self,
        group_id: &str,
        branch_session_id: Option<&str>,
        session_id: Option<&str>,
    ) -> std::path::PathBuf {
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        let push = |dir: std::path::PathBuf, candidates: &mut Vec<std::path::PathBuf>| {
            if !candidates.contains(&dir) {
                candidates.push(dir);
            }
        };
        if let Some(route) = branch_session_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(crate::fission_lifecycle::branch_route)
        {
            push(route.log_dir, &mut candidates);
        }
        let (primary, session_id) = {
            let state = self.state.read().await;
            let session_id = session_id
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    let active = state.session_id.trim();
                    (!active.is_empty()).then(|| active.to_string())
                });
            (state.log_dir.clone(), session_id)
        };
        push(primary.clone(), &mut candidates);
        if let Some(session_id) = session_id {
            for dir in requested_session_log_dirs(&self.home, &primary, &session_id) {
                push(dir, &mut candidates);
            }
        }
        for dir in &candidates {
            if let Ok(Some(document)) = crate::fission_ledger::read_fission_ledger_document(dir) {
                if document
                    .groups
                    .iter()
                    .any(|group| group.group_id == group_id)
                {
                    return dir.clone();
                }
            }
        }
        candidates.into_iter().next().unwrap_or(primary)
    }

    #[tool(
        description = "Fork this Codex thread into 1-4 full-context sibling branches that run in parallel as real sessions. Each branch needs a self-contained charter (objective + optional owned write_scope); branches fork from the last completed turn and do not see the current turn. Branches with a write_scope get an isolated git worktree by default. Returns group_id, branch session ids, and worktree paths; track progress via get_status fission_ledger."
    )]
    pub(crate) async fn fission_spawn(
        &self,
        Parameters(params): Parameters<FissionSpawnParams>,
    ) -> String {
        if params.branches.is_empty() || params.branches.len() > FISSION_SPAWN_MAX_BRANCHES {
            return format!(
                "fission_spawn requires between 1 and {FISSION_SPAWN_MAX_BRANCHES} branches; got {}",
                params.branches.len()
            );
        }
        let mut branches = Vec::with_capacity(params.branches.len());
        for (idx, branch) in params.branches.iter().enumerate() {
            let objective = branch.objective.trim();
            if objective.is_empty() {
                return format!(
                    "fission_spawn branches[{idx}] requires a non-empty self-contained objective"
                );
            }
            let mut spec = serde_json::json!({ "objective": objective });
            if let Some(write_scope) = &branch.write_scope {
                spec["write_scope"] = serde_json::json!(write_scope
                    .iter()
                    .map(|path| path.trim())
                    .filter(|path| !path.is_empty())
                    .collect::<Vec<_>>());
            }
            if let Some(name) = branch
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                spec["name"] = serde_json::Value::String(name.to_string());
            }
            branches.push(spec);
        }
        let mut payload = serde_json::json!({ "branches": branches });
        if let Some(use_worktree) = params.use_worktree {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "use_worktree".to_string(),
                    serde_json::Value::Bool(use_worktree),
                );
            }
        }
        self.dispatch_codex_thread_action_and_wait(
            params.session_id.clone(),
            "fission_spawn".to_string(),
            payload,
            "fission_spawn dispatched but no spawn result was observed".to_string(),
        )
        .await
    }

    #[tool(
        description = "Manage a fission branch. op=wait blocks (capped timeout_s, default 60, max 300) until the branch is terminal and returns the group snapshot — still_running on timeout is normal. op=import returns the branch outcome (summary, changed files, raw-log pointer) into this context and marks it imported. op=cancel stops the branch session. op=detach abandons it without stopping. Detached branches cannot be waited on or imported."
    )]
    pub(crate) async fn fission_control(
        &self,
        Parameters(params): Parameters<FissionControlParams>,
    ) -> String {
        let group_id = params.group_id.trim();
        if group_id.is_empty() {
            return "fission_control requires a non-empty group_id".to_string();
        }
        let op = params.op.trim().to_ascii_lowercase();
        if !matches!(op.as_str(), "wait" | "import" | "cancel" | "detach") {
            return format!(
                "fission_control op must be `wait`, `import`, `cancel`, or `detach`; got `{}`",
                params.op.trim()
            );
        }
        let branch_session_id = params
            .branch_session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let Some(branch_session_id) = branch_session_id else {
            if op == "wait" {
                // Waiting without a branch watches for ANY branch of the
                // group to become terminal.
                return self
                    .fission_control_wait(
                        group_id,
                        None,
                        params.timeout_s,
                        params.session_id.as_deref(),
                    )
                    .await;
            }
            return format!("fission_control op={op} requires branch_session_id");
        };
        match op.as_str() {
            "wait" => {
                self.fission_control_wait(
                    group_id,
                    Some(branch_session_id),
                    params.timeout_s,
                    params.session_id.as_deref(),
                )
                .await
            }
            "import" => {
                // Stage A's `fission_import` thread-action handler injects the
                // branch outcome into the parent thread and returns it as the
                // action result message; this tool just relays that message.
                self.dispatch_codex_thread_action_and_wait(
                    params.session_id.clone(),
                    "fission_import".to_string(),
                    serde_json::json!({
                        "group_id": group_id,
                        "branch_session_id": branch_session_id,
                    }),
                    "fission_import dispatched but no import result was observed".to_string(),
                )
                .await
            }
            "cancel" => {
                self.fission_control_cancel(
                    group_id,
                    branch_session_id,
                    params.session_id.as_deref(),
                )
                .await
            }
            "detach" => {
                self.fission_control_detach(
                    group_id,
                    branch_session_id,
                    params.session_id.as_deref(),
                )
                .await
            }
            _ => unreachable!("op validated above"),
        }
    }

    pub(crate) async fn fission_control_wait(
        &self,
        group_id: &str,
        branch_session_id: Option<&str>,
        timeout_s: Option<u64>,
        session_id: Option<&str>,
    ) -> String {
        let log_dir = self
            .resolve_fission_ledger_log_dir(group_id, branch_session_id, session_id)
            .await;
        let timeout_s = clamp_fission_wait_timeout_s(timeout_s);
        match crate::fission_lifecycle::wait_for_branch_terminal(
            &log_dir,
            group_id,
            branch_session_id,
            std::time::Duration::from_secs(timeout_s),
        )
        .await
        {
            Ok(outcome) => {
                render_fission_wait_outcome(outcome, group_id, branch_session_id, timeout_s)
            }
            Err(err) => format!(
                "fission_control wait failed reading the fission ledger at {}: {err}",
                log_dir.display()
            ),
        }
    }

    pub(crate) async fn fission_control_cancel(
        &self,
        group_id: &str,
        branch_session_id: &str,
        session_id: Option<&str>,
    ) -> String {
        // Stop the live branch session through the same control-plane intent
        // as the dashboard's stop button (`ControlMsg::StopSession`); the
        // session supervisor owns the actual backend shutdown.
        self.bus
            .send(AppEvent::ControlCommand(ControlMsg::StopSession {
                session_id: branch_session_id.to_string(),
            }));
        let stop_note = format!("stop requested for branch session `{branch_session_id}`");

        let log_dir = self
            .resolve_fission_ledger_log_dir(group_id, Some(branch_session_id), session_id)
            .await;
        let (ledger_note, group) =
            match mark_fission_branch_cancelled(&log_dir, group_id, branch_session_id) {
                Ok((note, group)) => (note, Some(group)),
                Err(err) => (format!("ledger not updated: {err}"), None),
            };
        let mut result = serde_json::json!({
            "op": "cancel",
            "group_id": group_id,
            "branch_session_id": branch_session_id,
            "stop": stop_note,
            "ledger": ledger_note,
        });
        if let (Some(obj), Some(group)) = (result.as_object_mut(), group) {
            obj.insert(
                "group".to_string(),
                serde_json::to_value(group).unwrap_or_else(|_| serde_json::json!({})),
            );
        }
        serde_json::to_string_pretty(&result)
            .unwrap_or_else(|_| "ok (fission branch cancel dispatched)".to_string())
    }

    pub(crate) async fn fission_control_detach(
        &self,
        group_id: &str,
        branch_session_id: &str,
        session_id: Option<&str>,
    ) -> String {
        let log_dir = self
            .resolve_fission_ledger_log_dir(group_id, Some(branch_session_id), session_id)
            .await;
        match crate::fission_ledger::detach_group(&log_dir, group_id, FISSION_CONTROL_DETACH_REASON)
        {
            Ok(group) => {
                // Let frontends draw the severed edge: same relationship kind
                // the lineage ledger folds into a `detached` branch row.
                self.bus.send(AppEvent::SessionRelationship {
                    parent_session_id: group.parent_session_id.clone(),
                    child_session_id: branch_session_id.to_string(),
                    relationship: "fission-detached".to_string(),
                    ephemeral: false,
                });
                serde_json::to_string_pretty(&serde_json::json!({
                    "op": "detach",
                    "group_id": group_id,
                    "branch_session_id": branch_session_id,
                    "detach_reason": FISSION_CONTROL_DETACH_REASON,
                    "message": "group detached without stopping its sessions; detached branches cannot be waited on or imported",
                    "group": group,
                }))
                .unwrap_or_else(|_| "ok (fission group detached)".to_string())
            }
            Err(err) => format!("fission_control detach failed: {err}"),
        }
    }

    #[tool(
        description = "Schedule a controller restart workflow. Returns a restart ID and a completion token that must be passed to controller_turn_complete as the final controller action."
    )]
    pub(crate) async fn schedule_controller_restart(
        &self,
        Parameters(params): Parameters<ScheduleControllerRestartParams>,
    ) -> String {
        // Stdio MCP transport: owner surface (the owner's own client config).
        self.schedule_controller_restart_scoped(params, McpToolScope::Unrestricted)
            .await
    }

    pub(crate) async fn schedule_controller_restart_scoped(
        &self,
        mut params: ScheduleControllerRestartParams,
        scope: McpToolScope<'_>,
    ) -> String {
        if let Some(reason) = scope_denies_daemon_lifecycle(scope, "schedule_controller_restart") {
            return schedule_error_response(format!("Denied: {reason}"), None, None);
        }
        normalize_schedule_controller_restart_params(&mut params);
        if let Err(e) = validate_schedule_controller_restart_params(&params) {
            return schedule_error_response(e, None, None);
        }

        let restart = {
            let mut s = self.state.write().await;
            if let Some(active) = s.controller_restart.as_ref() {
                if matches!(
                    active.phase,
                    RestartPhase::AwaitingTurnComplete
                        | RestartPhase::Ready
                        | RestartPhase::Restarting
                ) {
                    return schedule_error_response(
                        format!(
                            "A restart is already active (id={}, phase={:?})",
                            active.restart_id, active.phase
                        ),
                        Some(active.restart_id.as_str()),
                        Some(active.phase),
                    );
                }
            }

            let restart = ControllerRestartState::new(&params);
            s.push_log(
                LogLevel::Info,
                format!(
                    "Controller restart scheduled for '{}' (id={})",
                    restart.controller_id, restart.restart_id
                ),
            );
            s.controller_restart = Some(restart.clone());
            persist_restart_state(&s.log_dir, &s.controller_restart);
            restart
        };

        let mut output = serde_json::json!({
            "status": "scheduled",
            "restart_id": restart.restart_id,
            "turn_complete_token": restart.turn_complete_token,
            "ok": true,
        });
        let mut command_ok = true;

        if matches!(restart.restart_after, RestartAfter::Now) {
            match self.run_scheduled_controller_restart().await {
                Ok(result) => {
                    output["execution"] = serde_json::Value::String(if result.is_empty() {
                        "ok".to_string()
                    } else {
                        result
                    });
                }
                Err(e) => {
                    command_ok = false;
                    output["execution_error"] = serde_json::Value::String(e);
                }
            }
        }
        output["ok"] = serde_json::Value::Bool(command_ok);
        let phase = {
            let s = self.state.read().await;
            s.controller_restart
                .as_ref()
                .map(restart_phase_value)
                .unwrap_or_else(|| {
                    serde_json::to_value(restart.phase).unwrap_or(serde_json::Value::Null)
                })
        };
        output["phase"] = phase;

        serde_json::to_string_pretty(&output).unwrap_or_else(|_| "{}".to_string())
    }

    #[tool(
        description = "Final handshake call from the controlling agent before ending its turn. Validates token and executes any pending scheduled restart."
    )]
    pub(crate) async fn controller_turn_complete(
        &self,
        Parameters(mut params): Parameters<ControllerTurnCompleteParams>,
    ) -> String {
        normalize_controller_turn_complete_params(&mut params);
        {
            let mut s = self.state.write().await;
            let log_dir = s.log_dir.clone();
            let Some(active) = s.controller_restart.as_mut() else {
                return restart_error_response(
                    "rejected",
                    &params.restart_id,
                    None,
                    "No controller restart is scheduled".to_string(),
                );
            };

            if active.restart_id != params.restart_id {
                return restart_error_response(
                    "rejected",
                    &params.restart_id,
                    Some(active.phase),
                    "restart_id does not match the active restart".to_string(),
                );
            }
            if active.turn_complete_token != params.turn_complete_token {
                return restart_error_response(
                    "rejected",
                    &params.restart_id,
                    Some(active.phase),
                    "turn_complete_token is invalid".to_string(),
                );
            }
            if !matches!(active.phase, RestartPhase::AwaitingTurnComplete) {
                return restart_error_response(
                    "rejected",
                    &params.restart_id,
                    Some(active.phase),
                    format!(
                        "Restart is not awaiting completion (phase={:?})",
                        active.phase
                    ),
                );
            }

            active.handoff_summary = params.handoff_summary.clone();
            active.completion_status = params.status.clone();
            active.phase = RestartPhase::Ready;
            active.updated_at = ControllerRestartState::now_string();
            let restart_id = active.restart_id.clone();
            let snapshot = s.controller_restart.clone();
            persist_restart_state(&log_dir, &snapshot);
            s.push_log(
                LogLevel::Info,
                format!("Controller turn complete acknowledged (id={})", restart_id),
            );
        }

        match self.run_scheduled_controller_restart().await {
            Ok(result) => {
                let mut output = serde_json::json!({
                    "status": "completed",
                    "restart_id": params.restart_id,
                    "ok": true,
                });
                output["execution"] = serde_json::Value::String(if result.is_empty() {
                    "ok".to_string()
                } else {
                    result
                });
                let phase = {
                    let s = self.state.read().await;
                    s.controller_restart
                        .as_ref()
                        .map(restart_phase_value)
                        .unwrap_or(serde_json::Value::Null)
                };
                output["phase"] = phase;
                serde_json::to_string_pretty(&output).unwrap_or_else(|_| "{}".to_string())
            }
            Err(e) => {
                let phase = {
                    let s = self.state.read().await;
                    s.controller_restart.as_ref().map(|r| r.phase)
                };
                restart_error_response("restart_pending", &params.restart_id, phase, e)
            }
        }
    }

    #[tool(
        description = "Get the current controller restart state, if any. Returns null when no restart is tracked."
    )]
    pub(crate) async fn get_restart_status(&self) -> String {
        let s = self.state.read().await;
        let value = restart_state_public_value(s.controller_restart.as_ref());
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "null".to_string())
    }

    #[tool(description = "Cancel a scheduled controller restart.")]
    pub(crate) async fn cancel_controller_restart(
        &self,
        Parameters(params): Parameters<CancelControllerRestartParams>,
    ) -> String {
        // Stdio MCP transport: owner surface (the owner's own client config).
        self.cancel_controller_restart_scoped(params, McpToolScope::Unrestricted)
            .await
    }

    pub(crate) async fn cancel_controller_restart_scoped(
        &self,
        mut params: CancelControllerRestartParams,
        scope: McpToolScope<'_>,
    ) -> String {
        if let Some(reason) = scope_denies_daemon_lifecycle(scope, "cancel_controller_restart") {
            return schedule_error_response(format!("Denied: {reason}"), None, None);
        }
        normalize_cancel_controller_restart_params(&mut params);
        let mut s = self.state.write().await;
        let log_dir = s.log_dir.clone();
        let requested_restart_id = params.restart_id.as_deref();
        let Some(active) = s.controller_restart.as_mut() else {
            return schedule_error_response(
                "No controller restart is scheduled".to_string(),
                requested_restart_id,
                None,
            );
        };

        if let Some(expected_id) = requested_restart_id {
            if expected_id != active.restart_id {
                return schedule_error_response(
                    format!(
                        "restart_id '{}' does not match active '{}'",
                        expected_id, active.restart_id
                    ),
                    Some(active.restart_id.as_str()),
                    Some(active.phase),
                );
            }
        }

        active.phase = RestartPhase::Cancelled;
        active.updated_at = ControllerRestartState::now_string();
        active.last_result = Some("Cancelled by operator".to_string());
        let restart_id = active.restart_id.clone();
        let snapshot = s.controller_restart.clone();
        persist_restart_state(&log_dir, &snapshot);
        s.push_log(
            LogLevel::Info,
            format!("Controller restart cancelled (id={})", restart_id),
        );
        serde_json::json!({
            "status": "cancelled",
            "ok": true,
            "restart_id": restart_id,
            "phase": RestartPhase::Cancelled,
        })
        .to_string()
    }

    #[tool(
        description = "Request graceful controller-loop halt. By default this blocks all future cycles until cleared; set persistent=false for one-shot halt-after-cycle behavior."
    )]
    pub(crate) async fn request_controller_loop_halt(
        &self,
        Parameters(params): Parameters<RequestControllerLoopHaltParams>,
    ) -> String {
        let loop_dir = controller_loop_dir();
        let persistent = params.persistent.unwrap_or(true);
        if let Err(e) = request_loop_halt_marker(&loop_dir, persistent) {
            return serde_json::json!({
                "ok": false,
                "error": e,
            })
            .to_string();
        }
        self.state
            .read()
            .await
            .invalidate_controller_loop_raw_status_cache();
        collect_controller_loop_status(&loop_dir).to_string()
    }

    #[tool(description = "Clear controller-loop halt flags so future cycles may start again.")]
    pub(crate) async fn clear_controller_loop_halt(&self) -> String {
        let loop_dir = controller_loop_dir();
        if let Err(e) = clear_loop_halt_markers(&loop_dir) {
            return serde_json::json!({
                "ok": false,
                "error": e,
            })
            .to_string();
        }
        self.state
            .read()
            .await
            .invalidate_controller_loop_raw_status_cache();
        collect_controller_loop_status(&loop_dir).to_string()
    }

    #[tool(
        description = "Intervene in the active controller loop: mode='stop' requests graceful stop; mode='abort' requests immediate kill."
    )]
    pub(crate) async fn intervene_controller_loop(
        &self,
        Parameters(params): Parameters<InterveneControllerLoopParams>,
    ) -> String {
        let loop_dir = controller_loop_dir();
        match request_loop_intervention_marker(&loop_dir, &params.mode) {
            Ok(intervention) => {
                self.state
                    .read()
                    .await
                    .invalidate_controller_loop_raw_status_cache();
                let mut status = collect_controller_loop_status(&loop_dir);
                add_controller_loop_intervention_report(&mut status, &intervention);
                serde_json::json!({
                    "ok": true,
                    "mode": intervention.mode.as_str(),
                    "intervention": controller_loop_intervention_report(&intervention),
                    "status": status,
                })
                .to_string()
            }
            Err(e) => serde_json::json!({
                "ok": false,
                "error": e,
            })
            .to_string(),
        }
    }

    #[tool(
        description = "Get normalized controller-loop health: latest run pointers, halt/intervention flags, lock owner, and active wrapper/codex PID counts."
    )]
    pub(crate) async fn get_controller_loop_status(&self) -> String {
        collect_controller_loop_status_with_state(&controller_loop_dir(), &self.state)
            .await
            .to_string()
    }
}
