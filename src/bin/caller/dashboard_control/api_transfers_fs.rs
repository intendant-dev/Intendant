//! Transfer jobs and the scoped filesystem surface: job creation for
//! artifacts/reports/uploads/recordings/frames, chunked upload and
//! download IO, and the fs stat/list/mkdir/rename/delete/read/write
//! handlers with their range readers.

use super::*;

/// Resolve where transfer jobs persist for this daemon: the project store
/// when a project root exists, the daemon-global fallback store otherwise
/// (see `global_store.rs`). Infallible — projectless daemons are served,
/// not refused.
pub(crate) fn transfer_store_scope(runtime: &ControlRuntime) -> crate::global_store::StoreScope {
    crate::global_store::StoreScope::resolve_in(
        runtime.project_root.as_deref(),
        &runtime.state_root,
    )
}

// The job-handle alias reader moved to the neutral transfer core
// (`web_gateway::routes_transfers`) with the S9 conversion; the
// re-export keeps existing references compiling.
pub(crate) use crate::web_gateway::transfer_id_param;

pub(crate) fn transfer_store_task_error(
    error: tokio::task::JoinError,
    label: &str,
) -> crate::transfer_store::TransferStoreError {
    crate::transfer_store::TransferStoreError::new(500, format!("{label} task failed: {error}"))
}

pub(crate) fn transfer_json_error_message(body: &serde_json::Value) -> String {
    body.get("error")
        .and_then(|value| value.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| body.to_string())
}

pub(crate) fn transfer_artifact_type(artifact: &serde_json::Value) -> String {
    string_param(artifact, &["type", "kind", "source_kind", "sourceKind"]).to_ascii_lowercase()
}

pub(crate) async fn transfer_create_artifact_download_job(
    home: &std::path::Path,
    scope: crate::global_store::StoreScope,
    artifact: serde_json::Value,
    runtime: &ControlRuntime,
) -> Result<crate::transfer_store::TransferJob, crate::transfer_store::TransferStoreError> {
    match transfer_artifact_type(&artifact).as_str() {
        "session_report" | "session-report" => {
            transfer_create_session_report_download_job(home, scope, artifact, runtime).await
        }
        "staged_upload" | "staged-upload" | "upload" => {
            transfer_create_staged_upload_download_job(scope, artifact, runtime).await
        }
        "recording_asset" | "recording-asset" => {
            transfer_create_recording_asset_download_job(home, scope, artifact, runtime, false)
                .await
        }
        "session_recording_asset" | "session-recording-asset" => {
            transfer_create_recording_asset_download_job(home, scope, artifact, runtime, true).await
        }
        "session_frame_asset" | "session-frame-asset" | "frame_asset" | "frame-asset" => {
            transfer_create_session_frame_download_job(home, scope, artifact).await
        }
        "" => Err(crate::transfer_store::TransferStoreError::new(
            400,
            "missing artifact type",
        )),
        other => Err(crate::transfer_store::TransferStoreError::new(
            400,
            format!("unsupported transfer artifact type: {other}"),
        )),
    }
}

pub(crate) async fn transfer_create_session_report_download_job(
    home: &std::path::Path,
    scope: crate::global_store::StoreScope,
    artifact: serde_json::Value,
    runtime: &ControlRuntime,
) -> Result<crate::transfer_store::TransferJob, crate::transfer_store::TransferStoreError> {
    let session_id = optional_string_param(&artifact, &["session_id", "sessionId", "id"])
        .unwrap_or_else(|| "current".to_string());
    let (session_log, query_ctx) = {
        let session = runtime.shared_session.read().await;
        (session.session_log.clone(), session.query_ctx.clone())
    };
    let report = tokio::task::spawn_blocking({
        let session_id = session_id.clone();
        let home = home.to_path_buf();
        move || {
            crate::web_gateway::session_report_zip_for_request(
                &home,
                &session_id,
                session_log.as_ref(),
                query_ctx.as_ref(),
            )
        }
    })
    .await
    .map_err(|e| transfer_store_task_error(e, "session report transfer"))?
    .map_err(|err| {
        let (status, message) = match err {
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
        crate::transfer_store::TransferStoreError::new(status, message)
    })?;
    tokio::task::spawn_blocking(move || {
        crate::transfer_store::create_download_job_from_bytes(
            &scope,
            report.bytes,
            &report.filename,
            "application/zip",
            "session_report",
            Some("Session report".to_string()),
            Some(artifact),
        )
    })
    .await
    .map_err(|e| transfer_store_task_error(e, "session report transfer"))?
}

pub(crate) async fn transfer_create_staged_upload_download_job(
    scope: crate::global_store::StoreScope,
    artifact: serde_json::Value,
    runtime: &ControlRuntime,
) -> Result<crate::transfer_store::TransferJob, crate::transfer_store::TransferStoreError> {
    let upload_id = transfer_id_param(&artifact);
    if upload_id.is_empty() {
        return Err(crate::transfer_store::TransferStoreError::new(
            400,
            "missing upload id",
        ));
    }
    let (upload_root, session_dir) = active_upload_handles(runtime)
        .await
        .map_err(|error| crate::transfer_store::TransferStoreError::new(500, error))?;
    // The staged upload may live under the active session's project store
    // (when one is set) rather than the daemon's own; without either, both
    // resolve to the daemon-global store.
    let upload_scope = match upload_root {
        Some(root) => crate::global_store::StoreScope::Project(root),
        None => scope.clone(),
    };
    let session_dir = session_dir
        .unwrap_or_else(|| crate::web_gateway::pending_upload_session_dir(&upload_scope));
    tokio::task::spawn_blocking(move || {
        let descriptor = crate::upload_store::find_upload(&upload_id, &session_dir, &upload_scope)
            .ok_or_else(|| {
                crate::transfer_store::TransferStoreError::new(404, "upload not found")
            })?;
        crate::transfer_store::create_download_job_from_path(
            &scope,
            descriptor.path.clone(),
            Some(descriptor.name.clone()),
            Some(descriptor.mime.clone()),
            Some("staged_upload".to_string()),
            Some(format!("Staged upload {}", descriptor.name)),
            Some(artifact),
        )
    })
    .await
    .map_err(|e| transfer_store_task_error(e, "staged upload transfer"))?
}

pub(crate) async fn transfer_create_recording_asset_download_job(
    home: &std::path::Path,
    scope: crate::global_store::StoreScope,
    artifact: serde_json::Value,
    runtime: &ControlRuntime,
    session_scoped: bool,
) -> Result<crate::transfer_store::TransferJob, crate::transfer_store::TransferStoreError> {
    let stream_name = optional_string_param(&artifact, &["stream_name", "streamName", "stream"])
        .ok_or_else(|| {
            crate::transfer_store::TransferStoreError::new(400, "missing stream_name")
        })?;
    if !recording_stream_name_is_safe(&stream_name) {
        return Err(crate::transfer_store::TransferStoreError::new(
            400,
            "invalid stream_name",
        ));
    }
    let asset =
        optional_string_param(&artifact, &["asset", "filename", "path"]).ok_or_else(|| {
            crate::transfer_store::TransferStoreError::new(400, "missing recording asset")
        })?;
    if !recording_asset_name_is_safe(&asset) {
        return Err(crate::transfer_store::TransferStoreError::new(
            400,
            "invalid recording asset",
        ));
    }
    let resolved = if session_scoped {
        let session_id = string_param(&artifact, &["session_id", "sessionId", "id"]);
        if !crate::web_gateway::session_lookup_id_is_safe(&session_id) {
            return Err(crate::transfer_store::TransferStoreError::new(
                400,
                "invalid session id",
            ));
        }
        let session_dir = crate::web_gateway::resolve_bare_session_dir_from_home(home, &session_id);
        resolve_session_recording_asset(session_dir, &stream_name, &asset)
    } else {
        let Some(registry) = active_recording_registry(runtime).await else {
            return Err(crate::transfer_store::TransferStoreError::new(
                404,
                "recording registry unavailable",
            ));
        };
        // Transport edge: resolve the real daemon recordings dir here
        // (the shared core takes it injected since S8).
        resolve_live_recording_asset_in_daemon_dir(
            registry,
            &crate::debug::daemon_recordings_dir(),
            &stream_name,
            &asset,
        )
        .await
    }
    .map_err(|(status, body)| {
        crate::transfer_store::TransferStoreError::new(status, transfer_json_error_message(&body))
    })?;
    transfer_create_recording_asset_job(scope, artifact, stream_name, asset, resolved).await
}

pub(crate) async fn transfer_create_recording_asset_job(
    scope: crate::global_store::StoreScope,
    artifact: serde_json::Value,
    stream_name: String,
    asset: String,
    resolved: RecordingAsset,
) -> Result<crate::transfer_store::TransferJob, crate::transfer_store::TransferStoreError> {
    match resolved {
        RecordingAsset::Bytes {
            bytes,
            content_type,
            filename,
        } => tokio::task::spawn_blocking(move || {
            crate::transfer_store::create_download_job_from_bytes(
                &scope,
                bytes,
                &filename,
                content_type,
                "recording_asset",
                Some(format!("{stream_name} {asset}")),
                Some(artifact),
            )
        })
        .await
        .map_err(|e| transfer_store_task_error(e, "recording artifact transfer"))?,
        RecordingAsset::File {
            path,
            content_type,
            filename,
        } => tokio::task::spawn_blocking(move || {
            crate::transfer_store::create_download_job_from_path(
                &scope,
                path,
                Some(filename),
                Some(content_type.to_string()),
                Some("recording_asset".to_string()),
                Some(format!("{stream_name} {asset}")),
                Some(artifact),
            )
        })
        .await
        .map_err(|e| transfer_store_task_error(e, "recording artifact transfer"))?,
    }
}

pub(crate) async fn transfer_create_session_frame_download_job(
    home: &std::path::Path,
    scope: crate::global_store::StoreScope,
    artifact: serde_json::Value,
) -> Result<crate::transfer_store::TransferJob, crate::transfer_store::TransferStoreError> {
    let session_id = string_param(&artifact, &["session_id", "sessionId", "id"]);
    if !crate::web_gateway::session_lookup_id_is_safe(&session_id) {
        return Err(crate::transfer_store::TransferStoreError::new(
            400,
            "invalid session id",
        ));
    }
    let filename = optional_string_param(&artifact, &["filename", "frame", "asset", "name"])
        .ok_or_else(|| {
            crate::transfer_store::TransferStoreError::new(400, "missing frame filename")
        })?;
    if !session_frame_filename_is_safe(&filename) {
        return Err(crate::transfer_store::TransferStoreError::new(
            400,
            "invalid frame filename",
        ));
    }
    let session_dir = crate::web_gateway::resolve_bare_session_dir_from_home(home, &session_id)
        .ok_or_else(|| crate::transfer_store::TransferStoreError::new(404, "session not found"))?;
    let path = session_dir.join("frames").join(&filename);
    if !path.exists() {
        return Err(crate::transfer_store::TransferStoreError::new(
            404,
            "frame not found",
        ));
    }
    let content_type = if filename.ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    tokio::task::spawn_blocking(move || {
        crate::transfer_store::create_download_job_from_path(
            &scope,
            path,
            Some(filename.clone()),
            Some(content_type.to_string()),
            Some("session_frame_asset".to_string()),
            Some(format!("{session_id} {filename}")),
            Some(artifact),
        )
    })
    .await
    .map_err(|e| transfer_store_task_error(e, "session frame transfer"))?
}

pub(crate) async fn api_transfer_jobs_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let scope = transfer_store_scope(runtime);
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    // Scope-restricted grants get the shared core's scope-filtered
    // listing (HTTP passes its caller's policy the same way);
    // unrestricted grants list unchanged.
    let filesystem = runtime.grant.filesystem();
    frame_api_response(
        id,
        crate::web_gateway::transfer_jobs_api_response(scope, &params, filesystem.as_ref()).await,
        "transfer jobs",
    )
}

pub(crate) async fn api_transfer_job_create_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    // Transport edge: resolve the real home once; the artifact fixtures
    // drive the `_from_home` variant with an injected temp home.
    api_transfer_job_create_response_from_home(id, params, runtime, &crate::platform::home_dir())
        .await
}

pub(crate) async fn api_transfer_job_create_response_from_home(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
    home: &std::path::Path,
) -> serde_json::Value {
    let scope = transfer_store_scope(runtime);
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    let response = match crate::web_gateway::classify_transfer_create(&params) {
        Err(response) => response,
        Ok(crate::web_gateway::TransferCreateRequest::Artifact(artifact)) => {
            // The runtime-coupled arm: artifact resolution reads live
            // session handles (report builders, staged uploads, the
            // recording registry) — the transport edge HTTP
            // deliberately lacks (divergence #24).
            crate::web_gateway::transfer_job_result_api_response(
                transfer_create_artifact_download_job(home, scope, artifact, runtime).await,
            )
        }
        Ok(crate::web_gateway::TransferCreateRequest::Path(kind)) => {
            crate::web_gateway::transfer_path_create_api_response(scope, params, kind).await
        }
    };
    frame_api_response(id, response, "transfer create")
}

pub(crate) async fn api_transfer_job_delete_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let scope = transfer_store_scope(runtime);
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    frame_api_response(
        id,
        crate::web_gateway::transfer_job_delete_api_response(scope, &params).await,
        "transfer delete",
    )
}

pub(crate) async fn api_transfer_upload_commit_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> serde_json::Value {
    let scope = transfer_store_scope(runtime);
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    frame_api_response(
        id,
        crate::web_gateway::transfer_upload_commit_api_response(scope, &params).await,
        "transfer upload commit",
    )
}

/// Terminal leg of a transfer chunk upload: the bytes arrived via
/// `upload_start`/`upload_chunk` frames (op-level authority checked at
/// `upload_start`), and the spool rides the same
/// [`crate::web_gateway::SpooledBody`] handle the HTTP chunk row
/// streams into. The path scope check runs here, where the params are
/// final — the same late-authorization pattern as `api_fs_write`'s
/// upload leg: for scope-restricted grants the method gate re-checks
/// the named job's destination against the caller's write scope.
pub(crate) async fn api_transfer_upload_chunk_task_response(
    id: String,
    upload: InboundUploadState,
    runtime: ControlRuntime,
) -> ControlTaskResponse {
    if let Err(error) = authorize_dashboard_control_method(
        &runtime,
        "api_transfer_upload_chunk",
        Some(&upload.params),
    ) {
        return ControlTaskResponse {
            id: id.clone(),
            frame: frame_api_response(
                id,
                crate::web_gateway::transfer_error_api_response(403, error),
                "transfer upload chunk",
            ),
            byte_stream: None,
            done: true,
        };
    }
    let scope = transfer_store_scope(&runtime);
    let (params, body) = match upload.into_spooled_body() {
        Ok(spooled) => spooled,
        Err(e) => {
            return ControlTaskResponse {
                id: id.clone(),
                frame: frame_api_response(
                    id,
                    crate::web_gateway::transfer_error_api_response(
                        500,
                        format!("spool upload chunk: {e}"),
                    ),
                    "transfer upload chunk",
                ),
                byte_stream: None,
                done: true,
            };
        }
    };
    let frame = frame_api_response(
        id.clone(),
        crate::web_gateway::transfer_upload_chunk_api_response(scope, &params, body).await,
        "transfer upload chunk",
    );
    ControlTaskResponse {
        id,
        frame,
        byte_stream: None,
        done: true,
    }
}

pub(crate) async fn api_transfer_download_read_task_response(
    id: String,
    params: Option<&serde_json::Value>,
    runtime: &ControlRuntime,
) -> ControlTaskResponse {
    let scope = transfer_store_scope(runtime);
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    // Transport-owned range normalization: the tunnel's offset/length
    // param aliases become the neutral request's ByteRange, exactly as
    // the fs read wrapper normalizes (design §2.1).
    let offset = match optional_u64_param(&params, &["offset", "start"]) {
        Ok(value) => value.unwrap_or(0),
        Err(error) => {
            return frame_api_task_response(
                id,
                crate::web_gateway::transfer_error_api_response(400, error),
                "transfer-download",
                "transfer download",
            );
        }
    };
    let length = match optional_u64_param(&params, &["length", "limit"]) {
        Ok(value) => value,
        Err(error) => {
            return frame_api_task_response(
                id,
                crate::web_gateway::transfer_error_api_response(400, error),
                "transfer-download",
                "transfer download",
            );
        }
    };
    let response = crate::web_gateway::transfer_download_read_api_response(
        scope,
        &params,
        crate::web_gateway::ByteRange::OffsetLength { offset, length },
    )
    .await;
    frame_api_task_response(id, response, "transfer-download", "transfer download")
}

/// Build the neutral [`crate::web_gateway::ApiRequest`] for a tunnel
/// method: the frame's `params` object rides verbatim (transport-
/// unification design §2.1 — the tunnel's shape is the canonical one).
fn control_api_request(
    params: Option<&serde_json::Value>,
    range: Option<crate::web_gateway::ByteRange>,
) -> crate::web_gateway::ApiRequest {
    crate::web_gateway::ApiRequest {
        params: params.cloned().unwrap_or_else(|| serde_json::json!({})),
        range,
    }
}

pub(crate) async fn api_fs_stat_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let request = control_api_request(params, None);
    let result =
        tokio::task::spawn_blocking(move || crate::web_gateway::fs_stat_api_response(&request))
            .await;
    match result {
        Ok(response) => frame_api_response(id, response, "filesystem stat"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("filesystem stat task failed: {e}"),
        }),
    }
}

pub(crate) async fn api_fs_list_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let request = control_api_request(params, None);
    let result =
        tokio::task::spawn_blocking(move || crate::web_gateway::fs_list_api_response(&request))
            .await;
    match result {
        Ok(response) => frame_api_response(id, response, "filesystem list"),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("filesystem list task failed: {e}"),
        }),
    }
}

pub(crate) async fn api_fs_mkdir_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    let params = params.cloned().unwrap_or_else(|| serde_json::json!({}));
    // Transport-owned param decode (HTTP's twin decodes a typed serde
    // request); the historical string_param read carries over verbatim.
    let path = string_param(&params, &["path"]);
    frame_api_response(
        id,
        crate::web_gateway::fs_mkdir_api_response(&path),
        "filesystem mkdir",
    )
}

pub(crate) async fn api_fs_rename_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Transport-owned param decode: the historical lenient reads,
    // verbatim (the neutral fn owns the blocking apply leg).
    let from = params
        .and_then(|p| p.get("from"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let to = params
        .and_then(|p| p.get("to"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    frame_api_response(
        id,
        crate::web_gateway::fs_rename_api_response(from, to).await,
        "filesystem rename",
    )
}

pub(crate) async fn api_fs_delete_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Transport-owned param decode: the historical lenient reads,
    // verbatim (the neutral fn owns the blocking apply leg).
    let path = params
        .and_then(|p| p.get("path"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let recursive = params
        .and_then(|p| p.get("recursive"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    frame_api_response(
        id,
        crate::web_gateway::fs_delete_api_response(path, recursive).await,
        "filesystem delete",
    )
}

/// Terminal leg of an `api_fs_write` upload: the file contents arrived via
/// `upload_start`/`upload_chunk` frames (op-level authority checked at
/// `upload_start`); the path scope check runs here, where the params are
/// final, via the same `authorize_dashboard_control_method` gate a plain
/// request would pass through.
pub(crate) async fn api_fs_write_upload_task_response(
    id: String,
    upload: InboundUploadState,
    runtime: ControlRuntime,
) -> ControlTaskResponse {
    if let Err(error) =
        authorize_dashboard_control_method(&runtime, "api_fs_write", Some(&upload.params))
    {
        return ControlTaskResponse {
            id: id.clone(),
            frame: http_body_response(
                id,
                403,
                serde_json::json!({ "error": error }).to_string(),
                "filesystem write",
            ),
            byte_stream: None,
            done: true,
        };
    }
    // Drain the upload spool off the async runtime — the content
    // carriage is transport-owned (the tunnel's upload lane vs HTTP's
    // JSON content fields); the apply leg is the shared neutral seam.
    // Memory spools (≤1 MiB — the typical dashboard file save) move out
    // with zero disk I/O; disk spools read back as before.
    let read_result = tokio::task::spawn_blocking(move || {
        let InboundUploadState {
            params,
            mut spool,
            received_bytes,
            ..
        } = upload;
        spool
            .take_bytes(received_bytes)
            .map(|bytes| (params, bytes))
    })
    .await;
    let frame = match read_result {
        Ok(Ok((params, bytes))) => frame_api_response(
            id.clone(),
            crate::web_gateway::fs_write_bytes_api_response(
                crate::web_gateway::fs_write_args_from_params(&params),
                bytes,
            )
            .await,
            "filesystem write",
        ),
        Ok(Err(e)) => http_body_response(
            id.clone(),
            500,
            serde_json::json!({
                "error": format!("could not read upload tempfile: {e}")
            })
            .to_string(),
            "filesystem write",
        ),
        Err(e) => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("filesystem write task failed: {e}"),
        }),
    };
    ControlTaskResponse {
        id,
        frame,
        byte_stream: None,
        done: true,
    }
}

pub(crate) async fn api_fs_read_task_response(
    id: String,
    params: Option<&serde_json::Value>,
) -> ControlTaskResponse {
    // Transport-owned range normalization: the tunnel's offset/length
    // param aliases become the neutral request's ByteRange, exactly as
    // the HTTP shim lifts its `Range` header (design §2.1 — ranges
    // arrive pre-normalized, per transport).
    let offset = match params
        .map(|p| optional_u64_param(p, &["offset", "start"]))
        .unwrap_or(Ok(None))
    {
        Ok(value) => value.unwrap_or(0),
        Err(error) => {
            return filesystem_read_error_task_response(
                id,
                400,
                serde_json::json!({ "ok": false, "error": error }),
            );
        }
    };
    let length = match params
        .map(|p| optional_u64_param(p, &["length", "limit"]))
        .unwrap_or(Ok(None))
    {
        Ok(value) => value,
        Err(error) => {
            return filesystem_read_error_task_response(
                id,
                400,
                serde_json::json!({ "ok": false, "error": error }),
            );
        }
    };
    let request = control_api_request(
        params,
        Some(crate::web_gateway::ByteRange::OffsetLength { offset, length }),
    );
    let result =
        tokio::task::spawn_blocking(move || crate::web_gateway::fs_read_api_response(&request))
            .await;
    match result {
        Ok(response) => frame_api_task_response(id, response, "fs-read", "filesystem read"),
        Err(e) => ControlTaskResponse {
            id: id.clone(),
            frame: serde_json::json!({
                "t": "response",
                "id": id,
                "ok": false,
                "error": format!("filesystem read task failed: {e}"),
            }),
            byte_stream: None,
            done: true,
        },
    }
}

pub(crate) fn filesystem_read_error_task_response(
    id: String,
    status: u16,
    body: serde_json::Value,
) -> ControlTaskResponse {
    ControlTaskResponse {
        id: id.clone(),
        frame: http_body_response(id, status, body.to_string(), "filesystem read"),
        byte_stream: None,
        done: true,
    }
}
