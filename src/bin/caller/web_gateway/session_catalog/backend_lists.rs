//! Per-backend session listing: the codex accumulator + index skeleton,
//! claude/gemini list rows, session-file lookup, and external detail entry.

use super::*;

#[derive(Default)]
pub(crate) struct CodexSessionListAccumulator {
    pub(crate) id: Option<String>,
    pub(crate) created_at: Option<String>,
    pub(crate) session_cwd: Option<String>,
    pub(crate) turn_cwd: Option<String>,
    pub(crate) command_cwd: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) lineage: SessionLineageMetadata,
    pub(crate) provider: Option<String>,
    pub(crate) usage: SessionUsage,
    pub(crate) first_usage_event: Option<CodexUsageEvent>,
    // Deltas from events without a parseable timestamp; folded into the
    // file-mtime day bucket at finish(), matching how the old
    // event-replay path bucketed undated events.
    pub(crate) undated_usage: SessionUsage,
    pub(crate) daily_usage: BTreeMap<String, SessionUsage>,
    pub(crate) goal: Option<SessionGoal>,
    pub(crate) task_started_turns: u64,
    pub(crate) saw_user_message_event: bool,
    pub(crate) event_user_turns: Vec<Option<String>>,
    pub(crate) fallback_user_turns: Vec<Option<String>>,
    // Assistant prose for the row preview (message-typed response items
    // only — tool payloads have other types). User preview texts derive
    // from the turn vectors above at finish(), which already handle
    // injected-text filtering and thread rollbacks.
    pub(crate) preview_assistant_texts: Vec<String>,
}

impl CodexSessionListAccumulator {
    pub(crate) fn new() -> Self {
        Self {
            provider: Some("Codex".to_string()),
            ..Self::default()
        }
    }

    pub(crate) fn process_line(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() || !codex_line_may_affect_session_list(line) {
            return;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        match obj.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "session_meta" => {
                if let Some(payload) = obj.get("payload") {
                    self.id = self.id.take().or_else(|| value_str(payload, "id"));
                    self.lineage
                        .merge_missing_from(session_lineage_from_codex_payload(payload));
                    self.created_at = self
                        .created_at
                        .take()
                        .or_else(|| value_str(payload, "timestamp"));
                    if let Some(value) = value_str(payload, "cwd") {
                        if self.session_cwd.is_none() {
                            self.session_cwd = Some(value);
                        }
                    }
                    self.model = self.model.take().or_else(|| value_str(payload, "model"));
                    self.provider = value_str(payload, "model_provider").or(self.provider.take());
                }
            }
            "turn_context" => {
                if let Some(payload) = obj.get("payload") {
                    if let Some(value) = value_str(payload, "cwd") {
                        if self.session_cwd.is_none() {
                            self.session_cwd = Some(value.clone());
                        }
                        self.turn_cwd = Some(value);
                    }
                    self.model = self.model.take().or_else(|| value_str(payload, "model"));
                }
            }
            "event_msg" => {
                if let Some(payload) = obj.get("payload") {
                    let payload_type = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if payload_type.starts_with("exec_command") {
                        if let Some(value) = value_str(payload, "cwd") {
                            self.command_cwd = Some(value);
                        }
                    }
                    match payload_type {
                        "task_started" => {
                            self.task_started_turns += 1;
                        }
                        "token_count" => {
                            if let Some(parsed) = codex_session_usage_from_payload(payload) {
                                self.record_token_usage(value_str(&obj, "timestamp"), parsed);
                            }
                        }
                        "thread_goal_updated" => {
                            self.goal = codex_session_goal_from_thread_payload(payload);
                        }
                        "thread_goal_cleared" => {
                            self.goal = None;
                        }
                        "user_message" => {
                            self.saw_user_message_event = true;
                            let text = value_str(payload, "message")
                                .filter(|s| !s.trim().is_empty())
                                .map(|s| compact_text(&s, 180));
                            self.event_user_turns.push(text);
                        }
                        "thread_rolled_back" => {
                            let num_turns = payload
                                .get("num_turns")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            for _ in 0..num_turns {
                                let _ = self.event_user_turns.pop();
                                let _ = self.fallback_user_turns.pop();
                            }
                            self.task_started_turns =
                                self.task_started_turns.saturating_sub(num_turns);
                        }
                        _ => {}
                    }
                }
            }
            "response_item" => {
                if let Some(payload) = obj.get("payload") {
                    if let Some(value) = codex_exec_command_workdir(payload) {
                        self.command_cwd = Some(value);
                    }
                    if let Some((role, text)) = codex_payload_text(payload) {
                        if role == "user" && !is_codex_injected_user_text(&text) {
                            self.fallback_user_turns
                                .push(Some(compact_text(&text, 180)));
                        }
                        if role == "assistant"
                            && self.preview_assistant_texts.len() < SESSION_PREVIEW_ROLE_SLOTS
                        {
                            let compacted = compact_text(&text, SESSION_PREVIEW_TEXT_CHARS);
                            if !compacted.is_empty() {
                                self.preview_assistant_texts.push(compacted);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn clear_token_usage(&mut self) {
        self.usage = SessionUsage::default();
        self.first_usage_event = None;
        self.undated_usage = SessionUsage::default();
        self.daily_usage.clear();
    }

    pub(crate) fn record_token_usage(&mut self, timestamp: Option<String>, parsed: SessionUsage) {
        let delta = parsed.saturating_sub(self.usage);
        if !delta.is_empty() {
            if let Some(day) = usage_day_from_timestamp(timestamp.as_deref()) {
                self.daily_usage.entry(day).or_default().add(delta);
            } else {
                self.undated_usage.add(delta);
            }
        }
        self.usage = parsed;
        if self.first_usage_event.is_none() {
            self.first_usage_event = Some(CodexUsageEvent {
                timestamp,
                usage: parsed,
            });
        }
    }

    pub(crate) fn finish(self, path: &Path) -> Option<CodexSessionListSummary> {
        let id = self.id?;
        let task = self
            .event_user_turns
            .iter()
            .find_map(|t| t.clone())
            .or_else(|| self.fallback_user_turns.iter().find_map(|t| t.clone()));
        let turns = if self.saw_user_message_event {
            self.event_user_turns.len() as u64
        } else if self.task_started_turns > 0 {
            self.task_started_turns
        } else if !self.fallback_user_turns.is_empty() {
            self.fallback_user_turns.len() as u64
        } else {
            0
        };
        let effective_cwd = self
            .command_cwd
            .or(self.turn_cwd)
            .or_else(|| self.session_cwd.clone());
        let file_updated_at = file_mtime_string(path);
        let mut daily_usage = self.daily_usage;
        if !self.undated_usage.is_empty() {
            if let Some(day) = usage_day_from_timestamp(file_updated_at.as_deref()) {
                daily_usage.entry(day).or_default().add(self.undated_usage);
            }
        }
        // User texts follow the same preference as `turns`: event-stream
        // user_message turns when present, response-item fallbacks
        // otherwise (both already rollback-adjusted and injection-filtered).
        // Rollout excerpts don't interleave the two role streams by
        // timestamp, so entries group users-first.
        let user_turns = if self.saw_user_message_event {
            &self.event_user_turns
        } else {
            &self.fallback_user_turns
        };
        let mut preview_builder = SessionPreviewBuilder::default();
        for text in user_turns.iter().flatten().take(SESSION_PREVIEW_ROLE_SLOTS) {
            preview_builder.push_user(text);
        }
        for text in &self.preview_assistant_texts {
            preview_builder.push_assistant(text);
        }
        let preview = preview_builder.into_value();
        Some(CodexSessionListSummary {
            id,
            created_at: self.created_at,
            session_cwd: self.session_cwd,
            effective_cwd,
            model: self.model,
            lineage: self.lineage,
            provider: self.provider,
            usage: self.usage,
            first_usage_event: self.first_usage_event,
            daily_usage,
            goal: self.goal,
            task,
            turns,
            file_updated_at,
            bytes: file_size(path),
            preview,
        })
    }
}

pub(crate) fn process_codex_session_list_prefix(
    path: &Path,
    acc: &mut CodexSessionListAccumulator,
) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let mut reader = std::io::BufReader::new(file);
    let mut bytes_read = 0u64;
    for _ in 0..CODEX_SESSION_LIST_PREFIX_LINE_LIMIT {
        let mut line = String::new();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(n as u64);
        acc.process_line(&line);
        if bytes_read >= CODEX_SESSION_LIST_PREFIX_READ_LIMIT {
            break;
        }
    }
}

/// Skip full-file token-count scans above 64 MiB: the bounded tail read right
/// after this call still extracts the latest token_count usage without reading
/// multi-GB runaway rollouts from byte 0 on every session-list refresh.
const CODEX_FULL_TOKEN_SCAN_MAX_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) fn process_codex_token_counts_full(path: &Path, acc: &mut CodexSessionListAccumulator) {
    if file_size(path) > CODEX_FULL_TOKEN_SCAN_MAX_BYTES {
        return;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let reader = std::io::BufReader::new(file);
    let mut saw_usage = false;
    let mut parsed_events = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"token_count\"") {
            continue;
        }
        let Some((_, timestamp, usage)) = codex_token_count_usage_from_line(line) else {
            continue;
        };
        saw_usage = true;
        parsed_events.push((timestamp, usage));
    }
    if !saw_usage {
        return;
    }
    acc.clear_token_usage();
    for (timestamp, usage) in parsed_events {
        acc.record_token_usage(Some(timestamp), usage);
    }
}

pub(crate) fn codex_session_list_summary_from_excerpt(
    path: &Path,
) -> Option<CodexSessionListSummary> {
    let len = file_size(path);
    let mut acc = CodexSessionListAccumulator::new();
    if len <= EXTERNAL_SESSION_READ_LIMIT.saturating_mul(2) {
        let contents = read_text_head_tail(
            path,
            EXTERNAL_SESSION_READ_LIMIT,
            EXTERNAL_SESSION_READ_LIMIT,
        )?;
        for line in contents.lines() {
            acc.process_line(line);
        }
    } else {
        process_codex_session_list_prefix(path, &mut acc);
        process_codex_token_counts_full(path, &mut acc);
        if let Some(tail) = read_text_tail(path, EXTERNAL_SESSION_READ_LIMIT) {
            for line in tail.lines() {
                acc.process_line(line);
            }
        }
    }
    acc.finish(path)
}

pub(crate) fn codex_session_list_summary_from_file(path: &Path) -> Option<CodexSessionListSummary> {
    let key = session_list_cache_key("codex", path, SESSION_ROW_PREVIEW_FORMAT)?;
    if let Some(entry) = cached_codex_session_list_entry(&key) {
        return Some(entry.summary);
    }

    let summary = codex_session_list_summary_from_excerpt(path)?;
    store_codex_session_list_entry(key, summary.clone());
    Some(summary)
}

/// Resolve Codex's home directory for a home-scoped session scan.
///
/// Codex writes session rollouts under `$CODEX_HOME` when that env var is set
/// (common on managed/headless installs), so the dashboard scan for the active
/// user must honor it rather than assuming `~/.codex`. For explicit alternate
/// homes, keep the scan scoped to that home; otherwise tests and targeted
/// home scans can accidentally read the live user's Codex sessions.
pub(crate) fn codex_dir(home: &Path) -> PathBuf {
    if home != crate::platform::home_dir() {
        return home.join(".codex");
    }

    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".codex"))
}

#[allow(dead_code)]
pub(crate) fn list_codex_sessions(home: &Path) -> Vec<serde_json::Value> {
    list_codex_sessions_with_limit(home, EXTERNAL_SESSION_SCAN_LIMIT)
}

pub(crate) fn read_codex_session_index_for_list(index_path: &Path) -> Option<String> {
    read_text_tail(index_path, CODEX_SESSION_INDEX_TAIL_READ_LIMIT)
}

pub(crate) fn list_codex_index_skeleton_sessions_with_limit(
    home: &Path,
    limit: usize,
) -> Vec<serde_json::Value> {
    let codex = codex_dir(home);
    let index_path = codex.join("session_index.jsonl");
    let Some(contents) = read_codex_session_index_for_list(&index_path) else {
        return Vec::new();
    };
    let mut rows: HashMap<String, serde_json::Value> = HashMap::new();
    for line in contents.lines() {
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(id) = value_str(&obj, "id") else {
            continue;
        };
        let updated_at = value_str(&obj, "updated_at");
        let name = codex_thread_display_name(value_str(&obj, "thread_name"));
        rows.insert(
            id.clone(),
            external_session_json(
                "codex",
                "Codex",
                id.clone(),
                id,
                None,
                updated_at,
                name,
                None,
                "Codex",
                None,
                0,
                None,
                None,
                None,
                0,
            ),
        );
    }
    let deleted_external_sessions = read_deleted_external_sessions(home);
    let mut rows = rows.into_values().collect::<Vec<_>>();
    if !deleted_external_sessions.is_empty() {
        rows.retain(|session| {
            !session_matches_deleted_external(session, &deleted_external_sessions)
        });
    }
    crate::session_names::apply_session_name_overlays(home, &mut rows);
    crate::session_config::apply_overlays_to_sessions(home, &mut rows);
    sort_sessions_newest_first(&mut rows);
    rows.truncate(limit);
    rows
}

pub(crate) fn list_codex_sessions_with_limit(
    home: &Path,
    scan_limit: usize,
) -> Vec<serde_json::Value> {
    let codex = codex_dir(home);
    let mut rows: HashMap<String, serde_json::Value> = HashMap::new();
    let mut model_by_id: HashMap<String, String> = HashMap::new();
    let mut parent_by_id: HashMap<String, String> = HashMap::new();
    let mut path_by_id: HashMap<String, PathBuf> = HashMap::new();
    let index_path = codex.join("session_index.jsonl");
    if let Some(contents) = read_codex_session_index_for_list(&index_path) {
        for line in contents.lines() {
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let Some(id) = value_str(&obj, "id") else {
                continue;
            };
            let updated_at = value_str(&obj, "updated_at");
            let name = codex_thread_display_name(value_str(&obj, "thread_name"));
            rows.insert(
                id.clone(),
                external_session_json(
                    "codex",
                    "Codex",
                    id.clone(),
                    id,
                    None,
                    updated_at,
                    name,
                    None,
                    "Codex",
                    None,
                    0,
                    None,
                    None,
                    Some(index_path.to_string_lossy().to_string()),
                    file_size(&index_path),
                ),
            );
        }
    }

    let mut files = collect_recent_files_keyed(&codex.join("sessions"), ".jsonl", scan_limit);
    files.extend(collect_recent_files_keyed(
        &codex.join("archived_sessions"),
        ".jsonl",
        scan_limit,
    ));
    // Keys carried out of the walks: no re-stat per comparison.
    files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    files.truncate(scan_limit);
    let mut summaries = Vec::new();
    for (_, path) in files {
        let Some(summary) = codex_session_list_summary_from_file(&path) else {
            continue;
        };
        let id = summary.id.clone();
        if let Some(model) = summary.model.clone() {
            model_by_id.insert(id.clone(), model);
        }
        if let Some(parent_id) = summary.lineage.parent_id.clone() {
            parent_by_id.insert(id, parent_id);
        }
        path_by_id.insert(summary.id.clone(), path.clone());
        summaries.push((path, summary));
    }

    let mut parent_cutoffs_by_id: HashMap<String, Vec<i64>> = HashMap::new();
    for (_, summary) in &summaries {
        let Some(parent_id) = summary.lineage.parent_id.as_ref() else {
            continue;
        };
        if !path_by_id.contains_key(parent_id) {
            continue;
        }
        let cutoff = summary
            .created_at
            .as_deref()
            .map(timestamp_sort_secs)
            .unwrap_or(0);
        if cutoff > 0 {
            parent_cutoffs_by_id
                .entry(parent_id.clone())
                .or_default()
                .push(cutoff);
        }
    }

    let mut parent_cutoffs = parent_cutoffs_by_id
        .into_iter()
        .filter_map(|(parent_id, cutoffs)| {
            path_by_id
                .get(&parent_id)
                .map(|path| (parent_id, file_size(path), cutoffs))
        })
        .collect::<Vec<_>>();
    parent_cutoffs.sort_by(|a, b| b.2.len().cmp(&a.2.len()).then(a.1.cmp(&b.1)));

    let mut exact_parent_baselines: HashMap<(String, i64), Option<SessionUsage>> = HashMap::new();
    let mut remaining_exact_scan_budget = CODEX_PARENT_BASELINE_SCAN_BUDGET_BYTES;
    for (parent_id, parent_bytes, cutoffs) in parent_cutoffs {
        if parent_bytes > CODEX_PARENT_BASELINE_MAX_FILE_BYTES
            || parent_bytes > remaining_exact_scan_budget
        {
            continue;
        }
        let Some(parent_path) = path_by_id.get(&parent_id) else {
            continue;
        };
        remaining_exact_scan_budget = remaining_exact_scan_budget.saturating_sub(parent_bytes);
        for (cutoff, usage) in codex_usage_baselines_from_file(parent_path, &cutoffs) {
            exact_parent_baselines.insert((parent_id.clone(), cutoff), usage);
        }
    }

    for (path, summary) in summaries {
        let id = summary.id.clone();
        let existing = rows.get(&id);
        let existing_task = existing
            .and_then(|v| value_str(v, "task"))
            .filter(|s| !is_codex_injected_user_text(s));
        let existing_name = existing.and_then(|v| value_str(v, "name"));
        let existing_updated_at = existing.and_then(|v| value_str(v, "updated_at"));
        let created_at = summary
            .created_at
            .clone()
            .or_else(|| summary.file_updated_at.clone());
        let updated_at = summary
            .file_updated_at
            .clone()
            .or(existing_updated_at)
            .or_else(|| created_at.clone());
        let project_root = derive_project_root_from_cwd(
            summary
                .session_cwd
                .as_deref()
                .or(summary.effective_cwd.as_deref()),
        );
        let mut session = external_session_json(
            "codex",
            "Codex",
            id.clone(),
            id.clone(),
            created_at,
            updated_at,
            existing_name,
            summary.task.clone().or(existing_task),
            summary.provider.as_deref().unwrap_or("Codex"),
            summary.model.clone(),
            summary.turns,
            project_root,
            summary.effective_cwd.clone(),
            Some(path.to_string_lossy().to_string()),
            summary.bytes,
        );
        summary.lineage.apply_to_session_json(&mut session);
        let parent_baseline = codex_parent_baseline_for_summary(&summary, &exact_parent_baselines);
        let usage = parent_baseline
            .map(|baseline| summary.usage.saturating_sub(baseline))
            .unwrap_or(summary.usage);
        apply_session_usage(&mut session, usage, summary.model.as_deref());
        let daily_usage = if summary.lineage.parent_id.is_some() {
            codex_daily_usage_with_baseline(&summary, parent_baseline)
        } else {
            summary.daily_usage.clone()
        };
        apply_session_daily_usage(&mut session, &daily_usage, summary.model.as_deref());
        if let Some(goal) = summary.goal.as_ref() {
            if let Some(obj) = session.as_object_mut() {
                obj.insert("goal".to_string(), serde_json::json!(goal));
                obj.insert("session_goal".to_string(), serde_json::json!(goal));
            }
        }
        if let Some(preview) = summary.preview.as_ref() {
            session["preview"] = preview.clone();
        }
        rows.insert(id, session);
    }

    let ids_missing_model = rows
        .iter()
        .filter_map(|(id, session)| {
            if value_str(session, "model").is_none() {
                Some(id.clone())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    for id in ids_missing_model {
        let Some(model) = resolve_codex_inherited_model(&id, &model_by_id, &parent_by_id) else {
            continue;
        };
        if let Some(session) = rows.get_mut(&id) {
            apply_session_model_and_reprice(session, &model);
        }
    }

    rows.into_values().collect()
}

/// Incremental fold state for [`claude_session_list_row_from_file`]. An
/// ACTIVE transcript invalidates its (len, mtime, ino) row-cache key on
/// every append, which used to re-parse the whole multi-MB file per list
/// rebuild, per live session, for as long as the agent runs — the
/// dominant steady CPU sink of the catalog. The accumulator checkpoints
/// the fold + consumed byte offset per path, so an append parses only
/// the suffix; identity/length/prefix-hash checks downgrade any rewrite
/// or replacement to the full re-parse.
#[derive(Clone, Default)]
struct ClaudeRowAccumulator {
    identity: Option<crate::platform::FileIdentity>,
    /// Head-hash over `prefix_hash_bytes` (≤ 4 KiB, and never more than
    /// the consumed range, so resumed and fresh captures compare the
    /// same window).
    prefix_hash16: String,
    prefix_hash_bytes: usize,
    /// Second rewrite-detection window: hash of the last
    /// `min(4096, consumed_len)` bytes ENDING at the consumed offset.
    /// The head window alone cannot exclude a rewrite past the first
    /// 4 KiB that also grows the file; requiring both narrows the
    /// undetected residual to a head-and-tail-preserving growth rewrite
    /// (documented, same contract as the message-search cursor).
    consumed_tail_hash16: String,
    /// Offset just past the last COMPLETE line folded.
    consumed_len: u64,
    /// Complete lines folded so far — continues the historical 0-based
    /// `line-{idx}` usage-dedup keys across resumed parses.
    lines_consumed: u64,
    created_at: Option<String>,
    updated_at: Option<String>,
    session_cwd: Option<String>,
    cwd: Option<String>,
    task: Option<String>,
    model: Option<String>,
    usage: SessionUsage,
    daily_usage: BTreeMap<String, SessionUsage>,
    seen_usage: HashSet<String>,
    turns: u64,
    preview: SessionPreviewBuilder,
}

impl ClaudeRowAccumulator {
    fn fold_line(&mut self, line: &str) {
        let line_idx = self.lines_consumed;
        self.lines_consumed += 1;
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        self.created_at = self
            .created_at
            .take()
            .or_else(|| value_str(&obj, "timestamp"));
        self.updated_at = value_str(&obj, "timestamp").or(self.updated_at.take());
        if let Some(value) = value_str(&obj, "cwd") {
            if self.session_cwd.is_none() {
                self.session_cwd = Some(value.clone());
            }
            self.cwd = Some(value);
        }
        let record_type = obj.get("type").and_then(|v| v.as_str());
        let record_is_meta = obj.get("isMeta").and_then(|v| v.as_bool()).unwrap_or(false);
        if record_type == Some("user") {
            self.turns += 1;
            if self.task.is_none() {
                if let Some(msg) = obj.get("message") {
                    if let Some(content) = msg.get("content").and_then(message_content_text) {
                        // Supervised sessions carry the Intendant bootstrap
                        // addendum on their first prompt; keep it out of the
                        // session title.
                        let user_text = content
                            .split(
                                crate::external_agent::claude_code::CLAUDE_CODE_BOOTSTRAP_ADDENDUM_MARKER,
                            )
                            .next()
                            .unwrap_or(&content)
                            .trim_end();
                        self.task = Some(compact_text(user_text, 180));
                    }
                }
            }
            // Preview wants real prompts only: prose text blocks (a
            // tool_result record is also type=user), never meta records.
            if !record_is_meta {
                if let Some(content) = obj
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(message_prose_text)
                {
                    let user_text = content
                        .split(
                            crate::external_agent::claude_code::CLAUDE_CODE_BOOTSTRAP_ADDENDUM_MARKER,
                        )
                        .next()
                        .unwrap_or(&content)
                        .trim_end();
                    self.preview.push_user(user_text);
                }
            }
        }
        if record_type == Some("assistant") && !record_is_meta {
            if let Some(content) = obj
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(message_prose_text)
            {
                self.preview.push_assistant(&content);
            }
        }
        if let Some(msg) = obj.get("message") {
            if self.model.is_none() {
                self.model = msg
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
            }
            if let Some(parsed) = msg.get("usage").and_then(claude_usage_from_message_usage) {
                let key = value_str(&obj, "requestId")
                    .or_else(|| value_str(msg, "id"))
                    .unwrap_or_else(|| format!("line-{line_idx}"));
                if self.seen_usage.insert(key) {
                    self.usage.add(parsed);
                    if let Some(day) =
                        usage_day_from_timestamp(value_str(&obj, "timestamp").as_deref())
                    {
                        self.daily_usage.entry(day).or_default().add(parsed);
                    }
                }
            }
        }
    }

    /// Whether the checkpoint may resume against the file's current state:
    /// same reliable identity, no truncation, unchanged consumed head AND
    /// unchanged consumed tail. Requiring both hash windows narrows the
    /// undetected rewrite to one that preserves the first 4 KiB, the last
    /// 4 KiB before the consumed offset, and grows the file — the same
    /// documented residual as the message-search cursor.
    fn resumable_for(&self, path: &Path, current_len: u64) -> bool {
        if current_len < self.consumed_len {
            return false;
        }
        let identity_ok = match (
            self.identity,
            crate::platform::FileIdentity::from_path(path).ok(),
        ) {
            (Some(saved), Some(current)) => {
                saved.is_reliable() && current.is_reliable() && saved == current
            }
            _ => false,
        };
        if !identity_ok {
            return false;
        }
        if self.consumed_tail_hash16.is_empty()
            || crate::message_search::cursor::tail_hash16_ending_at(path, self.consumed_len)
                .as_deref()
                != Some(self.consumed_tail_hash16.as_str())
        {
            return false;
        }
        crate::message_search::cursor::prefix_hash16_bytes(path, self.prefix_hash_bytes).as_deref()
            == Some(self.prefix_hash16.as_str())
    }

    fn render(self, path: &Path, session_id: String) -> serde_json::Value {
        let effective_cwd = self.cwd.or_else(|| self.session_cwd.clone());
        let project_root =
            derive_project_root_from_cwd(self.session_cwd.as_deref().or(effective_cwd.as_deref()));
        let mut session = external_session_json(
            "claude-code",
            "Claude Code",
            session_id.clone(),
            session_id,
            self.created_at
                .or_else(|| self.updated_at.clone())
                .or_else(|| file_mtime_string(path)),
            file_mtime_string(path).or(self.updated_at),
            None,
            self.task,
            "Claude Code",
            self.model.clone(),
            self.turns,
            project_root,
            effective_cwd,
            Some(path.to_string_lossy().to_string()),
            file_size(path),
        );
        apply_session_usage(&mut session, self.usage, self.model.as_deref());
        apply_session_daily_usage(&mut session, &self.daily_usage, self.model.as_deref());
        if let Some(preview) = self.preview.into_value() {
            session["preview"] = preview;
        }
        session
    }
}

/// Retained checkpoints for the incremental claude row fold, keyed by
/// transcript path. Bounded like the sibling row caches.
fn claude_row_accumulators() -> &'static Mutex<HashMap<PathBuf, ClaudeRowAccumulator>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, ClaudeRowAccumulator>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

const CLAUDE_ROW_ACCUMULATOR_CAP: usize = 256;

pub(crate) fn claude_session_list_row_from_file(path: &Path) -> Option<serde_json::Value> {
    let key = session_list_cache_key("claude-code", path, SESSION_ROW_PREVIEW_FORMAT)?;
    if let Some(row) = cached_session_list_row(&key) {
        return Some(row);
    }

    let session_id = path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    if session_id.is_empty() {
        return None;
    }
    let current_len = std::fs::metadata(path).ok()?.len();
    let checkpoint = claude_row_accumulators()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
    let mut acc = match checkpoint {
        Some(saved) if saved.resumable_for(path, current_len) => saved,
        _ => ClaudeRowAccumulator::default(),
    };
    // TOCTOU guard facts: what `resumable_for` just validated. Re-checked
    // AFTER the fold below — a rewrite landing between the validation and
    // the suffix read would merge new bytes onto stale fold state, and
    // re-hashing the rewritten file afterwards would legitimize the
    // corrupt checkpoint permanently.
    let resume_guard = (acc.consumed_len > 0).then(|| {
        (
            acc.prefix_hash_bytes,
            acc.prefix_hash16.clone(),
            acc.consumed_tail_hash16.clone(),
            acc.consumed_len,
        )
    });
    let mut consumed = crate::message_search::cursor::for_each_complete_line_from(
        path,
        acc.consumed_len,
        |line| acc.fold_line(line),
    )
    .ok()?;
    if let Some((saved_prefix_bytes, saved_prefix, saved_tail, saved_consumed)) = resume_guard {
        let still_plain_append =
            crate::message_search::cursor::prefix_hash16_bytes(path, saved_prefix_bytes).as_deref()
                == Some(saved_prefix.as_str())
                && crate::message_search::cursor::tail_hash16_ending_at(path, saved_consumed)
                    .as_deref()
                    == Some(saved_tail.as_str());
        if !still_plain_append {
            // Discard the merged fold; parse the whole file fresh.
            acc = ClaudeRowAccumulator::default();
            consumed =
                crate::message_search::cursor::for_each_complete_line_from(path, 0, |line| {
                    acc.fold_line(line)
                })
                .ok()?;
        }
    }
    acc.consumed_len = consumed;
    acc.identity = crate::platform::FileIdentity::from_path(path).ok();
    acc.prefix_hash_bytes =
        consumed.min(crate::message_search::cursor::PREFIX_HASH_BYTES as u64) as usize;
    acc.prefix_hash16 =
        crate::message_search::cursor::prefix_hash16_bytes(path, acc.prefix_hash_bytes)?;
    acc.consumed_tail_hash16 =
        crate::message_search::cursor::tail_hash16_ending_at(path, consumed)?;

    // Parity with the historical whole-file `.lines()` read: an
    // unterminated trailing line still renders into THIS row, but never
    // into the retained checkpoint (its bytes re-read once complete).
    let session = match read_unterminated_tail(path, consumed) {
        UnterminatedTail::None => acc.clone().render(path, session_id),
        UnterminatedTail::Tail(tail) => {
            let mut render = acc.clone();
            for piece in tail.split('\n') {
                let piece = piece.trim_end_matches('\r');
                if !piece.is_empty() {
                    render.fold_line(piece);
                }
            }
            render.render(path, session_id)
        }
        // A valid final record can legitimately exceed the tail cap (one
        // huge unterminated paste): silently omitting it would leave the
        // row permanently short on a stable file. Render such rows from
        // a full streaming `.lines()` pass instead — the checkpoint
        // (complete lines only) stays valid either way.
        UnterminatedTail::Oversized => claude_row_full_render(path, session_id)?,
    };

    {
        let mut cache = claude_row_accumulators()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len() >= CLAUDE_ROW_ACCUMULATOR_CAP && !cache.contains_key(path) {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), acc);
    }
    store_session_list_row(key, &session);
    Some(session)
}

/// In-memory bound on the unterminated-tail fast path; larger tails take
/// the full streaming render instead of being buffered here.
const CLAUDE_ROW_TAIL_CAP_BYTES: u64 = 4 * 1024 * 1024;

enum UnterminatedTail {
    /// The file ends exactly at the consumed offset.
    None,
    /// Bytes past the last complete line (a live writer mid-append).
    Tail(String),
    /// More tail bytes than the in-memory cap: the caller must render
    /// via the full streaming pass, never omit the record.
    Oversized,
}

fn read_unterminated_tail(path: &Path, from: u64) -> UnterminatedTail {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return UnterminatedTail::None;
    };
    let Ok(metadata) = file.metadata() else {
        return UnterminatedTail::None;
    };
    let len = metadata.len();
    if len <= from {
        return UnterminatedTail::None;
    }
    if len - from > CLAUDE_ROW_TAIL_CAP_BYTES {
        return UnterminatedTail::Oversized;
    }
    if file.seek(SeekFrom::Start(from)).is_err() {
        return UnterminatedTail::None;
    }
    let mut buf = Vec::with_capacity((len - from) as usize);
    if file
        .take(CLAUDE_ROW_TAIL_CAP_BYTES)
        .read_to_end(&mut buf)
        .is_err()
        || buf.is_empty()
    {
        return UnterminatedTail::None;
    }
    UnterminatedTail::Tail(String::from_utf8_lossy(&buf).into_owned())
}

/// Largest single record the full-render fallback will buffer. Records
/// beyond it are SKIPPED with a warning instead of being materialized —
/// the fallback exists to bound memory, so it must not itself allocate an
/// arbitrarily large line the way `.lines()` would. Tradeoff, documented:
/// a >32 MiB record does not contribute to that row's turns/usage/preview
/// (row-level metadata; message search and transcript serving still see
/// the file through their own lanes).
const CLAUDE_ROW_MAX_RECORD_BYTES: usize = 32 * 1024 * 1024;

/// Full streaming render including a final unterminated line (the
/// historical `.lines()` semantics) — the oversized-tail fallback —
/// with per-record memory bounded at `max_record_bytes`.
fn claude_row_full_render(path: &Path, session_id: String) -> Option<serde_json::Value> {
    claude_row_full_render_with_record_cap(path, session_id, CLAUDE_ROW_MAX_RECORD_BYTES)
}

fn claude_row_full_render_with_record_cap(
    path: &Path,
    session_id: String,
    max_record_bytes: usize,
) -> Option<serde_json::Value> {
    use std::io::BufRead as _;
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let mut acc = ClaudeRowAccumulator::default();
    let mut buf: Vec<u8> = Vec::new();
    let mut skipped_oversized = 0u64;
    loop {
        buf.clear();
        // Capped read: at most max_record_bytes + 1, so an over-cap line
        // is detected without ever buffering it whole.
        let bytes = std::io::Read::take(&mut reader, max_record_bytes as u64 + 1)
            .read_until(b'\n', &mut buf)
            .ok()?;
        if bytes == 0 {
            break;
        }
        if buf.len() > max_record_bytes {
            skipped_oversized += 1;
            if buf.last() != Some(&b'\n') {
                // Discard the rest of the over-cap line without buffering.
                loop {
                    let available = reader.fill_buf().ok()?;
                    if available.is_empty() {
                        break;
                    }
                    match available.iter().position(|&byte| byte == b'\n') {
                        Some(position) => {
                            reader.consume(position + 1);
                            break;
                        }
                        None => {
                            let discard = available.len();
                            reader.consume(discard);
                        }
                    }
                }
            }
            buf.clear();
            // fold_line numbering: the skipped record still occupies a
            // line slot so `line-{idx}` usage-dedup keys stay aligned
            // with a hypothetical uncapped parse.
            acc.lines_consumed += 1;
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        acc.fold_line(line.trim_end_matches(['\n', '\r']));
    }
    if skipped_oversized > 0 {
        eprintln!(
            "[session-catalog] {}: skipped {skipped_oversized} record(s) over {max_record_bytes} bytes in the full-render fallback (row metadata omits them)",
            path.display()
        );
    }
    Some(acc.render(path, session_id))
}

#[allow(dead_code)]
pub(crate) fn list_claude_sessions(home: &Path) -> Vec<serde_json::Value> {
    list_claude_sessions_with_limit(home, EXTERNAL_SESSION_SCAN_LIMIT)
}

pub(crate) fn list_claude_sessions_with_limit(
    home: &Path,
    scan_limit: usize,
) -> Vec<serde_json::Value> {
    let files = collect_recent_files(&home.join(".claude").join("projects"), ".jsonl", scan_limit);
    let mut rows = Vec::new();
    for path in files {
        if let Some(session) = claude_session_list_row_from_file(&path) {
            rows.push(session);
        }
    }
    rows
}

pub(crate) fn gemini_project_roots(home: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let path = home.join(".gemini").join("projects.json");
    let Ok(contents) = std::fs::read_to_string(path) else {
        return out;
    };
    let Ok(obj) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return out;
    };
    let Some(projects) = obj.get("projects").and_then(|v| v.as_object()) else {
        return out;
    };
    for (root, alias) in projects {
        if let Some(alias) = alias.as_str() {
            out.insert(alias.to_string(), root.to_string());
        }
    }
    out
}

pub(crate) fn gemini_session_list_row_from_file(
    path: &Path,
    roots: &HashMap<String, String>,
    roots_fingerprint: &str,
) -> Option<serde_json::Value> {
    if path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        != Some("chats")
    {
        return None;
    }
    let key = session_list_cache_key(
        "gemini",
        path,
        format!("{SESSION_ROW_PREVIEW_FORMAT}:{roots_fingerprint}"),
    )?;
    if let Some(row) = cached_session_list_row(&key) {
        return Some(row);
    }

    let contents = std::fs::read_to_string(path).ok()?;
    let obj = serde_json::from_str::<serde_json::Value>(&contents).ok()?;
    let session_id = value_str(&obj, "sessionId")?;
    let alias = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(|s| s.to_string());
    let mut task = None;
    let mut turns = 0u64;
    let mut model = value_str(&obj, "model");
    let mut usage = SessionUsage::default();
    let mut daily_usage: BTreeMap<String, SessionUsage> = BTreeMap::new();
    let mut preview = SessionPreviewBuilder::default();
    let session_started_at = value_str(&obj, "startTime");
    if let Some(messages) = obj.get("messages").and_then(|v| v.as_array()) {
        for msg in messages {
            model = model.or_else(|| value_str(msg, "model"));
            if let Some(parsed) = msg.get("tokens").and_then(gemini_usage_from_tokens) {
                usage.add(parsed);
                let timestamp = value_str(msg, "timestamp")
                    .or_else(|| value_str(msg, "createdAt"))
                    .or_else(|| value_str(msg, "time"))
                    .or_else(|| session_started_at.clone());
                if let Some(day) = usage_day_from_timestamp(timestamp.as_deref()) {
                    daily_usage.entry(day).or_default().add(parsed);
                }
            }
            let role = msg
                .get("role")
                .or_else(|| msg.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if role == "user" {
                turns += 1;
                let text = msg
                    .get("text")
                    .or_else(|| msg.get("message"))
                    .or_else(|| msg.get("content"))
                    .and_then(message_content_text);
                if let Some(text) = text {
                    if task.is_none() {
                        task = Some(compact_text(&text, 180));
                    }
                    preview.push_user(&text);
                }
            } else if role == "assistant" || role == "model" {
                if let Some(text) = msg
                    .get("text")
                    .or_else(|| msg.get("message"))
                    .or_else(|| msg.get("content"))
                    .and_then(message_prose_text)
                {
                    preview.push_assistant(&text);
                }
            }
        }
    }
    let project_root = alias.as_ref().and_then(|a| roots.get(a).cloned());
    let cwd = project_root.clone();
    let mut session = external_session_json(
        "gemini",
        "Gemini CLI",
        session_id.clone(),
        session_id,
        value_str(&obj, "startTime").or_else(|| file_mtime_string(path)),
        file_mtime_string(path),
        None,
        task,
        "Gemini CLI",
        model.clone(),
        turns,
        project_root,
        cwd,
        Some(path.to_string_lossy().to_string()),
        file_size(path),
    );
    apply_session_usage(&mut session, usage, model.as_deref());
    apply_session_daily_usage(&mut session, &daily_usage, model.as_deref());
    if let Some(preview) = preview.into_value() {
        session["preview"] = preview;
    }
    store_session_list_row(key, &session);
    Some(session)
}

#[allow(dead_code)]
pub(crate) fn list_gemini_sessions(home: &Path) -> Vec<serde_json::Value> {
    list_gemini_sessions_with_limit(home, EXTERNAL_SESSION_SCAN_LIMIT)
}

pub(crate) fn list_gemini_sessions_with_limit(
    home: &Path,
    scan_limit: usize,
) -> Vec<serde_json::Value> {
    let roots = gemini_project_roots(home);
    let roots_fingerprint =
        file_dependency_fingerprint(&home.join(".gemini").join("projects.json"));
    let files = collect_recent_files(&home.join(".gemini").join("tmp"), ".json", scan_limit);
    let mut rows = Vec::new();
    for path in files {
        if let Some(session) = gemini_session_list_row_from_file(&path, &roots, &roots_fingerprint)
        {
            rows.push(session);
        }
    }
    rows
}

fn kimi_usage_to_session_usage(usage: kimi_history::KimiUsage) -> SessionUsage {
    SessionUsage {
        total_tokens: usage.total(),
        prompt_tokens: usage
            .input_other
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_creation),
        completion_tokens: usage.output,
        cache_creation_tokens: usage.cache_creation,
        cached_tokens: usage.cache_read,
    }
}

fn kimi_history_preview(history: &kimi_history::KimiAgentHistory) -> Option<serde_json::Value> {
    let mut preview = SessionPreviewBuilder::default();
    for entry in &history.entries {
        if entry
            .get("superseded")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let Some(content) = entry
            .get("content")
            .and_then(|value| value.as_str())
            .filter(|content| !content.trim().is_empty())
        else {
            continue;
        };
        match external_transcript_entry_role(entry) {
            Some("user") => preview.push_user(content),
            Some("assistant") => preview.push_assistant(content),
            _ => {}
        }
    }
    preview.into_value()
}

fn kimi_agent_row(
    location: &kimi_history::KimiSessionLocation,
    agent_location: &kimi_history::KimiAgentLocation,
    history: &kimi_history::KimiAgentHistory,
) -> serde_json::Value {
    let is_main = agent_location.id == kimi_history::KIMI_MAIN_AGENT;
    let session_id = if is_main {
        location.session_id.clone()
    } else {
        kimi_history::kimi_child_session_id(&location.session_id, &agent_location.id)
            .expect("validated Kimi agent id")
    };
    let created_at = history
        .created_at
        .clone()
        .or_else(|| location.created_at.clone());
    let updated_at = history
        .updated_at
        .clone()
        .or_else(|| location.updated_at.clone())
        .or_else(|| file_mtime_string(&agent_location.wire_path));
    let name = if is_main {
        location.title.clone()
    } else {
        Some(format!("Kimi subagent {}", agent_location.id))
    };
    let task = history
        .first_prompt
        .clone()
        .or_else(|| is_main.then(|| location.last_prompt.clone()).flatten());
    let path = if is_main {
        location.session_dir.clone()
    } else {
        agent_location.wire_path.clone()
    };
    let bytes = if is_main {
        location
            .all_dependency_paths()
            .map(file_size)
            .fold(0u64, u64::saturating_add)
    } else {
        file_size(&agent_location.wire_path)
    };
    let mut session = external_session_json(
        kimi_history::KIMI_SOURCE,
        kimi_history::KIMI_SOURCE_LABEL,
        session_id.clone(),
        session_id,
        created_at,
        updated_at,
        name,
        task,
        kimi_history::KIMI_SOURCE_LABEL,
        history.model.clone(),
        history.turns,
        derive_project_root_from_cwd(location.work_dir.as_deref()),
        location.work_dir.clone(),
        Some(path.to_string_lossy().to_string()),
        bytes,
    );
    apply_session_usage(
        &mut session,
        kimi_usage_to_session_usage(history.usage),
        history.model.as_deref(),
    );
    let daily_usage = history
        .daily_usage
        .iter()
        .map(|(day, usage)| (day.clone(), kimi_usage_to_session_usage(*usage)))
        .collect::<BTreeMap<_, _>>();
    apply_session_daily_usage(&mut session, &daily_usage, history.model.as_deref());
    if let Some(preview) = kimi_history_preview(history) {
        session["preview"] = preview;
    }
    session["agent_id"] = serde_json::json!(agent_location.id);
    if let Some(agent_type) = agent_location.agent_type.as_deref() {
        session["agent_type"] = serde_json::json!(agent_type);
    }
    if !is_main {
        let parent_agent_id = agent_location
            .parent_id
            .as_deref()
            .unwrap_or(kimi_history::KIMI_MAIN_AGENT);
        let parent_session_id = if parent_agent_id == kimi_history::KIMI_MAIN_AGENT {
            location.session_id.clone()
        } else {
            kimi_history::kimi_child_session_id(&location.session_id, parent_agent_id)
                .unwrap_or_else(|| location.session_id.clone())
        };
        session["parent_session_id"] = serde_json::json!(parent_session_id);
        session["parent_id"] = serde_json::json!(parent_session_id);
        session["relationship_kind"] = serde_json::json!("subagent");
        session["relationship"] = serde_json::json!("subagent");
        session["thread_source"] = serde_json::json!("subagent");
        session["role"] = serde_json::json!("sub-agent");
    }
    session
}

#[allow(dead_code)]
pub(crate) fn list_kimi_sessions(home: &Path) -> Vec<serde_json::Value> {
    list_kimi_sessions_with_limit(home, EXTERNAL_SESSION_SCAN_LIMIT)
}

pub(crate) fn list_kimi_sessions_with_limit(
    home: &Path,
    scan_limit: usize,
) -> Vec<serde_json::Value> {
    let locations = kimi_history::list_kimi_sessions_from_home(home, scan_limit);
    let mut rows = Vec::new();
    for location in locations {
        let dependency = files_dependency_fingerprint(location.all_dependency_paths());
        let keys = location
            .agents
            .iter()
            .map(|agent| {
                session_list_cache_key(
                    "kimi",
                    &agent.wire_path,
                    format!("kimi-row-v1:{dependency}:{}", agent.id),
                )
            })
            .collect::<Vec<_>>();
        let cached = keys
            .iter()
            .map(|key| key.as_ref().and_then(cached_session_list_row))
            .collect::<Vec<_>>();
        if cached.iter().all(Option::is_some) {
            rows.extend(cached.into_iter().flatten());
            continue;
        }

        let parsed = kimi_history::parse_kimi_session(location.clone());
        for ((agent_location, agent_history), key) in
            location.agents.iter().zip(parsed.agents.iter()).zip(keys)
        {
            let row = kimi_agent_row(&location, agent_location, agent_history);
            if let Some(key) = key {
                store_session_list_row(key, &row);
            }
            rows.push(row);
        }
    }
    rows
}

fn pi_usage_to_session_usage(usage: pi_history::PiUsage) -> SessionUsage {
    SessionUsage {
        total_tokens: usage.total,
        prompt_tokens: usage
            .input
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write),
        completion_tokens: usage.output,
        cache_creation_tokens: usage.cache_write,
        cached_tokens: usage.cache_read,
    }
}

fn pi_history_preview(history: &pi_history::PiSessionHistory) -> Option<serde_json::Value> {
    let mut preview = SessionPreviewBuilder::default();
    for entry in history.active_entries() {
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        let text = pi_history::pi_message_text(message);
        if text.trim().is_empty() {
            continue;
        }
        match message.get("role").and_then(serde_json::Value::as_str) {
            Some("user") => preview.push_user(&text),
            Some("assistant") => preview.push_assistant(&text),
            _ => {}
        }
    }
    preview.into_value()
}

fn pi_session_list_row(location: &pi_history::PiSessionLocation) -> Option<serde_json::Value> {
    let key = session_list_cache_key(
        "pi",
        &location.path,
        format!("pi-row-v1:{SESSION_ROW_PREVIEW_FORMAT}"),
    )?;
    if let Some(row) = cached_session_list_row(&key) {
        return Some(row);
    }
    let history = pi_history::parse_pi_session(location.clone());
    let provider = history
        .provider
        .as_deref()
        .unwrap_or(pi_history::PI_SOURCE_LABEL);
    let cwd = location.cwd.clone();
    let mut row = external_session_json(
        pi_history::PI_SOURCE,
        pi_history::PI_SOURCE_LABEL,
        location.session_id.clone(),
        location.session_id.clone(),
        location.created_at.clone(),
        history
            .updated_at
            .clone()
            .or_else(|| file_mtime_string(&location.path)),
        history.name.clone(),
        history
            .first_prompt
            .as_deref()
            .map(|prompt| compact_text(prompt, 180)),
        provider,
        history.model.clone(),
        history.turns,
        derive_project_root_from_cwd(cwd.as_deref()),
        cwd,
        Some(location.path.to_string_lossy().to_string()),
        file_size(&location.path),
    );
    apply_session_usage(
        &mut row,
        pi_usage_to_session_usage(history.usage),
        history.model.as_deref(),
    );
    let mut daily_usage = BTreeMap::<String, SessionUsage>::new();
    for record in &history.usage_records {
        if let Some(day) = usage_day_from_timestamp(record.timestamp.as_deref()) {
            daily_usage
                .entry(day)
                .or_default()
                .add(pi_usage_to_session_usage(record.usage));
        }
    }
    apply_session_daily_usage(&mut row, &daily_usage, history.model.as_deref());
    if let Some(preview) = pi_history_preview(&history) {
        row["preview"] = preview;
    }
    if let Some(thinking) = history.thinking {
        row["pi_thinking"] = serde_json::Value::String(thinking);
    }
    row["pi_agent_dir"] =
        serde_json::Value::String(location.agent_dir.to_string_lossy().to_string());
    if let Some(parent) = location.parent_session.as_ref() {
        row["parent_session_path"] =
            serde_json::Value::String(parent.to_string_lossy().to_string());
    }
    store_session_list_row(key, &row);
    Some(row)
}

#[allow(dead_code)]
pub(crate) fn list_pi_sessions(home: &Path) -> Vec<serde_json::Value> {
    list_pi_sessions_with_limit(home, EXTERNAL_SESSION_SCAN_LIMIT)
}

pub(crate) fn list_pi_sessions_with_limit(
    home: &Path,
    scan_limit: usize,
) -> Vec<serde_json::Value> {
    pi_history::list_pi_sessions_from_home(home, scan_limit)
        .iter()
        .filter_map(pi_session_list_row)
        .collect()
}

// Consolidated (message-search F3 phase 2): the streaming id reader moved
// to `external_agent::codex::rollout` (this file's copy was the canonical
// body), and the finder delegates to `codex_history`'s engine — which
// ported this file's filename fast path and adds the wrapper-index
// stored-path cache, so catalog lookups stop rescanning migrated homes.
pub(crate) use crate::external_agent::codex::rollout::codex_session_file_id;

pub(crate) fn find_codex_session_file(home: &Path, session_id: &str) -> Option<PathBuf> {
    crate::codex_history::find_codex_session_file_in(&codex_dir(home), home, session_id)
}

#[allow(dead_code)]
pub(crate) fn external_session_detail_from_home(
    home: &Path,
    source: &str,
    session_id: &str,
) -> Option<String> {
    external_session_detail_from_home_with_limit(home, source, session_id, None)
}

#[allow(dead_code)]
pub(crate) fn external_session_detail_from_home_with_limit(
    home: &Path,
    source: &str,
    session_id: &str,
    limit: Option<usize>,
) -> Option<String> {
    external_session_detail_from_home_with_page(home, source, session_id, limit, None)
}

pub(crate) fn external_session_detail_from_home_with_page(
    home: &Path,
    source: &str,
    session_id: &str,
    limit: Option<usize>,
    before: Option<usize>,
) -> Option<String> {
    let entries = external_session_entries_from_home(home, source, session_id)?;
    let effective_limit = limit.or(Some(EXTERNAL_SESSION_DETAIL_DEFAULT_ENTRY_LIMIT));
    let page = session_detail_page_entries(entries, effective_limit, before);
    Some(external_session_detail_body(session_id, page, None))
}

/// Shared assembly of the external session-detail body (the historical
/// field set — per-entry websocket text compaction included) plus the
/// optional additive `locate` object the anchored read (`locate.rs`)
/// attaches.
pub(crate) fn external_session_detail_body(
    session_id: &str,
    mut page: SessionDetailPageEntries,
    locate: Option<serde_json::Value>,
) -> String {
    for entry in &mut page.entries {
        compact_replay_entry_text_fields_for_websocket(entry);
    }

    let mut body = serde_json::json!({
        "session_id": session_id,
        "transcript_semantics": EXTERNAL_TRANSCRIPT_SEMANTICS,
        "entries": page.entries,
        "total_entries": page.total_entries,
        "page_start": page.page_start,
        "page_end": page.page_end,
        "has_older": page.page_start > 0,
        "frames": [],
    });
    if let Some(locate) = locate {
        body["locate"] = locate;
    }
    body.to_string()
}
