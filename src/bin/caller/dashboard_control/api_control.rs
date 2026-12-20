//! Daemon-control requests: settings, displays, voice sessions, state
//! and browser-workspace snapshots, log replay, dashboard/display
//! bootstrap, WebRTC signaling, input authority, worktrees, managed
//! context, MCP tool calls, ControlMsg dispatch, and the peer/pairing
//! and coordinator surfaces.

use super::*;

pub(crate) async fn api_settings_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let runtime_settings = {
        let session = runtime.shared_session.read().await;
        session.runtime_settings.clone()
    };
    frame_api_json_body_response(
        id,
        crate::web_gateway::settings_get_api_response(
            runtime.project_root.as_deref(),
            &runtime_settings,
        )
        .await,
        "settings",
    )
}

pub(crate) async fn api_displays_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let session_registry = {
        let session = runtime.shared_session.read().await;
        session.session_registry.clone()
    };
    frame_api_json_body_response(
        id,
        crate::web_gateway::displays_api_response(
            &session_registry,
            runtime.grant.has_owner_dashboard_authority(),
        )
        .await,
        "displays",
    )
}

pub(crate) async fn api_voice_session_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let provider = runtime
        .config
        .get("provider")
        .and_then(|value| value.as_str())
        .unwrap_or("gemini");
    let model = runtime
        .config
        .get("model")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    match crate::web_gateway::mint_session_token(provider, model).await {
        Ok(body) => http_body_response(id, 200, body, "voice session"),
        Err(msg) => http_body_response(
            id,
            502,
            serde_json::json!({ "error": msg }).to_string(),
            "voice session",
        ),
    }
}

pub(crate) async fn api_browser_workspace_snapshot_response(
    id: String,
    bus: &crate::event::EventBus,
    grant: &DashboardControlGrant,
) -> serde_json::Value {
    let workspaces =
        grant.project_browser_workspaces(crate::browser_workspace::list_workspaces(bus).await);
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "t": "browser_workspace_snapshot",
            "workspaces": workspaces,
        },
    })
}

pub(crate) async fn api_state_snapshot_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let (daemon_session_id, query_ctx, session_log) = {
        let session = runtime.shared_session.read().await;
        (
            session.daemon_session_id.clone(),
            session.query_ctx.clone(),
            session.session_log.clone(),
        )
    };
    let mut state = query_ctx
        .as_ref()
        .map(|ctx| {
            ctx.agent_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
        .unwrap_or_default();
    runtime.grant.sanitize_state_snapshot(&mut state);
    let bootstrap_session_id = daemon_session_id
        .or_else(|| {
            query_ctx
                .as_ref()
                .and_then(|ctx| control_replay_session_id_from_dir(&ctx.log_dir))
        })
        .or_else(|| session_log.as_ref().and_then(control_session_log_id))
        .unwrap_or_default();

    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "t": "state_snapshot",
            "state": state,
            "connection_id": runtime.session_id.clone(),
            "config": runtime.grant.project_runtime_config(&runtime.config),
            "session_id": bootstrap_session_id,
        },
    })
}

pub(crate) async fn api_session_log_replay_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let replay_log_dir = active_replay_log_dir(runtime).await;
    // The replay conversion reads and converts the whole tail-limited
    // session log — blocking work, so it runs on the blocking pool
    // instead of stalling a runtime worker (the request lane spawns these
    // handlers as plain async tasks).
    let converted = match replay_log_dir {
        Some(log_dir) => tokio::task::spawn_blocking(move || {
            crate::web_gateway::session_log_replay_payload_for_websocket_bootstrap(&log_dir)
        })
        .await
        .unwrap_or_else(|e| {
            eprintln!("[dashboard-control] session log replay task failed: {e}");
            None
        }),
        None => None,
    };
    let mut replay = converted
        .and_then(|(payload, external_session_id)| {
            let mut value = serde_json::from_str::<serde_json::Value>(&payload).ok()?;
            if let (Some(external_session_id), Some(map)) =
                (external_session_id, value.as_object_mut())
            {
                map.insert(
                    "external_session_id".to_string(),
                    serde_json::Value::String(external_session_id),
                );
            }
            Some(value)
        })
        .unwrap_or_else(|| {
            serde_json::json!({
                "t": "log_replay",
                "entries": [],
                "available": false,
            })
        });
    runtime.grant.filter_dashboard_replay_payload(&mut replay);
    if let Some(map) = replay.as_object_mut() {
        map.entry("available".to_string())
            .or_insert(serde_json::Value::Bool(true));
    }

    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": replay,
    })
}

pub(crate) async fn api_dashboard_bootstrap_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let mut frames = Vec::new();
    if let Some(frame) =
        response_result(api_state_snapshot_response("bootstrap-state".into(), runtime).await)
    {
        frames.push(frame);
    }
    if let Some(result) = response_result(cached_bootstrap_events_response_frame(
        "bootstrap-cached".into(),
        &runtime.bootstrap_caches,
        &runtime.grant,
    )) {
        if let Some(events) = result.get("events").and_then(|value| value.as_array()) {
            frames.extend(events.iter().filter_map(|event| {
                let line = serde_json::to_string(event).ok()?;
                runtime
                    .grant
                    .allows_dashboard_event_line(&line)
                    .then(|| event.clone())
            }));
        }
    }
    if !runtime.grant.is_hosted_lease() {
        if let Some(frame) = response_result(
            api_browser_workspace_snapshot_response(
                "bootstrap-browser".into(),
                &runtime.bus,
                &runtime.grant,
            )
            .await,
        ) {
            frames.push(frame);
        }
    }
    frames.extend(display_ready_bootstrap_frames(runtime).await);
    let mut replayed_external_session_ids = HashSet::new();
    if let Some(frame) =
        response_result(api_session_log_replay_response("bootstrap-replay".into(), runtime).await)
    {
        if let Some(external_session_id) = frame
            .get("external_session_id")
            .and_then(|value| value.as_str())
        {
            replayed_external_session_ids.insert(external_session_id.to_string());
        }
        frames.push(frame);
    }
    frames.extend(
        external_session_activity_replay_frames(runtime, &replayed_external_session_ids).await,
    );
    frames.extend(display_authority_snapshot_frames(runtime).await);
    let frame_count = frames.len();
    let omitted = dashboard_bootstrap_omitted(runtime);

    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "frames": frames,
            "frame_count": frame_count,
            "omitted": omitted,
        },
    })
}

pub(crate) async fn api_display_bootstrap_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let mut frames = display_ready_bootstrap_frames(runtime).await;
    frames.extend(display_authority_snapshot_frames(runtime).await);
    let frame_count = frames.len();
    let omitted = display_bootstrap_omitted(runtime);
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "frames": frames,
            "frame_count": frame_count,
            "omitted": omitted,
        },
    })
}

pub(crate) async fn api_display_webrtc_signal_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let signal = string_param(&params, &["signal", "kind", "type", "t"]);
    match signal.as_str() {
        "offer" | "display_offer" => api_display_webrtc_offer_response(id, &params, runtime).await,
        "ice" | "candidate" | "display_ice" => {
            api_display_webrtc_ice_response(id, &params, runtime).await
        }
        _ => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": "missing or unknown display webrtc signal",
        }),
    }
}

pub(crate) async fn api_display_webrtc_offer_response(
    id: String,
    params: &serde_json::Value,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(display_id) = display_id_param(Some(params)) else {
        return invalid_display_id_response(id);
    };
    let sdp = string_param(params, &["sdp", "offer", "offer_sdp"]);
    if sdp.is_empty() {
        return missing_param_response(id, "sdp");
    }
    let Some(display_session) = active_display_session(runtime, display_id).await else {
        return display_signal_error_response(id, 404, display_id, "display session not found");
    };
    let Some(display_authority) = runtime.display_authority.as_ref() else {
        return display_signal_error_response(
            id,
            503,
            display_id,
            "display input authority unavailable",
        );
    };

    // The media WebRTC peer outlives this RPC and is distinct from the
    // dashboard-control peer. Register the owning session before awaiting the
    // offer so teardown can close the media peer even when revocation races
    // offer construction. The post-offer authority check below covers the
    // inverse race, where teardown drains this list before the peer is inserted.
    track_dashboard_display_session(runtime, Arc::clone(&display_session)).await;

    let (ice_tx, mut ice_rx) = mpsc::channel::<(crate::display::PeerId, String)>(64);
    if let Some(control_frames_tx) = runtime.control_frames_tx.clone() {
        tokio::spawn(async move {
            while let Some((_peer_id, candidate_json)) = ice_rx.recv().await {
                let candidate =
                    serde_json::from_str::<serde_json::Value>(&candidate_json).unwrap_or_default();
                let payload = serde_json::json!({
                    "t": "display_ice",
                    "display_id": display_id,
                    "candidate": candidate,
                });
                let frame = serde_json::json!({
                    "t": "event",
                    "payload": payload,
                });
                if control_frames_tx.send(frame).is_err() {
                    break;
                }
            }
        });
    }

    let input_authorized = dashboard_display_interactive_authorizer(runtime, display_id);
    let authority_handler = crate::display::webrtc::noop_authority_handler();
    match display_session
        .handle_offer(
            runtime.display_peer_id,
            &sdp,
            &runtime.ice_config,
            Some(Arc::clone(&runtime.tcp_peer_registry)),
            runtime.tcp_advertised,
            ice_tx,
            crate::display::BrowserInputAuthorization::versioned(
                input_authorized,
                display_authority.input_revision(display_id),
            ),
            authority_handler,
        )
        .await
    {
        Ok(answer_sdp) => {
            if runtime.shutdown.is_cancelled() || !runtime.grant.opening_authority_is_current() {
                display_session.remove_peer(runtime.display_peer_id).await;
                display_signal_error_response(
                    id,
                    403,
                    display_id,
                    "dashboard control authority expired during display offer",
                )
            } else {
                serde_json::json!({
                    "t": "response",
                    "id": id,
                    "ok": true,
                    "result": {
                        "t": "display_answer",
                        "display_id": display_id,
                        "sdp": answer_sdp,
                    },
                })
            }
        }
        Err(e) => display_signal_error_response(
            id,
            502,
            display_id,
            &format!("display offer failed: {e}"),
        ),
    }
}

pub(crate) async fn track_dashboard_display_session(
    runtime: &ControlRuntime,
    display_session: Arc<crate::display::DisplaySession>,
) {
    let mut sessions = runtime.display_peer_sessions.lock().await;
    sessions.retain(|tracked| tracked.strong_count() > 0);
    let display_session = Arc::downgrade(&display_session);
    if !sessions
        .iter()
        .any(|tracked| std::sync::Weak::ptr_eq(tracked, &display_session))
    {
        sessions.push(display_session);
    }
}

pub(crate) async fn remove_dashboard_display_peers(runtime: &ControlRuntime) {
    let sessions = {
        let mut sessions = runtime.display_peer_sessions.lock().await;
        std::mem::take(&mut *sessions)
    };
    for display_session in sessions {
        if let Some(display_session) = display_session.upgrade() {
            display_session.remove_peer(runtime.display_peer_id).await;
        }
    }
}

pub(crate) async fn api_display_webrtc_ice_response(
    id: String,
    params: &serde_json::Value,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(display_id) = display_id_param(Some(params)) else {
        return invalid_display_id_response(id);
    };
    let Some(candidate) = params.get("candidate").cloned() else {
        return missing_param_response(id, "candidate");
    };
    if candidate.is_null() {
        return missing_param_response(id, "candidate");
    }
    let Some(display_session) = active_display_session(runtime, display_id).await else {
        return display_signal_error_response(id, 404, display_id, "display session not found");
    };
    let candidate = candidate.to_string();
    let peer_id = runtime.display_peer_id;
    tokio::spawn(async move {
        if let Err(e) = display_session.add_ice_candidate(peer_id, &candidate).await {
            eprintln!(
                "[dashboard/control] display ICE candidate failed for display {display_id}: {e}"
            );
        }
    });
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "ok": true,
            "display_id": display_id,
        },
    })
}

pub(crate) async fn active_display_session(
    runtime: &ControlRuntime,
    display_id: u32,
) -> Option<Arc<crate::display::DisplaySession>> {
    let session_registry = {
        let session = runtime.shared_session.read().await;
        session.session_registry.clone()
    }?;
    let registry = session_registry.read().await;
    runtime.grant.display_session(&registry, display_id)
}

pub(crate) fn dashboard_display_interactive_authorizer(
    runtime: &ControlRuntime,
    display_id: u32,
) -> Arc<dyn Fn() -> bool + Send + Sync> {
    // The signaling method itself has a DisplayView floor. Freeze the
    // separate interactive decision into the peer so an observer cannot use
    // `control`, `pointer`, or `clipboard` data channels as a side door. A
    // later authority upgrade requires reconnecting; exact-grant checks make
    // every downgrade/revocation fail closed immediately.
    let interactive_at_open = runtime
        .grant
        .access_decision(crate::peer::access_policy::PeerOperation::DisplayInput)
        .allowed;
    let display_authority = runtime.display_authority.clone();
    let session_id = runtime.session_id.clone();
    let grant = runtime.grant.clone();
    let shutdown = runtime.shutdown.clone();
    Arc::new(move || {
        interactive_at_open
            && !shutdown.is_cancelled()
            && grant.opening_authority_is_current()
            && match display_authority.as_ref() {
                Some(bridge) => bridge.input_authorized(&session_id, display_id),
                None => true,
            }
    })
}

pub(crate) fn display_signal_error_response(
    id: String,
    status: u16,
    display_id: u32,
    error: &str,
) -> serde_json::Value {
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": false,
        "status": status,
        "display_id": display_id,
        "error": error,
    })
}

pub(crate) async fn api_display_input_authority_snapshot_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let frames = display_authority_snapshot_frames(runtime).await;
    let frame_count = frames.len();
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "available": runtime.display_authority.is_some(),
            "frames": frames,
            "frame_count": frame_count,
        },
    })
}

pub(crate) async fn api_display_input_authority_request_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(bridge) = runtime.display_authority.as_ref() else {
        return display_authority_unavailable_response(id);
    };
    let Some(display_id) = display_id_param(params) else {
        return invalid_display_id_response(id);
    };
    let frames = bridge.request(
        &runtime.session_id,
        display_id,
        runtime.grant.has_owner_dashboard_authority(),
    );
    if frames.is_empty() {
        // A valid grant always emits the resulting authority-state frame.
        // The bridge uses an empty result to fail closed when the display no
        // longer exists (or the registry is contended); preserve that refusal
        // at the RPC boundary instead of reporting a grant the daemon did not
        // install and leaving the browser to time out.
        return display_signal_error_response(
            id,
            404,
            display_id,
            "display input authority request was rejected",
        );
    }
    let frame_count = frames.len();
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "ok": true,
            "display_id": display_id,
            "frames": frames,
            "frame_count": frame_count,
        },
    })
}

pub(crate) async fn api_display_input_authority_release_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(bridge) = runtime.display_authority.as_ref() else {
        return display_authority_unavailable_response(id);
    };
    let Some(display_id) = display_id_param(params) else {
        return invalid_display_id_response(id);
    };
    let frames = bridge.release(&runtime.session_id, display_id);
    let frame_count = frames.len();
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "ok": true,
            "display_id": display_id,
            "frames": frames,
            "frame_count": frame_count,
        },
    })
}

pub(crate) fn display_authority_unavailable_response(id: String) -> serde_json::Value {
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "ok": false,
            "available": false,
            "_httpStatus": 503,
            "_httpOk": false,
            "error": "display input authority unavailable",
        },
    })
}

pub(crate) fn display_id_param(params: Option<&serde_json::Value>) -> Option<u32> {
    params
        .and_then(|params| {
            params
                .get("display_id")
                .or_else(|| params.get("displayId"))
                .or_else(|| params.get("id"))
        })
        .and_then(|value| value.as_u64())
        .and_then(|value| u32::try_from(value).ok())
}

pub(crate) fn invalid_display_id_response(id: String) -> serde_json::Value {
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": false,
        "status": 400,
        "error": "missing or invalid display_id",
    })
}

pub(crate) async fn display_authority_snapshot_frames(
    runtime: &ControlRuntime,
) -> Vec<serde_json::Value> {
    let Some(bridge) = runtime.display_authority.as_ref() else {
        return Vec::new();
    };
    let display_ids = active_display_ids(runtime).await;
    bridge.snapshot(&runtime.session_id, &display_ids)
}

pub(crate) fn dashboard_bootstrap_omitted(runtime: &ControlRuntime) -> Vec<&'static str> {
    if runtime.display_authority.is_some() {
        Vec::new()
    } else {
        vec!["display_input_authority_state"]
    }
}

pub(crate) fn display_bootstrap_omitted(runtime: &ControlRuntime) -> Vec<&'static str> {
    if runtime.display_authority.is_some() {
        Vec::new()
    } else {
        vec!["display_input_authority_state"]
    }
}

pub(crate) async fn display_ready_bootstrap_frames(
    runtime: &ControlRuntime,
) -> Vec<serde_json::Value> {
    let display_ids = active_display_ids(runtime).await;
    let session_registry = {
        let session = runtime.shared_session.read().await;
        session.session_registry.clone()
    };
    let Some(session_registry) = session_registry else {
        return Vec::new();
    };

    let registry = session_registry.read().await;
    display_ids
        .into_iter()
        .filter_map(|display_id| {
            runtime
                .grant
                .display_session(&registry, display_id)
                .map(|session| {
                    let (width, height) = session.resolution();
                    serde_json::json!({
                        "event": "display_ready",
                        "display_id": display_id,
                        "width": width,
                        "height": height,
                        "agent_visible": session.agent_visible(),
                    })
                })
        })
        .collect()
}

pub(crate) async fn active_display_ids(runtime: &ControlRuntime) -> Vec<u32> {
    let session_registry = {
        let session = runtime.shared_session.read().await;
        session.session_registry.clone()
    };
    let Some(session_registry) = session_registry else {
        return Vec::new();
    };

    let registry = session_registry.read().await;
    let mut display_ids = runtime.grant.display_ids(&registry);
    display_ids.sort_unstable();
    display_ids
}

pub(crate) async fn api_external_session_activity_replay_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let frames = external_session_activity_replay_frames(runtime, &HashSet::new()).await;
    let frame_count = frames.len();
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "frames": frames,
            "frame_count": frame_count,
        },
    })
}

pub(crate) async fn external_session_activity_replay_frames(
    runtime: &ControlRuntime,
    skip_session_ids: &HashSet<String>,
) -> Vec<serde_json::Value> {
    let mut active_external_sessions: Vec<(String, String)> = runtime
        .bootstrap_caches
        .attached_external_sessions
        .lock()
        .ok()
        .map(|guard| {
            guard
                .iter()
                .map(|(session_id, source)| (session_id.clone(), source.clone()))
                .collect()
        })
        .unwrap_or_default();
    active_external_sessions.sort_by(|a, b| a.0.cmp(&b.0));
    let to_convert: Vec<(String, String)> = active_external_sessions
        .into_iter()
        .filter(|(session_id, _)| !skip_session_ids.contains(session_id))
        .collect();
    // Each conversion reads and converts a backend-native session file —
    // blocking disk work, off the runtime workers (see
    // api_session_log_replay_response).
    let mut frames = tokio::task::spawn_blocking(move || {
        to_convert
            .into_iter()
            .filter_map(|(session_id, source)| {
                crate::web_gateway::external_session_activity_replay_for_websocket(
                    &source,
                    &session_id,
                )
                .and_then(|payload| serde_json::from_str::<serde_json::Value>(&payload).ok())
            })
            .collect()
    })
    .await
    .unwrap_or_else(|e| {
        eprintln!("[dashboard-control] external session replay task failed: {e}");
        Vec::new()
    });
    if !runtime.grant.has_owner_dashboard_authority() {
        for frame in &mut frames {
            runtime.grant.filter_dashboard_replay_payload(frame);
        }
    }
    frames
}

pub(crate) fn response_result(response: serde_json::Value) -> Option<serde_json::Value> {
    response.get("result").cloned()
}

pub(crate) fn control_replay_session_id_from_dir(log_dir: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(log_dir.join("session_meta.json"))
        .ok()
        .and_then(|meta| serde_json::from_str::<crate::session_log::SessionMeta>(&meta).ok())
        .map(|meta| meta.session_id)
        .filter(|session_id| !session_id.trim().is_empty())
        .or_else(|| {
            log_dir
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .filter(|session_id| !session_id.trim().is_empty())
        })
}

pub(crate) fn control_session_log_id(
    session_log: &Arc<std::sync::Mutex<crate::session_log::SessionLog>>,
) -> Option<String> {
    session_log
        .lock()
        .ok()
        .map(|log| log.session_id().to_string())
        .filter(|id| !id.trim().is_empty())
}

pub(crate) async fn active_replay_log_dir(runtime: &ControlRuntime) -> Option<PathBuf> {
    let (query_ctx, session_log) = {
        let session = runtime.shared_session.read().await;
        (session.query_ctx.clone(), session.session_log.clone())
    };
    query_ctx
        .as_ref()
        .map(|ctx| ctx.log_dir.clone())
        .or_else(|| {
            session_log
                .as_ref()
                .and_then(|log| log.lock().ok().map(|log| log.dir().to_path_buf()))
        })
}

pub(crate) async fn api_worktrees_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    // spawn_blocking like the sibling worktree twins: the read can do
    // the one-time persisted-file load+parse, and its mutex is held
    // across disk IO by a completing scan's store.
    let cache = runtime.worktree_inventory_cache.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::worktrees_list_api_response(&cache)
    })
    .await;
    match result {
        Ok(response) => frame_api_json_body_response(id, response, "worktrees"),
        Err(e) => http_body_response(
            id,
            500,
            serde_json::json!({
                "error": format!("worktree list task failed: {e}")
            })
            .to_string(),
            "worktrees",
        ),
    }
}

pub(crate) async fn api_worktrees_inspect_response(
    id: String,
    params: Option<&serde_json::Value>,
    _runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::worktrees_inspect_api_response(&home, &body_text)
    })
    .await;
    match result {
        Ok(response) => frame_api_response(id, response, "worktree inspect"),
        Err(e) => http_body_response(
            id,
            500,
            serde_json::json!({
                "ok": false,
                "error": format!("worktree inspect task failed: {e}")
            })
            .to_string(),
            "worktree inspect",
        ),
    }
}

pub(crate) async fn api_worktrees_scan_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let project_root = runtime.project_root.clone();
    let cache = runtime.worktree_inventory_cache.clone();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::worktrees_scan_api_response(&home, project_root.as_deref(), &cache)
    })
    .await;
    match result {
        Ok(response) => frame_api_json_body_response(id, response, "worktree scan"),
        Err(e) => http_body_response(
            id,
            500,
            serde_json::json!({
                "error": format!("worktree scan task failed: {e}")
            })
            .to_string(),
            "worktree scan",
        ),
    }
}

pub(crate) async fn api_worktrees_remove_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let cache = runtime.worktree_inventory_cache.clone();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::worktrees_remove_api_response(&home, &body_text, &cache)
    })
    .await;
    match result {
        Ok(response) => frame_api_response(id, response, "worktree remove"),
        Err(e) => http_body_response(
            id,
            500,
            serde_json::json!({
                "ok": false,
                "error": format!("worktree removal task failed: {e}")
            })
            .to_string(),
            "worktree remove",
        ),
    }
}

pub(crate) async fn api_worktrees_clean_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let cache = runtime.worktree_inventory_cache.clone();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::worktrees_clean_api_response(&home, &body_text, &cache)
    })
    .await;
    match result {
        Ok(response) => frame_api_response(id, response, "worktree clean"),
        Err(e) => http_body_response(
            id,
            500,
            serde_json::json!({
                "ok": false,
                "error": format!("worktree clean task failed: {e}")
            })
            .to_string(),
            "worktree clean",
        ),
    }
}

pub(crate) async fn api_worktrees_merge_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    let cache = runtime.worktree_inventory_cache.clone();
    let result = tokio::task::spawn_blocking(move || {
        let result = crate::web_gateway::merge_session_worktree_response(&home, &body_text);
        if result.0 == "200 OK" {
            cache.invalidate();
        }
        result
    })
    .await;
    match result {
        Ok((status_line, body)) => {
            http_body_response(id, status_line_code(status_line), body, "worktree merge")
        }
        Err(e) => http_body_response(
            id,
            500,
            serde_json::json!({
                "ok": false,
                "error": format!("worktree merge task failed: {e}")
            })
            .to_string(),
            "worktree merge",
        ),
    }
}

pub(crate) async fn api_session_fork_points_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Transport edge: resolve the real home once; tests drive the
    // `_from_home` variant with an injected temp home.
    api_session_fork_points_response_from_home(id, params, &crate::platform::home_dir()).await
}

pub(crate) async fn api_session_fork_points_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    home: &std::path::Path,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let Some(session_id) = params
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return missing_param_response(id, "session_id");
    };
    // The synthesized request line reuses the HTTP builder verbatim, so a
    // session id that cannot form a single path segment is refused here.
    if session_id.contains(['/', '?', '#', ' ']) {
        return missing_param_response(id, "session_id");
    }
    let mut query = String::new();
    for key in ["include_non_recovery", "offset", "limit"] {
        if let Some(value) = params.get(key) {
            let value = match value {
                serde_json::Value::String(value) => value.clone(),
                other => other.to_string(),
            };
            query.push(if query.is_empty() { '?' } else { '&' });
            query.push_str(&format!("{key}={value}"));
        }
    }
    let request_line = format!("GET /api/session/{session_id}/fork-points{query} HTTP/1.1");
    let home = home.to_path_buf();
    let response = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_fork_points_response(&request_line, &home)
    })
    .await;
    let response = match response {
        Ok(response) => response,
        Err(e) => {
            return serde_json::json!({
                "t": "response",
                "id": id,
                "ok": false,
                "error": format!("fork-points task failed: {e}"),
            });
        }
    };
    frame_api_response(id, response, "session fork points")
}

/// A `params` string that can stand as one path segment of a synthesized
/// request line (the fork-points twin's refusal, shared by the
/// background-task twins).
fn single_segment_param(params: &serde_json::Value, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .filter(|value| !value.contains(['/', '?', '#', ' ']))
        .map(str::to_string)
}

pub(crate) async fn api_session_background_tasks_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Transport edge: resolve the real home once; tests drive the route
    // module's `_response` fns with injected temp homes.
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let Some(session_id) = single_segment_param(&params, "session_id") else {
        return missing_param_response(id, "session_id");
    };
    let request_line = format!("GET /api/session/{session_id}/background-tasks HTTP/1.1");
    let home = crate::platform::home_dir();
    let response = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_background_tasks_response(&request_line, &home)
    })
    .await;
    let response = match response {
        Ok(response) => response,
        Err(e) => {
            return serde_json::json!({
                "t": "response",
                "id": id,
                "ok": false,
                "error": format!("background-tasks task failed: {e}"),
            });
        }
    };
    frame_api_response(id, response, "session background tasks")
}

pub(crate) async fn api_session_background_task_output_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let Some(session_id) = single_segment_param(&params, "session_id") else {
        return missing_param_response(id, "session_id");
    };
    let Some(task_id) = single_segment_param(&params, "task_id") else {
        return missing_param_response(id, "task_id");
    };
    let mut query = String::new();
    if let Some(tail_kb) = params.get("tail_kb") {
        let tail_kb = match tail_kb {
            serde_json::Value::String(value) => value.clone(),
            other => other.to_string(),
        };
        query = format!("?tail_kb={tail_kb}");
    }
    let request_line =
        format!("GET /api/session/{session_id}/background-tasks/{task_id}/output{query} HTTP/1.1");
    let home = crate::platform::home_dir();
    let response = tokio::task::spawn_blocking(move || {
        crate::web_gateway::session_background_task_output_response(&request_line, &home)
    })
    .await;
    let response = match response {
        Ok(response) => response,
        Err(e) => {
            return serde_json::json!({
                "t": "response",
                "id": id,
                "ok": false,
                "error": format!("background-task output task failed: {e}"),
            });
        }
    };
    frame_api_response(id, response, "background task output")
}

pub(crate) async fn api_managed_context_response(
    id: String,
    kind: &'static str,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    // Transport edge: resolve the real home once; the parity fixture
    // drives the `_from_home` variant with an injected temp home.
    api_managed_context_response_from_home(id, kind, params, runtime, &crate::platform::home_dir())
        .await
}

pub(crate) async fn api_managed_context_response_from_home(
    id: String,
    kind: &'static str,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
    home: &std::path::Path,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let Some(request_line) = managed_context_request_line(kind, &params) else {
        return missing_param_response(id, "query");
    };
    let active_log_dir = match active_session_log_dir(runtime).await {
        Ok(dir) => dir,
        Err(error) => {
            return http_body_response(
                id,
                500,
                serde_json::json!({ "error": error }).to_string(),
                "managed context",
            );
        }
    };
    let home = home.to_path_buf();
    let response = tokio::task::spawn_blocking(move || match kind {
        "records" => crate::web_gateway::managed_context_records_response_from_home(
            &request_line,
            active_log_dir.as_deref(),
            &home,
        ),
        "anchors" => crate::web_gateway::managed_context_anchors_response_from_home(
            &request_line,
            active_log_dir.as_deref(),
            &home,
        ),
        "fission" => crate::web_gateway::managed_context_fission_response_from_home(
            &request_line,
            active_log_dir.as_deref(),
            &home,
        ),
        _ => crate::web_gateway::managed_context_records_response_from_home(
            &request_line,
            active_log_dir.as_deref(),
            &home,
        ),
    })
    .await;
    let response = match response {
        Ok(response) => response,
        Err(e) => {
            return serde_json::json!({
                "t": "response",
                "id": id,
                "ok": false,
                "error": format!("managed context task failed: {e}"),
            });
        }
    };
    frame_api_response(id, response, "managed context")
}

pub(crate) async fn api_mcp_tool_call_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let mcp_id = params
        .get("mcp_id")
        .or_else(|| params.get("rpc_id"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!(id.clone()));
    let Some(server) = runtime.mcp_server.as_ref() else {
        return http_body_response(
            id,
            503,
            mcp_error_body(mcp_id, -32603, "MCP server not available"),
            "mcp tool call",
        );
    };
    let session_id = optional_string_param(
        &params,
        &["session_id", "session", "intendant_session", "sessionId"],
    );
    if session_id.is_none() {
        return http_body_response(
            id,
            400,
            mcp_error_body(mcp_id, -32602, "missing session_id"),
            "mcp tool call",
        );
    }
    let name = string_param(&params, &["name", "tool", "tool_name"]);
    if name.is_empty() {
        return http_body_response(
            id,
            400,
            mcp_error_body(mcp_id, -32602, "missing tool name"),
            "mcp tool call",
        );
    }
    let arguments = params
        .get("arguments")
        .or_else(|| params.get("args"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    // Layered on top of the dispatch-level `message.send` gate: the named
    // tool must also clear its own IAM operation, so a principal scoped to
    // messaging cannot reach display input or runtime control through the
    // generic tool-call RPC. Facade meta-tools authorize as the RESOLVED
    // command's operation (resolve-before-authorize); a parse failure
    // authorizes at the read floor and surfaces from dispatch, where the
    // rewind-only pressure gate is applied first.
    let operation = crate::mcp::facade_gate_operation(&name, &arguments)
        .unwrap_or_else(|| crate::mcp::mcp_tool_operation(&name));
    let decision = runtime.grant.access_decision(operation);
    if !decision.allowed {
        return http_body_response(
            id,
            403,
            mcp_error_body(
                mcp_id,
                -32603,
                &format!(
                    "permission denied for tool '{name}': {} (permission {})",
                    decision.reason, decision.permission
                ),
            ),
            "mcp tool call",
        );
    }
    let managed_context = optional_managed_context_param(&params);
    match server
        .call_tool_by_name_as_caller(
            &name,
            arguments,
            session_id.as_deref(),
            managed_context,
            // The tunnel's authenticated grant is the gate here; no token
            // names a session on this lane, so the actor carries the
            // dashboard principal only (the `session_id` param above is
            // context selection, not identity).
            crate::mcp::ToolCaller::from_gate(&runtime.grant.access_principal(), None)
                .with_fs_scope(runtime.grant.filesystem()),
        )
        .await
    {
        Ok(result) => {
            let result = serde_json::to_value(result).unwrap_or_else(|e| {
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": format!("Failed to serialize MCP tool result: {}", e),
                    }],
                    "isError": true,
                })
            });
            http_body_response(
                id,
                200,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": mcp_id,
                    "result": result,
                })
                .to_string(),
                "mcp tool call",
            )
        }
        Err(error) => http_body_response(
            id,
            200,
            mcp_error_body(mcp_id, -32603, &error),
            "mcp tool call",
        ),
    }
}

pub(crate) fn mcp_error_body(id: serde_json::Value, code: i64, message: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
    .to_string()
}

pub(crate) fn optional_managed_context_param(params: &serde_json::Value) -> Option<bool> {
    for name in ["managed_context", "managedContext", "codex_managed_context"] {
        let Some(value) = params.get(name) else {
            continue;
        };
        if let Some(flag) = value.as_bool() {
            return Some(flag);
        }
        if let Some(mode) = value.as_str() {
            return Some(crate::project::codex_managed_context_enabled(mode));
        }
    }
    None
}

pub(crate) async fn api_settings_save_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let settings_root = {
        let session = runtime.shared_session.read().await;
        session.runtime_settings.settings_root.clone()
    }
    .or_else(|| runtime.project_root.clone());
    // Same per-field escalation as the HTTP twin: executable repointing
    // requires credentials.manage; everything else rides the row's
    // Settings authorization.
    let caller_may_manage_credentials = runtime
        .grant
        .access_decision(crate::peer::access_policy::PeerOperation::CredentialsManage)
        .allowed;
    frame_api_response(
        id,
        crate::web_gateway::settings_post_api_response(
            &body_text,
            settings_root.as_deref(),
            &runtime.bus,
            caller_may_manage_credentials,
        ),
        "settings save",
    )
}

pub(crate) async fn api_control_msg_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let mut ctrl = match dashboard_control_msg_from_params(id.clone(), params) {
        Ok(ctrl) => ctrl,
        Err(response) => return response,
    };
    if !dashboard_control_msg_allowed(&ctrl) {
        return http_body_response(
            id,
            400,
            serde_json::json!({
                "ok": false,
                "error": format!(
                    "control action not available over dashboard WebRTC: {}",
                    dashboard_control_msg_action(&ctrl)
                ),
            })
            .to_string(),
            "control message",
        );
    }
    let decision = runtime.grant.control_msg_access_decision(&ctrl);
    if !decision.allowed {
        return control_msg_denied_response(id, decision, "control message");
    }
    if let Err(error) = runtime.grant.stamp_hosted_session_provenance(&mut ctrl) {
        return http_body_response(
            id,
            403,
            serde_json::json!({"ok": false, "error": error}).to_string(),
            "control message",
        );
    }
    let action = dashboard_control_msg_action(&ctrl);
    runtime.bus.send(AppEvent::PresenceLog {
        message: format!("[dashboard-control] ControlMsg: {action}"),
        level: Some(crate::types::LogLevel::Debug),
        turn: None,
    });
    runtime.bus.send(AppEvent::ControlCommand(ctrl));
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "ok": true,
            "action": action,
        },
    })
}

pub(crate) async fn api_session_control_msg_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let mut ctrl = match dashboard_control_msg_from_params(id.clone(), params) {
        Ok(ctrl) => ctrl,
        Err(response) => return response,
    };
    if !dashboard_session_control_msg_allowed(&ctrl) {
        return http_body_response(
            id,
            400,
            serde_json::json!({
                "ok": false,
                "error": format!(
                    "control action not available over dashboard session WebRTC: {}",
                    dashboard_control_msg_action(&ctrl)
                ),
            })
            .to_string(),
            "session control message",
        );
    }
    let decision = runtime.grant.control_msg_access_decision(&ctrl);
    if !decision.allowed {
        return control_msg_denied_response(id, decision, "session control message");
    }
    if let Err(error) = runtime.grant.stamp_hosted_session_provenance(&mut ctrl) {
        return http_body_response(
            id,
            403,
            serde_json::json!({"ok": false, "error": error}).to_string(),
            "session control message",
        );
    }
    let action = dashboard_control_msg_action(&ctrl);
    dispatch_dashboard_control_msg(&runtime.bus, ctrl, "session-control");
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "ok": true,
            "action": action,
        },
    })
}

pub(crate) async fn api_dashboard_action_msg_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let mut ctrl = match dashboard_control_msg_from_params(id.clone(), params) {
        Ok(ctrl) => ctrl,
        Err(response) => return response,
    };
    if !dashboard_action_msg_allowed(&ctrl) {
        return http_body_response(
            id,
            400,
            serde_json::json!({
                "ok": false,
                "error": format!(
                    "control action not available over dashboard action WebRTC: {}",
                    dashboard_control_msg_action(&ctrl)
                ),
            })
            .to_string(),
            "dashboard action message",
        );
    }
    let decision = runtime.grant.control_msg_access_decision(&ctrl);
    if !decision.allowed {
        return control_msg_denied_response(id, decision, "dashboard action message");
    }
    if let Err(error) = runtime.grant.stamp_hosted_session_provenance(&mut ctrl) {
        return http_body_response(
            id,
            403,
            serde_json::json!({"ok": false, "error": error}).to_string(),
            "dashboard action message",
        );
    }
    let action = dashboard_control_msg_action(&ctrl);
    let marker_apply = match &ctrl {
        ControlMsg::SetDiagnosticsVisualMarker {
            display_id,
            enabled,
        } => {
            let display_id = display_id.unwrap_or(0);
            Some((
                display_id,
                apply_dashboard_diagnostics_visual_marker(runtime, display_id, *enabled).await,
            ))
        }
        _ => None,
    };
    dispatch_dashboard_control_msg(&runtime.bus, ctrl, "dashboard-action");
    let mut result = serde_json::json!({
        "ok": true,
        "action": action,
    });
    if let Some((display_id, marker_result)) = marker_apply {
        if let Some(result_obj) = result.as_object_mut() {
            result_obj.insert("display_id".to_string(), serde_json::json!(display_id));
            result_obj.insert(
                "registry_available".to_string(),
                serde_json::json!(marker_result.registry_available),
            );
            result_obj.insert(
                "active_display_updated".to_string(),
                serde_json::json!(marker_result.active_display_updated),
            );
        }
    }
    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": result,
    })
}

fn control_msg_denied_response(
    id: String,
    decision: crate::access::iam::AccessDecision,
    label: &str,
) -> serde_json::Value {
    http_body_response(
        id,
        403,
        serde_json::json!({
            "ok": false,
            "permission": decision.permission,
            "error": format!("not allowed: {}", decision.reason),
        })
        .to_string(),
        label,
    )
}

/// `state_dir` arrives from the dispatch arm — the transport edge
/// resolves `platform::intendant_home()`, so tests inject a tempdir
/// instead of appending to the live diagnostics store (the CLAUDE.md
/// tests-are-hermetic convention).
pub(crate) async fn api_diagnostics_visual_freshness_response(
    id: String,
    params: Option<&serde_json::Value>,
    state_dir: PathBuf,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = string_param(&params, &["session_id", "sessionId", "id"]);
    if session_id.is_empty() {
        return missing_param_response(id, "session_id");
    }
    let body = params
        .get("body")
        .or_else(|| params.get("ndjson"))
        .and_then(|value| value.as_str())
        .map(ToString::to_string)
        .unwrap_or_default();
    if body.is_empty() {
        return missing_param_response(id, "body");
    }

    let result = tokio::task::spawn_blocking(move || {
        crate::web_gateway::diagnostics_visual_freshness_api_response(
            &state_dir,
            &session_id,
            body.as_bytes(),
        )
    })
    .await;
    match result {
        Ok(response) => frame_api_response(id, response, "diagnostics visual freshness"),
        Err(e) => http_body_response(
            id,
            500,
            serde_json::json!({"error": format!("diagnostics append task failed: {e}")})
                .to_string(),
            "diagnostics visual freshness",
        ),
    }
}

pub(crate) fn dashboard_control_msg_from_params(
    id: String,
    params: Option<&serde_json::Value>,
) -> Result<ControlMsg, serde_json::Value> {
    let Some(params) = params else {
        return Err(missing_param_response(id, "message"));
    };
    let message = params
        .get("message")
        .or_else(|| params.get("control_msg"))
        .or_else(|| params.get("controlMsg"))
        .cloned()
        .unwrap_or_else(|| params.clone());
    serde_json::from_value::<ControlMsg>(message).map_err(|e| {
        http_body_response(
            id,
            400,
            serde_json::json!({
                "ok": false,
                "error": format!("invalid control message: {e}"),
            })
            .to_string(),
            "control message",
        )
    })
}

pub(crate) fn dispatch_dashboard_control_msg(
    bus: &crate::event::EventBus,
    ctrl: ControlMsg,
    scope: &str,
) {
    let action = dashboard_control_msg_action(&ctrl);
    bus.send(AppEvent::PresenceLog {
        message: format!("[dashboard-control:{scope}] ControlMsg: {action}"),
        level: Some(crate::types::LogLevel::Debug),
        turn: None,
    });
    bus.send(AppEvent::ControlCommand(ctrl));
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DiagnosticsVisualMarkerApply {
    registry_available: bool,
    active_display_updated: bool,
}

pub(crate) async fn apply_dashboard_diagnostics_visual_marker(
    runtime: &ControlRuntime,
    display_id: u32,
    enabled: bool,
) -> DiagnosticsVisualMarkerApply {
    let session_registry = {
        let session = runtime.shared_session.read().await;
        session.session_registry.clone()
    };
    let Some(session_registry) = session_registry else {
        eprintln!(
            "[dashboard/control] diagnostics visual marker request for display {display_id} ({enabled}) ignored; no session registry"
        );
        return DiagnosticsVisualMarkerApply {
            registry_available: false,
            active_display_updated: false,
        };
    };

    let active_display_updated = session_registry
        .write()
        .await
        .set_diagnostics_visual_marker(display_id, enabled);
    eprintln!(
        "[dashboard/control] diagnostics visual marker for display {display_id} = {enabled}{}",
        if active_display_updated {
            ""
        } else {
            " (pending)"
        },
    );
    DiagnosticsVisualMarkerApply {
        registry_available: true,
        active_display_updated,
    }
}

/// The settings/control RPC lane's allowlist, declared once by wire action.
/// The parity test below pins the dashboard mirror to this exact set.
pub(crate) const DASHBOARD_CONTROL_MSG_ACTIONS: &[&str] = &[
    "set_autonomy",
    "set_approval_rule",
    "set_external_agent",
    "set_codex_command",
    "set_codex_managed_command",
    "set_codex_sandbox",
    "set_codex_approval_policy",
    "set_codex_model",
    "set_codex_reasoning_effort",
    "set_codex_service_tier",
    "set_codex_web_search",
    "set_codex_network_access",
    "set_codex_writable_roots",
    "set_codex_managed_context",
    "set_codex_context_archive",
    "set_claude_model",
    "set_claude_effort",
    "set_claude_permission_mode",
    "set_claude_allowed_tools",
    "set_kimi_command",
    "set_kimi_model",
    "set_kimi_thinking",
    "set_kimi_permission_mode",
    "set_kimi_plan_mode",
    "set_kimi_swarm_mode",
    "set_kimi_allowed_tools",
    "set_verbosity",
];

pub(crate) fn dashboard_control_msg_allowed(ctrl: &ControlMsg) -> bool {
    DASHBOARD_CONTROL_MSG_ACTIONS.contains(&dashboard_control_msg_action(ctrl))
}

pub(crate) fn dashboard_session_control_msg_allowed(ctrl: &ControlMsg) -> bool {
    matches!(
        ctrl,
        ControlMsg::Approve { .. }
            | ControlMsg::Deny { .. }
            | ControlMsg::Skip { .. }
            | ControlMsg::ApproveAll { .. }
            | ControlMsg::AnswerQuestion { .. }
            | ControlMsg::HoldQuestion { .. }
            | ControlMsg::RenameSession { .. }
            | ControlMsg::ConfigureSessionAgent { .. }
            | ControlMsg::StopSession { .. }
            | ControlMsg::RestartSession { .. }
            | ControlMsg::ReloadCredentials { .. }
            | ControlMsg::ReloadCredentialsAll { .. }
            | ControlMsg::CreateSession { .. }
            | ControlMsg::SpawnSubAgent { .. }
            | ControlMsg::StartTask { .. }
            | ControlMsg::ResumeSession { .. }
            | ControlMsg::ForkSessionAtAnchor { .. }
            | ControlMsg::FollowUp { .. }
            | ControlMsg::CancelFollowUp { .. }
            | ControlMsg::EditUserMessage { .. }
            | ControlMsg::Interrupt { .. }
            | ControlMsg::Steer { .. }
            | ControlMsg::CancelSteer { .. }
    )
}

/// Derived allowlist for session-lifecycle `ControlMsg`s routable to a
/// federated peer (`api_peer_session_control` →
/// `PeerOp::SessionControl`): the session RPC lane's own allowlist
/// intersected with the operation classes that cover session work
/// (Message / Task / Approval / SessionManage). The class filter — not
/// a second name list — is what keeps the doctrine-closed planes
/// closed to peer routing: Settings-classified actions
/// (`configure_session_agent`, the `set_*` config family), credential
/// ceremonies, and access administration fall out of the intersection
/// automatically. Both inputs are existing single declarations
/// (`dashboard_session_control_msg_allowed`, `control_msg_operation`),
/// so this cannot drift from either. The peer re-authorizes whatever
/// passes against the profile it granted this daemon; this filter
/// exists to fail closed locally with an honest error instead of
/// spending a doomed remote round-trip.
pub(crate) fn peer_session_control_allowed(ctrl: &ControlMsg) -> bool {
    use crate::access::access_policy::{control_msg_operation, PeerOperation};
    dashboard_session_control_msg_allowed(ctrl)
        && matches!(
            control_msg_operation(ctrl),
            PeerOperation::Message
                | PeerOperation::Task
                | PeerOperation::Approval
                | PeerOperation::SessionManage
        )
}

/// The "dashboard action" RPC lane's allowlist, by wire action name. Single
/// declaration: `dashboard_action_msg_allowed` gates against it, and the
/// parity test below pins the SPA's `DASHBOARD_ACTION_MSG_RPC_ACTIONS`
/// mirror (static/app/31-init-identity-fleet.js) to this exact set — adding
/// an action here without the frontend mirror (or vice versa) fails the
/// suite instead of shipping as drift. Fail-closed: a new `ControlMsg`
/// variant is not dispatchable over this lane until named here.
pub(crate) const DASHBOARD_ACTION_MSG_ACTIONS: &[&str] = &[
    "codex_thread_action",
    "take_display",
    "release_display",
    "grant_user_display",
    "revoke_user_display",
    "resolve_display_request",
    "create_virtual_display",
    "create_browser_workspace",
    "close_browser_workspace",
    "acquire_browser_workspace",
    "release_browser_workspace",
    "setup_debug_screen",
    "teardown_debug_screen",
    "start_debug_recording",
    "stop_debug_recording",
    "start_recording",
    "stop_recording",
    "delete_recording",
    "set_diagnostics_visual_marker",
];

pub(crate) fn dashboard_action_msg_allowed(ctrl: &ControlMsg) -> bool {
    DASHBOARD_ACTION_MSG_ACTIONS.contains(&dashboard_control_msg_action(ctrl))
}

pub(crate) fn dashboard_control_msg_action(ctrl: &ControlMsg) -> &'static str {
    match ctrl {
        ControlMsg::Status { .. } => "status",
        ControlMsg::Usage => "usage",
        ControlMsg::Approve { .. } => "approve",
        ControlMsg::Deny { .. } => "deny",
        ControlMsg::Skip { .. } => "skip",
        ControlMsg::ApproveAll { .. } => "approve_all",
        ControlMsg::AnswerQuestion { .. } => "answer_question",
        ControlMsg::HoldQuestion { .. } => "hold_question",
        ControlMsg::Input { .. } => "input",
        ControlMsg::SetAutonomy { .. } => "set_autonomy",
        ControlMsg::SetApprovalRule { .. } => "set_approval_rule",
        ControlMsg::SetExternalAgent { .. } => "set_external_agent",
        ControlMsg::SetCodexCommand { .. } => "set_codex_command",
        ControlMsg::SetCodexManagedCommand { .. } => "set_codex_managed_command",
        ControlMsg::SetCodexSandbox { .. } => "set_codex_sandbox",
        ControlMsg::SetCodexApprovalPolicy { .. } => "set_codex_approval_policy",
        ControlMsg::SetCodexModel { .. } => "set_codex_model",
        ControlMsg::SetCodexReasoningEffort { .. } => "set_codex_reasoning_effort",
        ControlMsg::SetCodexServiceTier { .. } => "set_codex_service_tier",
        ControlMsg::SetCodexWebSearch { .. } => "set_codex_web_search",
        ControlMsg::SetCodexNetworkAccess { .. } => "set_codex_network_access",
        ControlMsg::SetCodexWritableRoots { .. } => "set_codex_writable_roots",
        ControlMsg::SetCodexManagedContext { .. } => "set_codex_managed_context",
        ControlMsg::SetCodexContextArchive { .. } => "set_codex_context_archive",
        ControlMsg::CodexThreadAction { .. } => "codex_thread_action",
        ControlMsg::RenameSession { .. } => "rename_session",
        ControlMsg::ConfigureSessionAgent { .. } => "configure_session_agent",
        ControlMsg::StopSession { .. } => "stop_session",
        ControlMsg::RestartSession { .. } => "restart_session",
        ControlMsg::ReloadCredentials { .. } => "reload_credentials",
        ControlMsg::ReloadCredentialsAll { .. } => "reload_credentials_all",
        ControlMsg::ResumeSession { .. } => "resume_session",
        ControlMsg::ForkSessionAtAnchor { .. } => "fork_session_at_anchor",
        ControlMsg::SetClaudeModel { .. } => "set_claude_model",
        ControlMsg::SetClaudeEffort { .. } => "set_claude_effort",
        ControlMsg::SetClaudePermissionMode { .. } => "set_claude_permission_mode",
        ControlMsg::SetClaudeAllowedTools { .. } => "set_claude_allowed_tools",
        ControlMsg::SetKimiCommand { .. } => "set_kimi_command",
        ControlMsg::SetKimiModel { .. } => "set_kimi_model",
        ControlMsg::SetKimiThinking { .. } => "set_kimi_thinking",
        ControlMsg::SetKimiPermissionMode { .. } => "set_kimi_permission_mode",
        ControlMsg::SetKimiPlanMode { .. } => "set_kimi_plan_mode",
        ControlMsg::SetKimiSwarmMode { .. } => "set_kimi_swarm_mode",
        ControlMsg::SetKimiAllowedTools { .. } => "set_kimi_allowed_tools",
        ControlMsg::SetVerbosity { .. } => "set_verbosity",
        ControlMsg::ScheduleControllerRestart { .. } => "schedule_controller_restart",
        ControlMsg::ControllerTurnComplete { .. } => "controller_turn_complete",
        ControlMsg::GetRestartStatus => "get_restart_status",
        ControlMsg::CancelControllerRestart { .. } => "cancel_controller_restart",
        ControlMsg::RequestControllerLoopHalt { .. } => "request_controller_loop_halt",
        ControlMsg::ClearControllerLoopHalt => "clear_controller_loop_halt",
        ControlMsg::InterveneControllerLoop { .. } => "intervene_controller_loop",
        ControlMsg::GetControllerLoopStatus => "get_controller_loop_status",
        ControlMsg::CreateSession { .. } => "create_session",
        ControlMsg::SpawnSubAgent { .. } => "spawn_sub_agent",
        ControlMsg::StartTask { .. } => "start_task",
        ControlMsg::FollowUp { .. } => "follow_up",
        ControlMsg::CancelFollowUp { .. } => "cancel_follow_up",
        ControlMsg::EditUserMessage { .. } => "edit_user_message",
        ControlMsg::QueryDetail { .. } => "query_detail",
        ControlMsg::TakeDisplay { .. } => "take_display",
        ControlMsg::ReleaseDisplay { .. } => "release_display",
        ControlMsg::GrantUserDisplay { .. } => "grant_user_display",
        ControlMsg::RevokeUserDisplay { .. } => "revoke_user_display",
        ControlMsg::ResolveDisplayRequest { .. } => "resolve_display_request",
        ControlMsg::CreateVirtualDisplay { .. } => "create_virtual_display",
        ControlMsg::DestroyVirtualDisplay { .. } => "destroy_virtual_display",
        ControlMsg::CreateBrowserWorkspace { .. } => "create_browser_workspace",
        ControlMsg::CloseBrowserWorkspace { .. } => "close_browser_workspace",
        ControlMsg::AcquireBrowserWorkspace { .. } => "acquire_browser_workspace",
        ControlMsg::ReleaseBrowserWorkspace { .. } => "release_browser_workspace",
        ControlMsg::ListDisplays => "list_displays",
        ControlMsg::InvokeSkill { .. } => "invoke_skill",
        ControlMsg::Quit => "quit",
        ControlMsg::SetupDebugScreen => "setup_debug_screen",
        ControlMsg::TeardownDebugScreen => "teardown_debug_screen",
        ControlMsg::StartDebugRecording => "start_debug_recording",
        ControlMsg::StopDebugRecording => "stop_debug_recording",
        ControlMsg::StartRecording { .. } => "start_recording",
        ControlMsg::StopRecording { .. } => "stop_recording",
        ControlMsg::DeleteRecording { .. } => "delete_recording",
        ControlMsg::Interrupt { .. } => "interrupt",
        ControlMsg::Steer { .. } => "steer",
        ControlMsg::CancelSteer { .. } => "cancel_steer",
        ControlMsg::WebRtcSignal { .. } => "webrtc_signal",
        ControlMsg::PeerFileTransferSignal { .. } => "peer_file_transfer_signal",
        ControlMsg::PeerDashboardControlSignal { .. } => "peer_dashboard_control_signal",
        ControlMsg::HostedCertificateWitness { .. } => "hosted_certificate_witness",
        ControlMsg::RequestDisplayInputAuthority { .. } => "request_display_input_authority",
        ControlMsg::ReleaseDisplayInputAuthority { .. } => "release_display_input_authority",
        ControlMsg::SetDiagnosticsVisualMarker { .. } => "set_diagnostics_visual_marker",
    }
}

pub(crate) async fn api_api_keys_save_response(
    id: String,
    params: Option<&serde_json::Value>,
    audit_actor: String,
    audit_origin: &'static str,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    // The transport edge resolves the ambient env path; the persist
    // core below it is path-parameterized (hermeticity convention).
    frame_api_response(
        id,
        crate::web_gateway::api_keys_save_api_response(
            crate::web_gateway::api_keys_env_path().as_deref(),
            &body_text,
            &audit_actor,
            audit_origin,
        ),
        "api keys save",
    )
}

async fn github_settings_root(runtime: &ControlRuntime) -> Option<std::path::PathBuf> {
    let from_session = {
        let session = runtime.shared_session.read().await;
        session.runtime_settings.settings_root.clone()
    };
    from_session.or_else(|| runtime.project_root.clone())
}

pub(crate) async fn api_github_integration_save_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
    audit_actor: String,
    audit_origin: &'static str,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let settings_root = github_settings_root(runtime).await;
    frame_api_json_body_response(
        id,
        crate::web_gateway::github_integration_save_api_response(
            body_text.as_bytes(),
            settings_root.as_deref(),
            &crate::web_gateway::DaemonGithubAppCustody,
            crate::github_pr::status::global(),
            &audit_actor,
            audit_origin,
        )
        .await,
        "github integration save",
    )
}

pub(crate) async fn api_github_integration_status_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let settings_root = github_settings_root(runtime).await;
    frame_api_json_body_response(
        id,
        crate::web_gateway::github_integration_status_api_response(
            settings_root.as_deref(),
            &crate::web_gateway::DaemonGithubAppCustody,
            crate::github_pr::status::global(),
        ),
        "github integration status",
    )
}

pub(crate) async fn api_github_integration_remove_response(
    id: String,
    runtime: &ControlRuntime,
    audit_actor: String,
    audit_origin: &'static str,
) -> serde_json::Value {
    let settings_root = github_settings_root(runtime).await;
    frame_api_json_body_response(
        id,
        crate::web_gateway::github_integration_remove_api_response(
            settings_root.as_deref(),
            &crate::web_gateway::DaemonGithubAppCustody,
            crate::github_pr::status::global(),
            &audit_actor,
            audit_origin,
        ),
        "github integration remove",
    )
}

/// Tunnel twin of `GET /api/integrations/github/installations` — wraps
/// the same transport-neutral core as the HTTP route (App-JWT
/// discovery), with the edge resolving the ambient custody backend and
/// global integration runtime exactly like the HTTP wrapper. Status-
/// carrying envelope (`frame_api_response`): the core answers named
/// refusals — no App, custody deny, upstream failure — that the
/// installation picker must distinguish from success. Bound by the F2
/// class walk (`every_declared_method_binds_in_a_dispatch_lane`): the
/// twin was declared but unbound, so the picker was dead on
/// tunnel-primary surfaces.
pub(crate) async fn api_github_installations_response(id: String) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::github_installations_api_response(
            &crate::web_gateway::DaemonGithubAppCustody,
            crate::github_pr::status::global(),
        )
        .await,
        "github installations",
    )
}

/// Tunnel twin of `GET /api/integrations/github/repositories` — the
/// installation-token repo listing behind the repo picker; same edge
/// resolution and envelope rationale as the installations twin above.
pub(crate) async fn api_github_repositories_response(id: String) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::github_repositories_api_response(
            &crate::web_gateway::DaemonGithubAppCustody,
            crate::github_pr::status::global(),
        )
        .await,
        "github repositories",
    )
}

/// Hosted-provenance fact for the Claude sign-in twins, from the grant
/// that opened this control session: the trusted-local surface and peer
/// daemons are direct by construction; user clients go through the
/// central evaluator's provenance rules (peer profiles never carry
/// credentials.manage, so the Peer arm exists only for the type — the
/// method authorizer has already refused it).
fn control_grant_is_hosted(grant: &DashboardControlGrant) -> bool {
    match grant {
        DashboardControlGrant::UserClient {
            principal,
            iam_state,
            ..
        } => crate::access::iam::is_hosted_session(iam_state, principal),
        DashboardControlGrant::TrustedLocal | DashboardControlGrant::Peer { .. } => false,
    }
}

pub(crate) async fn api_claude_auth_start_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    frame_api_response(
        id,
        crate::web_gateway::claude_auth_start_api_response(
            control_grant_is_hosted(&runtime.grant),
            &body_text,
            runtime.project_root.as_deref(),
        ),
        "claude auth start",
    )
}

pub(crate) async fn api_claude_auth_status_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::claude_auth_status_api_response(control_grant_is_hosted(
            &runtime.grant,
        ))
        .await,
        "claude auth status",
    )
}

pub(crate) async fn api_claude_auth_code_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    frame_api_response(
        id,
        crate::web_gateway::claude_auth_code_api_response(
            control_grant_is_hosted(&runtime.grant),
            &body_text,
        ),
        "claude auth code",
    )
}

pub(crate) async fn api_claude_auth_cancel_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::claude_auth_cancel_api_response(control_grant_is_hosted(
            &runtime.grant,
        )),
        "claude auth cancel",
    )
}

pub(crate) async fn api_agy_auth_start_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    frame_api_response(
        id,
        crate::web_gateway::agy_auth_start_api_response(
            control_grant_is_hosted(&runtime.grant),
            &body_text,
            runtime.project_root.as_deref(),
        ),
        "agy auth start",
    )
}

pub(crate) async fn api_agy_auth_status_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::agy_auth_status_api_response(
            control_grant_is_hosted(&runtime.grant),
            runtime.project_root.as_deref(),
        )
        .await,
        "agy auth status",
    )
}

pub(crate) async fn api_agy_auth_code_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    frame_api_response(
        id,
        crate::web_gateway::agy_auth_code_api_response(
            control_grant_is_hosted(&runtime.grant),
            &body_text,
        ),
        "agy auth code",
    )
}

pub(crate) async fn api_agy_auth_cancel_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::agy_auth_cancel_api_response(control_grant_is_hosted(&runtime.grant)),
        "agy auth cancel",
    )
}

pub(crate) async fn api_codex_auth_start_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    frame_api_response(
        id,
        crate::web_gateway::codex_auth_start_api_response(
            control_grant_is_hosted(&runtime.grant),
            &body_text,
            runtime.project_root.as_deref(),
        ),
        "codex auth start",
    )
}

pub(crate) async fn api_codex_auth_status_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::codex_auth_status_api_response(control_grant_is_hosted(&runtime.grant))
            .await,
        "codex auth status",
    )
}

pub(crate) async fn api_codex_auth_cancel_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::codex_auth_cancel_api_response(control_grant_is_hosted(&runtime.grant)),
        "codex auth cancel",
    )
}

pub(crate) async fn api_kimi_auth_start_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    frame_api_response(
        id,
        crate::web_gateway::kimi_auth_start_api_response(
            control_grant_is_hosted(&runtime.grant),
            &body_text,
            runtime.project_root.as_deref(),
        ),
        "kimi auth start",
    )
}

pub(crate) async fn api_kimi_auth_status_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::kimi_auth_status_api_response(control_grant_is_hosted(&runtime.grant))
            .await,
        "kimi auth status",
    )
}

pub(crate) async fn api_kimi_auth_cancel_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    frame_api_response(
        id,
        crate::web_gateway::kimi_auth_cancel_api_response(control_grant_is_hosted(&runtime.grant)),
        "kimi auth cancel",
    )
}

pub(crate) async fn api_peer_add_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let body_text = params_body_text(params);
    let (status, body) =
        crate::web_gateway::peers_add(registry, runtime.project_root.as_deref(), &body_text).await;
    http_body_response(id, status, body, "peer add")
}

pub(crate) async fn api_peer_remove_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let body_text = params_body_text(params);
    let (status, body) = crate::web_gateway::peers_remove(registry, &body_text).await;
    http_body_response(id, status, body, "peer remove")
}

pub(crate) async fn api_peer_eligible_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let query = control_capability_query(&params);
    let (status, body) = crate::web_gateway::peers_eligible(registry, &query);
    http_body_response(id, status, body, "eligible peers")
}

pub(crate) async fn api_peer_message_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let peer_id = string_param(&params, &["peer_id", "peerId", "host_id", "hostId", "id"]);
    if peer_id.is_empty() {
        return missing_param_response(id, "peer_id");
    }
    let body_text = serde_json::to_string(&params).unwrap_or_else(|_| "{}".to_string());
    let (status, body) =
        crate::web_gateway::peers_send_message(registry, &peer_id, &body_text).await;
    http_body_response(id, status, body, "peer message")
}

pub(crate) async fn api_peer_task_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let peer_id = string_param(&params, &["peer_id", "peerId", "host_id", "hostId", "id"]);
    if peer_id.is_empty() {
        return missing_param_response(id, "peer_id");
    }
    let body_text = serde_json::to_string(&params).unwrap_or_else(|_| "{}".to_string());
    let (status, body) =
        crate::web_gateway::peers_delegate_task(registry, &peer_id, &body_text).await;
    http_body_response(id, status, body, "peer task")
}

pub(crate) async fn api_peer_approval_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let peer_id = string_param(&params, &["peer_id", "peerId", "host_id", "hostId", "id"]);
    if peer_id.is_empty() {
        return missing_param_response(id, "peer_id");
    }
    let body_text = serde_json::to_string(&params).unwrap_or_else(|_| "{}".to_string());
    let (status, body) =
        crate::web_gateway::peers_resolve_approval(registry, &peer_id, &body_text).await;
    http_body_response(id, status, body, "peer approval")
}

pub(crate) async fn api_peer_session_control_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let peer_id = string_param(&params, &["peer_id", "peerId", "host_id", "hostId", "id"]);
    if peer_id.is_empty() {
        return missing_param_response(id, "peer_id");
    }
    let body_text = serde_json::to_string(&params).unwrap_or_else(|_| "{}".to_string());
    let (status, body) =
        crate::web_gateway::peers_session_control(registry, &peer_id, &body_text).await;
    http_body_response(id, status, body, "peer session control")
}

pub(crate) async fn api_peer_session_detail_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let peer_id = string_param(&params, &["peer_id", "peerId", "host_id", "hostId", "id"]);
    if peer_id.is_empty() {
        return missing_param_response(id, "peer_id");
    }
    // Re-encode the remaining params as the query string the HTTP
    // handler parses — one parser for both lanes.
    let mut query = String::new();
    for key in ["session_id", "source", "limit", "before"] {
        let value = match params.get(key) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => s.clone(),
            Some(serde_json::Value::Number(n)) => n.to_string(),
            _ => continue,
        };
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(&format!("{key}={value}"));
    }
    let (status, body) = crate::web_gateway::peers_session_detail(registry, &peer_id, &query).await;
    http_body_response(id, status, body, "peer session detail")
}

pub(crate) async fn api_peer_webrtc_signal_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let peer_id = string_param(&params, &["peer_id", "peerId", "host_id", "hostId", "id"]);
    if peer_id.is_empty() {
        return missing_param_response(id, "peer_id");
    }
    let body_text = serde_json::to_string(&params).unwrap_or_else(|_| "{}".to_string());
    let (status, body) =
        crate::web_gateway::peers_webrtc_signal(registry, &peer_id, &body_text, &runtime.bus).await;
    http_body_response(id, status, body, "peer webrtc signal")
}

pub(crate) async fn api_peer_file_transfer_signal_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let peer_id = string_param(&params, &["peer_id", "peerId", "host_id", "hostId", "id"]);
    if peer_id.is_empty() {
        return missing_param_response(id, "peer_id");
    }
    let body_text = serde_json::to_string(&params).unwrap_or_else(|_| "{}".to_string());
    let (status, body) = crate::web_gateway::peers_file_transfer_signal(
        registry,
        &peer_id,
        &body_text,
        &runtime.bus,
    )
    .await;
    http_body_response(id, status, body, "peer file-transfer signal")
}

pub(crate) async fn api_peer_dashboard_control_signal_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let peer_id = string_param(&params, &["peer_id", "peerId", "host_id", "hostId", "id"]);
    if peer_id.is_empty() {
        return missing_param_response(id, "peer_id");
    }
    let body_text = serde_json::to_string(&params).unwrap_or_else(|_| "{}".to_string());
    let (status, body) = crate::web_gateway::peers_dashboard_control_signal(
        registry,
        &peer_id,
        &body_text,
        &runtime.bus,
    )
    .await;
    http_body_response(id, status, body, "peer dashboard-control signal")
}

pub(crate) async fn api_peer_pairing_invite_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let (status, body) = crate::web_gateway::peers_pairing_invite(
        &body_text,
        runtime.peer_pairing_client_auth_armed,
    );
    http_body_response(id, status, body, "peer pairing invite")
}

pub(crate) async fn api_peer_pairing_join_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let body_text = params_body_text(params);
    let (status, body) = crate::web_gateway::peers_pairing_join(
        registry,
        runtime.project_root.as_deref(),
        &body_text,
    )
    .await;
    http_body_response(id, status, body, "peer pairing join")
}

// The pairing arms below split transport edge from core (hermeticity
// convention, the sessions family's `_from_home` shape): the ambient
// wrapper resolves the daemon's cert store once, the `_from_cert_dir`
// core is what the parity fixtures drive over injected tempdirs.

pub(crate) async fn api_peer_pairing_request_access_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let cert_dir = crate::access::backend::select_backend().cert_dir();
    api_peer_pairing_request_access_response_from_cert_dir(id, params, &cert_dir).await
}

pub(crate) async fn api_peer_pairing_request_access_response_from_cert_dir(
    id: String,
    params: Option<&serde_json::Value>,
    cert_dir: &std::path::Path,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let (status, body) =
        crate::web_gateway::peers_pairing_request_access(cert_dir, &body_text).await;
    http_body_response(id, status, body, "peer access request")
}

pub(crate) async fn api_peer_pairing_request_access_poll_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let cert_dir = crate::access::backend::select_backend().cert_dir();
    api_peer_pairing_request_access_poll_response_from_cert_dir(id, params, runtime, &cert_dir)
        .await
}

pub(crate) async fn api_peer_pairing_request_access_poll_response_from_cert_dir(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
    cert_dir: &std::path::Path,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let (status, body) = crate::web_gateway::peers_pairing_request_access_poll(
        runtime.peer_registry.as_ref(),
        runtime.project_root.as_deref(),
        cert_dir,
        &body_text,
    )
    .await;
    http_body_response(id, status, body, "peer access request poll")
}

pub(crate) async fn api_peer_pairing_requests_response(id: String) -> serde_json::Value {
    let cert_dir = crate::access::backend::select_backend().cert_dir();
    api_peer_pairing_requests_response_from_cert_dir(id, &cert_dir).await
}

pub(crate) async fn api_peer_pairing_requests_response_from_cert_dir(
    id: String,
    cert_dir: &std::path::Path,
) -> serde_json::Value {
    let (status, body) = crate::web_gateway::peers_pairing_requests_list(cert_dir);
    http_body_response(id, status, body, "peer access requests")
}

pub(crate) async fn api_peer_pairing_request_decision_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let cert_dir = crate::access::backend::select_backend().cert_dir();
    api_peer_pairing_request_decision_response_from_cert_dir(
        id,
        params,
        &cert_dir,
        runtime.peer_pairing_client_auth_armed,
    )
    .await
}

pub(crate) async fn api_peer_pairing_request_decision_response_from_cert_dir(
    id: String,
    params: Option<&serde_json::Value>,
    cert_dir: &std::path::Path,
    peer_pairing_client_auth_armed: bool,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let request_id = string_param(&params, &["request_id", "requestId", "code", "id"]);
    if request_id.is_empty() {
        return missing_param_response(id, "request_id");
    }
    let op = string_param(&params, &["op", "decision", "action"]);
    let op = if op.is_empty() {
        "approve".to_string()
    } else {
        op
    };
    let body_text = serde_json::to_string(&params).unwrap_or_else(|_| "{}".to_string());
    let (status, body) = crate::web_gateway::peers_pairing_request_decision(
        cert_dir,
        &request_id,
        &op,
        &body_text,
        peer_pairing_client_auth_armed,
    );
    http_body_response(id, status, body, "peer access request decision")
}

pub(crate) async fn api_peer_pairing_identities_response(id: String) -> serde_json::Value {
    let cert_dir = crate::access::backend::select_backend().cert_dir();
    api_peer_pairing_identities_response_from_cert_dir(id, &cert_dir).await
}

pub(crate) async fn api_peer_pairing_identities_response_from_cert_dir(
    id: String,
    cert_dir: &std::path::Path,
) -> serde_json::Value {
    let (status, body) = crate::web_gateway::peers_pairing_identities_list_from_cert_dir(cert_dir);
    http_body_response(id, status, body, "peer identities")
}

pub(crate) async fn api_peer_pairing_identity_revoke_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let cert_dir = crate::access::backend::select_backend().cert_dir();
    api_peer_pairing_identity_revoke_response_from_cert_dir(id, params, &cert_dir).await
}

pub(crate) async fn api_peer_pairing_identity_revoke_response_from_cert_dir(
    id: String,
    params: Option<&serde_json::Value>,
    cert_dir: &std::path::Path,
) -> serde_json::Value {
    let body_text = params_body_text(params);
    let (status, body) =
        crate::web_gateway::peers_pairing_identity_revoke_from_cert_dir(cert_dir, &body_text);
    http_body_response(id, status, body, "peer identity revoke")
}

pub(crate) async fn api_coordinator_route_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let Some(registry) = runtime.peer_registry.as_ref() else {
        return peer_registry_unavailable_response(id);
    };
    let body_text = params_body_text(params);
    // The datachannel twin runs the S7 neutral core (POST-shaped by
    // construction); the registry check above keeps the tunnel's
    // historical frame-level error instead of the core's 503 body
    // (divergence #20 in the S7 parity enumeration).
    frame_api_response(
        id,
        crate::web_gateway::coordinator_route_api_response("POST", &body_text, Some(registry))
            .await,
        "coordinator route",
    )
}
