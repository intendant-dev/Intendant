//! Codex session-history parsing for the controller: locating rollout
//! files under `$CODEX_HOME` and reconstructing per-user-turn revision
//! state from recorded events.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

// Consolidated (message-search F3 phase 2): the rollout-file shapes this
// module used to duplicate live in `external_agent`; the local copies had
// already drifted (whole-file reads vs streaming, a stale injection list).
// `codex_message_content_text` died outright — its one caller now goes
// through the shared `codex_payload_text` shape.
pub(crate) use crate::external_agent::codex::rollout::codex_session_file_id;

pub(crate) fn collect_jsonl_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, out);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|name| name.ends_with(".jsonl"))
            .unwrap_or(false)
        {
            out.push(path);
        }
    }
}

pub(crate) fn find_codex_session_file_for_main(home: &Path, session_id: &str) -> Option<PathBuf> {
    let codex = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".codex"));
    find_codex_session_file_in(&codex, home, session_id)
}

/// Locate the rollout whose `session_meta.payload.id` is `session_id`
/// under `codex_root`, consulting the wrapper index's stored rollout path
/// before paying for the recursive scan (the scan opens EVERY rollout
/// under `sessions/` + `archived_sessions/` to match the id). The stored
/// path is trusted only after re-verifying the session id — rollouts
/// migrate `sessions/` → `archived_sessions/` — and a successful rescan
/// re-records the fresh location. `codex_root` is resolved by the caller
/// (the `CODEX_HOME` env edge above); `home` scopes the wrapper index.
pub(crate) fn find_codex_session_file_in(
    codex_root: &Path,
    home: &Path,
    session_id: &str,
) -> Option<PathBuf> {
    if let Some(stored) =
        crate::external_wrapper_index::resolved_rollout_path(home, "codex", session_id, |path| {
            codex_session_file_id(path).as_deref() == Some(session_id)
        })
    {
        return Some(stored);
    }
    let mut files = Vec::new();
    collect_jsonl_files(&codex_root.join("sessions"), &mut files);
    collect_jsonl_files(&codex_root.join("archived_sessions"), &mut files);
    // Codex embeds the session id in rollout filenames — try the cheap
    // name match before opening every file (ported from the catalog's
    // finder during consolidation; the id check stays authoritative).
    let found = files
        .iter()
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(session_id))
                && codex_session_file_id(path).as_deref() == Some(session_id)
        })
        .cloned()
        .or_else(|| {
            files
                .into_iter()
                .find(|path| codex_session_file_id(path).as_deref() == Some(session_id))
        })?;
    let _ = crate::external_wrapper_index::record_rollout_path(home, "codex", session_id, &found);
    Some(found)
}

/// A genuine user message from a `response_item` payload: the shared
/// `message` shape, filtered to `role == "user"` and stripped of
/// harness-injected text no human typed.
pub(crate) fn codex_payload_user_text(payload: &serde_json::Value) -> Option<String> {
    let (role, text) = crate::external_agent::codex::rollout::codex_payload_text(payload)?;
    if role != "user" || is_codex_injected_user_text_for_main(&text) {
        return None;
    }
    Some(text)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UserTurnRevisionState {
    active_count: u32,
    latest_revision_by_turn: HashMap<u32, u32>,
    active_revision_by_turn: HashMap<u32, u32>,
}

impl UserTurnRevisionState {
    pub(crate) fn active_count(&self) -> u32 {
        self.active_count
    }

    pub(crate) fn active_revision(&self, user_turn_index: u32) -> Option<u32> {
        self.active_revision_by_turn.get(&user_turn_index).copied()
    }

    pub(crate) fn seed_active_turns_to(&mut self, active_count: u32) {
        while self.active_count < active_count {
            self.record_next_turn();
        }
    }

    pub(crate) fn record_next_turn(&mut self) -> (u32, u32) {
        let user_turn_index = self.active_count.saturating_add(1);
        let revision = self.record_active_turn(user_turn_index);
        self.active_count = user_turn_index;
        (user_turn_index, revision)
    }

    pub(crate) fn record_active_turn(&mut self, user_turn_index: u32) -> u32 {
        let next_revision = self
            .latest_revision_by_turn
            .get(&user_turn_index)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        self.latest_revision_by_turn
            .insert(user_turn_index, next_revision);
        self.active_revision_by_turn
            .insert(user_turn_index, next_revision);
        self.active_count = self.active_count.max(user_turn_index);
        next_revision
    }

    pub(crate) fn rewind_last_turns(&mut self, turns_to_drop: u32) {
        if turns_to_drop == 0 || self.active_count == 0 {
            return;
        }
        let first_user_turn_index = self
            .active_count
            .saturating_sub(turns_to_drop)
            .saturating_add(1);
        self.rewind_from_turn(first_user_turn_index);
    }

    pub(crate) fn rewind_from_turn(&mut self, first_user_turn_index: u32) {
        if first_user_turn_index == 0 || first_user_turn_index > self.active_count {
            return;
        }
        for turn in first_user_turn_index..=self.active_count {
            self.active_revision_by_turn.remove(&turn);
        }
        self.active_count = first_user_turn_index.saturating_sub(1);
    }

    pub(crate) fn validate_expected_revision(
        &self,
        user_turn_index: u32,
        expected_revision: Option<u32>,
    ) -> Result<(), String> {
        let Some(expected_revision) = expected_revision else {
            return Err(format!(
                "Cannot edit user turn {}; missing active-message revision",
                user_turn_index
            ));
        };
        match self.active_revision(user_turn_index) {
            Some(active_revision) if active_revision == expected_revision => Ok(()),
            Some(active_revision) => Err(format!(
                "Cannot edit user turn {}; the displayed message revision {} is stale (active revision is {})",
                user_turn_index, expected_revision, active_revision
            )),
            None => Err(format!(
                "Cannot edit user turn {}; that message is no longer active context",
                user_turn_index
            )),
        }
    }
}

pub(crate) fn is_codex_injected_user_text_for_main(text: &str) -> bool {
    // Delegates to the canonical predicate at its post-F3 home (this was a
    // byte-for-byte copy that had already drifted once before).
    crate::external_agent::transcript_text::is_injected_external_user_text(text)
}

/// User-turn state for a resumed Codex thread. The transcript's prompt
/// ordinal is the turn authority (see `claude_history.rs` for the full
/// rationale), so this must count EXACTLY the rows the replay/hydration
/// lane (`session_catalog::transcripts::parse_codex_session_entries`)
/// assigns ordinals to — the same steer ledger the catalog builds for
/// this session is applied here.
pub(crate) fn codex_user_turn_state_from_history(
    home: &Path,
    session_id: &str,
) -> Option<UserTurnRevisionState> {
    let path = find_codex_session_file_for_main(home, session_id)?;
    let steers = crate::web_gateway::external_mid_turn_steer_ledger(home, "codex", session_id);
    codex_user_turn_state_from_history_file(&path, &steers)
}

/// Full-file scan ceiling for reconstructing Codex user-turn revision state
/// on resume (64 MiB). Rollouts larger than this return an empty/default state
/// instead of reading gigabytes into memory.
const CODEX_USER_TURN_STATE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Reconstruct per-turn revision state from one rollout file, mirroring
/// the replay lane's admission rule row for row (the parity oracle test
/// below pins the composition):
///
/// - Lane preference mirrors `codex_session_canonical_lanes`: ANY
///   `user_message` event proves the event lane (even one whose row the
///   parser then drops), and provider `response_item` user messages are
///   then ignored entirely — so each candidate lane gets its own steer
///   cursor, exactly like the parser's single cursor only ever seeing one
///   lane's user rows.
/// - A row is counted only when the replay renders AND numbers it
///   (`push_codex_transcript_message` → `push_external_transcript_entry`):
///   text present and non-empty, not harness-injected
///   (`is_injected_external_user_text`), and not a ledger-proven mid-turn
///   steer (those render turnless).
/// - `thread_rolled_back` rewinds recorded turns, so a replaced prompt
///   re-seeds with a bumped revision like the replay's replacement rows.
pub(crate) fn codex_user_turn_state_from_history_file(
    path: &Path,
    steers: &crate::web_gateway::ExternalSteerLedger,
) -> Option<UserTurnRevisionState> {
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > CODEX_USER_TURN_STATE_MAX_BYTES {
        return Some(UserTurnRevisionState::default());
    }
    let mut reader = BufReader::new(file.take(CODEX_USER_TURN_STATE_MAX_BYTES));
    let mut line = String::new();
    let mut saw_user_message_event = false;
    let mut event_state = UserTurnRevisionState::default();
    let mut fallback_state = UserTurnRevisionState::default();
    let mut event_steers = steers.cursor();
    let mut fallback_steers = steers.cursor();

    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let may_match = trimmed.contains("user_message")
            || trimmed.contains("thread_rolled_back")
            || (!saw_user_message_event
                && trimmed.contains("response_item")
                && trimmed.contains("\"user\""));
        if !may_match {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let row_ts_ms = obj
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(crate::web_gateway::timestamp_millis_from_str);
        match obj.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "event_msg" => {
                let Some(payload) = obj.get("payload") else {
                    continue;
                };
                match payload.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "user_message" => {
                        saw_user_message_event = true;
                        let Some(text) =
                            crate::external_agent::codex::rollout::codex_event_message_text(
                                payload,
                            )
                            .map(|(_, text)| text)
                        else {
                            continue;
                        };
                        if text.trim().is_empty() || is_codex_injected_user_text_for_main(&text) {
                            continue;
                        }
                        if event_steers.try_consume_mid_turn_steer(&text, row_ts_ms) {
                            continue;
                        }
                        event_state.record_next_turn();
                    }
                    "thread_rolled_back" => {
                        let turns = payload
                            .get("num_turns")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32;
                        event_state.rewind_last_turns(turns);
                        fallback_state.rewind_last_turns(turns);
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let Some(text) = obj.get("payload").and_then(codex_payload_user_text) else {
                    continue;
                };
                if text.trim().is_empty() {
                    continue;
                }
                if fallback_steers.try_consume_mid_turn_steer(&text, row_ts_ms) {
                    continue;
                }
                fallback_state.record_next_turn();
            }
            _ => {}
        }
    }

    Some(if saw_user_message_event {
        event_state
    } else {
        fallback_state
    })
}
