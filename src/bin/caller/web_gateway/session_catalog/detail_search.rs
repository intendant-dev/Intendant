//! Session detail responses, context-snapshot selectors, and the session
//! log search (terms, candidates, snippets, filters).

use super::*;

pub(crate) fn session_detail_http_status(body: &str) -> &'static str {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return "200 OK";
    };
    if value.get("error").and_then(|v| v.as_str()) == Some("session not found") {
        "404 Not Found"
    } else {
        "200 OK"
    }
}

#[allow(dead_code)]
pub(crate) fn get_session_detail_from_home(home: &Path, session_id: &str) -> String {
    get_session_detail_from_home_with_limit(home, session_id, None)
}

pub(crate) fn session_detail_response_body_with_page(
    home: &Path,
    session_id: &str,
    source: &str,
    limit: Option<usize>,
    before: Option<usize>,
) -> String {
    let session_id = session_id.trim();
    if !session_lookup_id_is_safe(session_id) {
        return serde_json::json!({"error": "invalid session id"}).to_string();
    }
    let source = source.trim();
    let source = if source.is_empty() {
        "intendant"
    } else {
        source
    };
    if source == "intendant" {
        get_session_detail_from_home_with_page(home, session_id, limit, before)
    } else {
        external_session_detail_from_home_with_page(home, source, session_id, limit, before)
            .unwrap_or_else(|| serde_json::json!({"error": "session not found"}).to_string())
    }
}

#[allow(dead_code)]
pub(crate) fn get_session_detail_from_home_with_limit(
    home: &Path,
    session_id: &str,
    limit: Option<usize>,
) -> String {
    get_session_detail_from_home_with_page(home, session_id, limit, None)
}

pub(crate) fn get_session_detail_from_home_with_page(
    home: &Path,
    session_id: &str,
    limit: Option<usize>,
    before: Option<usize>,
) -> String {
    let session_dir = match resolve_bare_session_dir_from_home(home, session_id) {
        Some(d) => d,
        None => return serde_json::json!({"error": "session not found"}).to_string(),
    };

    // Cached full conversion (fingerprint-keyed, already compacted):
    // paging back through a session detail re-used to re-convert the
    // whole log per page; now page N is a slice of the cached entries.
    let entries = cached_session_log_replay_entries(&session_dir)
        .map(|(entries, _)| entries)
        .unwrap_or_default();
    // Entries come out of the cache already compacted (replay_cache
    // compacts before admission), so no per-request compaction pass.
    let page = session_detail_page_entries_ref(&entries, limit, before);
    native_session_detail_body(&session_dir, page, None)
}

/// Shared assembly of the native session-detail body (the historical
/// field set) plus the optional additive `locate` object the anchored
/// read (`locate.rs`) attaches.
pub(crate) fn native_session_detail_body(
    session_dir: &Path,
    page: SessionDetailPageEntries,
    locate: Option<serde_json::Value>,
) -> String {
    // Check for screenshot frames
    let frames_dir = session_dir.join("frames");
    let mut frames: Vec<String> = Vec::new();
    if frames_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&frames_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(".png") || name.ends_with(".jpg") {
                    frames.push(name);
                }
            }
        }
        frames.sort();
    }

    let mut body = serde_json::json!({
        "session_id": session_dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        "entries": page.entries,
        "total_entries": page.total_entries,
        "page_start": page.page_start,
        "page_end": page.page_end,
        "has_older": page.page_start > 0,
        "frames": frames,
        "relationships": session_relationships_from_log_dir(session_dir),
    });
    if let Some(locate) = locate {
        body["locate"] = locate;
    }
    body.to_string()
}

#[derive(Default)]
pub(crate) struct ContextSnapshotSelector {
    file: Option<String>,
    request_id: Option<String>,
    request_index: Option<u64>,
    ts: Option<String>,
}

impl ContextSnapshotSelector {
    pub(crate) fn is_empty(&self) -> bool {
        self.file.is_none()
            && self.request_id.is_none()
            && self.request_index.is_none()
            && self.ts.is_none()
    }
}

pub(crate) fn context_snapshot_file_selector_is_safe(file: &str) -> bool {
    if file.is_empty() || file.len() > 512 || file.contains('\\') {
        return false;
    }
    let path = Path::new(file);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// Query-string decode of the snapshot selector parts — the HTTP lane's
/// transport-owned decode (the tunnel decodes the same parts from frame
/// params). Selector validation lives with the shared
/// [`session_context_snapshot_response_body`] core; only the u64 parse
/// can fail here, keeping its historical wording.
pub(crate) type ContextSnapshotSelectorParts =
    (Option<String>, Option<String>, Option<u64>, Option<String>);

pub(crate) fn context_snapshot_selector_parts_from_request(
    request_line: &str,
) -> Result<ContextSnapshotSelectorParts, String> {
    let request_index =
        match query_param(request_line, "request_index").filter(|value| !value.trim().is_empty()) {
            Some(value) => Some(
                value
                    .parse::<u64>()
                    .map_err(|_| "invalid request_index".to_string())?,
            ),
            None => None,
        };
    Ok((
        query_param(request_line, "file").filter(|value| !value.trim().is_empty()),
        query_param(request_line, "request_id").filter(|value| !value.trim().is_empty()),
        request_index,
        query_param(request_line, "ts").filter(|value| !value.trim().is_empty()),
    ))
}

pub(crate) fn context_snapshot_selector_from_parts(
    file: Option<String>,
    request_id: Option<String>,
    request_index: Option<u64>,
    ts: Option<String>,
) -> Result<ContextSnapshotSelector, String> {
    let file = file.filter(|value| !value.trim().is_empty());
    if file
        .as_deref()
        .is_some_and(|file| !context_snapshot_file_selector_is_safe(file))
    {
        return Err("invalid snapshot file".to_string());
    }
    let selector = ContextSnapshotSelector {
        file,
        request_id: request_id.filter(|value| !value.trim().is_empty()),
        request_index,
        ts: ts.filter(|value| !value.trim().is_empty()),
    };
    if selector.is_empty() {
        return Err("missing snapshot selector".to_string());
    }
    Ok(selector)
}

pub(crate) fn context_snapshot_candidate_log_dirs(
    home: &Path,
    session_id: &str,
    source: &str,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    let push = |dirs: &mut Vec<PathBuf>, seen: &mut HashSet<String>, path: PathBuf| {
        let key = std::fs::canonicalize(&path)
            .unwrap_or_else(|_| path.clone())
            .to_string_lossy()
            .to_string();
        if seen.insert(key) {
            dirs.push(path);
        }
    };

    if let Some(dir) = resolve_bare_session_dir_from_home(home, session_id) {
        push(&mut dirs, &mut seen, dir);
    }
    let source = crate::session_names::normalize_source(source);
    if source != "intendant" {
        for record in crate::external_wrapper_index::wrappers_for(home, &source, session_id) {
            push(&mut dirs, &mut seen, PathBuf::from(record.log_path));
        }
        for dir in cached_intendant_log_dirs_for_session_id(session_id) {
            push(&mut dirs, &mut seen, dir);
        }
        if dirs.is_empty() {
            for dir in recent_intendant_log_dirs(home, EXTERNAL_CONTEXT_REPLAY_LOG_SCAN_LIMIT) {
                if managed_context_log_dir_mentions_session(&dir, session_id) {
                    push(&mut dirs, &mut seen, dir);
                }
            }
        }
    } else if dirs.is_empty() {
        for dir in managed_context_candidate_log_dirs(home, None, Some(session_id), None) {
            push(&mut dirs, &mut seen, dir);
        }
    }
    dirs
}

pub(crate) fn context_snapshot_log_entry_matches_selector(
    entry: &serde_json::Value,
    selector: &ContextSnapshotSelector,
) -> bool {
    if entry.get("event").and_then(|v| v.as_str()) != Some("context_snapshot") {
        return false;
    }
    if let Some(file) = selector.file.as_deref() {
        if entry.get("file").and_then(|v| v.as_str()) != Some(file) {
            return false;
        }
    }
    if let Some(request_id) = selector.request_id.as_deref() {
        if entry
            .get("data")
            .and_then(|data| data.get("request_id"))
            .and_then(|v| v.as_str())
            != Some(request_id)
        {
            return false;
        }
    }
    if let Some(request_index) = selector.request_index {
        if entry
            .get("data")
            .and_then(|data| data.get("request_index"))
            .and_then(|v| v.as_u64())
            != Some(request_index)
        {
            return false;
        }
    }
    if let Some(ts) = selector.ts.as_deref() {
        if entry.get("ts").and_then(|v| v.as_str()) != Some(ts) {
            return false;
        }
    }
    true
}

pub(crate) fn context_snapshot_log_entry_matches_session(
    entry: &serde_json::Value,
    log_dir: &Path,
    session_id: &str,
    source: &str,
) -> bool {
    let data_session = entry
        .get("data")
        .and_then(|data| data.get("session_id"))
        .and_then(|v| v.as_str());
    if data_session == Some(session_id) {
        return true;
    }
    let source = crate::session_names::normalize_source(source);
    if source == "intendant" {
        return data_session.is_none()
            || replay_session_id_from_dir(log_dir).as_deref() == Some(session_id);
    }
    data_session.is_none() && replay_session_id_from_dir(log_dir).as_deref() == Some(session_id)
}

pub(crate) fn exact_context_snapshot_from_log_entry(
    entry: &serde_json::Value,
    log_dir: &Path,
    contents: &str,
) -> Option<serde_json::Value> {
    // ONE fallible read is the whole availability decision: sidecars
    // rotate to latest-only, and a stat followed by a separate converter
    // read could still race a rotation into the converter's `{}` degrade.
    // Reading the bytes here means NotFound ⇒ the caller's honest 404
    // arm, and a served response always carries the payload we actually
    // read — this path never degrades to `{}`.
    let file = entry.get("file").and_then(|v| v.as_str())?;
    let relative = Path::new(file);
    if relative
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    // The lexical check above rejects absolute/`..` components, but the
    // read itself resolves symlinks — a row naming a sidecar that IS a
    // symlink would serve bytes from outside the session dir. Verify
    // containment on the RESOLVED paths (both sides canonicalized, so a
    // legitimately symlinked log dir keeps working); a missing file fails
    // canonicalize and takes the caller's 404 arm.
    let canonical_file = std::fs::canonicalize(log_dir.join(relative)).ok()?;
    let canonical_dir = std::fs::canonicalize(log_dir).ok()?;
    if !canonical_file.starts_with(&canonical_dir) {
        return None;
    }
    let raw_bytes = std::fs::read(&canonical_file).ok()?;
    let raw_loaded: serde_json::Value = serde_json::from_slice(&raw_bytes).ok()?;

    let external_replay_session_id = external_backend_session_id_from_replay(contents);
    let wrapper_replay_session_id = replay_session_id_from_dir(log_dir);
    let replay_session_id = external_replay_session_id
        .clone()
        .or_else(|| wrapper_replay_session_id.clone());
    // Build the outbound shape from the row's metadata, then substitute
    // the raw we hold — no second read, no converter involvement. The
    // bytes in hand are the availability evidence for the injector.
    let mut value = context_snapshot_replay_entry_without_raw(
        entry,
        Some(raw_bytes.len() as u64),
        replay_session_id.as_deref(),
    )?;
    value["raw"] = raw_loaded;
    inject_replay_entry_metadata(
        &mut value,
        entry,
        log_dir,
        Some(true),
        replay_session_id.as_deref(),
        external_replay_session_id.as_deref(),
        wrapper_replay_session_id.as_deref(),
    );
    Some(value)
}

pub(crate) fn session_context_snapshot_response_body(
    home: &Path,
    session_id: &str,
    source: &str,
    file: Option<String>,
    request_id: Option<String>,
    request_index: Option<u64>,
    ts: Option<String>,
) -> (&'static str, String) {
    if !session_lookup_id_is_safe(session_id) {
        return (
            "400 Bad Request",
            serde_json::json!({"error": "invalid session id"}).to_string(),
        );
    }
    let selector = match context_snapshot_selector_from_parts(file, request_id, request_index, ts) {
        Ok(selector) => selector,
        Err(error) => {
            return (
                "400 Bad Request",
                serde_json::json!({"error": error}).to_string(),
            );
        }
    };
    session_context_snapshot_response_for_selector(home, session_id, source, selector)
}

pub(crate) fn session_context_snapshot_response_for_selector(
    home: &Path,
    session_id: &str,
    source: &str,
    selector: ContextSnapshotSelector,
) -> (&'static str, String) {
    for log_dir in context_snapshot_candidate_log_dirs(home, session_id, source) {
        let Ok(contents) = std::fs::read_to_string(log_dir.join("session.jsonl")) else {
            continue;
        };
        for line in contents.lines() {
            let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if !context_snapshot_log_entry_matches_selector(&entry, &selector)
                || !context_snapshot_log_entry_matches_session(&entry, &log_dir, session_id, source)
            {
                continue;
            }
            let Some(snapshot) = exact_context_snapshot_from_log_entry(&entry, &log_dir, &contents)
            else {
                continue;
            };
            return (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "snapshot": snapshot,
                })
                .to_string(),
            );
        }
    }
    (
        "404 Not Found",
        serde_json::json!({"error": "context snapshot not found"}).to_string(),
    )
}

pub(crate) async fn sessions_search_response_body_with_cancel(
    query: String,
    source_filter: String,
    mode: String,
    project_filter: Vec<String>,
    cancel: tokio_util::sync::CancellationToken,
) -> String {
    let Some(in_flight) = SessionSearchInFlightGuard::try_acquire() else {
        return serde_json::json!({
            "error": "Another deep session search is already running. Wait for it to finish before starting a new one.",
            "busy": true,
        })
        .to_string();
    };
    let body = match tokio::task::spawn_blocking(move || {
        let _in_flight = in_flight;
        let home_path = crate::platform::home_dir();
        session_log_search_from_home_with_projects_cancel(
            &home_path,
            &query,
            &source_filter,
            &mode,
            &project_filter,
            &cancel,
        )
    })
    .await
    {
        Ok(body) => body,
        Err(e) => serde_json::json!({
            "error": format!("session search task failed: {e}")
        })
        .to_string(),
    };
    body
}

#[allow(dead_code)]
pub(crate) fn session_log_search_from_home(
    home: &Path,
    query: &str,
    source_filter: &str,
    mode: &str,
) -> String {
    session_log_search_from_home_with_projects(home, query, source_filter, mode, &[])
}

#[allow(dead_code)]
pub(crate) fn session_log_search_from_home_with_projects(
    home: &Path,
    query: &str,
    source_filter: &str,
    mode: &str,
    project_filter: &[String],
) -> String {
    session_log_search_from_home_with_projects_cancel(
        home,
        query,
        source_filter,
        mode,
        project_filter,
        &tokio_util::sync::CancellationToken::new(),
    )
}

pub(crate) fn session_log_search_from_home_with_projects_cancel(
    home: &Path,
    query: &str,
    source_filter: &str,
    mode: &str,
    project_filter: &[String],
    cancel: &tokio_util::sync::CancellationToken,
) -> String {
    session_log_search_from_home_with_progress(
        home,
        query,
        source_filter,
        mode,
        project_filter,
        cancel,
        &mut |_progress| {},
    )
}

/// Deep-search scan progress: how far through the candidate list the
/// scan is. `scanned` counts candidate sessions the loop has passed
/// (filtered-out ones included, so it reaches `total`), `matched` counts
/// result rows so far.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DeepSearchProgress {
    pub(crate) scanned: usize,
    pub(crate) total: usize,
    pub(crate) matched: usize,
}

/// How often the scan reports progress, in candidate sessions.
pub(crate) const DEEP_SEARCH_PROGRESS_EVERY: usize = 250;

pub(crate) fn session_log_search_from_home_with_progress(
    home: &Path,
    query: &str,
    source_filter: &str,
    mode: &str,
    project_filter: &[String],
    cancel: &tokio_util::sync::CancellationToken,
    progress: &mut dyn FnMut(DeepSearchProgress),
) -> String {
    let mode = SessionLogSearchMode::from_query(mode);
    let terms = session_log_search_terms(query);
    if !mode.has_search_input(query, &terms) {
        return serde_json::json!({
            "query": query,
            "mode": mode.as_str(),
            "source_filter": normalize_session_source_filter(source_filter),
            "searched": 0,
            "truncated": false,
            "exhaustive": true,
            "truncated_files": 0,
            "results": [],
        })
        .to_string();
    }

    let sessions: Vec<serde_json::Value> =
        serde_json::from_str(&list_sessions_for_deep_search_from_home(home))
            .unwrap_or_else(|_| Vec::new());
    let deleted_external_sessions = read_deleted_external_sessions(home);
    let source_filter = normalize_session_source_filter(source_filter);
    let project_filter = normalize_session_project_filter(project_filter);
    let total = sessions.len();
    let mut results = Vec::new();
    let mut searched = 0usize;

    for (index, session) in sessions.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return serde_json::json!({
                "query": query,
                "mode": mode.as_str(),
                "source_filter": source_filter,
                "searched": searched,
                "truncated": false,
                "exhaustive": false,
                "cancelled": true,
                "truncated_files": 0,
                "results": results,
            })
            .to_string();
        }
        if index > 0 && index % DEEP_SEARCH_PROGRESS_EVERY == 0 {
            progress(DeepSearchProgress {
                scanned: index,
                total,
                matched: results.len(),
            });
        }
        let source = session_source(&session);
        if !session_source_matches_filter(session_backend_source(&session), &source_filter) {
            continue;
        }
        if !session_project_matches_filter(&session, &project_filter) {
            continue;
        }

        let Some(session_id) = session.get("session_id").and_then(|v| v.as_str()) else {
            continue;
        };

        let search_result = if matches!(source, kimi_history::KIMI_SOURCE | pi_history::PI_SOURCE) {
            search_parsed_external_session(
                home,
                source,
                session_id,
                query,
                &terms,
                mode,
                &deleted_external_sessions,
            )
        } else {
            let session_path = session
                .get("path")
                .and_then(|v| v.as_str())
                .map(PathBuf::from);
            session_log_search_file_path(home, source, session_id, session_path.as_deref())
                .and_then(|search_path| {
                    search_session_log_file(
                        &search_path,
                        query,
                        &terms,
                        mode,
                        &deleted_external_sessions,
                    )
                })
        };
        let Some((matches, snippets)) = search_result else {
            continue;
        };
        searched += 1;
        if matches == 0 {
            continue;
        }
        results.push(serde_json::json!({
            "key": format!("{source}:{session_id}"),
            "source": source,
            "session_id": session_id,
            "matches": matches,
            "snippets": snippets,
            "session": session,
        }));
    }

    serde_json::json!({
        "query": query,
        "mode": mode.as_str(),
        "source_filter": source_filter,
        "searched": searched,
        "truncated": false,
        "exhaustive": true,
        "truncated_files": 0,
        "results": results,
    })
    .to_string()
}

pub(crate) fn session_project_filter_from_request(request_line: &str) -> Vec<String> {
    let Some(raw) = query_param(request_line, "projects") else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<String>>(&raw) {
        Ok(values) => values,
        Err(_) => vec![raw],
    }
}

pub(crate) fn normalize_session_project_filter(project_filter: &[String]) -> HashSet<String> {
    project_filter
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub(crate) fn session_project_directory_value(session: &serde_json::Value) -> Option<String> {
    for key in [
        "project_root",
        "projectRoot",
        "project_dir",
        "projectDir",
        "project",
        "cwd",
        "workdir",
        "workDir",
    ] {
        let Some(value) = value_str(session, key) else {
            continue;
        };
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub(crate) fn session_project_matches_filter(
    session: &serde_json::Value,
    project_filter: &HashSet<String>,
) -> bool {
    if project_filter.is_empty() {
        return true;
    }
    match session_project_directory_value(session) {
        Some(path) => project_filter.contains(&path),
        None => false,
    }
}

pub(crate) fn session_log_search_file_path(
    home: &Path,
    source: &str,
    session_id: &str,
    session_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = session_path {
        if source == "intendant" && path.is_dir() {
            return Some(path.join("session.jsonl"));
        }
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }

    match source {
        "intendant" => {
            Some(resolve_bare_session_dir_from_home(home, session_id)?.join("session.jsonl"))
        }
        "codex" => find_codex_session_file(home, session_id),
        "claude-code" => find_claude_session_file(home, session_id),
        "gemini" => find_gemini_session_file(home, session_id),
        "kimi" => {
            let location = kimi_history::find_kimi_session_from_home(home, session_id)?;
            Some(location.selected_agent(session_id)?.wire_path.clone())
        }
        _ => None,
    }
}

pub(crate) fn find_claude_session_file(home: &Path, session_id: &str) -> Option<PathBuf> {
    // Exact-name lookup: the direct per-project probe (and walk
    // fallback) replaces a store-wide walk + mtime sort whose ordering
    // never mattered for finding one stem.
    find_claude_session_file_for_transcript(home, session_id)
}

pub(crate) fn find_gemini_session_file(home: &Path, session_id: &str) -> Option<PathBuf> {
    // Exact-id lookup: the cached transcript resolver verifies one
    // remembered file per repeat fetch instead of read+parsing every
    // chat in the store under an mtime sort that never mattered here.
    find_gemini_session_file_for_transcript(home, session_id)
}

pub(crate) fn search_session_log_file(
    path: &Path,
    query: &str,
    terms: &[String],
    mode: SessionLogSearchMode,
    deleted_external_sessions: &HashSet<(String, String)>,
) -> Option<(usize, Vec<serde_json::Value>)> {
    let file = std::fs::File::open(path).ok()?;
    let reader = std::io::BufReader::new(file);
    let candidates = reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| session_log_search_candidate_from_line(&line));
    Some(search_session_log_candidates(
        candidates,
        query,
        terms,
        mode,
        deleted_external_sessions,
    ))
}

pub(crate) fn normalize_session_source_filter(source_filter: &str) -> String {
    let value = source_filter.trim().to_ascii_lowercase();
    match value.as_str() {
        "" | "all" => "all".to_string(),
        "external" => "external".to_string(),
        "intendant" | "gemini" => value,
        "claude" => "claude-code".to_string(),
        other => crate::external_agent::AgentBackend::from_str_loose(other)
            .map(|backend| backend.as_short_str().to_string())
            .unwrap_or_else(|| "all".to_string()),
    }
}

fn search_parsed_external_session(
    home: &Path,
    source: &str,
    session_id: &str,
    query: &str,
    terms: &[String],
    mode: SessionLogSearchMode,
    deleted_external_sessions: &HashSet<(String, String)>,
) -> Option<(usize, Vec<serde_json::Value>)> {
    let entries = external_session_entries_from_home_arc(home, source, session_id)?;
    let candidates = entries.iter().map(|entry| SessionLogSearchCandidate {
        ts: entry
            .get("ts")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        source: entry
            .get("source")
            .and_then(|value| value.as_str())
            .unwrap_or(source)
            .to_string(),
        level: entry
            .get("level")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        event: entry
            .get("event")
            .or_else(|| entry.get("kind"))
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        text: entry
            .get("content")
            .and_then(|value| value.as_str())
            .or_else(|| entry.get("stdout").and_then(|value| value.as_str()))
            .unwrap_or("")
            .to_string(),
        is_user: entry.get("source").and_then(|value| value.as_str()) == Some("user"),
    });
    Some(search_session_log_candidates(
        candidates,
        query,
        terms,
        mode,
        deleted_external_sessions,
    ))
}

pub(crate) fn session_source_matches_filter(source: &str, source_filter: &str) -> bool {
    match source_filter {
        "all" => true,
        "external" => source != "intendant",
        "claude" | "claude-code" => source == "claude-code",
        other => source == other,
    }
}

pub(crate) fn session_log_search_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|term| term.trim().to_ascii_lowercase())
        .filter(|term| !term.is_empty())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionLogSearchMode {
    AllKeywords,
    ExactPhrase,
    AnyKeywordSession,
    UserMessageAllKeywords,
}

impl SessionLogSearchMode {
    pub(crate) fn from_query(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "exact" | "exact_phrase" | "phrase" => Self::ExactPhrase,
            "any" | "any_keyword" | "any_keyword_session" => Self::AnyKeywordSession,
            "user" | "user_message" | "user_message_all_keywords" => Self::UserMessageAllKeywords,
            _ => Self::AllKeywords,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AllKeywords => "all_keywords",
            Self::ExactPhrase => "exact_phrase",
            Self::AnyKeywordSession => "any_keyword_session",
            Self::UserMessageAllKeywords => "user_message_all_keywords",
        }
    }

    pub(crate) fn has_search_input(self, query: &str, terms: &[String]) -> bool {
        match self {
            Self::ExactPhrase => !query.trim().is_empty(),
            _ => !terms.is_empty(),
        }
    }
}

pub(crate) fn search_session_log_candidates<I>(
    candidates: I,
    query: &str,
    terms: &[String],
    mode: SessionLogSearchMode,
    deleted_external_sessions: &HashSet<(String, String)>,
) -> (usize, Vec<serde_json::Value>)
where
    I: IntoIterator<Item = SessionLogSearchCandidate>,
{
    let mut matches = 0usize;
    let mut snippets = Vec::new();
    let snippet_needles = if mode == SessionLogSearchMode::ExactPhrase {
        vec![query.trim().to_ascii_lowercase()]
    } else {
        terms.to_vec()
    };

    for candidate in candidates {
        if session_log_candidate_is_deleted_external_reference(
            &candidate,
            deleted_external_sessions,
        ) {
            continue;
        }
        if candidate.text.trim().is_empty()
            || !session_log_candidate_matches(&candidate, query, terms, mode)
        {
            continue;
        }
        matches += 1;
        if snippets.len() < SESSION_LOG_SEARCH_SNIPPETS_PER_SESSION {
            snippets.push(serde_json::json!({
                "ts": candidate.ts,
                "source": candidate.source,
                "level": candidate.level,
                "event": candidate.event,
                "content": session_log_match_snippet(
                    &candidate.text,
                    &snippet_needles,
                    SESSION_LOG_SEARCH_SNIPPET_CHARS
                ),
            }));
        }
    }

    (matches, snippets)
}

pub(crate) fn session_log_candidate_is_deleted_external_reference(
    candidate: &SessionLogSearchCandidate,
    deleted_external_sessions: &HashSet<(String, String)>,
) -> bool {
    if deleted_external_sessions.is_empty() {
        return false;
    }

    if candidate.event == "presence_log"
        && candidate.text.contains("ControlMsg:")
        && candidate.text.contains("CreateSession")
    {
        return true;
    }

    deleted_external_sessions
        .iter()
        .any(|(_source, id)| !id.is_empty() && candidate.text.contains(id))
}

pub(crate) fn session_log_candidate_matches(
    candidate: &SessionLogSearchCandidate,
    query: &str,
    terms: &[String],
    mode: SessionLogSearchMode,
) -> bool {
    match mode {
        SessionLogSearchMode::AllKeywords => text_matches_session_terms(&candidate.text, terms),
        SessionLogSearchMode::ExactPhrase => text_contains_session_phrase(&candidate.text, query),
        SessionLogSearchMode::AnyKeywordSession => {
            text_matches_any_session_term(&candidate.text, terms)
        }
        SessionLogSearchMode::UserMessageAllKeywords => {
            candidate.is_user && text_matches_session_terms(&candidate.text, terms)
        }
    }
}

pub(crate) struct SessionLogSearchCandidate {
    ts: String,
    source: String,
    level: String,
    event: String,
    text: String,
    is_user: bool,
}

pub(crate) fn session_log_search_candidate_from_line(
    line: &str,
) -> Option<SessionLogSearchCandidate> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Some(SessionLogSearchCandidate {
            ts: String::new(),
            source: String::new(),
            level: String::new(),
            event: String::new(),
            text: trimmed.to_string(),
            is_user: false,
        });
    };

    let mut parts = Vec::new();
    collect_session_log_search_strings(&value, &mut parts);
    let text = if parts.is_empty() {
        trimmed.to_string()
    } else {
        parts.join("\n")
    };

    Some(SessionLogSearchCandidate {
        ts: value
            .get("ts")
            .or_else(|| value.get("timestamp"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        source: value
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        level: value
            .get("level")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        event: value
            .get("event")
            .or_else(|| value.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        text,
        is_user: session_log_json_is_user_message(&value),
    })
}

pub(crate) fn session_log_json_is_user_message(value: &serde_json::Value) -> bool {
    if value.get("event").and_then(|v| v.as_str()) == Some("info")
        && value
            .get("message")
            .and_then(|v| v.as_str())
            .is_some_and(|text| text.starts_with("[user] "))
    {
        return true;
    }
    [
        value.get("source"),
        value.get("role"),
        value.get("type"),
        value.pointer("/payload/source"),
        value.pointer("/payload/role"),
        value.pointer("/payload/type"),
        value.pointer("/message/role"),
        value.pointer("/message/type"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|v| v.as_str())
    .any(|value| matches!(value.to_ascii_lowercase().as_str(), "user" | "user_message"))
}

pub(crate) fn collect_session_log_search_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(value) => {
            if value.trim().is_empty() {
                return;
            }
            out.push(value.to_string());
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_session_log_search_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for value in map.values() {
                collect_session_log_search_strings(value, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn text_matches_session_terms(text: &str, terms: &[String]) -> bool {
    let haystack = text.to_ascii_lowercase();
    terms.iter().all(|term| haystack.contains(term))
}

pub(crate) fn text_matches_any_session_term(text: &str, terms: &[String]) -> bool {
    let haystack = text.to_ascii_lowercase();
    terms.iter().any(|term| haystack.contains(term))
}

pub(crate) fn text_contains_session_phrase(text: &str, phrase: &str) -> bool {
    let phrase = phrase.trim().to_ascii_lowercase();
    !phrase.is_empty() && text.to_ascii_lowercase().contains(&phrase)
}

pub(crate) fn session_log_match_snippet(text: &str, terms: &[String], max_chars: usize) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let total_chars = compact.chars().count();
    if total_chars <= max_chars {
        return compact;
    }

    let lower = compact.to_ascii_lowercase();
    let match_byte = terms
        .iter()
        .filter_map(|term| lower.find(term))
        .min()
        .unwrap_or(0);
    let match_char = compact[..match_byte].chars().count();
    let start_char = match_char.saturating_sub(max_chars / 3);
    let end_char = (start_char + max_chars).min(total_chars);
    let mut snippet: String = compact
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    if start_char > 0 {
        snippet.insert_str(0, "...");
    }
    if end_char < total_chars {
        snippet.push_str("...");
    }
    snippet
}
