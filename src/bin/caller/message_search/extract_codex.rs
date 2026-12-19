//! Codex rollout → message-search extraction (B3 of the message-search
//! program; plan `~/message-search-plan.md` §5). Walks ONE rollout file
//! into a [`SessionShard`]: canonical user/assistant prose plus the
//! supersession marks the reader replays (`derive_active`) — the
//! extractor never computes superseded status itself.
//!
//! Lane rules, grounded in the S0a corpus measurement (2026-07-11):
//! - User text is dual-represented: an `event_msg`/`user_message` twins
//!   a `response_item` with role `user` 99.3% of the time, full-text
//!   exact — counting both would double the user lane. The `event_msg`
//!   lane is canonical here; `response_item` user items are skipped
//!   entirely, which also removes the machine injections that ride that
//!   lane with no event twin (AGENTS.md dumps, `<environment_context>`,
//!   `<turn_aborted>`, … — 39% of naive user-lane bytes). The injection
//!   filter still guards the event lane as cheap insurance.
//! - Assistant prose is canonical on `response_item` `message` items
//!   with role `assistant`; `developer`-role items are harness config
//!   and are skipped. (`event_msg`/`agent_message` is the assistant
//!   twin lane — unused, matching the catalog's canonical-items rule.)
//! - `thread_rolled_back` events append in place: `num_turns` and/or an
//!   item anchor (anchors usually arrive with `num_turns == 0`).
//!
//! Hermetic: the caller hands the rollout path (plus the previously
//! published shard and a generation number on rewrite detection);
//! nothing here resolves homes or the environment.

use super::cursor::{for_each_complete_line_from, CursorCheck, SourceCursor};
use super::record::{cap_text, Locator, MessageRecord, Role, Source, SupersessionMark};
use super::store::SessionShard;
use crate::external_agent::codex::rollout::{
    codex_event_message_text, codex_payload_text, codex_response_item_id,
    codex_thread_rollback_anchor, is_codex_injected_user_text, value_str,
};
use std::path::Path;

/// Extract one Codex rollout file into a session shard + source cursors.
///
/// `generation` tags every record parsed from the CURRENT file bytes.
/// `prior` is the session's previously published shard; pass it — with a
/// bumped, strictly higher `generation` — when the source was detected
/// REWRITTEN (a same-path cursor returning `CursorCheck::Rewritten`: a
/// Codex same-thread restore rewrites the rollout in place — note for
/// other rollout readers: this rewrite is why the anchor-scan cache in
/// `managed_context_ops/anchors.rs` keys on the file CHANGE STAMP, never
/// on (len, mtime), which a same-length in-place rewrite can alias). The prior
/// generations' records are then retained and republished alongside the
/// new generation's, never discarded (plan §5 index-everything), with a
/// [`SupersessionMark::GenerationRestore`] recording that the freshly
/// parsed generation is the active branch. On the normal (append/new)
/// path pass `prior: None`: the full re-parse IS the session's shard.
///
/// Prior `TurnCount`/`ItemAnchor` marks are deliberately NOT republished
/// across a generation merge: they were scoped to the abandoned branch's
/// record frame, and replayed over the merged record vec they alias onto
/// the new generation's records (turn ordinals restart per parse; anchor
/// item ids recur in restored prefixes), which would make LIVE messages
/// read superseded. Dropping them fails in the safe direction — an
/// abandoned branch over-reads as active (D2 surfaces superseded hits by
/// default anyway) rather than the live thread under-reading. The prior
/// `GenerationRestore` chain (branch transitions) is kept.
pub(crate) fn extract_codex_session(
    rollout_path: &Path,
    prior: Option<&SessionShard>,
    generation: u32,
) -> std::io::Result<(SessionShard, Vec<SourceCursor>)> {
    let mut session_id: Option<String> = None;
    let mut records: Vec<MessageRecord> = Vec::new();
    let mut marks: Vec<SupersessionMark> = Vec::new();
    // Codex user-turn ordinal frame: increments on EVERY
    // `event_msg`/`user_message` (mirroring the wrapper-side
    // `UserTurnRevisionState` counting), including messages the filters
    // below drop, so record ordinals stay aligned with the frame
    // `thread_rolled_back.num_turns` counts in.
    let mut user_turn: u32 = 0;
    // Every rollout line carries an RFC3339 `timestamp`; carry the last
    // parseable one forward for (rare) lines missing their own.
    let mut ts_ms: i64 = 0;

    let mut line_no: u64 = 0;
    let consumed = for_each_complete_line_from(rollout_path, 0, |line| {
        line_no += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return;
        };
        if let Some(parsed) = value_str(&obj, "timestamp").as_deref().and_then(rfc3339_ms) {
            ts_ms = parsed;
        }
        let Some(payload) = obj.get("payload") else {
            return;
        };
        match obj.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "session_meta" => {
                // `payload.id` is this rollout's own id (the rule
                // `codex_session_file_id` applies); the sibling
                // `session_id` field is the SPAWNING thread on subagent
                // rollouts — not this file's identity.
                if session_id.is_none() {
                    session_id = value_str(payload, "id");
                }
            }
            "event_msg" => match payload.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "thread_rolled_back" => {
                    let num_turns = payload
                        .get("num_turns")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    if num_turns > 0 {
                        marks.push(SupersessionMark::TurnCount {
                            // Untrusted on-disk count: clamp for the cast;
                            // replay is bounded by the turns that exist.
                            num_turns: num_turns.min(u32::MAX as u64) as u32,
                            at_ms: ts_ms,
                        });
                    }
                    if let Some((item_id, position)) = codex_thread_rollback_anchor(payload) {
                        marks.push(SupersessionMark::ItemAnchor {
                            item_id,
                            position,
                            at_ms: ts_ms,
                        });
                    }
                }
                "user_message" => {
                    user_turn = user_turn.saturating_add(1);
                    let Some((_, text)) = codex_event_message_text(payload) else {
                        return;
                    };
                    if text.trim().is_empty() || is_codex_injected_user_text(&text) {
                        return;
                    }
                    records.push(message_record(
                        Role::User,
                        text,
                        ts_ms,
                        generation,
                        line_no,
                        None,
                        Some(user_turn),
                    ));
                }
                _ => {}
            },
            "response_item" => {
                let Some((role, text)) = codex_payload_text(payload) else {
                    return;
                };
                // role "user" is the event_msg twin lane (dedup) plus the
                // machine injections; "developer" is harness config.
                if role != "assistant" || text.trim().is_empty() {
                    return;
                }
                let item_id = codex_response_item_id(&obj);
                // Assistant records carry the ordinal of the user turn
                // they follow: `TurnCount` supersession is defined as the
                // rolled-back user turns AND their following assistant
                // records (record.rs), and the replay keys on `user_turn`.
                let turn = (user_turn > 0).then_some(user_turn);
                records.push(message_record(
                    Role::Assistant,
                    text,
                    ts_ms,
                    generation,
                    line_no,
                    item_id,
                    turn,
                ));
            }
            _ => {}
        }
    })?;

    let session_id = session_id.unwrap_or_else(|| {
        // Degenerate rollout with no session_meta line: fall back to the
        // (unique) file stem so records still key deterministically.
        rollout_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    for record in &mut records {
        record.session_id = session_id.clone();
    }

    let shard = match prior {
        None => SessionShard { records, marks },
        Some(prior) => {
            let mut merged_records = prior.records.clone();
            merged_records.extend(records);
            let mut merged_marks: Vec<SupersessionMark> = prior
                .marks
                .iter()
                .filter(|mark| matches!(mark, SupersessionMark::GenerationRestore { .. }))
                .cloned()
                .collect();
            merged_marks.push(SupersessionMark::GenerationRestore {
                active_generation: generation,
                at_ms: ts_ms,
            });
            merged_marks.extend(marks);
            SessionShard {
                records: merged_records,
                marks: merged_marks,
            }
        }
    };

    let cursors = SourceCursor::capture(rollout_path, consumed)
        .into_iter()
        .collect();
    Ok((shard, cursors))
}

/// Fold a Codex rollout append into the session's previously published shard
/// without re-reading the entire file from byte 0. Sound when the caller
/// verified `CursorCheck::Appended` on a cursor carrying both rewrite-detection
/// windows; re-checks `saved.check()` after reading to guard against TOCTOU
/// rewrites (falling back to a full parse if the file changed under us).
pub(crate) fn fold_codex_append(
    session_id: &str,
    rollout_path: &Path,
    saved: &SourceCursor,
    prior: &SessionShard,
    generation: u32,
) -> std::io::Result<Option<(SessionShard, SourceCursor)>> {
    let mut user_turn: u32 = prior
        .records
        .iter()
        .filter(|r| r.generation == generation)
        .filter_map(|r| r.user_turn)
        .max()
        .unwrap_or(0);
    let mut ts_ms: i64 = prior
        .records
        .iter()
        .filter(|r| r.generation == generation)
        .map(|r| r.ts_ms)
        .max()
        .unwrap_or(0);
    let mut line_no: u64 = prior
        .records
        .iter()
        .filter(|r| r.generation == generation)
        .filter_map(|r| match r.locator {
            Locator::ExternalLine { line_no, .. } => Some(line_no),
            _ => None,
        })
        .max()
        .unwrap_or(0);

    let mut suffix_records: Vec<MessageRecord> = Vec::new();
    let mut suffix_marks: Vec<SupersessionMark> = Vec::new();

    let consumed =
        for_each_complete_line_from(rollout_path, saved.last_complete_line_offset, |line| {
            line_no += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return;
            }
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                return;
            };
            if let Some(parsed) = value_str(&obj, "timestamp").as_deref().and_then(rfc3339_ms) {
                ts_ms = parsed;
            }
            let Some(payload) = obj.get("payload") else {
                return;
            };
            match obj.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "event_msg" => match payload.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "thread_rolled_back" => {
                        let num_turns = payload
                            .get("num_turns")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        if num_turns > 0 {
                            suffix_marks.push(SupersessionMark::TurnCount {
                                num_turns: num_turns.min(u32::MAX as u64) as u32,
                                at_ms: ts_ms,
                            });
                        }
                        if let Some((item_id, position)) = codex_thread_rollback_anchor(payload) {
                            suffix_marks.push(SupersessionMark::ItemAnchor {
                                item_id,
                                position,
                                at_ms: ts_ms,
                            });
                        }
                    }
                    "user_message" => {
                        user_turn = user_turn.saturating_add(1);
                        let Some((_, text)) = codex_event_message_text(payload) else {
                            return;
                        };
                        if text.trim().is_empty() || is_codex_injected_user_text(&text) {
                            return;
                        }
                        let mut rec = message_record(
                            Role::User,
                            text,
                            ts_ms,
                            generation,
                            line_no,
                            None,
                            Some(user_turn),
                        );
                        rec.session_id = session_id.to_string();
                        suffix_records.push(rec);
                    }
                    _ => {}
                },
                "response_item" => {
                    let Some((role, text)) = codex_payload_text(payload) else {
                        return;
                    };
                    if role != "assistant" || text.trim().is_empty() {
                        return;
                    }
                    let item_id = codex_response_item_id(&obj);
                    let turn = (user_turn > 0).then_some(user_turn);
                    let mut rec = message_record(
                        Role::Assistant,
                        text,
                        ts_ms,
                        generation,
                        line_no,
                        item_id,
                        turn,
                    );
                    rec.session_id = session_id.to_string();
                    suffix_records.push(rec);
                }
                _ => {}
            }
        })?;

    let Some(cursor) = SourceCursor::capture(rollout_path, consumed) else {
        return Ok(None);
    };
    if !matches!(
        saved.check(),
        CursorCheck::Appended | CursorCheck::Unchanged
    ) {
        return Ok(None);
    }

    let mut records = Vec::with_capacity(prior.records.len().saturating_add(suffix_records.len()));
    records.extend_from_slice(&prior.records);
    records.append(&mut suffix_records);
    let mut marks = Vec::with_capacity(prior.marks.len().saturating_add(suffix_marks.len()));
    marks.extend_from_slice(&prior.marks);
    marks.append(&mut suffix_marks);
    Ok(Some((SessionShard { records, marks }, cursor)))
}

fn rfc3339_ms(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn message_record(
    role: Role,
    text: String,
    ts_ms: i64,
    generation: u32,
    line_no: u64,
    item_id: Option<String>,
    user_turn: Option<u32>,
) -> MessageRecord {
    // Fingerprint the FULL extracted text (pre-cap): the hash is the
    // message's content identity, not the truncation's.
    let content_hash16 = crate::session_log::content_hash_hex16(&text);
    let (text, truncated) = cap_text(text);
    let locator = match item_id.as_deref() {
        Some(record_id) => Locator::ExternalRecordId {
            record_id: record_id.to_string(),
        },
        None => Locator::ExternalLine {
            generation,
            line_no,
            content_hash16,
        },
    };
    MessageRecord {
        source: Source::Codex,
        session_id: String::new(), // backfilled once session_meta is known
        role,
        ts_ms,
        text,
        locator,
        seq: None,
        user_turn,
        item_id,
        subagent: false,
        generation,
        truncated,
    }
}
