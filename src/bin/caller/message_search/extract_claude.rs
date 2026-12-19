//! Claude Code transcript extractor (message-search B4; plan §5, spike
//! report S0b): one main-session `<uuid>.jsonl` plus its
//! `<uuid>/subagents/agent-*.jsonl` siblings in, one [`SessionShard`] +
//! per-file [`SourceCursor`]s out.
//!
//! Hermetic by construction: every input is a parameter — no env or home
//! resolution here. The wiring edge (a later PR) enumerates
//! `~/.claude/projects/**`, resolves subagent dirs by session uuid
//! CORPUS-WIDE (a session's subdir can live under a DIFFERENT project dir
//! than its main jsonl after a worktree relocation — S0b Q1), and
//! publishes the shard under the session key `claude-code:<session_id>`.
//!
//! Claude Code has no rollback/rewind mechanism, and compaction is not
//! supersession (a compacted message was still said — plan §4/§5), so
//! this extractor NEVER emits `SupersessionMark`s. Transcripts are
//! append-only (S0b Q4), so every record is `generation` 0: a `Rewritten`
//! cursor check means a full re-extract, never a generation bump — record
//! identity is the duplicate-free record `uuid`.

use super::cursor::{for_each_complete_line_from, CursorCheck, SourceCursor};
use super::record::{cap_text, Locator, MessageRecord, Role, Source};
use super::store::SessionShard;
use crate::external_agent::transcript_text::{is_injected_external_user_text, message_prose_text};
use std::path::{Path, PathBuf};

/// Extract one Claude Code session — the main `<uuid>.jsonl` transcript
/// plus its `subagents/agent-*.jsonl` siblings — into a publishable
/// [`SessionShard`] and one [`SourceCursor`] per consumed file.
///
/// * `session_id` — the session uuid (== the main file's stem == the
///   subagent dir's name). Every record, subagent records included, is
///   keyed to it: subagents are indexed under the PARENT session, tagged
///   `subagent` (plan §5; their `sessionId` field equals the parent uuid).
///   The caller publishes the shard as `claude-code:<session_id>`.
/// * `main_path` must be a strict-`.jsonl` transcript; backup artifacts
///   (`*.jsonl.backup`, `*.jsonl.bak-*` — S0b Q6) are refused as
///   `InvalidInput`.
/// * `subagent_paths` entries that are not `agent-*.jsonl` transcripts
///   (meta.json sidecars, backups, workflow journals) are silently
///   skipped, so one sloppy enumeration can neither poison nor fail the
///   session.
///
/// Records are ordered main file first, then subagent files sorted by
/// path, line order within each file: line order is the authoritative
/// intra-file order (S0b Q4 — uuids are random, timestamps tie at ms),
/// there is no authoritative cross-file interleave, and the deterministic
/// walk keeps shard bytes stable so the store's content-named generation
/// files dedup across passes. A partial trailing line (live writer
/// mid-append — S0b gotcha 7) stays unconsumed; its bytes sit past the
/// returned cursor offset and read as `CursorCheck::Appended`.
pub(crate) fn extract_claude_session(
    session_id: &str,
    main_path: &Path,
    subagent_paths: &[PathBuf],
) -> std::io::Result<(SessionShard, Vec<SourceCursor>)> {
    if !is_strict_jsonl(main_path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "not a .jsonl transcript (backup/sidecar artifacts are excluded): {}",
                main_path.display()
            ),
        ));
    }
    let mut shard = SessionShard::default(); // marks stay empty: no Claude supersession
    let mut cursors = Vec::new();
    walk_transcript(
        main_path,
        session_id,
        false,
        &mut shard.records,
        &mut cursors,
    )?;
    for path in claude_transcript_agents(subagent_paths) {
        walk_transcript(path, session_id, true, &mut shard.records, &mut cursors)?;
    }
    Ok((shard, cursors))
}

/// The subagent paths [`extract_claude_session`] actually consumes, in its
/// consumption order (transcript-shaped only, sorted, deduped). The
/// incremental fold matches saved cursors against exactly this set, and
/// only files in this set can ever change the shard.
pub(crate) fn claude_transcript_agents(subagent_paths: &[PathBuf]) -> Vec<&PathBuf> {
    let mut agents: Vec<&PathBuf> = subagent_paths
        .iter()
        .filter(|path| is_subagent_transcript(path))
        .collect();
    agents.sort();
    agents.dedup();
    agents
}

/// Consume every complete line of one transcript file, appending its
/// message-lane records and its cursor.
fn walk_transcript(
    path: &Path,
    session_id: &str,
    subagent: bool,
    records: &mut Vec<MessageRecord>,
    cursors: &mut Vec<SourceCursor>,
) -> std::io::Result<()> {
    let consumed = for_each_complete_line_from(path, 0, |line| {
        if let Some(record) = record_from_line(line, session_id, subagent) {
            records.push(record);
        }
    })?;
    let cursor = SourceCursor::capture(path, consumed).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("transcript vanished during extraction: {}", path.display()),
        )
    })?;
    cursors.push(cursor);
    Ok(())
}

/// Fold a MAIN-transcript append into the session's previously published
/// shard, without re-reading the whole corpus. Sound only in the narrow
/// case the caller verified with cursors: the main file APPENDED (same
/// identity/prefix), every subagent transcript is byte-unchanged, and the
/// subagent set itself did not change. Claude records are line-local
/// ([`record_from_line`] holds no cross-line state), and full extraction
/// orders records [main lines..., agents by path...], so splicing the
/// suffix records at the end of the prior MAIN block reproduces the full
/// re-extraction byte-for-byte — the store's content-named shard files
/// keep deduping across passes.
///
/// Returns `Ok(None)` when the prior shard does not have the expected
/// main-then-agents partition (never produced by this extractor, but a
/// foreign store must fall back to the full parse, never mis-splice), or
/// when the post-fold revalidation shows the source moved under us.
pub(crate) fn fold_claude_main_append(
    session_id: &str,
    main_path: &Path,
    saved: &SourceCursor,
    prior: &SessionShard,
) -> std::io::Result<Option<(SessionShard, SourceCursor)>> {
    if !is_strict_jsonl(main_path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "not a .jsonl transcript (backup/sidecar artifacts are excluded): {}",
                main_path.display()
            ),
        ));
    }
    // The prior records must be one main block followed by one agents
    // block for the splice below to reproduce full-extraction order.
    let main_block_end = prior
        .records
        .iter()
        .rposition(|record| !record.subagent)
        .map(|index| index + 1)
        .unwrap_or(0);
    if prior.records[..main_block_end]
        .iter()
        .any(|record| record.subagent)
    {
        return Ok(None);
    }
    let mut suffix_records = Vec::new();
    let consumed =
        for_each_complete_line_from(main_path, saved.last_complete_line_offset, |line| {
            if let Some(record) = record_from_line(line, session_id, false) {
                suffix_records.push(record);
            }
        })?;
    let Some(cursor) = SourceCursor::capture(main_path, consumed) else {
        return Ok(None);
    };
    // TOCTOU guard: the caller validated the SAVED cursor's windows, then
    // we read the suffix — a rewrite landing in between would splice new
    // bytes onto stale prior records, and the freshly captured cursor
    // above (hashed from the rewritten file) would legitimize the corrupt
    // shard permanently. Re-running the saved cursor's own check AFTER
    // the read costs two ≤4 KiB window reads and closes the laundering:
    // anything but a still-plain append discards the fold. (A rewrite
    // racing the capture itself leaves a cursor that mismatches the file,
    // so the next sweep full-rebuilds — either way, no corrupt steady
    // state.)
    if !matches!(
        saved.check(),
        CursorCheck::Appended | CursorCheck::Unchanged
    ) {
        return Ok(None);
    }
    let mut records = Vec::with_capacity(prior.records.len().saturating_add(suffix_records.len()));
    records.extend_from_slice(&prior.records[..main_block_end]);
    records.append(&mut suffix_records);
    records.extend_from_slice(&prior.records[main_block_end..]);
    Ok(Some((
        SessionShard {
            records,
            marks: prior.marks.clone(),
        },
        cursor,
    )))
}

/// Parse one transcript line into a [`MessageRecord`], or `None` for
/// everything that is not indexable prose (S0b record taxonomy):
///
/// - non-message-lane `type`s: sidecar state rows (`mode`, `ai-title`,
///   `last-prompt`, `file-history-snapshot`, `queue-operation`,
///   `worktree-state`, …), `attachment` machine text, `system` records
///   (incl. `compact_boundary` — compaction is synthetic AND is not
///   supersession, so it yields neither record nor mark), and the extinct
///   1.x `summary` type (tolerated for foreign corpora);
/// - `isMeta: true` synthetic turns and `isCompactSummary` context
///   summaries (machine-generated, not user prose);
/// - records without `uuid` or `timestamp` — sidecar lane by definition;
/// - content with no prose `text` blocks: [`message_prose_text`]
///   structurally rejects tool_use/tool_result blocks, so the parent's
///   copy of a subagent's final report (a `tool_result`) is never
///   double-indexed alongside the agent file's own records (S0b Q5);
/// - harness-injected user-position envelopes
///   ([`is_injected_external_user_text`]: `<task-notification>` async
///   subagent completions, `<command-name>`/`<local-command-*>` slash
///   plumbing, …) — plan §10 keeps system injections out of the index.
fn record_from_line(line: &str, session_id: &str, subagent: bool) -> Option<MessageRecord> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let role = match value.get("type")?.as_str()? {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        _ => return None,
    };
    if value.get("isMeta").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    if value.get("isCompactSummary").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    // Message-lane records always carry both (S0b Q4); anything without
    // them is sidecar-shaped no matter what its `type` claims.
    let record_id = value.get("uuid")?.as_str()?.to_string();
    let ts_raw = value.get("timestamp")?.as_str()?;
    let ts_ms = chrono::DateTime::parse_from_rfc3339(ts_raw)
        .ok()?
        .timestamp_millis();
    let text = message_prose_text(value.get("message")?.get("content")?)?;
    if text.trim().is_empty() {
        return None;
    }
    if role == Role::User && is_injected_external_user_text(&text) {
        return None;
    }
    let (text, truncated) = cap_text(text);
    Some(MessageRecord {
        source: Source::ClaudeCode,
        session_id: session_id.to_string(),
        role,
        ts_ms,
        text,
        locator: Locator::ExternalRecordId { record_id },
        seq: None,
        user_turn: None,
        item_id: None,
        subagent,
        generation: 0,
        truncated,
    })
}

/// Strict `.jsonl` suffix: the corpus carries `*.jsonl.backup`,
/// `*.jsonl.bak-*`, `*.patch`, and atomic-write `*.tmp.*` leftovers next
/// to real transcripts (S0b Q6) — none of them are transcripts.
fn is_strict_jsonl(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
}

/// Subagent transcripts are exactly `agent-<agentId>.jsonl` (S0b Q1). The
/// name gate also keeps `agent-*.meta.json` sidecars and
/// `workflows/**/journal.jsonl` (non-transcript-shaped records) out even
/// when the caller's enumeration was sloppy.
fn is_subagent_transcript(path: &Path) -> bool {
    is_strict_jsonl(path)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("agent-"))
}
