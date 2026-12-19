//! B2: the intendant-session extractor (message-search plan §5, intendant
//! lane). Walks ONE session log dir — `session.jsonl` plus the `turns/`
//! sidecars its events reference — and derives that session's
//! [`SessionShard`] + cursors. Pure per-dir: no home/env resolution here;
//! the wiring edge enumerates the logs root and decides publishing.
//!
//! Two eras coexist on disk (plan §4):
//! - **New era** (post-F1 binaries): canonical `conversation_message`
//!   rows — user text inline, assistant text as a sidecar span shared
//!   with the diagnostic `model_response` event. `conversation_rewound`
//!   rows become [`SupersessionMark::SeqCut`]s.
//! - **Legacy era** (pre-F1 logs, or the pre-marker segment of a resumed
//!   session): user text is reconstructed best-effort from
//!   `session_started` tasks (falling back to `session_meta.json` — a
//!   top-level session has ONLY the meta copy), delivered steers
//!   (`steer_requested` ⋈ `steer_delivered` on id), and
//!   `"Round {N} follow-up:"` info lines; assistant text from
//!   `model_response` sidecar spans. askHuman answers were never
//!   persisted pre-F1 — none exist to extract.
//!
//! The `conversation_message_epoch` marker is the era boundary: legacy
//! extraction stops STRICTLY at the first marker, and its
//! `(seq, role, content-hash)` mapping assigns seqs to legacy-extracted
//! records so rewind cuts cover them (hash mismatch — preludes, images —
//! just leaves a record uncorrelated: it stays active, never wrongly
//! superseded).
//!
//! Wrappers with native transcripts are skipped so their messages are
//! indexed once by the backend's own extractor. Antigravity has no file
//! extractor. Its Intendant log is the searchable record, keyed by the
//! wrapper ID so separate runs of a resumed thread remain addressable.

use super::cursor::{for_each_complete_line_from, SourceCursor};
use super::record::{
    cap_text, Locator, MessageRecord, Role, Source, SupersessionMark, MESSAGE_TEXT_CAP_BYTES,
};
use super::store::SessionShard;
use crate::session_log::{content_hash_hex16, SessionMeta};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path};

/// One session dir's extraction. `wrapper` marks a skipped mirror (see
/// the module doc). Its cursor still lets the indexer skip repeated scans.
pub(crate) struct IntendantExtraction {
    pub shard: SessionShard,
    pub cursors: Vec<SourceCursor>,
    pub wrapper: bool,
}

/// Extract one intendant session log dir. Missing `session.jsonl` yields
/// an empty extraction (a dir that never logged has nothing to index).
pub(crate) fn extract_intendant_session(log_dir: &Path) -> std::io::Result<IntendantExtraction> {
    let session_jsonl = log_dir.join("session.jsonl");
    if !session_jsonl.exists() {
        return Ok(IntendantExtraction {
            shard: SessionShard::default(),
            cursors: Vec::new(),
            wrapper: false,
        });
    }
    let meta = read_meta(log_dir);
    let session_id = log_dir
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .or_else(|| meta.as_ref().map(|meta| meta.session_id.clone()))
        .unwrap_or_else(|| "unknown".to_string());

    // Single STREAMING parse pass (no whole-file Vec<String>); era
    // decisions need whole-file facts (marker position, wrapper flag,
    // whether any canonical rows exist at all), so the parsed events are
    // still collected.
    let mut events: Vec<(u64, serde_json::Value)> = Vec::new();
    let mut wrapper = false;
    let mut agy_thread_id = None;
    let mut first_marker: Option<usize> = None;
    let mut any_conversation_message = false;
    let mut line_no: u64 = 0;
    let consumed = for_each_complete_line_from(&session_jsonl, 0, |line| {
        line_no += 1;
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return; // torn or foreign line: not extractable, never fatal
        };
        match value.get("event").and_then(|event| event.as_str()) {
            Some("session_identity") => {
                wrapper = true;
                // The daemon log also receives identity events for its
                // children. Only this wrapper's own binding is authoritative.
                if let Some(identity) = crate::session_identity::identity_from_event(&value) {
                    if crate::session_identity::event_names_session(
                        identity.wrapper_id.as_deref(),
                        &session_id,
                        meta.as_ref().map(|m| m.session_id.as_str()),
                    ) {
                        agy_thread_id =
                            (identity.source == "agy").then_some(identity.backend_session_id);
                    }
                }
            }
            Some("conversation_message_epoch") => {
                first_marker.get_or_insert(events.len());
            }
            Some("conversation_message") => any_conversation_message = true,
            _ => {}
        }
        events.push((line_no, value));
    })?;

    let cursors = SourceCursor::capture(&session_jsonl, consumed)
        .map(|cursor| vec![cursor])
        .unwrap_or_default();
    if wrapper && agy_thread_id.is_none() {
        return Ok(IntendantExtraction {
            shard: SessionShard::default(),
            cursors,
            wrapper: true,
        });
    }

    // Era rule: a marker splits explicitly; without one, the presence of
    // any canonical row means the session was born new-era (its
    // session_started / follow-up info lines still exist as diagnostics
    // and MUST NOT be extracted a second time).
    let legacy_end = match first_marker {
        Some(marker_index) => marker_index,
        None if any_conversation_message => 0,
        None => events.len(),
    };

    let mut records: Vec<MessageRecord> = Vec::new();
    let mut marks: Vec<SupersessionMark> = Vec::new();
    // Full-text hashes of legacy records (index-aligned) for epoch-mapping
    // correlation; computed BEFORE capping so they match canonical hashes.
    let mut legacy_hashes: Vec<Option<String>> = Vec::new();

    let mut dater = LegacyDater::new(meta.as_ref());
    let mut pending_steers: Vec<(String, String, u64)> = Vec::new(); // (id, text, line_no)
    let mut legacy_task_seen = false;

    // A daemon/parent log mirrors its supervised children's activity as
    // session-scoped rows (`data.session_id` = the child): those rows are
    // canonical in the CHILD's own log dir and must not be re-extracted
    // here. Rows scoped to this session (or unscoped — the classic
    // single-session shape) stay. Deliberate coverage loss: February-era
    // MCP multi-task logs scoped their per-task rows to child ids inside
    // the parent dir; those pre-F1 corpses lose their task rows to this
    // rule, which is the right trade against double-indexing every
    // currently-supervised session.
    let foreign = |data: Option<&serde_json::Value>| -> bool {
        data.and_then(|data| data.get("session_id"))
            .and_then(|id| id.as_str())
            .is_some_and(|id| id != session_id && agy_thread_id.as_deref() != Some(id))
    };

    let record_base = |role: Role, ts_ms: i64, text: String, locator: Locator| {
        let (text, truncated) = cap_text(text);
        MessageRecord {
            source: Source::Intendant,
            session_id: session_id.clone(),
            role,
            ts_ms,
            text,
            locator,
            seq: None,
            user_turn: None,
            item_id: None,
            subagent: false,
            generation: 0,
            truncated,
        }
    };

    for (position, (line_no, event)) in events.iter().enumerate() {
        let name = event.get("event").and_then(|event| event.as_str());
        let data = event.get("data");
        let ts_ms_field = event.get("ts_ms").and_then(|ts| ts.as_i64());
        match name {
            // ---- Canonical lane (any position; see the era rule) ----
            Some("conversation_message") => {
                let Some(data) = data else { continue };
                let (Some(message_id), Some(seq), Some(role)) = (
                    data.get("message_id").and_then(|id| id.as_str()),
                    data.get("message_seq").and_then(|seq| seq.as_u64()),
                    data.get("role").and_then(|role| role.as_str()),
                ) else {
                    continue;
                };
                let ts_ms = ts_ms_field.unwrap_or(0);
                let locator = Locator::NativeMessageId {
                    message_id: message_id.to_string(),
                };
                let mut record = match role {
                    "user" => {
                        let Some(text) = data.get("text").and_then(|text| text.as_str()) else {
                            continue;
                        };
                        record_base(Role::User, ts_ms, text.to_string(), locator)
                    }
                    "assistant" => {
                        let Some(text) = read_event_span(log_dir, event, data) else {
                            continue; // span unreadable: anomaly, skip
                        };
                        record_base(Role::Assistant, ts_ms, text, locator)
                    }
                    _ => continue,
                };
                record.seq = Some(seq);
                records.push(record);
                legacy_hashes.push(None);
            }
            Some("conversation_rewound") => {
                let Some(data) = data else { continue };
                let Some(cut_after_seq) = data.get("cut_after_seq").and_then(|seq| seq.as_u64())
                else {
                    continue;
                };
                let at_ms = data
                    .get("superseded_at_ms")
                    .and_then(|at| at.as_i64())
                    .or(ts_ms_field)
                    .unwrap_or(0);
                marks.push(SupersessionMark::SeqCut {
                    cut_after_seq,
                    at_ms,
                });
            }
            // ---- Legacy lane (strictly before the era boundary) ----
            Some("session_started") if position < legacy_end && agy_thread_id.is_none() => {
                if foreign(data) {
                    continue;
                }
                let ts_ms = dater.date_row(ts_ms_field, event);
                let task = data
                    .and_then(|data| data.get("task"))
                    .and_then(|task| task.as_str());
                if let Some(task) = task {
                    legacy_task_seen = true;
                    push_legacy(
                        &mut records,
                        &mut legacy_hashes,
                        record_base(
                            Role::User,
                            ts_ms,
                            task.to_string(),
                            Locator::NativeEvent {
                                line_no: *line_no,
                                content_hash16: content_hash_hex16(task),
                            },
                        ),
                        content_hash_hex16(task),
                    );
                }
            }
            Some("steer_requested") if position < legacy_end => {
                if foreign(data) {
                    continue;
                }
                let Some(data) = data else { continue };
                if let (Some(id), Some(text)) = (
                    data.get("id").and_then(|id| id.as_str()),
                    data.get("text").and_then(|text| text.as_str()),
                ) {
                    pending_steers.push((id.to_string(), text.to_string(), *line_no));
                }
            }
            Some("steer_delivered") if position < legacy_end => {
                if foreign(data) {
                    continue;
                }
                let Some(id) = data
                    .and_then(|data| data.get("id"))
                    .and_then(|id| id.as_str())
                else {
                    continue;
                };
                let Some(slot) = pending_steers.iter().position(|(known, _, _)| known == id) else {
                    continue; // delivered without a seen request: nothing to say
                };
                let (_, text, requested_line) = pending_steers.remove(slot);
                let ts_ms = dater.date_row(ts_ms_field, event);
                let hash = content_hash_hex16(&text);
                push_legacy(
                    &mut records,
                    &mut legacy_hashes,
                    record_base(
                        Role::User,
                        ts_ms,
                        text,
                        Locator::NativeEvent {
                            line_no: requested_line,
                            content_hash16: hash.clone(),
                        },
                    ),
                    hash,
                );
            }
            Some("info") if position < legacy_end => {
                let Some(message) = event.get("message").and_then(|message| message.as_str())
                else {
                    continue;
                };
                let text = if agy_thread_id.is_some() {
                    // The wrapper logs each sent prompt here. The task in
                    // meta/session_started would duplicate the first one.
                    message.strip_prefix("[user] ").map(str::to_string)
                } else {
                    parse_round_follow_up(message)
                };
                let Some(text) = text else { continue };
                let ts_ms = dater.date_row(ts_ms_field, event);
                let hash = content_hash_hex16(&text);
                push_legacy(
                    &mut records,
                    &mut legacy_hashes,
                    record_base(
                        Role::User,
                        ts_ms,
                        text,
                        Locator::NativeEvent {
                            line_no: *line_no,
                            content_hash16: hash.clone(),
                        },
                    ),
                    hash,
                );
            }
            Some("model_response") if position < legacy_end => {
                if foreign(data) {
                    continue;
                }
                let Some(data) = data else { continue };
                let Some(text) = read_event_span(log_dir, event, data) else {
                    continue;
                };
                let (Some(file), Some(offset), Some(len)) = (
                    event.get("file").and_then(|file| file.as_str()),
                    data.get("model_offset").and_then(|offset| offset.as_u64()),
                    data.get("model_bytes").and_then(|len| len.as_u64()),
                ) else {
                    continue;
                };
                let ts_ms = dater.date_row(ts_ms_field, event);
                let hash = content_hash_hex16(&text);
                push_legacy(
                    &mut records,
                    &mut legacy_hashes,
                    record_base(
                        Role::Assistant,
                        ts_ms,
                        text,
                        Locator::NativeSidecarSpan {
                            file: file.to_string(),
                            offset,
                            len,
                            content_hash16: hash.clone(),
                        },
                    ),
                    hash,
                );
            }
            _ => {}
        }
    }

    // Top-level legacy sessions carry the task only in session_meta.json.
    if agy_thread_id.is_none() && legacy_end == events.len() && !legacy_task_seen {
        if let Some(task) = meta.as_ref().and_then(|meta| meta.task.as_deref()) {
            let ts_ms = dater.meta_ts_ms();
            let hash = content_hash_hex16(task);
            // line_no 0 = "no event line; sourced from session_meta.json".
            push_legacy(
                &mut records,
                &mut legacy_hashes,
                record_base(
                    Role::User,
                    ts_ms,
                    task.to_string(),
                    Locator::NativeEvent {
                        line_no: 0,
                        content_hash16: hash.clone(),
                    },
                ),
                hash,
            );
        }
    }

    // Epoch correlation: assign seqs to legacy records by (role, hash),
    // greedily in mapping order (both sides are in conversation order).
    for (_, event) in &events {
        if event.get("event").and_then(|event| event.as_str()) != Some("conversation_message_epoch")
        {
            continue;
        }
        let Some(mapping) = event
            .get("data")
            .and_then(|data| data.get("mapping"))
            .and_then(|mapping| mapping.as_array())
        else {
            continue;
        };
        for row in mapping {
            let (Some(seq), Some(role), Some(hash)) = (
                row.get(0).and_then(|seq| seq.as_u64()),
                row.get(1).and_then(|role| role.as_str()),
                row.get(2).and_then(|hash| hash.as_str()),
            ) else {
                continue;
            };
            let role = match role {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                _ => continue,
            };
            if let Some(index) = (0..records.len()).find(|&index| {
                records[index].seq.is_none()
                    && records[index].role == role
                    && legacy_hashes[index].as_deref() == Some(hash)
            }) {
                records[index].seq = Some(seq);
            }
        }
    }

    Ok(IntendantExtraction {
        shard: SessionShard { records, marks },
        cursors,
        wrapper: false,
    })
}

fn push_legacy(
    records: &mut Vec<MessageRecord>,
    hashes: &mut Vec<Option<String>>,
    record: MessageRecord,
    full_text_hash: String,
) {
    records.push(record);
    hashes.push(Some(full_text_hash));
}

fn read_meta(log_dir: &Path) -> Option<SessionMeta> {
    let raw = std::fs::read_to_string(log_dir.join("session_meta.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Read the sidecar span an event references (`file` plus
/// `data.model_offset`/`data.model_bytes`). The read is bounded a little
/// past the record text cap — a corrupt length must not balloon memory;
/// the overlong tail is dropped by [`cap_text`] anyway. A short read
/// (bytes the event promised aren't there) is an anomaly: skip, don't
/// guess.
fn read_event_span(
    log_dir: &Path,
    event: &serde_json::Value,
    data: &serde_json::Value,
) -> Option<String> {
    let file = event.get("file").and_then(|file| file.as_str())?;
    let offset = data
        .get("model_offset")
        .and_then(|offset| offset.as_u64())?;
    let len = data.get("model_bytes").and_then(|len| len.as_u64())?;
    let relative = Path::new(file);
    // The log dir is the trust boundary: never follow an absolute or
    // parent-escaping reference out of it.
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    let bounded = len.min(MESSAGE_TEXT_CAP_BYTES as u64 + 8);
    let mut spanned = vec![0u8; bounded as usize];
    let mut handle = std::fs::File::open(log_dir.join(relative)).ok()?;
    handle.seek(SeekFrom::Start(offset)).ok()?;
    handle.read_exact(&mut spanned).ok()?;
    Some(String::from_utf8_lossy(&spanned).into_owned())
}

/// Parse a legacy `"Round {N} follow-up: {text}"` info line; the optional
/// `" ({n} attachment(s))"` suffix the emitter appends is stripped.
/// Best-effort by design: user text that itself ends with that shape loses
/// the tail (plan §5 records this lane as best-effort).
/// `pub(crate)`: the `locate=` resolver re-derives the same text to verify
/// a `NativeEvent` locator's content hash against the live line.
pub(crate) fn parse_round_follow_up(message: &str) -> Option<String> {
    let rest = message.strip_prefix("Round ")?;
    let space = rest.find(' ')?;
    if rest[..space].is_empty() || !rest[..space].bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let text = rest[space..].strip_prefix(" follow-up: ")?;
    if let Some(head) = text.strip_suffix(" attachment(s))") {
        if let Some(open) = head.rfind(" (") {
            if head[open + 2..].bytes().all(|byte| byte.is_ascii_digit())
                && !head[open + 2..].is_empty()
            {
                return Some(head[..open].to_string());
            }
        }
    }
    Some(text.to_string())
}

/// Dates legacy rows (plan §5): pre-F2 events carry only a local
/// time-of-day `ts`, so the calendar date comes from
/// `session_meta.json`'s `created_at` plus midnight-wrap inference (the
/// date advances whenever the time-of-day decreases between consecutive
/// dated rows). Naive datetimes are interpreted as UTC unless the meta's
/// `created_at_ms` reveals the session's true offset — deterministic
/// everywhere, and at worst hours off on pre-2026-07 sessions, which only
/// nudges the 14-day retention edge. Rows carrying `ts_ms` use it as-is.
struct LegacyDater {
    current: Option<chrono::NaiveDateTime>,
    offset_ms: i64,
    meta_ms: i64,
}

impl LegacyDater {
    fn new(meta: Option<&SessionMeta>) -> Self {
        let created_naive = meta.and_then(|meta| {
            chrono::NaiveDateTime::parse_from_str(&meta.created_at, "%Y-%m-%dT%H:%M:%S").ok()
        });
        let created_ms = meta.and_then(|meta| meta.created_at_ms);
        let offset_ms = match (created_naive, created_ms) {
            (Some(naive), Some(ms)) => ms - naive.and_utc().timestamp_millis(),
            _ => 0,
        };
        let meta_ms = created_ms
            .or_else(|| created_naive.map(|naive| naive.and_utc().timestamp_millis()))
            .unwrap_or(0);
        Self {
            current: created_naive,
            offset_ms,
            meta_ms,
        }
    }

    /// The best timestamp for a record sourced from the meta itself.
    fn meta_ts_ms(&self) -> i64 {
        self.meta_ms
    }

    fn date_row(&mut self, ts_ms: Option<i64>, event: &serde_json::Value) -> i64 {
        if let Some(ts_ms) = ts_ms {
            return ts_ms;
        }
        let Some(tod) = event
            .get("ts")
            .and_then(|ts| ts.as_str())
            .and_then(parse_time_of_day)
        else {
            return self.meta_ms;
        };
        let Some(current) = self.current else {
            // No meta anchor at all (broken dir): undatable, excluded by
            // retention rather than invented.
            return 0;
        };
        let date = if tod < current.time() {
            current.date().succ_opt().unwrap_or_else(|| current.date())
        } else {
            current.date()
        };
        let stamped = date.and_time(tod);
        self.current = Some(stamped);
        stamped.and_utc().timestamp_millis() + self.offset_ms
    }
}

fn parse_time_of_day(ts: &str) -> Option<chrono::NaiveTime> {
    chrono::NaiveTime::parse_from_str(ts, "%H:%M:%S%.3f")
        .or_else(|_| chrono::NaiveTime::parse_from_str(ts, "%H:%M:%S"))
        .ok()
}
