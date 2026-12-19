//! Claude Code Task-tool sub-thread resolution: map a synthetic
//! `task-<sanitized toolu id>` child session id (minted by
//! `external_agent::claude_code::task_tool_child_id` when the wrapper
//! observes an in-band Task/Agent spawn) back to the subagent transcript
//! Claude Code itself persisted, so the dashboard can replay the child
//! window after the live wrapper is gone.
//!
//! Claude Code stores each sub-thread at
//! `projects/<project>/<parent-uuid>/subagents/agent-<agentId>.jsonl`
//! with a sibling `agent-<agentId>.meta.json` whose `toolUseId` is the
//! spawning tool_use id — the same correlation key the synthetic id was
//! derived from. No store keys anything by the synthetic id itself, so
//! resolution is a bounded scan over the subagent meta sidecars: dirent
//! walks plus one tiny JSON read per meta — transcripts are never opened
//! here. Codex sub-threads need no counterpart: they get first-class
//! rollout files under their own thread ids, so the ordinary finder
//! already resolves them (their completed-terminal synthesis lives in
//! the ordinary codex parse — see `parse_codex_session_entries`).

use super::*;

/// Resolve the canonical composite id emitted for a persisted Kimi child
/// (`<session_id>:<agent_id>`) to that child's wire. Unlike Claude's
/// synthetic task ids, the native agent id and relationship already live in
/// `state.json`; no correlation heuristic is needed.
pub(crate) fn find_kimi_subagent_wire(home: &Path, session_id: &str) -> Option<PathBuf> {
    let (_, agent_id) = kimi_history::split_kimi_session_id(session_id)?;
    agent_id?;
    let location = kimi_history::find_kimi_session_from_home(home, session_id)?;
    Some(location.selected_agent(session_id)?.wire_path.clone())
}

/// Sidecar metas are a handful of short fields; anything bigger is not a
/// meta this resolver understands, and skipping it keeps the scan's read
/// volume bounded by construction.
const SUBAGENT_META_READ_LIMIT: u64 = 64 * 1024;

/// Shape gate: only ids the Task-child minting could have produced are
/// worth a store scan. `task_tool_child_id` emits `task-` plus a
/// non-empty run of ASCII alphanumerics with every other char mapped to
/// `-`, so anything else can 404 without touching the disk.
pub(crate) fn is_claude_task_child_id(session_id: &str) -> bool {
    session_id.strip_prefix("task-").is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// What a synthetic `task-*` id resolves to in the Claude Code store: the
/// subagent transcript itself, the spawning `toolUseId` the id was minted
/// from, and — when the same project alias carries it — the PARENT
/// thread's transcript, the only file Claude Code persists the child's
/// terminal status into (`<task-notification>` records; the subagent
/// transcript just ends at its final assistant message).
pub(crate) struct ClaudeTaskSubagentArtifacts {
    pub(crate) transcript: PathBuf,
    pub(crate) tool_use_id: String,
    /// The subagent's `agentId` — the `agent-<id>` file stem without its
    /// prefix. Every `<task-notification>` vintage carries it as
    /// `<task-id>` (the spawn `<tool-use-id>` is newer and, for a child
    /// interrupted and re-run, each later run notifies under a NEW
    /// tool_use id), so this is the stable terminal-evidence key.
    pub(crate) agent_id: String,
    pub(crate) parent_transcript: Option<PathBuf>,
}

/// Resolve a synthetic `task-*` id to its `agent-<agentId>.jsonl`
/// transcript (see [`find_claude_task_subagent_artifacts`]).
pub(crate) fn find_claude_task_subagent_transcript(
    home: &Path,
    session_id: &str,
) -> Option<PathBuf> {
    find_claude_task_subagent_artifacts(home, session_id).map(|artifacts| artifacts.transcript)
}

/// Resolve a synthetic `task-*` id to its subagent-store artifacts: scan
/// `projects/*/*/subagents/*.meta.json`, matching each sidecar's
/// `toolUseId` through the SAME minting function the wrapper used, and
/// return the first match whose sibling transcript exists. A relocated
/// store can carry the parent dir under several project aliases (S0b Q1);
/// the copies describe the same thread, so any match serves — but prefer
/// an alias that also carries the parent transcript (the terminal-status
/// source), falling back to the first transcript-only match so
/// resolution never regresses to a miss.
pub(crate) fn find_claude_task_subagent_artifacts(
    home: &Path,
    session_id: &str,
) -> Option<ClaudeTaskSubagentArtifacts> {
    if !is_claude_task_child_id(session_id) {
        return None;
    }
    let projects = home.join(".claude").join("projects");
    let mut transcript_only: Option<ClaudeTaskSubagentArtifacts> = None;
    for project in std::fs::read_dir(&projects).ok()?.flatten() {
        if !project.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(children) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for child in children.flatten() {
            if !child.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let subagents = child.path().join("subagents");
            let Ok(metas) = std::fs::read_dir(&subagents) else {
                continue;
            };
            for meta in metas.flatten() {
                let meta_path = meta.path();
                let Some(agent_stem) = meta_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".meta.json"))
                    .filter(|stem| stem.starts_with("agent-"))
                else {
                    continue;
                };
                if meta
                    .metadata()
                    .map(|m| m.len() > SUBAGENT_META_READ_LIMIT)
                    .unwrap_or(true)
                {
                    continue;
                }
                let Some(tool_use_id) = subagent_meta_task_tool_use_id(&meta_path, session_id)
                else {
                    continue;
                };
                let transcript = subagents.join(format!("{agent_stem}.jsonl"));
                if !transcript.is_file() {
                    continue;
                }
                // The parent transcript is the child dir's sibling
                // `<parent-uuid>.jsonl` in the same project alias.
                let parent_transcript = child
                    .path()
                    .parent()
                    .map(|dir| dir.join(format!("{}.jsonl", child.file_name().to_string_lossy())))
                    .filter(|path| path.is_file());
                let artifacts = ClaudeTaskSubagentArtifacts {
                    transcript,
                    tool_use_id,
                    agent_id: agent_stem
                        .strip_prefix("agent-")
                        .unwrap_or(agent_stem)
                        .to_string(),
                    parent_transcript,
                };
                if artifacts.parent_transcript.is_some() {
                    return Some(artifacts);
                }
                if transcript_only.is_none() {
                    transcript_only = Some(artifacts);
                }
            }
        }
    }
    transcript_only
}

/// One sidecar read: when this meta's `toolUseId` mints the requested id,
/// return that `toolUseId` (the parent-transcript correlation key).
fn subagent_meta_task_tool_use_id(meta_path: &Path, session_id: &str) -> Option<String> {
    let contents = std::fs::read_to_string(meta_path).ok()?;
    let meta = serde_json::from_str::<serde_json::Value>(&contents).ok()?;
    meta.get("toolUseId")
        .and_then(|value| value.as_str())
        .filter(|tool_use_id| {
            crate::external_agent::claude_code::task_tool_child_id(tool_use_id) == session_id
        })
        .map(str::to_string)
}

/// A store id safe to place in a path segment: the Claude Code ids this
/// probe joins with (backend session uuids, subagent `task_id`s) are
/// ASCII alphanumerics with `-`/`_`; anything else — separators, dots —
/// is refused rather than probed, since both ids arrive from the wire.
fn is_path_safe_store_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Durable spawn binding for one in-band task: the sidecar meta Claude
/// Code writes at spawn (`agent-<task_id>.meta.json`, under the PARENT
/// thread's own store dir) carries the spawning `toolUseId`. This is the
/// correlation that survives supervisor/process rotation — a fresh
/// reader can map a task terminal's stable `task_id` back to the child
/// window even though the in-memory registration died with the previous
/// process (`CcReader::task_spawn_resolver`). Direct probe, no store
/// walk: `projects/<alias>/<backend_session_id>/subagents/` for each
/// project alias (a relocated store can carry the parent under several
/// aliases — S0b Q1 — and any copy serves).
pub(crate) fn claude_task_spawn_binding(
    home: &Path,
    backend_session_id: &str,
    task_id: &str,
) -> Option<crate::external_agent::claude_code::CcTaskSpawnBinding> {
    if !is_path_safe_store_id(backend_session_id) || !is_path_safe_store_id(task_id) {
        return None;
    }
    let projects = home.join(".claude").join("projects");
    for project in std::fs::read_dir(&projects).ok()?.flatten() {
        let meta_path = project
            .path()
            .join(backend_session_id)
            .join("subagents")
            .join(format!("agent-{task_id}.meta.json"));
        if std::fs::metadata(&meta_path)
            .map(|m| !m.is_file() || m.len() > SUBAGENT_META_READ_LIMIT)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<serde_json::Value>(&contents) else {
            continue;
        };
        let Some(tool_use_id) = meta
            .get("toolUseId")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        return Some(crate::external_agent::claude_code::CcTaskSpawnBinding {
            tool_use_id: tool_use_id.to_string(),
            description: meta
                .get("description")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        });
    }
    None
}

// ---------------------------------------------------------------------
// Completed-terminal synthesis
//
// The live "Task complete" LogEntry for a Task child is bus-only (never
// persisted into any session log), and the subagent transcript carries
// no terminal marker — so after a tab reload or daemon restart a
// completed child rehydrated from this store read IDLE forever. Claude
// Code itself DOES persist the completion: the parent transcript records
// each `system:task_notification` as a `<task-notification>` XML block
// (a `queue-operation` record plus the injected `user` delivery, both
// carrying `<tool-use-id>` and `<status>`). Derive a synthetic terminal
// row from that evidence so every hydration/replay lane serves the same
// DONE the live window showed.
// ---------------------------------------------------------------------

/// `kind` marker of the synthesized completed-terminal row — shared by
/// this Claude Code lane and the Codex twin
/// (`codex_subagent_terminal_entry` in `transcripts.rs`). The dashboard
/// counts it as done-evidence during hydration and dedupes it against the
/// live "Task complete" log line (which carries a different timestamp and
/// event id, so signature dedupe never pairs them).
pub(crate) const SUBAGENT_TERMINAL_KIND: &str = "subagent_terminal";

// The block grammar (`<task-notification>` markers + tag extraction) is
// owned by the wire parser — `external_agent::claude_code` — and shared
// here so the live lane and this hydration lane can never drift apart.
use crate::external_agent::claude_code::{
    task_notification_tag_text as xml_tag_text, TASK_NOTIFICATION_CLOSE, TASK_NOTIFICATION_OPEN,
};

/// One `<task-notification>` block's terminal facts as persisted in the
/// parent transcript, stamped with the carrying record's timestamp.
struct ClaudeTaskNotification {
    status: String,
    summary: Option<String>,
    ts: Option<String>,
    ts_ms: Option<i64>,
}

/// The LAST `<task-notification>` for this child in the parent transcript
/// ("the same task-id may notify more than once" — a resumed child
/// re-notifies, so recency wins). A block counts when it carries EITHER
/// correlation key: the spawn `<tool-use-id>` needle, or the
/// `<task-id>{agent_id}</task-id>` needle — a child interrupted and
/// re-run notifies each later run under a NEW tool_use id (and an
/// earlier-segment spawn's toolu may not be in this file at all), while
/// the `<task-id>` = agentId is present in every notification vintage.
/// Prose mentions of the raw ids never match the full-tag needles. One
/// bounded pass: lines are only JSON-parsed when they contain a needle,
/// and only the two record shapes Claude Code writes the block into are
/// accepted — an assistant message QUOTING the block must not count as
/// evidence.
fn last_claude_task_notification(
    parent_transcript: &Path,
    tool_use_id: &str,
    agent_id: &str,
) -> Option<ClaudeTaskNotification> {
    use std::io::BufRead as _;
    let spawn_needle = format!("<tool-use-id>{tool_use_id}</tool-use-id>");
    let task_needle = format!("<task-id>{agent_id}</task-id>");
    let file = std::fs::File::open(parent_transcript).ok()?;
    let reader = std::io::BufReader::new(file);
    let mut last = None;
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        if !line.contains(&spawn_needle) && !line.contains(&task_needle) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let text = match record.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "queue-operation" => record
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            "user" => claude_user_record_text(&record),
            _ => None,
        };
        let Some(text) = text else {
            continue;
        };
        // Either needle locates the block; the spawn toolu is tried first
        // (the exact-vintage key), and a needle present in the text but
        // outside any `<task-notification>` block yields no facts, so the
        // fallback still lands on the tagged block when one exists.
        let Some((status, summary)) = task_notification_facts(&text, &spawn_needle)
            .or_else(|| task_notification_facts(&text, &task_needle))
        else {
            continue;
        };
        let ts = record
            .get("timestamp")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let ts_ms = ts
            .as_deref()
            .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.timestamp_millis());
        last = Some(ClaudeTaskNotification {
            status,
            summary,
            ts,
            ts_ms,
        });
    }
    last
}

/// A `user` record's textual content: the injected notification delivery
/// uses a plain string, but tolerate the block form too.
fn claude_user_record_text(record: &serde_json::Value) -> Option<String> {
    let content = record.get("message")?.get("content")?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let blocks = content.as_array()?;
    let mut text = String::new();
    for block in blocks {
        if block.get("type").and_then(|v| v.as_str()) == Some("text") {
            if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                text.push_str(t);
                text.push('\n');
            }
        }
    }
    (!text.is_empty()).then_some(text)
}

/// `<status>` / `<summary>` from the notification block that contains
/// `needle`, tolerating unrelated blocks on the same record.
fn task_notification_facts(text: &str, needle: &str) -> Option<(String, Option<String>)> {
    let needle_at = text.find(needle)?;
    let block_start = text[..needle_at].rfind(TASK_NOTIFICATION_OPEN)?;
    let block_end = text[needle_at..]
        .find(TASK_NOTIFICATION_CLOSE)
        .map(|offset| needle_at + offset)
        .unwrap_or(text.len());
    let block = &text[block_start..block_end];
    let status = xml_tag_text(block, "status")?;
    let summary = xml_tag_text(block, "summary");
    Some((status, summary))
}

/// One-line, bounded summary — the same shaping the live emit applies
/// (`claude_code::task_summary_snippet`), so hydrated rows read like the
/// live "Task complete" line byte-for-byte. Shared with the Codex
/// terminal synthesis (`codex_subagent_terminal_entry`), which bounds the
/// child's full `last_agent_message` the same way.
pub(crate) fn task_terminal_summary_snippet(text: &str) -> Option<String> {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > 240 {
        Some(format!(
            "{}…",
            trimmed.chars().take(240).collect::<String>()
        ))
    } else {
        Some(trimmed.to_string())
    }
}

/// The synthesized completed-terminal row for a Task child, or None when
/// the durable evidence doesn't support one:
///
/// - no parent transcript at the resolved alias (conservative miss);
/// - the last notification is not a completion — errored / stopped
///   children keep today's behavior (their live path already emits a
///   persisted `SessionEnded`); only completion is starved of durable
///   evidence;
/// - the subagent transcript has rows NEWER than the notification (a
///   resumed child) — completion evidence older than the transcript tail
///   is stale, and the resumed run's own terminal will re-derive.
pub(crate) fn claude_task_terminal_entry(
    artifacts: &ClaudeTaskSubagentArtifacts,
    entries: &[serde_json::Value],
) -> Option<serde_json::Value> {
    let parent = artifacts.parent_transcript.as_deref()?;
    let notification =
        last_claude_task_notification(parent, &artifacts.tool_use_id, &artifacts.agent_id)?;
    // The wire statuses the live path folds into "completed"
    // (claude_code::handle_task_notification).
    if !matches!(notification.status.as_str(), "completed" | "success") {
        return None;
    }
    if let (Some(terminal_ms), Some(last_ms)) = (notification.ts_ms, last_entry_ts_ms(entries)) {
        if terminal_ms < last_ms {
            return None;
        }
    }
    // Live grammar: `emit_external_subagent_state`'s completed arm with
    // the backend source as the label.
    let label = crate::external_agent::AgentBackend::ClaudeCode.to_string();
    let content = match notification
        .summary
        .as_deref()
        .and_then(task_terminal_summary_snippet)
    {
        Some(summary) => format!("Task complete: {label} subagent completed: {summary}"),
        None => format!("Task complete: {label} subagent completed"),
    };
    let mut entry = serde_json::json!({
        "level": "info",
        "source": label,
        "kind": SUBAGENT_TERMINAL_KIND,
        "content": content,
    });
    if let Some(ts) = notification.ts {
        entry["ts"] = serde_json::Value::String(ts);
    }
    if let Some(ts_ms) = notification.ts_ms {
        entry["ts_ms"] = serde_json::Value::from(ts_ms);
    }
    Some(entry)
}

fn last_entry_ts_ms(entries: &[serde_json::Value]) -> Option<i64> {
    entries
        .iter()
        .rev()
        .find_map(|entry| entry.get("ts_ms").and_then(|v| v.as_i64()))
}
