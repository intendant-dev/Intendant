//! `locate=` anchored session-detail reads (message-search plan §7, C2).
//!
//! A message-search hit carries an opaque, versioned [`Locator`] minted by
//! the extractors (`message_search/record.rs` — FROZEN). This module
//! resolves one against the live session sources and answers the normal
//! session-detail body plus an additive `locate` object:
//!
//! ```json
//! "locate": { "state": "resolved", "entry_index": 3, "total_index": 41,
//!             "anchor": "exact" }
//! "locate": { "state": "stale",       "reason": "…" }
//! "locate": { "state": "unavailable", "reason": "…" }
//! ```
//!
//! - `resolved`: the served page contains the located event;
//!   `entry_index` is its position in this response's `entries` array,
//!   `total_index` its position in the full entry list (the existing
//!   `page_start`/`page_end`/`total_entries` vocabulary), and `anchor` is
//!   `"exact"` when the entry renders the located source row itself,
//!   `"nearest"` when the row renders no entry of its own (e.g. canonical
//!   `conversation_message` rows, whose diagnostic twins are what the
//!   detail view shows) and the closest rendered neighbor anchors it.
//! - `stale`: the source no longer matches the locator (content hash
//!   mismatch, rewritten/rolled-back external thread, truncated log). The
//!   page is served exactly as an unanchored request; the dashboard opens
//!   the detail view unanchored and says why.
//! - `unavailable`: the locator is well-formed but nothing resolvable
//!   backs it (missing file/record, locator kind vs. source mismatch,
//!   subagent-only record). Same graceful degradation.
//!
//! A malformed `locate` parameter (undecodable, unknown `kind`) is a
//! request error — the endpoint answers 400 like any bad parameter —
//! whereas every well-formed locator degrades typed. Nothing in this
//! module panics on hostile input; sidecar reads never escape the session
//! directory (mirroring the extractor's span reads).
//!
//! Wire format of the parameter: either the locator JSON itself (the
//! object message-search hits carry, URL-encoded on the HTTP lane) or
//! base64url (padded or not) of that JSON. The dashboard-control twin
//! (`api_session_detail`) may also pass the JSON object directly in its
//! params; the transport edge stringifies it before parsing.

use super::*;
use crate::message_search::{parse_round_follow_up, Locator, MESSAGE_TEXT_CAP_BYTES};
use crate::session_log::content_hash_hex16;
use base64::Engine as _;
use std::io::SeekFrom;

/// Cap on the encoded `locate` parameter. Locators are small (the largest
/// carries a ≤512-byte sidecar path plus offsets); anything bigger is not
/// a locator.
pub(crate) const LOCATE_PARAM_MAX_BYTES: usize = 8 * 1024;

/// Size ceiling (64 MiB) for transcript/log files scanned on `locate=`
/// requests so clicking a search hit on a multi-GB rollout can never OOM
/// or thrash the daemon.
const LOCATE_MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;

/// Marker key used to find the anchored entry again after paging (the
/// page keeps always-included metadata rows, so positions shift). Never
/// serialized: it is removed before the body is assembled.
const LOCATE_ANCHOR_TAG: &str = "__locate_anchor";

/// Decode the `locate` request parameter into a [`Locator`]. Accepts the
/// raw locator JSON (`{"kind":…}`) or base64url of it (URL-safe alphabet,
/// padding optional). Errors are request errors (400), not resolution
/// states.
pub(crate) fn parse_locate_param(raw: &str) -> Result<Locator, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty locate parameter".to_string());
    }
    if raw.len() > LOCATE_PARAM_MAX_BYTES {
        return Err("locate parameter too large".to_string());
    }
    let json = if raw.starts_with('{') {
        raw.to_string()
    } else {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw.trim_end_matches('=').as_bytes())
            .map_err(|_| "locate parameter is neither locator JSON nor base64url".to_string())?;
        String::from_utf8(bytes)
            .map_err(|_| "locate parameter decodes to invalid UTF-8".to_string())?
    };
    serde_json::from_str::<Locator>(&json).map_err(|error| format!("invalid locator: {error}"))
}

/// Typed resolution result (plan §7: `resolved | stale | unavailable`).
#[derive(Debug)]
pub(crate) enum LocateOutcome {
    Resolved {
        /// Index of the anchored entry in the FULL entry list.
        total_index: usize,
        /// `"exact"` or `"nearest"` (see the module doc).
        anchor: &'static str,
    },
    Stale {
        reason: String,
    },
    Unavailable {
        reason: String,
    },
}

impl LocateOutcome {
    fn stale(reason: impl Into<String>) -> Self {
        LocateOutcome::Stale {
            reason: reason.into(),
        }
    }

    fn unavailable(reason: impl Into<String>) -> Self {
        LocateOutcome::Unavailable {
            reason: reason.into(),
        }
    }
}

// ---------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------

/// Locate-aware sibling of `session_detail_response_body_with_page`: the
/// same body plus the `locate` object. Resolution failure never fails the
/// read — the page is served unanchored with the typed reason.
pub(crate) fn session_detail_response_body_with_locate(
    home: &Path,
    session_id: &str,
    source: &str,
    limit: Option<usize>,
    before: Option<usize>,
    locator: &Locator,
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
        native_session_detail_with_locate(home, session_id, limit, before, locator)
    } else {
        external_session_detail_with_locate(home, source, session_id, limit, before, locator)
            .unwrap_or_else(|| serde_json::json!({"error": "session not found"}).to_string())
    }
}

fn native_session_detail_with_locate(
    home: &Path,
    session_id: &str,
    limit: Option<usize>,
    before: Option<usize>,
    locator: &Locator,
) -> String {
    let Some(session_dir) = resolve_bare_session_dir_from_home(home, session_id) else {
        return serde_json::json!({"error": "session not found"}).to_string();
    };
    let log_path = session_dir.join("session.jsonl");
    let oversized = std::fs::metadata(&log_path)
        .map(|meta| meta.len() > LOCATE_MAX_TRANSCRIPT_BYTES)
        .unwrap_or(false);
    let contents = if oversized {
        None
    } else {
        std::fs::File::open(&log_path).ok().and_then(|file| {
            let mut buf = String::new();
            file.take(LOCATE_MAX_TRANSCRIPT_BYTES)
                .read_to_string(&mut buf)
                .ok()
                .map(|_| buf)
        })
    };
    let (mut entries, entry_lines) = match contents.as_deref() {
        Some(contents) => {
            let (entries, entry_lines, _) =
                session_log_replay_entries_from_contents(&session_dir, contents);
            (entries, entry_lines)
        }
        // Parity with the unanchored read: a dir without session.jsonl
        // serves an empty entry list.
        None => (Vec::new(), Vec::new()),
    };
    compact_context_snapshot_entries_for_replay(&mut entries);
    let outcome = match contents.as_deref() {
        Some(contents) => native_locator_outcome(&session_dir, contents, &entry_lines, locator),
        None if oversized => LocateOutcome::unavailable("session log exceeds locate size limit"),
        None => LocateOutcome::unavailable("session log not found"),
    };
    let (page, locate) = page_with_locate_outcome(entries, limit, before, None, outcome);
    native_session_detail_body(&session_dir, page, Some(locate))
}

fn external_session_detail_with_locate(
    home: &Path,
    source: &str,
    session_id: &str,
    limit: Option<usize>,
    before: Option<usize>,
    locator: &Locator,
) -> Option<String> {
    let source = crate::session_names::normalize_source(source);
    let entries = external_session_entries_from_home(home, &source, session_id)?;
    let outcome = external_locator_outcome(home, &source, session_id, &entries, locator);
    let (page, locate) = page_with_locate_outcome(
        entries,
        limit,
        before,
        Some(EXTERNAL_SESSION_DETAIL_DEFAULT_ENTRY_LIMIT),
        outcome,
    );
    Some(external_session_detail_body(session_id, page, Some(locate)))
}

// ---------------------------------------------------------------------
// Paging around the anchor
// ---------------------------------------------------------------------

/// Page `entries` so a resolved anchor lands inside the served window
/// (centered on it when a limit applies), or exactly like an unanchored
/// request when resolution degraded. Returns the page plus the `locate`
/// body object.
fn page_with_locate_outcome(
    mut entries: Vec<serde_json::Value>,
    limit: Option<usize>,
    before: Option<usize>,
    default_limit: Option<usize>,
    outcome: LocateOutcome,
) -> (SessionDetailPageEntries, serde_json::Value) {
    let effective_limit = limit.or(default_limit);
    match outcome {
        LocateOutcome::Resolved {
            total_index,
            anchor,
        } if total_index < entries.len() => {
            // Center the anchor: page_end = total_index + 1 + limit/2
            // (clamped to the log) keeps it strictly inside
            // [page_start, page_end) for every limit ≥ 1. An explicit
            // `before` is superseded — anchoring is the request.
            let before = effective_limit.map(|limit| {
                let limit = limit.clamp(1, SESSION_DETAIL_ENTRY_LIMIT_MAX);
                (total_index + 1 + limit / 2).min(entries.len())
            });
            if let Some(anchor_entry) = entries
                .get_mut(total_index)
                .and_then(|entry| entry.as_object_mut())
            {
                anchor_entry.insert(LOCATE_ANCHOR_TAG.to_string(), serde_json::Value::Bool(true));
            }
            let mut page = session_detail_page_entries(entries, effective_limit, before);
            let mut entry_index: Option<usize> = None;
            for (index, entry) in page.entries.iter_mut().enumerate() {
                if let Some(obj) = entry.as_object_mut() {
                    if obj.remove(LOCATE_ANCHOR_TAG).is_some() {
                        entry_index = Some(index);
                    }
                }
            }
            let locate = match entry_index {
                Some(entry_index) => serde_json::json!({
                    "state": "resolved",
                    "entry_index": entry_index,
                    "total_index": total_index,
                    "anchor": anchor,
                }),
                // The window math guarantees inclusion; a miss is an
                // internal inconsistency and degrades typed, never 500s.
                None => serde_json::json!({
                    "state": "unavailable",
                    "reason": "located entry fell outside the served page",
                }),
            };
            (page, locate)
        }
        LocateOutcome::Resolved { .. } => (
            // Defensive: resolution derived an index past the entry list.
            session_detail_page_entries(entries, effective_limit, before),
            serde_json::json!({
                "state": "unavailable",
                "reason": "located entry fell outside the transcript",
            }),
        ),
        LocateOutcome::Stale { reason } => (
            session_detail_page_entries(entries, effective_limit, before),
            serde_json::json!({ "state": "stale", "reason": reason }),
        ),
        LocateOutcome::Unavailable { reason } => (
            session_detail_page_entries(entries, effective_limit, before),
            serde_json::json!({ "state": "unavailable", "reason": reason }),
        ),
    }
}

// ---------------------------------------------------------------------
// Native (intendant) resolution
// ---------------------------------------------------------------------

/// 1-based, JSON-parsed `session.jsonl` lines — the same numbering the
/// extractors mint locators in (physical lines; torn tails simply fail
/// the parse).
fn parsed_session_lines(contents: &str) -> impl Iterator<Item = (u64, serde_json::Value)> + '_ {
    contents.lines().enumerate().filter_map(|(index, line)| {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(trimmed)
            .ok()
            .map(|value| (index as u64 + 1, value))
    })
}

/// The user-side texts a legacy `NativeEvent` locator can hash: the
/// extractor mints them from `session_started` tasks, delivered steers
/// (anchored on the requested line), native follow-up info lines, and
/// Antigravity wrapper user rows. Verification uses the same candidates.
fn native_event_line_texts(event: &serde_json::Value) -> Vec<String> {
    let data = event.get("data");
    match event.get("event").and_then(|value| value.as_str()) {
        Some("session_started") => data
            .and_then(|data| data.get("task"))
            .and_then(|value| value.as_str())
            .map(|task| vec![task.to_string()])
            .unwrap_or_default(),
        Some("steer_requested") => data
            .and_then(|data| data.get("text"))
            .and_then(|value| value.as_str())
            .map(|text| vec![text.to_string()])
            .unwrap_or_default(),
        Some("info") => event
            .get("message")
            .and_then(|value| value.as_str())
            .and_then(|message| {
                message
                    .strip_prefix("[user] ")
                    .map(str::to_string)
                    .or_else(|| parse_round_follow_up(message))
            })
            .map(|text| vec![text])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Read a sidecar span exactly the way the extractor does (same trust
/// boundary, same bounded length), so the verification hash can only
/// agree or disagree on identical bytes.
fn locate_sidecar_span_text(
    log_dir: &Path,
    file: &str,
    offset: u64,
    len: u64,
) -> Result<String, LocateOutcome> {
    let relative = Path::new(file);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(LocateOutcome::unavailable(
            "sidecar reference escapes the session directory",
        ));
    }
    let path = log_dir.join(relative);
    let Ok(mut handle) = std::fs::File::open(&path) else {
        return Err(LocateOutcome::unavailable(format!(
            "sidecar file missing: {file}"
        )));
    };
    let bounded = len.min(MESSAGE_TEXT_CAP_BYTES as u64 + 8);
    let mut spanned = vec![0u8; bounded as usize];
    if handle.seek(SeekFrom::Start(offset)).is_err() || handle.read_exact(&mut spanned).is_err() {
        return Err(LocateOutcome::stale(
            "sidecar span is out of range — the sidecar file changed",
        ));
    }
    Ok(String::from_utf8_lossy(&spanned).into_owned())
}

/// Map a verified source line to an entry index: exact when the line
/// renders an entry, else the nearest rendered neighbor (preceding
/// preferred — diagnostic twins precede their canonical rows).
fn anchor_for_line(entry_lines: &[Option<u64>], line: u64) -> LocateOutcome {
    if let Some(index) = entry_lines.iter().position(|l| *l == Some(line)) {
        return LocateOutcome::Resolved {
            total_index: index,
            anchor: "exact",
        };
    }
    let mut best_before: Option<usize> = None;
    let mut best_after: Option<usize> = None;
    for (index, entry_line) in entry_lines.iter().enumerate() {
        let Some(entry_line) = entry_line else {
            continue;
        };
        if *entry_line <= line {
            // Lines are non-decreasing along the entry list, so the last
            // write is the greatest line ≤ the target.
            best_before = Some(index);
        } else if best_after.is_none() {
            best_after = Some(index);
        }
    }
    match best_before.or(best_after) {
        Some(index) => LocateOutcome::Resolved {
            total_index: index,
            anchor: "nearest",
        },
        // Only synthetic prelude entries exist: anchor at the top.
        None if !entry_lines.is_empty() => LocateOutcome::Resolved {
            total_index: 0,
            anchor: "nearest",
        },
        None => LocateOutcome::unavailable("the session renders no entries to anchor on"),
    }
}

fn native_locator_outcome(
    log_dir: &Path,
    contents: &str,
    entry_lines: &[Option<u64>],
    locator: &Locator,
) -> LocateOutcome {
    match locator {
        Locator::NativeMessageId { message_id } => {
            for (line_no, event) in parsed_session_lines(contents) {
                if event.get("event").and_then(|value| value.as_str())
                    != Some("conversation_message")
                {
                    continue;
                }
                if event
                    .pointer("/data/message_id")
                    .and_then(|value| value.as_str())
                    == Some(message_id.as_str())
                {
                    return anchor_for_line(entry_lines, line_no);
                }
            }
            LocateOutcome::unavailable("message not found in the session log")
        }
        // line_no 0 = "no event line; sourced from session_meta.json"
        // (the legacy top-level task fallback).
        Locator::NativeEvent {
            line_no: 0,
            content_hash16,
        } => {
            let task = std::fs::read_to_string(log_dir.join("session_meta.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|meta| {
                    meta.get("task")
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                });
            let Some(task) = task else {
                return LocateOutcome::unavailable(
                    "session metadata no longer carries the task",
                );
            };
            if content_hash_hex16(&task) == *content_hash16 {
                // Meta-sourced records have no event line: the top of the
                // log is the honest anchor.
                LocateOutcome::Resolved {
                    total_index: 0,
                    anchor: "nearest",
                }
            } else {
                LocateOutcome::stale("the session task text changed")
            }
        }
        Locator::NativeEvent {
            line_no,
            content_hash16,
        } => {
            let Some(line) = contents.lines().nth(*line_no as usize - 1) else {
                return LocateOutcome::stale(format!(
                    "the session log no longer reaches line {line_no}"
                ));
            };
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                return LocateOutcome::stale(format!(
                    "line {line_no} is no longer a session event"
                ));
            };
            let texts = native_event_line_texts(&event);
            if texts.is_empty() {
                return LocateOutcome::stale(format!(
                    "line {line_no} no longer carries a user message"
                ));
            }
            if texts
                .iter()
                .any(|text| content_hash_hex16(text) == *content_hash16)
            {
                anchor_for_line(entry_lines, *line_no)
            } else {
                LocateOutcome::stale(format!("the message at line {line_no} changed"))
            }
        }
        Locator::NativeSidecarSpan {
            file,
            offset,
            len,
            content_hash16,
        } => {
            let text = match locate_sidecar_span_text(log_dir, file, *offset, *len) {
                Ok(text) => text,
                Err(outcome) => return outcome,
            };
            if content_hash_hex16(&text) != *content_hash16 {
                return LocateOutcome::stale(
                    "the sidecar span content changed — the response was rewritten",
                );
            }
            // Anchor on the event referencing the span. The diagnostic
            // `model_response` renders an entry; the canonical
            // `conversation_message` (same span) does not — prefer
            // whichever line maps exactly.
            let referencing: Vec<u64> = parsed_session_lines(contents)
                .filter(|(_, event)| {
                    matches!(
                        event.get("event").and_then(|value| value.as_str()),
                        Some("model_response") | Some("conversation_message")
                    ) && event.get("file").and_then(|value| value.as_str())
                        == Some(file.as_str())
                        && event
                            .pointer("/data/model_offset")
                            .and_then(|value| value.as_u64())
                            == Some(*offset)
                })
                .map(|(line_no, _)| line_no)
                .collect();
            for line_no in &referencing {
                if entry_lines.contains(&Some(*line_no)) {
                    return anchor_for_line(entry_lines, *line_no);
                }
            }
            match referencing.first() {
                Some(line_no) => anchor_for_line(entry_lines, *line_no),
                None => {
                    LocateOutcome::unavailable("no session event references the sidecar span")
                }
            }
        }
        Locator::ExternalRecordId { .. } | Locator::ExternalLine { .. } => {
            LocateOutcome::unavailable(
                "locator kind does not match the requested source (external locator, native session)",
            )
        }
    }
}

// ---------------------------------------------------------------------
// External (Codex / Claude Code / Kimi Code / Pi / legacy Gemini) resolution
// ---------------------------------------------------------------------

/// The transcript file the detail view renders — the same dispatch as
/// `external_session_entries_from_home`.
fn external_transcript_path(home: &Path, source: &str, session_id: &str) -> Option<PathBuf> {
    match source {
        "codex" => find_codex_session_file(home, session_id),
        // Same fallback the entries dispatch uses: a Task-tool child id
        // anchors against its subagent transcript.
        "claude-code" => find_claude_session_file_for_transcript(home, session_id)
            .or_else(|| find_claude_task_subagent_transcript(home, session_id)),
        "gemini" => find_gemini_session_file_for_transcript(home, session_id),
        "kimi" => find_kimi_subagent_wire(home, session_id).or_else(|| {
            let location = kimi_history::find_kimi_session_from_home(home, session_id)?;
            Some(location.selected_agent(session_id)?.wire_path.clone())
        }),
        "pi" => pi_history::find_pi_session_from_home(home, session_id).map(|entry| entry.path),
        _ => None,
    }
}

/// Texts an external record can hash — Codex event/payload lanes (the
/// shapes `ExternalLine` locators are minted from) plus the Claude
/// message-content shapes for forward-compat.
fn external_line_texts(obj: &serde_json::Value) -> Vec<String> {
    let mut texts = Vec::new();
    if let Some(payload) = obj.get("payload") {
        if let Some((_, text)) = codex_event_message_text(payload) {
            texts.push(text);
        }
        if let Some((_, text)) = codex_payload_text(payload) {
            texts.push(text);
        }
    }
    if let Some(content) = obj
        .get("message")
        .and_then(|message| message.get("content"))
    {
        texts.extend(message_prose_text(content));
        texts.extend(message_content_text(content));
    }
    texts
}

/// Last entry at or before `ts` (entries are in transcript order and both
/// sides are uniform RFC3339/ISO-8601 UTC strings, so lexicographic
/// comparison orders correctly), else the first entry.
fn nearest_entry_by_ts(entries: &[serde_json::Value], ts: &str) -> Option<usize> {
    if entries.is_empty() {
        return None;
    }
    if ts.is_empty() {
        return Some(0);
    }
    let mut best: Option<usize> = None;
    for (index, entry) in entries.iter().enumerate() {
        let Some(entry_ts) = entry
            .get("ts")
            .and_then(|value| value.as_str())
            .filter(|entry_ts| !entry_ts.is_empty())
        else {
            continue;
        };
        if entry_ts <= ts {
            best = Some(index);
        }
    }
    best.or(Some(0))
}

fn nearest_entry_outcome(entries: &[serde_json::Value], ts: &str) -> LocateOutcome {
    match nearest_entry_by_ts(entries, ts) {
        Some(index) => LocateOutcome::Resolved {
            total_index: index,
            anchor: "nearest",
        },
        None => LocateOutcome::unavailable("the transcript renders no entries to anchor on"),
    }
}

/// Claude: find the record with this `uuid` in the main transcript and
/// anchor its rendered entry (entries carry no ids — match the same
/// `(timestamp, content)` the entry builder used). A uuid that lives only
/// in a subagent transcript is typed `unavailable` with the reason: the
/// detail view renders the main transcript only.
fn claude_record_outcome(
    entries: &[serde_json::Value],
    path: &Path,
    record_id: &str,
) -> LocateOutcome {
    let Ok(file) = std::fs::File::open(path) else {
        return LocateOutcome::unavailable("session transcript unreadable");
    };
    let Ok(meta) = file.metadata() else {
        return LocateOutcome::unavailable("session transcript unreadable");
    };
    if meta.len() > LOCATE_MAX_TRANSCRIPT_BYTES {
        return LocateOutcome::unavailable("session transcript exceeds locate size limit");
    }
    let mut reader = std::io::BufReader::new(file.take(LOCATE_MAX_TRANSCRIPT_BYTES));
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return LocateOutcome::unavailable("session transcript unreadable"),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains(record_id) {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if obj.get("uuid").and_then(|value| value.as_str()) != Some(record_id) {
            continue;
        }
        let ts = value_str(&obj, "timestamp").unwrap_or_default();
        let texts: Vec<String> = obj
            .get("message")
            .and_then(|message| message.get("content"))
            .map(|content| {
                [message_prose_text(content), message_content_text(content)]
                    .into_iter()
                    .flatten()
                    .collect()
            })
            .unwrap_or_default();
        if let Some(index) = entries.iter().position(|entry| {
            entry.get("ts").and_then(|value| value.as_str()) == Some(ts.as_str())
                && entry
                    .get("content")
                    .and_then(|value| value.as_str())
                    .is_some_and(|content| texts.iter().any(|text| text == content))
        }) {
            return LocateOutcome::Resolved {
                total_index: index,
                anchor: "exact",
            };
        }
        // The record exists but renders no entry (filtered lane): anchor
        // the moment instead.
        return nearest_entry_outcome(entries, &ts);
    }
    if claude_record_in_subagent_transcripts(path, record_id) {
        return LocateOutcome::unavailable(
            "the message is in a subagent transcript, which the session detail view does not display",
        );
    }
    LocateOutcome::unavailable("record not found in the session transcript")
}

/// The subagent transcripts sit beside the main file:
/// `<uuid>/subagents/agent-*.jsonl` (S0b). Strict `.jsonl` extension —
/// `.jsonl.backup`/`.bak*` siblings are excluded.
fn claude_record_in_subagent_transcripts(main_path: &Path, record_id: &str) -> bool {
    let Some(stem) = main_path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    let Some(parent) = main_path.parent() else {
        return false;
    };
    let Ok(dir) = std::fs::read_dir(parent.join(stem).join("subagents")) else {
        return false;
    };
    let mut line = String::new();
    for entry in dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        if file
            .metadata()
            .map(|meta| meta.len() > LOCATE_MAX_TRANSCRIPT_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        let mut reader = std::io::BufReader::new(file.take(LOCATE_MAX_TRANSCRIPT_BYTES));
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if !line.contains(record_id) {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                continue;
            };
            if obj.get("uuid").and_then(|value| value.as_str()) == Some(record_id) {
                return true;
            }
        }
    }
    false
}

/// Codex: the exact `item_id` entry match already failed (caller); find
/// the response_item in the rollout to at least anchor its moment. A
/// missing id in the current rollout usually means a same-thread restore
/// rewrote the file.
fn codex_record_outcome(
    entries: &[serde_json::Value],
    path: &Path,
    record_id: &str,
) -> LocateOutcome {
    let Ok(file) = std::fs::File::open(path) else {
        return LocateOutcome::unavailable("session transcript unreadable");
    };
    let Ok(meta) = file.metadata() else {
        return LocateOutcome::unavailable("session transcript unreadable");
    };
    if meta.len() > LOCATE_MAX_TRANSCRIPT_BYTES {
        return LocateOutcome::unavailable("session transcript exceeds locate size limit");
    }
    let mut reader = std::io::BufReader::new(file.take(LOCATE_MAX_TRANSCRIPT_BYTES));
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return LocateOutcome::unavailable("session transcript unreadable"),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains(record_id) {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if codex_response_item_id(&obj).as_deref() != Some(record_id) {
            continue;
        }
        let ts = value_str(&obj, "timestamp").unwrap_or_default();
        return nearest_entry_outcome(entries, &ts);
    }
    LocateOutcome::unavailable(
        "record not found in the current rollout — the thread may have been rewritten",
    )
}

fn external_locator_outcome(
    home: &Path,
    source: &str,
    session_id: &str,
    entries: &[serde_json::Value],
    locator: &Locator,
) -> LocateOutcome {
    match locator {
        Locator::ExternalRecordId { record_id } => {
            // Codex message entries carry the real response_item id; Kimi
            // entries carry a stable `<agent-id>:<wire-id>` record id.
            if let Some(index) = entries.iter().position(|entry| {
                entry.get("item_id").and_then(|value| value.as_str()) == Some(record_id.as_str())
                    || entry.get("record_id").and_then(|value| value.as_str())
                        == Some(record_id.as_str())
                    || entry.get("message_uuid").and_then(|value| value.as_str())
                        == Some(record_id.as_str())
            }) {
                return LocateOutcome::Resolved {
                    total_index: index,
                    anchor: "exact",
                };
            }
            let Some(path) = external_transcript_path(home, source, session_id) else {
                return LocateOutcome::unavailable("session transcript not found");
            };
            match source {
                "claude-code" => claude_record_outcome(entries, &path, record_id),
                "codex" => codex_record_outcome(entries, &path, record_id),
                "kimi" => {
                    LocateOutcome::unavailable("record not found in the selected Kimi agent wire")
                }
                "pi" => LocateOutcome::unavailable(
                    "record belongs to an inactive Pi branch and is not in the current replay",
                ),
                other => LocateOutcome::unavailable(format!(
                    "locate is not supported for {other} sessions"
                )),
            }
        }
        Locator::ExternalLine {
            line_no,
            content_hash16,
            // Best-effort by design (plan §7): the generation pinned the
            // rewrite that minted the locator, but only the live file is
            // resolvable — the content hash is the actual verifier.
            generation: _,
        } => {
            let Some(path) = external_transcript_path(home, source, session_id) else {
                return LocateOutcome::unavailable("session transcript not found");
            };
            let Ok(file) = std::fs::File::open(&path) else {
                return LocateOutcome::unavailable("session transcript unreadable");
            };
            let Ok(meta) = file.metadata() else {
                return LocateOutcome::unavailable("session transcript unreadable");
            };
            if meta.len() > LOCATE_MAX_TRANSCRIPT_BYTES {
                return LocateOutcome::unavailable("session transcript exceeds locate size limit");
            }
            if *line_no == 0 {
                return LocateOutcome::stale("locator points at no transcript line");
            }
            let mut reader = std::io::BufReader::new(file.take(LOCATE_MAX_TRANSCRIPT_BYTES));
            let mut line = String::new();
            let mut current_line: u64 = 0;
            let mut found = false;
            while current_line < *line_no {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        current_line += 1;
                        if current_line == *line_no {
                            found = true;
                            break;
                        }
                    }
                    Err(_) => {
                        return LocateOutcome::unavailable("session transcript unreadable");
                    }
                }
            }
            if !found {
                return LocateOutcome::stale(format!(
                    "the transcript no longer reaches line {line_no} — the thread was rewritten"
                ));
            }
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                return LocateOutcome::stale(format!(
                    "line {line_no} is no longer a transcript record"
                ));
            };
            let ts = value_str(&obj, "timestamp").unwrap_or_default();
            let matched = external_line_texts(&obj)
                .into_iter()
                .find(|text| content_hash_hex16(text) == *content_hash16);
            let Some(text) = matched else {
                return LocateOutcome::stale(format!(
                    "the message at line {line_no} changed — the thread was rewritten"
                ));
            };
            if let Some(index) = entries.iter().position(|entry| {
                entry.get("content").and_then(|value| value.as_str()) == Some(text.as_str())
                    && (ts.is_empty()
                        || entry.get("ts").and_then(|value| value.as_str()) == Some(ts.as_str()))
            }) {
                return LocateOutcome::Resolved {
                    total_index: index,
                    anchor: "exact",
                };
            }
            nearest_entry_outcome(entries, &ts)
        }
        Locator::NativeMessageId { .. }
        | Locator::NativeEvent { .. }
        | Locator::NativeSidecarSpan { .. } => LocateOutcome::unavailable(
            "locator kind does not match the requested source (native locator, external session)",
        ),
    }
}
