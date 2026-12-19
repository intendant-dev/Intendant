use crate::error::CallerError;
use crate::live_audio_types::QuarantinePayload;
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Base directory for all quarantine data under an explicit state root.
/// The ambient (`intendant_home()`) resolution lives in the public
/// wrappers — the live-audio edge; tests inject a tempdir through the
/// `_in` fns (`intendant_home()`'s cfg(test) scratch does not cross
/// crates, so ambient resolution IS the live `~/.intendant` in this
/// binary's tests).
fn quarantine_base_in(state_root: &Path) -> PathBuf {
    state_root.join("quarantine")
}

/// Directory for a specific live audio session's quarantined payloads.
fn quarantine_dir_in(state_root: &Path, live_audio_id: &str) -> Result<PathBuf, CallerError> {
    validate_quarantine_id("live_audio_id", live_audio_id)?;
    Ok(quarantine_base_in(state_root).join(live_audio_id))
}

fn validate_quarantine_id(name: &str, id: &str) -> Result<(), CallerError> {
    // Quarantine ids are single filesystem path components under quarantine_base().
    let valid = !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(CallerError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be a non-empty safe slug ([A-Za-z0-9._-]+)"),
        )))
    }
}

/// Store a quarantined payload to disk. Returns a reference (without the content).
///
/// The actual content is written to `~/.intendant/quarantine/<live_audio_id>/<payload_id>.json`.
/// Only the reference is returned; the content is never exposed to agents.
pub fn store_payload(
    live_audio_id: &str,
    content_type: &str,
    content: &str,
) -> Result<QuarantinePayload, CallerError> {
    store_payload_in(
        &crate::platform::intendant_home(),
        live_audio_id,
        content_type,
        content,
    )
}

/// Explicit-state-root variant of [`store_payload`] (the testable seam).
pub fn store_payload_in(
    state_root: &Path,
    live_audio_id: &str,
    content_type: &str,
    content: &str,
) -> Result<QuarantinePayload, CallerError> {
    let dir = quarantine_dir_in(state_root, live_audio_id)?;
    // Quarantined payloads are untrusted model output held for human
    // review — owner-only from creation (0700 dir / 0600 files on Unix).
    intendant_core::state_paths::create_private_dir_all(&dir)?;

    let payload_id = Uuid::new_v4().to_string();
    let timestamp = chrono::Utc::now().to_rfc3339();

    // Sanitize content_type for summary (no raw content leaks)
    let summary = match content_type {
        "tool_call_attempt" => {
            // Extract just the tool name if possible
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(content) {
                let name = parsed
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("unknown");
                format!("unexpected tool call: {}", name)
            } else {
                "unexpected tool call attempt".to_string()
            }
        }
        "string_overflow" => "string field exceeded max length".to_string(),
        "unexpected_text" => "unexpected text content from model".to_string(),
        other => format!("quarantined: {}", other),
    };

    // Write the full payload (with content) to disk
    let on_disk = serde_json::json!({
        "payload_id": payload_id,
        "timestamp": timestamp,
        "live_audio_id": live_audio_id,
        "content_type": content_type,
        "summary": summary,
        "content": content,
    });

    let file_path = dir.join(format!("{}.json", payload_id));
    intendant_core::state_paths::write_private_file(
        &file_path,
        serde_json::to_string_pretty(&on_disk)?,
    )?;

    // Return the reference WITHOUT content
    Ok(QuarantinePayload {
        payload_id,
        timestamp,
        live_audio_id: live_audio_id.to_string(),
        content_type: content_type.to_string(),
        summary,
    })
}

/// List all quarantined payload references for a live audio session.
/// Returns references only (no content).
#[allow(dead_code)]
pub fn list_payloads(live_audio_id: &str) -> Result<Vec<QuarantinePayload>, CallerError> {
    list_payloads_in(&crate::platform::intendant_home(), live_audio_id)
}

/// Explicit-state-root variant of [`list_payloads`] (the testable seam).
#[allow(dead_code)]
pub fn list_payloads_in(
    state_root: &Path,
    live_audio_id: &str,
) -> Result<Vec<QuarantinePayload>, CallerError> {
    let dir = quarantine_dir_in(state_root, live_audio_id)?;
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut payloads = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let data = std::fs::read_to_string(&path)?;
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&data) {
            payloads.push(QuarantinePayload {
                payload_id: parsed["payload_id"].as_str().unwrap_or("").to_string(),
                timestamp: parsed["timestamp"].as_str().unwrap_or("").to_string(),
                live_audio_id: parsed["live_audio_id"].as_str().unwrap_or("").to_string(),
                content_type: parsed["content_type"].as_str().unwrap_or("").to_string(),
                summary: parsed["summary"].as_str().unwrap_or("").to_string(),
            });
        }
    }

    Ok(payloads)
}

/// Read the actual content of a quarantined payload. For human review only.
///
/// This function intentionally returns the raw content string. It must NEVER
/// be called from code that feeds the result back to an agent.
#[allow(dead_code)]
pub fn read_payload(live_audio_id: &str, payload_id: &str) -> Result<String, CallerError> {
    read_payload_in(
        &crate::platform::intendant_home(),
        live_audio_id,
        payload_id,
    )
}

/// Explicit-state-root variant of [`read_payload`] (the testable seam).
#[allow(dead_code)]
pub fn read_payload_in(
    state_root: &Path,
    live_audio_id: &str,
    payload_id: &str,
) -> Result<String, CallerError> {
    validate_quarantine_id("payload_id", payload_id)?;
    let file_path =
        quarantine_dir_in(state_root, live_audio_id)?.join(format!("{}.json", payload_id));
    let data = std::fs::read_to_string(&file_path)?;
    let parsed: serde_json::Value = serde_json::from_str(&data)?;
    Ok(parsed["content"].as_str().unwrap_or("").to_string())
}

/// Remove all quarantine data for a live audio session.
#[allow(dead_code)]
pub fn cleanup_quarantine(live_audio_id: &str) -> Result<(), CallerError> {
    cleanup_quarantine_in(&crate::platform::intendant_home(), live_audio_id)
}

/// Explicit-state-root variant of [`cleanup_quarantine`] (the testable seam).
#[allow(dead_code)]
pub fn cleanup_quarantine_in(state_root: &Path, live_audio_id: &str) -> Result<(), CallerError> {
    let dir = quarantine_dir_in(state_root, live_audio_id)?;
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

/// Create a quarantine function bound to a specific live audio session ID.
/// This is the callback passed to `schema_validator::validate()`.
pub fn make_quarantine_fn(
    live_audio_id: String,
) -> impl FnMut(&str, &str, &str) -> QuarantinePayload {
    make_quarantine_fn_in(crate::platform::intendant_home(), live_audio_id)
}

/// Explicit-state-root variant of [`make_quarantine_fn`] (the testable seam).
pub fn make_quarantine_fn_in(
    state_root: PathBuf,
    live_audio_id: String,
) -> impl FnMut(&str, &str, &str) -> QuarantinePayload {
    let invalid_live_audio_id = validate_quarantine_id("live_audio_id", &live_audio_id)
        .err()
        .map(|e| e.to_string());
    move |_field: &str, content_type: &str, content: &str| {
        if let Some(err) = invalid_live_audio_id.as_deref() {
            return QuarantinePayload {
                payload_id: "error".to_string(),
                timestamp: String::new(),
                live_audio_id: live_audio_id.clone(),
                content_type: content_type.to_string(),
                summary: format!("quarantine write failed: {}", err),
            };
        }
        store_payload_in(&state_root, &live_audio_id, content_type, content).unwrap_or_else(|e| {
            // If quarantine write fails, return a placeholder reference
            QuarantinePayload {
                payload_id: "error".to_string(),
                timestamp: String::new(),
                live_audio_id: live_audio_id.clone(),
                content_type: content_type.to_string(),
                summary: format!("quarantine write failed: {}", e),
            }
        })
    }
}
