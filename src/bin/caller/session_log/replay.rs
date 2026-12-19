//! Inverse of the typed writer methods: reconstruct `AppEvent`s from parsed
//! `session.jsonl` entries (with turn-file span reads behind `file` fields),
//! used during replay/rehydration to drive frontends from a persisted log.

use super::*;

// ---------------------------------------------------------------------------
// Inverse: JSONL entry → AppEvent
// ---------------------------------------------------------------------------

/// Helper: parse a `u32` numeric field from the `data` block.
pub(crate) fn u32_from_data(data: Option<&serde_json::Value>, key: &str) -> Option<u32> {
    data?.get(key)?.as_u64().map(|v| v as u32)
}

pub(crate) fn read_event_file_span(
    entry: &serde_json::Value,
    log_dir: &Path,
    file_key: &str,
    offset_key: Option<&str>,
    len_key: Option<&str>,
) -> Option<String> {
    read_event_file_span_bounded(entry, log_dir, file_key, offset_key, len_key, None)
}

/// [`read_event_file_span`] with an optional byte bound: at most
/// `max_bytes` are read (span path) or kept (whole-file fallback), so
/// replaying a row whose sidecar holds tens of MiB never materializes the
/// full stream. A bounded read that lands mid-UTF-8-char is trimmed back
/// to the last complete char; invalid UTF-8 that is *not* a clip artifact
/// (an error more than one char short of the clipped end) keeps the
/// unbounded path's `None` so legacy fallbacks behave identically.
fn read_event_file_span_bounded(
    entry: &serde_json::Value,
    log_dir: &Path,
    file_key: &str,
    offset_key: Option<&str>,
    len_key: Option<&str>,
    max_bytes: Option<usize>,
) -> Option<String> {
    let rel = entry.get(file_key)?.as_str()?;
    let path = log_dir.join(rel);
    let data = entry.get("data");
    let offset = offset_key.and_then(|key| data?.get(key)?.as_u64());
    let len = len_key.and_then(|key| data?.get(key)?.as_u64());

    match (offset, len) {
        (Some(offset), Some(len)) => {
            let read_len = match max_bytes {
                Some(max) => (len as usize).min(max),
                None => len as usize,
            };
            let mut file = File::open(path).ok()?;
            file.seek(SeekFrom::Start(offset)).ok()?;
            let mut buf = vec![0_u8; read_len];
            file.read_exact(&mut buf).ok()?;
            let clipped = read_len < len as usize;
            match String::from_utf8(buf) {
                Ok(s) => Some(s),
                // Only a clipped read may trim: the recorded span is valid
                // UTF-8 as written, so an error within the final char of
                // the clipped buffer is the clip boundary, not corruption.
                Err(e) if clipped && e.utf8_error().valid_up_to() + 4 > read_len => {
                    let valid = e.utf8_error().valid_up_to();
                    let mut bytes = e.into_bytes();
                    bytes.truncate(valid);
                    String::from_utf8(bytes).ok()
                }
                Err(_) => None,
            }
        }
        _ => {
            let content = fs::read_to_string(path).ok()?;
            Some(match max_bytes {
                Some(max) if content.len() > max => {
                    crate::types::truncate_str(&content, max).to_string()
                }
                _ => content,
            })
        }
    }
}

pub(crate) fn read_model_response_content(
    entry: &serde_json::Value,
    log_dir: &Path,
    message: &str,
) -> String {
    let data = entry.get("data");
    let has_span = data
        .and_then(|d| d.get("model_offset"))
        .and_then(|v| v.as_u64())
        .is_some()
        && data
            .and_then(|d| d.get("model_bytes"))
            .and_then(|v| v.as_u64())
            .is_some();
    if has_span {
        if let Some(content) = read_event_file_span(
            entry,
            log_dir,
            "file",
            Some("model_offset"),
            Some("model_bytes"),
        ) {
            return content;
        }
    }

    let Some(rel) = entry.get("file").and_then(|v| v.as_str()) else {
        return message.to_string();
    };
    let path = log_dir.join(rel);
    let content_length = data
        .and_then(|d| d.get("content_length"))
        .and_then(|v| v.as_u64());

    if let (Some(expected), Ok(meta)) = (content_length, fs::metadata(&path)) {
        if meta.len() != expected {
            return message.to_string();
        }
    }

    fs::read_to_string(path).unwrap_or_else(|_| message.to_string())
}

/// Monotonic generation per logs ROOT (the parent of session log dirs),
/// bumped by [`crate::session_log::SessionLog`] AFTER every flushed
/// `agent_output` row anywhere under that root. The gateway's negative
/// agent-output memo records the generation it observed at sweep time and
/// treats any mismatch as stale — so an id that a sweep missed becomes
/// findable the moment ANY session under the root appends output, instead
/// of after a fixed TTL.
///
/// Keys are CANONICAL root paths (see [`canonical_logs_root`]): writer and
/// reader can reach the same directory through different spellings —
/// path-form session resolution canonicalizes its input while the
/// home-derived fallback root does not, so under a symlinked home the two
/// would otherwise maintain independent generations and a write via one
/// spelling would never invalidate a miss memoized under the other,
/// silently reinstating the full-TTL blind window.
static AGENT_OUTPUT_GENERATIONS: std::sync::Mutex<
    Option<std::collections::HashMap<std::path::PathBuf, u64>>,
> = std::sync::Mutex::new(None);

const CANONICAL_LOGS_ROOT_MEMO_CAP: usize = 256;

/// Spelling → canonical form memo for logs roots, so the per-append and
/// per-fetch canonicalization is one map hit instead of a component-walk
/// of syscalls. Values are recomputable, so overflowing the cap just
/// clears the memo. A root whose symlink TARGET is repointed mid-process
/// keeps its first resolution — logs roots are stable for a daemon's
/// lifetime, and both sides of the generation contract go through this
/// same memo, so they can never disagree with each other.
static CANONICAL_LOGS_ROOTS: std::sync::Mutex<
    Option<std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>>,
> = std::sync::Mutex::new(None);

/// Canonical form of a logs root (memoized). Falls back to the lexical
/// path when canonicalization fails (root vanished) — both sides fall back
/// identically, so the keys still agree.
pub(crate) fn canonical_logs_root(root: &Path) -> std::path::PathBuf {
    {
        let memo = CANONICAL_LOGS_ROOTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(canonical) = memo.as_ref().and_then(|map| map.get(root)) {
            return canonical.clone();
        }
    }
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut memo = CANONICAL_LOGS_ROOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let map = memo.get_or_insert_with(std::collections::HashMap::new);
    if map.len() >= CANONICAL_LOGS_ROOT_MEMO_CAP {
        map.clear();
    }
    map.insert(root.to_path_buf(), canonical.clone());
    canonical
}

/// Current append generation for a logs root (0 until the first append).
/// The root may be any spelling; it is canonicalized here.
pub fn agent_output_generation(logs_root: &Path) -> u64 {
    let root = canonical_logs_root(logs_root);
    AGENT_OUTPUT_GENERATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|map| map.get(&root).copied())
        .unwrap_or(0)
}

/// Bump the generation for the logs root containing `log_dir`. Called at
/// the `agent_output` write choke point, after the row is flushed.
pub(crate) fn note_agent_output_appended(log_dir: &Path) {
    let Some(root) = log_dir.parent() else {
        return;
    };
    let root = canonical_logs_root(root);
    let mut map = AGENT_OUTPUT_GENERATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(std::collections::HashMap::new);
    *map.entry(root).or_insert(0) += 1;
}

pub fn agent_output_chunks_by_id(log_dir: &Path, ids: &[String]) -> Vec<AgentOutputChunk> {
    let wanted: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    if wanted.is_empty() {
        return Vec::new();
    }

    let Ok(contents) = fs::read_to_string(log_dir.join("session.jsonl")) else {
        return Vec::new();
    };
    let mut found: std::collections::HashMap<String, AgentOutputChunk> =
        std::collections::HashMap::new();

    for line in contents.lines() {
        // Resolving a few ids used to JSON-parse every line of the whole
        // log — including the ~99% that are not agent_output rows — on
        // every dashboard output fetch. Prescan for the event marker
        // (payload text can false-positive; the parse stays the authority)
        // and stop once every requested id is resolved.
        if found.len() == wanted.len() {
            break;
        }
        if !line.contains("agent_output") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if entry.get("event").and_then(|v| v.as_str()) != Some("agent_output") {
            continue;
        }
        let Some(data) = entry.get("data") else {
            continue;
        };
        let Some(output_id) = data.get("output_id").and_then(|v| v.as_str()) else {
            continue;
        };
        if !wanted.contains(output_id) || found.contains_key(output_id) {
            continue;
        }
        let stdout = read_event_file_span(
            &entry,
            log_dir,
            "file",
            Some("stdout_offset"),
            Some("stdout_bytes"),
        )
        .unwrap_or_default();
        let stderr = read_event_file_span(
            &entry,
            log_dir,
            "file2",
            Some("stderr_offset"),
            Some("stderr_bytes"),
        )
        .unwrap_or_default();
        let source = data
            .get("source")
            .and_then(|v| v.as_str())
            .map(String::from);
        found.insert(
            output_id.to_string(),
            AgentOutputChunk {
                output_id: output_id.to_string(),
                stdout,
                stderr,
                source,
            },
        );
    }

    ids.iter().filter_map(|id| found.remove(id)).collect()
}

/// Reconstruct an `AppEvent` from a parsed `session.jsonl` entry.
///
/// Inverse of the typed writer methods above.  Used during replay to drive
/// the live `app_event_to_outbound` → WASM `handle_event` path so there is
/// a single rendering path for both live broadcast and historical replay.
///
/// Returns `None` for:
///   - internal bookkeeping events (`session_start`, `messages_input`,
///     `json_extracted`, `agent_input`),
///   - high-frequency telemetry (`voice_audio`, `voice_frame`),
///   - events whose `AppEvent` variants are explicitly filtered out of the
///     live outbound path (`voice_log`, `tool_request`, `presence_connected`,
///     `live_audio_*`, …).  These don't render on live either — keeping
///     replay silent here is the cost of guaranteeing a single rendering
///     path.  If any of these graduate to live visibility later, extend both
///     `app_event_to_outbound` and this function together.
///
/// For events with a `file` field (`model_response`, `agent_output`,
/// `reasoning`), reads the full content from the turn file under `log_dir`
/// and substitutes it for the 200-char `message` preview. New appended
/// model/output files carry byte spans; legacy appended model files without
/// spans fall back to the preview when the file size differs from the row's
/// recorded content length.
pub(crate) fn parse_session_attached_message(message: &str) -> Option<(String, String)> {
    let rest = message.strip_prefix("Session attached: ")?;
    let (session_id, source) = rest.rsplit_once(" (")?;
    let session_id = session_id.trim();
    let source = source.trim().strip_suffix(')')?.trim();
    if session_id.is_empty() || source.is_empty() {
        return None;
    }
    Some((session_id.to_string(), source.to_string()))
}

pub fn session_log_entry_to_app_event(
    entry: &serde_json::Value,
    log_dir: &Path,
) -> Option<crate::event::AppEvent> {
    use crate::event::AppEvent;
    use crate::provider::TokenUsage;
    use crate::types::{LogLevel, SessionCapabilities, SessionGoal};

    let event_type = entry.get("event").and_then(|v| v.as_str())?;
    let message = entry.get("message").and_then(|v| v.as_str()).unwrap_or("");
    let turn = entry
        .get("turn")
        .and_then(|v| v.as_u64())
        .map(|t| t as usize);
    let data = entry.get("data");

    // Helper: read content from a file-reference field, relative to log_dir.
    // Newer agent_output events include byte spans so replay can recover the
    // exact chunk from the aggregate per-turn stdout/stderr files. Older logs
    // do not, so they fall back to the historical full-file read.
    let read_file =
        |key: &str| -> Option<String> { read_event_file_span(entry, log_dir, key, None, None) };

    // Helper: parse LogLevel from persisted string.
    let parse_log_level = |s: &str| -> Option<LogLevel> {
        match s {
            "info" => Some(LogLevel::Info),
            "warn" => Some(LogLevel::Warn),
            "error" => Some(LogLevel::Error),
            "debug" => Some(LogLevel::Debug),
            "detail" => Some(LogLevel::Detail),
            "model" => Some(LogLevel::Model),
            "agent" => Some(LogLevel::Agent),
            "subagent" => Some(LogLevel::SubAgent),
            _ => None,
        }
    };

    match event_type {
        // ── Skip: internal bookkeeping / high-frequency / not-on-live ──
        //
        // These events either have no AppEvent counterpart, or their AppEvent
        // variants are filtered out in `app_event_to_outbound`.  Returning
        // `None` is the price of a single-rendering-path refactor.
        "session_start"
        | "messages_input"
        | "json_extracted"
        | "agent_input"
        | "voice_audio"
        | "voice_frame"
        | "summary"
        | "interrupted"
        | "voice_log"
        | "voice_protocol"
        | "voice_usage"
        | "voice_error"
        | "voice_diagnostic"
        | "presence_connected"
        | "presence_disconnected"
        | "presence_checkpoint"
        | "tool_request"
        | "tool_response"
        | "live_audio_started"
        | "live_audio_progress"
        | "live_audio_completed" => None,

        // ── Turn lifecycle ──
        "turn_start" => {
            let budget_pct = data
                .and_then(|d| d.get("budget_pct"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let remaining = data
                .and_then(|d| d.get("remaining_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Some(AppEvent::TurnStarted {
                session_id: None,
                turn: turn?,
                budget_pct,
                remaining,
            })
        }
        "context_snapshot" => {
            let raw = read_file("file")
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let source = data
                .and_then(|d| d.get("source"))
                .and_then(|v| v.as_str())
                .unwrap_or("model")
                .to_string();
            let label = data
                .and_then(|d| d.get("label"))
                .and_then(|v| v.as_str())
                .unwrap_or("Model context")
                .to_string();
            let format = data
                .and_then(|d| d.get("format"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let request_id = data
                .and_then(|d| d.get("request_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let request_index = data
                .and_then(|d| d.get("request_index"))
                .and_then(|v| v.as_u64());
            let token_count = data
                .and_then(|d| d.get("token_count"))
                .and_then(|v| v.as_u64());
            let token_count_kind = data
                .and_then(|d| d.get("token_count_kind"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let context_window = data
                .and_then(|d| d.get("context_window"))
                .and_then(|v| v.as_u64());
            let hard_context_window = data
                .and_then(|d| d.get("hard_context_window"))
                .and_then(|v| v.as_u64());
            let item_count = data
                .and_then(|d| d.get("item_count"))
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            Some(AppEvent::ContextSnapshot {
                session_id,
                source,
                label,
                request_id,
                request_index,
                turn,
                format,
                token_count,
                token_count_kind,
                context_window,
                hard_context_window,
                item_count,
                raw: std::sync::Arc::new(raw),
            })
        }

        // ── Model response ──
        "model_response" => {
            let content = read_model_response_content(entry, log_dir, message);
            let tokens = data.and_then(|d| d.get("tokens"));
            let usage = TokenUsage {
                prompt_tokens: tokens
                    .and_then(|t| t.get("prompt"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                completion_tokens: tokens
                    .and_then(|t| t.get("completion"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                total_tokens: tokens
                    .and_then(|t| t.get("total"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cached_tokens: tokens
                    .and_then(|t| t.get("cached"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_creation_tokens: tokens
                    .and_then(|t| t.get("cache_creation"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                ..Default::default()
            };
            let source = data
                .and_then(|d| d.get("source"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            Some(AppEvent::ModelResponse {
                session_id,
                turn: turn.unwrap_or(0),
                content,
                usage,
                reasoning: None,
                source,
            })
        }

        // ── Reasoning: emit as a ModelResponse carrying only the reasoning ──
        //
        // Returns None when both summary and full content are empty so that
        // replay does not render a spurious empty "Model response" row.
        "reasoning" => {
            let full = read_file("file");
            let summary = if message.is_empty() {
                None
            } else {
                Some(message.to_string())
            };
            let reasoning = full.or(summary)?;
            if reasoning.is_empty() {
                return None;
            }
            // Session/source attribution is persisted by
            // `reasoning_content_for_session`; older rows carry neither and
            // replay unattributed exactly as before.
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let source = data
                .and_then(|d| d.get("source"))
                .and_then(|v| v.as_str())
                .map(String::from);
            Some(AppEvent::ModelResponse {
                session_id,
                turn: turn.unwrap_or(0),
                content: String::new(),
                usage: TokenUsage::default(),
                reasoning: Some(reasoning),
                source,
            })
        }

        // ── Agent lifecycle ──
        "agent_started" => {
            // Backward compat: older sessions stored the raw JSON blob in
            // `message`; newer sessions store a pre-formatted preview.
            let commands_preview = if message.starts_with('{') {
                crate::tool_batch::BatchFacts::from_json(message).commands_preview
            } else {
                message.to_string()
            };
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let source = data
                .and_then(|d| d.get("source"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let item_id = data
                .and_then(|d| d.get("item_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let message_uuid = data
                .and_then(|d| d.get("message_uuid"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            Some(AppEvent::AgentStarted {
                session_id,
                turn: turn.unwrap_or(0),
                commands_preview,
                item_id,
                source,
                message_uuid,
            })
        }
        "agent_output" => {
            // Replay is a wire path (bootstrap → `app_event_to_outbound` →
            // every reconnecting tab), so the streams are clipped to just
            // over the wire preview cap: enough that the outbound edge
            // still detects the overflow and sets the `*_truncated` flags,
            // without materializing a multi-MB sidecar per reconnect. The
            // legacy fallbacks are unchanged: rows without spans read the
            // whole sidecar (now clipped the same way), and rows without a
            // readable sidecar fall back to the 200-char `message`
            // preview for stdout / empty stderr, exactly as before.
            const REPLAY_CLIP: usize = crate::types::AGENT_OUTPUT_WIRE_PREVIEW_BYTES + 16;
            let stdout = read_event_file_span_bounded(
                entry,
                log_dir,
                "file",
                Some("stdout_offset"),
                Some("stdout_bytes"),
                Some(REPLAY_CLIP),
            )
            .unwrap_or_else(|| message.to_string());
            let stderr = read_event_file_span_bounded(
                entry,
                log_dir,
                "file2",
                Some("stderr_offset"),
                Some("stderr_bytes"),
                Some(REPLAY_CLIP),
            )
            .unwrap_or_default();
            let source = data
                .and_then(|d| d.get("source"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let output_id = data
                .and_then(|d| d.get("output_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let item_id = data
                .and_then(|d| d.get("item_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let message_uuid = data
                .and_then(|d| d.get("message_uuid"))
                .and_then(|v| v.as_str())
                .map(String::from);
            Some(AppEvent::AgentOutput {
                session_id,
                stdout: stdout.into(),
                stderr: stderr.into(),
                source,
                output_id,
                item_id,
                message_uuid,
            })
        }

        "done_signal" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            Some(AppEvent::DoneSignal {
                session_id,
                message: Some(message.to_string()).filter(|m| !m.is_empty()),
            })
        }
        "task_complete" => {
            let reason = data
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| message.to_string());
            let summary = data
                .and_then(|d| d.get("summary"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            Some(AppEvent::TaskComplete {
                session_id,
                reason,
                summary,
                outcome: crate::event::TaskOutcome::Completed,
            })
        }
        "steer_requested" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let id = data
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text = data
                .and_then(|d| d.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AppEvent::SteerRequested {
                session_id,
                text,
                id,
            })
        }
        "steer_queued" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let id = data
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reason = data
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or(message.strip_prefix("Steer queued: ").unwrap_or(message))
                .to_string();
            Some(AppEvent::SteerQueued {
                session_id,
                id,
                reason,
            })
        }
        "steer_accepted" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let id = data
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reason = data
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or(message.strip_prefix("Steer accepted: ").unwrap_or(message))
                .to_string();
            Some(AppEvent::SteerAccepted {
                session_id,
                id,
                reason,
            })
        }
        "steer_delivered" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let id = data
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mid_turn = data
                .and_then(|d| d.get("mid_turn"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some(AppEvent::SteerDelivered {
                session_id,
                id,
                mid_turn,
            })
        }
        "steer_cancelled" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let id = data
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reason = data
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or(message.strip_prefix("Steer cancelled: ").unwrap_or(message))
                .to_string();
            Some(AppEvent::SteerCancelled {
                session_id,
                id,
                reason,
            })
        }
        "steer_cancel_failed" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let id = data
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reason = data
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or(
                    message
                        .strip_prefix("Steer cancel failed: ")
                        .unwrap_or(message),
                )
                .to_string();
            Some(AppEvent::SteerCancelFailed {
                session_id,
                id,
                reason,
            })
        }
        "session_started" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let task = data
                .and_then(|d| d.get("task"))
                .and_then(|v| v.as_str())
                .map(String::from);
            Some(AppEvent::SessionStarted { session_id, task })
        }
        "session_note" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let note_id = data
                .and_then(|d| d.get("note_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text = data
                .and_then(|d| d.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or(message.strip_prefix("Note: ").unwrap_or(message))
                .to_string();
            let attachments = data
                .and_then(|d| d.get("attachments"))
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_default();
            let source = data
                .and_then(|d| d.get("source"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let ts = data
                .and_then(|d| d.get("ts_ms"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Some(AppEvent::SessionNote {
                session_id,
                note_id,
                text,
                attachments,
                source,
                ts,
            })
        }
        "user_notification" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let id = data
                .and_then(|d| d.get("notification_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let title = data
                .and_then(|d| d.get("title"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let text = data
                .and_then(|d| d.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or(message.strip_prefix("Notification: ").unwrap_or(message))
                .to_string();
            let urgency = data
                .and_then(|d| d.get("urgency"))
                .and_then(|v| v.as_str())
                .and_then(|v| crate::types::NotificationUrgency::parse(Some(v)).ok())
                .unwrap_or_default();
            let ts = data
                .and_then(|d| d.get("ts_ms"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Some(AppEvent::UserNotification {
                session_id,
                id,
                title,
                text,
                urgency,
                ts,
            })
        }
        "session_identity" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let source = data
                .and_then(|d| d.get("source"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let backend_session_id = data
                .and_then(|d| d.get("backend_session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AppEvent::SessionIdentity {
                session_id,
                source,
                backend_session_id,
            })
        }
        "session_attached" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let source = data
                .and_then(|d| d.get("source"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AppEvent::SessionAttached { session_id, source })
        }
        "session_relationship" => {
            let parent_session_id = data
                .and_then(|d| d.get("parent_session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let child_session_id = data
                .and_then(|d| d.get("child_session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let relationship = data
                .and_then(|d| d.get("relationship"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let ephemeral = data
                .and_then(|d| d.get("ephemeral"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some(AppEvent::SessionRelationship {
                parent_session_id,
                child_session_id,
                relationship,
                ephemeral,
            })
        }
        "session_capabilities" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let capabilities = data
                .and_then(|d| d.get("capabilities"))
                .and_then(|v| serde_json::from_value::<SessionCapabilities>(v.clone()).ok())
                .unwrap_or_default();
            Some(AppEvent::SessionCapabilities {
                session_id,
                capabilities,
            })
        }
        "session_pr_published" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pr = data.and_then(|d| d.get("pr")).and_then(|v| {
                serde_json::from_value::<crate::types::SessionPublishedPr>(v.clone()).ok()
            })?;
            Some(AppEvent::SessionPrPublished { session_id, pr })
        }
        "session_goal" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let goal = data.and_then(|d| d.get("goal")).and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    serde_json::from_value::<SessionGoal>(v.clone()).ok()
                }
            });
            Some(AppEvent::SessionGoal { session_id, goal })
        }
        "session_vitals" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let vitals = data.and_then(|d| d.get("vitals")).and_then(|v| {
                serde_json::from_value::<crate::types::SessionVitals>(v.clone()).ok()
            })?;
            Some(AppEvent::SessionVitals { session_id, vitals })
        }
        "session_ended" => {
            let session_id = data
                .and_then(|d| d.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reason = data
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AppEvent::SessionEnded {
                session_id,
                reason,
                // Not persisted in the session log; replay surfaces carry
                // the reason prose only.
                error_kind: None,
            })
        }

        // ── Approval ──
        //
        // The approval id is not persisted directly; we reuse `turn` (set at
        // write time to `self.current_turn`, matching the live convention at
        // `main.rs:3229`).  This breaks if a single turn can emit multiple
        // approval rounds — not the case today, and asserted in tests.
        "auto_approved" => Some(AppEvent::AutoApproved {
            preview: message.to_string(),
        }),
        "approval" => {
            let decision = data
                .and_then(|d| d.get("decision"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let preview = data
                .and_then(|d| d.get("preview"))
                .and_then(|v| v.as_str())
                .unwrap_or(message)
                .to_string();
            let category_str = data
                .and_then(|d| d.get("category"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let id = turn.unwrap_or(0) as u64;
            match decision {
                "waiting" => {
                    let category = category_str
                        .parse()
                        .unwrap_or(crate::autonomy::ActionCategory::CommandExec);
                    Some(AppEvent::ApprovalRequired {
                        session_id: None,
                        id,
                        command_preview: preview,
                        category,
                    })
                }
                "approved" => Some(AppEvent::ApprovalResolved {
                    session_id: None,
                    id,
                    action: "approve".to_string(),
                }),
                "approve-all" => Some(AppEvent::ApprovalResolved {
                    session_id: None,
                    id,
                    action: "approve_all".to_string(),
                }),
                "skipped" => Some(AppEvent::ApprovalResolved {
                    session_id: None,
                    id,
                    action: "skip".to_string(),
                }),
                "denied" => Some(AppEvent::ApprovalResolved {
                    session_id: None,
                    id,
                    action: "deny".to_string(),
                }),
                "dedup-auto-approved" => Some(AppEvent::AutoApproved { preview }),
                "denied-policy" | "denied-no-approver" => Some(AppEvent::LogEntry {
                    session_id: None,
                    level: "warn".to_string(),
                    source: "system".to_string(),
                    content: format!("Denied ({}): {}", decision, preview),
                    turn,
                }),
                _ => None,
            }
        }
        "approval_resolved" => {
            // The writer formats the message as "Approval {action} (turn {id})".
            // Split on whitespace to recover the action; the id is `turn`.
            let action = message.split_whitespace().nth(1).unwrap_or("").to_string();
            Some(AppEvent::ApprovalResolved {
                session_id: None,
                id: turn.unwrap_or(0) as u64,
                action,
            })
        }
        "human_question" => Some(AppEvent::HumanQuestionDetected {
            question: message.to_string(),
        }),
        "human_response_sent" => Some(AppEvent::HumanResponseSent),

        // ── Round / safety ──
        "round_complete" => {
            let round = data
                .and_then(|d| d.get("round"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let turns_in_round = data
                .and_then(|d| d.get("turns_in_round"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            Some(AppEvent::RoundComplete {
                session_id: None,
                round,
                turns_in_round,
                native_message_count: None,
                // Replayed logs carry no live root; the file watcher's
                // round routing fails open on `None`.
                project_root: None,
            })
        }
        "safety_cap_reached" => Some(AppEvent::SafetyCapReached),

        // ── Display / debug ──
        "display_ready" => Some(AppEvent::DisplayReady {
            display_id: u32_from_data(data, "display_id")?,
            width: u32_from_data(data, "width").unwrap_or(0),
            height: u32_from_data(data, "height").unwrap_or(0),
            // Logs that predate the private-view split never hid displays
            // from agents, so absent means agent-visible.
            agent_visible: data
                .and_then(|d| d.get("agent_visible"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
        }),
        "display_resize" => Some(AppEvent::DisplayResize {
            display_id: u32_from_data(data, "display_id")?,
            width: u32_from_data(data, "width").unwrap_or(0),
            height: u32_from_data(data, "height").unwrap_or(0),
        }),
        "display_taken" => Some(AppEvent::DisplayTaken {
            display_id: u32_from_data(data, "display_id")?,
        }),
        "display_released" => Some(AppEvent::DisplayReleased {
            display_id: u32_from_data(data, "display_id")?,
            note: data
                .and_then(|d| d.get("note"))
                .and_then(|v| v.as_str())
                .map(String::from),
        }),
        "debug_screen_ready" => Some(AppEvent::DebugScreenReady {
            display_id: u32_from_data(data, "display_id")?,
        }),
        "debug_screen_torn_down" => Some(AppEvent::DebugScreenTornDown {
            display_id: u32_from_data(data, "display_id")?,
        }),

        // ── Recording ──
        "recording_started" => Some(AppEvent::RecordingStarted {
            stream_name: data
                .and_then(|d| d.get("stream_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        }),
        "recording_stopped" => Some(AppEvent::RecordingStopped {
            stream_name: data
                .and_then(|d| d.get("stream_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        }),
        "recording_deleted" => Some(AppEvent::RecordingDeleted {
            stream_name: data
                .and_then(|d| d.get("stream_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        }),
        "recording_error" => {
            // `recording_error` writer stores `error` in data; AppEvent field
            // is named `message`.
            let error = data
                .and_then(|d| d.get("error"))
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| message.to_string());
            let stream_name = data
                .and_then(|d| d.get("stream_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AppEvent::RecordingError {
                stream_name,
                message: error,
            })
        }

        // ── Sub-agent results ──
        // (`orchestrator_progress` entries in pre-unification session logs
        // are skipped like any other unknown event kind.)
        "sub_agent_result" => Some(AppEvent::SubAgentResult {
            formatted: message.to_string(),
        }),

        // ── Presence / live usage ──
        "presence_log" => {
            let level = entry
                .get("level")
                .and_then(|v| v.as_str())
                .and_then(parse_log_level);
            Some(AppEvent::PresenceLog {
                message: message.to_string(),
                level,
                turn: None,
            })
        }
        "presence_usage_update" => Some(AppEvent::PresenceUsageUpdate {
            total_tokens: data
                .and_then(|d| d.get("total_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            context_window: data
                .and_then(|d| d.get("context_window"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            usage_pct: data
                .and_then(|d| d.get("usage_pct"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0),
            provider: data
                .and_then(|d| d.get("provider"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            model: data
                .and_then(|d| d.get("model"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        }),
        "live_usage_update" => Some(AppEvent::LiveUsageUpdate {
            provider: data
                .and_then(|d| d.get("provider"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            model: data
                .and_then(|d| d.get("model"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            total_tokens: data
                .and_then(|d| d.get("total_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            thinking_tokens: 0,
            input_text_tokens: 0,
            input_audio_tokens: 0,
            input_image_tokens: 0,
            cached_text_tokens: 0,
            cached_audio_tokens: 0,
            cached_image_tokens: 0,
            output_text_tokens: 0,
            output_audio_tokens: 0,
        }),

        // ── User transcript ──
        "user_transcript" => {
            let seq = data
                .and_then(|d| d.get("seq"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Some(AppEvent::UserTranscript {
                text: message.to_string(),
                seq,
            })
        }

        // ── Canonical message-lane records (native sessions) ──
        //
        // `conversation_message` rows normally render no timeline entry of
        // their own — their diagnostic twins (the `Round N follow-up:` info
        // rows, `model_response`) already carry the text, so replaying the
        // canonical record too would double-serve every message. The ONE
        // exception is a user row carrying renderable attachment refs
        // (native parity with the external lane's `[user]` rows): the refs
        // exist nowhere else in the log, so replay serves that row as
        // `UserMessageLog` — the exact wire shape the external lane's user
        // rows use — and the dashboard renders the same thumbnail strip
        // (`turn: None` and untagged turn metadata, like the live lane's
        // native rows). Legacy rows (no `attachments` field) keep replaying
        // to nothing, byte-identical to before.
        "conversation_message" => {
            if data.and_then(|d| d.get("role")).and_then(|v| v.as_str()) != Some("user") {
                return None;
            }
            let attachments = data
                .and_then(|d| d.get("attachments"))
                .and_then(|value| {
                    serde_json::from_value::<Vec<crate::types::SessionNoteAttachment>>(
                        value.clone(),
                    )
                    .ok()
                })
                .unwrap_or_default();
            if attachments.is_empty() {
                return None;
            }
            // `data.text` is the full raw user text; `message` is only a
            // 200-char preview of it.
            let content = data
                .and_then(|d| d.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or(message)
                .to_string();
            Some(AppEvent::UserMessageLog {
                session_id: None,
                content,
                user_turn_index: None,
                user_turn_revision: None,
                replacement_for_user_turn_index: None,
                attachments,
            })
        }

        // ── Info / warn / error / debug → LogEntry ──
        //
        // Source and level are derived from message prefixes to match what
        // the live WASM renders for the same messages.  Presence layer and
        // model chatter route to the "server" source; everything else is
        // "system".  `[model] Thinking` / `[model] Tool call:` are demoted
        // to "detail" so they only show under verbose verbosity.
        "info" | "warn" | "error" | "debug" => {
            if event_type == "info" {
                if let Some((session_id, source)) = parse_session_attached_message(message) {
                    return Some(AppEvent::SessionAttached { session_id, source });
                }
                // User rows written by `SessionLog::user_message` carry the
                // live lane's turn metadata (and renderable attachment
                // refs) in `data`. Replay them as `UserMessageLog` so the
                // served row is identically tagged to the live wire row —
                // the frontend's transcript-signature dedupe then pairs
                // the copies (`turn: None` on purpose: the live row never
                // carried a turn). Legacy `[user]` rows without any of
                // these fields fall through to the untagged `LogEntry`
                // below and render exactly as before.
                if let Some(rest) = message.strip_prefix("[user] ") {
                    let user_turn_index = u32_from_data(data, "user_turn_index");
                    let user_turn_revision = u32_from_data(data, "user_turn_revision");
                    let replacement_for_user_turn_index =
                        u32_from_data(data, "replacement_for_user_turn_index");
                    let attachments = data
                        .and_then(|d| d.get("attachments"))
                        .and_then(|value| {
                            serde_json::from_value::<Vec<crate::types::SessionNoteAttachment>>(
                                value.clone(),
                            )
                            .ok()
                        })
                        .unwrap_or_default();
                    if user_turn_index.is_some()
                        || user_turn_revision.is_some()
                        || replacement_for_user_turn_index.is_some()
                        || !attachments.is_empty()
                    {
                        return Some(AppEvent::UserMessageLog {
                            session_id: None,
                            content: rest.to_string(),
                            user_turn_index,
                            user_turn_revision,
                            replacement_for_user_turn_index,
                            attachments,
                        });
                    }
                }
            }
            let (source, content) = if let Some(rest) = message.strip_prefix("[user] ") {
                ("User", rest.to_string())
            } else if message.starts_with("[presence]")
                || message.starts_with("[model]")
                || message.starts_with("Presence")
                || message.starts_with("[ws]")
            {
                ("server", message.to_string())
            } else {
                ("system", message.to_string())
            };
            let level = if event_type == "info"
                && (message.starts_with("[model] Thinking")
                    || message.starts_with("[model] Tool call:"))
            {
                "detail"
            } else {
                event_type
            };
            Some(AppEvent::LogEntry {
                session_id: None,
                level: level.to_string(),
                source: source.to_string(),
                content,
                turn,
            })
        }

        // ── CU (Computer Use) structured events → LogEntry ──
        "cu_task_start" | "cu_turn" | "cu_task_complete" | "cu_task_error" => {
            let (content, level) = match event_type {
                "cu_task_start" => {
                    let task = data
                        .and_then(|d| d.get("task"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(message);
                    let provider = data
                        .and_then(|d| d.get("provider"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let model = data
                        .and_then(|d| d.get("model"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    (
                        format!("CU task: {} ({}:{})", task, provider, model),
                        "info",
                    )
                }
                "cu_turn" => {
                    let t = data
                        .and_then(|d| d.get("turn"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let actions = data
                        .and_then(|d| d.get("actions"))
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    (format!("CU turn {}: {}", t, actions), "debug")
                }
                "cu_task_complete" => {
                    let turns = data
                        .and_then(|d| d.get("turns"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    (format!("CU complete ({} turns)", turns), "info")
                }
                "cu_task_error" => (format!("CU error: {}", message), "warn"),
                _ => unreachable!(),
            };
            Some(AppEvent::LogEntry {
                session_id: None,
                level: level.to_string(),
                source: "worker".to_string(),
                content,
                turn: None,
            })
        }
        "session_end" => Some(AppEvent::LogEntry {
            session_id: None,
            level: "info".to_string(),
            source: "system".to_string(),
            content: message.to_string(),
            turn: None,
        }),

        // ── Unknown / forward-compat ──
        _ => None,
    }
}
