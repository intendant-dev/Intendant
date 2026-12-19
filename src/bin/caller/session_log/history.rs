//! Read-back of conversation history from a session log directory:
//! voice_log/user_transcript turns for presence context, keyword search
//! over voice entries, and raw recent-entry tails.

use super::*;

/// A reconstructed conversation turn from voice_log / user_transcript events.
#[derive(Debug, Clone)]
pub struct ConversationTurn {
    pub role: String, // "user" or "model"
    pub text: String,
    #[allow(dead_code)]
    pub seq: u64,
}

/// Reconstruct recent conversation turns from voice_log and user_transcript events
/// in session.jsonl. Returns the last `max_entries` turns ordered by seq.
pub fn recent_conversation(log_dir: &Path, max_entries: usize) -> Vec<ConversationTurn> {
    // Prefer transcript.jsonl (simpler, faster to parse) if available
    let transcript_path = log_dir.join("transcript.jsonl");
    if transcript_path.exists() {
        if let Ok(content) = fs::read_to_string(&transcript_path) {
            let mut turns: Vec<ConversationTurn> = Vec::new();
            for line in content.lines() {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                    let role = val["role"].as_str().unwrap_or("");
                    let text = val["text"].as_str().unwrap_or("").to_string();
                    if !text.is_empty() && (role == "user" || role == "model") {
                        turns.push(ConversationTurn {
                            role: role.to_string(),
                            text,
                            seq: 0,
                        });
                    }
                }
            }
            let start = turns.len().saturating_sub(max_entries);
            return turns[start..].to_vec();
        }
    }

    // Fall back to session.jsonl parsing
    let path = log_dir.join("session.jsonl");
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let mut turns: Vec<ConversationTurn> = Vec::new();
    for line in content.lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let event = val["event"].as_str().unwrap_or("");
        let text = val["message"].as_str().unwrap_or("").to_string();
        if text.is_empty() {
            continue;
        }
        let seq = val["data"]["seq"].as_u64().unwrap_or(0);

        match event {
            "user_transcript" => {
                turns.push(ConversationTurn {
                    role: "user".to_string(),
                    text,
                    seq,
                });
            }
            "voice_log" => {
                // Only include transcript entries (model speech), not tool calls
                let tool_ctx = val["data"]["tool_context"].as_str().unwrap_or("");
                if tool_ctx == "transcript" {
                    turns.push(ConversationTurn {
                        role: "model".to_string(),
                        text,
                        seq,
                    });
                }
            }
            _ => {}
        }
    }

    // Entries are already in chronological order from the JSONL file —
    // don't sort by seq since user_transcript and voice_log have independent
    // sequence counters that would interleave incorrectly.
    let start = turns.len().saturating_sub(max_entries);
    turns[start..].to_vec()
}

/// Search voice_log and user_transcript entries for keyword matches.
/// Returns formatted results (up to `max_results`).
pub fn search_voice_entries(
    log_dir: &Path,
    keywords: &[String],
    max_results: usize,
) -> Vec<String> {
    let path = log_dir.join("session.jsonl");
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let mut results = Vec::new();
    for line in content.lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let event = val["event"].as_str().unwrap_or("");
        if event != "voice_log" && event != "user_transcript" {
            continue;
        }
        let text = val["message"].as_str().unwrap_or("");
        if text.is_empty() {
            continue;
        }
        let lower = text.to_lowercase();
        if keywords.iter().any(|kw| lower.contains(&kw.to_lowercase())) {
            let role = if event == "user_transcript" {
                "User"
            } else {
                "Model"
            };
            results.push(format!("[{}] {}", role, text));
            if results.len() >= max_results {
                break;
            }
        }
    }
    results
}

/// Read the last `count` lines from the session.jsonl file in the given log directory.
/// Returns an empty vec if the file doesn't exist or can't be read.
pub fn recent_entries(log_dir: &std::path::Path, count: usize) -> Vec<String> {
    let path = log_dir.join("session.jsonl");
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let lines: Vec<&str> = content.lines().collect();
            let start = lines.len().saturating_sub(count);
            lines[start..].iter().map(|l| l.to_string()).collect()
        }
        Err(_) => Vec::new(),
    }
}
