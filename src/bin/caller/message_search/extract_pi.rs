//! Pi v3 session tree → message-search extraction.
//!
//! Pi keeps abandoned sibling branches in the same append-only file. All
//! billed user/assistant prose remains searchable, while a `RecordIds` mark
//! identifies rows outside the current last-leaf parent chain so the normal
//! `include_superseded` switch controls whether those branches appear.

use super::cursor::SourceCursor;
use super::record::{cap_text, Locator, MessageRecord, Role, Source, SupersessionMark};
use super::store::SessionShard;
use crate::web_gateway::session_catalog::pi_history::{
    parse_pi_session, pi_entry_timestamp, pi_message_text, PiSessionLocation,
};
use serde_json::Value;
use std::collections::HashSet;

pub(crate) fn extract_pi_session(
    location: PiSessionLocation,
) -> std::io::Result<(SessionShard, Vec<SourceCursor>)> {
    let session_id = location.session_id.clone();
    let history = parse_pi_session(location.clone());
    let cursor =
        SourceCursor::capture(&location.path, history.consumed_bytes).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "Pi session vanished during extraction: {}",
                    location.path.display()
                ),
            )
        })?;
    let active_ids = history
        .active_entries()
        .into_iter()
        .filter_map(|entry| entry.get("id").and_then(Value::as_str))
        .collect::<HashSet<_>>();
    let mut shard = SessionShard::default();
    let mut superseded = Vec::new();
    let mut latest_ts_ms = 0i64;

    for entry in &history.entries {
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(record_id) = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(message) = entry.get("message") else {
            continue;
        };
        let role = match message.get("role").and_then(Value::as_str) {
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            _ => continue,
        };
        let text = pi_message_text(message);
        if text.trim().is_empty() {
            continue;
        }
        let ts_ms = pi_entry_timestamp(entry)
            .as_deref()
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
            .map(|timestamp| timestamp.timestamp_millis())
            .unwrap_or(0);
        latest_ts_ms = latest_ts_ms.max(ts_ms);
        let (text, truncated) = cap_text(text);
        shard.records.push(MessageRecord {
            source: Source::Pi,
            session_id: session_id.clone(),
            role,
            ts_ms,
            text,
            locator: Locator::ExternalRecordId {
                record_id: record_id.to_string(),
            },
            seq: None,
            user_turn: None,
            item_id: Some(record_id.to_string()),
            subagent: false,
            generation: 0,
            truncated,
        });
        if !active_ids.contains(record_id) {
            superseded.push(record_id.to_string());
        }
    }
    if !superseded.is_empty() {
        superseded.sort();
        superseded.dedup();
        shard.marks.push(SupersessionMark::RecordIds {
            record_ids: superseded,
            at_ms: latest_ts_ms,
            reason: "pi_inactive_branch".to_string(),
        });
    }
    Ok((shard, vec![cursor]))
}
