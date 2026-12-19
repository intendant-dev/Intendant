//! The sessions surface of the gateway: session list/detail/delete
//! endpoints and the /api/session sub-router, agent-output serving,
//! context-rewind history endpoints, managed-context anchors/records/
//! fission views, workspace change tracking and diffs, worktree
//! inventory responses, session report zips, and display listing.

use super::*;

/// Serializes tests that drive the session search's single-flight guard
/// (`SESSION_SEARCH_IN_FLIGHT` is process-global): the golden transcripts
/// here and the tunnel/HTTP parity fixtures in `dashboard_control` lock it
/// so a concurrent test never observes a spurious busy response.
#[cfg(test)]
pub(crate) static SESSIONS_SEARCH_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Most-recent session dirs the missing-id fallback sweep will read. Output
/// ids reference recent activity (the primary — active — log dir is always
/// searched in full first); the sweep exists for cross-session references
/// and dir races, not for archaeology, and unbounded it read+parsed every
/// session.jsonl in a store that grows forever (~3.2k dirs observed).
const AGENT_OUTPUT_SWEEP_MAX_DIRS: usize = 64;

/// How long a store-sweep miss is remembered per (logs root, output id).
/// A memoized miss is ALSO discarded the moment any session under the root
/// appends agent output (the append generation below), so the TTL is a
/// backstop for writes the generation cannot see (e.g. a session dir moved
/// into the root), not the primary invalidation.
const AGENT_OUTPUT_NEGATIVE_MEMO_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const AGENT_OUTPUT_NEGATIVE_MEMO_CAP: usize = 1024;

/// Requests carry at most this many output ids (after dedup); beyond it the
/// request is refused with a 400. The dashboard fetches a handful per
/// output group, and `agent_output_json_body_accepts_large_id_lists` pins a
/// deliberate 2026-05 decision that several-hundred-id lists stay accepted
/// — so the cap sits above that contract, aligned with the negative-memo
/// cap. It is a hard ceiling against degenerate requests; the memo-flood
/// vector specifically is closed at insertion regardless of id count.
const AGENT_OUTPUT_MAX_IDS_PER_REQUEST: usize = 1024;

/// A remembered sweep miss: valid until `expires_at`, and only while the
/// logs root's agent-output append generation still equals `generation`.
struct AgentOutputNegativeEntry {
    expires_at: std::time::Instant,
    generation: u64,
}

static AGENT_OUTPUT_NEGATIVE_MEMO: std::sync::Mutex<
    Option<HashMap<(PathBuf, String), AgentOutputNegativeEntry>>,
> = std::sync::Mutex::new(None);

/// Serializes tests that assert on the process-global negative memo (the
/// cap test deliberately fills it; unserialized, that starves concurrent
/// tests' inserts). Same idiom as `SESSIONS_SEARCH_TEST_LOCK`.
#[cfg(test)]
pub(crate) static AGENT_OUTPUT_MEMO_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Test-only: drop every memo entry so capacity-sensitive assertions start
/// from a known state.
#[cfg(test)]
fn agent_output_negative_memo_reset() {
    *AGENT_OUTPUT_NEGATIVE_MEMO
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// `generation` is the root's current append generation
/// (`session_log::agent_output_generation`): an entry recorded under an
/// older generation is stale — output was appended somewhere under the
/// root since the sweep that missed — and must not veto a re-sweep.
/// Keys are canonicalized like the generation map's, so a miss memoized
/// under one spelling of a root is found (and invalidated) under another.
fn agent_output_negative_memo_fresh(logs_dir: &Path, id: &str, generation: u64) -> bool {
    let root = crate::session_log::canonical_logs_root(logs_dir);
    let memo = AGENT_OUTPUT_NEGATIVE_MEMO
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    memo.as_ref()
        .and_then(|memo| memo.get(&(root, id.to_string())))
        .is_some_and(|entry| {
            entry.generation == generation && entry.expires_at > std::time::Instant::now()
        })
}

/// Record sweep misses under the generation observed BEFORE the sweep ran:
/// an append racing the sweep bumps the generation and the entry is born
/// stale, which fails toward re-sweeping. The cap is enforced at insertion
/// — expired entries are pruned when full, then remaining inserts are
/// SKIPPED (skipping only costs a future re-sweep); the map is never
/// cleared wholesale, so a flood of scripted ids cannot evict everyone
/// else's entries.
fn agent_output_negative_memo_insert(logs_dir: &Path, ids: &[String], generation: u64) {
    if ids.is_empty() {
        return;
    }
    let root = crate::session_log::canonical_logs_root(logs_dir);
    let mut memo = AGENT_OUTPUT_NEGATIVE_MEMO
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let memo = memo.get_or_insert_with(HashMap::new);
    let now = std::time::Instant::now();
    if memo.len() + ids.len() > AGENT_OUTPUT_NEGATIVE_MEMO_CAP {
        memo.retain(|_, entry| entry.expires_at > now);
    }
    for id in ids {
        let key = (root.clone(), id.clone());
        if memo.len() >= AGENT_OUTPUT_NEGATIVE_MEMO_CAP && !memo.contains_key(&key) {
            continue;
        }
        memo.insert(
            key,
            AgentOutputNegativeEntry {
                expires_at: now + AGENT_OUTPUT_NEGATIVE_MEMO_TTL,
                generation,
            },
        );
    }
}

pub(crate) fn agent_output_chunks_with_fallback(
    primary_log_dir: &Path,
    ids: &[String],
    fallback_logs_dir: Option<&Path>,
) -> Vec<crate::session_log::AgentOutputChunk> {
    let mut found: HashMap<String, crate::session_log::AgentOutputChunk> = HashMap::new();

    for chunk in crate::session_log::agent_output_chunks_by_id(primary_log_dir, ids) {
        found.entry(chunk.output_id.clone()).or_insert(chunk);
    }

    if found.len() < ids.len() {
        if let Some(logs_dir) = fallback_logs_dir {
            // Ids a recent sweep of this store already failed to resolve are
            // not re-swept — dashboard retries otherwise re-read the store
            // per poll for as long as a stale id stays on screen. Read the
            // append generation ONCE, before sweeping: misses are memoized
            // under it, so an append racing this sweep leaves the memo
            // already stale.
            let generation = crate::session_log::agent_output_generation(logs_dir);
            let sweep_ids: Vec<String> = ids
                .iter()
                .filter(|id| !found.contains_key(id.as_str()))
                .filter(|id| !agent_output_negative_memo_fresh(logs_dir, id, generation))
                .cloned()
                .collect();
            if !sweep_ids.is_empty() {
                let mut dirs = Vec::new();
                if let Ok(entries) = std::fs::read_dir(logs_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir()
                            && path.join("session.jsonl").is_file()
                            && !same_path(&path, primary_log_dir)
                        {
                            dirs.push(path);
                        }
                    }
                }
                // Deterministic order: newest session.jsonl first, path as
                // the tie-breaker so equal-mtime dirs cannot flap in and out
                // of the bounded window between sweeps. Ids living only in
                // the 65th+ most-recent dirs are out of sweep scope by
                // design (the audit's bound; a per-id → session index is
                // the recorded follow-up if archaeology ever matters).
                dirs.sort_by_cached_key(|dir| {
                    (std::cmp::Reverse(session_log_mtime(dir)), dir.clone())
                });
                dirs.truncate(AGENT_OUTPUT_SWEEP_MAX_DIRS);

                for dir in dirs {
                    let missing: Vec<String> = sweep_ids
                        .iter()
                        .filter(|id| !found.contains_key(id.as_str()))
                        .cloned()
                        .collect();
                    if missing.is_empty() {
                        break;
                    }
                    for chunk in crate::session_log::agent_output_chunks_by_id(&dir, &missing) {
                        found.entry(chunk.output_id.clone()).or_insert(chunk);
                    }
                }
                let still_missing: Vec<String> = sweep_ids
                    .into_iter()
                    .filter(|id| !found.contains_key(id.as_str()))
                    .collect();
                agent_output_negative_memo_insert(logs_dir, &still_missing, generation);
            }
        }
    }

    ids.iter().filter_map(|id| found.remove(id)).collect()
}

pub(crate) fn is_valid_agent_output_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
}

/// The canonical json envelope the session surfaces answer with
/// (`Cache-Control` + `Connection` tail). These responses historically
/// baked `Access-Control-Allow-Origin: *` in as well — the pre-allowlist
/// fleet-Stats lane; that header is gone. Cross-origin readability is
/// decided per route by the declared CORS posture at render time
/// (`apply_cors_posture`), never baked into a response.
pub(crate) fn session_json_response(status: u16, body: String) -> ApiResponse {
    ApiResponse::json(status, JsonBody::PreSerialized(body))
}

/// `{"error": message}` under the session json tail.
pub(crate) fn session_json_error(status: u16, message: &str) -> ApiResponse {
    session_json_response(status, serde_json::json!({ "error": message }).to_string())
}

pub(crate) fn current_agent_output_response_for_ids(
    home: &Path,
    ids: Vec<String>,
    log_dir: &Path,
) -> ApiResponse {
    if ids.is_empty() {
        return session_json_error(400, "missing output ids");
    }

    let fallback_logs_dir = Some(crate::platform::intendant_home_in(home).join("logs"));
    let chunks = agent_output_chunks_with_fallback(log_dir, &ids, fallback_logs_dir.as_deref());
    let found: HashSet<&str> = chunks
        .iter()
        .map(|chunk| chunk.output_id.as_str())
        .collect();
    let missing: Vec<&str> = ids
        .iter()
        .map(String::as_str)
        .filter(|id| !found.contains(id))
        .collect();
    let body = serde_json::json!({
        "outputs": chunks,
        "missing": missing,
    })
    .to_string();
    session_json_response(200, body)
}

pub(crate) fn agent_output_ids_from_json_body(body: &str) -> Result<Vec<String>, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid JSON body: {e}"))?;
    let Some(ids) = parsed.get("ids").and_then(|ids| ids.as_array()) else {
        return Err("missing output ids".to_string());
    };
    // Dedupe (first occurrence wins, order preserved) — repeated ids would
    // otherwise multiply lookup and memo work for free — then cap: one
    // request must not be able to monopolize the lookup path or flood the
    // negative memo.
    let mut seen: HashSet<&str> = HashSet::new();
    let ids: Vec<String> = ids
        .iter()
        .filter_map(|id| id.as_str())
        .map(str::trim)
        .filter(|id| is_valid_agent_output_id(id))
        .filter(|id| seen.insert(id))
        .map(ToString::to_string)
        .collect();
    if ids.is_empty() {
        return Err("missing output ids".to_string());
    }
    if ids.len() > AGENT_OUTPUT_MAX_IDS_PER_REQUEST {
        return Err(format!(
            "too many output ids in one request: {} (max {AGENT_OUTPUT_MAX_IDS_PER_REQUEST}); split the fetch",
            ids.len()
        ));
    }
    Ok(ids)
}

/// Transport-neutral core of `POST /api/session/current/agent-output`
/// (tunnel twin `api_session_current_agent_output`): output-id decode
/// from the JSON body, then the persisted-chunk fetch against the active
/// session log dir. The no-active-log 404 stays with each lane's log
/// resolution step; `home` scopes the cross-session fallback sweep (the
/// transport edge resolves the real home, tests inject a temp one).
pub(crate) fn current_agent_output_api_response(
    home: &Path,
    body: &str,
    log_dir: &Path,
) -> ApiResponse {
    match agent_output_ids_from_json_body(body) {
        Ok(ids) => current_agent_output_response_for_ids(home, ids, log_dir),
        Err(e) => session_json_error(400, &e),
    }
}

pub(crate) fn external_agent_output_response_for_ids(
    home: &Path,
    source: &str,
    session_id: &str,
    ids: Vec<String>,
) -> ApiResponse {
    let Some(entries) = external_session_entries_from_home(home, source, session_id) else {
        return session_json_error(404, "session not found");
    };
    let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut found: HashMap<String, serde_json::Value> = HashMap::new();
    for entry in entries {
        let output_id = entry
            .get("output_id")
            .or_else(|| entry.get("outputId"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if output_id.is_empty() || !wanted.contains(output_id) {
            continue;
        }
        if entry.get("event").and_then(|v| v.as_str()) != Some("agent_output")
            && entry.get("kind").and_then(|v| v.as_str()) != Some("agent_output")
        {
            continue;
        }
        found.entry(output_id.to_string()).or_insert_with(|| {
            serde_json::json!({
                "output_id": output_id,
                "session_id": session_id,
                "source": source,
                "stdout": entry.get("stdout").and_then(|v| v.as_str()).unwrap_or(""),
                "stderr": entry.get("stderr").and_then(|v| v.as_str()).unwrap_or(""),
            })
        });
    }
    let outputs: Vec<_> = ids.iter().filter_map(|id| found.remove(id)).collect();
    let output_ids: HashSet<&str> = outputs
        .iter()
        .filter_map(|output| output.get("output_id").and_then(|v| v.as_str()))
        .collect();
    let missing: Vec<&str> = ids
        .iter()
        .map(String::as_str)
        .filter(|id| !output_ids.contains(id))
        .collect();
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(
            serde_json::json!({
                "outputs": outputs,
                "missing": missing,
            })
            .to_string(),
        ),
    )
}

pub(crate) fn session_agent_output_response_for_ids(
    home: &Path,
    session_id: &str,
    source: &str,
    ids: Vec<String>,
) -> ApiResponse {
    let source = crate::session_names::normalize_source(source);
    if source == "intendant" {
        let Some(session_dir) = resolve_bare_session_dir_from_home(home, session_id) else {
            return session_json_error(404, "session not found");
        };
        return current_agent_output_response_for_ids(home, ids, &session_dir);
    }
    external_agent_output_response_for_ids(home, &source, session_id, ids)
}

/// Transport-neutral core of the by-id agent-output read
/// (`POST /api/session/{id}/agent-output`, a POST-shaped read; tunnel twin
/// `api_session_agent_output`): bare-id policy, output-id decode from the
/// JSON body, then the persisted-chunk fetch. The transport edge resolves
/// `home`; tests inject a temp one.
pub(crate) fn session_agent_output_api_response(
    home: &Path,
    body: &str,
    session_id: &str,
    source: &str,
) -> ApiResponse {
    let session_id = session_id.trim();
    if !session_lookup_id_is_safe(session_id) {
        return session_json_error(400, "invalid session id");
    }
    match agent_output_ids_from_json_body(body) {
        Ok(ids) => session_agent_output_response_for_ids(home, session_id, source, ids),
        Err(e) => session_json_error(400, &e),
    }
}

/// Build a zip containing the current session's text artifacts for the
/// Settings → "Download session report" feature. Includes session.jsonl,
/// session_meta.json, transcript.jsonl, summary.json, session_summary.json,
/// daemon.log, panic.log, and everything under `turns/`. Excludes `frames/`
/// and `recordings/` since those can be hundreds of megabytes and are not
/// needed to diagnose controller-side bugs.
pub(crate) fn build_session_report_zip(session_dir: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    let buf = Cursor::new(Vec::<u8>::new());
    let mut zip = zip::ZipWriter::new(buf);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    const FLAT_FILES: &[&str] = &[
        "session.jsonl",
        "session_meta.json",
        "transcript.jsonl",
        "summary.json",
        "session_summary.json",
        "daemon.log",
        "panic.log",
    ];

    for name in FLAT_FILES {
        let path = session_dir.join(name);
        if path.is_file() {
            let data = std::fs::read(&path)?;
            zip.start_file(*name, options)
                .map_err(std::io::Error::other)?;
            zip.write_all(&data)?;
        }
    }

    let turns_dir = session_dir.join("turns");
    if turns_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&turns_dir) {
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect();
            files.sort();
            for path in files {
                if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
                    let zip_name = format!("turns/{}", fname);
                    let data = std::fs::read(&path)?;
                    zip.start_file(&zip_name, options)
                        .map_err(std::io::Error::other)?;
                    zip.write_all(&data)?;
                }
            }
        }
    }

    let cursor = zip.finish().map_err(std::io::Error::other)?;
    Ok(cursor.into_inner())
}

pub(crate) struct SessionReportZip {
    pub filename: String,
    pub bytes: Vec<u8>,
}

pub(crate) enum SessionReportZipError {
    InvalidSessionId,
    NotFound,
    Build(String),
}

pub(crate) fn session_report_zip_for_request(
    home: &Path,
    session_id: &str,
    session_log: Option<&Arc<Mutex<crate::session_log::SessionLog>>>,
    query_ctx: Option<&WebQueryCtx>,
) -> Result<SessionReportZip, SessionReportZipError> {
    let session_id = session_id.trim();
    if session_id != "current" && !session_lookup_id_is_safe(session_id) {
        return Err(SessionReportZipError::InvalidSessionId);
    }
    let resolved_dir: Option<PathBuf> = if session_id == "current" {
        current_session_log_dir(session_log, query_ctx)
    } else {
        resolve_bare_session_dir_from_home(home, session_id)
    };
    let Some(dir) = resolved_dir else {
        return Err(SessionReportZipError::NotFound);
    };
    let bytes =
        build_session_report_zip(&dir).map_err(|e| SessionReportZipError::Build(e.to_string()))?;
    let fname = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "session".to_string());
    Ok(SessionReportZip {
        filename: format!("intendant-session-{fname}.zip"),
        bytes,
    })
}

pub(crate) fn current_session_log_dir(
    session_log: Option<&Arc<Mutex<crate::session_log::SessionLog>>>,
    query_ctx: Option<&WebQueryCtx>,
) -> Option<PathBuf> {
    session_log
        .and_then(|slog| slog.lock().ok().map(|log| log.dir().to_path_buf()))
        .or_else(|| query_ctx.map(|ctx| ctx.log_dir.clone()))
}

pub(crate) fn empty_worktree_inventory_response() -> String {
    serde_json::to_string(&crate::worktree_inventory::empty_scan())
        .unwrap_or_else(|_| "{}".to_string())
}

pub(crate) fn scan_worktree_inventory_response(home: &Path, project_root: Option<&Path>) -> String {
    let hints = worktree_session_hints_from_home(home);
    let scan = crate::worktree_inventory::scan_worktrees(home, project_root, &hints);
    serde_json::to_string(&scan).unwrap_or_else(|_| "{}".to_string())
}

/// Transport-neutral worktrees cores (tunnel twins `api_worktrees`,
/// `api_worktrees_inspect`, `api_worktrees_scan`, `api_worktrees_remove`,
/// `api_worktrees_clean`):
/// the inventory (status, body) helpers plus the shared cache
/// side-effects, rendered as [`ApiResponse`]s. Spawn placement and
/// task-failure shapes stay transport-owned — and so is `home`: the
/// transport edge resolves the real home dir (like the merge adapters
/// already do), keeping these cores deterministic so tests inject a
/// temp home instead of scanning the machine they run on.
pub(crate) fn worktrees_list_api_response(
    cache: &Arc<crate::worktree_inventory::WorktreeScanCache>,
) -> ApiResponse {
    let body = cache
        .read()
        .unwrap_or_else(empty_worktree_inventory_response);
    ApiResponse::json(200, JsonBody::PreSerialized(body))
}

pub(crate) fn worktrees_inspect_api_response(home: &Path, body_text: &str) -> ApiResponse {
    let (status_line, body) = inspect_worktree_inventory_response(home, body_text);
    ApiResponse::json(status_line_code(status_line), JsonBody::PreSerialized(body))
}

pub(crate) fn worktrees_scan_api_response(
    home: &Path,
    project_root: Option<&Path>,
    cache: &Arc<crate::worktree_inventory::WorktreeScanCache>,
) -> ApiResponse {
    // Single-flight: stacked scan requests (dashboard retries after a
    // client timeout) join the running scan instead of piling further
    // full-disk walks onto an already loaded box.
    let body = cache.scan_or_join(|| scan_worktree_inventory_response(home, project_root));
    ApiResponse::json(200, JsonBody::PreSerialized(body))
}

pub(crate) fn worktrees_remove_api_response(
    home: &Path,
    body_text: &str,
    cache: &Arc<crate::worktree_inventory::WorktreeScanCache>,
) -> ApiResponse {
    let (status_line, body) = remove_worktree_inventory_response(home, body_text);
    if status_line == "200 OK" {
        cache.invalidate();
    }
    ApiResponse::json(status_line_code(status_line), JsonBody::PreSerialized(body))
}

pub(crate) fn worktrees_clean_api_response(
    home: &Path,
    body_text: &str,
    cache: &Arc<crate::worktree_inventory::WorktreeScanCache>,
) -> ApiResponse {
    let (status_line, body) = clean_worktree_inventory_response(home, body_text);
    if status_line == "200 OK" {
        cache.invalidate();
    }
    ApiResponse::json(status_line_code(status_line), JsonBody::PreSerialized(body))
}

pub(crate) fn clean_worktree_inventory_response(
    home: &Path,
    body_text: &str,
) -> (&'static str, String) {
    let request =
        match serde_json::from_str::<crate::worktree_inventory::WorktreeCleanRequest>(body_text) {
            Ok(request) => request,
            Err(e) => {
                return (
                    "400 Bad Request",
                    serde_json::json!({
                        "ok": false,
                        "error": format!("invalid worktree clean request: {e}")
                    })
                    .to_string(),
                );
            }
        };
    let hints = worktree_session_hints_from_home(home);
    match crate::worktree_inventory::clean_worktree_target_if_safe(request, &hints) {
        Ok(response) => (
            "200 OK",
            serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string()),
        ),
        Err(e) => (
            "409 Conflict",
            serde_json::json!({
                "ok": false,
                "error": e
            })
            .to_string(),
        ),
    }
}

pub(crate) fn inspect_worktree_inventory_response(
    home: &Path,
    body_text: &str,
) -> (&'static str, String) {
    let request = match serde_json::from_str::<crate::worktree_inventory::WorktreeInspectRequest>(
        body_text,
    ) {
        Ok(request) => request,
        Err(e) => {
            return (
                "400 Bad Request",
                serde_json::json!({
                    "ok": false,
                    "error": format!("invalid worktree inspect request: {e}")
                })
                .to_string(),
            );
        }
    };
    let hints = worktree_session_hints_from_home(home);
    match crate::worktree_inventory::inspect_worktree(request, &hints) {
        Ok(response) => (
            "200 OK",
            serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string()),
        ),
        Err(e) => (
            "409 Conflict",
            serde_json::json!({
                "ok": false,
                "error": e
            })
            .to_string(),
        ),
    }
}

pub(crate) fn remove_worktree_inventory_response(
    home: &Path,
    body_text: &str,
) -> (&'static str, String) {
    let request =
        match serde_json::from_str::<crate::worktree_inventory::WorktreeRemoveRequest>(body_text) {
            Ok(request) => request,
            Err(e) => {
                return (
                    "400 Bad Request",
                    serde_json::json!({
                        "ok": false,
                        "error": format!("invalid worktree removal request: {e}")
                    })
                    .to_string(),
                );
            }
        };
    let hints = worktree_session_hints_from_home(home);
    match crate::worktree_inventory::remove_worktree_if_safe(request, &hints) {
        Ok(response) => (
            "200 OK",
            serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string()),
        ),
        Err(e) => (
            "409 Conflict",
            serde_json::json!({
                "ok": false,
                "error": e
            })
            .to_string(),
        ),
    }
}

/// Session-end finish-card action: merge a session's linked worktree
/// branch into its base checkout, then remove the checkout via the same
/// safety-checked path `/api/worktrees/remove` uses.
///
/// The request carries only a session id; the branch, checkout path, and
/// base root all come from the session's own recorded linkage in
/// `session_meta.json` — so the endpoint can only ever merge a
/// session-linked worktree branch, never an arbitrary ref.
pub(crate) fn merge_session_worktree_response(
    home: &Path,
    body_text: &str,
) -> (&'static str, String) {
    let session_id = serde_json::from_str::<serde_json::Value>(body_text)
        .ok()
        .and_then(|body| {
            body.get("session_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
    let Some(session_id) = session_id.filter(|id| session_lookup_id_is_safe(id)) else {
        return (
            "400 Bad Request",
            serde_json::json!({
                "ok": false,
                "error": "worktree merge request needs a session_id"
            })
            .to_string(),
        );
    };
    let Some(session_dir) = resolve_bare_session_dir_from_home(home, &session_id) else {
        return (
            "404 Not Found",
            serde_json::json!({
                "ok": false,
                "error": format!("session '{session_id}' was not found")
            })
            .to_string(),
        );
    };
    let hints = worktree_session_hints_from_home(home);
    match merge_linked_session_worktree(&session_dir, &hints) {
        Ok(body) => ("200 OK", body.to_string()),
        Err(message) => (
            "409 Conflict",
            serde_json::json!({
                "ok": false,
                "error": message
            })
            .to_string(),
        ),
    }
}

/// The merge itself, keyed entirely off the session's recorded linkage.
/// Fails closed on every drifted precondition (unregistered checkout,
/// renamed branch, base checkout moved to another branch or detached);
/// a conflicted merge is aborted by `worktree::merge` and reported. A
/// post-merge removal refusal is reported in the response, not an error —
/// the merge itself already landed.
pub(crate) fn merge_linked_session_worktree(
    session_dir: &Path,
    hints: &[crate::worktree_inventory::WorktreeSessionHint],
) -> Result<serde_json::Value, String> {
    let meta = std::fs::read_to_string(session_dir.join("session_meta.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<crate::session_log::SessionMeta>(&raw).ok())
        .ok_or_else(|| "session metadata was not readable".to_string())?;
    let linkage = meta
        .worktree
        .ok_or_else(|| "this session has no linked git worktree".to_string())?;
    let base_root = PathBuf::from(&linkage.base_root);
    if !base_root.is_dir() {
        return Err(format!(
            "base checkout {} no longer exists",
            base_root.display()
        ));
    }
    let worktree_path = PathBuf::from(&linkage.path);
    // The linked checkout must still be a registered worktree of the base
    // repo, still on the branch the session recorded.
    let registered = crate::worktree::list(&base_root)
        .map_err(|e| format!("could not list worktrees: {e}"))?
        .into_iter()
        .find(|wt| worktree_merge_paths_match(&wt.path, &worktree_path));
    let Some(registered) = registered else {
        return Err(format!(
            "{} is no longer a registered worktree of {}",
            worktree_path.display(),
            base_root.display()
        ));
    };
    if registered.branch_name != linkage.branch {
        return Err(format!(
            "worktree {} is now on branch {:?}, not the session's recorded {:?} — merge manually",
            worktree_path.display(),
            registered.branch_name,
            linkage.branch
        ));
    }
    // Merge into the branch the base checkout is on — and require it to
    // still be the branch the worktree branched from, so "Merge into
    // <base>" can never silently land on a different branch.
    let current = crate::worktree::current_branch(&base_root);
    let merge_target = match (&linkage.base_branch, current) {
        (Some(recorded), Some(current)) if *recorded == current => current,
        (Some(recorded), Some(current)) => {
            return Err(format!(
                "base checkout is now on {current:?} (it was on {recorded:?} when the \
                 worktree was created) — check out {recorded:?} first or merge manually"
            ));
        }
        (Some(recorded), None) => {
            return Err(format!(
                "base checkout is on a detached HEAD — check out {recorded:?} first"
            ));
        }
        (None, _) => {
            return Err(
                "the worktree was created from a detached HEAD; merge manually".to_string(),
            );
        }
    };
    let wt = crate::worktree::Worktree {
        branch_name: linkage.branch.clone(),
        path: worktree_path.clone(),
        base_branch: merge_target.clone(),
    };
    match crate::worktree::merge(&base_root, &wt, &merge_target).map_err(|e| e.to_string())? {
        crate::worktree::MergeResult::Conflict(message) => Err(message),
        crate::worktree::MergeResult::Clean => {
            let repo_root = crate::worktree_inventory::git_repo_root(&base_root)
                .unwrap_or_else(|| base_root.clone());
            let removal = crate::worktree_inventory::remove_worktree_if_safe(
                crate::worktree_inventory::WorktreeRemoveRequest {
                    repo_root,
                    path: worktree_path.clone(),
                    expected_head: None,
                },
                hints,
            );
            let (removed, removal_error) = match removal {
                Ok(_) => (true, None),
                Err(e) => (false, Some(e)),
            };
            Ok(serde_json::json!({
                "ok": true,
                "merged": true,
                "branch": linkage.branch,
                "merged_into": merge_target,
                "base_root": linkage.base_root,
                "worktree_path": linkage.path,
                "removed": removed,
                "removal_error": removal_error,
            }))
        }
    }
}

/// Compare a `git worktree list` path against the session's recorded
/// checkout path, tolerating symlinked tempdirs (macOS `/tmp` vs
/// `/private/tmp`) by canonicalizing when possible.
fn worktree_merge_paths_match(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    a == b || canon(a) == canon(b)
}

/// Handle `/api/session/current/changes[/{path}]` requests.
///
/// - No path suffix: list all changed files (baseline vs current).
/// - With path suffix: return unified diff for a single file.
#[derive(Debug, Clone)]
pub(crate) enum ChangeFileState {
    Text { content: String, hash: String },
    Unsupported { hash: String, reason: String },
}

#[derive(Debug, Clone)]
pub(crate) struct ChangeRecord {
    path: String,
    kind: &'static str,
    lines_added: u32,
    lines_removed: u32,
    diff_available: bool,
    reason: Option<String>,
    diff: Option<String>,
    /// Which lane produced the record: `None` for session-scoped sources
    /// (the rewind baseline, the external agent diff log — the tab's
    /// "session edits"), `Some(WORKING_TREE_ORIGIN)` for the git
    /// working-tree lane. Serialized as `origin` only when set, so the
    /// session-record shapes stay byte-identical.
    origin: Option<&'static str>,
}

/// `origin` marker for records the git working-tree lane produced.
pub(crate) const WORKING_TREE_ORIGIN: &str = "working_tree";

/// Ceiling on working-tree records in one list response. The summary's
/// `total` still states the full dirty count (the chip's number); the
/// cap only bounds the per-file rows (and their per-file stat work) so a
/// pathological checkout (thousands of untracked files) cannot balloon
/// the response. `truncated` says the cap actually cut entries.
pub(crate) const WORKING_TREE_LIST_CAP: usize = 200;

#[derive(Debug, Clone)]
pub(crate) struct ChangesRequestTarget {
    snapshot_dir: PathBuf,
    project_root: PathBuf,
    include_project_external_logs: bool,
}

/// Registry-less request entry — the head-lane shape with no session
/// targeting and no live locus (the working-tree lane then rides the
/// given project root). Production goes through
/// [`handle_changes_request_for_home`]; this remains the direct-lane
/// contract's test seam.
#[cfg(test)]
pub(crate) fn handle_changes_request(
    request_line: &str,
    snapshot_dir: Option<&Path>,
    project_root: Option<&Path>,
) -> (&'static str, String) {
    handle_changes_request_inner(request_line, snapshot_dir, project_root, false, None)
}

pub(crate) fn handle_changes_request_for_home(
    request_line: &str,
    snapshot_dir: Option<&Path>,
    project_root: Option<&Path>,
    home: &Path,
    git_targets: Option<&crate::session_vitals::GitVitalsTargets>,
) -> (&'static str, String) {
    // The working-tree lane's root: the target session's EFFECTIVE
    // git-vitals probe target — the checkout the dirty chip is counting,
    // activity locus included. A session that entered a worktree by
    // absolute path has a locus differing from its registered root; the
    // chip counts the locus, so the tab must list the locus (resolving
    // the on-disk row root here rendered the owner-visible "5 dirty" /
    // "No file changes yet" dead end). `None` — no registry published
    // (tests), or none of the request's ids registered — falls back to
    // the target row's root below.
    let locus_root = git_targets.and_then(|targets| {
        changes_request_target_id_candidates(request_line)
            .into_iter()
            .find_map(|id| targets.effective_for(&id))
    });
    if let Some(target) = changes_request_target_from_home(request_line, home) {
        if should_use_live_changes_for_target(request_line, &target, snapshot_dir, project_root) {
            return handle_changes_request_inner(
                request_line,
                snapshot_dir,
                project_root,
                false,
                locus_root.as_deref(),
            );
        }
        return handle_changes_request_inner(
            request_line,
            Some(&target.snapshot_dir),
            Some(&target.project_root),
            target.include_project_external_logs,
            locus_root.as_deref(),
        );
    }
    handle_changes_request_inner(
        request_line,
        snapshot_dir,
        project_root,
        false,
        locus_root.as_deref(),
    )
}

pub(crate) fn handle_changes_request_inner(
    request_line: &str,
    snapshot_dir: Option<&Path>,
    project_root: Option<&Path>,
    include_project_external_logs: bool,
    git_root: Option<&Path>,
) -> (&'static str, String) {
    let (snapshot_dir, project_root) = match (snapshot_dir, project_root) {
        (Some(s), Some(p)) => (s, p),
        _ => {
            return (
                "503 Service Unavailable",
                serde_json::json!({"error": "file watcher not active"}).to_string(),
            );
        }
    };
    // Working-tree lane root: the session's live probe target when the
    // registry knows one, else the resolved project root (same checkout
    // the chip probes for registry-less targets).
    let git_root = git_root.unwrap_or(project_root);

    let baseline_dir = snapshot_dir.join("baseline");
    // Extract the request target from `GET <target> HTTP/1.1`, then trim the
    // endpoint prefix. The list endpoint has no path suffix.
    let file_path = changes_request_file_path(request_line);

    if !baseline_dir.exists() {
        let records =
            load_external_change_records(snapshot_dir, project_root, !file_path.is_empty(), true);
        if file_path.is_empty() {
            let changes: Vec<_> = records.iter().map(change_record_summary_json).collect();
            return ("200 OK", changes_list_body(changes, Some(git_root)));
        }

        let decoded = url_path_decode(file_path);
        if let Some(record) = records.into_iter().find(|record| record.path == decoded) {
            return ("200 OK", change_record_detail_json(&record).to_string());
        }
        if let Some(record) = git_fallback_change_record_detail(git_root, &decoded) {
            return ("200 OK", change_record_detail_json(&record).to_string());
        }
        return (
            "404 Not Found",
            serde_json::json!({"error": "no changes for path"}).to_string(),
        );
    }

    if file_path.is_empty() {
        // List all changed files.
        (
            "200 OK",
            handle_changes_list(
                snapshot_dir,
                &baseline_dir,
                project_root,
                include_project_external_logs,
                Some(git_root),
            ),
        )
    } else {
        // Single-file diff.
        handle_changes_file_diff(
            file_path,
            snapshot_dir,
            &baseline_dir,
            project_root,
            include_project_external_logs,
            git_root,
        )
    }
}

pub(crate) fn changes_request_file_path(request_line: &str) -> &str {
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    target
        .strip_prefix("/api/session/current/changes")
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
}

pub(crate) fn should_use_live_changes_for_target(
    request_line: &str,
    target: &ChangesRequestTarget,
    snapshot_dir: Option<&Path>,
    project_root: Option<&Path>,
) -> bool {
    let (Some(live_snapshot_dir), Some(live_project_root)) = (snapshot_dir, project_root) else {
        return false;
    };
    if target.snapshot_dir.join("baseline").exists()
        || !live_snapshot_dir.join("baseline").exists()
        || !path_keys_match(&target.project_root, live_project_root)
    {
        return false;
    }

    let file_path = changes_request_file_path(request_line);
    let records = load_external_change_records(
        &target.snapshot_dir,
        &target.project_root,
        !file_path.is_empty(),
        target.include_project_external_logs,
    );
    if file_path.is_empty() {
        return records.is_empty();
    }

    let decoded = url_path_decode(file_path);
    !records.iter().any(|record| record.path == decoded)
}

pub(crate) fn changes_request_target_id(request_line: &str) -> Option<String> {
    [
        "session_id",
        "target_session_id",
        "backend_session_id",
        "intendant_session_id",
    ]
    .into_iter()
    .find_map(|key| query_param(request_line, key))
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
}

/// EVERY session-id spelling the request carries, in the same key order
/// as [`changes_request_target_id`]. The git-vitals registry keys on
/// whichever member of the identity group the launch/resume lane
/// registered (wrapper id at launch, backend-native on some resumes), so
/// the locus lookup tries each spelling instead of only the first.
pub(crate) fn changes_request_target_id_candidates(request_line: &str) -> Vec<String> {
    [
        "session_id",
        "target_session_id",
        "backend_session_id",
        "intendant_session_id",
    ]
    .into_iter()
    .filter_map(|key| query_param(request_line, key))
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
    .collect()
}

pub(crate) fn session_row_matches_changes_target(
    session: &serde_json::Value,
    target_id: &str,
) -> bool {
    [
        "session_id",
        "resume_id",
        "backend_session_id",
        "intendant_session_id",
    ]
    .into_iter()
    .any(|key| session.get(key).and_then(|v| v.as_str()) == Some(target_id))
}

pub(crate) fn changes_project_root_from_session(session: &serde_json::Value) -> Option<PathBuf> {
    // A worktree session's effective root is its checkout
    // (`SessionWorktreeMeta.path`) — the same field the git-vitals
    // restore scan prefers, so the dirty chip and the Changes tab resolve
    // the same checkout for the same session.
    session
        .get("worktree")
        .and_then(|worktree| worktree.get("path"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            ["project_root", "cwd", "workdir", "workDir"]
                .into_iter()
                .find_map(|key| value_str(session, key))
                .map(PathBuf::from)
                .filter(|path| !path.as_os_str().is_empty())
        })
}

pub(crate) fn changes_log_dir_from_session(session: &serde_json::Value) -> Option<PathBuf> {
    ["intendant_session_path", "path"]
        .into_iter()
        .filter_map(|key| value_str(session, key).map(PathBuf::from))
        .find(|path| path.is_dir())
}

pub(crate) fn changes_request_target_from_home(
    request_line: &str,
    home: &Path,
) -> Option<ChangesRequestTarget> {
    let target_id = changes_request_target_id(request_line)?;
    let logs_dir = crate::platform::intendant_home_in(home).join("logs");
    let entries = std::fs::read_dir(logs_dir).ok()?;
    let mut candidates = Vec::new();

    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let session_id = entry.file_name().to_string_lossy().to_string();
        let Some(row) = intendant_session_list_row_from_dir(&dir, &session_id) else {
            continue;
        };
        if !session_row_matches_changes_target(&row, &target_id) {
            continue;
        }
        if let Some(project_root) = changes_project_root_from_session(&row) {
            candidates.push(ChangesRequestTarget {
                snapshot_dir: dir.join("file_snapshots"),
                project_root,
                include_project_external_logs: true,
            });
        }
    }

    let sessions: Vec<serde_json::Value> =
        serde_json::from_str(&list_sessions_from_home(home)).unwrap_or_default();
    for session in sessions {
        if !session_row_matches_changes_target(&session, &target_id) {
            continue;
        }
        if let (Some(project_root), Some(log_dir)) = (
            changes_project_root_from_session(&session),
            changes_log_dir_from_session(&session),
        ) {
            candidates.push(ChangesRequestTarget {
                snapshot_dir: log_dir.join("file_snapshots"),
                project_root,
                include_project_external_logs: true,
            });
        }
    }

    best_changes_request_target(candidates)
}

pub(crate) fn best_changes_request_target(
    candidates: Vec<ChangesRequestTarget>,
) -> Option<ChangesRequestTarget> {
    candidates
        .into_iter()
        .max_by_key(changes_request_target_score)
}

pub(crate) fn changes_request_target_score(target: &ChangesRequestTarget) -> usize {
    let baseline_dir = target.snapshot_dir.join("baseline");
    if baseline_dir.exists() {
        // Session-edit evidence only: the working-tree lane is skipped
        // (`working_tree_root: None`) — every candidate for one session
        // shares the checkout's dirt, so counting it would inflate all
        // scores equally at a git-subprocess cost per candidate, and a
        // candidate with real session records must outrank one whose
        // root merely happens to be dirty.
        let body = handle_changes_list(
            &target.snapshot_dir,
            &baseline_dir,
            &target.project_root,
            target.include_project_external_logs,
            None,
        );
        let count = changes_list_files(&body).len();
        if count > 0 {
            return 2_000 + count;
        }
    }

    let external_count = load_external_change_records(
        &target.snapshot_dir,
        &target.project_root,
        false,
        target.include_project_external_logs,
    )
    .len();
    if external_count > 0 {
        return 1_000 + external_count;
    }
    if baseline_dir.exists() {
        10
    } else {
        100
    }
}

pub(crate) fn load_baseline_manifest(baseline_dir: &Path) -> crate::file_watcher::BaselineManifest {
    let Some(snapshot_dir) = baseline_dir.parent() else {
        return HashMap::new();
    };
    let path = snapshot_dir.join(crate::file_watcher::BASELINE_MANIFEST_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

pub(crate) fn normalize_external_diff_path(path: &str) -> Option<String> {
    let path = path.split('\t').next().unwrap_or(path).trim();
    if path == "/dev/null" {
        return None;
    }
    let path = path
        .strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path);
    (!path.is_empty()).then(|| path.to_string())
}

pub(crate) fn parse_external_diff_file_paths(unified_diff: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in unified_diff.lines() {
        let path = if let Some(rest) = line.strip_prefix("+++ ") {
            rest
        } else if let Some(rest) = line.strip_prefix("--- ") {
            rest
        } else {
            continue;
        };
        if let Some(path) = normalize_external_diff_path(path) {
            if !out.iter().any(|p| p == &path) {
                out.push(path);
            }
        }
    }
    out
}

pub(crate) fn external_diff_line_text(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

pub(crate) fn is_external_diff_file_boundary(lines: &[&str], idx: usize) -> bool {
    let line = external_diff_line_text(lines[idx]);
    line.starts_with("diff --git ")
        || (line.starts_with("--- ")
            && lines
                .get(idx + 1)
                .is_some_and(|next| external_diff_line_text(next).starts_with("+++ ")))
}

pub(crate) fn split_external_unified_diff_by_file(unified_diff: &str) -> Vec<(String, String)> {
    if unified_diff.trim().is_empty() {
        return Vec::new();
    }

    let mut lines: Vec<&str> = unified_diff.split_inclusive('\n').collect();
    if lines.is_empty() {
        lines.push(unified_diff);
    }

    let mut starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            external_diff_line_text(line)
                .starts_with("diff --git ")
                .then_some(idx)
        })
        .collect();
    if starts.is_empty() {
        for idx in 0..lines.len() {
            if is_external_diff_file_boundary(&lines, idx) {
                starts.push(idx);
            }
        }
    }
    if starts.is_empty() {
        return parse_external_diff_file_paths(unified_diff)
            .into_iter()
            .next()
            .map(|path| vec![(path, unified_diff.to_string())])
            .unwrap_or_default();
    }

    let mut out = Vec::new();
    for (i, start) in starts.iter().copied().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(lines.len());
        let block = lines[start..end].concat();
        if let Some(path) = parse_external_diff_file_paths(&block).into_iter().next() {
            out.push((path, block));
        }
    }
    out
}

pub(crate) fn external_diff_log_body(message: &str) -> Option<&str> {
    if !message.starts_with("External agent diff") {
        return None;
    }
    let first_line_end = message.find('\n')?;
    let body = &message[first_line_end + 1..];
    if body.contains("diff --git ") || body.contains("--- ") || body.contains("@@ ") {
        Some(body)
    } else {
        None
    }
}

pub(crate) fn diff_stats_from_unified_diff(diff: &str) -> (u32, u32) {
    let mut added = 0u32;
    let mut removed = 0u32;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

pub(crate) fn external_diff_project_root(diff: &str) -> Option<String> {
    for line in diff.lines() {
        let line = line.trim();
        if let Some(root) = line.strip_prefix("# intendant-project-root:") {
            let root = root.trim();
            if !root.is_empty() {
                return Some(root.to_string());
            }
        }
        if line.starts_with("diff --git ") || line.starts_with("--- ") {
            break;
        }
    }
    None
}

pub(crate) fn path_keys_match(a: &Path, b: &Path) -> bool {
    let clean = |path: &Path| {
        path.canonicalize()
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .to_string()
    };
    clean(a) == clean(b)
}

pub(crate) fn external_diff_kind(diff: &str) -> &'static str {
    if diff
        .lines()
        .any(|line| line.starts_with("new file mode") || line == "--- /dev/null")
    {
        return "created";
    }
    if diff
        .lines()
        .any(|line| line.starts_with("deleted file mode") || line == "+++ /dev/null")
    {
        return "deleted";
    }
    "modified"
}

pub(crate) fn path_is_inside_project_root(project_root: &Path, path: &Path) -> bool {
    if !path.is_absolute() {
        return true;
    }
    if path.starts_with(project_root) {
        return true;
    }
    let Ok(root) = project_root.canonicalize() else {
        return false;
    };
    match path.canonicalize() {
        Ok(resolved) => resolved.starts_with(root),
        Err(_) => false,
    }
}

pub(crate) fn safe_relative_change_path(path: &str) -> Option<String> {
    let rel = Path::new(path);
    if rel.is_absolute() {
        return None;
    }
    if rel
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
        && !crate::file_watcher::should_ignore(rel)
    {
        Some(crate::file_watcher::rel_path_key(rel))
    } else {
        None
    }
}

pub(crate) fn project_relative_external_diff_path(
    project_root: &Path,
    path: &str,
) -> Option<String> {
    let path_obj = Path::new(path);
    if !path_obj.is_absolute() {
        return safe_relative_change_path(path);
    }
    if let Ok(rel) = path_obj.strip_prefix(project_root) {
        return safe_relative_change_path(&crate::file_watcher::rel_path_key(rel));
    }
    if let Ok(root) = project_root.canonicalize() {
        if let Ok(rel) = path_obj.strip_prefix(root) {
            return safe_relative_change_path(&crate::file_watcher::rel_path_key(rel));
        }
    }
    None
}

pub(crate) fn load_external_change_records(
    snapshot_dir: &Path,
    project_root: &Path,
    include_diff: bool,
    include_project_root_paths: bool,
) -> Vec<ChangeRecord> {
    let Some(log_dir) = snapshot_dir.parent() else {
        return Vec::new();
    };
    let Ok(contents) = std::fs::read_to_string(log_dir.join("session.jsonl")) else {
        return Vec::new();
    };

    let mut by_path: HashMap<String, ChangeRecord> = HashMap::new();
    for line in contents.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(message) = value.get("message").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(diff_body) = external_diff_log_body(message) else {
            continue;
        };
        if let Some(log_project_root) = external_diff_project_root(diff_body) {
            if !path_keys_match(Path::new(&log_project_root), project_root) {
                continue;
            }
        }
        for (path, block) in split_external_unified_diff_by_file(diff_body) {
            let path_obj = Path::new(&path);
            let project_relative = project_relative_external_diff_path(project_root, &path);
            let (display_path, kind, reason) = if let Some(rel) = project_relative {
                if !include_project_root_paths {
                    continue;
                }
                (rel, external_diff_kind(&block), None)
            } else {
                if !path_obj.is_absolute() || path_is_inside_project_root(project_root, path_obj) {
                    continue;
                }
                (
                    path.clone(),
                    "external",
                    Some(
                        "outside tracked project root; shown from external agent diff log"
                            .to_string(),
                    ),
                )
            };
            let (lines_added, lines_removed) = diff_stats_from_unified_diff(&block);
            by_path.insert(
                display_path.clone(),
                ChangeRecord {
                    path: display_path,
                    kind,
                    lines_added,
                    lines_removed,
                    diff_available: true,
                    reason,
                    diff: include_diff.then_some(block),
                    origin: None,
                },
            );
        }
    }

    let mut records: Vec<_> = by_path.into_values().collect();
    records.sort_by(|a, b| a.path.cmp(&b.path));
    records
}

/// Working-tree (git) lane for the Changes surfaces. The vitals dirty
/// chip counts `git status` entries for a session's checkout and its
/// action navigates to the Changes tab — so the tab lists that same
/// dirty set alongside the session-scoped records (the rewind baseline,
/// the external agent diff log), instead of contradicting the chip with
/// an empty or partial pane. These records derive from the SAME status
/// invocation and parse the chip's count derives from
/// (`session_vitals::git_working_tree_status`), so the two surfaces
/// state the same file set by construction.
///
/// `session_paths` are the rel-path keys already served as session
/// records: those rows stay session-origin (the session's own story for
/// the file), and the summary's `listed` honestly undercounts `total`
/// by the overlap. Records are capped at [`WORKING_TREE_LIST_CAP`]
/// BEFORE the per-file stat work so a pathological checkout stays
/// cheap; `total` always states the full dirty count (the chip's
/// number).
///
/// Line stats for tracked entries come from one `git diff HEAD
/// --numstat` pass (`--no-renames` so every path keys exactly);
/// untracked files synthesize created-file stats from their content.
///
/// `None` when `git_root` is not inside a git checkout or git itself
/// fails — the response then carries no working-tree section, exactly
/// like the chip's failed probe.
fn working_tree_change_list(
    git_root: &Path,
    session_paths: &HashSet<String>,
) -> Option<(Vec<ChangeRecord>, serde_json::Value)> {
    // Status paths are toplevel-relative whatever the invocation cwd, so
    // every filesystem join and `--` pathspec below must use the checkout
    // toplevel — the same resolution the vitals prober keys its probes by
    // (a project root that is a subdirectory of a checkout probes, and
    // now lists, that checkout).
    let toplevel = git_checkout_toplevel(git_root)?;
    let facts = crate::session_vitals::git_working_tree_status(&toplevel)?;
    let total = facts.dirty_files();
    let outside_session: Vec<&crate::session_vitals::GitStatusEntry> = facts
        .entries
        .iter()
        .filter(|entry| !session_paths.contains(&entry.path))
        .collect();
    let truncated = outside_session.len() > WORKING_TREE_LIST_CAP;
    let kept = &outside_session[..outside_session.len().min(WORKING_TREE_LIST_CAP)];
    let records: Vec<ChangeRecord> = if kept.is_empty() {
        Vec::new()
    } else {
        let numstat = git_diff_head_numstat(&toplevel);
        kept.iter()
            .map(|&entry| {
                let mut record =
                    git_status_change_record(&toplevel, entry, numstat.get(&entry.path));
                record.origin = Some(WORKING_TREE_ORIGIN);
                record
            })
            .collect()
    };
    let summary = serde_json::json!({
        "checkout": toplevel
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "branch": facts.branch,
        "total": total,
        "listed": records.len(),
        "truncated": truncated,
    });
    Some((records, summary))
}

/// Compose one changes-list response body: the session-scoped records
/// plus — when `working_tree_root` is given — the git working-tree lane
/// for that checkout. The body is the envelope
/// `{"files": [...], "working_tree": {...}?}`; `working_tree` is present
/// exactly when the root probes as a git checkout (a CLEAN checkout
/// reports `total: 0` so the tab can affirm clean, matching the chip's
/// quiet state). `None` root skips the git lane entirely — the
/// candidate-scoring path, which ranks session-edit evidence only.
fn changes_list_body(
    session_records: Vec<serde_json::Value>,
    working_tree_root: Option<&Path>,
) -> String {
    let session_paths: HashSet<String> = session_records
        .iter()
        .filter_map(|value| {
            value
                .get("path")
                .and_then(|path| path.as_str())
                .map(str::to_string)
        })
        .collect();
    let mut files = session_records;
    let mut working_tree = None;
    if let Some(root) = working_tree_root {
        if let Some((records, summary)) = working_tree_change_list(root, &session_paths) {
            files.extend(records.iter().map(change_record_summary_json));
            working_tree = Some(summary);
        }
    }
    let mut body = serde_json::json!({ "files": files });
    if let Some(summary) = working_tree {
        body["working_tree"] = summary;
    }
    body.to_string()
}

/// The record rows of one changes-list body — the envelope's `files`
/// (bare-array bodies, the pre-envelope shape, pass through for
/// robustness). Internal readers (candidate scoring, tests) use this so
/// none of them re-encodes the envelope's layout.
pub(crate) fn changes_list_files(body: &str) -> Vec<serde_json::Value> {
    let parsed: serde_json::Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    match parsed {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(mut map) => match map.remove("files") {
            Some(serde_json::Value::Array(items)) => items,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The checkout containing `root` (`rev-parse --show-toplevel`), the
/// probe key the vitals prober uses. `None` when `root` is not inside
/// any working tree — the fallback then states nothing, exactly like
/// the chip's failed probe.
fn git_checkout_toplevel(root: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let toplevel = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!toplevel.is_empty()).then(|| PathBuf::from(toplevel))
}

/// Kind vocabulary bridge: the shared status parse speaks
/// created/modified/deleted; ChangeRecord carries the same words.
fn git_status_entry_kind_str(kind: crate::session_vitals::GitStatusEntryKind) -> &'static str {
    match kind {
        crate::session_vitals::GitStatusEntryKind::Created => "created",
        crate::session_vitals::GitStatusEntryKind::Deleted => "deleted",
        crate::session_vitals::GitStatusEntryKind::Modified => "modified",
    }
}

/// `git diff HEAD --numstat` per-path (added, removed, binary) — one
/// subprocess for the whole list. Empty on failure (unborn HEAD, no
/// git): records then carry zero stats but stay listed.
fn git_diff_head_numstat(toplevel: &Path) -> HashMap<String, (u32, u32, bool)> {
    let mut stats = HashMap::new();
    let Ok(output) = std::process::Command::new("git")
        .arg("-C")
        .arg(toplevel)
        .args(["diff", "HEAD", "--no-renames", "--numstat"])
        .output()
    else {
        return stats;
    };
    if !output.status.success() {
        return stats;
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut cols = line.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        let binary = added == "-" || removed == "-";
        let added = added.parse().unwrap_or(0);
        let removed = removed.parse().unwrap_or(0);
        stats.insert(
            crate::session_vitals::unquote_git_path(path),
            (added, removed, binary),
        );
    }
    stats
}

/// Summary record for one git status entry (no diff body — the list
/// lane). Untracked text files count their content as additions;
/// untracked directories and binaries stay listed with an honest
/// no-textual-diff reason, keeping the row count equal to the chip's.
fn git_status_change_record(
    toplevel: &Path,
    entry: &crate::session_vitals::GitStatusEntry,
    numstat: Option<&(u32, u32, bool)>,
) -> ChangeRecord {
    let kind = git_status_entry_kind_str(entry.kind);
    if let Some((added, removed, binary)) = numstat {
        return ChangeRecord {
            path: entry.path.clone(),
            kind,
            lines_added: *added,
            lines_removed: *removed,
            diff_available: !binary,
            reason: binary.then(|| "binary file (no textual diff)".to_string()),
            diff: None,
            origin: None,
        };
    }
    if entry.path.ends_with('/') {
        // Git spends one status line on a whole untracked directory; the
        // chip counts it as one entry, so the list keeps that shape.
        return unsupported_change_record(
            &entry.path,
            kind,
            "untracked directory (git lists it as one entry)".to_string(),
        );
    }
    // Untracked file (absent from diff HEAD): stats from its content.
    match crate::file_watcher::inspect_file(&toplevel.join(&entry.path)) {
        Ok(crate::file_watcher::InspectedFile::Text(snapshot)) => ChangeRecord {
            path: entry.path.clone(),
            kind,
            lines_added: snapshot.text.lines().count() as u32,
            lines_removed: 0,
            diff_available: true,
            reason: None,
            diff: None,
            origin: None,
        },
        Ok(crate::file_watcher::InspectedFile::Unsupported(snapshot)) => {
            unsupported_change_record(&entry.path, kind, snapshot.reason)
        }
        Err(_) => ChangeRecord {
            path: entry.path.clone(),
            kind,
            lines_added: 0,
            lines_removed: 0,
            diff_available: true,
            reason: None,
            diff: None,
            origin: None,
        },
    }
}

/// Single-file detail for the git working-tree lane. Only paths git
/// itself listed as dirty are served (the status entry set is the
/// lookup key, so no request-supplied path ever reaches the filesystem
/// directly). Tracked entries diff against HEAD (staged + unstaged in
/// one body); untracked files synthesize a created-file diff from
/// content.
fn git_fallback_change_record_detail(project_root: &Path, decoded: &str) -> Option<ChangeRecord> {
    git_fallback_change_record_detail_inner(project_root, decoded).map(|mut record| {
        record.origin = Some(WORKING_TREE_ORIGIN);
        record
    })
}

fn git_fallback_change_record_detail_inner(
    project_root: &Path,
    decoded: &str,
) -> Option<ChangeRecord> {
    let toplevel = git_checkout_toplevel(project_root)?;
    let facts = crate::session_vitals::git_working_tree_status(&toplevel)?;
    let entry = facts.entries.iter().find(|entry| entry.path == decoded)?;
    let kind = git_status_entry_kind_str(entry.kind);
    if entry.path.ends_with('/') {
        return Some(unsupported_change_record(
            &entry.path,
            kind,
            "untracked directory (git lists it as one entry)".to_string(),
        ));
    }
    let tracked_diff = std::process::Command::new("git")
        .arg("-C")
        .arg(&toplevel)
        .args(["diff", "HEAD", "--no-renames", "--"])
        .arg(&entry.path)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .filter(|diff| !diff.trim().is_empty());
    if let Some(diff) = tracked_diff {
        let (lines_added, lines_removed) = diff_stats_from_unified_diff(&diff);
        return Some(ChangeRecord {
            path: entry.path.clone(),
            kind,
            lines_added,
            lines_removed,
            diff_available: true,
            reason: None,
            diff: Some(diff),
            origin: None,
        });
    }
    // Untracked (invisible to `diff HEAD`): synthesize the created-file
    // diff the snapshot lane would show.
    match crate::file_watcher::inspect_file(&toplevel.join(&entry.path)) {
        Ok(crate::file_watcher::InspectedFile::Text(snapshot)) => {
            let diff = crate::file_watcher::compute_unified_diff("", &snapshot.text, &entry.path);
            let (lines_added, lines_removed) = diff_stats_from_unified_diff(&diff);
            Some(ChangeRecord {
                path: entry.path.clone(),
                kind,
                lines_added,
                lines_removed,
                diff_available: true,
                reason: None,
                diff: Some(diff),
                origin: None,
            })
        }
        Ok(crate::file_watcher::InspectedFile::Unsupported(snapshot)) => Some(
            unsupported_change_record(&entry.path, kind, snapshot.reason),
        ),
        Err(_) => Some(unsupported_change_record(
            &entry.path,
            kind,
            "file is not readable for a textual diff".to_string(),
        )),
    }
}

pub(crate) fn collect_baseline_text_paths(baseline_dir: &Path) -> HashSet<String> {
    let mut paths = HashSet::new();
    let mut stack = vec![baseline_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let rel = match path.strip_prefix(baseline_dir) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if crate::file_watcher::should_ignore(rel) {
                continue;
            }
            paths.insert(crate::file_watcher::rel_path_key(rel));
        }
    }
    paths
}

pub(crate) fn collect_current_change_states(
    project_root: &Path,
) -> HashMap<String, ChangeFileState> {
    let mut states = HashMap::new();
    let mut stack = vec![project_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_dir() {
                if let Ok(rel) = path.strip_prefix(project_root) {
                    if !crate::file_watcher::should_ignore(rel) {
                        stack.push(path);
                    }
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let rel = match path.strip_prefix(project_root) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if crate::file_watcher::should_ignore(rel) {
                continue;
            }
            let key = crate::file_watcher::rel_path_key(rel);
            match crate::file_watcher::inspect_file(&path) {
                Ok(crate::file_watcher::InspectedFile::Text(snapshot)) => {
                    states.insert(
                        key,
                        ChangeFileState::Text {
                            content: snapshot.text,
                            hash: snapshot.hash_hex,
                        },
                    );
                }
                Ok(crate::file_watcher::InspectedFile::Unsupported(snapshot)) => {
                    states.insert(
                        key,
                        ChangeFileState::Unsupported {
                            hash: snapshot.hash_hex,
                            reason: snapshot.reason,
                        },
                    );
                }
                Err(_) => continue,
            }
        }
    }
    states
}

pub(crate) fn inspect_current_change_state(
    project_root: &Path,
    rel_key: &str,
) -> Option<ChangeFileState> {
    let path = project_root.join(Path::new(rel_key));
    if !path.exists() {
        return None;
    }
    match crate::file_watcher::inspect_file(&path) {
        Ok(crate::file_watcher::InspectedFile::Text(snapshot)) => Some(ChangeFileState::Text {
            content: snapshot.text,
            hash: snapshot.hash_hex,
        }),
        Ok(crate::file_watcher::InspectedFile::Unsupported(snapshot)) => {
            Some(ChangeFileState::Unsupported {
                hash: snapshot.hash_hex,
                reason: snapshot.reason,
            })
        }
        Err(_) => None,
    }
}

pub(crate) fn read_baseline_text(baseline_dir: &Path, rel_key: &str) -> Option<String> {
    std::fs::read_to_string(baseline_dir.join(Path::new(rel_key))).ok()
}

pub(crate) fn baseline_hash_for(
    baseline_text: Option<&str>,
    baseline_meta: Option<&crate::file_watcher::BaselineFileMeta>,
) -> Option<String> {
    baseline_meta.map(|m| m.hash.clone()).or_else(|| {
        baseline_text.map(|s| {
            crate::file_watcher::hex_encode(&crate::file_watcher::sha256_hash(s.as_bytes()))
        })
    })
}

pub(crate) fn diff_stat_pair(baseline: &str, current: &str) -> (u32, u32) {
    let diff = similar::TextDiff::from_lines(baseline, current);
    let mut added = 0u32;
    let mut removed = 0u32;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

pub(crate) fn unsupported_change_record(
    rel_key: &str,
    kind: &'static str,
    reason: String,
) -> ChangeRecord {
    ChangeRecord {
        path: rel_key.to_string(),
        kind,
        lines_added: 0,
        lines_removed: 0,
        diff_available: false,
        reason: Some(reason),
        diff: None,
        origin: None,
    }
}

pub(crate) fn compute_change_record(
    rel_key: &str,
    baseline_dir: &Path,
    current: Option<&ChangeFileState>,
    baseline_manifest: &crate::file_watcher::BaselineManifest,
    include_diff: bool,
) -> Option<ChangeRecord> {
    let baseline_text = read_baseline_text(baseline_dir, rel_key);
    let baseline_meta = baseline_manifest.get(rel_key);
    let baseline_exists = baseline_text.is_some() || baseline_meta.is_some();
    let baseline_supported_text =
        baseline_text.is_some() && baseline_meta.map(|m| m.supported_text).unwrap_or(true);

    match (
        baseline_exists,
        baseline_supported_text,
        baseline_text.as_deref(),
        current,
    ) {
        (false, _, _, None) => None,
        (false, _, _, Some(ChangeFileState::Text { content, .. })) => {
            let (lines_added, lines_removed) = diff_stat_pair("", content);
            let diff = include_diff
                .then(|| crate::file_watcher::compute_unified_diff("", content, rel_key));
            Some(ChangeRecord {
                path: rel_key.to_string(),
                kind: "created",
                lines_added,
                lines_removed,
                diff_available: true,
                reason: None,
                diff,
                origin: None,
            })
        }
        (false, _, _, Some(ChangeFileState::Unsupported { reason, .. })) => Some(
            unsupported_change_record(rel_key, "created", reason.clone()),
        ),
        (true, true, Some(base), None) => {
            let diff =
                include_diff.then(|| crate::file_watcher::compute_unified_diff(base, "", rel_key));
            Some(ChangeRecord {
                path: rel_key.to_string(),
                kind: "deleted",
                lines_added: 0,
                lines_removed: base.lines().count() as u32,
                diff_available: true,
                reason: None,
                diff,
                origin: None,
            })
        }
        (true, false, _, None) => {
            let reason = baseline_meta
                .and_then(|m| m.reason.clone())
                .unwrap_or_else(|| "baseline file was not text-diffable".to_string());
            Some(unsupported_change_record(rel_key, "deleted", reason))
        }
        (true, true, Some(base), Some(ChangeFileState::Text { content, hash })) => {
            let baseline_hash = baseline_hash_for(Some(base), baseline_meta);
            if baseline_hash.as_ref() == Some(hash) || base == content {
                return None;
            }
            let (lines_added, lines_removed) = diff_stat_pair(base, content);
            let diff = include_diff
                .then(|| crate::file_watcher::compute_unified_diff(base, content, rel_key));
            Some(ChangeRecord {
                path: rel_key.to_string(),
                kind: "modified",
                lines_added,
                lines_removed,
                diff_available: true,
                reason: None,
                diff,
                origin: None,
            })
        }
        (true, true, Some(base), Some(ChangeFileState::Unsupported { hash, reason })) => {
            let baseline_hash = baseline_hash_for(Some(base), baseline_meta);
            if baseline_hash.as_ref() == Some(hash) {
                return None;
            }
            Some(unsupported_change_record(
                rel_key,
                "modified",
                reason.clone(),
            ))
        }
        (true, false, _, Some(ChangeFileState::Text { hash, .. }))
        | (true, false, _, Some(ChangeFileState::Unsupported { hash, .. })) => {
            if baseline_meta.map(|m| &m.hash) == Some(hash) {
                return None;
            }
            let reason = baseline_meta
                .and_then(|m| m.reason.clone())
                .unwrap_or_else(|| "baseline file was not text-diffable".to_string());
            Some(unsupported_change_record(rel_key, "modified", reason))
        }
        _ => None,
    }
}

pub(crate) fn change_record_summary_json(record: &ChangeRecord) -> serde_json::Value {
    let mut value = serde_json::json!({
        "path": record.path.clone(),
        "kind": record.kind,
        "lines_added": record.lines_added,
        "lines_removed": record.lines_removed,
        "diff_available": record.diff_available,
        "reason": record.reason.clone(),
    });
    if let Some(origin) = record.origin {
        value["origin"] = serde_json::Value::String(origin.to_string());
    }
    value
}

pub(crate) fn change_record_detail_json(record: &ChangeRecord) -> serde_json::Value {
    let mut value = serde_json::json!({
        "path": record.path.clone(),
        "kind": record.kind,
        "diff": record.diff.clone().unwrap_or_default(),
        "lines_added": record.lines_added,
        "lines_removed": record.lines_removed,
        "diff_available": record.diff_available,
        "reason": record.reason.clone(),
    });
    if let Some(origin) = record.origin {
        value["origin"] = serde_json::Value::String(origin.to_string());
    }
    value
}

/// List all files that have changed since the session baseline, plus —
/// when `working_tree_root` is given — the checkout's uncommitted set
/// (see [`changes_list_body`]): the vitals dirty chip counts git-status
/// entries and links here, so uncommitted state the session-scoped
/// sources don't cover (pre-daemon dirt captured by the baseline, other
/// tools' edits) must still be listed instead of contradicting the chip.
///
/// When the live watcher covers exactly this (project_root, snapshot_dir),
/// the changed-key set comes from watcher state and only changed files are
/// read; otherwise (external session targets, watcher-less daemons,
/// momentary lock contention) the legacy full-tree scan runs.
pub(crate) fn handle_changes_list(
    snapshot_dir: &Path,
    baseline_dir: &Path,
    project_root: &Path,
    include_project_external_logs: bool,
    working_tree_root: Option<&Path>,
) -> String {
    let mut changes =
        changes_list_summaries_via_live_watcher(snapshot_dir, baseline_dir, project_root)
            .unwrap_or_else(|| changes_list_summaries_full_scan(baseline_dir, project_root));
    let existing_paths: HashSet<String> = changes
        .iter()
        .filter_map(|value| {
            value
                .get("path")
                .and_then(|path| path.as_str())
                .map(str::to_string)
        })
        .collect();
    for record in load_external_change_records(
        snapshot_dir,
        project_root,
        false,
        include_project_external_logs,
    ) {
        if !existing_paths.contains(&record.path) {
            changes.push(change_record_summary_json(&record));
        }
    }
    changes_list_body(changes, working_tree_root)
}

/// Legacy change-list body: read and hash every file under the project
/// root, plus every baseline file, and diff per key. Kept as the fallback
/// for targets the live watcher does not cover.
fn changes_list_summaries_full_scan(
    baseline_dir: &Path,
    project_root: &Path,
) -> Vec<serde_json::Value> {
    let baseline_manifest = load_baseline_manifest(baseline_dir);
    let baseline_paths = collect_baseline_text_paths(baseline_dir);
    let current_states = collect_current_change_states(project_root);
    let mut keys: HashSet<String> = baseline_manifest.keys().cloned().collect();
    keys.extend(baseline_paths);
    keys.extend(current_states.keys().cloned());

    let mut changes = Vec::new();
    let mut sorted_keys: Vec<String> = keys.into_iter().collect();
    sorted_keys.sort();
    for key in sorted_keys {
        if crate::file_watcher::should_ignore(Path::new(&key)) {
            continue;
        }
        if let Some(record) = compute_change_record(
            &key,
            baseline_dir,
            current_states.get(&key),
            &baseline_manifest,
            false,
        ) {
            changes.push(change_record_summary_json(&record));
        }
    }
    changes
}

/// Watcher-state fast path: `None` when no live watcher matches this
/// target, its lock is contended right now, or its live index is degraded
/// (notify not yet confirmed running, or a notify error) — the caller falls
/// back to the full scan, so correctness never depends on the fast path.
fn changes_list_summaries_via_live_watcher(
    snapshot_dir: &Path,
    baseline_dir: &Path,
    project_root: &Path,
) -> Option<Vec<serde_json::Value>> {
    let watcher = crate::file_watcher::live_watcher_for(project_root, snapshot_dir)?;
    // This runs on sync paths (HTTP handler inline, tunnel twin inside
    // spawn_blocking), so it must not await; try_lock keeps the fast path
    // opportunistic and contention falls back to the scan.
    let index = watcher.try_lock().ok()?.changes_index_snapshot()?;
    Some(changes_list_summaries_from_index(
        baseline_dir,
        project_root,
        &index,
    ))
}

/// Compute change-list summaries from a watcher index snapshot: the
/// changed-key set is derived by comparing baseline hashes against the
/// watcher's last-known content hashes (no tree walk), then only those
/// candidate files are read so each record — kind, line counts, unsupported
/// reasons — is computed from disk truth by the exact per-key logic the
/// full scan uses.
fn changes_list_summaries_from_index(
    baseline_dir: &Path,
    project_root: &Path,
    index: &crate::file_watcher::ChangesIndexSnapshot,
) -> Vec<serde_json::Value> {
    let mut candidates: Vec<&String> = Vec::new();
    let mut keys: HashSet<&String> = index.baseline_manifest.keys().collect();
    keys.extend(index.current_hashes.keys());
    for key in keys {
        let baseline_hash = index.baseline_manifest.get(key).map(|meta| &meta.hash);
        match (baseline_hash, index.current_hashes.get(key)) {
            (Some(baseline), Some(current)) if baseline == current => continue,
            _ => candidates.push(key),
        }
    }
    candidates.sort();

    let mut changes = Vec::new();
    for key in candidates {
        if crate::file_watcher::should_ignore(Path::new(key)) {
            continue;
        }
        let current = inspect_current_change_state(project_root, key);
        if let Some(record) = compute_change_record(
            key,
            baseline_dir,
            current.as_ref(),
            &index.baseline_manifest,
            false,
        ) {
            changes.push(change_record_summary_json(&record));
        }
    }
    changes
}

/// Return a unified diff for a single file. `git_root` is the
/// working-tree lane's checkout (the session's effective git-vitals
/// target) — the list lane hands out its dirty paths, so the detail
/// lane must resolve them against the same checkout.
pub(crate) fn handle_changes_file_diff(
    file_path: &str,
    snapshot_dir: &Path,
    baseline_dir: &Path,
    project_root: &Path,
    include_project_external_logs: bool,
    git_root: &Path,
) -> (&'static str, String) {
    let decoded = url_path_decode(file_path);
    // Reject path traversal.
    let rel = Path::new(&decoded);
    if rel.is_absolute() {
        if let Some(record) = load_external_change_records(
            snapshot_dir,
            project_root,
            true,
            include_project_external_logs,
        )
        .into_iter()
        .find(|record| record.path == decoded)
        {
            return ("200 OK", change_record_detail_json(&record).to_string());
        }
        return (
            "404 Not Found",
            serde_json::json!({"error": "no changes for path"}).to_string(),
        );
    }
    for component in rel.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return (
                "400 Bad Request",
                serde_json::json!({"error": "invalid path"}).to_string(),
            );
        }
    }
    if crate::file_watcher::should_ignore(rel) {
        return (
            "404 Not Found",
            serde_json::json!({"error": "no changes for path"}).to_string(),
        );
    }

    let baseline_path = baseline_dir.join(rel);
    let current_path = project_root.join(rel);

    // Verify existing resolved paths stay within their roots. Missing paths
    // are safe after the component check above; canonicalizing a missing
    // `baseline/<created-file>` path can otherwise mix `/tmp` and
    // `/private/tmp` spellings on macOS and reject valid created files.
    if baseline_path.exists() {
        if let (Ok(resolved_baseline), Ok(resolved_root)) =
            (baseline_path.canonicalize(), baseline_dir.canonicalize())
        {
            if !resolved_baseline.starts_with(&resolved_root) {
                return (
                    "400 Bad Request",
                    serde_json::json!({"error": "invalid path"}).to_string(),
                );
            }
        } else {
            return (
                "400 Bad Request",
                serde_json::json!({"error": "invalid path"}).to_string(),
            );
        }
    }
    if current_path.exists() {
        if let (Ok(resolved_current), Ok(resolved_root)) =
            (current_path.canonicalize(), project_root.canonicalize())
        {
            if !resolved_current.starts_with(&resolved_root) {
                return (
                    "400 Bad Request",
                    serde_json::json!({"error": "invalid path"}).to_string(),
                );
            }
        } else {
            return (
                "400 Bad Request",
                serde_json::json!({"error": "invalid path"}).to_string(),
            );
        }
    }

    let baseline_manifest = load_baseline_manifest(baseline_dir);
    let current = inspect_current_change_state(project_root, &decoded);

    match compute_change_record(
        &decoded,
        baseline_dir,
        current.as_ref(),
        &baseline_manifest,
        true,
    ) {
        Some(record) => ("200 OK", change_record_detail_json(&record).to_string()),
        None => {
            if let Some(record) = load_external_change_records(
                snapshot_dir,
                project_root,
                true,
                include_project_external_logs,
            )
            .into_iter()
            .find(|record| record.path == decoded)
            {
                return ("200 OK", change_record_detail_json(&record).to_string());
            }
            // Not a session-scoped change: serve the working-tree diff if
            // git lists the file as dirty (the state the vitals chip
            // counted) — the list lane's working-tree section hands out
            // exactly these paths, resolved against the same checkout.
            if let Some(record) = git_fallback_change_record_detail(git_root, &decoded) {
                return ("200 OK", change_record_detail_json(&record).to_string());
            }
            (
                "404 Not Found",
                serde_json::json!({"error": "no changes for path"}).to_string(),
            )
        }
    }
}

pub(crate) fn managed_context_query_session_id(request_line: &str) -> Option<String> {
    request_query_param(request_line, "backend_session_id")
        .or_else(|| request_query_param(request_line, "session_id"))
        .or_else(|| request_query_param(request_line, "session"))
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

pub(crate) fn managed_context_query_wrapper_session_id(request_line: &str) -> Option<String> {
    request_query_param(request_line, "intendant_session_id")
        .or_else(|| request_query_param(request_line, "wrapper_session_id"))
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

pub(crate) fn managed_context_safe_log_dir_id(id: &str) -> Option<String> {
    let id = id.trim();
    // Reject anything that isn't a plain single path component. `:` matters on
    // Windows, where `Path::join("C:")` (or `C:foo`) yields a drive-relative path
    // that escapes the logs dir; we also reject path separators, NUL, and the
    // `.`/`..` traversal components on every platform.
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains('/')
        || id.contains('\\')
        || id.contains(':')
        || id.contains('\0')
    {
        return None;
    }
    Some(id.to_string())
}

pub(crate) fn managed_context_named_log_dir(home: &Path, session_id: &str) -> Option<PathBuf> {
    let session_id = managed_context_safe_log_dir_id(session_id)?;
    let path = crate::platform::intendant_home_in(home)
        .join("logs")
        .join(session_id);
    path.is_dir().then_some(path)
}

pub(crate) fn managed_context_line_mentions_session(line: &str, session_id: &str) -> bool {
    if !line.contains(session_id) {
        return false;
    }
    if line.contains("\"session_identity\"")
        || line.contains("External agent thread:")
        || line.contains("Mode: external agent")
        || line.contains("\"backend_session_id\"")
    {
        return true;
    }
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .map(|value| {
            value.pointer("/data/session_id").and_then(|v| v.as_str()) == Some(session_id)
                || value
                    .pointer("/data/backend_session_id")
                    .and_then(|v| v.as_str())
                    == Some(session_id)
                || value
                    .get("message")
                    .and_then(|v| v.as_str())
                    .and_then(external_agent_thread_id_from_message)
                    .as_deref()
                    == Some(session_id)
        })
        .unwrap_or(false)
}

pub(crate) fn managed_context_trace_dirs_mention_session(log_dir: &Path, session_id: &str) -> bool {
    let trace_root = log_dir.join("model-request-traces");
    let Ok(entries) = std::fs::read_dir(trace_root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .map(|name| name.contains(session_id))
            .unwrap_or(false)
    })
}

pub(crate) fn managed_context_log_dir_mentions_session(log_dir: &Path, session_id: &str) -> bool {
    if log_dir.file_name().and_then(|name| name.to_str()) == Some(session_id) {
        return true;
    }
    if managed_context_trace_dirs_mention_session(log_dir, session_id) {
        return true;
    }
    let session_path = log_dir.join("session.jsonl");
    let Ok(file) = std::fs::File::open(session_path) else {
        return false;
    };
    let reader = std::io::BufReader::new(file);
    reader
        .lines()
        .map_while(Result::ok)
        .any(|line| managed_context_line_mentions_session(&line, session_id))
}

pub(crate) fn managed_context_candidate_log_dirs(
    home: &Path,
    active_log_dir: Option<&Path>,
    session_id: Option<&str>,
    wrapper_session_id: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen_dirs = HashSet::new();
    let mut push_dir = |path: PathBuf| {
        let key = std::fs::canonicalize(&path)
            .unwrap_or_else(|_| path.clone())
            .to_string_lossy()
            .to_string();
        if seen_dirs.insert(key) {
            dirs.push(path);
        }
    };

    if let Some(log_dir) = active_log_dir {
        push_dir(log_dir.to_path_buf());
    }
    if let Some(wrapper_session_id) = wrapper_session_id {
        if let Some(path) = managed_context_named_log_dir(home, wrapper_session_id) {
            push_dir(path);
            if session_id.is_none() || session_id == Some(wrapper_session_id) {
                return dirs;
            }
        }
    }
    if let Some(session_id) = session_id {
        if let Some(path) = managed_context_named_log_dir(home, session_id) {
            push_dir(path);
            if wrapper_session_id.is_none() || wrapper_session_id == Some(session_id) {
                return dirs;
            }
        }
        let logs_dir = crate::platform::intendant_home_in(home).join("logs");
        if let Ok(entries) = std::fs::read_dir(&logs_dir) {
            for entry in entries.flatten() {
                let log_dir = entry.path();
                if log_dir.is_dir()
                    && (managed_context_log_dir_mentions_session(&log_dir, session_id)
                        || crate::context_rewind::records_dir(&log_dir).is_dir())
                {
                    push_dir(log_dir);
                }
            }
        }
    }
    dirs
}

pub(crate) fn managed_context_backend_session_id_from_log_dir(log_dir: &Path) -> Option<String> {
    let session_path = log_dir.join("session.jsonl");
    let file = std::fs::File::open(session_path).ok()?;
    let reader = std::io::BufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value.get("event").and_then(|v| v.as_str()) == Some("session_identity") {
            if let Some(id) = value
                .get("data")
                .and_then(|data| data.get("backend_session_id"))
                .and_then(|v| v.as_str())
                .and_then(clean_external_thread_id)
            {
                return Some(id);
            }
        }
        if let Some(id) = value
            .get("message")
            .and_then(|v| v.as_str())
            .and_then(external_agent_thread_id_from_message)
        {
            return Some(id);
        }
    }
    None
}

pub(crate) fn managed_context_push_filter_session_id(
    filter_session_ids: &mut Vec<String>,
    id: Option<&str>,
) {
    let Some(id) = id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    if !filter_session_ids.iter().any(|existing| existing == id) {
        filter_session_ids.push(id.to_string());
    }
}

pub(crate) fn managed_context_extend_candidate_log_dirs(
    dirs: &mut Vec<PathBuf>,
    extra_dirs: Vec<PathBuf>,
) {
    let mut seen_dirs: HashSet<String> = dirs
        .iter()
        .map(|path| {
            std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.clone())
                .to_string_lossy()
                .to_string()
        })
        .collect();
    for path in extra_dirs {
        let key = std::fs::canonicalize(&path)
            .unwrap_or_else(|_| path.clone())
            .to_string_lossy()
            .to_string();
        if seen_dirs.insert(key) {
            dirs.push(path);
        }
    }
}

pub(crate) fn managed_context_record_matches_session(
    record: &crate::context_rewind::ContextRewindRecord,
    session_id: &str,
) -> bool {
    record.thread_id == session_id || record.session_id.as_deref() == Some(session_id)
}

pub(crate) fn managed_context_record_matches_any_session(
    record: &crate::context_rewind::ContextRewindRecord,
    session_ids: &[String],
) -> bool {
    session_ids
        .iter()
        .any(|session_id| managed_context_record_matches_session(record, session_id))
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ManagedContextAnchor {
    item_id: String,
    session_id: Option<String>,
    intendant_session_id: Option<String>,
    tool_name: String,
    preview: String,
    status: Option<String>,
    created_at: Option<String>,
    trace_path: String,
}

pub(crate) fn managed_context_anchor_timestamp(value: &serde_json::Value) -> Option<String> {
    value
        .get("wall_time_unix_ms")
        .and_then(|v| v.as_i64())
        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
        .map(|dt| dt.to_rfc3339())
}

pub(crate) fn managed_context_anchor_tool_name(payload: &serde_json::Value) -> String {
    payload
        .pointer("/summary/label")
        .and_then(|v| v.as_str())
        .or_else(|| payload.pointer("/kind/type").and_then(|v| v.as_str()))
        .unwrap_or("tool")
        .to_string()
}

pub(crate) fn managed_context_anchor_preview(payload: &serde_json::Value) -> String {
    payload
        .pointer("/summary/input_preview")
        .and_then(|v| v.as_str())
        .or_else(|| {
            payload
                .pointer("/summary/output_preview")
                .and_then(|v| v.as_str())
        })
        .map(|s| compact_text(s, 240))
        .unwrap_or_default()
}

pub(crate) fn managed_context_anchor_session_id(value: &serde_json::Value) -> Option<String> {
    value_str(value, "thread_id")
        .or_else(|| {
            value
                .pointer("/payload/thread_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .or_else(|| value_str(value, "rollout_id"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn managed_context_anchor_matches_session(
    anchor: &ManagedContextAnchor,
    session_id: &str,
) -> bool {
    anchor.session_id.as_deref() == Some(session_id)
        || anchor.intendant_session_id.as_deref() == Some(session_id)
}

/// Transport-neutral core of `GET /api/managed-context/anchors` (tunnel
/// twin `api_managed_context_anchors`): the deduped, capped anchor
/// catalog from the home-scoped candidate scan, under the canonical
/// json tail.
pub(crate) fn managed_context_anchors_response_from_home(
    request_line: &str,
    active_log_dir: Option<&Path>,
    home: &Path,
) -> ApiResponse {
    let session_id = managed_context_query_session_id(request_line);
    let wrapper_session_id = managed_context_query_wrapper_session_id(request_line);
    let filter_session_id = session_id.as_deref().or(wrapper_session_id.as_deref());
    let mut anchors = Vec::new();
    let mut seen_dirs = HashSet::new();

    let dirs = managed_context_candidate_log_dirs(
        home,
        active_log_dir,
        session_id.as_deref(),
        wrapper_session_id.as_deref(),
    );
    if !dirs.is_empty() {
        for log_dir in dirs {
            if let Err(err) = append_managed_context_anchors_from_dir(
                &mut anchors,
                &mut seen_dirs,
                &log_dir,
                filter_session_id,
            ) {
                return ApiResponse::json_error(
                    500,
                    format!("failed to read managed-context anchors: {err}"),
                );
            }
        }
    } else if active_log_dir.is_some() {
        // Active log was present but unreadable or raced with session teardown.
        return ApiResponse::json(200, JsonBody::Value(serde_json::json!({ "anchors": [] })));
    } else if session_id.is_none() && wrapper_session_id.is_none() {
        return ApiResponse::json_error(404, "managed-context anchors need an active session log");
    } else {
        let Some(log_dir) = active_log_dir else {
            anchors.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            return ApiResponse::json(
                200,
                JsonBody::Value(serde_json::json!({ "anchors": anchors })),
            );
        };
        if let Err(err) = append_managed_context_anchors_from_dir(
            &mut anchors,
            &mut seen_dirs,
            log_dir,
            filter_session_id,
        ) {
            return ApiResponse::json_error(
                500,
                format!("failed to read managed-context anchors: {err}"),
            );
        }
    }

    anchors.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let mut seen_items = HashSet::new();
    anchors.retain(|anchor| seen_items.insert(anchor.item_id.clone()));
    anchors.truncate(MANAGED_CONTEXT_ANCHOR_LIMIT);
    ApiResponse::json(
        200,
        JsonBody::Value(serde_json::json!({ "anchors": anchors })),
    )
}

pub(crate) fn append_managed_context_records_from_dir(
    records: &mut Vec<crate::context_rewind::ContextRewindRecord>,
    seen_dirs: &mut std::collections::HashSet<String>,
    log_dir: &Path,
    session_ids: &[String],
) -> std::io::Result<()> {
    let key = std::fs::canonicalize(log_dir)
        .unwrap_or_else(|_| log_dir.to_path_buf())
        .to_string_lossy()
        .to_string();
    if !seen_dirs.insert(key) {
        return Ok(());
    }
    let mut from_dir = crate::context_rewind::list_records(log_dir)?;
    if !session_ids.is_empty() {
        from_dir.retain(|record| managed_context_record_matches_any_session(record, session_ids));
    }
    records.extend(from_dir);
    Ok(())
}

pub(crate) fn append_managed_context_anchors_from_trace_file(
    anchors: &mut Vec<ManagedContextAnchor>,
    trace_path: &Path,
    intendant_session_id: Option<&str>,
    session_id: Option<&str>,
) -> std::io::Result<()> {
    let file = std::fs::File::open(trace_path)?;
    let reader = std::io::BufReader::new(file);
    let mut indexes: HashMap<String, usize> = HashMap::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(payload) = value.get("payload") else {
            continue;
        };
        match payload.get("type").and_then(|v| v.as_str()) {
            Some("tool_call_started") => {
                let Some(item_id) = value_str(payload, "tool_call_id")
                    .or_else(|| value_str(payload, "model_visible_call_id"))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let anchor = ManagedContextAnchor {
                    item_id: item_id.clone(),
                    session_id: managed_context_anchor_session_id(&value),
                    intendant_session_id: intendant_session_id.map(str::to_string),
                    tool_name: managed_context_anchor_tool_name(payload),
                    preview: managed_context_anchor_preview(payload),
                    status: None,
                    created_at: managed_context_anchor_timestamp(&value),
                    trace_path: trace_path.to_string_lossy().to_string(),
                };
                if let Some(session_id) = session_id {
                    if !managed_context_anchor_matches_session(&anchor, session_id) {
                        continue;
                    }
                }
                indexes.insert(item_id, anchors.len());
                anchors.push(anchor);
            }
            Some("tool_call_ended" | "tool_call_runtime_ended") => {
                let Some(item_id) = value_str(payload, "tool_call_id") else {
                    continue;
                };
                let Some(index) = indexes.get(item_id.trim()).copied() else {
                    continue;
                };
                if anchors[index].status.is_none() {
                    anchors[index].status = value_str(payload, "status");
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn append_managed_context_anchors_from_dir(
    anchors: &mut Vec<ManagedContextAnchor>,
    seen_dirs: &mut HashSet<String>,
    log_dir: &Path,
    session_id: Option<&str>,
) -> std::io::Result<()> {
    let key = std::fs::canonicalize(log_dir)
        .unwrap_or_else(|_| log_dir.to_path_buf())
        .to_string_lossy()
        .to_string();
    if !seen_dirs.insert(key) {
        return Ok(());
    }
    let intendant_session_id = log_dir.file_name().and_then(|name| name.to_str());
    let trace_root = log_dir.join("model-request-traces");
    for trace_path in collect_recent_files(
        &trace_root,
        "trace.jsonl",
        MANAGED_CONTEXT_ANCHOR_TRACE_LIMIT,
    ) {
        append_managed_context_anchors_from_trace_file(
            anchors,
            &trace_path,
            intendant_session_id,
            session_id,
        )?;
    }
    Ok(())
}

pub(crate) fn append_managed_context_fission_groups_from_dir(
    groups: &mut Vec<ManagedContextFissionGroup>,
    seen_dirs: &mut std::collections::HashSet<String>,
    log_dir: &Path,
    session_ids: &[String],
) -> std::io::Result<()> {
    let key = std::fs::canonicalize(log_dir)
        .unwrap_or_else(|_| log_dir.to_path_buf())
        .to_string_lossy()
        .to_string();
    if !seen_dirs.insert(key) {
        return Ok(());
    }
    // The session-filtered document reader applies the ledger's own
    // connected-component rule per session id; duplicate groups produced by
    // overlapping filter ids are deduplicated by `group_id` after the final
    // newest-first sort.
    let mut documents = Vec::new();
    if session_ids.is_empty() {
        if let Some(document) = crate::fission_ledger::read_fission_ledger_document(log_dir)? {
            documents.push(document);
        }
    } else {
        for session_id in session_ids {
            if let Some(document) = crate::fission_ledger::read_fission_ledger_document_for_session(
                log_dir, session_id,
            )? {
                documents.push(document);
            }
        }
    }
    for document in &documents {
        for group in &document.groups {
            groups.push(managed_context_fission_group_view(document, group));
        }
    }
    Ok(())
}

/// GET /api/session/current/history — returns serialized `History` JSON.
///
/// The response is the timeline view every consumer actually reads:
/// `current_head_id`, `next_id`, and per round `id` / `parent_id` /
/// `summary` / `timestamp_unix` / `files_changed` / `turn_count` /
/// `native_message_count` (plus abandoned branches of the same shape). The
/// per-round path→hash rollback maps (`files_at_end` / `all_files_at_end`)
/// are no longer serialized — they made a long session's response grow to
/// tens of MB while no client read them; they remain on disk in the
/// session's `file_snapshots/rounds/round_{id}/manifest.json`.
pub(crate) async fn handle_history_get(
    file_watcher: Option<&crate::file_watcher::SharedFileWatcher>,
) -> (&'static str, String) {
    let Some(fw) = file_watcher else {
        return (
            "503 Service Unavailable",
            serde_json::json!({"error": "file watcher not active"}).to_string(),
        );
    };
    // Clone the (slim) history under the lock, serialize outside it, so a
    // large timeline never stalls event processing behind serialization.
    let history = fw.lock().await.history().clone();
    let body = serde_json::to_string(&history).unwrap_or_else(|_| "{}".to_string());
    ("200 OK", body)
}

/// Targeted conversation rollback for a supervised session (additive
/// shape on `POST /api/session/current/rollback`): body carries
/// `session_id` + `round_id` (the session's round number as broadcast by
/// its `round_complete` events) + `revert_conversation: true`. The
/// session's parked drain resolves the round from its own ledger and
/// truncates; delivery is drain-time and the dashboard observes
/// `ConversationRolledBack` for completion, exactly like the legacy
/// current-session path. The file half stays legacy-only — per-session
/// file rollback needs per-root watchers that don't exist yet.
fn handle_targeted_conversation_rollback(
    body_text: &str,
    session_id: String,
    bus: &EventBus,
) -> (&'static str, String) {
    let parsed: serde_json::Value = match serde_json::from_str(body_text) {
        Ok(v) => v,
        Err(e) => {
            return (
                "400 Bad Request",
                serde_json::json!({"error": format!("invalid body: {}", e)}).to_string(),
            );
        }
    };
    let Some(round_id) = parsed.get("round_id").and_then(|v| v.as_u64()) else {
        return (
            "400 Bad Request",
            serde_json::json!({"error": "missing round_id"}).to_string(),
        );
    };
    let revert_files = parsed
        .get("revert_files")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let revert_conversation = parsed
        .get("revert_conversation")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if revert_files {
        return (
            "400 Bad Request",
            serde_json::json!({
                "error": "revert_files is not supported for a targeted session; \
                 pass revert_files: false"
            })
            .to_string(),
        );
    }
    if !revert_conversation {
        return (
            "400 Bad Request",
            serde_json::json!({"error": "targeted rollback requires revert_conversation: true"})
                .to_string(),
        );
    }
    bus.send(AppEvent::ConversationRollbackRequested {
        session_id: Some(session_id.clone()),
        round_id,
        target_native_message_count: None,
        turns_to_drop: 0,
    });
    (
        "200 OK",
        serde_json::json!({
            "to_round_id": round_id,
            "files_reverted": 0,
            "session_id": session_id,
            "conversation": "requested",
        })
        .to_string(),
    )
}

/// POST /api/session/current/rollback — body:
/// ```json
/// { "round_id": N,
///   "revert_files": true,          // default true (backward-compat)
///   "revert_conversation": false   // default false
/// }
/// ```
///
/// Each boolean is independent. When both are false the endpoint is a
/// validation-only no-op (returns 400). Existing callers passing only
/// `round_id` get a file-only revert, matching prior behavior.
///
/// `revert_conversation` emits an `AppEvent::ConversationRollbackRequested`
/// on the shared bus. The active agent loop subscribes and either
/// truncates its native `Conversation` (native path), issues
/// `thread/rollback` (Codex), or shuts down and re-initializes
/// (session-reset for Claude Code / Gemini). A matching
/// `AppEvent::ConversationRolledBack` is emitted when the work
/// completes. The HTTP response does not wait for that completion —
/// the dashboard observes the event stream.
pub(crate) async fn handle_history_rollback(
    body_text: &str,
    file_watcher: Option<&crate::file_watcher::SharedFileWatcher>,
    agent_state: Option<&Arc<Mutex<AgentStateSnapshot>>>,
    bus: &EventBus,
) -> (&'static str, String) {
    // Targeted shape: roll back a SUPERVISED session's conversation
    // (see handle_targeted_conversation_rollback). Peeked
    // non-destructively so every historical request (no session_id)
    // keeps its exact guard order and transcripts (golden-pinned:
    // watcher-less daemons answer 503 before body validation).
    let targeted_session: Option<String> = serde_json::from_str::<serde_json::Value>(body_text)
        .ok()
        .and_then(|v| {
            v.get("session_id")
                .and_then(|id| id.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        });
    if let Some(session_id) = targeted_session {
        return handle_targeted_conversation_rollback(body_text, session_id, bus);
    }

    let Some(fw) = file_watcher else {
        return (
            "503 Service Unavailable",
            serde_json::json!({"error": "file watcher not active"}).to_string(),
        );
    };
    if let Err((status, body)) = ensure_idle(agent_state) {
        return (status, body);
    }
    let parsed: serde_json::Value = match serde_json::from_str(body_text) {
        Ok(v) => v,
        Err(e) => {
            return (
                "400 Bad Request",
                serde_json::json!({"error": format!("invalid body: {}", e)}).to_string(),
            );
        }
    };
    let round_id = match parsed.get("round_id").and_then(|v| v.as_u64()) {
        Some(id) => id,
        None => {
            return (
                "400 Bad Request",
                serde_json::json!({"error": "missing round_id"}).to_string(),
            );
        }
    };
    // Backward-compat: old callers pass only `round_id` and expect a
    // file-only revert. New callers supply both flags.
    let revert_files = parsed
        .get("revert_files")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let revert_conversation = parsed
        .get("revert_conversation")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if !revert_files && !revert_conversation {
        return (
            "400 Bad Request",
            serde_json::json!({
                "error": "at least one of revert_files / revert_conversation must be true"
            })
            .to_string(),
        );
    }

    // Resolve conversation-rollback parameters before we mutate any
    // state so a downstream failure doesn't leave files half-reverted
    // with no event emitted. Reading the history requires the same
    // mutex the rollback writes use, so we briefly acquire and release.
    let conv_params: Option<(Option<u32>, u32)> = if revert_conversation {
        let w = fw.lock().await;
        let hist = w.history();
        let target_idx = hist.rounds.iter().position(|r| r.id == round_id);
        let head_idx = hist
            .current_head_id
            .and_then(|hid| hist.rounds.iter().position(|r| r.id == hid));
        match (target_idx, head_idx) {
            (Some(t), Some(h)) => {
                // Compute turns to drop from the head turn-count sum
                // between (t, h]. This matches Codex's `numTurns`
                // semantics: the number of turns we want to undo.
                let turns_to_drop: u32 = if t < h {
                    hist.rounds[t + 1..=h]
                        .iter()
                        .map(|r| r.turn_count.unwrap_or(0))
                        .sum()
                } else {
                    0
                };
                let target_msg_count = hist.rounds[t].native_message_count;
                Some((target_msg_count, turns_to_drop))
            }
            (Some(_), None) => {
                // No head — rolling back with no active position is a
                // pure file-state restore; nothing to drop from the
                // conversation side.
                Some((hist.rounds[target_idx.unwrap()].native_message_count, 0))
            }
            _ => {
                return (
                    "400 Bad Request",
                    serde_json::json!({"error": format!(
                        "round {} not found in active history", round_id
                    )})
                    .to_string(),
                );
            }
        }
    } else {
        None
    };

    // File rollback (may fail for reasons unrelated to the conversation
    // side; bail out before emitting the conversation event so both
    // halves stay consistent from the user's perspective).
    let file_result_json = if revert_files {
        let mut w = fw.lock().await;
        match w.rollback(round_id) {
            Ok(res) => serde_json::json!({
                "to_round_id": res.to_round_id,
                "files_reverted": res.files_reverted,
            }),
            Err(e) => {
                return (
                    "400 Bad Request",
                    serde_json::json!({"error": e.to_string()}).to_string(),
                );
            }
        }
    } else {
        serde_json::json!({ "to_round_id": round_id, "files_reverted": 0 })
    };

    // Dispatch the conversation-rollback event; the agent loop picks it
    // up and emits `ConversationRolledBack` when done.
    if let Some((target_msg_count, turns_to_drop)) = conv_params {
        bus.send(AppEvent::ConversationRollbackRequested {
            session_id: None,
            round_id,
            target_native_message_count: target_msg_count,
            turns_to_drop,
        });
    }

    (
        "200 OK",
        serde_json::json!({
            "to_round_id": file_result_json["to_round_id"],
            "files_reverted": file_result_json["files_reverted"],
            "revert_files": revert_files,
            "revert_conversation": revert_conversation,
        })
        .to_string(),
    )
}

/// POST /api/session/current/redo — no body. Advances `current_head_id`.
pub(crate) async fn handle_history_redo(
    file_watcher: Option<&crate::file_watcher::SharedFileWatcher>,
    agent_state: Option<&Arc<Mutex<AgentStateSnapshot>>>,
) -> (&'static str, String) {
    let Some(fw) = file_watcher else {
        return (
            "503 Service Unavailable",
            serde_json::json!({"error": "file watcher not active"}).to_string(),
        );
    };
    if let Err((status, body)) = ensure_idle(agent_state) {
        return (status, body);
    }
    let mut w = fw.lock().await;
    match w.redo() {
        Ok(res) => (
            "200 OK",
            serde_json::json!({
                "to_round_id": res.to_round_id,
                "files_reverted": res.files_reverted,
            })
            .to_string(),
        ),
        Err(e) => (
            "400 Bad Request",
            serde_json::json!({"error": e.to_string()}).to_string(),
        ),
    }
}

/// POST /api/session/current/prune — drop abandoned branches and GC orphaned
/// content-addressed blobs.
pub(crate) async fn handle_history_prune(
    file_watcher: Option<&crate::file_watcher::SharedFileWatcher>,
) -> (&'static str, String) {
    let Some(fw) = file_watcher else {
        return (
            "503 Service Unavailable",
            serde_json::json!({"error": "file watcher not active"}).to_string(),
        );
    };
    let mut w = fw.lock().await;
    match w.prune_abandoned() {
        Ok(res) => (
            "200 OK",
            serde_json::json!({
                "branches_removed": res.branches_removed,
                "bytes_freed": res.bytes_freed,
            })
            .to_string(),
        ),
        Err(e) => (
            "500 Internal Server Error",
            serde_json::json!({"error": e.to_string()}).to_string(),
        ),
    }
}

/// Transport-neutral core of `GET /api/session/current/changes[/…]`
/// (tunnel twin `api_session_current_changes`): the change list / one
/// file's unified diff under the session json tail. The request line
/// arrives transport-decoded — HTTP passes it verbatim, the tunnel
/// synthesizes it from its path/query params. The transport edge also
/// resolves the daemon's published git-vitals registry, so the
/// working-tree lane lists the checkout the target session's dirty chip
/// is actually probing.
pub(crate) fn session_current_changes_api_response(
    request_line: &str,
    snapshot_dir: Option<&Path>,
    project_root: Option<&Path>,
    home: &Path,
) -> ApiResponse {
    let (status, body) = handle_changes_request_for_home(
        request_line,
        snapshot_dir,
        project_root,
        home,
        crate::session_vitals::published_git_vitals_targets(),
    );
    session_json_response(status_line_code(status), body)
}

pub(crate) async fn handle_session_current_changes(
    stream: DemuxStream,
    request_line: &str,
    project_root_for_changes: Option<PathBuf>,
    snapshot_dir: Option<PathBuf>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // File change tracking endpoints:
    //   GET /api/session/current/changes        — list all changed files
    //   GET /api/session/current/changes/{path} — unified diff for one file
    let response = session_current_changes_api_response(
        request_line,
        snapshot_dir.as_deref(),
        project_root_for_changes.as_deref(),
        &crate::platform::home_dir(),
    );
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `GET /api/session/current/history` (tunnel
/// twin `api_session_current_history`): the serialized rewind History —
/// or the 503 watcher-absent shape — under the session json tail.
pub(crate) async fn current_history_api_response(
    file_watcher: Option<&crate::file_watcher::SharedFileWatcher>,
) -> ApiResponse {
    let (status, body) = handle_history_get(file_watcher).await;
    session_json_response(status_line_code(status), body)
}

pub(crate) async fn handle_current_history(
    stream: DemuxStream,
    file_watcher: Option<crate::file_watcher::SharedFileWatcher>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // GET /api/session/current/history — serialized History.
    let response = current_history_api_response(file_watcher.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `POST /api/session/current/rollback`
/// (tunnel twin `api_session_current_rollback`): the shared rollback
/// core — validation, file revert, conversation-rollback event — under
/// the session json tail.
pub(crate) async fn current_rollback_api_response(
    body_text: &str,
    file_watcher: Option<&crate::file_watcher::SharedFileWatcher>,
    agent_state: Option<&Arc<Mutex<AgentStateSnapshot>>>,
    bus: &EventBus,
) -> ApiResponse {
    let (status, body) = handle_history_rollback(body_text, file_watcher, agent_state, bus).await;
    session_json_response(status_line_code(status), body)
}

pub(crate) async fn handle_current_rollback(
    stream: DemuxStream,
    body_text: String,
    bus: EventBus,
    query_ctx: Option<WebQueryCtx>,
    file_watcher: Option<crate::file_watcher::SharedFileWatcher>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // POST /api/session/current/rollback body:
    //   {"round_id": N,
    //    "revert_files": bool (default true),
    //    "revert_conversation": bool (default false)}
    let agent_state = query_ctx.as_ref().map(|ctx| ctx.agent_state.clone());
    let response = current_rollback_api_response(
        &body_text,
        file_watcher.as_ref(),
        agent_state.as_ref(),
        &bus,
    )
    .await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `POST /api/session/current/redo` (tunnel
/// twin `api_session_current_redo`), under the session json tail.
pub(crate) async fn current_redo_api_response(
    file_watcher: Option<&crate::file_watcher::SharedFileWatcher>,
    agent_state: Option<&Arc<Mutex<AgentStateSnapshot>>>,
) -> ApiResponse {
    let (status, body) = handle_history_redo(file_watcher, agent_state).await;
    session_json_response(status_line_code(status), body)
}

pub(crate) async fn handle_current_redo(
    stream: DemuxStream,
    query_ctx: Option<WebQueryCtx>,
    file_watcher: Option<crate::file_watcher::SharedFileWatcher>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // POST /api/session/current/redo — no body required (dispatch
    // drains any body sent anyway).
    let agent_state = query_ctx.as_ref().map(|ctx| ctx.agent_state.clone());
    let response = current_redo_api_response(file_watcher.as_ref(), agent_state.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `POST /api/session/current/prune` (tunnel
/// twin `api_session_current_prune`), under the session json tail.
pub(crate) async fn current_prune_api_response(
    file_watcher: Option<&crate::file_watcher::SharedFileWatcher>,
) -> ApiResponse {
    let (status, body) = handle_history_prune(file_watcher).await;
    session_json_response(status_line_code(status), body)
}

pub(crate) async fn handle_current_prune(
    stream: DemuxStream,
    file_watcher: Option<crate::file_watcher::SharedFileWatcher>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // POST /api/session/current/prune — no body required (dispatch
    // drains any body sent anyway).
    let response = current_prune_api_response(file_watcher.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_current_agent_output(
    stream: DemuxStream,
    body_text: String,
    query_ctx: Option<WebQueryCtx>,
    session_log: Option<Arc<Mutex<crate::session_log::SessionLog>>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let log_dir = current_session_log_dir(session_log.as_ref(), query_ctx.as_ref());
    let response = match log_dir {
        // The transport edge resolves the real home for the fallback
        // sweep — only when there is an active log to serve from. On the
        // blocking pool: this reads and filters the full session log (plus
        // the bounded store sweep on a miss), which stalled a gateway
        // worker per fetch when run inline.
        Some(dir) => {
            let home = crate::platform::home_dir();
            tokio::task::spawn_blocking(move || {
                current_agent_output_api_response(&home, &body_text, &dir)
            })
            .await
            .unwrap_or_else(|e| session_json_error(500, &format!("agent output task failed: {e}")))
        }
        None => session_json_error(404, "no active session log"),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `GET /api/sessions` (tunnel twin
/// `api_sessions`; the hot list path — `PreSerialized` keeps it
/// allocation-identical, risk R8). Params arrive transport-decoded; the
/// composition below is the row's semantics: the ids filter wins, then
/// the limit truncation, then the usage projection. Answers 200 under
/// the session json tail; the row's fleet-or-loopback CORS posture
/// echoes allowlisted sibling-dashboard origins at render time so the
/// multi-host Stats tab can fetch sibling daemons' session lists for
/// its "All Sessions" / "Disk Usage" cards (the retired baked wildcard
/// let ANY page do that).
pub(crate) fn sessions_list_api_response(
    home: &Path,
    ids_filter: Option<Vec<String>>,
    limit: Option<usize>,
    usage_view: bool,
) -> ApiResponse {
    // The limit/usage projections of a cached body are cached alongside
    // it (keyed by its generation): re-parsing + re-serializing the full
    // multi-megabyte list per request was measurably hot. The ids path
    // keeps direct computation — its bodies are small and id-dependent.
    // The body stays a shared Arc from the cache through the projection
    // to the response (`JsonBody::Shared`), so serving a cache hit never
    // copies the multi-hundred-KB list text.
    let (body, generation) = match ids_filter {
        Some(ids) => (
            Arc::<str>::from(cached_list_sessions_for_ids(home, &ids)),
            None,
        ),
        None => match limit {
            Some(limit) => cached_list_sessions_with_limit_and_generation(limit),
            None => cached_list_sessions_with_generation(),
        },
    };
    let body = projected_session_list_body(generation, body, limit, usage_view);
    ApiResponse::json(200, JsonBody::Shared(body))
}

pub(crate) async fn handle_sessions_list(
    stream: DemuxStream,
    request_line: &str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let ids_filter = session_ids_filter_from_request(request_line);
    let limit = session_list_limit_from_request(request_line);
    let usage_view = session_list_usage_view_from_request(request_line);
    let home = crate::platform::home_dir();
    let response = match tokio::task::spawn_blocking(move || {
        sessions_list_api_response(&home, ids_filter, limit, usage_view)
    })
    .await
    {
        Ok(response) => response,
        Err(e) => session_json_response(
            200,
            serde_json::json!({
                "error": format!("session list task failed: {e}")
            })
            .to_string(),
        ),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of session deletion (all five HTTP wire
/// shapes; tunnel twin `api_session_delete`): the bare-id policy, target
/// resolution, and store removal live in `delete_session_data`, under
/// the canonical json tail (the delete tail's historical extra was a
/// leading wildcard CORS header, now retired with the rest of the
/// family's baked wildcards).
pub(crate) fn session_delete_api_response(
    home: &Path,
    session_id: &str,
    target: &str,
) -> ApiResponse {
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(delete_session_data(home, session_id, target)),
    )
}

pub(crate) async fn handle_session_delete(
    stream: DemuxStream,
    request_line: &str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Transport edge: resolve the real home once; the golden transcripts
    // drive the `_from_home` variant with an injected temp home.
    handle_session_delete_from_home(
        stream,
        request_line,
        cors,
        fleet_origin,
        &crate::platform::home_dir(),
    )
    .await;
}

pub(crate) async fn handle_session_delete_from_home(
    stream: DemuxStream,
    request_line: &str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
    home: &Path,
) {
    // DELETE /api/session/{id}[/{target}]  (native DELETE)
    // POST  /api/session/{id}/delete[/{target}]  (WKWebView fallback)
    let rest = request_line
        .split("/api/session/")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or("");
    let rest_parts: Vec<&str> = rest
        .split('/')
        .filter(|s| !s.is_empty() && *s != "delete")
        .collect();
    let session_id = rest_parts.first().copied().unwrap_or("");
    let target = rest_parts.get(1).copied().unwrap_or("session");
    let response = session_delete_api_response(home, session_id, target);
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_session_agent_output(
    stream: DemuxStream,
    body_text: String,
    request_line: &str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Transport edge: resolve the real home once; the golden transcripts
    // drive the `_from_home` variant with an injected temp home.
    handle_session_agent_output_from_home(
        stream,
        body_text,
        request_line,
        cors,
        fleet_origin,
        &crate::platform::home_dir(),
    )
    .await;
}

pub(crate) async fn handle_session_agent_output_from_home(
    stream: DemuxStream,
    body_text: String,
    request_line: &str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
    home: &Path,
) {
    let rest = request_line
        .split("/api/session/")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or("");
    let path = rest.split('?').next().unwrap_or(rest);
    let rest_parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let session_id = rest_parts.first().copied().unwrap_or("").to_string();
    let is_agent_output_route = rest_parts.get(1).copied() == Some("agent-output");
    let source = query_param(request_line, "source").unwrap_or_else(|| "intendant".to_string());
    let response = if is_agent_output_route {
        // Same blocking-pool treatment as the /current twin: the lookup
        // reads and filters full session logs (native path) or external
        // transcripts, which stalled a gateway worker when run inline.
        let home = home.to_path_buf();
        tokio::task::spawn_blocking(move || {
            session_agent_output_api_response(&home, &body_text, &session_id, &source)
        })
        .await
        .unwrap_or_else(|e| session_json_error(500, &format!("agent output task failed: {e}")))
    } else {
        session_json_error(404, "unknown session output route")
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_session_sub_router(
    stream: DemuxStream,
    request_line: &str,
    session_log: Option<Arc<Mutex<crate::session_log::SessionLog>>>,
    query_ctx: Option<WebQueryCtx>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Transport edge: resolve the real home once; the golden transcripts
    // drive the `_from_home` variant with an injected temp home.
    handle_session_sub_router_from_home(
        stream,
        request_line,
        session_log,
        query_ctx,
        cors,
        fleet_origin,
        &crate::platform::home_dir(),
    )
    .await;
}

pub(crate) async fn handle_session_sub_router_from_home(
    mut stream: DemuxStream,
    request_line: &str,
    session_log: Option<Arc<Mutex<crate::session_log::SessionLog>>>,
    query_ctx: Option<WebQueryCtx>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
    home: &Path,
) {
    use tokio::io::AsyncWriteExt;
    // Every write below — the ApiResponse renders AND the hand-rolled
    // segment/frame/text shapes — funnels through the row's declared
    // posture, so a future baked ACAO cannot bypass the CORS sanitizer
    // (`apply_cors_posture` is authoritative; see its docs).
    let posture_bytes =
        |http: HttpResponse| apply_cors_posture(http, cors, fleet_origin).into_bytes();
    // Extract the rest after /api/session/ and split into parts
    let rest = request_line
        .split("/api/session/")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or("");
    let rest_parts: Vec<&str> = rest.split('/').collect();

    let route_name = rest_parts
        .get(1)
        .map(|part| part.split('?').next().unwrap_or(part))
        .unwrap_or("");

    if rest_parts.len() >= 2 && route_name == "context-snapshot" {
        // GET /api/session/{id}/context-snapshot?file=...
        // Replays exactly one archived context snapshot
        // on demand so historical session replay can stay
        // lightweight by default.
        let raw_id = rest_parts[0];
        let session_id = raw_id.split('?').next().unwrap_or(raw_id);
        let source = query_param(request_line, "source").unwrap_or_else(|| "intendant".to_string());
        // Historical HTTP precedence: the bare-id check answers before
        // the selector decode (the tunnel's transport-owned decode keeps
        // its own historical index-error-first order).
        let response = if !session_lookup_id_is_safe(session_id) {
            ApiResponse::json_error(400, "invalid session id")
        } else {
            match context_snapshot_selector_parts_from_request(request_line) {
                Ok((file, request_id, request_index, ts)) => session_context_snapshot_api_response(
                    home,
                    session_id,
                    &source,
                    file,
                    request_id,
                    request_index,
                    ts,
                ),
                Err(error) => ApiResponse::json_error(400, error),
            }
        };
        let bytes = api_response_http_bytes(response, cors, fleet_origin);
        let _ = stream.write_all(&bytes).await;
    } else if rest_parts.len() >= 2 && route_name == "recordings" {
        // Session recording sub-routes: /api/session/{id}/recordings[/...]
        let session_id = rest_parts[0];
        let rec_rest = &rest_parts[2..]; // parts after "recordings"

        if !session_lookup_id_is_safe(session_id) {
            let response = posture_bytes(upload_error_response(
                "400 Bad Request",
                "invalid session id",
            ));
            let _ = stream.write_all(&response).await;
        } else if rec_rest.len() == 2
            && (rec_rest[1] == "segments" || rec_rest[1] == "playlist.m3u8")
        {
            // GET /api/session/{id}/recordings/{stream}/{segments|playlist.m3u8}
            // — the tunnel twin's listing-asset vocabulary, resolved
            // through the shared content core.
            let response = session_recording_listing_asset_api_response(
                home,
                session_id,
                rec_rest[0],
                rec_rest[1],
            );
            let bytes = api_response_http_bytes(response, cors, fleet_origin);
            let _ = stream.write_all(&bytes).await;
        } else if rec_rest.len() == 2 {
            // GET /api/session/{id}/recordings/{stream}/{filename}
            let stream_name = rec_rest[0];
            let filename = rec_rest[1];
            let valid = filename.starts_with("seg_")
                && (filename.ends_with(".mp4") || filename.ends_with(".ts"))
                && filename.len() < 30
                && !filename.contains("..");
            if valid {
                let seg_ct = if filename.ends_with(".ts") {
                    "video/mp2t"
                } else {
                    "video/mp4"
                };
                let seg_path = resolve_bare_session_dir_from_home(home, session_id)
                    .map(|d| d.join("recordings").join(stream_name).join(filename));
                if let Some(path) = seg_path.filter(|p| p.exists()) {
                    match tokio::fs::read(&path).await {
                        Ok(data) => {
                            let header = posture_bytes(
                                HttpResponse::new("200 OK")
                                    .header("Content-Type", seg_ct)
                                    .header("Content-Length", data.len().to_string())
                                    .header("Cache-Control", "public, max-age=3600")
                                    .header("Connection", "close"),
                            );
                            let _ = stream.write_all(&header).await;
                            let _ = stream.write_all(&data).await;
                        }
                        Err(_) => {
                            let body = "Failed to read segment";
                            let response = posture_bytes(
                                HttpResponse::with_content(
                                    "500 Internal Server Error",
                                    "text/plain",
                                    body,
                                )
                                .header("Connection", "close"),
                            );
                            let _ = stream.write_all(&response).await;
                        }
                    }
                } else {
                    let body = "Segment not found";
                    let response = posture_bytes(
                        HttpResponse::with_content("404 Not Found", "text/plain", body)
                            .header("Connection", "close"),
                    );
                    let _ = stream.write_all(&response).await;
                }
            } else {
                let body = "Invalid filename";
                let response = posture_bytes(
                    HttpResponse::with_content("400 Bad Request", "text/plain", body)
                        .header("Connection", "close"),
                );
                let _ = stream.write_all(&response).await;
            }
        } else {
            // GET /api/session/{id}/recordings — list streams
            let response = session_recordings_api_response(home, session_id);
            let bytes = api_response_http_bytes(response, cors, fleet_origin);
            let _ = stream.write_all(&bytes).await;
        }
    } else if rest_parts.len() >= 2 && route_name == "report" {
        // GET /api/session/{id}/report — download a zip of
        // the current session's text artifacts for sharing
        // with the dev. Pass id="current" to target the
        // live daemon's own session via WebQueryCtx.
        let session_id = rest_parts[0];
        let response = match session_report_zip_for_request(
            home,
            session_id,
            session_log.as_ref(),
            query_ctx.as_ref(),
        ) {
            Ok(report) => session_report_api_response(report),
            // Per-lane error framing, historical: the id-policy failure
            // answers json under the session json tail; the resolution and
            // build failures answer text/plain.
            Err(SessionReportZipError::InvalidSessionId) => {
                session_json_error(400, "invalid session id")
            }
            Err(SessionReportZipError::NotFound) => {
                session_text_plain_response(404, "Session not found".to_string())
            }
            Err(SessionReportZipError::Build(e)) => {
                session_text_plain_response(500, format!("Failed to build report: {}", e))
            }
        };
        let bytes = api_response_http_bytes(response, cors, fleet_origin);
        let _ = stream.write_all(&bytes).await;
    } else if rest_parts.len() >= 2 && route_name == "frames" {
        // Session frame sub-routes: /api/session/{id}/frames[/{filename}]
        use tokio::io::AsyncWriteExt;
        let session_id = rest_parts[0];
        let frame_rest = &rest_parts[2..];

        if !session_lookup_id_is_safe(session_id) {
            let response = posture_bytes(upload_error_response(
                "400 Bad Request",
                "invalid session id",
            ));
            let _ = stream.write_all(&response).await;
        } else if frame_rest.len() == 1 {
            // GET /api/session/{id}/frames/{filename}
            let filename = frame_rest[0];
            let valid = (filename.ends_with(".jpg") || filename.ends_with(".png"))
                && filename.len() < 80
                && !filename.contains("..");
            if valid {
                let ct = if filename.ends_with(".png") {
                    "image/png"
                } else {
                    "image/jpeg"
                };
                let frame_path = resolve_bare_session_dir_from_home(home, session_id)
                    .map(|d| d.join("frames").join(filename));
                if let Some(path) = frame_path.filter(|p| p.exists()) {
                    match tokio::fs::read(&path).await {
                        Ok(data) => {
                            let header = posture_bytes(
                                HttpResponse::new("200 OK")
                                    .header("Content-Type", ct)
                                    .header("Content-Length", data.len().to_string())
                                    .header("Cache-Control", "public, max-age=3600")
                                    .header("Connection", "close"),
                            );
                            let _ = stream.write_all(&header).await;
                            let _ = stream.write_all(&data).await;
                        }
                        Err(_) => {
                            let body = "Failed to read frame";
                            let response = posture_bytes(
                                HttpResponse::with_content(
                                    "500 Internal Server Error",
                                    "text/plain",
                                    body,
                                )
                                .header("Connection", "close"),
                            );
                            let _ = stream.write_all(&response).await;
                        }
                    }
                } else {
                    let body = "Frame not found";
                    let response = posture_bytes(
                        HttpResponse::with_content("404 Not Found", "text/plain", body)
                            .header("Connection", "close"),
                    );
                    let _ = stream.write_all(&response).await;
                }
            } else {
                let body = "Invalid filename";
                let response = posture_bytes(
                    HttpResponse::with_content("400 Bad Request", "text/plain", body)
                        .header("Connection", "close"),
                );
                let _ = stream.write_all(&response).await;
            }
        } else {
            // GET /api/session/{id}/frames — list frame filenames
            let body =
                if let Some(session_dir) = resolve_bare_session_dir_from_home(home, session_id) {
                    let frames_dir = session_dir.join("frames");
                    let mut names: Vec<String> = Vec::new();
                    if frames_dir.is_dir() {
                        if let Ok(entries) = std::fs::read_dir(&frames_dir) {
                            for e in entries.flatten() {
                                let n = e.file_name().to_string_lossy().to_string();
                                if n.ends_with(".jpg") || n.ends_with(".png") {
                                    names.push(n);
                                }
                            }
                        }
                        names.sort();
                    }
                    serde_json::to_string(&names).unwrap_or("[]".to_string())
                } else {
                    "[]".to_string()
                };
            let response = posture_bytes(
                HttpResponse::with_content("200 OK", "application/json", body)
                    .header("Cache-Control", "no-cache")
                    .header("Connection", "close"),
            );
            let _ = stream.write_all(&response).await;
        }
    } else {
        // GET /api/session/{id} — session detail
        let raw_id = rest_parts[0];
        let session_id = raw_id.split('?').next().unwrap_or(raw_id);
        let source = query_param(request_line, "source").unwrap_or_else(|| "intendant".to_string());
        let entry_limit = session_detail_entry_limit_from_request(request_line);
        let entry_before = session_detail_before_from_request(request_line);
        let locate = query_param(request_line, "locate");
        let session_id_owned = session_id.to_string();
        let home = home.to_path_buf();
        let response = match tokio::task::spawn_blocking(move || {
            session_detail_api_response(
                &home,
                &session_id_owned,
                &source,
                entry_limit,
                entry_before,
                locate.as_deref(),
            )
        })
        .await
        {
            Ok(response) => response,
            // Historical shape: a failed detail task answers 200 with the
            // error body (the status mapping only knows "not found").
            Err(e) => ApiResponse::json(
                200,
                JsonBody::PreSerialized(
                    serde_json::json!({
                        "error": format!("session detail task failed: {e}")
                    })
                    .to_string(),
                ),
            ),
        };
        let bytes = api_response_http_bytes(response, cors, fleet_origin);
        let _ = stream.write_all(&bytes).await;
    }
    finalize_http_stream(&mut stream).await;
}

/// Transport-neutral core of session detail (`GET /api/session/{id}`,
/// tunnel twin `api_session_detail`): the bare-id policy check (the raw,
/// untrimmed id — the HTTP lane's historical strictness; the tunnel
/// trims before delegating), then the paged replay body with its
/// historical status mapping (404 only for "session not found").
///
/// `locate` is the optional anchored-read parameter (message-search plan
/// §7, C2): a serialized [`crate::message_search::Locator`] — raw JSON or
/// base64url of it (`session_catalog::parse_locate_param`). A malformed
/// value is a 400 like any bad parameter; a well-formed locator that no
/// longer resolves degrades typed inside the 200 body (`locate.state` =
/// `stale`/`unavailable`) so the dashboard can open the detail view
/// unanchored and say why.
pub(crate) fn session_detail_api_response(
    home: &Path,
    session_id: &str,
    source: &str,
    limit: Option<usize>,
    before: Option<usize>,
    locate: Option<&str>,
) -> ApiResponse {
    if !session_lookup_id_is_safe(session_id) {
        return ApiResponse::json_error(400, "invalid session id");
    }
    let body = match locate {
        None => session_detail_response_body_with_page(home, session_id, source, limit, before),
        Some(raw) => match parse_locate_param(raw) {
            Ok(locator) => session_detail_response_body_with_locate(
                home, session_id, source, limit, before, &locator,
            ),
            Err(error) => {
                return ApiResponse::json_error(400, format!("invalid locate parameter: {error}"))
            }
        },
    };
    let status = if session_detail_http_status(&body) == "404 Not Found" {
        404
    } else {
        200
    };
    ApiResponse::json(status, JsonBody::PreSerialized(body))
}

/// Transport-neutral core of the context-snapshot replay
/// (`GET /api/session/{id}/context-snapshot`, tunnel twin
/// `api_session_context_snapshot`): selector parts arrive transport-
/// decoded (query string vs frame params); the bare-id policy, selector
/// validation, and log-dir scan are the shared
/// `session_context_snapshot_response_body` core.
/// text/plain rendering for the session artifact error bodies (report
/// and asset leaves keep their historical plain-text wordings on the
/// HTTP lane; the tunnel answers its own json envelopes).
pub(crate) fn session_text_plain_response(status: u16, body: String) -> ApiResponse {
    ApiResponse::Bytes {
        status,
        content_type: "text/plain".to_string(),
        headers: vec![("Connection", "close".to_string())],
        bytes: BytesPayload::InMemory(body.into_bytes()),
        meta: serde_json::Value::Null,
    }
}

/// Bytes-lane rendering of a built session report (tunnel twin
/// `api_session_report`): the zip under its historical attachment tail;
/// the meta sidecar is the tunnel's `byte_stream_end.result` object.
pub(crate) fn session_report_api_response(report: SessionReportZip) -> ApiResponse {
    let size = report.bytes.len();
    ApiResponse::Bytes {
        status: 200,
        content_type: "application/zip".to_string(),
        headers: vec![
            (
                "Content-Disposition",
                format!("attachment; filename=\"{}\"", report.filename),
            ),
            ("Cache-Control", "no-cache".to_string()),
            ("Connection", "close".to_string()),
        ],
        meta: serde_json::json!({
            "ok": true,
            "filename": report.filename,
            "content_type": "application/zip",
            "size": size,
        }),
        bytes: BytesPayload::InMemory(report.bytes),
    }
}

/// Transport-neutral core of the recordings stream list
/// (`GET /api/session/{id}/recordings`, tunnel twin
/// `api_session_recordings`).
pub(crate) fn session_recordings_api_response(home: &Path, session_id: &str) -> ApiResponse {
    let (status_line, body) = session_recordings_list_response_body(home, session_id);
    ApiResponse::json(status_line_code(status_line), JsonBody::PreSerialized(body))
}

/// Neutral core of the recordings listing-asset leaves (the tunnel
/// twin's "segments" / "playlist.m3u8" asset vocabulary): the shared
/// resolver supplies the bytes; the HTTP tail is the canonical no-cache
/// pair. Segment files stay on their own transport-owned carriage (the
/// tunnel streams ranged and capped; HTTP serves the whole file).
pub(crate) fn session_recording_listing_asset_api_response(
    home: &Path,
    session_id: &str,
    stream_name: &str,
    asset: &str,
) -> ApiResponse {
    match resolve_session_recording_asset(
        resolve_bare_session_dir_from_home(home, session_id),
        stream_name,
        asset,
    ) {
        Ok(RecordingAsset::Bytes {
            bytes,
            content_type,
            ..
        }) => ApiResponse::Bytes {
            status: 200,
            content_type: content_type.to_string(),
            headers: vec![
                ("Cache-Control", "no-cache".to_string()),
                ("Connection", "close".to_string()),
            ],
            bytes: BytesPayload::InMemory(bytes),
            meta: serde_json::Value::Null,
        },
        // The listing assets never resolve to files or errors; a wiring
        // bug fails closed.
        _ => ApiResponse::json_error(500, "unexpected recording asset resolution"),
    }
}

pub(crate) fn session_context_snapshot_api_response(
    home: &Path,
    session_id: &str,
    source: &str,
    file: Option<String>,
    request_id: Option<String>,
    request_index: Option<u64>,
    ts: Option<String>,
) -> ApiResponse {
    let (status_line, body) = session_context_snapshot_response_body(
        home,
        session_id,
        source,
        file,
        request_id,
        request_index,
        ts,
    );
    ApiResponse::json(status_line_code(status_line), JsonBody::PreSerialized(body))
}

pub(crate) async fn handle_mc_anchors(
    stream: DemuxStream,
    request_line: &str,
    session_log: Option<Arc<Mutex<crate::session_log::SessionLog>>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = match session_log.as_ref() {
        Some(log) => match log.lock() {
            Ok(log) => {
                let active_log_dir = log.dir().to_path_buf();
                managed_context_anchors_response_from_home(
                    request_line,
                    Some(active_log_dir.as_path()),
                    &crate::platform::home_dir(),
                )
            }
            Err(_) => ApiResponse::json_error(500, "session log lock poisoned"),
        },
        None => managed_context_anchors_response_from_home(
            request_line,
            None,
            &crate::platform::home_dir(),
        ),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_mc_records(
    stream: DemuxStream,
    request_line: &str,
    session_log: Option<Arc<Mutex<crate::session_log::SessionLog>>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = match session_log.as_ref() {
        Some(log) => match log.lock() {
            Ok(log) => {
                let active_log_dir = log.dir().to_path_buf();
                managed_context_records_response_from_home(
                    request_line,
                    Some(active_log_dir.as_path()),
                    &crate::platform::home_dir(),
                )
            }
            Err(_) => ApiResponse::json_error(500, "session log lock poisoned"),
        },
        None => managed_context_records_response_from_home(
            request_line,
            None,
            &crate::platform::home_dir(),
        ),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_mc_fission(
    stream: DemuxStream,
    request_line: &str,
    session_log: Option<Arc<Mutex<crate::session_log::SessionLog>>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = match session_log.as_ref() {
        Some(log) => match log.lock() {
            Ok(log) => {
                let active_log_dir = log.dir().to_path_buf();
                managed_context_fission_response_from_home(
                    request_line,
                    Some(active_log_dir.as_path()),
                    &crate::platform::home_dir(),
                )
            }
            Err(_) => ApiResponse::json_error(500, "session log lock poisoned"),
        },
        None => managed_context_fission_response_from_home(
            request_line,
            None,
            &crate::platform::home_dir(),
        ),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of the session-list stream
/// (`GET /api/sessions/stream`, tunnel twin `api_sessions_stream`, S10):
/// spawn the ONE line source — quick skeleton, hydrating marker,
/// replace, done — onto the blocking pool and hand its handle to the
/// caller's transport writer under the historical NDJSON head. Like
/// `/api/sessions`, the row's fleet-or-loopback posture decides any
/// CORS echo at render time; nothing is baked here.
pub(crate) fn sessions_stream_api_response(requested_limit: Option<usize>) -> ApiResponse {
    let (tx, lines) = tokio::sync::mpsc::channel::<String>(64);
    let cancellation = tokio_util::sync::CancellationToken::new();
    let producer_cancellation = cancellation.clone();
    let source = tokio::task::spawn_blocking(move || {
        stream_sessions_lines(requested_limit, tx, producer_cancellation);
    });
    sessions_stream_api_response_from(LineStream {
        lines,
        source,
        cancellation,
    })
}

/// The stream envelope over an already-running line source — the
/// hermetic seam ([`sessions_stream_api_response`] is the ambient-home
/// production entry; fixtures inject their own source).
pub(crate) fn sessions_stream_api_response_from(stream: LineStream) -> ApiResponse {
    ApiResponse::Stream {
        status: 200,
        content_type: "application/x-ndjson".to_string(),
        headers: vec![
            ("Cache-Control", "no-cache".to_string()),
            ("Connection", "close".to_string()),
        ],
        stream,
    }
}

pub(crate) async fn handle_sessions_stream(
    stream: DemuxStream,
    request_line: &str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let requested_limit = session_list_limit_from_request(request_line);
    write_api_response(
        stream,
        sessions_stream_api_response(requested_limit),
        cors,
        fleet_origin,
    )
    .await;
}

/// Transport-neutral core of `GET /api/sessions/search` (tunnel twin
/// `api_sessions_search`): one search composition — the single-flight
/// guard plus the blocking store scan — under the caller's cancellation
/// token, answered 200 under the session json tail.
pub(crate) async fn sessions_search_api_response(
    query: String,
    source_filter: String,
    mode: String,
    project_filter: Vec<String>,
    cancel: tokio_util::sync::CancellationToken,
) -> ApiResponse {
    let body = sessions_search_response_body_with_cancel(
        query,
        source_filter,
        mode,
        project_filter,
        cancel,
    )
    .await;
    session_json_response(200, body)
}

/// Whether the search request opted into the NDJSON progress stream
/// (`stream=ndjson|1|true`). Absent/unknown values keep the legacy
/// single-JSON-body response, so old clients are untouched.
pub(crate) fn sessions_search_stream_requested(request_line: &str) -> bool {
    query_param(request_line, "stream")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "ndjson" | "progress"
            )
        })
        .unwrap_or(false)
}

/// Streaming variant of the deep search (`GET
/// /api/sessions/search?...&stream=ndjson`): zero or more
/// `{"type":"deep_search_progress","scanned":N,"total":M,"matched":K}`
/// lines (every [`DEEP_SEARCH_PROGRESS_EVERY`] candidate sessions), then
/// exactly one final line carrying the legacy response body (or the
/// legacy busy/error body). Shares the single-flight guard with the
/// buffered shape; a client hangup cancels the scan via the pump's
/// forward-progress rule.
pub(crate) fn sessions_search_stream_api_response(
    query: String,
    source_filter: String,
    mode: String,
    project_filter: Vec<String>,
    cancel: tokio_util::sync::CancellationToken,
) -> ApiResponse {
    let (tx, lines) = tokio::sync::mpsc::channel::<String>(64);
    let producer_cancellation = cancel.clone();
    let source = tokio::spawn(async move {
        let Some(in_flight) = SessionSearchInFlightGuard::try_acquire() else {
            let busy = serde_json::json!({
                "error": "Another deep session search is already running. Wait for it to finish before starting a new one.",
                "busy": true,
            })
            .to_string();
            let _ = tx.send(busy + "\n").await;
            return;
        };
        let progress_tx = tx.clone();
        let join = tokio::task::spawn_blocking(move || {
            let _in_flight = in_flight;
            let home_path = crate::platform::home_dir();
            let mut on_progress = |progress: DeepSearchProgress| {
                let line = serde_json::json!({
                    "type": "deep_search_progress",
                    "scanned": progress.scanned,
                    "total": progress.total,
                    "matched": progress.matched,
                })
                .to_string()
                    + "\n";
                if progress_tx.blocking_send(line).is_err() {
                    // Receiver gone (client hung up): stop scanning.
                    producer_cancellation.cancel();
                }
            };
            session_log_search_from_home_with_progress(
                &home_path,
                &query,
                &source_filter,
                &mode,
                &project_filter,
                &producer_cancellation,
                &mut on_progress,
            )
        })
        .await;
        let body = match join {
            Ok(body) => body,
            Err(e) => serde_json::json!({
                "error": format!("session search task failed: {e}")
            })
            .to_string(),
        };
        let _ = tx.send(body + "\n").await;
    });
    ApiResponse::Stream {
        status: 200,
        content_type: "application/x-ndjson".to_string(),
        headers: vec![
            ("Cache-Control", "no-cache".to_string()),
            ("Connection", "close".to_string()),
        ],
        stream: LineStream {
            lines,
            source,
            cancellation: cancel,
        },
    }
}

pub(crate) async fn handle_sessions_search(
    stream: DemuxStream,
    request_line: &str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let query = query_param(request_line, "q").unwrap_or_default();
    let source_filter = query_param(request_line, "source").unwrap_or_else(|| "all".to_string());
    let mode = query_param(request_line, "mode").unwrap_or_default();
    let project_filter = session_project_filter_from_request(request_line);
    if sessions_search_stream_requested(request_line) {
        let response = sessions_search_stream_api_response(
            query,
            source_filter,
            mode,
            project_filter,
            tokio_util::sync::CancellationToken::new(),
        );
        return write_api_response(stream, response, cors, fleet_origin).await;
    }
    let response = sessions_search_api_response(
        query,
        source_filter,
        mode,
        project_filter,
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `GET /api/sessions/message-search` (tunnel
/// twin `api_sessions_message_search`): the message-lane search over the
/// shard store (plan §7). Freshness rides a bounded refresh-if-stale
/// sweep; a small per-daemon concurrency cap sheds bursts; responses are
/// `Cache-Control: no-store` and `q` is never logged (audited: neither
/// the HTTP lane nor the tunnel logs request lines or params).
pub(crate) async fn sessions_message_search_api_response(
    params: crate::message_search::MessageSearchParams,
) -> ApiResponse {
    static CAP: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let cap = CAP.get_or_init(|| tokio::sync::Semaphore::new(2));
    let Ok(_permit) = cap.try_acquire() else {
        return message_search_json(429, serde_json::json!({"ok": false, "error": "busy"}));
    };
    let (status, body) = match tokio::task::spawn_blocking(move || {
        // Plan §7 acceptance: native freshness ~1s. A no-op until the
        // boot backfill has completed once.
        crate::message_search::refresh_if_stale(1_000);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        crate::message_search::run_message_search(
            &crate::message_search::Store::default_root(),
            &params,
            now_ms,
            150,
        )
    })
    .await
    {
        Ok(result) => result,
        Err(err) => (
            500,
            serde_json::json!({"ok": false, "error": format!("search task failed: {err}")}),
        ),
    };
    message_search_json(status, body)
}

/// Search responses are per-query and may embed private message text:
/// `no-store` (the canonical envelope's `no-cache` still allows caching).
fn message_search_json(status: u16, body: serde_json::Value) -> ApiResponse {
    ApiResponse::Json {
        status,
        body: JsonBody::Value(body),
        headers: vec![
            ("Cache-Control", "no-store".to_string()),
            ("Connection", "close".to_string()),
        ],
    }
}

pub(crate) fn message_search_params_from_request(
    request_line: &str,
) -> crate::message_search::MessageSearchParams {
    let flag = |name: &str, default: bool| {
        query_param(request_line, name)
            .map(|value| !matches!(value.as_str(), "false" | "0"))
            .unwrap_or(default)
    };
    crate::message_search::MessageSearchParams {
        q: query_param(request_line, "q").unwrap_or_default(),
        sources: crate::message_search::parse_sources(
            &query_param(request_line, "source").unwrap_or_default(),
        ),
        include_superseded: flag("include_superseded", true),
        include_subagents: flag("subagents", true),
        cursor: query_param(request_line, "cursor").filter(|cursor| !cursor.is_empty()),
        limit: query_param(request_line, "limit")
            .and_then(|value| value.parse().ok())
            .unwrap_or(20),
    }
}

pub(crate) async fn handle_sessions_message_search(
    stream: DemuxStream,
    request_line: &str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let params = message_search_params_from_request(request_line);
    let response = sessions_message_search_api_response(params).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_worktrees_inspect(
    stream: DemuxStream,
    body_text: String,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let home = crate::platform::home_dir();
    let response = match tokio::task::spawn_blocking(move || {
        worktrees_inspect_api_response(&home, &body_text)
    })
    .await
    {
        Ok(response) => response,
        Err(e) => ApiResponse::json(
            500,
            JsonBody::PreSerialized(
                serde_json::json!({
                    "ok": false,
                    "error": format!("worktree inspect task failed: {e}")
                })
                .to_string(),
            ),
        ),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_worktrees_remove(
    stream: DemuxStream,
    body_text: String,
    worktree_inventory_cache: Arc<crate::worktree_inventory::WorktreeScanCache>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let home = crate::platform::home_dir();
    let response = match tokio::task::spawn_blocking(move || {
        worktrees_remove_api_response(&home, &body_text, &worktree_inventory_cache)
    })
    .await
    {
        Ok(response) => response,
        Err(e) => ApiResponse::json(
            500,
            JsonBody::PreSerialized(
                serde_json::json!({
                    "ok": false,
                    "error": format!("worktree removal task failed: {e}")
                })
                .to_string(),
            ),
        ),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_worktrees_clean(
    stream: DemuxStream,
    body_text: String,
    worktree_inventory_cache: Arc<crate::worktree_inventory::WorktreeScanCache>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let home = crate::platform::home_dir();
    let response = match tokio::task::spawn_blocking(move || {
        worktrees_clean_api_response(&home, &body_text, &worktree_inventory_cache)
    })
    .await
    {
        Ok(response) => response,
        Err(e) => ApiResponse::json(
            500,
            JsonBody::PreSerialized(
                serde_json::json!({
                    "ok": false,
                    "error": format!("worktree clean task failed: {e}")
                })
                .to_string(),
            ),
        ),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_worktrees_merge(
    stream: DemuxStream,
    body_text: String,
    worktree_inventory_cache: Arc<crate::worktree_inventory::WorktreeScanCache>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let home = crate::platform::home_dir();
    let cache = worktree_inventory_cache.clone();
    let (status, body) = match tokio::task::spawn_blocking(move || {
        let result = merge_session_worktree_response(&home, &body_text);
        if result.0 == "200 OK" {
            // The merge (and usually the removal) changed the inventory;
            // drop the cached scan like the remove handler does.
            cache.invalidate();
        }
        result
    })
    .await
    {
        Ok(result) => result,
        Err(e) => (
            "500 Internal Server Error",
            serde_json::json!({
                "ok": false,
                "error": format!("worktree merge task failed: {e}")
            })
            .to_string(),
        ),
    };
    // The canonical json tail under the row posture, like the rest of
    // the worktree family (this handler used to write a raw
    // `json_response` string past the CORS renderer).
    let response = ApiResponse::json(status_line_code(status), JsonBody::PreSerialized(body));
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_worktrees_scan(
    stream: DemuxStream,
    project_root: Option<PathBuf>,
    worktree_inventory_cache: Arc<crate::worktree_inventory::WorktreeScanCache>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let home = crate::platform::home_dir();
    let response = match tokio::task::spawn_blocking(move || {
        worktrees_scan_api_response(&home, project_root.as_deref(), &worktree_inventory_cache)
    })
    .await
    {
        Ok(response) => response,
        // Historical shape: a failed scan task answers 200 with the
        // error body.
        Err(e) => ApiResponse::json(
            200,
            JsonBody::PreSerialized(
                serde_json::json!({
                    "error": format!("worktree scan task failed: {e}")
                })
                .to_string(),
            ),
        ),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_worktrees_list(
    stream: DemuxStream,
    worktree_inventory_cache: Arc<crate::worktree_inventory::WorktreeScanCache>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // spawn_blocking like every sibling worktree handler: the read can
    // do the one-time persisted-file load+parse, and the cache mutex it
    // takes is held across disk IO by a completing scan's store — a
    // reactor thread must never block on either.
    let response =
        tokio::task::spawn_blocking(move || worktrees_list_api_response(&worktree_inventory_cache))
            .await
            .unwrap_or_else(|_| {
                // A failed read task degrades to the cold-cache shape.
                ApiResponse::json(
                    200,
                    JsonBody::PreSerialized(empty_worktree_inventory_response()),
                )
            });
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// GET /api/displays + the tunnel's `api_displays`: the OS display
/// enumeration annotated with live capture state, under the
/// session json tail (transport-unification design §2.1, S5). The
/// enumeration resolves HERE at the production edge; the `_from` core
/// below takes the set as a parameter so tests inject a fixture
/// instead of touching machine display state.
pub(crate) async fn displays_api_response(
    session_registry: &Option<crate::display::SharedSessionRegistry>,
    include_private: bool,
) -> ApiResponse {
    let displays = crate::display::enumerate_displays_with_sessions(session_registry).await;
    displays_api_response_from(displays, session_registry, include_private).await
}

pub(crate) async fn displays_api_response_from(
    displays: Vec<crate::display::DisplayInfo>,
    session_registry: &Option<crate::display::SharedSessionRegistry>,
    include_private: bool,
) -> ApiResponse {
    session_json_response(
        200,
        crate::web_gateway::displays_response_body_from(
            displays,
            session_registry,
            include_private,
        )
        .await,
    )
}

pub(crate) async fn handle_displays(
    stream: DemuxStream,
    session_registry: Option<crate::display::SharedSessionRegistry>,
    include_private: bool,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = displays_api_response(&session_registry, include_private).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

#[cfg(test)]
pub(crate) fn managed_context_anchors_response(
    request_line: &str,
    log_dir: &Path,
    home: &Path,
) -> String {
    test_render_api_response(managed_context_anchors_response_from_home(
        request_line,
        Some(log_dir),
        home,
    ))
}

/// Transport-neutral core of `GET /api/managed-context/records` (tunnel
/// twin `api_managed_context_records`): the rewind-record index from the
/// home-scoped candidate scan, under the canonical json tail.
pub(crate) fn managed_context_records_response_from_home(
    request_line: &str,
    active_log_dir: Option<&Path>,
    home: &Path,
) -> ApiResponse {
    let session_id = managed_context_query_session_id(request_line);
    let wrapper_session_id = managed_context_query_wrapper_session_id(request_line);
    let mut filter_session_ids = Vec::new();
    managed_context_push_filter_session_id(&mut filter_session_ids, session_id.as_deref());
    managed_context_push_filter_session_id(&mut filter_session_ids, wrapper_session_id.as_deref());
    let mut records = Vec::new();
    let mut seen_dirs = std::collections::HashSet::new();

    let mut dirs = managed_context_candidate_log_dirs(
        home,
        active_log_dir,
        session_id.as_deref(),
        wrapper_session_id.as_deref(),
    );
    let mut query_log_ids = Vec::new();
    managed_context_push_filter_session_id(&mut query_log_ids, wrapper_session_id.as_deref());
    managed_context_push_filter_session_id(&mut query_log_ids, session_id.as_deref());
    for query_log_id in query_log_ids {
        let Some(log_dir) = managed_context_named_log_dir(home, &query_log_id) else {
            continue;
        };
        let Some(backend_session_id) = managed_context_backend_session_id_from_log_dir(&log_dir)
        else {
            continue;
        };
        if filter_session_ids
            .iter()
            .any(|existing| existing == &backend_session_id)
        {
            continue;
        }
        managed_context_push_filter_session_id(
            &mut filter_session_ids,
            Some(backend_session_id.as_str()),
        );
        managed_context_extend_candidate_log_dirs(
            &mut dirs,
            managed_context_candidate_log_dirs(
                home,
                active_log_dir,
                Some(backend_session_id.as_str()),
                Some(query_log_id.as_str()),
            ),
        );
    }
    if !dirs.is_empty() {
        for log_dir in dirs {
            if let Err(err) = append_managed_context_records_from_dir(
                &mut records,
                &mut seen_dirs,
                &log_dir,
                &filter_session_ids,
            ) {
                return ApiResponse::json_error(
                    500,
                    format!("failed to read managed-context records: {err}"),
                );
            }
        }
    } else if active_log_dir.is_some() {
        return ApiResponse::json(200, JsonBody::Value(serde_json::json!({ "records": [] })));
    } else if session_id.is_none() && wrapper_session_id.is_none() {
        return ApiResponse::json_error(404, "managed-context records need an active session log");
    } else {
        let Some(log_dir) = active_log_dir else {
            records.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            return ApiResponse::json(
                200,
                JsonBody::Value(serde_json::json!({ "records": records })),
            );
        };
        if let Err(err) = append_managed_context_records_from_dir(
            &mut records,
            &mut seen_dirs,
            log_dir,
            &filter_session_ids,
        ) {
            return ApiResponse::json_error(
                500,
                format!("failed to read managed-context records: {err}"),
            );
        }
    }

    records.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    ApiResponse::json(
        200,
        JsonBody::Value(serde_json::json!({ "records": records })),
    )
}

#[cfg(test)]
pub(crate) fn managed_context_records_response(
    request_line: &str,
    log_dir: &Path,
    home: &Path,
) -> String {
    test_render_api_response(managed_context_records_response_from_home(
        request_line,
        Some(log_dir),
        home,
    ))
}

/// Test-only wire render of a neutral response through the real HTTP
/// adapter under the managed-context rows' own-origin posture.
#[cfg(test)]
pub(crate) fn test_render_api_response(response: ApiResponse) -> String {
    String::from_utf8_lossy(&api_response_http_bytes(
        response,
        crate::gateway_routes::CorsPosture::OwnOrigin,
        None,
    ))
    .into_owned()
}

/// Merged dashboard view of one fission group: the wire ledger fields from
/// [`crate::fission_ledger::FissionGroup`] plus the group-level extension
/// state (detach markers) from the same
/// [`crate::fission_ledger::FissionLedgerDocument`]. Served by
/// `GET /api/managed-context/fission`.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ManagedContextFissionGroup {
    group_id: String,
    parent_session_id: String,
    anchor_item_id: String,
    tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    objective: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    created_at: String,
    updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    canonical_session_id: Option<String>,
    detached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    detached_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detach_reason: Option<String>,
    branches: Vec<ManagedContextFissionBranch>,
}

/// One branch inside [`ManagedContextFissionGroup`]: the flattened wire
/// branch plus its per-branch extension state (charter, import marker, work
/// metadata).
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ManagedContextFissionBranch {
    #[serde(flatten)]
    branch: crate::fission_ledger::FissionBranch,
    #[serde(skip_serializing_if = "Option::is_none")]
    charter: Option<crate::fission_ledger::BranchCharter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    imported_at: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changed_files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tests_run: Vec<String>,
}

pub(crate) fn managed_context_fission_group_view(
    document: &crate::fission_ledger::FissionLedgerDocument,
    group: &crate::fission_ledger::FissionGroup,
) -> ManagedContextFissionGroup {
    let group_ext = document.group_ext(&group.group_id);
    let branches = group
        .branches
        .iter()
        .take(MANAGED_CONTEXT_FISSION_BRANCH_LIMIT)
        .map(|branch| {
            let branch_ext = group_ext.and_then(|ext| ext.branch(&branch.session_id));
            ManagedContextFissionBranch {
                branch: branch.clone(),
                charter: branch_ext.and_then(|ext| ext.charter.clone()),
                imported_at: branch_ext.and_then(|ext| ext.imported_at.clone()),
                changed_files: branch_ext
                    .map(|ext| ext.changed_files.clone())
                    .unwrap_or_default(),
                tests_run: branch_ext
                    .map(|ext| ext.tests_run.clone())
                    .unwrap_or_default(),
            }
        })
        .collect();
    ManagedContextFissionGroup {
        group_id: group.group_id.clone(),
        parent_session_id: group.parent_session_id.clone(),
        anchor_item_id: group.anchor_item_id.clone(),
        tool: group.tool.clone(),
        objective: group.objective.clone(),
        prompt: group.prompt.clone(),
        created_at: group.created_at.clone(),
        updated_at: group.updated_at.clone(),
        canonical_session_id: group.canonical_session_id.clone(),
        detached: group_ext.is_some_and(crate::fission_ledger::FissionGroupExt::is_detached),
        detached_at: group_ext.and_then(|ext| ext.detached_at.clone()),
        detach_reason: group_ext.and_then(|ext| ext.detach_reason.clone()),
        branches,
    }
}

/// Transport-neutral core of `GET /api/managed-context/fission` (tunnel
/// twin `api_managed_context_fission`): the deduped, capped fission
/// groups from the home-scoped candidate scan, under the canonical json
/// tail.
pub(crate) fn managed_context_fission_response_from_home(
    request_line: &str,
    active_log_dir: Option<&Path>,
    home: &Path,
) -> ApiResponse {
    let session_id = managed_context_query_session_id(request_line);
    let wrapper_session_id = managed_context_query_wrapper_session_id(request_line);
    let mut filter_session_ids = Vec::new();
    managed_context_push_filter_session_id(&mut filter_session_ids, session_id.as_deref());
    managed_context_push_filter_session_id(&mut filter_session_ids, wrapper_session_id.as_deref());
    let mut groups: Vec<ManagedContextFissionGroup> = Vec::new();
    let mut seen_dirs = std::collections::HashSet::new();

    let mut dirs = managed_context_candidate_log_dirs(
        home,
        active_log_dir,
        session_id.as_deref(),
        wrapper_session_id.as_deref(),
    );
    let mut query_log_ids = Vec::new();
    managed_context_push_filter_session_id(&mut query_log_ids, wrapper_session_id.as_deref());
    managed_context_push_filter_session_id(&mut query_log_ids, session_id.as_deref());
    for query_log_id in query_log_ids {
        let Some(log_dir) = managed_context_named_log_dir(home, &query_log_id) else {
            continue;
        };
        let Some(backend_session_id) = managed_context_backend_session_id_from_log_dir(&log_dir)
        else {
            continue;
        };
        if filter_session_ids
            .iter()
            .any(|existing| existing == &backend_session_id)
        {
            continue;
        }
        managed_context_push_filter_session_id(
            &mut filter_session_ids,
            Some(backend_session_id.as_str()),
        );
        managed_context_extend_candidate_log_dirs(
            &mut dirs,
            managed_context_candidate_log_dirs(
                home,
                active_log_dir,
                Some(backend_session_id.as_str()),
                Some(query_log_id.as_str()),
            ),
        );
    }
    if !dirs.is_empty() {
        for log_dir in dirs {
            if let Err(err) = append_managed_context_fission_groups_from_dir(
                &mut groups,
                &mut seen_dirs,
                &log_dir,
                &filter_session_ids,
            ) {
                return ApiResponse::json_error(
                    500,
                    format!("failed to read managed-context fission groups: {err}"),
                );
            }
        }
    } else if active_log_dir.is_some() {
        return ApiResponse::json(200, JsonBody::Value(serde_json::json!({ "groups": [] })));
    } else if session_id.is_none() && wrapper_session_id.is_none() {
        return ApiResponse::json_error(
            404,
            "managed-context fission groups need an active session log",
        );
    } else {
        let Some(log_dir) = active_log_dir else {
            return ApiResponse::json(
                200,
                JsonBody::Value(serde_json::json!({ "groups": groups })),
            );
        };
        if let Err(err) = append_managed_context_fission_groups_from_dir(
            &mut groups,
            &mut seen_dirs,
            log_dir,
            &filter_session_ids,
        ) {
            return ApiResponse::json_error(
                500,
                format!("failed to read managed-context fission groups: {err}"),
            );
        }
    }

    groups.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let mut seen_groups = HashSet::new();
    groups.retain(|group| seen_groups.insert(group.group_id.clone()));
    groups.truncate(MANAGED_CONTEXT_FISSION_GROUP_LIMIT);
    ApiResponse::json(
        200,
        JsonBody::Value(serde_json::json!({ "groups": groups })),
    )
}

/// Delete session data: entire session, media, recordings, frames, or turns.
/// Returns a JSON result with `ok` and `bytes_freed`.
/// Best-effort message-search tombstoning for a deliberate session
/// deletion. Never creates the store (a box that never ran the indexer
/// has nothing to tombstone) and never fails the deletion.
fn tombstone_search_shards(home: &Path, session_keys: &[String]) {
    let root = crate::platform::intendant_home_in(home)
        .join("cache")
        .join("message_search")
        .join("v1");
    if !root.exists() {
        return;
    }
    match crate::message_search::Store::open(&root) {
        Ok(store) => {
            for key in session_keys {
                if let Err(err) = store.delete_session(key) {
                    eprintln!("[message-search] tombstone {key} failed: {err}");
                }
            }
        }
        Err(err) => eprintln!("[message-search] store open for tombstone failed: {err}"),
    }
}

pub(crate) fn delete_session_data(home: &Path, session_id: &str, target: &str) -> String {
    // Path traversal protection
    if !session_lookup_id_is_safe(session_id) {
        return serde_json::json!({"ok": false, "error": "invalid session id"}).to_string();
    }

    let dir = match resolve_bare_session_dir_from_home(home, session_id) {
        Some(d) => d,
        None => return serde_json::json!({"ok": false, "error": "session not found"}).to_string(),
    };

    let dir_byte_size = |path: &std::path::Path| -> u64 {
        let mut total = 0u64;
        if path.is_dir() {
            // On-disk allocation (512-byte blocks) with hardlinked inodes
            // counted once, matching `du` — so bytes_freed reflects the space
            // actually reclaimed, not apparent size.
            fn walk(dir: &std::path::Path, total: &mut u64, seen: &mut HashSet<(u64, u64)>) {
                if let Ok(entries) = std::fs::read_dir(dir) {
                    for e in entries.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            walk(&p, total, seen);
                        } else if let Ok(m) = p.metadata() {
                            if crate::platform::metadata_is_multiply_linked(&m)
                                && !seen.insert(crate::platform::metadata_dev_ino(&m))
                            {
                                continue;
                            }
                            *total =
                                total.saturating_add(crate::platform::metadata_on_disk_bytes(&m));
                        }
                    }
                }
            }
            let mut seen: HashSet<(u64, u64)> = HashSet::new();
            walk(path, &mut total, &mut seen);
        }
        total
    };

    match target {
        "session" => {
            let bytes = dir_byte_size(&dir);
            let external_delete_target = external_delete_target_for_intendant_session_dir(&dir);
            // Deliberate deletion also tombstones the message-search
            // shard(s): the session vanishes from search immediately and
            // can never resurrect from stale sources (plan §6) — instead
            // of riding `source_gone` until the retention window expires.
            let mut search_tombstones = vec![format!("intendant:{session_id}")];
            if let Some((source, external_id)) = &external_delete_target {
                search_tombstones.push(format!("{source}:{external_id}"));
            }
            match std::fs::remove_dir_all(&dir) {
                Ok(_) => {
                    tombstone_search_shards(home, &search_tombstones);
                    let mut body =
                        serde_json::json!({"ok": true, "deleted": "session", "bytes_freed": bytes});
                    if let Some((source, external_id)) = external_delete_target {
                        match mark_external_session_deleted(home, &source, &external_id) {
                            Ok(()) => {
                                body["external_session_hidden"] = serde_json::json!(true);
                            }
                            Err(e) => {
                                body["external_session_hidden"] = serde_json::json!(false);
                                body["external_session_hide_error"] = serde_json::json!(e);
                            }
                        }
                    }
                    invalidate_session_list_response_cache();
                    remove_persisted_intendant_row(&dir);
                    body.to_string()
                }
                Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
            }
        }
        "media" => {
            let rec_dir = dir.join("recordings");
            let frames_dir = dir.join("frames");
            let bytes = dir_byte_size(&rec_dir) + dir_byte_size(&frames_dir);
            let mut errors = Vec::new();
            if rec_dir.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(&rec_dir) {
                    errors.push(format!("recordings: {}", e));
                }
            }
            if frames_dir.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(&frames_dir) {
                    errors.push(format!("frames: {}", e));
                }
            }
            if errors.is_empty() {
                serde_json::json!({"ok": true, "deleted": "media", "bytes_freed": bytes})
                    .to_string()
            } else {
                serde_json::json!({"ok": false, "error": errors.join("; "), "bytes_freed": bytes})
                    .to_string()
            }
        }
        "recordings" | "frames" | "turns" => {
            let target_dir = dir.join(target);
            let bytes = dir_byte_size(&target_dir);
            if !target_dir.is_dir() {
                serde_json::json!({"ok": true, "deleted": target, "bytes_freed": 0}).to_string()
            } else {
                match std::fs::remove_dir_all(&target_dir) {
                    Ok(_) => {
                        serde_json::json!({"ok": true, "deleted": target, "bytes_freed": bytes})
                            .to_string()
                    }
                    Err(e) => {
                        serde_json::json!({"ok": false, "error": e.to_string(), "bytes_freed": 0})
                            .to_string()
                    }
                }
            }
        }
        _ => serde_json::json!({"ok": false, "error": "invalid target"}).to_string(),
    }
}
