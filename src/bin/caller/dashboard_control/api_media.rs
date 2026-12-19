//! Media and recording assets over the control channel: media frame
//! registration, presence video frames, annotation and clip uploads,
//! recordings and their assets, and session frame assets.

use super::*;

// The recording/frame asset content core — the RecordingAsset vocabulary,
// its resolvers (including the live-registry resolution the legacy
// /recordings* chain shares since S8), safety predicates, and range
// readers — moved verbatim to web_gateway::session_catalog
// (transport-unification S4b/S8): both lanes resolve assets through one
// core; this module keeps the tunnel's ranged byte-stream carriage.
pub(crate) use crate::web_gateway::{
    read_frame_asset_file_range, read_recording_asset_bytes_range, read_recording_asset_file_range,
    recording_asset_name_is_safe, recording_stream_name_is_safe,
    resolve_live_recording_asset_in_daemon_dir, resolve_session_recording_asset,
    session_frame_filename_is_safe, RecordingAsset,
};

pub(crate) fn media_http_response(
    id: String,
    status: u16,
    body: serde_json::Value,
) -> serde_json::Value {
    http_body_response(id, status, body.to_string(), "dashboard media")
}

pub(crate) fn media_error_task_response(
    id: String,
    status: u16,
    error: impl Into<String>,
) -> ControlTaskResponse {
    ControlTaskResponse {
        id: id.clone(),
        frame: media_http_response(
            id,
            status,
            serde_json::json!({
                "ok": false,
                "error": error.into(),
            }),
        ),
        byte_stream: None,
        done: true,
    }
}

pub(crate) fn media_task_response(
    id: String,
    status: u16,
    body: serde_json::Value,
) -> ControlTaskResponse {
    ControlTaskResponse {
        id: id.clone(),
        frame: media_http_response(id, status, body),
        byte_stream: None,
        done: true,
    }
}

pub(crate) fn read_inbound_upload_bytes(
    upload: &mut InboundUploadState,
) -> Result<Vec<u8>, String> {
    // Memory spools (every payload ≤1 MiB — presence webcam frames
    // included) move out with zero I/O; disk spools settle and read back
    // exactly as the tempfile path always did.
    let received_bytes = upload.received_bytes;
    upload.spool.take_bytes(received_bytes)
}

pub(crate) async fn dashboard_media_session_handles(
    runtime: &ControlRuntime,
) -> (
    Option<Arc<tokio::sync::RwLock<crate::frames::FrameRegistry>>>,
    Option<crate::web_gateway::WebQueryCtx>,
) {
    let session = runtime.shared_session.read().await;
    (session.frame_registry.clone(), session.query_ctx.clone())
}

// The media store core — frame registration, presence-video
// register+record, annotation/clip context injection, and the clip
// operation type — moved verbatim to web_gateway::media_store
// (transport-unification S8): the /ws media twins commit through the
// same fns; this module keeps the tunnel's upload-frame carriage and
// response shapes.
pub(crate) use crate::web_gateway::{
    inject_annotation_context, inject_clip_context, register_dashboard_media_frame,
    validate_dashboard_media_id, DASHBOARD_MEDIA_CLIP_MAX_FRAMES,
};

pub(crate) async fn api_presence_video_frame_upload_task_response(
    id: String,
    mut upload: InboundUploadState,
    runtime: ControlRuntime,
) -> ControlTaskResponse {
    let params = upload.params.clone();
    let frame_id = string_param(&params, &["frame_id", "frameId"]);
    if let Err(error) = validate_dashboard_media_id("frame_id", &frame_id) {
        return media_error_task_response(id, 400, error);
    }
    let stream = optional_string_param(&params, &["stream", "stream_name", "streamName"])
        .unwrap_or_else(|| "cam0".to_string());
    let bytes = match read_inbound_upload_bytes(&mut upload) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => return media_error_task_response(id, 400, "empty video frame upload"),
        Err(e) => return media_error_task_response(id, 500, e),
    };
    let (registered, recorded) =
        register_dashboard_presence_video_frame(&runtime, &frame_id, &stream, &bytes).await;
    media_task_response(
        id,
        200,
        serde_json::json!({
            "t": "presence_video_frame_saved",
            "ok": true,
            "frame_id": frame_id,
            "stream": stream,
            "registered": registered,
            "recorded": recorded,
        }),
    )
}

/// Tunnel edge of the presence-video store op: read the registries off
/// the shared session, then commit through the neutral store fn the
/// `/ws` `video_frame` twin shares.
pub(crate) async fn register_dashboard_presence_video_frame(
    runtime: &ControlRuntime,
    frame_id: &str,
    stream: &str,
    jpeg_bytes: &[u8],
) -> (bool, bool) {
    let session = runtime.shared_session.read().await;
    let frame_registry = session.frame_registry.clone();
    let recording_registry = session.recording_registry.clone();
    drop(session);
    crate::web_gateway::register_presence_video_frame(
        frame_registry,
        recording_registry,
        &runtime.bus,
        frame_id,
        stream,
        jpeg_bytes,
    )
    .await
}

pub(crate) async fn api_media_annotation_upload_task_response(
    id: String,
    mut upload: InboundUploadState,
    runtime: ControlRuntime,
    submit: bool,
) -> ControlTaskResponse {
    let params = upload.params.clone();
    let frame_id = string_param(&params, &["frame_id", "frameId"]);
    if let Err(error) = validate_dashboard_media_id("frame_id", &frame_id) {
        return media_error_task_response(id, 400, error);
    }
    let stream = optional_string_param(&params, &["stream"]).unwrap_or_else(|| "annotation".into());
    let note = optional_string_param(&params, &["note"]).unwrap_or_default();
    let inject = params
        .get("inject")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let bytes = match read_inbound_upload_bytes(&mut upload) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => return media_error_task_response(id, 400, "empty media upload"),
        Err(e) => return media_error_task_response(id, 500, e),
    };
    let data_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let (registry, query_ctx) = dashboard_media_session_handles(&runtime).await;
    let (saved_path, registered) = register_dashboard_media_frame(
        registry,
        &frame_id,
        &stream,
        if note.is_empty() {
            None
        } else {
            Some(note.clone())
        },
        &bytes,
        if submit {
            "annotation"
        } else {
            "annotation_attach"
        },
    )
    .await;

    if submit {
        let injected_to_queue =
            inject && inject_annotation_context(query_ctx.as_ref(), &note, data_b64);
        let status_label = if inject {
            if injected_to_queue {
                " (sent to agent)"
            } else {
                " (saved - no agent connected)"
            }
        } else {
            ""
        };
        runtime.bus.send(AppEvent::PresenceLog {
            message: format!("[annotation] {frame_id} on {stream}{status_label}"),
            level: Some(LogLevel::Info),
            turn: None,
        });
        media_task_response(
            id,
            200,
            serde_json::json!({
                "t": "annotation_saved",
                "ok": registered,
                "frame_id": frame_id,
                "stream": stream,
                "path": saved_path,
                "injected": injected_to_queue,
            }),
        )
    } else {
        runtime.bus.send(AppEvent::PresenceLog {
            message: format!("[annotation] {frame_id} attached (pending)"),
            level: Some(LogLevel::Info),
            turn: None,
        });
        media_task_response(
            id,
            200,
            serde_json::json!({
                "t": "annotation_attached",
                "ok": registered,
                "frame_id": frame_id,
                "stream": stream,
                "path": saved_path,
                "note": note,
            }),
        )
    }
}

pub(crate) fn f64_param(params: &serde_json::Value, name: &str, default: f64) -> f64 {
    params
        .get(name)
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        })
        .unwrap_or(default)
}

pub(crate) fn usize_param(params: &serde_json::Value, name: &str, default: usize) -> usize {
    params
        .get(name)
        .and_then(|value| {
            value
                .as_u64()
                .and_then(|number| usize::try_from(number).ok())
                .or_else(|| value.as_str().and_then(|text| text.parse::<usize>().ok()))
        })
        .unwrap_or(default)
}

pub(crate) async fn api_media_clip_start_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let clip_id = string_param(&params, &["clip_id", "clipId", "op_id", "opId"]);
    if let Err(error) = validate_dashboard_media_id("clip_id", &clip_id) {
        return media_http_response(id, 400, serde_json::json!({"ok": false, "error": error}));
    }
    let total_frames = usize_param(&params, "total_frames", 0);
    if total_frames > DASHBOARD_MEDIA_CLIP_MAX_FRAMES {
        return media_http_response(
            id,
            413,
            serde_json::json!({
                "ok": false,
                "error": format!(
                    "clip has {total_frames} frames; cap is {DASHBOARD_MEDIA_CLIP_MAX_FRAMES}"
                ),
            }),
        );
    }
    let fps = usize_param(&params, "fps", 2).max(1) as u32;
    let op = DashboardMediaClipOperation {
        stream: optional_string_param(&params, &["stream"]).unwrap_or_else(|| "recording".into()),
        note: optional_string_param(&params, &["note"]).unwrap_or_default(),
        inject: params
            .get("inject")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        in_secs: f64_param(&params, "in_secs", 0.0),
        out_secs: f64_param(&params, "out_secs", 0.0),
        fps,
        expected_frames: total_frames,
        frames: Vec::with_capacity(total_frames),
    };
    let mut ops = runtime.media_clip_ops.lock().await;
    if ops.contains_key(&clip_id) {
        return media_http_response(
            id,
            409,
            serde_json::json!({"ok": false, "error": "clip operation already exists"}),
        );
    }
    ops.insert(clip_id.clone(), op);
    runtime.bus.send(AppEvent::PresenceLog {
        message: format!("[clip] started {clip_id} ({total_frames} frames, {fps}fps)"),
        level: Some(LogLevel::Debug),
        turn: None,
    });
    media_http_response(
        id,
        200,
        serde_json::json!({
            "t": "media_clip_started",
            "ok": true,
            "op_id": clip_id,
            "clip_id": clip_id,
            "expected_frames": total_frames,
        }),
    )
}

pub(crate) async fn api_media_clip_frame_upload_task_response(
    id: String,
    mut upload: InboundUploadState,
    runtime: ControlRuntime,
) -> ControlTaskResponse {
    let params = upload.params.clone();
    let clip_id = string_param(&params, &["clip_id", "clipId", "op_id", "opId"]);
    let frame_id = string_param(&params, &["frame_id", "frameId"]);
    if let Err(error) = validate_dashboard_media_id("clip_id", &clip_id) {
        return media_error_task_response(id, 400, error);
    }
    if let Err(error) = validate_dashboard_media_id("frame_id", &frame_id) {
        return media_error_task_response(id, 400, error);
    }
    let bytes = match read_inbound_upload_bytes(&mut upload) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => return media_error_task_response(id, 400, "empty media upload"),
        Err(e) => return media_error_task_response(id, 500, e),
    };
    let data_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let requested_index = usize_param(&params, "frame_index", usize::MAX);
    let frames_received = {
        let mut ops = runtime.media_clip_ops.lock().await;
        let Some(op) = ops.get_mut(&clip_id) else {
            return media_error_task_response(id, 404, "unknown clip operation");
        };
        let next_index = op.frames.len();
        if requested_index != usize::MAX && requested_index != next_index {
            return media_error_task_response(
                id,
                409,
                format!("clip frame index mismatch: expected {next_index}, got {requested_index}"),
            );
        }
        if op.expected_frames > 0 && next_index >= op.expected_frames {
            return media_error_task_response(id, 409, "clip frame count exceeded");
        }
        op.frames.push((frame_id.clone(), data_b64));
        op.frames.len()
    };
    let (registry, _) = dashboard_media_session_handles(&runtime).await;
    let (_, registered) = register_dashboard_media_frame(
        registry,
        &frame_id,
        &format!("clip:{clip_id}"),
        None,
        &bytes,
        "clip",
    )
    .await;
    media_task_response(
        id,
        200,
        serde_json::json!({
            "t": "media_clip_frame_saved",
            "ok": true,
            "registered": registered,
            "op_id": clip_id,
            "clip_id": clip_id,
            "frame_id": frame_id,
            "frames_received": frames_received,
        }),
    )
}

pub(crate) async fn api_media_clip_end_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let clip_id = string_param(&params, &["clip_id", "clipId", "op_id", "opId"]);
    if let Err(error) = validate_dashboard_media_id("clip_id", &clip_id) {
        return media_http_response(id, 400, serde_json::json!({"ok": false, "error": error}));
    }
    let frames_sent = usize_param(&params, "frames_sent", usize::MAX);
    let clip = {
        let mut ops = runtime.media_clip_ops.lock().await;
        let Some(op) = ops.get(&clip_id) else {
            return media_http_response(
                id,
                404,
                serde_json::json!({"ok": false, "error": "unknown clip operation"}),
            );
        };
        let frames_registered = op.frames.len();
        if frames_sent != usize::MAX && frames_sent != frames_registered {
            return media_http_response(
                id,
                409,
                serde_json::json!({
                    "ok": false,
                    "error": format!(
                        "clip frame count mismatch: expected {frames_registered}, got {frames_sent}"
                    ),
                }),
            );
        }
        if op.expected_frames > 0 && op.expected_frames != frames_registered {
            return media_http_response(
                id,
                409,
                serde_json::json!({
                    "ok": false,
                    "error": format!(
                        "clip incomplete: expected {}, got {}",
                        op.expected_frames, frames_registered
                    ),
                }),
            );
        }
        ops.remove(&clip_id).expect("clip op existed")
    };
    let (_, query_ctx) = dashboard_media_session_handles(runtime).await;
    let injected = clip.inject && inject_clip_context(query_ctx.as_ref(), &clip_id, &clip);
    let frames_registered = clip.frames.len();
    runtime.bus.send(AppEvent::PresenceLog {
        message: format!(
            "[clip] {clip_id} - {frames_registered} frames{}",
            if injected {
                " (sent to agent)"
            } else {
                " (saved)"
            }
        ),
        level: Some(LogLevel::Info),
        turn: None,
    });
    media_http_response(
        id,
        200,
        serde_json::json!({
            "t": "clip_saved",
            "ok": true,
            "op_id": clip_id,
            "clip_id": clip_id,
            "frames_registered": frames_registered,
            "injected": injected,
        }),
    )
}

pub(crate) async fn api_media_clip_cancel_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let clip_id = string_param(&params, &["clip_id", "clipId", "op_id", "opId"]);
    if let Err(error) = validate_dashboard_media_id("clip_id", &clip_id) {
        return media_http_response(id, 400, serde_json::json!({"ok": false, "error": error}));
    }
    let existed = runtime
        .media_clip_ops
        .lock()
        .await
        .remove(&clip_id)
        .is_some();
    media_http_response(
        id,
        200,
        serde_json::json!({
            "t": "media_clip_cancelled",
            "ok": true,
            "op_id": clip_id,
            "clip_id": clip_id,
            "existed": existed,
        }),
    )
}

pub(crate) async fn api_recordings_response(
    id: String,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    // Transport edge: resolve the real daemon recordings dir once; the
    // parity fixture drives the `_in_daemon_dir` variant with an
    // injected tempdir.
    api_recordings_response_in_daemon_dir(id, runtime, &crate::debug::daemon_recordings_dir()).await
}

pub(crate) async fn api_recordings_response_in_daemon_dir(
    id: String,
    runtime: &ControlRuntime,
    daemon_dir: &std::path::Path,
) -> serde_json::Value {
    let recording_registry = active_recording_registry(runtime).await;
    // Body-only framing (this method predates the injected-status
    // envelope); the neutral fn always answers 200 with the listing.
    frame_api_json_body_response(
        id,
        crate::web_gateway::recordings_list_api_response_in_daemon_dir(
            recording_registry,
            daemon_dir,
        )
        .await,
        "recordings",
    )
}

pub(crate) async fn api_session_recordings_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Transport edge: resolve the real home once; the parity fixtures
    // drive the `_from_home` variant with an injected temp home.
    api_session_recordings_response_from_home(id, params, &crate::platform::home_dir()).await
}

pub(crate) async fn api_session_recordings_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    home: &std::path::Path,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = string_param(&params, &["session_id", "sessionId", "id"]);
    frame_api_response(
        id,
        crate::web_gateway::session_recordings_api_response(home, &session_id),
        "session recordings",
    )
}

pub(crate) async fn api_recording_asset_task_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> ControlTaskResponse {
    // Transport edge: resolve the real daemon recordings dir once; the
    // parity fixture drives the `_in_daemon_dir` variant with an
    // injected tempdir.
    api_recording_asset_task_response_in_daemon_dir(
        id,
        params,
        runtime,
        &crate::debug::daemon_recordings_dir(),
    )
    .await
}

pub(crate) async fn api_recording_asset_task_response_in_daemon_dir(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
    daemon_dir: &std::path::Path,
) -> ControlTaskResponse {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let (stream_name, asset, offset, length) = match recording_asset_request_params(&params) {
        Ok(params) => params,
        Err((status, error)) => {
            return recording_asset_error_task_response(id, status, error);
        }
    };
    let Some(registry) = active_recording_registry(runtime).await else {
        return recording_asset_error_task_response(
            id,
            404,
            serde_json::json!({ "ok": false, "error": "recording registry unavailable" }),
        );
    };
    let resolved =
        resolve_live_recording_asset_in_daemon_dir(registry, daemon_dir, &stream_name, &asset)
            .await;
    recording_asset_task_response(id, stream_name, asset, offset, length, resolved).await
}

pub(crate) async fn api_session_recording_asset_task_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> ControlTaskResponse {
    // Transport edge: resolve the real home once; the parity fixture
    // drives the `_from_home` variant with an injected temp home.
    api_session_recording_asset_task_response_from_home(id, params, &crate::platform::home_dir())
        .await
}

pub(crate) async fn api_session_recording_asset_task_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    home: &std::path::Path,
) -> ControlTaskResponse {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = string_param(&params, &["session_id", "sessionId", "id"]);
    if !crate::web_gateway::session_lookup_id_is_safe(&session_id) {
        return recording_asset_error_task_response(
            id,
            400,
            serde_json::json!({ "ok": false, "error": "invalid session id" }),
        );
    }
    let (stream_name, asset, offset, length) = match recording_asset_request_params(&params) {
        Ok(params) => params,
        Err((status, error)) => {
            return recording_asset_error_task_response(id, status, error);
        }
    };
    let session_dir = crate::web_gateway::resolve_bare_session_dir_from_home(home, &session_id);
    let resolved = resolve_session_recording_asset(session_dir, &stream_name, &asset);
    recording_asset_task_response(id, stream_name, asset, offset, length, resolved).await
}

/// Parsed recording-asset request: `(stream_name, asset, offset, length)`.
type RecordingAssetParams = (String, String, u64, Option<u64>);

pub(crate) fn recording_asset_request_params(
    params: &serde_json::Value,
) -> Result<RecordingAssetParams, (u16, serde_json::Value)> {
    let Some(stream_name) = optional_string_param(params, &["stream_name", "streamName", "stream"])
    else {
        return Err((
            400,
            serde_json::json!({ "ok": false, "error": "missing stream_name" }),
        ));
    };
    if !recording_stream_name_is_safe(&stream_name) {
        return Err((
            400,
            serde_json::json!({ "ok": false, "error": "invalid stream_name" }),
        ));
    }
    let Some(asset) = optional_string_param(params, &["asset", "filename", "path"]) else {
        return Err((
            400,
            serde_json::json!({ "ok": false, "error": "missing recording asset" }),
        ));
    };
    if !recording_asset_name_is_safe(&asset) {
        return Err((
            400,
            serde_json::json!({ "ok": false, "error": "invalid recording asset" }),
        ));
    }
    let offset = optional_u64_param(params, &["offset", "start"])
        .map_err(|error| (400, serde_json::json!({ "ok": false, "error": error })))?
        .unwrap_or(0);
    let length = optional_u64_param(params, &["length", "limit"])
        .map_err(|error| (400, serde_json::json!({ "ok": false, "error": error })))?;
    Ok((stream_name, asset, offset, length))
}

pub(crate) async fn recording_asset_task_response(
    id: String,
    stream_name: String,
    asset_name: String,
    offset: u64,
    length: Option<u64>,
    resolved: Result<RecordingAsset, (u16, serde_json::Value)>,
) -> ControlTaskResponse {
    let resolved_asset = match resolved {
        Ok(asset) => asset,
        Err((status, body)) => return recording_asset_error_task_response(id, status, body),
    };
    let read_result = match resolved_asset {
        RecordingAsset::Bytes {
            bytes,
            content_type,
            filename,
        } => {
            tokio::task::spawn_blocking(move || {
                read_recording_asset_bytes_range(bytes, offset, length).map(
                    |(bytes, total_size, end)| (bytes, total_size, end, content_type, filename),
                )
            })
            .await
        }
        RecordingAsset::File {
            path,
            content_type,
            filename,
        } => {
            tokio::task::spawn_blocking(move || {
                read_recording_asset_file_range(&path, offset, length).map(
                    |(bytes, total_size, end)| (bytes, total_size, end, content_type, filename),
                )
            })
            .await
        }
    };
    let (bytes, total_size, end, content_type, filename) = match read_result {
        Ok(Ok(value)) => value,
        Ok(Err((status, body))) => return recording_asset_error_task_response(id, status, body),
        Err(e) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: serde_json::json!({
                    "t": "response",
                    "id": id,
                    "ok": false,
                    "error": format!("recording asset task failed: {e}"),
                }),
                byte_stream: None,
                done: true,
            };
        }
    };
    let size = bytes.len();
    ControlTaskResponse {
        id: id.clone(),
        frame: serde_json::Value::Null,
        byte_stream: Some(ControlByteStream {
            id: id.clone(),
            stream_id: format!("{id}:recording:{stream_name}:{asset_name}"),
            content_type: content_type.to_string(),
            filename: Some(filename.clone()),
            bytes,
            result: serde_json::json!({
                "ok": true,
                "stream_name": stream_name,
                "asset": asset_name,
                "filename": filename,
                "content_type": content_type,
                "size": size,
                "total_size": total_size,
                "offset": offset,
                "range_start": offset,
                "range_end": end,
                "resumable": true,
            }),
        }),
        done: true,
    }
}

pub(crate) fn recording_asset_error_task_response(
    id: String,
    status: u16,
    body: serde_json::Value,
) -> ControlTaskResponse {
    ControlTaskResponse {
        id: id.clone(),
        frame: http_body_response(id, status, body.to_string(), "recording asset"),
        byte_stream: None,
        done: true,
    }
}

pub(crate) async fn api_session_frame_asset_task_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> ControlTaskResponse {
    // Transport edge: resolve the real home once; the RPC fixture drives
    // the `_from_home` variant with an injected temp home.
    api_session_frame_asset_task_response_from_home(id, params, &crate::platform::home_dir()).await
}

pub(crate) async fn api_session_frame_asset_task_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    home: &std::path::Path,
) -> ControlTaskResponse {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let session_id = string_param(&params, &["session_id", "sessionId", "id"]);
    if !crate::web_gateway::session_lookup_id_is_safe(&session_id) {
        return session_frame_asset_error_task_response(
            id,
            400,
            serde_json::json!({ "ok": false, "error": "invalid session id" }),
        );
    }
    let Some(filename) = optional_string_param(&params, &["filename", "frame", "asset", "name"])
    else {
        return session_frame_asset_error_task_response(
            id,
            400,
            serde_json::json!({ "ok": false, "error": "missing frame filename" }),
        );
    };
    if !session_frame_filename_is_safe(&filename) {
        return session_frame_asset_error_task_response(
            id,
            400,
            serde_json::json!({ "ok": false, "error": "invalid frame filename" }),
        );
    }
    let offset = match optional_u64_param(&params, &["offset", "start"]) {
        Ok(value) => value.unwrap_or(0),
        Err(error) => {
            return session_frame_asset_error_task_response(
                id,
                400,
                serde_json::json!({ "ok": false, "error": error }),
            );
        }
    };
    let length = match optional_u64_param(&params, &["length", "limit"]) {
        Ok(value) => value,
        Err(error) => {
            return session_frame_asset_error_task_response(
                id,
                400,
                serde_json::json!({ "ok": false, "error": error }),
            );
        }
    };

    let Some(session_dir) =
        crate::web_gateway::resolve_bare_session_dir_from_home(home, &session_id)
    else {
        return session_frame_asset_error_task_response(
            id,
            404,
            serde_json::json!({ "ok": false, "error": "session not found" }),
        );
    };
    let path = session_dir.join("frames").join(&filename);
    if !path.exists() {
        return session_frame_asset_error_task_response(
            id,
            404,
            serde_json::json!({ "ok": false, "error": "frame not found" }),
        );
    }
    let content_type = if filename.ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    let read_result =
        tokio::task::spawn_blocking(move || read_frame_asset_file_range(&path, offset, length))
            .await;
    let (bytes, total_size, end) = match read_result {
        Ok(Ok(value)) => value,
        Ok(Err((status, body))) => {
            return session_frame_asset_error_task_response(id, status, body)
        }
        Err(e) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: serde_json::json!({
                    "t": "response",
                    "id": id,
                    "ok": false,
                    "error": format!("session frame task failed: {e}"),
                }),
                byte_stream: None,
                done: true,
            };
        }
    };
    let size = bytes.len();
    ControlTaskResponse {
        id: id.clone(),
        frame: serde_json::Value::Null,
        byte_stream: Some(ControlByteStream {
            id: id.clone(),
            stream_id: format!("{id}:session-frame:{session_id}:{filename}"),
            content_type: content_type.to_string(),
            filename: Some(filename.clone()),
            bytes,
            result: serde_json::json!({
                "ok": true,
                "session_id": session_id,
                "filename": filename,
                "content_type": content_type,
                "size": size,
                "total_size": total_size,
                "offset": offset,
                "range_start": offset,
                "range_end": end,
                "resumable": true,
            }),
        }),
        done: true,
    }
}

pub(crate) fn session_frame_asset_error_task_response(
    id: String,
    status: u16,
    body: serde_json::Value,
) -> ControlTaskResponse {
    ControlTaskResponse {
        id: id.clone(),
        frame: http_body_response(id, status, body.to_string(), "session frame asset"),
        byte_stream: None,
        done: true,
    }
}
