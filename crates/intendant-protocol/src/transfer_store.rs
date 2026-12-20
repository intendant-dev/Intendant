//! Durable dashboard file-transfer job store.
//!
//! The Files tab needs state that survives page reloads and daemon restarts:
//! download resume tokens, upload destinations, and partially received upload
//! bytes. Job metadata is stored under `<project>/.intendant/transfers/jobs`
//! (daemon-materialized download sources under `.../transfers/artifacts`).
//! Upload partial files are created in the destination directory so the final
//! commit can be a same-directory rename.
//!
//! Every store function takes a [`StoreScope`]: project-rooted daemons use
//! the project-local store above; projectless daemons fall back to the
//! daemon-global store (`~/.intendant/global-store/transfers/...`, identical
//! layout and job format). The fallback store is pruned on daemon startup
//! after [`crate::global_store::GLOBAL_STORE_RETENTION_DAYS`] days of
//! inactivity — see `global_store.rs` for the resolution rule and retention
//! policy.

use crate::global_store::StoreScope;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferKind {
    Download,
    Upload,
}

impl TransferKind {
    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "download" => Some(Self::Download),
            "upload" => Some(Self::Upload),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Queued,
    Running,
    Paused,
    Ready,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferConflictPolicy {
    Fail,
    Rename,
    Overwrite,
}

impl TransferConflictPolicy {
    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "fail" | "error" => Some(Self::Fail),
            "rename" | "keep_both" => Some(Self::Rename),
            "overwrite" | "replace" => Some(Self::Overwrite),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferJob {
    pub id: String,
    pub resume_token: String,
    pub kind: TransferKind,
    pub status: TransferStatus,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub source_path: Option<PathBuf>,
    #[serde(default)]
    pub source_kind: Option<String>,
    #[serde(default)]
    pub source_label: Option<String>,
    #[serde(default)]
    pub artifact: Option<serde_json::Value>,
    #[serde(default)]
    pub managed_source: bool,
    #[serde(default)]
    pub destination_path: Option<PathBuf>,
    #[serde(default)]
    pub final_path: Option<PathBuf>,
    #[serde(default)]
    pub temp_path: Option<PathBuf>,
    #[serde(default)]
    pub original_name: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub total_size: Option<u64>,
    /// Expected content hash for upload jobs (lowercase hex), declared
    /// at create and verified at commit. Absent from serialized jobs
    /// when unset, so pre-sha256 wire shapes are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default)]
    pub completed_bytes: u64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default = "default_conflict_policy")]
    pub conflict_policy: TransferConflictPolicy,
}

fn default_conflict_policy() -> TransferConflictPolicy {
    TransferConflictPolicy::Fail
}

#[derive(Debug, Clone)]
pub struct TransferStoreError {
    pub status: u16,
    pub message: String,
}

impl TransferStoreError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TransferStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TransferStoreError {}

/// Root of the transfer store for a scope: `<project>/.intendant/transfers`
/// or the daemon-global fallback `<global-store>/transfers`. Same layout
/// either way.
pub fn transfer_root(scope: &StoreScope) -> PathBuf {
    scope.store_base().join("transfers")
}

fn jobs_dir(scope: &StoreScope) -> PathBuf {
    transfer_root(scope).join("jobs")
}

fn artifacts_dir(scope: &StoreScope) -> PathBuf {
    transfer_root(scope).join("artifacts")
}

fn is_generated_transfer_key(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(idx, byte)| match idx {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_digit() || matches!(*byte, b'a'..=b'f'),
        })
}

fn job_path(scope: &StoreScope, id: &str) -> Result<PathBuf, TransferStoreError> {
    if !is_generated_transfer_key(id) {
        return Err(TransferStoreError::new(
            500,
            "transfer job id is not a generated UUID",
        ));
    }
    Ok(jobs_dir(scope).join(format!("{id}.json")))
}

fn lookup_job_path(scope: &StoreScope, id_or_token: &str) -> Option<PathBuf> {
    is_generated_transfer_key(id_or_token)
        .then(|| jobs_dir(scope).join(format!("{id_or_token}.json")))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Extension → MIME for served file bytes. Shared with the agenda
/// ref-content reader (`web_gateway::routes_agenda`) — one mapping, not
/// two drifting ones.
pub fn content_type_for_path(path: &Path) -> String {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("css") => "text/css; charset=utf-8",
        Some("csv") => "text/csv; charset=utf-8",
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("json") => "application/json",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("md") | Some("markdown") | Some("txt") | Some("toml") | Some("yaml") | Some("yml") => {
            "text/plain; charset=utf-8"
        }
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        Some("wasm") => "application/wasm",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn cleanup_created_file_after_save_failure(path: &Path, label: &str) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            eprintln!(
                "[transfer-store] failed to remove {label} {} after metadata save failed: {}",
                path.display(),
                err
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Active-job cache
// ---------------------------------------------------------------------------

/// In-memory handle for jobs with a transfer in flight, keyed by the job's
/// on-disk JSON path (unique per scope+id, so hermetic tests in one process
/// never collide). While an upload/download streams, the freshest
/// `TransferJob` lives HERE; the JSON file is a durability checkpoint
/// written on state transitions and every [`PERSIST_INTERVAL_BYTES`] of
/// progress instead of a tempfile+rename per chunk. Readers (`find_job`,
/// `list_jobs`) overlay this cache over the disk copy so progress and
/// offset checks always see the newest state.
struct ActiveJob {
    job: TransferJob,
    /// `completed_bytes` at the last durable persist — drives the
    /// every-N-bytes checkpoint policy.
    persisted_bytes: u64,
    /// An append is copying into the partial right now. Concurrent appends
    /// used to interleave `std::io::copy` calls into the same file; now the
    /// second caller gets a 409 instead of silent corruption.
    appending: bool,
    /// Unix seconds of last touch, for pruning abandoned entries.
    touched_at: u64,
}

/// Persist progress metadata at least once per this many appended bytes.
const PERSIST_INTERVAL_BYTES: u64 = 8 * 1024 * 1024;

/// Drop cache entries idle longer than this; the disk copy (persisted at
/// most `PERSIST_INTERVAL_BYTES` behind) remains the source for resume.
const ACTIVE_JOB_IDLE_SECS: u64 = 15 * 60;

fn active_jobs() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, ActiveJob>> {
    static ACTIVE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, ActiveJob>>,
    > = std::sync::OnceLock::new();
    ACTIVE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn prune_active_jobs_locked(map: &mut std::collections::HashMap<PathBuf, ActiveJob>, now: u64) {
    map.retain(|_, entry| {
        entry.appending || now.saturating_sub(entry.touched_at) < ACTIVE_JOB_IDLE_SECS
    });
}

/// Freshest view of the job at `path`: the active-cache copy when a
/// transfer is open, else `None` (caller falls back to disk).
fn cached_job(path: &Path) -> Option<TransferJob> {
    let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
    let now = now_unix();
    prune_active_jobs_locked(&mut map, now);
    map.get(path).map(|entry| entry.job.clone())
}

/// Remove the cache entry (terminal state or deletion).
fn evict_job(path: &Path) {
    let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(path);
}

/// Track HS4 (the HS3 ruling's N5): is any transfer append copying bytes
/// RIGHT NOW? The drain exit condition holds the daemon open for these —
/// cutting a multi-gigabyte copy at exit would waste the whole spool.
/// Idle entries are resumable disk state (the successor serves resume)
/// and do not hold.
pub fn any_transfer_appending() -> bool {
    let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
    prune_active_jobs_locked(&mut map, now_unix());
    map.values().any(|entry| entry.appending)
}

#[cfg(test)]
fn reset_active_jobs_for_path(path: &Path) {
    evict_job(path);
}

fn save_job(scope: &StoreScope, job: &TransferJob) -> Result<(), TransferStoreError> {
    // Only project stores live inside a checkout; the global store needs
    // no ignore rule (it is daemon state, not project content).
    if let Some(project_root) = scope.project_root() {
        crate::upload_store::ensure_project_uploads_ignored(project_root).map_err(|e| {
            TransferStoreError::new(500, format!("ensure transfer metadata ignored: {e}"))
        })?;
    }
    let bytes = serde_json::to_vec_pretty(job)
        .map_err(|e| TransferStoreError::new(500, format!("serialize transfer job: {e}")))?;
    let path = job_path(scope, &job.id)?;
    crate::file_watcher::atomic_write(&path, &bytes)
        .map_err(|e| TransferStoreError::new(500, format!("write transfer job: {e}")))
}

pub fn list_jobs(scope: &StoreScope) -> Vec<TransferJob> {
    let mut jobs = Vec::new();
    let dir = jobs_dir(scope);
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Ok(content) = fs::read_to_string(path) else {
                continue;
            };
            if let Ok(job) = serde_json::from_str::<TransferJob>(&content) {
                jobs.push(job);
            }
        }
    }
    // Overlay the active-job cache: while a transfer streams, the durable
    // JSON trails the real progress by up to a checkpoint interval.
    {
        let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
        prune_active_jobs_locked(&mut map, now_unix());
        for (path, entry) in map.iter() {
            if path.parent() != Some(dir.as_path()) {
                continue;
            }
            match jobs.iter_mut().find(|job| job.id == entry.job.id) {
                Some(slot) => *slot = entry.job.clone(),
                None => jobs.push(entry.job.clone()),
            }
        }
    }
    jobs.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    jobs
}

pub fn find_job(scope: &StoreScope, id_or_token: &str) -> Option<TransferJob> {
    let needle = id_or_token.trim();
    if needle.is_empty() {
        return None;
    }
    if !is_generated_transfer_key(needle) {
        return None;
    }
    if let Some(direct) = lookup_job_path(scope, needle) {
        // Freshest first: an in-flight transfer's newest state lives in the
        // active-job cache; the JSON checkpoint may trail it.
        if let Some(job) = cached_job(&direct) {
            return Some(job);
        }
        if direct.is_file() {
            if let Ok(content) = fs::read_to_string(direct) {
                if let Ok(job) = serde_json::from_str::<TransferJob>(&content) {
                    return Some(job);
                }
            }
        }
    }
    // Resume-token (or missed-id) fallback: full scan, cache-overlaid.
    list_jobs(scope)
        .into_iter()
        .find(|job| job.id == needle || job.resume_token == needle)
}

fn required_job(scope: &StoreScope, id_or_token: &str) -> Result<TransferJob, TransferStoreError> {
    find_job(scope, id_or_token)
        .ok_or_else(|| TransferStoreError::new(404, "transfer job not found"))
}

pub fn expand_dashboard_fs_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    let path = if trimmed.is_empty() || trimmed == "~" {
        dirs::home_dir().ok_or_else(|| "could not resolve home directory".to_string())?
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        dirs::home_dir()
            .ok_or_else(|| "could not resolve home directory".to_string())?
            .join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    if !path.is_absolute() {
        return Err(format!(
            "path must be absolute or start with ~/ (got {})",
            trimmed
        ));
    }
    Ok(path)
}

pub fn create_download_job(
    scope: &StoreScope,
    raw_path: &str,
) -> Result<TransferJob, TransferStoreError> {
    let path = expand_dashboard_fs_path(raw_path).map_err(|e| TransferStoreError::new(400, e))?;
    create_download_job_from_path(
        scope,
        path,
        None,
        None,
        Some("filesystem".to_string()),
        None,
        None,
    )
}

pub fn create_download_job_from_path(
    scope: &StoreScope,
    path: PathBuf,
    filename: Option<String>,
    mime: Option<String>,
    source_kind: Option<String>,
    source_label: Option<String>,
    artifact: Option<serde_json::Value>,
) -> Result<TransferJob, TransferStoreError> {
    let metadata = fs::metadata(&path)
        .map_err(|e| TransferStoreError::new(404, format!("file not accessible: {e}")))?;
    if !metadata.is_file() {
        return Err(TransferStoreError::new(400, "path is not a regular file"));
    }
    let display_path = fs::canonicalize(&path).unwrap_or(path);
    let now = now_unix();
    let id = uuid::Uuid::new_v4().to_string();
    let fallback_filename = display_path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.is_empty());
    let filename = filename
        .map(|value| crate::upload_store::sanitize_name(&value))
        .filter(|value| !value.is_empty())
        .or(fallback_filename);
    let job = TransferJob {
        id,
        resume_token: uuid::Uuid::new_v4().to_string(),
        kind: TransferKind::Download,
        status: TransferStatus::Queued,
        created_at: now,
        updated_at: now,
        source_path: Some(display_path.clone()),
        source_kind,
        source_label,
        artifact,
        managed_source: false,
        destination_path: None,
        final_path: None,
        temp_path: None,
        original_name: filename.clone(),
        filename,
        mime: Some(mime.unwrap_or_else(|| content_type_for_path(&display_path))),
        total_size: Some(metadata.len()),
        sha256: None,
        completed_bytes: 0,
        error: None,
        conflict_policy: TransferConflictPolicy::Fail,
    };
    if let Err(err) = save_job(scope, &job) {
        if let Some(temp_path) = &job.temp_path {
            if let Err(cleanup_err) = fs::remove_file(temp_path) {
                eprintln!(
                    "[transfer-store] failed to remove upload partial {} after metadata save failed: {}",
                    temp_path.display(),
                    cleanup_err
                );
            }
        }
        return Err(err);
    }
    Ok(job)
}

pub fn create_download_job_from_bytes(
    scope: &StoreScope,
    bytes: Vec<u8>,
    filename: &str,
    mime: &str,
    source_kind: impl Into<String>,
    source_label: Option<String>,
    artifact: Option<serde_json::Value>,
) -> Result<TransferJob, TransferStoreError> {
    if let Some(project_root) = scope.project_root() {
        crate::upload_store::ensure_project_uploads_ignored(project_root).map_err(|e| {
            TransferStoreError::new(500, format!("ensure transfer metadata ignored: {e}"))
        })?;
    }
    let id = uuid::Uuid::new_v4().to_string();
    let safe_name = crate::upload_store::sanitize_name(filename);
    let artifact_path = artifacts_dir(scope).join(format!("{id}-{safe_name}"));
    crate::file_watcher::atomic_write(&artifact_path, &bytes)
        .map_err(|e| TransferStoreError::new(500, format!("write transfer artifact: {e}")))?;
    let now = now_unix();
    let mime = if mime.trim().is_empty() {
        "application/octet-stream".to_string()
    } else {
        mime.trim().to_string()
    };
    let job = TransferJob {
        id,
        resume_token: uuid::Uuid::new_v4().to_string(),
        kind: TransferKind::Download,
        status: TransferStatus::Queued,
        created_at: now,
        updated_at: now,
        source_path: Some(artifact_path.clone()),
        source_kind: Some(source_kind.into()),
        source_label,
        artifact,
        managed_source: true,
        destination_path: None,
        final_path: None,
        temp_path: None,
        original_name: Some(safe_name.clone()),
        filename: Some(safe_name),
        mime: Some(mime),
        total_size: Some(bytes.len() as u64),
        sha256: None,
        completed_bytes: 0,
        error: None,
        conflict_policy: TransferConflictPolicy::Fail,
    };
    if let Err(err) = save_job(scope, &job) {
        cleanup_created_file_after_save_failure(&artifact_path, "transfer artifact");
        return Err(err);
    }
    Ok(job)
}

fn choose_unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "upload".to_string());
    let ext = path
        .extension()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.is_empty());
    for n in 1..10_000 {
        let filename = match &ext {
            Some(ext) => format!("{stem} ({n}).{ext}"),
            None => format!("{stem} ({n})"),
        };
        let candidate = parent.join(filename);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem} ({})", uuid::Uuid::new_v4()))
}

fn resolve_upload_destination(
    raw_destination: &str,
    original_name: &str,
    policy: TransferConflictPolicy,
) -> Result<(PathBuf, PathBuf), TransferStoreError> {
    let requested =
        expand_dashboard_fs_path(raw_destination).map_err(|e| TransferStoreError::new(400, e))?;
    let safe_name = crate::upload_store::sanitize_name(original_name);
    let target = if requested.is_dir() {
        requested.join(safe_name)
    } else {
        requested
    };
    if target.is_dir() {
        return Err(TransferStoreError::new(
            409,
            "destination already exists and is a directory",
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| TransferStoreError::new(400, "destination has no parent directory"))?;
    let parent = fs::canonicalize(parent).map_err(|e| {
        TransferStoreError::new(404, format!("destination parent not accessible: {e}"))
    })?;
    if !parent.is_dir() {
        return Err(TransferStoreError::new(
            400,
            "destination parent is not a directory",
        ));
    }
    let requested_name = target
        .file_name()
        .ok_or_else(|| TransferStoreError::new(400, "destination filename is missing"))?;
    let mut final_path = parent.join(requested_name);
    if final_path.exists() {
        match policy {
            TransferConflictPolicy::Fail => {
                return Err(TransferStoreError::new(409, "destination already exists"));
            }
            TransferConflictPolicy::Rename => {
                final_path = choose_unique_path(&final_path);
            }
            TransferConflictPolicy::Overwrite => {
                if final_path.is_dir() {
                    return Err(TransferStoreError::new(
                        409,
                        "destination already exists and is a directory",
                    ));
                }
                if cfg!(windows) {
                    return Err(TransferStoreError::new(
                        409,
                        "atomic overwrite is not supported on this platform; choose rename or remove the destination first",
                    ));
                }
            }
        }
    }
    Ok((final_path, parent))
}

/// Normalize a declared upload checksum: lowercase hex, 64 chars.
fn normalize_expected_sha256(raw: Option<String>) -> Result<Option<String>, TransferStoreError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Ok(None);
    }
    if normalized.len() != 64 || !normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(TransferStoreError::new(
            400,
            "sha256 must be 64 hex characters",
        ));
    }
    Ok(Some(normalized))
}

/// Streaming content hash of a file (lowercase hex) — commit-time
/// verification must not buffer a multi-gigabyte partial in memory.
fn sha256_file_hex(path: &Path) -> Result<String, std::io::Error> {
    use sha2::{Digest as _, Sha256};
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(crate::file_watcher::hex_encode(&digest))
}

#[allow(clippy::too_many_arguments)]
pub fn create_upload_job(
    scope: &StoreScope,
    raw_destination: &str,
    original_name: &str,
    mime: &str,
    total_size: Option<u64>,
    sha256: Option<String>,
    conflict_policy: TransferConflictPolicy,
) -> Result<TransferJob, TransferStoreError> {
    let sha256 = normalize_expected_sha256(sha256)?;
    let (final_path, parent) =
        resolve_upload_destination(raw_destination, original_name, conflict_policy)?;
    let id = uuid::Uuid::new_v4().to_string();
    let temp_path = parent.join(format!(".intendant-upload-{id}.part"));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|e| TransferStoreError::new(500, format!("create upload partial: {e}")))?;
    let now = now_unix();
    let filename = final_path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::upload_store::sanitize_name(original_name));
    let job = TransferJob {
        id,
        resume_token: uuid::Uuid::new_v4().to_string(),
        kind: TransferKind::Upload,
        status: TransferStatus::Queued,
        created_at: now,
        updated_at: now,
        source_path: None,
        source_kind: None,
        source_label: None,
        artifact: None,
        managed_source: false,
        destination_path: Some(final_path.clone()),
        final_path: None,
        temp_path: Some(temp_path.clone()),
        original_name: Some(original_name.to_string()),
        filename: Some(filename),
        mime: Some(if mime.trim().is_empty() {
            "application/octet-stream".to_string()
        } else {
            mime.trim().to_string()
        }),
        total_size,
        sha256,
        completed_bytes: 0,
        error: None,
        conflict_policy,
    };
    if let Err(err) = save_job(scope, &job) {
        cleanup_created_file_after_save_failure(&temp_path, "upload partial");
        return Err(err);
    }
    Ok(job)
}

/// Releases an upload's in-flight append claim on scope exit, so every
/// early-return error path frees the slot for the next chunk.
struct AppendSlot {
    path: PathBuf,
}

impl Drop for AppendSlot {
    fn drop(&mut self) {
        let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.path) {
            entry.appending = false;
            entry.touched_at = now_unix();
        }
    }
}

pub fn append_upload_tempfile(
    scope: &StoreScope,
    id_or_token: &str,
    offset: u64,
    mut chunk: tempfile::NamedTempFile,
    chunk_len: u64,
) -> Result<TransferJob, TransferStoreError> {
    let located = required_job(scope, id_or_token)?;
    if located.kind != TransferKind::Upload {
        return Err(TransferStoreError::new(
            400,
            "transfer job is not an upload",
        ));
    }
    let job_file = job_path(scope, &located.id)?;

    // Claim the append slot and take the freshest job snapshot under the
    // cache lock. Two chunks copying into the same partial concurrently
    // used to interleave silently; the second caller now gets a 409 and
    // retries against the advanced offset.
    let (mut job, freshly_admitted) = {
        let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
        let now = now_unix();
        prune_active_jobs_locked(&mut map, now);
        let freshly_admitted = !map.contains_key(&job_file);
        let entry = map.entry(job_file.clone()).or_insert_with(|| ActiveJob {
            job: located.clone(),
            persisted_bytes: located.completed_bytes,
            appending: false,
            touched_at: now,
        });
        if entry.appending {
            return Err(TransferStoreError::new(
                409,
                "another chunk is being appended to this upload",
            ));
        }
        entry.appending = true;
        entry.touched_at = now;
        (entry.job.clone(), freshly_admitted)
    };
    let _slot = AppendSlot {
        path: job_file.clone(),
    };

    if matches!(
        job.status,
        TransferStatus::Completed | TransferStatus::Cancelled | TransferStatus::Failed
    ) {
        return Err(TransferStoreError::new(
            409,
            "upload job is not writable in its current state",
        ));
    }
    let temp_path = job
        .temp_path
        .clone()
        .ok_or_else(|| TransferStoreError::new(500, "upload job has no partial path"))?;

    // Crash reconciliation, once per cache admission: metadata checkpoints
    // trail the partial by up to PERSIST_INTERVAL_BYTES, so after a daemon
    // restart the two can disagree in either direction.
    // - partial LONGER than the checkpoint: the tail was appended but never
    //   acknowledged durably — truncate back to the checkpoint so the
    //   resume offset protocol stays exact (at most one interval re-sent).
    // - partial SHORTER than the checkpoint: the checkpoint outlived data
    //   the filesystem dropped — roll the job back to the partial's length
    //   and persist that immediately.
    let on_disk = fs::metadata(&temp_path).map(|m| m.len()).unwrap_or(0);
    if on_disk != job.completed_bytes {
        if !freshly_admitted {
            // Live entry disagreeing with its own partial: a foreign writer
            // touched the file — refuse, as before.
            return Err(TransferStoreError::new(
                409,
                "upload partial size does not match job metadata",
            ));
        }
        if on_disk > job.completed_bytes {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&temp_path)
                .map_err(|e| TransferStoreError::new(500, format!("open upload partial: {e}")))?;
            file.set_len(job.completed_bytes).map_err(|e| {
                TransferStoreError::new(500, format!("truncate upload partial: {e}"))
            })?;
        } else {
            job.completed_bytes = on_disk;
            job.status = TransferStatus::Running;
            job.updated_at = now_unix();
            save_job(scope, &job)?;
        }
        // Publish the reconciled state (slot stays claimed — update the
        // entry in place rather than reinserting it).
        {
            let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(&job_file) {
                entry.job = job.clone();
                entry.persisted_bytes = job.completed_bytes;
                entry.touched_at = now_unix();
            }
        }
    }

    if let Some(total) = job.total_size {
        if offset.saturating_add(chunk_len) > total {
            return Err(TransferStoreError::new(
                413,
                "upload chunk exceeds declared total size",
            ));
        }
    }
    if offset < job.completed_bytes {
        if offset.saturating_add(chunk_len) <= job.completed_bytes {
            return Ok(job);
        }
        return Err(TransferStoreError::new(
            409,
            "upload chunk overlaps already persisted bytes",
        ));
    }
    if offset != job.completed_bytes {
        return Err(TransferStoreError::new(
            409,
            "upload chunk offset does not match persisted size",
        ));
    }

    let mut output = fs::OpenOptions::new()
        .append(true)
        .open(&temp_path)
        .map_err(|e| TransferStoreError::new(500, format!("open upload partial: {e}")))?;
    chunk
        .as_file_mut()
        .seek(std::io::SeekFrom::Start(0))
        .map_err(|e| TransferStoreError::new(500, format!("seek upload chunk: {e}")))?;
    // On any incomplete append (I/O error or a chunk that didn't match its
    // declared length), roll the partial back to the acknowledged offset
    // BEFORE returning. Leaving the extra bytes in place wedged the job:
    // the partial disagreed with `completed_bytes`, so every later append
    // 409'd as a "foreign writer" until the active-job entry idled out
    // (15 minutes). Truncating restores the exact resume-offset contract
    // on the very next chunk. A failed truncate leaves the historical
    // wedge (crash reconciliation still recovers it on re-admission).
    // The truncate must NOT go through the append handle: on Windows,
    // `.append(true)` opens with FILE_APPEND_DATA but without
    // FILE_WRITE_DATA, and SetEndOfFile then fails ACCESS_DENIED — the
    // rollback silently never happened there (proven on the fleet rig,
    // on main and branch alike). Reopen the partial with plain write
    // access for the shrink.
    let rollback = |_output: &fs::File| {
        let result = fs::OpenOptions::new()
            .write(true)
            .open(&temp_path)
            .and_then(|file| file.set_len(job.completed_bytes));
        if let Err(e) = result {
            eprintln!(
                "[transfer-store] failed to roll back upload partial {} to {} bytes: {e}",
                temp_path.display(),
                job.completed_bytes
            );
        }
    };
    let copied = match std::io::copy(chunk.as_file_mut(), &mut output) {
        Ok(copied) => copied,
        Err(e) => {
            rollback(&output);
            return Err(TransferStoreError::new(
                500,
                format!("append upload chunk: {e}"),
            ));
        }
    };
    if copied != chunk_len {
        rollback(&output);
        return Err(TransferStoreError::new(
            400,
            "upload chunk length did not match declared size",
        ));
    }
    output
        .flush()
        .map_err(|e| TransferStoreError::new(500, format!("flush upload partial: {e}")))?;

    let previous_status = job.status;
    job.completed_bytes = job.completed_bytes.saturating_add(copied);
    job.updated_at = now_unix();
    job.status = match job.total_size {
        Some(total) if job.completed_bytes >= total => TransferStatus::Ready,
        _ => TransferStatus::Running,
    };

    // Durable-checkpoint policy: the JSON rewrite (tempfile+rename) no
    // longer runs per chunk — persist on state transitions, every
    // PERSIST_INTERVAL_BYTES of progress, and when the upload becomes
    // Ready; the in-memory handle carries the exact state in between and
    // the admission reconciliation above covers a crash inside the gap.
    let should_persist = {
        let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
        let now = now_unix();
        let entry = map.entry(job_file.clone()).or_insert_with(|| ActiveJob {
            job: job.clone(),
            persisted_bytes: 0,
            appending: true,
            touched_at: now,
        });
        entry.job = job.clone();
        entry.touched_at = now;
        let should_persist = job.status != previous_status
            || job.status == TransferStatus::Ready
            || job.completed_bytes.saturating_sub(entry.persisted_bytes) >= PERSIST_INTERVAL_BYTES;
        if should_persist {
            entry.persisted_bytes = job.completed_bytes;
        }
        should_persist
    };
    if should_persist {
        save_job(scope, &job)?;
    }
    Ok(job)
}

pub fn commit_upload_job(
    scope: &StoreScope,
    id_or_token: &str,
) -> Result<TransferJob, TransferStoreError> {
    let mut job = required_job(scope, id_or_token)?;
    if job.kind != TransferKind::Upload {
        return Err(TransferStoreError::new(
            400,
            "transfer job is not an upload",
        ));
    }
    // Refuse to rename the partial out from under an in-flight append.
    {
        let job_file = job_path(scope, &job.id)?;
        let map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&job_file).is_some_and(|entry| entry.appending) {
            return Err(TransferStoreError::new(
                409,
                "upload has a chunk append in flight",
            ));
        }
    }
    let temp_path = job
        .temp_path
        .clone()
        .ok_or_else(|| TransferStoreError::new(500, "upload job has no partial path"))?;
    let mut destination = job
        .destination_path
        .clone()
        .ok_or_else(|| TransferStoreError::new(500, "upload job has no destination path"))?;
    let size = fs::metadata(&temp_path)
        .map_err(|e| TransferStoreError::new(404, format!("upload partial missing: {e}")))?
        .len();
    if let Some(total) = job.total_size {
        if size != total || job.completed_bytes != total {
            return Err(TransferStoreError::new(
                409,
                "upload is not complete enough to commit",
            ));
        }
    }
    // Verify the declared checksum before the partial is placed — a
    // mismatch leaves the job resumable-from-scratch (delete + retry)
    // rather than a corrupt file at the destination.
    if let Some(expected) = &job.sha256 {
        let actual = sha256_file_hex(&temp_path)
            .map_err(|e| TransferStoreError::new(500, format!("hash upload partial: {e}")))?;
        if &actual != expected {
            return Err(TransferStoreError::new(409, "upload sha256 mismatch"));
        }
    }
    if destination.exists() {
        match job.conflict_policy {
            TransferConflictPolicy::Fail => {
                return Err(TransferStoreError::new(409, "destination already exists"));
            }
            TransferConflictPolicy::Rename => {
                destination = choose_unique_path(&destination);
            }
            TransferConflictPolicy::Overwrite => {
                if destination.is_dir() {
                    return Err(TransferStoreError::new(
                        409,
                        "destination already exists and is a directory",
                    ));
                }
                if cfg!(windows) {
                    return Err(TransferStoreError::new(
                        409,
                        "atomic overwrite is not supported on this platform; choose rename or remove the destination first",
                    ));
                }
            }
        }
    }
    fs::rename(&temp_path, &destination)
        .map_err(|e| TransferStoreError::new(500, format!("commit upload: {e}")))?;
    job.destination_path = Some(destination.clone());
    job.final_path = Some(destination);
    job.temp_path = None;
    job.completed_bytes = size;
    job.total_size = Some(size);
    job.status = TransferStatus::Completed;
    job.updated_at = now_unix();
    job.error = None;
    save_job(scope, &job)?;
    // Terminal state: final persist above is authoritative — drop the
    // in-memory handle.
    if let Ok(job_file) = job_path(scope, &job.id) {
        evict_job(&job_file);
    }
    Ok(job)
}

/// Resolve a download job's source: the job, its source path, and the
/// on-disk size — the shared preamble of [`read_download_range`] and the
/// HTTP lane's `Range`-header normalization (which must know the total
/// before an end-inclusive header can become an offset/length read).
pub fn download_source(
    scope: &StoreScope,
    id_or_token: &str,
) -> Result<(TransferJob, PathBuf, u64), TransferStoreError> {
    let job = required_job(scope, id_or_token)?;
    if job.kind != TransferKind::Download {
        return Err(TransferStoreError::new(
            400,
            "transfer job is not a download",
        ));
    }
    let path = job
        .source_path
        .clone()
        .ok_or_else(|| TransferStoreError::new(500, "download job has no source path"))?;
    let metadata = fs::metadata(&path)
        .map_err(|e| TransferStoreError::new(404, format!("file not accessible: {e}")))?;
    if !metadata.is_file() {
        return Err(TransferStoreError::new(400, "path is not a regular file"));
    }
    let total_size = metadata.len();
    Ok((job, path, total_size))
}

pub fn read_download_range(
    scope: &StoreScope,
    id_or_token: &str,
    offset: u64,
    length: Option<u64>,
    max_bytes: u64,
) -> Result<(TransferJob, Vec<u8>, u64), TransferStoreError> {
    let (mut job, path, total_size) = download_source(scope, id_or_token)?;
    if offset > total_size {
        return Err(TransferStoreError::new(416, "range start beyond file size"));
    }
    let available = total_size.saturating_sub(offset);
    let requested = length.unwrap_or(available).min(available);
    if requested > max_bytes {
        return Err(TransferStoreError::new(
            413,
            format!("range too large: {requested} bytes (cap is {max_bytes})"),
        ));
    }
    let transfer_len = usize::try_from(requested)
        .map_err(|_| TransferStoreError::new(413, "range too large for this platform"))?;
    let mut file = fs::File::open(&path)
        .map_err(|e| TransferStoreError::new(500, format!("open file: {e}")))?;
    file.seek(std::io::SeekFrom::Start(offset))
        .map_err(|e| TransferStoreError::new(500, format!("seek file: {e}")))?;
    let mut bytes = vec![0u8; transfer_len];
    file.read_exact(&mut bytes)
        .map_err(|e| TransferStoreError::new(500, format!("read file: {e}")))?;
    let end = offset.saturating_add(requested);
    let previous_status = job.status;
    let previous_completed = job.completed_bytes;
    job.total_size = Some(total_size);
    job.completed_bytes = job.completed_bytes.max(end);
    job.status = if end >= total_size {
        TransferStatus::Completed
    } else {
        TransferStatus::Running
    };
    job.updated_at = now_unix();
    // Same checkpoint policy as uploads: the progress watermark is a UI
    // hint, so persist on state transitions and every
    // PERSIST_INTERVAL_BYTES instead of a JSON rewrite per range read;
    // the active-job cache serves the exact watermark in between.
    let job_file = job_path(scope, &job.id)?;
    let should_persist = {
        let mut map = active_jobs().lock().unwrap_or_else(|e| e.into_inner());
        let now = now_unix();
        prune_active_jobs_locked(&mut map, now);
        let entry = map.entry(job_file.clone()).or_insert_with(|| ActiveJob {
            job: job.clone(),
            persisted_bytes: previous_completed,
            appending: false,
            touched_at: now,
        });
        entry.job = job.clone();
        entry.touched_at = now;
        let should_persist = job.status != previous_status
            || job.completed_bytes.saturating_sub(entry.persisted_bytes) >= PERSIST_INTERVAL_BYTES;
        if should_persist {
            entry.persisted_bytes = job.completed_bytes;
        }
        should_persist
    };
    if should_persist {
        save_job(scope, &job)?;
    }
    if job.status == TransferStatus::Completed {
        evict_job(&job_file);
    }
    Ok((job, bytes, end))
}

pub fn delete_job(scope: &StoreScope, id_or_token: &str) -> Result<bool, TransferStoreError> {
    let Some(mut job) = find_job(scope, id_or_token) else {
        return Ok(false);
    };
    // Drop the in-memory handle first so nothing can resurrect the job
    // from cache (or checkpoint it back to disk) after the file removal.
    if let Ok(job_file) = job_path(scope, &job.id) {
        evict_job(&job_file);
    }
    if let Some(temp_path) = job.temp_path.take() {
        let _ = fs::remove_file(temp_path);
    }
    if job.managed_source {
        if let Some(source_path) = job.source_path.take() {
            let _ = fs::remove_file(source_path);
        }
    }
    job.status = TransferStatus::Cancelled;
    job.updated_at = now_unix();
    let _ = save_job(scope, &job);
    let path = job_path(scope, &job.id)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(TransferStoreError::new(
            500,
            format!("delete transfer job: {e}"),
        )),
    }
}
