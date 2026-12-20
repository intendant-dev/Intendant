//! Codex anchor-fork staging: the rollout copy `thread/fork{path}` seeds
//! the child from, plus anchor→trim resolution. Copy-only over the parent
//! rollout; the staged file lives under Intendant's own state dir and is
//! swept after a retention window.

use super::ForkAnchorSpec;
use crate::codex_history::{codex_payload_user_text, is_codex_injected_user_text_for_main};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RolloutUserTurn {
    pub(crate) index: u32,
    pub(crate) line: usize,
    pub(crate) text: String,
}

pub(crate) fn rollout_user_turns(rollout_path: &Path) -> io::Result<Vec<RolloutUserTurn>> {
    let file = std::fs::File::open(rollout_path)?;
    let reader = io::BufReader::new(file);
    let mut saw_user_message_event = false;
    let mut event_turns = Vec::new();
    let mut fallback_turns = Vec::new();

    for (line_index, line) in reader.lines().enumerate() {
        let line = line?;
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        match entry.get("type").and_then(|value| value.as_str()) {
            Some("event_msg") => {
                let Some(payload) = entry.get("payload") else {
                    continue;
                };
                match payload.get("type").and_then(|value| value.as_str()) {
                    Some("user_message") => {
                        saw_user_message_event = true;
                        if let Some(text) = payload
                            .get("message")
                            .and_then(|value| value.as_str())
                            .filter(|text| !is_codex_injected_user_text_for_main(text))
                        {
                            push_rollout_user_turn(
                                &mut event_turns,
                                line_index.saturating_add(1),
                                text.to_string(),
                            );
                        }
                    }
                    Some("thread_rolled_back") => {
                        let turns_to_drop = payload
                            .get("num_turns")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0) as u32;
                        truncate_rollout_user_turns(&mut event_turns, turns_to_drop);
                        truncate_rollout_user_turns(&mut fallback_turns, turns_to_drop);
                    }
                    _ => {}
                }
            }
            Some("response_item") => {
                let Some(payload) = entry.get("payload") else {
                    continue;
                };
                if let Some(text) = codex_payload_user_text(payload) {
                    push_rollout_user_turn(&mut fallback_turns, line_index.saturating_add(1), text);
                }
            }
            _ => {}
        }
    }

    Ok(if saw_user_message_event {
        event_turns
    } else {
        fallback_turns
    })
}

fn push_rollout_user_turn(turns: &mut Vec<RolloutUserTurn>, line: usize, text: String) {
    turns.push(RolloutUserTurn {
        index: turns.len().saturating_add(1) as u32,
        line,
        text,
    });
}

fn truncate_rollout_user_turns(turns: &mut Vec<RolloutUserTurn>, turns_to_drop: u32) {
    if turns_to_drop == 0 || turns.is_empty() {
        return;
    }
    let keep = turns.len().saturating_sub(turns_to_drop as usize);
    turns.truncate(keep);
}

/// How the fresh forked child gets trimmed to the anchor before its first
/// turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodexForkCut {
    /// No trim — the anchor is the parent's current head.
    None,
    /// Vanilla-safe whole-turn rollback (`thread/rollback{numTurns}`).
    Turns(u32),
    /// Managed-binary exact cut
    /// (`thread/rollback{anchor:{itemId,position}}`).
    ItemAnchor { item_id: String, position: String },
}

/// Stagings older than this are swept on the next staging call — long
/// enough for any spawn to consume its file, short enough that failed
/// forks don't accumulate multi-MB copies.
const STAGING_SWEEP_AFTER_SECS: u64 = 7 * 24 * 60 * 60;

/// Initial tail window inspected when locating the last complete, parseable
/// JSONL line (covers ordinary rollouts in a single bounded read).
const STAGE_TAIL_SCAN_INITIAL_BYTES: u64 = 256 * 1024;
/// Maximum tail window buffered for JSON validation of trailing lines.
const STAGE_TAIL_SCAN_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Streaming copy buffer size (zero full-file RAM allocation).
const STAGE_COPY_BUF_BYTES: usize = 256 * 1024;

/// Copy `source_rollout` under `staging_root` for a fork seed: byte copy
/// with a torn tail (a live parent mid-append) trimmed back to the last
/// complete, parseable line. The parent file is never written.
pub(crate) fn stage_codex_rollout_copy(
    staging_root: &Path,
    source_rollout: &Path,
) -> io::Result<PathBuf> {
    std::fs::create_dir_all(staging_root)?;
    sweep_stale_stagings(staging_root);

    let mut source = std::fs::File::open(source_rollout)?;
    let file_len = source.metadata()?.len();
    let keep = complete_prefix_len_from_file(&mut source, file_len)?;
    if keep == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "rollout has no complete lines to stage",
        ));
    }
    source.seek(SeekFrom::Start(0))?;
    let staged = staging_root.join(format!("fork-{}.jsonl", uuid::Uuid::new_v4()));
    let mut dest = std::fs::File::create(&staged)?;
    let mut reader = BufReader::with_capacity(STAGE_COPY_BUF_BYTES, source.take(keep));
    let copy_res = io::copy(&mut reader, &mut dest);
    drop(dest);
    match copy_res {
        Ok(copied) if copied == keep => Ok(staged),
        Ok(_) => {
            let _ = std::fs::remove_file(&staged);
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source rollout shrank while staging",
            ))
        }
        Err(err) => {
            let _ = std::fs::remove_file(&staged);
            Err(err)
        }
    }
}

enum TailScanResult {
    /// Complete parseable prefix ends at this byte offset within the window.
    Found(usize),
    /// Window exhausted before finding a complete line start; `last_newline_end`
    /// records the furthest byte offset right after a `\n` not proven invalid.
    NeedMore { last_newline_end: Option<usize> },
    /// Reached byte 0 of the file with no complete parseable line.
    NoneFound,
}

/// Byte length of the prefix ending at the last complete AND parseable
/// line (trailing partial writes and a torn final line are dropped),
/// scanning from the end of `file` in bounded chunks.
fn complete_prefix_len_from_file(file: &mut std::fs::File, file_len: u64) -> io::Result<u64> {
    if file_len == 0 {
        return Ok(0);
    }
    let max_window = file_len.min(STAGE_TAIL_SCAN_MAX_BYTES);
    let mut window = file_len.min(STAGE_TAIL_SCAN_INITIAL_BYTES);
    let mut buf = Vec::new();
    loop {
        let seek_back = -(window as i64);
        let actual_offset = match file.seek(SeekFrom::End(seek_back)) {
            Ok(pos) => pos,
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
                file.seek(SeekFrom::Start(0))?
            }
            Err(err) => return Err(err),
        };
        buf.clear();
        file.by_ref().take(window).read_to_end(&mut buf)?;
        let starts_at_origin = actual_offset == 0;
        match complete_prefix_len_in_window(&buf, starts_at_origin) {
            TailScanResult::Found(rel_end) => {
                return Ok(actual_offset.saturating_add(rel_end as u64));
            }
            TailScanResult::NoneFound => return Ok(0),
            TailScanResult::NeedMore { last_newline_end } => {
                if window < max_window {
                    window = window.saturating_mul(2).min(max_window);
                    continue;
                }
                if let Some(rel_end) = last_newline_end.filter(|&end| end > 0) {
                    return Ok(actual_offset.saturating_add(rel_end as u64));
                }
                // Oversized trailing torn segment (> max_window without a newline):
                // scan backwards in fixed-size chunks for the last '\n'.
                return last_newline_end_before(file, actual_offset);
            }
        }
    }
}

fn complete_prefix_len_in_window(bytes: &[u8], starts_at_file_origin: bool) -> TailScanResult {
    let mut end = bytes.len();
    let mut last_newline_end: Option<usize> = None;
    loop {
        let Some(last_newline) = bytes[..end].iter().rposition(|b| *b == b'\n') else {
            return if starts_at_file_origin {
                TailScanResult::NoneFound
            } else {
                TailScanResult::NeedMore { last_newline_end }
            };
        };
        if last_newline + 1 != end {
            // Trailing bytes after the last newline are a torn line.
            end = last_newline + 1;
            if last_newline_end.is_none() {
                last_newline_end = Some(end);
            }
            continue;
        }
        if last_newline_end.is_none() {
            last_newline_end = Some(end);
        }
        let line_start = match bytes[..last_newline].iter().rposition(|b| *b == b'\n') {
            Some(prev) => prev + 1,
            None if starts_at_file_origin => 0,
            None => return TailScanResult::NeedMore { last_newline_end },
        };
        let line = &bytes[line_start..end - 1];
        if line.is_empty() || serde_json::from_slice::<serde_json::Value>(line).is_ok() {
            return TailScanResult::Found(end);
        }
        end = line_start;
        last_newline_end = Some(end);
        if end == 0 {
            return if starts_at_file_origin {
                TailScanResult::NoneFound
            } else {
                TailScanResult::NeedMore { last_newline_end }
            };
        }
    }
}

fn last_newline_end_before(file: &mut std::fs::File, mut cursor: u64) -> io::Result<u64> {
    let mut chunk = vec![0u8; STAGE_TAIL_SCAN_INITIAL_BYTES as usize];
    while cursor > 0 {
        let start = cursor.saturating_sub(STAGE_TAIL_SCAN_INITIAL_BYTES);
        let to_read = (cursor - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        let slice = &mut chunk[..to_read];
        file.read_exact(slice)?;
        if let Some(pos) = slice.iter().rposition(|&b| b == b'\n') {
            return Ok(start + pos as u64 + 1);
        }
        cursor = start;
    }
    Ok(0)
}

fn sweep_stale_stagings(staging_root: &Path) {
    let Ok(entries) = std::fs::read_dir(staging_root) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age.as_secs() > STAGING_SWEEP_AFTER_SECS);
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Resolve the wire anchor to the trim the forked child needs, validated
/// against the STAGED copy (the anchor must still exist there — a parent
/// that rewound since the catalog was read must refuse, not mis-cut).
pub(crate) fn codex_anchor_turn_cut(
    staged: &Path,
    anchor: &ForkAnchorSpec,
    _managed_binary: bool,
) -> Result<CodexForkCut, String> {
    let turns = rollout_user_turns(staged)
        .map_err(|err| format!("failed to scan the staged rollout: {err}"))?;
    let total = turns.len() as u32;

    match anchor.kind.as_str() {
        "head" => Ok(CodexForkCut::None),
        "turn-boundary" => {
            let keep = anchor
                .turn
                .ok_or_else(|| "a turn-boundary anchor needs a `turn`".to_string())?;
            if keep == 0 {
                return Err("a fork keeping zero turns has no value".to_string());
            }
            if keep > total {
                return Err(format!(
                    "turn {keep} not found in the staged rollout ({total} effective turns — \
                     history may have moved since the fork points were read)"
                ));
            }
            if keep == total {
                Ok(CodexForkCut::None)
            } else {
                Ok(CodexForkCut::Turns(total - keep))
            }
        }
        "item-anchor" => {
            Err("item-anchor forks are not supported; fork at a turn boundary instead".to_string())
        }
        other => Err(format!("unsupported codex fork anchor kind: {other}")),
    }
}
