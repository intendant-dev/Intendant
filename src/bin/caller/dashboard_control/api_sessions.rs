//! Session-scoped control requests: request/stream task spawns, session
//! lists and streams, detail/report/history, current-session uploads,
//! rollback/redo/prune/changes, context snapshots, and session search.

use super::*;

pub(crate) fn spawn_control_request(
    id: String,
    method: String,
    params: Option<serde_json::Value>,
    runtime: ControlRuntime,
    task_tx: mpsc::Sender<SequencedTaskResponse>,
    pending_requests: &mut PendingControlRequests,
) {
    let (cancel, generation, slot) = pending_requests.admit(&id);
    tokio::spawn(async move {
        // RAII: the slot frees when THIS task exits, so the 64-slot
        // admission bound covers ALL live work. The handler runs to
        // completion even when superseded — dropping the future
        // mid-flight would detach an in-flight spawn_blocking segment
        // and let its work (and queue position on the blocking pool)
        // escape the bound; a cancelled predecessor therefore keeps its
        // slot while it drains, and rapid same-id cycling saturates the
        // bound and gets refused instead of occupying the pool.
        // Handlers that poll the token still stop early.
        let _slot = slot;
        let response = control_request_response(id, method, params, runtime, cancel.clone()).await;
        if cancel.is_cancelled() {
            // Superseded: stale output must not reach the wire.
            return;
        }
        // The channel wait is cancellable too — a completed-but-stale
        // response must not sit queued holding a full payload.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = task_tx.send((generation, response)) => {}
        }
    });
}

/// The spawned request lane's one method→handler binding
/// (transport-unification S11): byte-capable methods answer as complete
/// task responses (`byte_stream_*` sequences, with their JSON error
/// shapes riding the same task envelope); every other declared method
/// produces its single JSON response frame through
/// [`control_request_frame`], wrapped into the task envelope once at
/// this seam. Each arm's body is the tunnel's transport edge — param
/// decode, ambient resolution, the lane adapter — around the shared
/// neutral core.
pub(crate) async fn control_request_response(
    id: String,
    method: String,
    params: Option<serde_json::Value>,
    runtime: ControlRuntime,
    cancel: CancellationToken,
) -> ControlTaskResponse {
    match method.as_str() {
        "api_session_report" => {
            api_session_report_task_response(id, params.as_ref(), &runtime).await
        }
        "api_session_current_upload_raw" => {
            api_session_current_upload_raw_task_response(id, params.as_ref(), &runtime).await
        }
        "api_recording_asset" => {
            api_recording_asset_task_response(id, params.as_ref(), &runtime).await
        }
        "api_session_recording_asset" => {
            api_session_recording_asset_task_response(id, params.as_ref()).await
        }
        "api_session_frame_asset" => {
            api_session_frame_asset_task_response(id, params.as_ref()).await
        }
        "api_fs_read" => api_fs_read_task_response(id, params.as_ref()).await,
        "api_transfer_download_read" => {
            api_transfer_download_read_task_response(id, params.as_ref(), &runtime).await
        }
        _ => {
            let frame = control_request_frame(id.clone(), method, params, runtime, cancel).await;
            ControlTaskResponse {
                id,
                frame,
                byte_stream: None,
                done: true,
            }
        }
    }
}

pub(crate) fn spawn_control_stream(
    id: String,
    method: String,
    params: Option<serde_json::Value>,
    task_tx: mpsc::Sender<SequencedTaskResponse>,
    pending_requests: &mut PendingControlRequests,
) {
    let (cancel, generation, slot) = pending_requests.admit(&id);
    tokio::spawn(async move {
        // Same RAII contract as the request lane, with one refinement: a
        // mid-stream framer exit must NOT free the slot while the line
        // producer's cancellation is still unwinding. The framer cancels and
        // aborts the producer, drops its receiver, then hands the slot to a
        // waiter that frees it only when the source task actually exits (see
        // `cancel_producer_and_hold_slot_until_exit`).
        match method.as_str() {
            "api_sessions_stream" => {
                stream_sessions_response(
                    id,
                    params.as_ref(),
                    task_tx,
                    generation,
                    cancel,
                    Some(slot),
                )
                .await;
            }
            _ => {
                let _slot = slot;
                let frame = serde_json::json!({
                    "t": "stream_end",
                    "id": id,
                    "ok": false,
                    "error": format!("unknown stream method: {method}"),
                });
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {}
                    _ = task_tx.send((
                        generation,
                        ControlTaskResponse {
                            id,
                            frame,
                            byte_stream: None,
                            done: true,
                        },
                    )) => {}
                }
            }
        }
    });
}

/// Test the client-egress path end to end: force a tiny provider call
/// through the relay for `kind` — even when a local key or lease exists —
/// and return the model's reply. The fueling panel's "test relay" button
/// and the E2E validator's deterministic hook.
pub(crate) async fn api_credential_egress_probe_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let kind = params
        .and_then(|p| optional_string_param(p, &["kind"]))
        .unwrap_or_default();
    let model = params.and_then(|p| optional_string_param(p, &["model"]));
    let provider: Box<dyn crate::provider::ChatProvider> = match kind.as_str() {
        crate::credential_egress::KIND_ANTHROPIC => {
            Box::new(crate::provider::AnthropicProvider::new_client_egress(
                model.unwrap_or_else(|| "claude-haiku-4-5-20251001".to_string()),
                200_000,
                256,
            ))
        }
        crate::credential_egress::KIND_GEMINI => {
            Box::new(crate::provider::GeminiProvider::new_client_egress(
                model.unwrap_or_else(|| "gemini-2.5-flash".to_string()),
                200_000,
                256,
            ))
        }
        other => {
            return dashboard_control_error_response(
                id,
                format!(
                    "egress probe supports {} and {}, not {other:?}",
                    crate::credential_egress::KIND_ANTHROPIC,
                    crate::credential_egress::KIND_GEMINI
                ),
            )
        }
    };
    let probe_message = crate::conversation::Message {
        role: "user".to_string(),
        content: "Reply with the single word: pong".to_string(),
        ..Default::default()
    };
    match provider.chat(&[probe_message]).await {
        Ok(response) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": true,
            "result": { "text": response.content, "model": provider.model() },
        }),
        Err(error) => dashboard_control_error_response(id, format!("egress probe failed: {error}")),
    }
}

/// The tunnel's `api_access_connect_unclaim` twin: the S6 neutral core
/// under the family's historical ok/error envelope (the transport edge
/// hands over this daemon's project root).
pub(crate) async fn api_access_connect_unclaim_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_ok_error_response(
        id,
        crate::web_gateway::access_connect_unclaim_api_response(runtime.project_root.clone()).await,
        "connect unclaim",
    )
}

/// The JSON half of the spawned lane's binding: one arm per method,
/// each producing the single `response` frame its wire shape has always
/// been. Split from [`control_request_response`] so the byte-capable
/// arms above can keep the task-response envelope without re-wrapping
/// every JSON arm.
pub(crate) async fn control_request_frame(
    id: String,
    method: String,
    params: Option<serde_json::Value>,
    runtime: ControlRuntime,
    cancel: CancellationToken,
) -> serde_json::Value {
    if cancel.is_cancelled() {
        return cancelled_control_response(id, true);
    }
    match method.as_str() {
        "api_credential_egress_probe" => {
            api_credential_egress_probe_response(id, params.as_ref()).await
        }
        "api_access_connect_unclaim" => api_access_connect_unclaim_response(id, &runtime).await,
        "api_sessions" => api_sessions_response(id, params.as_ref()).await,
        "api_session_detail" => api_session_detail_response(id, params.as_ref()).await,
        "api_session_delete" => api_session_delete_response(id, params.as_ref()).await,
        "api_session_agent_output" => api_session_agent_output_response(id, params.as_ref()).await,
        "api_session_current_agent_output" => {
            api_session_current_agent_output_response(id, params.as_ref(), &runtime).await
        }
        "api_session_current_history" => api_session_current_history_response(id, &runtime).await,
        "api_session_current_rollback" => {
            api_session_current_rollback_response(id, params.as_ref(), &runtime).await
        }
        "api_session_current_redo" => api_session_current_redo_response(id, &runtime).await,
        "api_session_current_prune" => api_session_current_prune_response(id, &runtime).await,
        "api_session_current_changes" => {
            api_session_current_changes_response(id, params.as_ref(), &runtime).await
        }
        "api_session_context_snapshot" => {
            api_session_context_snapshot_response(id, params.as_ref()).await
        }
        "api_codex_cloud_workers" => {
            api_codex_cloud_workers_response(id, params.as_ref(), &runtime).await
        }
        "api_codex_cloud_submit" => api_codex_cloud_submit_response(id, params.as_ref()).await,
        "api_agenda_list" => api_agenda_list_response(id, params.as_ref(), &runtime).await,
        "api_agenda_item" => api_agenda_item_response(id, params.as_ref(), &runtime).await,
        "api_agenda_ops" => api_agenda_ops_response(id, params.as_ref(), &runtime).await,
        "api_agenda_occurrences" => {
            api_agenda_occurrences_response(id, params.as_ref(), &runtime).await
        }
        "api_agenda_op" => api_agenda_op_response(id, params.as_ref(), &runtime).await,
        "api_agenda_definitions" => api_agenda_definitions_response(id, &runtime).await,
        "api_agenda_definition_add" => {
            api_agenda_definition_add_response(id, params.as_ref(), &runtime).await
        }
        "api_agenda_definition_remove" => {
            api_agenda_definition_remove_response(id, params.as_ref(), &runtime).await
        }
        "api_agenda_sealed" => api_agenda_sealed_response(id, params.as_ref(), &runtime).await,
        "api_agenda_stamp" => api_agenda_stamp_response(id, params.as_ref(), &runtime).await,
        "api_agenda_ref_drift" => {
            api_agenda_ref_drift_response(id, params.as_ref(), &runtime).await
        }
        "api_agenda_ref_content" => {
            api_agenda_ref_content_response(id, params.as_ref(), &runtime).await
        }
        "api_agenda_pr_state" => api_agenda_pr_state_response(id, params.as_ref(), &runtime).await,
        "api_agenda_reminder_policy" => {
            api_agenda_reminder_policy_response(id, params.as_ref(), &runtime).await
        }
        "api_daemon_handover" => api_daemon_handover_response(id, &runtime).await,
        "api_plugins_list" => api_plugins_list_response(id).await,
        "api_plugin_set_enabled" => api_plugin_set_enabled_response(id, params.as_ref()).await,
        "api_skills_list" => api_skills_list_response(id).await,
        "api_skill_set_enabled" => {
            api_skill_set_enabled_response(id, params.as_ref(), &runtime).await
        }
        "api_skill_add" => api_skill_add_response(id, params.as_ref(), &runtime).await,
        "api_skill_remove" => api_skill_remove_response(id, params.as_ref()).await,
        "api_memory_search" => api_memory_search_response(id, params.as_ref(), &runtime).await,
        "api_memory_claim" => api_memory_claim_response(id, params.as_ref(), &runtime).await,
        "api_memory_propose" => api_memory_propose_response(id, params.as_ref(), &runtime).await,
        "api_memory_judge" => api_memory_judge_response(id, params.as_ref(), &runtime).await,
        "api_session_current_uploads" => api_session_current_uploads_response(id, &runtime).await,
        "api_session_current_upload_delete" => {
            api_session_current_upload_delete_response(id, params.as_ref(), &runtime).await
        }
        "api_transfer_jobs" => api_transfer_jobs_response(id, params.as_ref(), &runtime).await,
        "api_transfer_job_create" => {
            api_transfer_job_create_response(id, params.as_ref(), &runtime).await
        }
        "api_transfer_job_delete" => {
            api_transfer_job_delete_response(id, params.as_ref(), &runtime).await
        }
        "api_transfer_upload_commit" => {
            api_transfer_upload_commit_response(id, params.as_ref(), &runtime).await
        }
        "api_media_clip_start" => {
            api_media_clip_start_response(id, params.as_ref(), &runtime).await
        }
        "api_media_clip_end" => api_media_clip_end_response(id, params.as_ref(), &runtime).await,
        "api_media_clip_cancel" => {
            api_media_clip_cancel_response(id, params.as_ref(), &runtime).await
        }
        "api_fs_stat" => api_fs_stat_response(id, params.as_ref()).await,
        "api_fs_list" => api_fs_list_response(id, params.as_ref()).await,
        "api_fs_mkdir" => api_fs_mkdir_response(id, params.as_ref()).await,
        "api_fs_rename" => api_fs_rename_response(id, params.as_ref()).await,
        "api_fs_delete" => api_fs_delete_response(id, params.as_ref()).await,
        "api_sessions_search" => api_sessions_search_response(id, params.as_ref(), cancel).await,
        "api_sessions_message_search" => {
            api_sessions_message_search_response(id, params.as_ref()).await
        }
        "api_settings" => api_settings_response(id, &runtime).await,
        "api_settings_save" => api_settings_save_response(id, params.as_ref(), &runtime).await,
        "api_control_msg" => api_control_msg_response(id, params.as_ref(), &runtime).await,
        "api_session_control_msg" => {
            api_session_control_msg_response(id, params.as_ref(), &runtime).await
        }
        "api_dashboard_action_msg" => {
            api_dashboard_action_msg_response(id, params.as_ref(), &runtime).await
        }
        "api_diagnostics_visual_freshness" => {
            // The transport edge resolves the ambient state dir; the
            // handler below it is path-parameterized (hermeticity
            // convention).
            api_diagnostics_visual_freshness_response(
                id,
                params.as_ref(),
                crate::platform::intendant_home(),
            )
            .await
        }
        "api_key_status" => frame_api_json_body_response(
            id,
            crate::web_gateway::api_key_status_api_response(),
            "api key status",
        ),
        "api_claude_auth_start" => {
            api_claude_auth_start_response(id, params.as_ref(), &runtime).await
        }
        "api_claude_auth_status" => api_claude_auth_status_response(id, &runtime).await,
        "api_claude_auth_code" => {
            api_claude_auth_code_response(id, params.as_ref(), &runtime).await
        }
        "api_claude_auth_cancel" => api_claude_auth_cancel_response(id, &runtime).await,
        "api_agy_auth_start" => api_agy_auth_start_response(id, params.as_ref(), &runtime).await,
        "api_agy_auth_status" => api_agy_auth_status_response(id, &runtime).await,
        "api_agy_auth_code" => api_agy_auth_code_response(id, params.as_ref(), &runtime).await,
        "api_agy_auth_cancel" => api_agy_auth_cancel_response(id, &runtime).await,
        "api_codex_auth_start" => {
            api_codex_auth_start_response(id, params.as_ref(), &runtime).await
        }
        "api_codex_auth_status" => api_codex_auth_status_response(id, &runtime).await,
        "api_codex_auth_cancel" => api_codex_auth_cancel_response(id, &runtime).await,
        "api_kimi_auth_start" => api_kimi_auth_start_response(id, params.as_ref(), &runtime).await,
        "api_kimi_auth_status" => api_kimi_auth_status_response(id, &runtime).await,
        "api_kimi_auth_cancel" => api_kimi_auth_cancel_response(id, &runtime).await,
        "api_external_agents" => frame_api_json_body_response(
            id,
            crate::web_gateway::external_agents_api_response(
                runtime.project_root.as_deref(),
                // Same seam: the edge resolves home and the state root.
                &crate::platform::home_dir(),
                &crate::platform::intendant_home(),
                // The HTTP twin's `?refresh=1` rides the tunnel as a
                // `refresh` param; both spellings the query lane
                // accepts land here as strings or a bare bool.
                params
                    .as_ref()
                    .and_then(|p| p.get("refresh"))
                    .is_some_and(|flag| {
                        flag == &serde_json::Value::Bool(true) || flag == "1" || flag == "true"
                    }),
                Some(&runtime.bus),
            ),
            "external agents",
        ),
        "api_external_agent_install" => frame_api_response(
            id,
            crate::web_gateway::external_agent_install_api_response(
                &params_body_text(params.as_ref()),
                runtime.bus.clone(),
                // Same seam: the edge resolves the state root.
                crate::platform::intendant_home(),
            )
            .await,
            "external agent install",
        ),
        "api_api_keys_save" => {
            api_api_keys_save_response(
                id,
                params.as_ref(),
                runtime.grant.access_principal().id,
                runtime.grant.custody_origin_class(),
            )
            .await
        }
        "api_github_integration_save" => {
            api_github_integration_save_response(
                id,
                params.as_ref(),
                &runtime,
                runtime.grant.access_principal().id,
                runtime.grant.custody_origin_class(),
            )
            .await
        }
        "api_github_integration_status" => {
            api_github_integration_status_response(id, &runtime).await
        }
        "api_github_installations" => api_github_installations_response(id).await,
        "api_github_repositories" => api_github_repositories_response(id).await,
        "api_github_integration_remove" => {
            api_github_integration_remove_response(
                id,
                &runtime,
                runtime.grant.access_principal().id,
                runtime.grant.custody_origin_class(),
            )
            .await
        }
        "api_voice_session" => api_voice_session_response(id, &runtime).await,
        "api_project_root" => frame_api_json_body_response(
            id,
            crate::web_gateway::project_root_api_response(runtime.project_root.as_deref()),
            "project root",
        ),
        "api_displays" => api_displays_response(id, &runtime).await,
        "api_recordings" => api_recordings_response(id, &runtime).await,
        "api_session_recordings" => api_session_recordings_response(id, params.as_ref()).await,
        "api_browser_workspace_snapshot" => {
            api_browser_workspace_snapshot_response(id, &runtime.bus, &runtime.grant).await
        }
        "api_state_snapshot" => api_state_snapshot_response(id, &runtime).await,
        "api_display_bootstrap" => api_display_bootstrap_response(id, &runtime).await,
        "api_display_webrtc_signal" => {
            api_display_webrtc_signal_response(id, params.as_ref(), &runtime).await
        }
        "api_display_input_authority_snapshot" => {
            api_display_input_authority_snapshot_response(id, &runtime).await
        }
        "api_display_input_authority_request" => {
            api_display_input_authority_request_response(id, params.as_ref(), &runtime).await
        }
        "api_display_input_authority_release" => {
            api_display_input_authority_release_response(id, params.as_ref(), &runtime).await
        }
        "api_session_log_replay" => api_session_log_replay_response(id, &runtime).await,
        "api_external_session_activity_replay" => {
            api_external_session_activity_replay_response(id, &runtime).await
        }
        "api_dashboard_bootstrap" => api_dashboard_bootstrap_response(id, &runtime).await,
        "api_worktrees" => api_worktrees_response(id, &runtime).await,
        "api_worktrees_inspect" => {
            api_worktrees_inspect_response(id, params.as_ref(), &runtime).await
        }
        "api_worktrees_scan" => api_worktrees_scan_response(id, &runtime).await,
        "api_worktrees_remove" => {
            api_worktrees_remove_response(id, params.as_ref(), &runtime).await
        }
        "api_worktrees_clean" => api_worktrees_clean_response(id, params.as_ref(), &runtime).await,
        "api_worktrees_merge" => api_worktrees_merge_response(id, params.as_ref(), &runtime).await,
        "api_session_fork_points" => api_session_fork_points_response(id, params.as_ref()).await,
        "api_session_background_tasks" => {
            api_session_background_tasks_response(id, params.as_ref()).await
        }
        "api_session_background_task_output" => {
            api_session_background_task_output_response(id, params.as_ref()).await
        }
        "api_managed_context_records" => {
            api_managed_context_response(id, "records", params.as_ref(), &runtime).await
        }
        "api_managed_context_anchors" => {
            api_managed_context_response(id, "anchors", params.as_ref(), &runtime).await
        }
        "api_managed_context_fission" => {
            api_managed_context_response(id, "fission", params.as_ref(), &runtime).await
        }
        "api_mcp_tool_call" => api_mcp_tool_call_response(id, params.as_ref(), &runtime).await,
        "api_peer_add" => api_peer_add_response(id, params.as_ref(), &runtime).await,
        "api_peer_remove" => api_peer_remove_response(id, params.as_ref(), &runtime).await,
        "api_peer_eligible" => api_peer_eligible_response(id, params.as_ref(), &runtime).await,
        "api_peer_message" => api_peer_message_response(id, params.as_ref(), &runtime).await,
        "api_peer_task" => api_peer_task_response(id, params.as_ref(), &runtime).await,
        "api_peer_approval" => api_peer_approval_response(id, params.as_ref(), &runtime).await,
        "api_peer_session_control" => {
            api_peer_session_control_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_session_detail" => {
            api_peer_session_detail_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_webrtc_signal" => {
            api_peer_webrtc_signal_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_file_transfer_signal" => {
            api_peer_file_transfer_signal_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_dashboard_control_signal" => {
            api_peer_dashboard_control_signal_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_pairing_invite" => {
            api_peer_pairing_invite_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_pairing_join" => {
            api_peer_pairing_join_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_pairing_request_access" => {
            api_peer_pairing_request_access_response(id, params.as_ref()).await
        }
        "api_peer_pairing_request_access_poll" => {
            api_peer_pairing_request_access_poll_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_pairing_requests" => api_peer_pairing_requests_response(id).await,
        "api_peer_pairing_request_decision" => {
            api_peer_pairing_request_decision_response(id, params.as_ref(), &runtime).await
        }
        "api_peer_pairing_identities" => api_peer_pairing_identities_response(id).await,
        "api_peer_pairing_identity_revoke" => {
            api_peer_pairing_identity_revoke_response(id, params.as_ref()).await
        }
        "api_coordinator_route" => {
            api_coordinator_route_response(id, params.as_ref(), &runtime).await
        }
        _ => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("unknown method: {method}"),
        }),
    }
}

/// The tunnel's `api_sessions_stream` twin (S10): the transport edge
/// parses its own limit vocabulary, the S10 neutral core spawns the ONE
/// line source both lanes share, and the `stream_*` framer below is
/// this lane's writer.
pub(crate) async fn stream_sessions_response(
    id: String,
    params: Option<&serde_json::Value>,
    task_tx: mpsc::Sender<SequencedTaskResponse>,
    generation: u64,
    cancel: CancellationToken,
    slot: Option<LiveWorkSlot>,
) {
    let requested_limit = sessions_stream_requested_limit(params);
    let crate::web_gateway::ApiResponse::Stream { stream, .. } =
        crate::web_gateway::sessions_stream_api_response(requested_limit)
    else {
        // The sessions-stream core always answers on the Stream lane; a
        // buffered response reaching this framer is a wiring bug.
        let _ = task_tx
            .send((
                generation,
                ControlTaskResponse {
                    id: id.clone(),
                    frame: serde_json::json!({
                        "t": "stream_end",
                        "id": id,
                        "ok": false,
                        "error": "session stream returned a buffered response",
                    }),
                    byte_stream: None,
                    done: true,
                },
            ))
            .await;
        return;
    };
    stream_json_lines_response(
        id,
        "api_sessions_stream".to_string(),
        stream,
        task_tx,
        generation,
        cancel,
        slot,
    )
    .await;
}

/// Stop useful producer work immediately, but retain `slot` until the source
/// task really exits. Aborting a running `spawn_blocking` task is cooperative
/// only, so the detached waiter owns the admission slot through its actual
/// completion.
fn cancel_producer_and_hold_slot_until_exit(
    slot: Option<LiveWorkSlot>,
    line_rx: mpsc::Receiver<String>,
    source: tokio::task::JoinHandle<()>,
    producer_cancellation: CancellationToken,
) {
    producer_cancellation.cancel();
    drop(line_rx);
    source.abort();
    tokio::spawn(async move {
        let _slot = slot;
        let _ = source.await;
    });
}

async fn send_stream_task_or_cancel(
    task_tx: &mpsc::Sender<SequencedTaskResponse>,
    task: SequencedTaskResponse,
    cancel: &CancellationToken,
) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        result = task_tx.send(task) => result.is_ok(),
    }
}

#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
pub(crate) async fn stream_json_lines_response(
    id: String,
    method: String,
    stream: crate::web_gateway::LineStream,
    task_tx: mpsc::Sender<SequencedTaskResponse>,
    generation: u64,
    cancel: CancellationToken,
    slot: Option<LiveWorkSlot>,
) {
    let crate::web_gateway::LineStream {
        lines: mut line_rx,
        source: mut stream_task,
        cancellation: producer_cancellation,
    } = stream;
    if cancel.is_cancelled() {
        return cancel_producer_and_hold_slot_until_exit(
            slot,
            line_rx,
            stream_task,
            producer_cancellation,
        );
    }

    if !send_stream_task_or_cancel(
        &task_tx,
        (
            generation,
            ControlTaskResponse {
                id: id.clone(),
                frame: serde_json::json!({
                    "t": "stream_start",
                    "id": id,
                    "method": method,
                }),
                byte_stream: None,
                done: false,
            },
        ),
        &cancel,
    )
    .await
    {
        return cancel_producer_and_hold_slot_until_exit(
            slot,
            line_rx,
            stream_task,
            producer_cancellation,
        );
    }

    let mut seq: u64 = 0;
    loop {
        let next_line = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return cancel_producer_and_hold_slot_until_exit(
                    slot,
                    line_rx,
                    stream_task,
                    producer_cancellation,
                );
            }
            line = line_rx.recv() => line,
        };
        let Some(line) = next_line else {
            // recv() == None: the producer exited — the loop ends and the
            // slot may now die with this framer.
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let event = match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(event) => event,
            Err(e) => {
                let frame = serde_json::json!({
                    "t": "stream_end",
                    "id": id,
                    "ok": false,
                    "error": format!("session stream returned invalid JSON: {e}"),
                });
                cancel_producer_and_hold_slot_until_exit(
                    slot,
                    line_rx,
                    stream_task,
                    producer_cancellation,
                );
                let _ = send_stream_task_or_cancel(
                    &task_tx,
                    (
                        generation,
                        ControlTaskResponse {
                            id,
                            frame,
                            byte_stream: None,
                            done: true,
                        },
                    ),
                    &cancel,
                )
                .await;
                return;
            }
        };
        let chunk_id = format!("{id}:{seq}");
        let frame = serde_json::json!({
            "t": "stream_event",
            "id": id,
            "seq": seq,
            "chunk_id": chunk_id,
            "event": event,
        });
        seq = seq.saturating_add(1);
        if !send_stream_task_or_cancel(
            &task_tx,
            (
                generation,
                ControlTaskResponse {
                    id: id.clone(),
                    frame,
                    byte_stream: None,
                    done: false,
                },
            ),
            &cancel,
        )
        .await
        {
            return cancel_producer_and_hold_slot_until_exit(
                slot,
                line_rx,
                stream_task,
                producer_cancellation,
            );
        }
    }

    let source_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return cancel_producer_and_hold_slot_until_exit(
                slot,
                line_rx,
                stream_task,
                producer_cancellation,
            );
        }
        result = &mut stream_task => result,
    };
    let frame = match source_result {
        Ok(()) => serde_json::json!({
            "t": "stream_end",
            "id": id,
            "ok": true,
            "result": {
                "events": seq,
            },
        }),
        Err(e) => serde_json::json!({
            "t": "stream_end",
            "id": id,
            "ok": false,
            "error": format!("session stream task failed: {e}"),
        }),
    };
    let _ = send_stream_task_or_cancel(
        &task_tx,
        (
            generation,
            ControlTaskResponse {
                id,
                frame,
                byte_stream: None,
                done: true,
            },
        ),
        &cancel,
    )
    .await;
}

/// The tunnel's sessions-stream limit vocabulary, parsed at this
/// transport's edge into the neutral core's `Option<usize>` (`None` =
/// unlimited). Byte-for-byte the semantics of the retired
/// params→request-line synthesis composed with the HTTP lane's
/// `session_list_limit_from_request` (the equivalence pins live in the
/// tests): absent `limit` and the "all"/"full" escapes are unlimited;
/// invalid shapes (zero, negatives, floats, non-numeric strings, other
/// JSON types — including the historical `"unlimited"` quirk, which
/// only the HTTP query vocabulary accepts) collapse to
/// `CONTROL_DEFAULT_SESSION_LIMIT`; everything is capped at the HTTP
/// lane's `SESSION_LIST_LIMIT`.
pub(crate) fn sessions_stream_requested_limit(params: Option<&serde_json::Value>) -> Option<usize> {
    let limit_value = params?.get("limit")?;
    let limit = match limit_value {
        serde_json::Value::String(value) => {
            let value = value.trim();
            if value.eq_ignore_ascii_case("all") || value.eq_ignore_ascii_case("full") {
                return None;
            }
            value
                .parse::<usize>()
                .ok()
                .filter(|limit| *limit > 0)
                .unwrap_or(CONTROL_DEFAULT_SESSION_LIMIT)
        }
        serde_json::Value::Number(value) => value
            .as_u64()
            .and_then(|limit| usize::try_from(limit).ok())
            .filter(|limit| *limit > 0)
            .unwrap_or(CONTROL_DEFAULT_SESSION_LIMIT),
        _ => CONTROL_DEFAULT_SESSION_LIMIT,
    };
    Some(limit.min(crate::web_gateway::SESSION_LIST_LIMIT))
}

pub(crate) fn cancelled_control_response(id: String, existed: bool) -> serde_json::Value {
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": false,
        "cancelled": true,
        "error": if existed {
            "request cancelled"
        } else {
            "request not found or already completed"
        },
    })
}

pub(crate) async fn api_session_detail_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Transport edge: resolve the real home once; the parity fixtures
    // drive the `_from_home` variant with an injected temp home.
    api_session_detail_response_from_home(id, params, &crate::platform::home_dir()).await
}

pub(crate) async fn api_session_detail_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    home: &std::path::Path,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = string_param(&params, &["session_id", "sessionId", "id"]);
    if session_id.is_empty() {
        return serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": "missing session_id",
        });
    }
    let source = string_param(&params, &["source"]).trim().to_string();
    let source = if source.is_empty() {
        "intendant".to_string()
    } else {
        source
    };
    // Transport-owned decode: the tunnel trims the id (the paged body
    // helper always did); HTTP passes the raw path segment.
    let session_id = session_id.trim().to_string();
    let limit = control_session_detail_limit(&params);
    let before = control_session_detail_before(&params);
    // Anchored-read parameter (message-search C2): the tunnel's params
    // are structured, so `locate` may arrive as the locator JSON object
    // itself — stringify it into the same wire form the HTTP lane's
    // query parameter carries (raw JSON or base64url). Non-string
    // non-object values stringify too and fail parsing as 400, like any
    // malformed locate.
    let locate = params.get("locate").and_then(|value| match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(raw) => Some(raw.clone()),
        other => Some(other.to_string()),
    });
    let home = home.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_detail_api_response(
            &home,
            &session_id,
            &source,
            limit,
            before,
            locate.as_deref(),
        )
    })
    .await;
    match result {
        Ok(response) => frame_api_json_body_response_preserialized(id, response, "session detail"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("session detail task failed: {e}"),
        }),
    }
}

pub(crate) async fn api_session_report_task_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> ControlTaskResponse {
    // Transport edge: resolve the real home once; the parity fixtures
    // drive the `_from_home` variant with an injected temp home.
    api_session_report_task_response_from_home(id, params, runtime, &crate::platform::home_dir())
        .await
}

pub(crate) async fn api_session_report_task_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
    home: &std::path::Path,
) -> ControlTaskResponse {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = optional_string_param(&params, &["session_id", "sessionId", "id"])
        .unwrap_or_else(|| "current".to_string());
    let (session_log, query_ctx) = {
        let session = runtime.shared_session.read().await;
        (session.session_log.clone(), session.query_ctx.clone())
    };
    let home = home.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_report_zip_for_request(
            &home,
            &session_id,
            session_log.as_ref(),
            query_ctx.as_ref(),
        )
    })
    .await;
    let report = match result {
        Ok(Ok(report)) => report,
        Ok(Err(err)) => {
            let (status, error) = match err {
                crate::web_gateway::SessionReportZipError::InvalidSessionId => {
                    (400, "invalid session id".to_string())
                }
                crate::web_gateway::SessionReportZipError::NotFound => {
                    (404, "Session not found".to_string())
                }
                crate::web_gateway::SessionReportZipError::Build(error) => {
                    (500, format!("Failed to build report: {error}"))
                }
            };
            let frame = http_body_response(
                id.clone(),
                status,
                serde_json::json!({
                    "ok": false,
                    "error": error,
                })
                .to_string(),
                "session report",
            );
            return ControlTaskResponse {
                id,
                frame,
                byte_stream: None,
                done: true,
            };
        }
        Err(e) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: serde_json::json!({
                    "t": "response",
                    "id": id,
                    "ok": false,
                    "error": format!("session report task failed: {e}"),
                }),
                byte_stream: None,
                done: true,
            };
        }
    };
    frame_api_task_response(
        id,
        crate::web_gateway::session_report_api_response(report),
        "session-report",
        "session report",
    )
}

pub(crate) async fn api_session_current_upload_raw_task_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> ControlTaskResponse {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let Some(upload_id) = optional_string_param(&params, &["id", "upload_id", "uploadId"]) else {
        return ControlTaskResponse {
            id: id.clone(),
            frame: http_body_response(
                id,
                400,
                serde_json::json!({ "ok": false, "error": "missing upload id" }).to_string(),
                "upload raw",
            ),
            byte_stream: None,
            done: true,
        };
    };
    let offset = match optional_u64_param(&params, &["offset", "start"]) {
        Ok(offset) => offset.unwrap_or(0),
        Err(error) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: http_body_response(
                    id,
                    400,
                    serde_json::json!({ "ok": false, "error": error }).to_string(),
                    "upload raw",
                ),
                byte_stream: None,
                done: true,
            };
        }
    };
    let length = match optional_u64_param(&params, &["length", "limit"]) {
        Ok(length) => length,
        Err(error) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: http_body_response(
                    id,
                    400,
                    serde_json::json!({ "ok": false, "error": error }).to_string(),
                    "upload raw",
                ),
                byte_stream: None,
                done: true,
            };
        }
    };
    let scope = crate::global_store::StoreScope::resolve_in(
        runtime.project_root.as_deref(),
        &runtime.state_root,
    );
    let session_log = {
        let session = runtime.shared_session.read().await;
        session.session_log.clone()
    };
    let session_dir_result = match session_log {
        Some(ref slog) => slog
            .lock()
            .map(|log| log.dir().to_path_buf())
            .map_err(|_| "session log lock poisoned".to_string()),
        None => Ok(crate::web_gateway::pending_upload_session_dir(&scope)),
    };
    let session_dir = match session_dir_result {
        Ok(session_dir) => session_dir,
        Err(error) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: http_body_response(
                    id,
                    500,
                    serde_json::json!({ "ok": false, "error": error }).to_string(),
                    "upload raw",
                ),
                byte_stream: None,
                done: true,
            };
        }
    };
    let upload_id_for_stream = upload_id.clone();
    let read_result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::current_upload_raw_api_response(
            &upload_id,
            Some((offset, length)),
            &session_dir,
            &scope,
        )
    })
    .await;
    let response = match read_result {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: http_body_response(
                    id,
                    err.status(),
                    upload_raw_tunnel_error_body(&err).to_string(),
                    "upload raw",
                ),
                byte_stream: None,
                done: true,
            };
        }
        Err(e) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: serde_json::json!({
                    "t": "response",
                    "id": id,
                    "ok": false,
                    "error": format!("upload raw task failed: {e}"),
                }),
                byte_stream: None,
                done: true,
            };
        }
    };
    frame_api_task_response(
        id,
        response,
        &format!("upload:{upload_id_for_stream}"),
        "upload raw",
    )
}

/// The tunnel's historical error bodies for the upload-raw content core:
/// `{"ok":false,"error":…}` objects, the 416 additionally carrying
/// `total_size` — versus HTTP's wildcard `{"error":…}` framing of the
/// same [`crate::web_gateway::CurrentUploadRawError`] (the enumerated
/// per-lane difference).
fn upload_raw_tunnel_error_body(
    err: &crate::web_gateway::CurrentUploadRawError,
) -> serde_json::Value {
    let mut body = serde_json::json!({ "ok": false, "error": err.message() });
    if let crate::web_gateway::CurrentUploadRawError::RangeBeyondSize { total_size } = err {
        body["total_size"] = serde_json::json!(total_size);
    }
    body
}

pub(crate) async fn api_session_current_uploads_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let (project_root, session_dir) = match active_upload_handles(runtime).await {
        Ok(handles) => handles,
        Err(error) => {
            return http_body_response(
                id,
                500,
                serde_json::json!({ "error": error }).to_string(),
                "current uploads",
            );
        }
    };
    let scope =
        crate::global_store::StoreScope::resolve_in(project_root.as_deref(), &runtime.state_root);
    let session_dir =
        session_dir.unwrap_or_else(|| crate::web_gateway::pending_upload_session_dir(&scope));
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::current_uploads_list_api_response(&session_dir, &scope)
    })
    .await;
    match result {
        // The injected-status envelope only decorates OBJECT bodies —
        // the uploads list array passes through untouched, as it always
        // did under its historical body-only framing.
        Ok(response) => frame_api_response(id, response, "current uploads"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("current uploads task failed: {e}"),
        }),
    }
}

pub(crate) async fn api_session_current_upload_task_response(
    id: String,
    upload: InboundUploadState,
    runtime: ControlRuntime,
) -> ControlTaskResponse {
    // The tunnel edge of the Streaming lane (S8): frame params parsed
    // here in their wire form, the spool handed to the same neutral
    // commit the HTTP staged-upload POST feeds its socket spool.
    let (params, body) = match upload.into_spooled_body() {
        Ok(spooled) => spooled,
        Err(e) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: serde_json::json!({
                    "t": "response",
                    "id": id,
                    "ok": false,
                    "error": format!("spool upload: {e}"),
                }),
                byte_stream: None,
                done: true,
            };
        }
    };
    let name = optional_string_param(&params, &["name", "filename", "file_name"])
        .unwrap_or_else(|| "upload.bin".to_string());
    let mime = optional_string_param(&params, &["mime", "content_type", "contentType"])
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let requested_destination = optional_string_param(&params, &["destination"])
        .as_deref()
        .and_then(crate::upload_store::UploadDestination::from_str)
        .unwrap_or(crate::upload_store::UploadDestination::Task);
    let (session_log, daemon_session_id) = {
        let session = runtime.shared_session.read().await;
        (
            session.session_log.clone(),
            Some(runtime.session_id.clone()),
        )
    };
    let project_root = runtime.project_root.clone();
    let state_root = runtime.state_root.clone();
    let bus = runtime.bus.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::current_upload_commit_api_response(
            &state_root,
            project_root.as_deref(),
            session_log.as_ref(),
            daemon_session_id.as_deref(),
            &name,
            &mime,
            requested_destination,
            body,
            &bus,
        )
    })
    .await;
    let frame = match result {
        Ok(response) => frame_api_response(id.clone(), response, "current upload"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id.clone(),
            "ok": false,
            "error": format!("upload commit task failed: {e}"),
        }),
    };
    ControlTaskResponse {
        id,
        frame,
        byte_stream: None,
        done: true,
    }
}

pub(crate) async fn api_session_delete_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Transport edge: resolve the real home once; the parity fixtures
    // drive the `_from_home` variant with an injected temp home.
    api_session_delete_response_from_home(id, params, &crate::platform::home_dir()).await
}

pub(crate) async fn api_session_delete_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    home: &std::path::Path,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = string_param(&params, &["session_id", "sessionId", "id"]);
    let target =
        optional_string_param(&params, &["target"]).unwrap_or_else(|| "session".to_string());
    let home = home.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_delete_api_response(&home, &session_id, &target)
    })
    .await;
    match result {
        Ok(response) => frame_api_json_body_response(id, response, "session delete"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("session delete task failed: {e}"),
        }),
    }
}

pub(crate) async fn api_session_current_agent_output_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    match active_session_log_dir(runtime).await {
        Ok(Some(log_dir)) => frame_api_response(
            id,
            crate::web_gateway::current_agent_output_api_response(
                &crate::platform::home_dir(),
                &body_text,
                &log_dir,
            ),
            "agent output",
        ),
        Ok(None) => http_body_response(
            id,
            404,
            serde_json::json!({"error": "no active session log"}).to_string(),
            "agent output",
        ),
        Err(error) => http_body_response(
            id,
            500,
            serde_json::json!({"error": error}).to_string(),
            "agent output",
        ),
    }
}

pub(crate) async fn api_session_agent_output_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Transport edge: resolve the real home once; the parity fixtures
    // drive the `_from_home` variant with an injected temp home.
    api_session_agent_output_response_from_home(id, params, &crate::platform::home_dir()).await
}

pub(crate) async fn api_session_agent_output_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    home: &std::path::Path,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = string_param(&params, &["session_id", "sessionId", "id"]);
    if session_id.is_empty() {
        return serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": "missing session_id",
        });
    }
    let source = string_param(&params, &["source"]).trim().to_string();
    let source = if source.is_empty() {
        "intendant".to_string()
    } else {
        source
    };
    let body_text = params_body_text(Some(&params));
    let home = home.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_agent_output_api_response(
            &home,
            &body_text,
            &session_id,
            &source,
        )
    })
    .await;
    match result {
        Ok(response) => frame_api_response(id, response, "session agent output"),
        Err(e) => http_body_response(
            id,
            500,
            serde_json::json!({"error": format!("session output task failed: {e}")}).to_string(),
            "session agent output",
        ),
    }
}

/// Tunnel twin of `GET /api/agenda` — reuses the transport-neutral core.
/// `{since_seq, shape, q}` ride `params` (Track AS S2/S4, same
/// semantics as the query string); absent = the frozen bare full-ledger
/// shape.
pub(crate) async fn api_agenda_list_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let since_seq = params
        .and_then(|p| p.get("since_seq"))
        .and_then(serde_json::Value::as_u64);
    let shape_raw = params
        .and_then(|p| p.get("shape"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let shape = match crate::web_gateway::AgendaListShape::parse(shape_raw.as_deref()) {
        Ok(shape) => shape,
        Err(err) => {
            return frame_api_response(
                id,
                crate::web_gateway::ApiResponse::json_error(400, err),
                "agenda list",
            )
        }
    };
    let q = params
        .and_then(|p| p.get("q"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let window_raw = params
        .and_then(|p| p.get("window"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let window = match crate::agenda::AgendaWindow::parse(window_raw.as_deref()) {
        Ok(window) => window,
        Err(err) => {
            return frame_api_response(
                id,
                crate::web_gateway::ApiResponse::json_error(400, err),
                "agenda list",
            )
        }
    };
    let page = crate::agenda::AgendaArchivePage {
        before: params
            .and_then(|p| p.get("before"))
            .and_then(serde_json::Value::as_u64),
        before_id: params
            .and_then(|p| p.get("before_id"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        limit: params
            .and_then(|p| p.get("limit"))
            .and_then(serde_json::Value::as_u64),
    };
    frame_api_response(
        id,
        crate::web_gateway::agenda_list_api_response(
            since_seq,
            shape,
            q.as_deref(),
            window,
            Some(page),
            runtime.mcp_server.as_ref(),
        )
        .await,
        "agenda list",
    )
}

/// Tunnel twin of `GET /api/agenda/items/{item_id}` (Track AS S4) —
/// `{item_id}` rides `params`; id or unique prefix, exact wins.
pub(crate) async fn api_agenda_item_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let item_id = params
        .and_then(|p| p.get("item_id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::agenda_item_api_response(&item_id, runtime.mcp_server.as_ref()).await,
        "agenda item",
    )
}

/// Tunnel twin of `GET /api/codex-cloud/workers` — `{refresh}` rides
/// `params` (bool or "1"/"true", same semantics as the query string).
pub(crate) async fn api_codex_cloud_workers_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let refresh = params
        .and_then(|p| p.get("refresh"))
        .map(|v| v.as_bool().unwrap_or(false) || matches!(v.as_str(), Some("1") | Some("true")))
        .unwrap_or(false);
    frame_api_response(
        id,
        crate::web_gateway::codex_cloud_workers_api_response(refresh, runtime.mcp_server.as_ref())
            .await,
        "codex cloud workers",
    )
}

/// Tunnel twin of `POST /api/codex-cloud/submit` — the submit request
/// (`environment_id`, `prompt`, optional `branch`/`attempts`/`title`)
/// rides `params` as the same JSON body the HTTP route reads.
pub(crate) async fn api_codex_cloud_submit_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    frame_api_response(
        id,
        crate::web_gateway::codex_cloud_submit_api_response(&body_text).await,
        "codex cloud submit",
    )
}

/// Tunnel twin of `GET /api/agenda/ops` — `{since, item, limit}` ride
/// `params` (all optional, same semantics as the query string); reuses
/// the transport-neutral core.
pub(crate) async fn api_agenda_ops_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let since = params
        .and_then(|p| p.get("since"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let item = params
        .and_then(|p| p.get("item"))
        .and_then(serde_json::Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let limit = params
        .and_then(|p| p.get("limit"))
        .and_then(serde_json::Value::as_u64);
    frame_api_response(
        id,
        crate::web_gateway::agenda_ops_api_response(
            since,
            item.as_deref(),
            limit,
            runtime.mcp_server.as_ref(),
        )
        .await,
        "agenda ops",
    )
}

/// Tunnel twin of `GET /api/agenda/occurrences` — `{since, item, limit}`
/// ride `params` (all optional, same semantics as the query string);
/// reuses the transport-neutral core.
pub(crate) async fn api_agenda_occurrences_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let since = params
        .and_then(|p| p.get("since"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let item = params
        .and_then(|p| p.get("item"))
        .and_then(serde_json::Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let limit = params
        .and_then(|p| p.get("limit"))
        .and_then(serde_json::Value::as_u64);
    frame_api_response(
        id,
        crate::web_gateway::agenda_occurrences_api_response(
            since,
            item.as_deref(),
            limit,
            runtime.mcp_server.as_ref(),
        )
        .await,
        "agenda occurrences",
    )
}

/// Tunnel twin of `GET /api/agenda/items/{item_id}/refs/drift` — the item
/// id rides `params.item_id`; reuses the transport-neutral core.
pub(crate) async fn api_agenda_ref_drift_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let item_id = params
        .and_then(|p| p.get("item_id"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::agenda_ref_drift_api_response(&item_id, runtime.mcp_server.as_ref())
            .await,
        "agenda ref drift",
    )
}

/// Tunnel twin of `GET /api/agenda/items/{item_id}/refs/content` — the
/// item id rides `params.item_id`, the ref's locator `params.locator`;
/// reuses the transport-neutral core (sealed-when-pinned, live with the
/// drift verdict otherwise).
pub(crate) async fn api_agenda_ref_content_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let item_id = params
        .and_then(|p| p.get("item_id"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let locator = params
        .and_then(|p| p.get("locator"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::agenda_ref_content_api_response(
            &item_id,
            &locator,
            runtime.mcp_server.as_ref(),
        )
        .await,
        "agenda ref content",
    )
}

pub(crate) async fn api_agenda_pr_state_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let item_id = params
        .and_then(|p| p.get("item_id"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::agenda_pr_state_api_response(&item_id, runtime.mcp_server.as_ref())
            .await,
        "agenda pr state",
    )
}

/// Tunnel twin of `POST /api/agenda/op` — the command rides `params`;
/// attribution comes from the authenticated dashboard-control grant.
pub(crate) async fn api_agenda_op_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let actor =
        crate::access::actor::ActorBinding::from_principal(&runtime.grant.access_principal(), None);
    frame_api_response(
        id,
        crate::web_gateway::agenda_op_api_response(
            &body_text,
            runtime.mcp_server.as_ref(),
            crate::agenda::AgendaActor::from_binding(&actor),
        )
        .await,
        "agenda op",
    )
}

/// Tunnel twin of `GET /api/agenda/definitions` (Track AW).
pub(crate) async fn api_agenda_definitions_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::agenda_definitions_api_response(runtime.mcp_server.as_ref()).await,
        "agenda definitions",
    )
}

/// Tunnel twin of `GET /api/agenda/sealed/{sha256}` — the pin rides
/// `params.sha256`.
pub(crate) async fn api_agenda_sealed_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let sha256 = params
        .and_then(|p| p.get("sha256"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::agenda_sealed_api_response(&sha256, runtime.mcp_server.as_ref()).await,
        "agenda sealed",
    )
}

/// Tunnel twin of `POST /api/agenda/stamp` — the request rides `params`;
/// attribution comes from the authenticated dashboard-control grant.
pub(crate) async fn api_agenda_stamp_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let actor =
        crate::access::actor::ActorBinding::from_principal(&runtime.grant.access_principal(), None);
    frame_api_response(
        id,
        crate::web_gateway::agenda_stamp_api_response(
            &body_text,
            runtime.mcp_server.as_ref(),
            crate::agenda::AgendaActor::from_binding(&actor),
        )
        .await,
        "agenda stamp",
    )
}

/// Tunnel twin of `GET /api/daemon/handover` — wraps the same
/// transport-neutral core the HTTP route serves, so the drain banner and
/// predecessor chip render on tunnel-primary surfaces (the packaged
/// macOS app, Connect-mode dashboards, WebKit's mTLS fallback, peer
/// dashboards) exactly as they do over plain HTTP.
pub(crate) async fn api_daemon_handover_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::daemon_handover_status_api_response(runtime.mcp_server.as_ref()).await,
        "daemon handover",
    )
}

/// Tunnel twin of `GET /api/plugins`.
pub(crate) async fn api_plugins_list_response(id: String) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::plugins_list_api_response().await,
        "plugins list",
    )
}

/// Tunnel twin of `GET /api/skills`.
pub(crate) async fn api_skills_list_response(id: String) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::skills_list_api_response().await,
        "skills list",
    )
}

/// Tunnel twin of `POST /api/agenda/definitions` (the S5 template add) —
/// `name` and `skill_md` ride `params`; the whole params object doubles
/// as the body (the core ignores unknown keys and re-checks the byte
/// cap). The recorded attribution is the tunnel grant's gate-resolved
/// principal, never a params claim.
pub(crate) async fn api_agenda_definition_add_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body = params
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
        .to_string();
    let actor =
        crate::access::actor::ActorBinding::from_principal(&runtime.grant.access_principal(), None);
    frame_api_response(
        id,
        crate::web_gateway::agenda_definition_add_api_response(
            &body,
            runtime.mcp_server.as_ref(),
            &actor,
        )
        .await,
        "template add",
    )
}

/// Tunnel twin of `DELETE /api/agenda/definitions/{name}` (the S5
/// template remove) — `name` rides `params`.
pub(crate) async fn api_agenda_definition_remove_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::agenda_definition_remove_api_response(
            &name,
            runtime.mcp_server.as_ref(),
        )
        .await,
        "template remove",
    )
}

/// Tunnel twin of `POST /api/plugins/{plugin_id}` — `plugin_id` and
/// `enabled` ride `params`; the whole params object doubles as the body
/// (the HTTP core ignores unknown keys).
pub(crate) async fn api_plugin_set_enabled_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let plugin_id = params
        .and_then(|p| p.get("plugin_id"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let body = params
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::plugin_set_enabled_api_response(&plugin_id, &body).await,
        "plugin set-enabled",
    )
}

/// Tunnel twin of `POST /api/skills/{name}` — `name` and `enabled` ride
/// `params`; the whole params object doubles as the body. The recorded
/// actor is the tunnel grant's gate-resolved principal, never a params
/// claim.
pub(crate) async fn api_skill_set_enabled_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let body = params
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
        .to_string();
    let actor =
        crate::access::actor::ActorBinding::from_principal(&runtime.grant.access_principal(), None);
    frame_api_response(
        id,
        crate::web_gateway::skill_set_enabled_api_response(&name, &body, &actor).await,
        "skill set-enabled",
    )
}

/// Tunnel twin of `POST /api/skills` (the S4 user-skill add) — `name` and
/// `skill_md` ride `params`; the whole params object doubles as the body
/// (the core ignores unknown keys and re-checks the byte cap). The
/// recorded attribution is the tunnel grant's gate-resolved principal,
/// never a params claim.
pub(crate) async fn api_skill_add_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body = params
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
        .to_string();
    let actor =
        crate::access::actor::ActorBinding::from_principal(&runtime.grant.access_principal(), None);
    frame_api_response(
        id,
        crate::web_gateway::skill_add_api_response(&body, &actor).await,
        "skill add",
    )
}

/// Tunnel twin of `DELETE /api/skills/{name}` (the S4 user-skill remove)
/// — `name` rides `params`.
pub(crate) async fn api_skill_remove_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::skill_remove_api_response(&name).await,
        "skill remove",
    )
}

/// Tunnel twin of `GET /api/memory/search` — args ride `params`.
pub(crate) async fn api_memory_search_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let args = crate::memory::SearchArgs {
        query: params
            .and_then(|p| p.get("q").or_else(|| p.get("query")))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        limit: params
            .and_then(|p| p.get("limit"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .unwrap_or(10),
        include_candidates: params
            .and_then(|p| p.get("candidates").or_else(|| p.get("include_candidates")))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    };
    frame_api_response(
        id,
        crate::web_gateway::memory_search_api_response(runtime.mcp_server.as_ref(), &args).await,
        "memory search",
    )
}

/// Tunnel twin of `GET /api/memory/claim` — the id rides `params`.
pub(crate) async fn api_memory_claim_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let claim_id = params
        .and_then(|p| p.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::memory_claim_api_response(runtime.mcp_server.as_ref(), &claim_id).await,
        "memory claim",
    )
}

/// Tunnel twin of `POST /api/memory/propose` — the proposal rides
/// `params` (the same JSON shape as the HTTP body); attribution comes
/// from the authenticated dashboard-control grant.
pub(crate) async fn api_memory_propose_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let actor =
        crate::access::actor::ActorBinding::from_principal(&runtime.grant.access_principal(), None);
    frame_api_response(
        id,
        crate::web_gateway::memory_propose_api_response(
            &body_text,
            runtime.mcp_server.as_ref(),
            &actor,
        )
        .await,
        "memory propose",
    )
}

/// Tunnel twin of `POST /api/memory/judge` — the judgment rides
/// `params` (the same JSON shape as the HTTP body); attribution comes
/// from the authenticated dashboard-control grant, and the service's
/// judgment choke (ruling R1) makes the owner-surface decision.
pub(crate) async fn api_memory_judge_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let actor =
        crate::access::actor::ActorBinding::from_principal(&runtime.grant.access_principal(), None);
    frame_api_response(
        id,
        crate::web_gateway::memory_judge_api_response(
            &body_text,
            runtime.mcp_server.as_ref(),
            &actor,
        )
        .await,
        "memory judge",
    )
}

/// Tunnel twin of `POST /api/agenda/reminders/policy` — the merge-patch
/// rides `params`.
pub(crate) async fn api_agenda_reminder_policy_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    frame_api_response(
        id,
        crate::web_gateway::agenda_reminder_policy_api_response(
            &body_text,
            runtime.mcp_server.as_ref(),
        )
        .await,
        "agenda reminder policy",
    )
}

pub(crate) async fn api_session_current_history_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let (file_watcher, _) = active_history_handles(runtime).await;
    frame_api_response(
        id,
        crate::web_gateway::current_history_api_response(file_watcher.as_ref()).await,
        "session history",
    )
}

pub(crate) async fn api_session_current_rollback_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let (file_watcher, agent_state) = active_history_handles(runtime).await;
    frame_api_response(
        id,
        crate::web_gateway::current_rollback_api_response(
            &body_text,
            file_watcher.as_ref(),
            agent_state.as_ref(),
            &runtime.bus,
        )
        .await,
        "session rollback",
    )
}

pub(crate) async fn api_session_current_redo_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let (file_watcher, agent_state) = active_history_handles(runtime).await;
    frame_api_response(
        id,
        crate::web_gateway::current_redo_api_response(file_watcher.as_ref(), agent_state.as_ref())
            .await,
        "session redo",
    )
}

pub(crate) async fn api_session_current_prune_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let (file_watcher, _) = active_history_handles(runtime).await;
    frame_api_response(
        id,
        crate::web_gateway::current_prune_api_response(file_watcher.as_ref()).await,
        "session prune",
    )
}

pub(crate) async fn api_session_current_changes_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let request_line = changes_request_line(params);
    let (snapshot_dir, project_root) = active_changes_handles(runtime).await;
    let home = crate::platform::home_dir();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_current_changes_api_response(
            &request_line,
            snapshot_dir.as_deref(),
            project_root.as_deref(),
            &home,
        )
    })
    .await;
    match result {
        Ok(response) => frame_api_response(id, response, "session changes"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("session changes task failed: {e}"),
        }),
    }
}

pub(crate) async fn api_session_context_snapshot_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = string_param(&params, &["session_id", "sessionId", "id"]);
    if session_id.is_empty() {
        return missing_param_response(id, "session_id");
    }
    let source = optional_string_param(&params, &["source"]).unwrap_or_else(|| "intendant".into());
    let file = optional_string_param(&params, &["file"]);
    let request_id = optional_string_param(&params, &["request_id", "requestId"]);
    let request_index = match optional_u64_param(&params, &["request_index", "requestIndex"]) {
        Ok(value) => value,
        Err(error) => {
            return http_body_response(
                id,
                400,
                serde_json::json!({ "error": error }).to_string(),
                "context snapshot",
            );
        }
    };
    let ts = optional_string_param(&params, &["ts"]);
    let home = crate::platform::home_dir();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_context_snapshot_api_response(
            &home,
            &session_id,
            &source,
            file,
            request_id,
            request_index,
            ts,
        )
    })
    .await;
    match result {
        Ok(response) => frame_api_response(id, response, "context snapshot"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("context snapshot task failed: {e}"),
        }),
    }
}

pub(crate) async fn api_session_current_upload_delete_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let upload_id = string_param(&params, &["upload_id", "uploadId", "id"]);
    let (project_root, session_dir) = match active_upload_handles(runtime).await {
        Ok(handles) => handles,
        Err(error) => {
            return http_body_response(
                id,
                500,
                serde_json::json!({ "error": error }).to_string(),
                "upload delete",
            );
        }
    };
    let bus = runtime.bus.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::current_upload_delete_api_response(
            project_root.as_deref(),
            session_dir.as_deref(),
            &upload_id,
            &bus,
        )
    })
    .await;
    match result {
        Ok(response) => frame_api_response(id, response, "upload delete"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("upload delete task failed: {e}"),
        }),
    }
}

/// Tunnel twin of `GET /api/sessions/message-search` — same
/// transport-neutral core, params in the frame payload.
pub(crate) async fn api_sessions_message_search_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let flag = |names: &[&str], default: bool| {
        names
            .iter()
            .find_map(|name| params.get(name))
            .map(|value| match value {
                serde_json::Value::Bool(flag) => *flag,
                serde_json::Value::String(raw) => !matches!(raw.as_str(), "false" | "0"),
                _ => default,
            })
            .unwrap_or(default)
    };
    let search = crate::message_search::MessageSearchParams {
        q: string_param(&params, &["q", "query"]),
        sources: crate::message_search::parse_sources(&string_param(
            &params,
            &["source", "sources"],
        )),
        include_superseded: flag(&["include_superseded", "includeSuperseded"], true),
        include_subagents: flag(&["subagents", "include_subagents"], true),
        cursor: {
            let cursor = string_param(&params, &["cursor"]);
            if cursor.is_empty() {
                None
            } else {
                Some(cursor)
            }
        },
        limit: params
            .get("limit")
            .and_then(|value| value.as_u64())
            .map(|value| value as usize)
            .unwrap_or(20),
    };
    let response = crate::web_gateway::sessions_message_search_api_response(search).await;
    frame_api_json_body_response_preserialized(id, response, "message search")
}

pub(crate) async fn api_sessions_search_response(
    id: String,
    params: Option<&serde_json::Value>,
    cancel: CancellationToken,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let query = string_param(&params, &["q", "query"]);
    let source_filter = string_param(&params, &["source", "source_filter", "sourceFilter"]);
    let source_filter = if source_filter.is_empty() {
        "all".to_string()
    } else {
        source_filter
    };
    let mode = string_param(&params, &["mode"]);
    let project_filter = control_project_filter(&params);
    let response = crate::web_gateway::sessions_search_api_response(
        query,
        source_filter,
        mode,
        project_filter,
        cancel,
    )
    .await;
    frame_api_json_body_response_preserialized(id, response, "session search")
}
