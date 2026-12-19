//! Native-session fork engine: materialize a NEW session whose
//! conversation is the parent's prefix through a chosen `seq`. Copy-only —
//! the parent's log dir is read, never written; the child gets its own
//! uuid log dir with a truncated `conversation.jsonl`, a rewritten
//! `session_meta.json`, and a durable `session_relationship` line so the
//! lineage ledger sees the `anchor-fork` edge before the child ever runs.

use super::ForkAnchorSpec;
use std::io::Write;
use std::path::Path;

#[derive(Debug)]
pub(crate) struct NativeForkOutcome {
    pub(crate) child_session_id: String,
    pub(crate) kept_messages: usize,
}

/// Load-time window for the fork's conversation read. Budget math is not
/// exercised here — the child re-loads under its provider's real window
/// when it resumes.
const FORK_LOAD_CONTEXT_WINDOW: u64 = 1_000_000;

pub(crate) fn fork_native_session_at_seq(
    logs_root: &Path,
    parent_session_id: &str,
    parent_log_dir: &Path,
    anchor: &ForkAnchorSpec,
    child_name: Option<&str>,
) -> Result<NativeForkOutcome, String> {
    let cut_after_seq = anchor
        .seq
        .filter(|seq| *seq > 0)
        .ok_or_else(|| "a native fork anchor needs a non-zero `seq`".to_string())?;
    let conversation_path = parent_log_dir.join("conversation.jsonl");
    let mut conversation = crate::conversation::Conversation::load_from_file(
        &conversation_path,
        FORK_LOAD_CONTEXT_WINDOW,
    )
    .map_err(|err| format!("failed to load the parent conversation: {err}"))?;
    let keep = conversation
        .prefix_len_through_seq(cut_after_seq)
        .ok_or_else(|| {
            format!(
                "anchor seq {cut_after_seq} not found in the parent conversation \
             (history may have moved since the fork points were read)"
            )
        })?;
    conversation.truncate_to(keep);

    let child_session_id = uuid::Uuid::new_v4().to_string();
    let child_log_dir = logs_root.join(&child_session_id);
    std::fs::create_dir_all(&child_log_dir)
        .map_err(|err| format!("failed to create the child log dir: {err}"))?;
    conversation
        .save_to_file(&child_log_dir.join("conversation.jsonl"))
        .map_err(|err| format!("failed to write the child conversation: {err}"))?;

    // The child's meta starts as the parent's (project root, provider…)
    // with its own identity and fork provenance.
    let mut meta = std::fs::read_to_string(parent_log_dir.join("session_meta.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    meta["session_id"] = serde_json::Value::String(child_session_id.clone());
    meta["forked_from"] = serde_json::Value::String(parent_session_id.to_string());
    meta["fork_cut_after_seq"] = serde_json::Value::from(cut_after_seq);
    if let Some(name) = child_name.map(str::trim).filter(|name| !name.is_empty()) {
        meta["name"] = serde_json::Value::String(name.to_string());
    }
    crate::session_log::write_session_meta_atomic(&child_log_dir, &meta.to_string())
        .map_err(|err| format!("failed to write the child session meta: {err}"))?;

    // Durable lineage edge in the child's own spine, in the exact
    // `session_relationship` shape the lineage ledger folds (the test
    // below pins that via `read_lineage_ledger`).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let line = serde_json::json!({
        "ts": chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
        "ts_ms": now_ms,
        "event": "session_relationship",
        "message": format!("anchor-fork of {parent_session_id} (seq {cut_after_seq})"),
        "data": {
            "parent_session_id": parent_session_id,
            "child_session_id": child_session_id,
            "relationship": "anchor-fork",
            "ephemeral": false,
        },
    });
    let mut spine = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(child_log_dir.join("session.jsonl"))
        .map_err(|err| format!("failed to open the child session log: {err}"))?;
    writeln!(spine, "{line}").map_err(|err| format!("failed to write the lineage edge: {err}"))?;
    spine
        .sync_all()
        .map_err(|err| format!("failed to sync the child session log: {err}"))?;

    Ok(NativeForkOutcome {
        child_session_id,
        kept_messages: keep,
    })
}
