//! Transport-neutral cores of the transfer-jobs family (transport-
//! unification design §4 / S9): durable resumable transfers — job list,
//! path-based create (download sources and upload destinations),
//! offset-addressed chunk appends, commit, delete, and ranged download
//! reads — shaped as [`ApiResponse`]s over an injected
//! [`StoreScope`]. The datachannel tunnel's `api_transfer_*` handlers
//! delegate here (S9a, byte-identical per the goldens); the six
//! `/api/transfers` HTTP rows are thin adapters over the same fns
//! (S9b, task #6).
//!
//! Artifact-shaped download creates (session reports, staged uploads,
//! recording/frame assets) resolve against live session handles and
//! stay transport-edge-owned: the tunnel resolves them with its
//! `ControlRuntime` and feeds the result back through
//! [`transfer_job_result_api_response`]; the HTTP lane answers a clear
//! 400 (parity divergence #24).

use super::*;
use crate::global_store::StoreScope;
use crate::transfer_store::{TransferJob, TransferKind, TransferStoreError};

/// Per-request body cap for `POST /api/transfers/{id}/chunk` (design
/// §4): bounds what one chunk may spool to memory/disk. Deliberately
/// far under the staged-attachment cap — resumability makes small
/// chunks cheap, and N capped chunks + commit is exactly how an
/// over-100-MiB upload rides direct HTTP (task #6). Pinned (with the
/// row's `Streaming` policy) by the gateway body-cap test.
pub(crate) const TRANSFER_HTTP_CHUNK_MAX_BYTES: usize = 32 * 1024 * 1024;

/// The job-handle aliases every transfer method accepts, `id` first
/// (the tunnel's historical precedence). A resume token works anywhere
/// an id does — `transfer_store::find_job` resolves either.
pub(crate) fn transfer_id_param(params: &serde_json::Value) -> String {
    string_param(
        params,
        &[
            "id",
            "job_id",
            "jobId",
            "resume_token",
            "resumeToken",
            "token",
        ],
    )
}

/// The one denial every failed job-scope re-check surfaces —
/// unresolvable handle, artifact-shaped job, or out-of-scope path all
/// read identically, so a denial never becomes a job-existence or
/// job-path oracle for a scope-restricted caller. Both lanes emit this
/// string verbatim (the mirror tests pin it).
pub(crate) const TRANSFER_JOB_SCOPE_DENIED: &str =
    "transfer job is outside the granted filesystem scope";

/// The filesystem access a job-addressed transfer method exercises on
/// the resolved job (the 2026-07-11 job-path re-check: scope-restricted
/// callers act on a job by re-checking the job's *real* filesystem path
/// under the standard scope rules, replacing the old blanket pathless
/// denial that made the flow unusable for exactly the principals it was
/// scoped for).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferJobAccess {
    /// Ranged download reads: read the job's download source.
    ReadSource,
    /// List/status visibility: read the job's user path (a write scope
    /// implies read under `filesystem_access_allowed`, so a write-only
    /// grant still sees the upload jobs it can chunk into).
    ReadJobPath,
    /// Upload chunk appends and commits: write the upload destination.
    WriteDestination,
    /// Delete: write the job's user path (upload destination, else
    /// download source — cancelling a job is authority over its file).
    WriteJobPath,
}

impl TransferJobAccess {
    fn kind(self) -> crate::peer::access_policy::FilesystemAccessKind {
        match self {
            Self::ReadSource | Self::ReadJobPath => {
                crate::peer::access_policy::FilesystemAccessKind::Read
            }
            Self::WriteDestination | Self::WriteJobPath => {
                crate::peer::access_policy::FilesystemAccessKind::Write
            }
        }
    }
}

/// The transfer's *real* user-filesystem path for a scope re-check —
/// the job record's download source / upload destination, never the
/// store's JSON record location (`transfer_store::job_path`). `None`
/// (⇒ deny fail-closed) for artifact-shaped jobs — daemon-materialized
/// or artifact-resolved sources (session reports, staged uploads,
/// recording/frame assets; their creates are tunnel-only, divergence
/// #24) live in daemon-internal stores no user grant names — and for
/// jobs lacking the rule's path (e.g. a chunk aimed at a download job).
fn transfer_job_scope_path(
    job: &TransferJob,
    access: TransferJobAccess,
) -> Option<&std::path::Path> {
    if job.managed_source || job.artifact.is_some() {
        return None;
    }
    match access {
        TransferJobAccess::ReadSource => job.source_path.as_deref(),
        TransferJobAccess::WriteDestination => job.destination_path.as_deref(),
        TransferJobAccess::ReadJobPath | TransferJobAccess::WriteJobPath => job
            .destination_path
            .as_deref()
            .or(job.source_path.as_deref()),
    }
}

/// Whether one already-loaded job passes a scope-restricted caller's
/// policy under `access` — the list row's filter predicate and the core
/// of [`check_scoped_transfer_job`].
fn transfer_job_passes_scope(
    policy: &crate::peer::access_policy::FilesystemAccessPolicy,
    job: &TransferJob,
    access: TransferJobAccess,
) -> bool {
    let Some(path) = transfer_job_scope_path(job, access) else {
        return false;
    };
    let subject = match access {
        // List/status visibility must include in-flight upload jobs,
        // whose final destination is not on disk yet: judge the
        // nearest existing ancestor, exactly as the Write kind
        // normalizes inside `filesystem_access_allowed` — the strict
        // per-row checks still gate the actual IO.
        TransferJobAccess::ReadJobPath => {
            match path.ancestors().find(|candidate| candidate.exists()) {
                Some(existing) => existing,
                None => return false,
            }
        }
        _ => path,
    };
    crate::peer::access_policy::filesystem_access_allowed(policy, access.kind(), subject).is_ok()
}

/// A job-addressed re-check's outcome. `path` is the job's resolved
/// real filesystem path whenever the handle resolved to one — the
/// lanes' audit trails log it even on an out-of-scope denial — and a
/// denial always reads [`TRANSFER_JOB_SCOPE_DENIED`] verbatim.
pub(crate) struct TransferJobScopeCheck {
    pub(crate) path: Option<std::path::PathBuf>,
    pub(crate) allowed: bool,
}

/// Resolve and scope-check one job-addressed transfer method for a
/// scope-restricted caller — the shared, transport-neutral twin of the
/// create-time target check. Both lanes call exactly this fn (HTTP's
/// job-addressed rows and the tunnel's `api_transfer_*` authorizer), so
/// their decisions and denial wording are identical by construction.
/// The handle resolves by id or resume token through the *lane's own*
/// store scope (`http_transfer_scope` / the tunnel's
/// `transfer_store_scope`); unrestricted principals never reach here —
/// their job-addressed rows stay op-only, with no store lookup.
pub(crate) fn check_scoped_transfer_job(
    store: &StoreScope,
    policy: &crate::peer::access_policy::FilesystemAccessPolicy,
    handle: &str,
    access: TransferJobAccess,
) -> TransferJobScopeCheck {
    let Some(job) = crate::transfer_store::find_job(store, handle) else {
        return TransferJobScopeCheck {
            path: None,
            allowed: false,
        };
    };
    TransferJobScopeCheck {
        path: transfer_job_scope_path(&job, access).map(std::path::Path::to_path_buf),
        allowed: transfer_job_passes_scope(policy, &job, access),
    }
}

/// `{"ok": false, "error": …}` under the canonical json tail — the
/// transfer family's error shape on both lanes (the tunnel injects its
/// `_httpStatus` metadata on top; HTTP carries the status line).
pub(crate) fn transfer_error_api_response(status: u16, message: impl Into<String>) -> ApiResponse {
    ApiResponse::json(
        status,
        JsonBody::Value(serde_json::json!({ "ok": false, "error": message.into() })),
    )
}

fn transfer_store_error_api_response(error: TransferStoreError) -> ApiResponse {
    transfer_error_api_response(error.status, error.message)
}

/// `{"ok": true, "job": <job>}` / store-error shaping shared by create,
/// chunk, commit — and the tunnel's runtime-coupled artifact-create arm.
pub(crate) fn transfer_job_result_api_response(
    result: Result<TransferJob, TransferStoreError>,
) -> ApiResponse {
    match result {
        Ok(job) => ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({ "ok": true, "job": job })),
        ),
        Err(error) => transfer_store_error_api_response(error),
    }
}

/// Blocking-task join failures (panic/cancel — unreachable in practice)
/// converge on the enveloped 500, exactly as the fs quartet's
/// conversion settled it (parity divergence #10/#25).
fn transfer_join_error(label: &str, error: tokio::task::JoinError) -> ApiResponse {
    transfer_error_api_response(500, format!("{label} task failed: {error}"))
}

/// List jobs, newest first: `{"ok": true, "jobs": […]}`. A job-handle
/// param (any [`transfer_id_param`] alias) filters to that job — the
/// HTTP row's `?id=` filter; the tunnel gains it additively (its
/// callers historically pass no params, pinned by the goldens).
///
/// `fs_scope` is the caller's filesystem policy when the caller is
/// scope-restricted (`None` = unrestricted, listing unchanged): the
/// listing is never blanket-denied for scoped callers — it is filtered
/// to the jobs whose real paths pass the caller's read scope
/// ([`TransferJobAccess::ReadJobPath`]; artifact-shaped jobs are
/// daemon-internal and never listed). The `?id=`/resume-token form gets
/// the same per-job re-check *as a filter*: an out-of-scope or
/// unresolvable handle yields an empty 200, never a denial that would
/// oracle job existence. Both lanes pass their own caller's policy, so
/// the filtered listings are identical.
pub(crate) async fn transfer_jobs_api_response(
    scope: StoreScope,
    params: &serde_json::Value,
    fs_scope: Option<&crate::peer::access_policy::FilesystemAccessPolicy>,
) -> ApiResponse {
    let filter = transfer_id_param(params);
    let policy = fs_scope.cloned();
    let result = tokio::task::spawn_blocking(move || {
        let jobs = crate::transfer_store::list_jobs(&scope);
        match policy {
            Some(policy) => jobs
                .into_iter()
                .filter(|job| {
                    transfer_job_passes_scope(&policy, job, TransferJobAccess::ReadJobPath)
                })
                .collect(),
            None => jobs,
        }
    })
    .await;
    match result {
        Ok(jobs) => {
            let jobs: Vec<TransferJob> = if filter.is_empty() {
                jobs
            } else {
                jobs.into_iter()
                    .filter(|job| job.id == filter || job.resume_token == filter)
                    .collect()
            };
            ApiResponse::json(
                200,
                JsonBody::Value(serde_json::json!({ "ok": true, "jobs": jobs })),
            )
        }
        Err(e) => transfer_join_error("transfer jobs", e),
    }
}

/// How a create request routes, preserving the tunnel's historical
/// order: the kind parses first (its 400 wins over everything), and
/// only a download create carrying an `artifact` object is
/// runtime-coupled (an upload create's `artifact` key is ignored,
/// exactly as before).
pub(crate) enum TransferCreateRequest {
    Path(TransferKind),
    Artifact(serde_json::Value),
}

pub(crate) fn classify_transfer_create(
    params: &serde_json::Value,
) -> Result<TransferCreateRequest, ApiResponse> {
    let kind = string_param(params, &["kind", "type"]);
    let Some(kind) = TransferKind::from_str(&kind.to_ascii_lowercase()) else {
        return Err(transfer_error_api_response(
            400,
            "transfer kind must be download or upload",
        ));
    };
    if kind == TransferKind::Download {
        if let Some(artifact) = params
            .get("artifact")
            .filter(|value| value.is_object())
            .cloned()
        {
            return Ok(TransferCreateRequest::Artifact(artifact));
        }
    }
    Ok(TransferCreateRequest::Path(kind))
}

/// The upload-create params, decoded with the tunnel's historical
/// lenient alias reads.
struct UploadCreateParams {
    destination: String,
    original_name: String,
    mime: String,
    total_size: Option<u64>,
    /// Declared content hash, verified at commit (design §4; the store
    /// normalizes/validates it).
    sha256: Option<String>,
    conflict_policy: crate::transfer_store::TransferConflictPolicy,
}

fn upload_create_params(
    params: &serde_json::Value,
) -> Result<UploadCreateParams, TransferStoreError> {
    let destination = string_param(
        params,
        &["destination", "destination_path", "destinationPath", "path"],
    );
    if destination.is_empty() {
        return Err(TransferStoreError::new(400, "missing destination"));
    }
    let original_name = optional_string_param(
        params,
        &[
            "name",
            "filename",
            "file_name",
            "fileName",
            "original_name",
            "originalName",
        ],
    )
    .unwrap_or_else(|| "upload.bin".to_string());
    let mime = optional_string_param(params, &["mime", "content_type", "contentType"])
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let total_size = optional_u64_param(
        params,
        &[
            "total_size",
            "totalSize",
            "total_bytes",
            "totalBytes",
            "size",
        ],
    )
    .map_err(|error| TransferStoreError::new(400, error))?;
    let sha256 = optional_string_param(params, &["sha256"]);
    let conflict = optional_string_param(
        params,
        &[
            "conflict",
            "conflict_policy",
            "conflictPolicy",
            "if_exists",
            "ifExists",
        ],
    )
    .unwrap_or_else(|| "fail".to_string());
    let conflict_policy =
        crate::transfer_store::TransferConflictPolicy::from_str(&conflict.to_ascii_lowercase())
            .ok_or_else(|| {
                TransferStoreError::new(400, "conflict policy must be fail, rename, or overwrite")
            })?;
    Ok(UploadCreateParams {
        destination,
        original_name,
        mime,
        total_size,
        sha256,
        conflict_policy,
    })
}

/// The path a path-based create targets — the download source (its
/// param aliases) or the upload destination (its). This is the path
/// the caller's lane gate scope-checks at create; the job-addressed
/// methods (chunk/commit/delete/download) carry no path of their own —
/// for scope-restricted callers each re-checks the resolved job's real
/// path instead ([`check_scoped_transfer_job`]).
pub(crate) fn transfer_create_target_path(
    params: &serde_json::Value,
    kind: TransferKind,
) -> Option<String> {
    match kind {
        TransferKind::Download => {
            optional_string_param(params, &["path", "source_path", "sourcePath", "source"])
        }
        TransferKind::Upload => optional_string_param(
            params,
            &["destination", "destination_path", "destinationPath", "path"],
        ),
    }
}

/// Path-based create, both kinds: a download job for an existing
/// source file, or an upload job (destination + partial file) awaiting
/// chunks. Path authorization is the caller's lane gate.
pub(crate) async fn transfer_path_create_api_response(
    scope: StoreScope,
    params: serde_json::Value,
    kind: TransferKind,
) -> ApiResponse {
    let result = match kind {
        TransferKind::Download => {
            let path = string_param(&params, &["path", "source_path", "sourcePath", "source"]);
            if path.is_empty() {
                return transfer_error_api_response(400, "missing path");
            }
            tokio::task::spawn_blocking(move || {
                crate::transfer_store::create_download_job(&scope, &path)
            })
            .await
        }
        TransferKind::Upload => {
            let decoded = match upload_create_params(&params) {
                Ok(decoded) => decoded,
                Err(error) => return transfer_store_error_api_response(error),
            };
            tokio::task::spawn_blocking(move || {
                crate::transfer_store::create_upload_job(
                    &scope,
                    &decoded.destination,
                    &decoded.original_name,
                    &decoded.mime,
                    decoded.total_size,
                    decoded.sha256,
                    decoded.conflict_policy,
                )
            })
            .await
        }
    };
    match result {
        Ok(result) => transfer_job_result_api_response(result),
        Err(e) => transfer_join_error("transfer create", e),
    }
}

/// The HTTP lane's create composition: the shared classify, path-based
/// creates through the shared core, and the tunnel-only 400 for
/// artifact-shaped creates (parity divergence #24 — their resolution
/// reads live session handles the HTTP edge deliberately lacks). Path
/// authorization is the caller's lane gate, on
/// [`transfer_create_target_path`].
pub(crate) async fn transfer_job_create_http_api_response(
    scope: StoreScope,
    params: serde_json::Value,
) -> ApiResponse {
    match classify_transfer_create(&params) {
        Err(response) => response,
        Ok(TransferCreateRequest::Artifact(_)) => {
            transfer_error_api_response(400, "artifact transfers require the dashboard tunnel")
        }
        Ok(TransferCreateRequest::Path(kind)) => {
            transfer_path_create_api_response(scope, params, kind).await
        }
    }
}

/// Offset-addressed chunk append: the spooled body — however its
/// transport carried it, upload frames or a raw streamed HTTP body —
/// appends at `offset` (alias `start`; default 0). The destination was
/// path-scoped when the job was created; the chunk names only the job.
pub(crate) async fn transfer_upload_chunk_api_response(
    scope: StoreScope,
    params: &serde_json::Value,
    body: SpooledBody,
) -> ApiResponse {
    let job_id = transfer_id_param(params);
    if job_id.is_empty() {
        return transfer_error_api_response(400, "missing id");
    }
    let offset = match optional_u64_param(params, &["offset", "start"]) {
        Ok(value) => value.unwrap_or(0),
        Err(error) => return transfer_error_api_response(400, error),
    };
    let chunk_len = body.len as u64;
    let result = tokio::task::spawn_blocking(move || {
        crate::transfer_store::append_upload_tempfile(&scope, &job_id, offset, body.tmp, chunk_len)
    })
    .await;
    match result {
        Ok(result) => transfer_job_result_api_response(result),
        Err(e) => transfer_join_error("transfer upload chunk", e),
    }
}

/// Verify and atomically rename the finished upload into place.
pub(crate) async fn transfer_upload_commit_api_response(
    scope: StoreScope,
    params: &serde_json::Value,
) -> ApiResponse {
    let job_id = transfer_id_param(params);
    if job_id.is_empty() {
        return transfer_error_api_response(400, "missing id");
    }
    let result = tokio::task::spawn_blocking(move || {
        crate::transfer_store::commit_upload_job(&scope, &job_id)
    })
    .await;
    match result {
        Ok(result) => transfer_job_result_api_response(result),
        Err(e) => transfer_join_error("transfer upload commit", e),
    }
}

/// Delete a job (cancelling partials / managed artifacts):
/// `{"ok": true, "deleted": <bool>}` — an already-gone job answers
/// `deleted: false`, still 200-shaped.
pub(crate) async fn transfer_job_delete_api_response(
    scope: StoreScope,
    params: &serde_json::Value,
) -> ApiResponse {
    let job_id = transfer_id_param(params);
    if job_id.is_empty() {
        return transfer_error_api_response(400, "missing id");
    }
    let result =
        tokio::task::spawn_blocking(move || crate::transfer_store::delete_job(&scope, &job_id))
            .await;
    match result {
        Ok(Ok(deleted)) => ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({ "ok": true, "deleted": deleted })),
        ),
        Ok(Err(error)) => transfer_store_error_api_response(error),
        Err(e) => transfer_join_error("transfer delete", e),
    }
}

/// Ranged download read (BYTES lane). Each [`ByteRange`] form keeps its
/// transport's historical semantics:
///
/// - `OffsetLength` — the tunnel's resumable form, exactly as before:
///   store errors (404/416/413) keep their body-only `{"ok":false,…}`
///   shapes.
/// - `HttpHeader` — the end-inclusive header, normalized against the
///   job's source size before the same store read; parse failures
///   answer 416 with the probing `Content-Range: bytes */N` tail
///   (mirroring the fs read's header form — divergence #26).
///
/// Success carries both lanes' decoration: the resume metadata object
/// (`byte_stream_end.result` on the tunnel, byte-identical to the
/// pre-conversion shape) plus the HTTP header tail — `Accept-Ranges`,
/// `Content-Range` + 206 on partials, the `X-Transfer-Range-Start` /
/// `X-Transfer-Range-End` (end-exclusive) / `X-Transfer-Total-Size` /
/// `X-Transfer-Resumable` resume echoes, `X-Content-Sha256` on
/// extent-full reads, and the attachment `Content-Disposition`. Reads
/// are capped at [`UPLOAD_MAX_BYTES`] per request on both forms (413
/// tells the client to range — resumability makes small reads cheap).
pub(crate) async fn transfer_download_read_api_response(
    scope: StoreScope,
    params: &serde_json::Value,
    range: ByteRange,
) -> ApiResponse {
    let job_id = transfer_id_param(params);
    if job_id.is_empty() {
        return transfer_error_api_response(400, "missing id");
    }
    let (offset, length) = match range {
        ByteRange::OffsetLength { offset, length } => (offset, length),
        ByteRange::HttpHeader(header) => {
            match resolve_transfer_range_header(scope.clone(), job_id.clone(), header).await {
                Ok(resolved) => resolved,
                Err(response) => return response,
            }
        }
    };
    let read_scope = scope.clone();
    let read_id = job_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::transfer_store::read_download_range(
            &read_scope,
            &read_id,
            offset,
            length,
            UPLOAD_MAX_BYTES as u64,
        )
    })
    .await;
    let (job, bytes, end) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => return transfer_store_error_api_response(error),
        Err(e) => return transfer_join_error("transfer download", e),
    };
    let content_type = job
        .mime
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let filename = job.filename.clone();
    let total_size = job.total_size.unwrap_or(bytes.len() as u64);
    let size = bytes.len();
    let source_path = job
        .source_path
        .as_ref()
        .map(|path| path.to_string_lossy().to_string());
    let job_value = serde_json::to_value(&job).unwrap_or_else(|_| serde_json::json!({}));
    // The tunnel's result sidecar, byte-identical to the
    // pre-conversion shape (the goldens pin it).
    let meta = serde_json::json!({
        "ok": true,
        "id": job.id,
        "resume_token": job.resume_token,
        "path": source_path,
        "filename": filename,
        "content_type": content_type,
        "size": size,
        "total_size": total_size,
        "offset": offset,
        "range_start": offset,
        "range_end": end,
        "resumable": true,
        "completed_bytes": job.completed_bytes,
        "status": job.status,
        "job": job_value,
    });
    let full = offset == 0 && end >= total_size;
    let mut headers: Vec<(&'static str, String)> = vec![("Accept-Ranges", "bytes".to_string())];
    if !full && end > offset {
        headers.push((
            "Content-Range",
            format!("bytes {}-{}/{}", offset, end - 1, total_size),
        ));
    }
    headers.push(("X-Transfer-Range-Start", offset.to_string()));
    headers.push(("X-Transfer-Range-End", end.to_string()));
    headers.push(("X-Transfer-Total-Size", total_size.to_string()));
    headers.push(("X-Transfer-Resumable", "true".to_string()));
    if full {
        headers.push(("X-Content-Sha256", fs_sha256_hex(&bytes)));
    }
    if let Some(name) = &filename {
        headers.push((
            "Content-Disposition",
            format!("attachment; filename=\"{}\"", name.replace('"', "")),
        ));
    }
    headers.push(("Cache-Control", "no-cache".to_string()));
    headers.push(("Connection", "close".to_string()));
    ApiResponse::Bytes {
        status: if full { 200 } else { 206 },
        content_type,
        headers,
        bytes: BytesPayload::InMemory(bytes),
        meta,
    }
}

/// Normalize an end-inclusive `Range` header into the store's
/// offset/length form against the download source's current size. An
/// empty/whitespace header and any header against an empty source read
/// full (the fs read's filter semantics); parse failures answer 416
/// with the probing `Content-Range: bytes */N` tail.
async fn resolve_transfer_range_header(
    scope: StoreScope,
    job_id: String,
    header: String,
) -> Result<(u64, Option<u64>), ApiResponse> {
    let source = tokio::task::spawn_blocking(move || {
        crate::transfer_store::download_source(&scope, &job_id)
    })
    .await
    .map_err(|e| transfer_join_error("transfer download", e))?;
    let (_job, _path, total_size) = source.map_err(transfer_store_error_api_response)?;
    let header = header.trim();
    if header.is_empty() || total_size == 0 {
        return Ok((0, None));
    }
    match parse_dashboard_range_header(header, total_size) {
        Ok(range) => Ok((
            range.start,
            Some(range.end.saturating_add(1).saturating_sub(range.start)),
        )),
        Err(message) => Err(ApiResponse::Json {
            status: 416,
            body: JsonBody::Value(serde_json::json!({ "ok": false, "error": message })),
            headers: vec![
                ("Content-Range", format!("bytes */{total_size}")),
                ("Accept-Ranges", "bytes".to_string()),
                ("Cache-Control", "no-cache".to_string()),
                ("Connection", "close".to_string()),
            ],
        }),
    }
}

// ── The HTTP lane: thin adapters over the cores above (S9b, the §4
//    rows). Transport edges only — query/body/Range parsing, the
//    transfer-family authorization mirror, store-scope resolution —
//    every response body comes from the shared fns. ──

/// What a transfer row authorizes for scope-restricted callers (a peer
/// identity or an fs-scoped IAM grant; unrestricted principals pass on
/// the row's operation alone, which the pre-dispatch gate checked).
pub(crate) enum TransferAccessTarget<'a> {
    /// POST create: the kind-aware target path the create will act on.
    /// `None` — an artifact-shaped or unparseable create — denies
    /// scope-restricted callers fail-closed, wording unchanged.
    Create(Option<&'a str>),
    /// A job-addressed row: re-check the resolved job's real path in
    /// the lane's store under the row's access rule
    /// ([`check_scoped_transfer_job`]).
    Job {
        store: &'a StoreScope,
        handle: &'a str,
        access: TransferJobAccess,
    },
}

/// The transfer family's fs gate, mirroring the tunnel's
/// `authorize_dashboard_control_filesystem` exactly:
///
/// - **create** names a target path (`Create(Some)`) — scope-checked
///   (+ audited) through [`authorize_http_filesystem_access`],
///   write-kind for both job kinds, exactly as the tunnel derives kind
///   from the method's operation; a pathless create (artifact-shaped —
///   tunnel-only, divergence #24 — or unparseable) keeps the historical
///   fail-closed denial for scope-restricted callers;
/// - the **job-addressed** methods name only a job: a scope-restricted
///   caller is re-checked against the resolved job's real filesystem
///   path through the shared [`check_scoped_transfer_job`] (the tunnel
///   authorizer calls the same fn), denying fail-closed — with one
///   uniform wording — on an unresolvable handle, an artifact-shaped
///   job, or an out-of-scope path, while unrestricted principals pass
///   on the row's operation alone with no store lookup.
///
/// `pub(crate)` so the tunnel's parity fixtures can pin both lanes'
/// decisions against each other.
pub(crate) fn authorize_http_transfer_access(
    access: &HttpAccessContext,
    identity: Option<&PeerConnectionIdentity>,
    op: crate::peer::access_policy::PeerOperation,
    target: TransferAccessTarget<'_>,
    bus: &EventBus,
) -> Result<(), String> {
    let (store, handle, job_access) = match target {
        TransferAccessTarget::Create(Some(path)) => {
            return authorize_http_filesystem_access(
                access,
                identity,
                op,
                crate::peer::access_policy::FilesystemAccessKind::Write,
                path,
                bus,
            );
        }
        TransferAccessTarget::Create(None) => {
            let denied = "filesystem request missing path".to_string();
            if let Some(identity) = identity {
                audit_peer_filesystem_access(bus, identity, op, "", false, &denied);
                return Err(denied);
            }
            if http_transfer_fs_scope(access, None).is_some() {
                bus.send(AppEvent::PresenceLog {
                    message: format!(
                        "[grant-fs] denied principal={} op={:?} path= detail={}",
                        access.principal.label, op, denied
                    ),
                    level: Some(LogLevel::Warn),
                    turn: None,
                });
                return Err(denied);
            }
            return Ok(());
        }
        TransferAccessTarget::Job {
            store,
            handle,
            access,
        } => (store, handle, access),
    };
    if let Some(identity) = identity {
        let Some(scope) = identity.record.filesystem_scope() else {
            access.decision(op).ensure_allowed()?;
            audit_peer_filesystem_access(bus, identity, op, handle, true, "allowed");
            return Ok(());
        };
        let check = check_scoped_transfer_job(store, scope, handle, job_access);
        // Audit the job's resolved real path when the handle resolved
        // to one (even on an out-of-scope denial); the raw handle is
        // the best identity an unresolvable denial has.
        let audit_path = check
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| handle.to_string());
        if check.allowed {
            audit_peer_filesystem_access(bus, identity, op, &audit_path, true, "allowed");
            return Ok(());
        }
        audit_peer_filesystem_access(
            bus,
            identity,
            op,
            &audit_path,
            false,
            TRANSFER_JOB_SCOPE_DENIED,
        );
        return Err(TRANSFER_JOB_SCOPE_DENIED.to_string());
    }
    let Some(policy) = http_transfer_fs_scope(access, None) else {
        return Ok(());
    };
    let check = check_scoped_transfer_job(store, policy, handle, job_access);
    if check.allowed {
        return Ok(());
    }
    let audit_path = check
        .path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| handle.to_string());
    bus.send(AppEvent::PresenceLog {
        message: format!(
            "[grant-fs] denied principal={} op={:?} path={} detail={}",
            access.principal.label, op, audit_path, TRANSFER_JOB_SCOPE_DENIED
        ),
        level: Some(LogLevel::Warn),
        turn: None,
    });
    Err(TRANSFER_JOB_SCOPE_DENIED.to_string())
}

/// The caller's filesystem scope on this request, `None` when the
/// caller is unrestricted: a peer identity's connection policy, else an
/// fs-scoped IAM grant's scope.
fn http_transfer_fs_scope<'a>(
    access: &'a HttpAccessContext,
    identity: Option<&'a PeerConnectionIdentity>,
) -> Option<&'a crate::peer::access_policy::FilesystemAccessPolicy> {
    if let Some(identity) = identity {
        return identity.record.filesystem_scope();
    }
    access
        .iam_state
        .as_ref()
        .and_then(|state| crate::access::iam::fs_scope_for_principal(state, &access.principal))
}

/// Transport edge: where transfer jobs persist for this daemon — the
/// project store when rooted, the daemon-global fallback otherwise
/// (`transfer_store_scope`'s HTTP twin; the cores take the result
/// injected).
fn http_transfer_scope(project_root: Option<&std::path::Path>) -> StoreScope {
    StoreScope::resolve(project_root)
}

/// `GET /api/transfers` — list jobs (`?id=`/`?resume_token=` filter).
/// Never blanket-denied for scope-restricted callers: the shared list
/// core filters the listing to the jobs whose real paths pass the
/// caller's read scope (the `?id=` form gets the same per-job re-check
/// as a filter); unrestricted principals list unchanged.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_transfer_jobs(
    stream: DemuxStream,
    request_line: &str,
    project_root: Option<std::path::PathBuf>,
    http_access_context: HttpAccessContext,
    peer_connection_identity: Option<PeerConnectionIdentity>,
    bus: EventBus,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let mut params = serde_json::Map::new();
    for key in ["id", "resume_token"] {
        if let Some(value) = query_param(request_line, key) {
            params.insert(key.to_string(), serde_json::Value::String(value));
        }
    }
    let params = serde_json::Value::Object(params);
    let fs_scope = http_transfer_fs_scope(&http_access_context, peer_connection_identity.as_ref());
    if let Some(identity) = peer_connection_identity.as_ref() {
        // The scope-filtered listing is an allowed read; leave the
        // same [peer-fs] trail line the other filesystem reads leave.
        audit_peer_filesystem_access(
            &bus,
            identity,
            crate::peer::access_policy::PeerOperation::FilesystemRead,
            "",
            true,
            "allowed",
        );
    }
    let response = transfer_jobs_api_response(
        http_transfer_scope(project_root.as_deref()),
        &params,
        fs_scope,
    )
    .await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// `POST /api/transfers` — create a job from the JSON body (the
/// tunnel's params shape verbatim). The target path is scope-checked
/// here, at create, for both kinds; artifact-shaped creates are
/// tunnel-only (divergence #24).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_transfer_job_create(
    stream: DemuxStream,
    body_text: String,
    project_root: Option<std::path::PathBuf>,
    http_access_context: HttpAccessContext,
    peer_connection_identity: Option<PeerConnectionIdentity>,
    bus: EventBus,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = match serde_json::from_str::<serde_json::Value>(&body_text) {
        Ok(params) if params.is_object() => {
            // The scope gate sees the path the create will actually
            // target (kind-aware aliases); a kind that fails to parse
            // falls through pathless — fail-closed for scoped callers,
            // the shared 400 for everyone else.
            let target = classify_transfer_create(&params)
                .ok()
                .and_then(|request| match request {
                    TransferCreateRequest::Path(kind) => transfer_create_target_path(&params, kind),
                    TransferCreateRequest::Artifact(_) => None,
                });
            match authorize_http_transfer_access(
                &http_access_context,
                peer_connection_identity.as_ref(),
                crate::peer::access_policy::PeerOperation::FilesystemWrite,
                TransferAccessTarget::Create(target.as_deref()),
                &bus,
            ) {
                Ok(()) => {
                    transfer_job_create_http_api_response(
                        http_transfer_scope(project_root.as_deref()),
                        params,
                    )
                    .await
                }
                Err(message) => transfer_error_api_response(403, message),
            }
        }
        Ok(_) => transfer_error_api_response(400, "request body must be a JSON object"),
        Err(e) => transfer_error_api_response(400, format!("invalid JSON: {e}")),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// `POST /api/transfers/{id}/chunk?offset=N[&resume_token=…]` — spool
/// the raw body (S8's `SpooledBody` lane, capped at
/// [`TRANSFER_HTTP_CHUNK_MAX_BYTES`]) and append it through the shared
/// core. Chunk auth is the row's operation plus, for scope-restricted
/// callers, the job-path re-check: the resolved job's destination must
/// pass the caller's write scope (denied before the body is read).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_transfer_upload_chunk(
    mut stream: DemuxStream,
    header_text: &str,
    request_line: &str,
    discard: Vec<u8>,
    job_id: String,
    project_root: Option<std::path::PathBuf>,
    mut http_access_context: HttpAccessContext,
    peer_connection_identity: Option<PeerConnectionIdentity>,
    bus: EventBus,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
    hosted_authority: Option<HostedHttpAuthority>,
) {
    use tokio::io::AsyncWriteExt;
    let scope = http_transfer_scope(project_root.as_deref());
    if let Err(message) = authorize_http_transfer_access(
        &http_access_context,
        peer_connection_identity.as_ref(),
        crate::peer::access_policy::PeerOperation::FilesystemWrite,
        TransferAccessTarget::Job {
            store: &scope,
            handle: &job_id,
            access: TransferJobAccess::WriteDestination,
        },
        &bus,
    ) {
        write_api_response(
            stream,
            transfer_error_api_response(403, message),
            cors,
            fleet_origin,
        )
        .await;
        return;
    }
    let mut params = serde_json::Map::new();
    params.insert("id".to_string(), serde_json::Value::String(job_id.clone()));
    for key in ["offset", "resume_token"] {
        if let Some(value) = query_param(request_line, key) {
            params.insert(key.to_string(), serde_json::Value::String(value));
        }
    }
    let params = serde_json::Value::Object(params);
    if header_text
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("expect: 100-continue"))
    {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
    }
    let body_authority = stream.http_write_authority();
    let body = stream_body_to_tempfile_with_authority(
        header_text,
        &discard,
        &mut stream,
        TRANSFER_HTTP_CHUNK_MAX_BYTES,
        body_authority,
    )
    .await;
    let response = match body {
        Err(e) => {
            let status = if e.contains("too large") {
                413
            } else if e.contains("timed out") {
                408
            } else if e == HOSTED_BODY_AUTHORITY_LOST_ERROR {
                403
            } else {
                400
            };
            transfer_error_api_response(status, e)
        }
        Ok(body) => {
            if let Some(authority) = hosted_authority {
                match authority.revalidate().await {
                    Ok(refreshed) => {
                        http_access_context = refreshed.access_context();
                    }
                    Err(error) => {
                        let status = hosted_authority_error_status(&error);
                        write_api_response(
                            stream,
                            transfer_error_api_response(status, error),
                            cors,
                            fleet_origin,
                        )
                        .await;
                        return;
                    }
                }
                if let Err(message) = authorize_http_transfer_access(
                    &http_access_context,
                    peer_connection_identity.as_ref(),
                    crate::peer::access_policy::PeerOperation::FilesystemWrite,
                    TransferAccessTarget::Job {
                        store: &scope,
                        handle: &job_id,
                        access: TransferJobAccess::WriteDestination,
                    },
                    &bus,
                ) {
                    write_api_response(
                        stream,
                        transfer_error_api_response(403, message),
                        cors,
                        fleet_origin,
                    )
                    .await;
                    return;
                }
            }
            transfer_upload_chunk_api_response(scope, &params, body).await
        }
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// `POST /api/transfers/{id}/commit` — verify and place the finished
/// upload. An optional JSON body may carry extra params; the path
/// capture is the job handle. Scope-restricted callers are re-checked
/// against the job's destination path (write kind) before anything
/// parses.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_transfer_upload_commit(
    stream: DemuxStream,
    body_text: String,
    job_id: String,
    project_root: Option<std::path::PathBuf>,
    http_access_context: HttpAccessContext,
    peer_connection_identity: Option<PeerConnectionIdentity>,
    bus: EventBus,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let scope = http_transfer_scope(project_root.as_deref());
    if let Err(message) = authorize_http_transfer_access(
        &http_access_context,
        peer_connection_identity.as_ref(),
        crate::peer::access_policy::PeerOperation::FilesystemWrite,
        TransferAccessTarget::Job {
            store: &scope,
            handle: &job_id,
            access: TransferJobAccess::WriteDestination,
        },
        &bus,
    ) {
        write_api_response(
            stream,
            transfer_error_api_response(403, message),
            cors,
            fleet_origin,
        )
        .await;
        return;
    }
    let params = if body_text.trim().is_empty() {
        Ok(serde_json::Map::new())
    } else {
        match serde_json::from_str::<serde_json::Value>(&body_text) {
            Ok(serde_json::Value::Object(map)) => Ok(map),
            Ok(_) => Err("request body must be a JSON object".to_string()),
            Err(e) => Err(format!("invalid JSON: {e}")),
        }
    };
    let response = match params {
        Ok(mut params) => {
            params.insert("id".to_string(), serde_json::Value::String(job_id));
            transfer_upload_commit_api_response(scope, &serde_json::Value::Object(params)).await
        }
        Err(message) => transfer_error_api_response(400, message),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// `DELETE /api/transfers/{id}` (+ the WKWebView POST
/// `/api/transfers/{id}/delete` fallback — both shapes capture the same
/// id and share this handler). Scope-restricted callers are re-checked
/// against the job's user path (write kind).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_transfer_job_delete(
    stream: DemuxStream,
    job_id: String,
    project_root: Option<std::path::PathBuf>,
    http_access_context: HttpAccessContext,
    peer_connection_identity: Option<PeerConnectionIdentity>,
    bus: EventBus,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let scope = http_transfer_scope(project_root.as_deref());
    if let Err(message) = authorize_http_transfer_access(
        &http_access_context,
        peer_connection_identity.as_ref(),
        crate::peer::access_policy::PeerOperation::FilesystemWrite,
        TransferAccessTarget::Job {
            store: &scope,
            handle: &job_id,
            access: TransferJobAccess::WriteJobPath,
        },
        &bus,
    ) {
        write_api_response(
            stream,
            transfer_error_api_response(403, message),
            cors,
            fleet_origin,
        )
        .await;
        return;
    }
    let response =
        transfer_job_delete_api_response(scope, &serde_json::json!({ "id": job_id })).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// `GET /api/transfers/{id}/download` — ranged read: an HTTP `Range`
/// header takes precedence (it is the protocol's range mechanism);
/// otherwise `?offset=&length=`; otherwise the full (capped) extent.
/// Scope-restricted callers are re-checked against the job's source
/// path (read kind).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_transfer_download_read(
    stream: DemuxStream,
    header_text: &str,
    request_line: &str,
    job_id: String,
    project_root: Option<std::path::PathBuf>,
    http_access_context: HttpAccessContext,
    peer_connection_identity: Option<PeerConnectionIdentity>,
    bus: EventBus,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let scope = http_transfer_scope(project_root.as_deref());
    if let Err(message) = authorize_http_transfer_access(
        &http_access_context,
        peer_connection_identity.as_ref(),
        crate::peer::access_policy::PeerOperation::FilesystemRead,
        TransferAccessTarget::Job {
            store: &scope,
            handle: &job_id,
            access: TransferJobAccess::ReadSource,
        },
        &bus,
    ) {
        write_api_response(
            stream,
            transfer_error_api_response(403, message),
            cors,
            fleet_origin,
        )
        .await;
        return;
    }
    let params = serde_json::json!({ "id": job_id });
    let range = if let Some(header) = dashboard_http_header_value(header_text, "range") {
        Ok(ByteRange::HttpHeader(header.to_string()))
    } else {
        let query = serde_json::json!({
            "offset": query_param(request_line, "offset"),
            "length": query_param(request_line, "length"),
        });
        match (
            optional_u64_param(&query, &["offset"]),
            optional_u64_param(&query, &["length"]),
        ) {
            (Ok(offset), Ok(length)) => Ok(ByteRange::OffsetLength {
                offset: offset.unwrap_or(0),
                length,
            }),
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    };
    let response = match range {
        Ok(range) => transfer_download_read_api_response(scope, &params, range).await,
        Err(message) => transfer_error_api_response(400, message),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}
