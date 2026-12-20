//! External transcripts: cache slots + stable event ids, codex thread
//! projection, per-backend transcript entry parsing, activity replay, and
//! external context-snapshot replay assembly.

use super::*;

pub(crate) fn external_transcript_source(provider_source: &str, role: &str) -> String {
    let role = role.trim().to_lowercase();
    if role == "user" {
        "user".to_string()
    } else {
        provider_source.to_string()
    }
}

pub(crate) fn external_transcript_cache(
) -> &'static Mutex<HashMap<String, ExternalTranscriptCacheEntry>> {
    EXTERNAL_TRANSCRIPT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn external_transcript_path_key(path: &Path) -> String {
    let normalized = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalized.to_string_lossy().to_string()
}

pub(crate) fn external_transcript_cache_key(
    source: &str,
    session_id: &str,
    path: &Path,
) -> Option<ExternalTranscriptCacheKey> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(ExternalTranscriptCacheKey {
        source: source.to_string(),
        session_id: session_id.to_string(),
        path: external_transcript_path_key(path),
        len: metadata.len(),
        mtime_nanos: metadata_mtime_nanos(&metadata),
    })
}

pub(crate) fn external_transcript_cache_slot(key: &ExternalTranscriptCacheKey) -> String {
    format!("{}\0{}\0{}", key.source, key.session_id, key.path)
}

fn next_external_transcript_cache_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

/// Approximate resident heap size of a `serde_json::Value` tree (iterative so
/// deeply nested values cannot overflow the stack).
fn estimate_json_value_bytes(root: &serde_json::Value) -> usize {
    let mut total = 0usize;
    let mut stack = vec![root];
    while let Some(val) = stack.pop() {
        total = total.saturating_add(std::mem::size_of::<serde_json::Value>());
        match val {
            serde_json::Value::String(s) => {
                total = total.saturating_add(s.capacity());
            }
            serde_json::Value::Array(arr) => {
                total = total.saturating_add(
                    arr.capacity()
                        .saturating_sub(arr.len())
                        .saturating_mul(std::mem::size_of::<serde_json::Value>()),
                );
                stack.extend(arr.iter());
            }
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    total = total
                        .saturating_add(std::mem::size_of::<String>())
                        .saturating_add(k.capacity())
                        .saturating_add(32);
                    stack.push(v);
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
    }
    total
}

fn estimate_external_transcript_bytes(entries: &[serde_json::Value]) -> usize {
    entries.iter().fold(0usize, |acc, value| {
        acc.saturating_add(estimate_json_value_bytes(value))
    })
}

pub(crate) fn cached_external_transcript_entries(
    key: &ExternalTranscriptCacheKey,
) -> Option<std::sync::Arc<Vec<serde_json::Value>>> {
    let slot = external_transcript_cache_slot(key);
    let mut cache = external_transcript_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = cache.get_mut(&slot).filter(|entry| &entry.key == key)?;
    entry.last_used_seq = next_external_transcript_cache_seq();
    Some(std::sync::Arc::clone(&entry.entries))
}

/// Byte-admission gate: parses of sources beyond this size are served but
/// never cached. 32 unbounded slots otherwise pin several GB once a few
/// multi-hundred-MB rollouts cycle through (parsed `Value`s outweigh
/// their source bytes), and whales evict every warm small entry.
pub(crate) const EXTERNAL_TRANSCRIPT_CACHE_MAX_SOURCE_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn store_external_transcript_entries(
    key: ExternalTranscriptCacheKey,
    entries: &std::sync::Arc<Vec<serde_json::Value>>,
) {
    if key.len > EXTERNAL_TRANSCRIPT_CACHE_MAX_SOURCE_BYTES {
        return;
    }
    let estimated_bytes = estimate_external_transcript_bytes(entries).saturating_add(
        entries
            .capacity()
            .saturating_sub(entries.len())
            .saturating_mul(std::mem::size_of::<serde_json::Value>()),
    );
    if estimated_bytes > EXTERNAL_TRANSCRIPT_CACHE_MAX_TOTAL_BYTES {
        return;
    }
    // Admission re-check AFTER the parse: the key was stat'd before it,
    // and a live writer can grow the file past the cap (or past the
    // keyed snapshot) while we parse — caching that parse would pin an
    // oversized vec under a key no future lookup matches. Only cache
    // when the file still IS the keyed snapshot. (A metadata-preserving
    // replacement between parse and re-stat — same len AND mtime with
    // different bytes — is outside this cache's benign-writer model,
    // like every (len, mtime)-keyed cache in the catalog.)
    match std::fs::metadata(Path::new(&key.path)) {
        Ok(metadata)
            if metadata.len() == key.len && metadata_mtime_nanos(&metadata) == key.mtime_nanos => {}
        _ => return,
    }
    let slot = external_transcript_cache_slot(&key);
    let mut cache = external_transcript_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.remove(&slot);
    let mut total_bytes: usize = cache.values().map(|entry| entry.estimated_bytes).sum();
    while (cache.len() >= EXTERNAL_TRANSCRIPT_CACHE_LIMIT
        || total_bytes.saturating_add(estimated_bytes) > EXTERNAL_TRANSCRIPT_CACHE_MAX_TOTAL_BYTES)
        && !cache.is_empty()
    {
        let Some(victim_key) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_used_seq)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        if let Some(removed) = cache.remove(&victim_key) {
            total_bytes = total_bytes.saturating_sub(removed.estimated_bytes);
        }
    }
    cache.insert(
        slot,
        ExternalTranscriptCacheEntry {
            key,
            entries: std::sync::Arc::clone(entries),
            estimated_bytes,
            last_used_seq: next_external_transcript_cache_seq(),
        },
    );
}

pub(crate) fn stable_external_transcript_event_id(
    source: &str,
    session_id: &str,
    entry: &serde_json::Value,
    index: usize,
) -> String {
    if let Some(id) = entry
        .get("event_id")
        .or_else(|| entry.get("eventId"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return id.to_string();
    }
    let prefix = format!("external:{source}:{session_id}");
    if let Some(record_id) = entry
        .get("record_id")
        .or_else(|| entry.get("recordId"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return format!("{prefix}:record:{record_id}");
    }
    if let Some(item_id) = entry
        .get("item_id")
        .or_else(|| entry.get("itemId"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return format!("{prefix}:item:{item_id}");
    }
    if let Some(output_id) = entry
        .get("output_id")
        .or_else(|| entry.get("outputId"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return format!("{prefix}:output:{output_id}");
    }
    if entry.get("kind").and_then(|value| value.as_str()) == Some("rollback_marker") {
        let ts = entry
            .get("ts")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let removed = entry
            .get("removed_turn_ids")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|value| value.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        return format!(
            "{prefix}:rollback:{}",
            short_stable_hash(&[ts, &removed, &index.to_string()])
        );
    }
    let normalized = serde_json::to_string(entry).unwrap_or_default();
    format!(
        "{prefix}:entry:{}",
        short_stable_hash(&[&index.to_string(), &normalized])
    )
}

pub(crate) fn annotate_external_transcript_entries(
    source: &str,
    session_id: &str,
    entries: &mut [serde_json::Value],
) {
    for (index, entry) in entries.iter_mut().enumerate() {
        let ts = entry
            .get("ts")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        let event_id = stable_external_transcript_event_id(source, session_id, entry, index);
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        obj.entry("transcript_index".to_string())
            .or_insert_with(|| serde_json::Value::from(index as u64));
        if !ts.is_empty() {
            if let Some(ts_ms) = timestamp_millis_from_str(&ts) {
                obj.entry("ts_ms".to_string())
                    .or_insert_with(|| serde_json::Value::from(ts_ms));
            }
        }
        obj.entry("event_id".to_string())
            .or_insert_with(|| serde_json::Value::String(event_id));
        let delivery = delivery_class_for_replay_object(obj);
        obj.entry("delivery".to_string())
            .or_insert_with(|| serde_json::Value::String(delivery.to_string()));
    }
}

#[derive(Debug, Default)]
pub(crate) struct ReplayUserTurnRevisionState {
    active_count: u32,
    latest_revision_by_turn: HashMap<u32, u32>,
}

impl ReplayUserTurnRevisionState {
    pub(crate) fn record_next_turn(&mut self) -> (u32, u32) {
        let turn = self.active_count.saturating_add(1);
        let revision = self
            .latest_revision_by_turn
            .get(&turn)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        self.latest_revision_by_turn.insert(turn, revision);
        self.active_count = turn;
        (turn, revision)
    }

    pub(crate) fn rewind_from_turn(&mut self, first_user_turn_index: u32) {
        if first_user_turn_index == 0 || first_user_turn_index > self.active_count {
            return;
        }
        self.active_count = first_user_turn_index.saturating_sub(1);
    }

    pub(crate) fn current_turn(&self) -> Option<u32> {
        (self.active_count > 0).then_some(self.active_count)
    }
}

pub(crate) fn codex_synthetic_turn_id(user_turn_index: u32, user_turn_revision: u32) -> String {
    format!("turn-{user_turn_index}-r{user_turn_revision}")
}

pub(crate) fn codex_next_synthetic_item_id(
    synthetic_item_seq: &mut u64,
    turn_id: &str,
    item_type: &str,
) -> String {
    *synthetic_item_seq = synthetic_item_seq.saturating_add(1);
    format!("synthetic:{turn_id}:{item_type}:{}", *synthetic_item_seq)
}

pub(crate) fn codex_thread_item_value(
    item_id: &str,
    item_type: &str,
    turn_id: &str,
) -> serde_json::Value {
    serde_json::json!({
        "id": item_id,
        "type": item_type,
        "turn_id": turn_id,
        "status": "completed",
    })
}

pub(crate) fn codex_thread_turn_value(
    turn_id: &str,
    user_turn_index: Option<u32>,
    user_turn_revision: Option<u32>,
) -> serde_json::Value {
    serde_json::json!({
        "id": turn_id,
        "user_turn_index": user_turn_index,
        "user_turn_revision": user_turn_revision,
    })
}

pub(crate) fn codex_thread_history_change_value(
    changed_item: Option<serde_json::Value>,
    changed_turn: Option<serde_json::Value>,
    removed_turn_ids: Vec<String>,
) -> serde_json::Value {
    let changed_items = changed_item.into_iter().collect::<Vec<_>>();
    let changed_turns = changed_turn.into_iter().collect::<Vec<_>>();
    serde_json::json!({
        "changed_items": changed_items,
        "changed_turns": changed_turns,
        "removed_turn_ids": removed_turn_ids,
    })
}

pub(crate) fn apply_codex_thread_projection(
    entry: &mut serde_json::Value,
    item_id: &str,
    item_type: &str,
    turn_id: &str,
    user_turn_index: Option<u32>,
    user_turn_revision: Option<u32>,
) {
    let thread_item = codex_thread_item_value(item_id, item_type, turn_id);
    let changed_turn = codex_thread_turn_value(turn_id, user_turn_index, user_turn_revision);
    entry["item_id"] = serde_json::json!(item_id);
    entry["item_type"] = serde_json::json!(item_type);
    entry["turn_id"] = serde_json::json!(turn_id);
    entry["thread_item"] = thread_item.clone();
    entry["thread_history_change"] = codex_thread_history_change_value(
        Some(thread_item.clone()),
        Some(changed_turn.clone()),
        Vec::new(),
    );
    entry["changed_items"] = serde_json::json!([thread_item]);
    entry["changed_turns"] = serde_json::json!([changed_turn]);
    entry["removed_turn_ids"] = serde_json::json!([]);
}

pub(crate) fn codex_removed_turn_ids_for_user_turns(
    entries: &[serde_json::Value],
    user_turns: &[u32],
) -> Vec<String> {
    let wanted = user_turns.iter().copied().collect::<BTreeSet<_>>();
    let mut removed = BTreeSet::new();
    for entry in entries {
        let Some(turn_index) = entry
            .get("user_turn_index")
            .and_then(|value| value.as_u64())
            .and_then(|value| u32::try_from(value).ok())
        else {
            continue;
        };
        if !wanted.contains(&turn_index) {
            continue;
        }
        if let Some(turn_id) = entry
            .get("turn_id")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            removed.insert(turn_id.to_string());
        }
    }
    removed.into_iter().collect()
}

#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
pub(crate) fn push_codex_transcript_message(
    entries: &mut Vec<serde_json::Value>,
    user_turn_revisions: &mut ReplayUserTurnRevisionState,
    steer_cursor: &mut ExternalSteerCursor<'_>,
    pending_replacement_for_user_turn: &mut Option<u32>,
    synthetic_item_seq: &mut u64,
    item_id: Option<&str>,
    current_turn_id: Option<&str>,
    ts: &str,
    role: &str,
    text: String,
) {
    let normalized_role = match role.trim().to_lowercase().as_str() {
        "model" => "assistant".to_string(),
        other => other.to_string(),
    };
    if push_external_transcript_entry(entries, "codex", ts, role, text) {
    } else {
        return;
    }
    let mut user_turn_index = None;
    let mut user_turn_revision = None;
    if normalized_role == "user" {
        // Mid-turn steers are user rows the wrapper never counted: the
        // live lane logged them WITHOUT turn metadata (the `turn/steer`
        // accept path), so hydration must render them the same way and
        // must not burn a turn index — otherwise every later prompt
        // drifts out of alignment with the wrapper's round counter (and
        // the frontend's text-signature dedupe bridge with it).
        let rendered_content = entries
            .last()
            .and_then(|entry| entry.get("content"))
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        let is_mid_turn_steer = steer_cursor
            .try_consume_mid_turn_steer(&rendered_content, timestamp_millis_from_str(ts));
        if !is_mid_turn_steer {
            let (recorded_turn_index, recorded_turn_revision) =
                user_turn_revisions.record_next_turn();
            user_turn_index = Some(recorded_turn_index);
            user_turn_revision = Some(recorded_turn_revision);
            if let Some(entry) = entries.last_mut() {
                entry["user_turn_index"] = serde_json::json!(recorded_turn_index);
                entry["user_turn_revision"] = serde_json::json!(recorded_turn_revision);
                if let Some(turn) = pending_replacement_for_user_turn.take() {
                    entry["replacement_for_user_turn_index"] = serde_json::json!(turn);
                }
            }
        }
    }
    let item_type = if normalized_role == "user" {
        "user_message"
    } else {
        "agent_message"
    };
    let derived_turn_id = current_turn_id
        .map(str::to_string)
        .or_else(|| {
            user_turn_index
                .zip(user_turn_revision)
                .map(|(turn, revision)| codex_synthetic_turn_id(turn, revision))
        })
        .or_else(|| {
            user_turn_revisions
                .current_turn()
                .map(|turn| codex_synthetic_turn_id(turn, 1))
        })
        .unwrap_or_else(|| "turn-unknown".to_string());
    let derived_item_id = item_id.map(str::to_string).unwrap_or_else(|| {
        codex_next_synthetic_item_id(synthetic_item_seq, &derived_turn_id, item_type)
    });
    if let Some(entry) = entries.last_mut() {
        apply_codex_thread_projection(
            entry,
            &derived_item_id,
            item_type,
            &derived_turn_id,
            user_turn_index,
            user_turn_revision,
        );
    }
}

/// Full-file replay parse ceiling (64 MiB). Larger rollouts/transcripts
/// read a bounded tail preview instead of scanning multi-GB files on a
/// dashboard request.
pub(crate) const EXTERNAL_TRANSCRIPT_FULL_PARSE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Bounded tail window parsed when an external transcript exceeds
/// [`EXTERNAL_TRANSCRIPT_FULL_PARSE_MAX_BYTES`].
const EXTERNAL_TRANSCRIPT_OVERSIZED_TAIL_BYTES: u64 = 4 * 1024 * 1024;

/// Open a transcript file for streaming line reads bounded to
/// [`EXTERNAL_TRANSCRIPT_FULL_PARSE_MAX_BYTES`]. Files larger than the ceiling
/// seek to the last [`EXTERNAL_TRANSCRIPT_OVERSIZED_TAIL_BYTES`] and discard
/// the torn first line so callers get a bounded recent tail preview instead of
/// scanning multi-GB rollouts. Returns `(reader, truncated_to_tail)`.
fn open_bounded_transcript_reader(
    path: &Path,
) -> Option<(std::io::BufReader<std::io::Take<std::fs::File>>, bool)> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= EXTERNAL_TRANSCRIPT_FULL_PARSE_MAX_BYTES {
        let reader = std::io::BufReader::new(file.take(EXTERNAL_TRANSCRIPT_FULL_PARSE_MAX_BYTES));
        return Some((reader, false));
    }
    let tail_start = len.saturating_sub(EXTERNAL_TRANSCRIPT_OVERSIZED_TAIL_BYTES);
    file.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut reader = std::io::BufReader::new(file.take(EXTERNAL_TRANSCRIPT_OVERSIZED_TAIL_BYTES));
    if tail_start > 0 {
        let mut discard = Vec::new();
        let _ = reader.read_until(b'\n', &mut discard);
    }
    Some((reader, true))
}

pub(crate) fn parse_codex_session_entries(
    path: &Path,
    steers: &ExternalSteerLedger,
) -> Option<Vec<serde_json::Value>> {
    let (mut reader, _truncated_to_tail) = open_bounded_transcript_reader(path)?;
    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut user_turn_revisions = ReplayUserTurnRevisionState::default();
    let mut steer_cursor = steers.cursor();
    let mut pending_replacement_for_user_turn: Option<u32> = None;
    let mut rollout_session_id: Option<String> = None;
    let mut current_turn_id: Option<String> = None;
    let mut synthetic_item_seq = 0_u64;
    let mut command_calls: HashMap<String, serde_json::Value> = HashMap::new();
    // Subagent completed-terminal evidence (the Codex twin of the Claude
    // Code task-notification synthesis in `task_threads.rs`): whether the
    // FILE'S OWN session_meta (the first one — later metas describe the
    // fork source) marks this rollout a subagent thread, and the last
    // `task_complete` boundary seen — its row timestamp, its
    // `last_agent_message`, and the entry count at that point, so
    // anything rendered after it (a resumed child) suppresses the stale
    // completion. `turn_aborted` (an interrupt) retracts it outright.
    let mut session_meta_seen = false;
    let mut is_subagent_rollout = false;
    let mut subagent_completed: Option<(String, Option<String>, usize)> = None;
    // One combined probe pass (early-exits once both lanes are proven)
    // instead of two independent full-file scans before the main parse.
    let (canonical_user_message_events, canonical_assistant_response_items) =
        codex_session_canonical_lanes(path);
    // (count_before, count_after) entry-count boundaries for each rollout item id,
    // so an item-anchor rewind can supersede exactly the entries after the anchor.
    let mut item_entry_boundaries: std::collections::HashMap<String, (usize, usize)> =
        std::collections::HashMap::new();
    let mut raw = Vec::new();

    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let trimmed = line.trim();
        if trimmed.is_empty() || !codex_line_may_affect_replay(trimmed) {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if obj.get("type").and_then(|v| v.as_str()) == Some("session_meta") {
            if let Some(payload) = obj.get("payload") {
                if !session_meta_seen {
                    session_meta_seen = true;
                    is_subagent_rollout =
                        codex_thread_source_from_payload(payload).as_deref() == Some("subagent");
                }
                rollout_session_id = rollout_session_id.or_else(|| value_str(payload, "id"));
            }
        }
        if obj.get("type").and_then(|v| v.as_str()) == Some("event_msg") {
            if let Some(payload) = obj.get("payload") {
                let payload_type = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if payload_type == "task_started" {
                    current_turn_id = value_str(payload, "turn_id")
                        .or_else(|| value_str(payload, "turnId"))
                        .or(current_turn_id);
                    continue;
                }
                if payload_type == "task_complete" {
                    subagent_completed = Some((
                        value_str(&obj, "timestamp").unwrap_or_default(),
                        value_str(payload, "last_agent_message")
                            .or_else(|| value_str(payload, "lastAgentMessage")),
                        entries.len(),
                    ));
                    continue;
                }
                if payload_type == "turn_aborted" {
                    subagent_completed = None;
                    continue;
                }
                if payload_type == "thread_goal_updated" {
                    if let Some(session_id) =
                        codex_thread_goal_session_id(payload, rollout_session_id.as_deref())
                    {
                        entries.push(codex_session_goal_entry(
                            &value_str(&obj, "timestamp").unwrap_or_default(),
                            &session_id,
                            codex_session_goal_from_thread_payload(payload),
                        ));
                    }
                    continue;
                }
                if payload_type == "thread_goal_cleared" {
                    if let Some(session_id) =
                        codex_thread_goal_session_id(payload, rollout_session_id.as_deref())
                    {
                        entries.push(codex_session_goal_entry(
                            &value_str(&obj, "timestamp").unwrap_or_default(),
                            &session_id,
                            None,
                        ));
                    }
                    continue;
                }
                if payload_type == "thread_rolled_back" {
                    let turns = payload
                        .get("num_turns")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let anchor = codex_thread_rollback_anchor(payload);
                    let ts = value_str(&obj, "timestamp").unwrap_or_default();
                    let mut superseded_user_turns = Vec::new();
                    // `num_turns` is read from an untrusted on-disk rollout; bound the
                    // loop by the actual transcript size by breaking as soon as there
                    // is no further user turn to supersede, so a corrupt/huge count
                    // (e.g. u64::MAX) can't spin the request thread.
                    for _ in 0..turns {
                        match mark_latest_external_turn_superseded(&mut entries, &ts) {
                            Some(turn) => {
                                superseded_user_turns.push(turn);
                                user_turn_revisions.rewind_from_turn(turn);
                            }
                            None => break,
                        }
                    }
                    // Item-anchor rewinds (often num_turns == 0) discard the tail after
                    // the anchored item. If the anchor item was seen in this rollout,
                    // supersede every entry past its boundary so the transcript stops
                    // showing discarded entries as live.
                    if let Some((anchor_item_id, anchor_position)) = anchor.as_ref() {
                        if let Some(&(before, after)) =
                            item_entry_boundaries.get(anchor_item_id.as_str())
                        {
                            let start = if anchor_position == "before" {
                                before
                            } else {
                                after
                            };
                            for turn in
                                mark_external_entries_superseded_from(&mut entries, start, &ts)
                            {
                                user_turn_revisions.rewind_from_turn(turn);
                                superseded_user_turns.push(turn);
                            }
                        }
                    }
                    if let Some(replacement_turn) = superseded_user_turns.iter().copied().min() {
                        pending_replacement_for_user_turn = Some(replacement_turn);
                    }
                    if turns > 0 || anchor.is_some() {
                        let removed_turn_ids =
                            codex_removed_turn_ids_for_user_turns(&entries, &superseded_user_turns);
                        let thread_history_change =
                            codex_thread_history_change_value(None, None, removed_turn_ids.clone());
                        let content = match (turns, anchor.as_ref()) {
                            // Item-anchor rewinds carry num_turns==0 and do not mark
                            // any rendered entry superseded (entries are not item-id
                            // correlated), so the marker must not claim entries were
                            // retired — that would contradict the still-live transcript.
                            (0, Some((item_id, position))) => format!(
                                "Rewound to {position} item {item_id}."
                            ),
                            (1, Some((item_id, position))) => format!(
                                "Rewound 1 user turn and trimmed to {position} item {item_id}; overwritten entries are no longer active context."
                            ),
                            (_, Some((item_id, position))) => format!(
                                "Rewound {turns} user turns and trimmed to {position} item {item_id}; overwritten entries are no longer active context."
                            ),
                            (1, None) => {
                                "Rewound 1 user turn; overwritten entries are no longer active context."
                                    .to_string()
                            }
                            (_, None) => format!(
                                "Rewound {turns} user turns; overwritten entries are no longer active context."
                            ),
                        };
                        let mut marker = serde_json::json!({
                            "ts": ts,
                            "level": "warn",
                            "source": "system",
                            "content": content,
                            "kind": "rollback_marker",
                            "rollback_turns": turns,
                            "turns_removed": turns,
                            "removed_turn_ids": removed_turn_ids,
                            "thread_history_change": thread_history_change,
                            "changed_items": [],
                            "changed_turns": [],
                        });
                        if let Some((item_id, position)) = anchor {
                            marker["rollback_anchor_item_id"] = serde_json::json!(item_id);
                            marker["rollback_anchor_position"] = serde_json::json!(position);
                        }
                        entries.push(marker);
                    }
                    current_turn_id = None;
                    continue;
                }
            }
        }
        let ts = value_str(&obj, "timestamp").unwrap_or_default();
        let response_item_id = codex_response_item_id(&obj);
        let entries_before = entries.len();
        if let Some(payload) = obj.get("payload") {
            if let Some((call_id, command_projection)) = codex_function_call_projection(
                payload,
                response_item_id.as_deref(),
                current_turn_id.as_deref(),
            ) {
                command_calls.insert(call_id, command_projection);
            }
            if let Some((role, text)) = codex_event_message_text(payload) {
                if canonical_assistant_response_items && role == "assistant" {
                    continue;
                }
                push_codex_transcript_message(
                    &mut entries,
                    &mut user_turn_revisions,
                    &mut steer_cursor,
                    &mut pending_replacement_for_user_turn,
                    &mut synthetic_item_seq,
                    response_item_id.as_deref(),
                    current_turn_id.as_deref(),
                    &ts,
                    &role,
                    text,
                );
                if role == "user" {
                    current_turn_id = entries
                        .last()
                        .and_then(|entry| entry.get("turn_id"))
                        .and_then(|value| value.as_str())
                        .map(str::to_string);
                }
            }
            if let Some((role, text)) = codex_payload_text(payload) {
                if canonical_user_message_events && role == "user" {
                    if let Some(item_id) = response_item_id.as_deref() {
                        item_entry_boundaries
                            .insert(item_id.to_string(), (entries_before, entries.len()));
                    }
                    continue;
                }
                push_codex_transcript_message(
                    &mut entries,
                    &mut user_turn_revisions,
                    &mut steer_cursor,
                    &mut pending_replacement_for_user_turn,
                    &mut synthetic_item_seq,
                    response_item_id.as_deref(),
                    current_turn_id.as_deref(),
                    &ts,
                    &role,
                    text,
                );
                if role == "user" {
                    current_turn_id = entries
                        .last()
                        .and_then(|entry| entry.get("turn_id"))
                        .and_then(|value| value.as_str())
                        .map(str::to_string);
                }
            }
            // Reasoning response_items: surface the chain-of-thought as the
            // same first-class thinking row the live lane emits (level model
            // + kind reasoning, raw text via the same extractor the reader
            // uses) so window hydration dedupes against streamed rows.
            if payload.get("type").and_then(|v| v.as_str()) == Some("reasoning") {
                if let Some(text) = crate::external_agent::codex::extract_reasoning_text(payload)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty())
                {
                    let mut entry = serde_json::json!({
                        "ts": ts,
                        "level": "model",
                        "source": "codex",
                        "kind": "reasoning",
                        "content": text,
                    });
                    if let Some(session_id) = rollout_session_id.as_deref() {
                        entry["session_id"] = serde_json::json!(session_id);
                    }
                    entries.push(entry);
                    let reasoning_turn_id = current_turn_id
                        .clone()
                        .unwrap_or_else(|| "turn-unknown".to_string());
                    let reasoning_item_id = response_item_id.clone().unwrap_or_else(|| {
                        codex_next_synthetic_item_id(
                            &mut synthetic_item_seq,
                            &reasoning_turn_id,
                            "reasoning",
                        )
                    });
                    if let Some(entry) = entries.last_mut() {
                        apply_codex_thread_projection(
                            entry,
                            &reasoning_item_id,
                            "reasoning",
                            &reasoning_turn_id,
                            None,
                            None,
                        );
                    }
                }
            }
            if let Some((output_id, output)) = codex_function_call_output(payload) {
                let output_id_for_lookup = output_id.clone();
                let command_projection = output_id_for_lookup
                    .as_deref()
                    .and_then(|id| command_calls.get(id))
                    .cloned();
                let mut entry = serde_json::json!({
                    "ts": ts,
                    "event": "agent_output",
                    "level": "agent",
                    "source": "codex",
                    "kind": "agent_output",
                    "item_type": "command_execution",
                    "stdout": output,
                    "stderr": "",
                });
                if let Some(session_id) = rollout_session_id.as_deref() {
                    entry["session_id"] = serde_json::json!(session_id);
                }
                if let Some(output_id) = output_id.as_deref() {
                    entry["output_id"] = serde_json::json!(output_id);
                }
                let command_item_id = command_projection
                    .as_ref()
                    .and_then(|projection| projection.get("id"))
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
                    .or_else(|| response_item_id.clone())
                    .or_else(|| output_id.clone())
                    .unwrap_or_else(|| {
                        codex_next_synthetic_item_id(
                            &mut synthetic_item_seq,
                            current_turn_id.as_deref().unwrap_or("turn-unknown"),
                            "command_execution",
                        )
                    });
                let command_turn_id = command_projection
                    .as_ref()
                    .and_then(|projection| projection.get("turn_id"))
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
                    .or_else(|| current_turn_id.clone())
                    .unwrap_or_else(|| "turn-unknown".to_string());
                let thread_item = codex_thread_item_value(
                    &command_item_id,
                    "command_execution",
                    &command_turn_id,
                );
                let changed_turn = codex_thread_turn_value(&command_turn_id, None, None);
                let mut command_execution = command_projection.unwrap_or_else(|| {
                    serde_json::json!({
                        "id": command_item_id.clone(),
                        "call_id": output_id.clone(),
                        "type": "command_execution",
                    })
                });
                command_execution["id"] = serde_json::json!(command_item_id.clone());
                command_execution["status"] = serde_json::json!("completed");
                command_execution["output_id"] = serde_json::json!(output_id.clone());
                command_execution["completed_at_ms"] =
                    serde_json::json!(timestamp_millis_from_str(&ts));
                entry["item_id"] = serde_json::json!(command_item_id.clone());
                entry["command_item_id"] = serde_json::json!(command_item_id);
                entry["turn_id"] = serde_json::json!(command_turn_id);
                entry["thread_item"] = thread_item.clone();
                entry["thread_history_change"] = codex_thread_history_change_value(
                    Some(thread_item.clone()),
                    Some(changed_turn.clone()),
                    Vec::new(),
                );
                entry["changed_items"] = serde_json::json!([thread_item]);
                entry["changed_turns"] = serde_json::json!([changed_turn]);
                entry["removed_turn_ids"] = serde_json::json!([]);
                entry["command_execution"] = command_execution;
                entries.push(entry);
            }
        }
        // Record where this item sits in the entry stream so a later item-anchor
        // rewind targeting it can supersede entries before/after it precisely.
        if let Some(item_id) = response_item_id {
            item_entry_boundaries.insert(item_id, (entries_before, entries.len()));
        }
    }

    // A subagent rollout whose LAST turn-boundary event is `task_complete`
    // — nothing rendered after it, no later abort — is a completed child:
    // synthesize the terminal row the live drain emitted
    // (`emit_external_subagent_state`'s completed arm), so hydration and
    // replay read DONE the way the live window did. The live "Task
    // complete" LogEntry is bus-only, and unlike the Claude Code lane the
    // evidence here lives in the SAME file as the transcript, so the
    // ordinary (len, mtime) cache key already re-derives on change and
    // ordering doubles as the staleness guard: a resumed child's rows (or
    // its interrupt's `turn_aborted`) land after the stale completion and
    // suppress it. Top-level rollouts never synthesize — completion of a
    // turn is not completion of a session.
    if is_subagent_rollout {
        if let Some((ts, message, entries_len_at_boundary)) = subagent_completed {
            if entries_len_at_boundary == entries.len() {
                entries.push(codex_subagent_terminal_entry(&ts, message.as_deref()));
            }
        }
    }

    Some(entries)
}

/// The synthesized completed-terminal row for a Codex subagent thread —
/// the same grammar as the live emit (`emit_external_subagent_state`,
/// completed arm, backend label "Codex") and the same row contract as the
/// Claude Code synthesis (`claude_task_terminal_entry`): the dashboard
/// merge guard keys on the shared kind, and its restored-phase derivation
/// keys on the "Task complete:" prefix.
fn codex_subagent_terminal_entry(ts: &str, message: Option<&str>) -> serde_json::Value {
    let label = crate::external_agent::AgentBackend::Codex.to_string();
    let content = match message.and_then(task_terminal_summary_snippet) {
        Some(summary) => format!("Task complete: {label} subagent completed: {summary}"),
        None => format!("Task complete: {label} subagent completed"),
    };
    let mut entry = serde_json::json!({
        "level": "info",
        "source": label,
        "kind": SUBAGENT_TERMINAL_KIND,
        "content": content,
    });
    if !ts.is_empty() {
        entry["ts"] = serde_json::Value::String(ts.to_string());
        if let Some(ts_ms) = timestamp_millis_from_str(ts) {
            entry["ts_ms"] = serde_json::Value::from(ts_ms);
        }
    }
    entry
}

/// Whole-file facts the codex projection needs before line 1:
/// `(has canonical user_message events, has canonical assistant
/// response_items)`. One scan answers both — the two independent probe
/// passes each read the rollout to EOF whenever their answer was "no" —
/// and it stops as soon as both lanes are proven.
pub(crate) fn codex_session_canonical_lanes(path: &Path) -> (bool, bool) {
    let Some((mut reader, _)) = open_bounded_transcript_reader(path) else {
        return (false, false);
    };
    let mut has_user_message_events = false;
    let mut has_assistant_response_items = false;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Substring prefilters keep the JSON parse off unrelated lines,
        // exactly as the split probes did.
        let user_candidate = !has_user_message_events && trimmed.contains("\"user_message\"");
        let assistant_candidate =
            !has_assistant_response_items && trimmed.contains("\"assistant\"");
        if !user_candidate && !assistant_candidate {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if user_candidate
            && obj.get("type").and_then(|v| v.as_str()) == Some("event_msg")
            && obj
                .get("payload")
                .and_then(|payload| payload.get("type"))
                .and_then(|v| v.as_str())
                == Some("user_message")
        {
            has_user_message_events = true;
        }
        if assistant_candidate && obj.get("type").and_then(|v| v.as_str()) == Some("response_item")
        {
            if let Some(payload) = obj.get("payload") {
                if payload.get("type").and_then(|v| v.as_str()) == Some("message")
                    && payload.get("role").and_then(|v| v.as_str()) == Some("assistant")
                    && codex_payload_text(payload).is_some()
                {
                    has_assistant_response_items = true;
                }
            }
        }
        if has_user_message_events && has_assistant_response_items {
            break;
        }
    }
    (has_user_message_events, has_assistant_response_items)
}

/// Rebuild Activity entries from Claude Code's native `~/.claude` session
/// JSONL, STRUCTURALLY — mirroring the live event shapes (level / source /
/// kind / item_id) so hydration renders what the live feed rendered and the
/// transcript-sync dedupe (`sessionWindowTranscriptSignatures*`) collapses
/// the two instead of duplicating rows.
///
/// User prompt rows additionally carry `user_turn_index`/
/// `user_turn_revision` counted per transcript line, exactly like the
/// Codex parser (`push_codex_transcript_message`): the live
/// `UserMessageLog` row logs the prompt with the wrapper's turn metadata
/// and the DISPATCH-time timestamp, while this transcript records the
/// backend's own (later) timestamp for the same text — without matching
/// turn metadata the frontend has no signature bridging the two, and the
/// initial prompt rendered twice in the Activity log (observed live: a
/// 6s create→ready gap put the copies in different near-time buckets).
///
/// Counting is content-aware, not blind: user rows whose text the
/// wrapper's steer ledger proves entered mid-turn (`steers`) render
/// WITHOUT turn metadata — the live lane logged those with no index —
/// so post-steer prompts keep the wrapper's numbering. Synthetic
/// interrupt markers (`[Request interrupted by user…]`) are dropped
/// entirely, mirroring the live adapter's disposition
/// (`claude_code.rs::handle_user`): the live feed never rendered them,
/// and burning indexes on them shifted every later prompt.
///
/// The flat predecessor extracted every block's text with
/// `message_content_text` and stamped user-role envelopes as source
/// `"user"` — which put tool_result payloads (command output!) in the log
/// as USER speech, dropped tool-call rows entirely, and used a source
/// label ("claude") the live rows never carry ("Claude Code").
pub(crate) fn parse_claude_session_entries(
    path: &Path,
    steers: &ExternalSteerLedger,
) -> Option<Vec<serde_json::Value>> {
    let (mut reader, truncated_to_tail) = open_bounded_transcript_reader(path)?;
    let mut entries = Vec::new();
    // The live rows' source label (AgentBackend::Display) — dedupe
    // signatures include the source, so this must match byte-for-byte.
    let agent_source = crate::external_agent::AgentBackend::ClaudeCode.to_string();
    // Fresh-state counters agree with the live lane's
    // (`UserTurnRevisionState` starts every turn at revision 1), so the
    // initial prompt hydrates as turn 1 rev 1 — the values the live
    // `UserMessageLog` row carries.
    let mut user_turn_revisions = ReplayUserTurnRevisionState::default();
    let mut steer_cursor = steers.cursor();
    let mut raw = Vec::new();

    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(kind) = serde_json::from_str::<ExternalJsonLineKind<'_>>(trimmed) else {
            continue;
        };
        let typ = kind.kind.as_deref().unwrap_or("");
        if typ != "user" && typ != "assistant" {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        // Machine-generated records: `isMeta` synthetic turns and
        // `isCompactSummary` context summaries are not conversation prose.
        // The live feed never rendered them, and the message-search ground
        // truth (`message_search::extract_claude::record_from_line`) skips
        // both — rendering them here painted harness plumbing as User rows.
        if obj.get("isMeta").and_then(|v| v.as_bool()) == Some(true)
            || obj.get("isCompactSummary").and_then(|v| v.as_bool()) == Some(true)
        {
            continue;
        }
        let ts = value_str(&obj, "timestamp").unwrap_or_default();
        let ts_ms = chrono::DateTime::parse_from_rfc3339(&ts)
            .ok()
            .map(|dt| dt.timestamp_millis());
        let line_uuid = value_str(&obj, "uuid");
        let mut push = |mut entry: serde_json::Value| {
            entry["ts"] = serde_json::Value::String(ts.clone());
            if let Some(ms) = ts_ms {
                entry["ts_ms"] = serde_json::Value::from(ms);
            }
            if let Some(uuid) = line_uuid.as_deref() {
                entry["message_uuid"] = serde_json::Value::String(uuid.to_string());
            }
            entries.push(entry);
        };
        let content = obj.get("message").and_then(|m| m.get("content"));
        // The wrapper appends its supervision addendum to the first prompt;
        // the live UserMessageLog row shows the user's own text. Trim it so
        // hydrated rows read (and dedupe) like the live ones.
        let user_prose = |text: &str| -> String {
            text.split(crate::external_agent::claude_code::CLAUDE_CODE_BOOTSTRAP_ADDENDUM_MARKER)
                .next()
                .unwrap_or(text)
                .trim()
                .to_string()
        };

        // Plain-string content: only user prompts use this shape.
        if let Some(text) = content.and_then(|c| c.as_str()) {
            let text = user_prose(text);
            if typ == "user" && !text.is_empty() && !is_injected_external_user_text(&text) {
                let mut entry = serde_json::json!({
                    "level": "info",
                    "source": "User",
                    "content": text,
                });
                // Mid-turn steer texts render turnless — the live row
                // carried no metadata, and counting them drifts every
                // later prompt off the wrapper's numbering.
                if !steer_cursor.try_consume_mid_turn_steer(&text, ts_ms) {
                    let (user_turn_index, user_turn_revision) =
                        user_turn_revisions.record_next_turn();
                    entry["user_turn_index"] = serde_json::json!(user_turn_index);
                    entry["user_turn_revision"] = serde_json::json!(user_turn_revision);
                }
                push(entry);
            }
            continue;
        }
        let Some(blocks) = content.and_then(|c| c.as_array()) else {
            continue;
        };
        // One user turn per transcript line: a multi-block user message is
        // one live prompt, so its prose blocks share the line's turn — or
        // the line's steer-ness (`Some(None)` = classified as a mid-turn
        // steer, rendered without turn metadata).
        let mut line_user_turn: Option<Option<(u32, u32)>> = None;
        for block in blocks {
            match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "text" => {
                    let text = block
                        .get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .trim();
                    if text.is_empty() {
                        continue;
                    }
                    if typ == "assistant" {
                        // Live shape: ModelResponse summary (plain text
                        // passes through format_model_summary unchanged).
                        push(serde_json::json!({
                            "level": "model",
                            "source": agent_source,
                            "content": text,
                        }));
                    } else if !is_injected_external_user_text(text) {
                        let text = user_prose(text);
                        if !text.is_empty() {
                            // Live shape: UserMessageLog → LogEntry.
                            let line_turn = *line_user_turn.get_or_insert_with(|| {
                                if steer_cursor.try_consume_mid_turn_steer(&text, ts_ms) {
                                    None
                                } else {
                                    Some(user_turn_revisions.record_next_turn())
                                }
                            });
                            let mut entry = serde_json::json!({
                                "level": "info",
                                "source": "User",
                                "content": text,
                            });
                            if let Some((user_turn_index, user_turn_revision)) = line_turn {
                                entry["user_turn_index"] = serde_json::json!(user_turn_index);
                                entry["user_turn_revision"] = serde_json::json!(user_turn_revision);
                            }
                            push(entry);
                        }
                    }
                }
                "thinking" if typ == "assistant" => {
                    let text = block
                        .get("thinking")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .trim();
                    if !text.is_empty() {
                        // Live shape: reasoning-only ModelResponse, which
                        // the dashboard renders as a first-class thinking
                        // row (level model + kind reasoning, raw text) —
                        // must match the live grammar exactly so the
                        // session-window dedupe signatures collapse this
                        // row with the streamed copy.
                        push(serde_json::json!({
                            "level": "model",
                            "source": agent_source,
                            "kind": "reasoning",
                            "content": text,
                        }));
                    }
                }
                "tool_use" if typ == "assistant" => {
                    let name = block.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    let input = block
                        .get("input")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    let preview = crate::external_agent::claude_code::tool_input_preview(&input);
                    let Some(content) =
                        crate::external_output::external_tool_preview_text(name, &preview)
                    else {
                        continue;
                    };
                    let mut entry = serde_json::json!({
                        "level": "agent",
                        "source": agent_source,
                        // Command announcement, never command output — the
                        // frontend's level-'agent' fallback groups untagged
                        // rows into output groups.
                        "kind": "tool_call",
                        "content": content,
                    });
                    if let Some(id) = block.get("id").and_then(|i| i.as_str()) {
                        entry["item_id"] = serde_json::Value::String(id.to_string());
                    }
                    push(entry);
                }
                "tool_result" => {
                    let text = block
                        .get("content")
                        .and_then(message_content_text)
                        .unwrap_or_default();
                    let text = text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    let is_error = block
                        .get("is_error")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    // Live shape: AgentOutput (kind agent_output), grouped
                    // under its tool call via item_id — NEVER user speech.
                    let mut entry = serde_json::json!({
                        "level": if is_error { "warn" } else { "agent" },
                        "source": agent_source,
                        "kind": "agent_output",
                        "content": text,
                    });
                    if let Some(id) = block.get("tool_use_id").and_then(|i| i.as_str()) {
                        entry["item_id"] = serde_json::Value::String(id.to_string());
                    }
                    push(entry);
                }
                _ => {}
            }
        }
    }

    if !truncated_to_tail {
        annotate_claude_entries_off_active_chain(path, &mut entries);
    }
    Some(entries)
}

/// Flag entries whose transcript line is not on the active uuid chain
/// (abandoned sibling branches from edits/forks). Chain truth comes from
/// the same `shared_claude_tree_scan` the fork-point catalog uses, so the
/// detail view and the catalog can never disagree about which rows are
/// live history.
fn annotate_claude_entries_off_active_chain(path: &Path, entries: &mut [serde_json::Value]) {
    let Ok(tree) = crate::session_fork::shared_claude_tree_scan(path) else {
        return;
    };
    let Some(leaf) = tree.active_leaf.as_deref() else {
        return;
    };
    let on_chain: std::collections::HashSet<&str> = tree
        .ancestor_chain(leaf)
        .iter()
        .map(|node| node.uuid.as_str())
        .collect();
    for entry in entries.iter_mut() {
        let off = match entry.get("message_uuid").and_then(|v| v.as_str()) {
            Some(uuid) => !on_chain.contains(uuid),
            None => false,
        };
        if off {
            entry["off_active_chain"] = serde_json::Value::Bool(true);
        }
    }
}

pub(crate) fn parse_gemini_session_entries(
    path: &Path,
    session_id: &str,
) -> Option<Vec<serde_json::Value>> {
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > EXTERNAL_TRANSCRIPT_FULL_PARSE_MAX_BYTES {
        return None;
    }
    let mut contents = String::new();
    file.take(EXTERNAL_TRANSCRIPT_FULL_PARSE_MAX_BYTES)
        .read_to_string(&mut contents)
        .ok()?;
    let obj = serde_json::from_str::<serde_json::Value>(&contents).ok()?;
    if value_str(&obj, "sessionId").as_deref() != Some(session_id) {
        return None;
    }

    let mut entries = Vec::new();
    if let Some(messages) = obj.get("messages").and_then(|v| v.as_array()) {
        for msg in messages {
            let role = msg
                .get("role")
                .or_else(|| msg.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("message");
            let text = msg
                .get("text")
                .or_else(|| msg.get("message"))
                .or_else(|| msg.get("content"))
                .and_then(message_content_text)
                .unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            entries.push(serde_json::json!({
                "ts": value_str(msg, "timestamp").unwrap_or_default(),
                "level": if role == "assistant" || role == "model" { "model" } else { "info" },
                "source": external_transcript_source("gemini", role),
                "content": text,
            }));
        }
    }

    Some(entries)
}

/// Project Pi's persisted v3 session tree into the same Activity grammar as
/// the live RPC adapter. Only the active parent chain is rendered; sibling
/// branches remain in Pi's append-only file and can become active again, but
/// showing them as simultaneous conversation would be false history.
pub(crate) fn parse_pi_session_entries(
    path: &Path,
    session_id: &str,
    steers: &ExternalSteerLedger,
) -> Option<Vec<serde_json::Value>> {
    let history = pi_history::parse_pi_session_file(path)?;
    if history
        .location
        .as_ref()
        .map(|location| location.session_id.as_str())
        != Some(session_id)
    {
        return None;
    }
    let agent_source = crate::external_agent::AgentBackend::Pi.to_string();
    let mut entries = Vec::new();
    let mut user_turns = ReplayUserTurnRevisionState::default();
    let mut steer_cursor = steers.cursor();

    for raw in history.active_entries() {
        let ts = pi_history::pi_entry_timestamp(raw).unwrap_or_default();
        let ts_ms = timestamp_millis_from_str(&ts);
        let entry_id = value_str(raw, "id");
        let mut push = |mut entry: serde_json::Value| {
            entry["ts"] = serde_json::Value::String(ts.clone());
            if let Some(ts_ms) = ts_ms {
                entry["ts_ms"] = serde_json::Value::from(ts_ms);
            }
            if let Some(entry_id) = entry_id.as_deref() {
                entry["message_uuid"] = serde_json::Value::String(entry_id.to_string());
            }
            entries.push(entry);
        };
        match raw.get("type").and_then(serde_json::Value::as_str) {
            Some("message") => {
                let Some(message) = raw.get("message") else {
                    continue;
                };
                match message.get("role").and_then(serde_json::Value::as_str) {
                    Some("user") => {
                        let text = pi_history::pi_message_text(message);
                        if text.trim().is_empty() || is_injected_external_user_text(&text) {
                            continue;
                        }
                        let mut entry = serde_json::json!({
                            "level": "info",
                            "source": "User",
                            "content": text,
                        });
                        if !steer_cursor.try_consume_mid_turn_steer(&text, ts_ms) {
                            let (turn, revision) = user_turns.record_next_turn();
                            entry["user_turn_index"] = serde_json::json!(turn);
                            entry["user_turn_revision"] = serde_json::json!(revision);
                        }
                        push(entry);
                    }
                    Some("assistant") => {
                        let Some(parts) =
                            message.get("content").and_then(serde_json::Value::as_array)
                        else {
                            continue;
                        };
                        for part in parts {
                            match part.get("type").and_then(serde_json::Value::as_str) {
                                Some("text") => {
                                    let text = part
                                        .get("text")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("")
                                        .trim();
                                    if !text.is_empty() {
                                        push(serde_json::json!({
                                            "level": "model",
                                            "source": agent_source,
                                            "content": text,
                                        }));
                                    }
                                }
                                Some("thinking") => {
                                    let text = part
                                        .get("thinking")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("")
                                        .trim();
                                    if !text.is_empty() {
                                        push(serde_json::json!({
                                            "level": "model",
                                            "source": agent_source,
                                            "kind": "reasoning",
                                            "content": text,
                                        }));
                                    }
                                }
                                Some("toolCall") => {
                                    let name = part
                                        .get("name")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("");
                                    let args = part
                                        .get("arguments")
                                        .cloned()
                                        .unwrap_or(serde_json::Value::Null);
                                    let preview =
                                        crate::external_agent::pi::tool_preview(name, &args);
                                    let Some(content) =
                                        crate::external_output::external_tool_preview_text(
                                            name, &preview,
                                        )
                                    else {
                                        continue;
                                    };
                                    let mut entry = serde_json::json!({
                                        "level": "agent",
                                        "source": agent_source,
                                        "kind": "tool_call",
                                        "content": content,
                                    });
                                    if let Some(id) =
                                        part.get("id").and_then(serde_json::Value::as_str)
                                    {
                                        entry["item_id"] =
                                            serde_json::Value::String(id.to_string());
                                    }
                                    push(entry);
                                }
                                _ => {}
                            }
                        }
                        if message
                            .get("stopReason")
                            .and_then(serde_json::Value::as_str)
                            == Some("error")
                        {
                            if let Some(error) = message
                                .get("errorMessage")
                                .and_then(serde_json::Value::as_str)
                                .map(str::trim)
                                .filter(|error| !error.is_empty())
                            {
                                push(serde_json::json!({
                                    "level": "warn",
                                    "source": agent_source,
                                    "kind": "backend_error",
                                    "content": error,
                                }));
                            }
                        }
                    }
                    Some("toolResult") => {
                        let text = crate::external_agent::pi::result_text(Some(message));
                        if text.trim().is_empty() {
                            continue;
                        }
                        let mut entry = serde_json::json!({
                            "level": if message.get("isError").and_then(serde_json::Value::as_bool)
                                == Some(true) { "warn" } else { "agent" },
                            "source": agent_source,
                            "kind": "agent_output",
                            "content": text,
                        });
                        if let Some(id) = message
                            .get("toolCallId")
                            .and_then(serde_json::Value::as_str)
                        {
                            entry["item_id"] = serde_json::Value::String(id.to_string());
                        }
                        push(entry);
                    }
                    _ => {}
                }
            }
            Some("compaction") | Some("branch_summary") => {
                let summary = raw
                    .get("summary")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|summary| !summary.is_empty());
                if let Some(summary) = summary {
                    push(serde_json::json!({
                        "level": "info",
                        "source": agent_source,
                        "kind": if raw.get("type").and_then(serde_json::Value::as_str)
                            == Some("compaction") { "compaction" } else { "branch_summary" },
                        "content": summary,
                    }));
                }
            }
            Some("custom_message")
                if raw.get("display").and_then(serde_json::Value::as_bool) == Some(true) =>
            {
                let text = raw
                    .get("content")
                    .and_then(message_content_text)
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    push(serde_json::json!({
                        "level": "info",
                        "source": agent_source,
                        "kind": "custom_message",
                        "content": text,
                    }));
                }
            }
            _ => {}
        }
    }
    Some(entries)
}

pub(crate) fn find_claude_session_file_for_transcript(
    home: &Path,
    session_id: &str,
) -> Option<PathBuf> {
    // Fast path: mains live at `projects/<project>/<session_id>.jsonl` —
    // one stat per project dir instead of a full recursive walk of the
    // store (>1,000 files on a busy box) per WS bootstrap / detail fetch.
    let projects = home.join(".claude").join("projects");
    let file_name = format!("{session_id}.jsonl");
    if let Ok(project_dirs) = std::fs::read_dir(&projects) {
        for project in project_dirs.flatten() {
            let candidate = project.path().join(&file_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // Fallback: the historical exhaustive walk (unusual nesting).
    let mut files = Vec::new();
    collect_files(&projects, ".jsonl", &mut files);
    files
        .into_iter()
        .find(|path| path.file_stem().and_then(|n| n.to_str()) == Some(session_id))
}

/// (home, session_id) → chat path for gemini lookups, so a repeat fetch
/// verifies ONE file instead of read+parsing every chat in the store
/// again. Keyed by the caller-supplied home: the same session id under
/// two homes (tests inject temp homes; leased stores differ) must
/// resolve independently.
fn gemini_transcript_path_cache() -> &'static Mutex<HashMap<(PathBuf, String), PathBuf>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, String), PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn gemini_chat_file_matches(path: &Path, session_id: &str) -> bool {
    if path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        != Some("chats")
    {
        return false;
    }
    let Ok(contents) = std::fs::read_to_string(path) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&contents)
        .ok()
        .and_then(|obj| value_str(&obj, "sessionId"))
        .as_deref()
        == Some(session_id)
}

pub(crate) fn find_gemini_session_file_for_transcript(
    home: &Path,
    session_id: &str,
) -> Option<PathBuf> {
    // Normalized once so symlinked/relative spellings of the same home
    // share one entry instead of duplicating the cache per alias.
    let home_key = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let cache_key = (home_key, session_id.to_string());
    if let Some(cached) = gemini_transcript_path_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&cache_key)
        .cloned()
    {
        // Re-verify the single remembered file (ids are stable but chats
        // can be deleted or rewritten); a miss falls through to the scan.
        if gemini_chat_file_matches(&cached, session_id) {
            return Some(cached);
        }
    }
    let mut files = Vec::new();
    collect_files(&home.join(".gemini").join("tmp"), ".json", &mut files);
    let found = files
        .into_iter()
        .find(|path| gemini_chat_file_matches(path, session_id))?;
    let mut cache = gemini_transcript_path_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 512 && !cache.contains_key(&cache_key) {
        cache.clear();
    }
    cache.insert(cache_key, found.clone());
    Some(found)
}

pub(crate) fn parse_external_session_entries_from_file(
    source: &str,
    session_id: &str,
    path: &Path,
    steers: &ExternalSteerLedger,
) -> Option<Vec<serde_json::Value>> {
    match source {
        "codex" => parse_codex_session_entries(path, steers),
        "claude-code" => parse_claude_session_entries(path, steers),
        "gemini" => parse_gemini_session_entries(path, session_id),
        "pi" => parse_pi_session_entries(path, session_id, steers),
        _ => None,
    }
}

/// Shared-snapshot form: read-only consumers take the cache's Arc
/// directly instead of deep-cloning the whole parsed transcript per hit.
///
/// The steer ledger is built only on a cache MISS: a cached parse of an
/// unchanged transcript is invariant under ledger growth, because a new
/// ledger entry's timestamp guard admits only rows written after its
/// request — rows the keyed snapshot cannot contain (and when the steer's
/// row does land, the transcript's len/mtime key changes and the parse
/// reruns with the fresh ledger).
pub(crate) fn external_session_entries_from_file_arc(
    home: &Path,
    source: &str,
    session_id: &str,
    path: &Path,
) -> Option<std::sync::Arc<Vec<serde_json::Value>>> {
    let key = external_transcript_cache_key(source, session_id, path)?;
    if let Some(entries) = cached_external_transcript_entries(&key) {
        return Some(entries);
    }

    let steers = match source {
        "codex" | "claude-code" | "pi" => external_mid_turn_steer_ledger(home, source, session_id),
        _ => ExternalSteerLedger::default(),
    };
    let mut entries = parse_external_session_entries_from_file(source, session_id, path, &steers)?;
    annotate_external_transcript_entries(source, session_id, &mut entries);
    let entries = std::sync::Arc::new(entries);
    store_external_transcript_entries(key, &entries);
    Some(entries)
}

pub(crate) fn external_session_entries_from_home_arc(
    home: &Path,
    source: &str,
    session_id: &str,
) -> Option<std::sync::Arc<Vec<serde_json::Value>>> {
    let source = crate::session_names::normalize_source(source);
    if source == kimi_history::KIMI_SOURCE {
        return kimi_session_entries_arc(home, session_id);
    }
    let path = match source.as_str() {
        "codex" => find_codex_session_file(home, session_id),
        // Task-tool sub-threads have no transcript keyed by their
        // synthetic `task-*` id; after the ordinary lookup misses, fall
        // back to the parent's persisted subagent artifacts through the
        // task-aware lane, which also appends the completed-terminal row
        // the subagent file itself never carries (Codex sub-threads need
        // no fallback — they get first-class rollouts under their own
        // thread ids, and their completed-terminal row is synthesized
        // inside the ordinary parse from the rollout's own
        // `task_complete` boundary).
        "claude-code" => match find_claude_session_file_for_transcript(home, session_id) {
            Some(path) => Some(path),
            None => {
                let artifacts = find_claude_task_subagent_artifacts(home, session_id)?;
                return claude_task_child_entries_arc(home, session_id, &artifacts);
            }
        },
        "gemini" => find_gemini_session_file_for_transcript(home, session_id),
        "pi" => pi_history::find_pi_session_from_home(home, session_id).map(|entry| entry.path),
        _ => None,
    }?;

    external_session_entries_from_file_arc(home, &source, session_id, &path)
}

fn kimi_session_entries_arc(
    home: &Path,
    requested_id: &str,
) -> Option<std::sync::Arc<Vec<serde_json::Value>>> {
    let location = kimi_history::find_kimi_session_from_home(home, requested_id)?;
    let selected = location.selected_agent(requested_id)?;
    // Kimi's relationship metadata lives in state.json while the actual
    // transcript lives in the selected wire. Include both in the cache
    // namespace so either append/state rewrite invalidates hydration.
    let dependency =
        files_dependency_fingerprint([location.state_path.as_path(), selected.wire_path.as_path()]);
    let cache_source = format!("kimi:{dependency}");
    let key = external_transcript_cache_key(&cache_source, requested_id, &selected.wire_path)?;
    if let Some(entries) = cached_external_transcript_entries(&key) {
        return Some(entries);
    }
    let parsed = kimi_history::parse_kimi_session(location);
    let mut entries = parsed.selected_agent(requested_id)?.entries.clone();
    annotate_external_transcript_entries(kimi_history::KIMI_SOURCE, requested_id, &mut entries);
    let entries = std::sync::Arc::new(entries);
    store_external_transcript_entries(key, &entries);
    Some(entries)
}

/// Task-child serving: the subagent transcript's rows plus — once the
/// PARENT transcript carries the child's completed `<task-notification>`
/// — a synthesized terminal row, so hydration and replay read DONE the
/// way the live window did. The live "Task complete" LogEntry is
/// bus-only and the subagent transcript just ends, so after a tab reload
/// or daemon restart this lane is the only completion evidence
/// (see `claude_task_terminal_entry`).
///
/// Cache rule: entries WITH the terminal row are final — a completed
/// child's transcript only changes on a resume, which re-keys the
/// (len, mtime) cache entry — so they cache like any other transcript.
/// Entries WITHOUT it stay suspect: the notification lands in the
/// PARENT file strictly after the subagent's last write, so a cached
/// no-terminal parse is re-derived on every hit until the terminal
/// appears (a still-running child churns its cache key anyway, so this
/// forgoes no real reuse).
fn claude_task_child_entries_arc(
    home: &Path,
    session_id: &str,
    artifacts: &ClaudeTaskSubagentArtifacts,
) -> Option<std::sync::Arc<Vec<serde_json::Value>>> {
    let source = "claude-code";
    let key = external_transcript_cache_key(source, session_id, &artifacts.transcript)?;
    if let Some(entries) = cached_external_transcript_entries(&key) {
        let has_terminal = entries.iter().any(|entry| {
            entry.get("kind").and_then(|v| v.as_str()) == Some(SUBAGENT_TERMINAL_KIND)
        });
        if has_terminal {
            return Some(entries);
        }
    }

    let steers = external_mid_turn_steer_ledger(home, source, session_id);
    let mut entries = parse_claude_session_entries(&artifacts.transcript, &steers)?;
    if let Some(terminal) = claude_task_terminal_entry(artifacts, &entries) {
        entries.push(terminal);
    }
    annotate_external_transcript_entries(source, session_id, &mut entries);
    let entries = std::sync::Arc::new(entries);
    store_external_transcript_entries(key, &entries);
    Some(entries)
}

/// Antigravity owns its conversation store. A direct ACP thread lookup
/// can only return activity Intendant witnessed in the active wrapper.
/// Resolve the exact binding and anchor even a persisted path to this
/// home's logs root.
pub(super) fn agy_wrapper_dir(home: &Path, session_id: &str) -> Option<PathBuf> {
    let wrapper = crate::external_wrapper_index::active_wrapper_for(home, "agy", session_id)?;
    crate::session_names::intendant_session_dir_from_slash_path(home, &wrapper.log_path)
}

pub(crate) fn external_session_entries_from_home(
    home: &Path,
    source: &str,
    session_id: &str,
) -> Option<Vec<serde_json::Value>> {
    // Keep this outside the native-transcript lookup above. Wrapper
    // conversion itself calls that lookup while holding its replay lock.
    if crate::session_names::normalize_source(source) == "agy" {
        let dir = agy_wrapper_dir(home, session_id)?;
        let (entries, id) = cached_session_log_replay_entries(&dir)?;
        return (id.as_deref() == Some(session_id)).then(|| (*entries).clone());
    }
    external_session_entries_from_home_arc(home, source, session_id)
        .map(|entries| (*entries).clone())
}

#[allow(dead_code)]
pub(crate) fn external_session_activity_replay_from_home(
    home: &Path,
    source: &str,
    session_id: &str,
    limit: usize,
) -> Option<String> {
    external_session_activity_replay_from_home_with_attach(
        home, source, session_id, limit, true, true, false,
    )
}

pub(crate) fn external_session_activity_replay_for_websocket(
    source: &str,
    session_id: &str,
) -> Option<String> {
    external_session_activity_replay_from_home_with_attach(
        &crate::platform::home_dir(),
        source,
        session_id,
        WEBSOCKET_BOOTSTRAP_REPLAY_ENTRY_LIMIT,
        true,
        false,
        true,
    )
}

pub(crate) fn external_session_activity_replay_from_home_with_attach(
    home: &Path,
    source: &str,
    session_id: &str,
    limit: usize,
    include_attached: bool,
    include_context_snapshots: bool,
    compact_for_websocket: bool,
) -> Option<String> {
    let source = crate::session_names::normalize_source(source);
    if source == "agy" {
        // Use the wrapper's windowed replay directly. Its rows are
        // already browser events, including the wrapper/thread identity.
        let dir = agy_wrapper_dir(home, session_id)?;
        let (payload, id) =
            session_log_replay_payload_from_dir_with_limit(&dir, (limit > 0).then_some(limit))?;
        return (id.as_deref() == Some(session_id)).then_some(payload);
    }
    let mut transcript = external_session_entries_from_home(home, &source, session_id)?;
    if compact_for_websocket {
        transcript.retain(|entry| {
            entry.get("event").and_then(|v| v.as_str()) != Some("context_snapshot")
        });
    }
    if limit > 0 {
        transcript = limited_session_detail_entries(transcript, Some(limit));
    }

    let mut entries = Vec::with_capacity(transcript.len() + 2);
    entries.push(serde_json::json!({
        "event": "replay_start",
        "session_id": session_id,
        "source": source,
        "replay_semantics": EXTERNAL_TRANSCRIPT_SEMANTICS,
        "event_id": format!("external:{source}:{session_id}:replay_start"),
        "delivery": "state",
    }));
    if include_attached {
        entries.push(serde_json::json!({
            "event": "session_attached",
            "session_id": session_id,
            "source": source,
            "replay_semantics": EXTERNAL_TRANSCRIPT_SEMANTICS,
            "event_id": format!("external:{source}:{session_id}:session_attached"),
            "delivery": "state",
        }));
    }

    for entry in transcript {
        if entry.get("event").and_then(|v| v.as_str()) == Some("session_goal") {
            let mut event = entry;
            if let Some(obj) = event.as_object_mut() {
                obj.insert(
                    "replay_semantics".to_string(),
                    serde_json::json!(EXTERNAL_TRANSCRIPT_SEMANTICS),
                );
            }
            entries.push(event);
            continue;
        }
        let content = entry
            .get("content")
            .and_then(|v| v.as_str())
            .filter(|content| !content.is_empty())
            .or_else(|| {
                if entry.get("kind").and_then(|v| v.as_str()) == Some("agent_output") {
                    entry.get("stdout").and_then(|v| v.as_str())
                } else {
                    None
                }
            })
            .unwrap_or("");
        if content.is_empty() {
            continue;
        }
        let mut replay_entry = serde_json::json!({
            "event": "log_entry",
            "session_id": session_id,
            "ts": entry.get("ts").and_then(|v| v.as_str()).unwrap_or(""),
            "ts_ms": entry.get("ts_ms").and_then(|v| v.as_i64()),
            "event_id": entry.get("event_id").and_then(|v| v.as_str()),
            "delivery": entry.get("delivery").and_then(|v| v.as_str()),
            "level": entry.get("level").and_then(|v| v.as_str()).unwrap_or("info"),
            "source": entry.get("source").and_then(|v| v.as_str()).unwrap_or(source.as_str()),
            "content": content,
            "replay_semantics": EXTERNAL_TRANSCRIPT_SEMANTICS,
            "transcript_index": entry.get("transcript_index").and_then(|v| v.as_u64()),
            "user_turn_index": entry.get("user_turn_index").and_then(|v| v.as_u64()),
            "user_turn_revision": entry
                .get("user_turn_revision")
                .and_then(|v| v.as_u64()),
            "replacement_for_user_turn_index": entry
                .get("replacement_for_user_turn_index")
                .and_then(|v| v.as_u64()),
            "superseded": entry
                .get("superseded")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            "superseded_reason": entry
                .get("superseded_reason")
                .and_then(|v| v.as_str()),
            "kind": entry.get("kind").and_then(|v| v.as_str()),
            "item_id": entry.get("item_id").and_then(|v| v.as_str()),
            "item_type": entry.get("item_type").and_then(|v| v.as_str()),
            "turn_id": entry.get("turn_id").and_then(|v| v.as_str()),
            "output_id": entry.get("output_id").and_then(|v| v.as_str()),
            "command_item_id": entry
                .get("command_item_id")
                .and_then(|v| v.as_str()),
            "command_execution": entry.get("command_execution").cloned(),
            "thread_item": entry.get("thread_item").cloned(),
            "thread_history_change": entry.get("thread_history_change").cloned(),
            "changed_items": entry.get("changed_items").cloned(),
            "changed_turns": entry.get("changed_turns").cloned(),
            "removed_turn_ids": entry.get("removed_turn_ids").cloned(),
            "rollback_turns": entry.get("rollback_turns").and_then(|v| v.as_u64()),
            "turns_removed": entry.get("turns_removed").and_then(|v| v.as_u64()),
            "rollback_anchor_item_id": entry
                .get("rollback_anchor_item_id")
                .and_then(|v| v.as_str()),
            "rollback_anchor_position": entry
                .get("rollback_anchor_position")
                .and_then(|v| v.as_str()),
        });
        if compact_for_websocket {
            compact_replay_entry_text_fields_for_websocket(&mut replay_entry);
        }
        entries.push(replay_entry);
    }
    if include_context_snapshots {
        append_external_context_snapshot_replay_entries(home, &source, session_id, &mut entries);
    }
    compact_context_snapshot_entries_for_replay(&mut entries);

    Some(
        serde_json::json!({
            "t": "log_replay",
            "replay_semantics": EXTERNAL_TRANSCRIPT_SEMANTICS,
            "entries": entries,
        })
        .to_string(),
    )
}

pub(crate) fn append_external_context_snapshot_replay_entries(
    home: &Path,
    source: &str,
    session_id: &str,
    entries: &mut Vec<serde_json::Value>,
) {
    if crate::session_names::normalize_source(source) != "codex" {
        return;
    }
    let mut seen = HashSet::new();
    let mut snapshot_entries = Vec::new();
    for dir in external_context_snapshot_replay_log_dirs(home, source, session_id) {
        let Ok(contents) = std::fs::read_to_string(dir.join("session.jsonl")) else {
            if seen.is_empty() {
                append_external_context_trace_replay_entries(
                    &dir,
                    session_id,
                    &mut seen,
                    &mut snapshot_entries,
                );
            }
            continue;
        };
        let external_replay_session_id = external_backend_session_id_from_replay(&contents);
        let wrapper_replay_session_id = replay_session_id_from_dir(&dir);
        let replay_session_id = external_replay_session_id
            .clone()
            .or_else(|| wrapper_replay_session_id.clone());
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(entry_json) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if entry_json.get("event").and_then(|v| v.as_str()) != Some("context_snapshot") {
                continue;
            }
            let Some(entry) = context_snapshot_replay_entry_from_log_entry(
                &entry_json,
                &dir,
                replay_session_id.as_deref(),
                external_replay_session_id.as_deref(),
                wrapper_replay_session_id.as_deref(),
            ) else {
                continue;
            };
            if entry.get("event").and_then(|v| v.as_str()) != Some("context_snapshot") {
                continue;
            }
            if !context_snapshot_replay_entry_matches_session(&entry, session_id) {
                continue;
            }
            let key = context_snapshot_replay_entry_key(&entry);
            if seen.insert(key) {
                snapshot_entries.push(entry);
            }
        }
        if seen.is_empty() {
            append_external_context_trace_replay_entries(
                &dir,
                session_id,
                &mut seen,
                &mut snapshot_entries,
            );
        }
    }
    snapshot_entries.sort_by_key(context_snapshot_replay_entry_sort_key);
    entries.extend(snapshot_entries);
}

pub(crate) fn external_context_snapshot_replay_log_dirs(
    home: &Path,
    source: &str,
    session_id: &str,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen_dirs = HashSet::new();

    if let Some(path) = managed_context_named_log_dir(home, session_id) {
        push_external_context_replay_log_dir(&mut dirs, &mut seen_dirs, path);
    }
    for record in crate::external_wrapper_index::wrappers_for(home, source, session_id) {
        push_external_context_replay_log_dir(
            &mut dirs,
            &mut seen_dirs,
            PathBuf::from(record.log_path),
        );
    }
    for path in cached_intendant_log_dirs_for_session_id(session_id) {
        push_external_context_replay_log_dir(&mut dirs, &mut seen_dirs, path);
    }

    if dirs.is_empty() {
        for path in recent_intendant_log_dirs(home, EXTERNAL_CONTEXT_REPLAY_LOG_SCAN_LIMIT) {
            if managed_context_log_dir_mentions_session(&path, session_id) {
                push_external_context_replay_log_dir(&mut dirs, &mut seen_dirs, path);
            }
        }
    }

    dirs
}

pub(crate) fn push_external_context_replay_log_dir(
    dirs: &mut Vec<PathBuf>,
    seen_dirs: &mut HashSet<String>,
    path: PathBuf,
) {
    let key = std::fs::canonicalize(&path)
        .unwrap_or_else(|_| path.clone())
        .to_string_lossy()
        .to_string();
    if seen_dirs.insert(key) {
        dirs.push(path);
    }
}

pub(crate) fn recent_intendant_log_dirs(home: &Path, limit: usize) -> Vec<PathBuf> {
    if limit == 0 {
        return Vec::new();
    }
    let logs_dir = crate::platform::intendant_home_in(home).join("logs");
    let Ok(entries) = std::fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let mtime = session_activity_mtime_secs(&path);
            Some((mtime, path))
        })
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    dirs.truncate(limit);
    dirs.into_iter().map(|(_, path)| path).collect()
}

pub(crate) fn append_external_context_trace_replay_entries(
    log_dir: &Path,
    session_id: &str,
    seen: &mut HashSet<String>,
    entries: &mut Vec<serde_json::Value>,
) {
    let trace_root = log_dir.join("model-request-traces");
    if !trace_root.is_dir() {
        return;
    }
    let Ok(snapshots) = crate::external_agent::codex::context_snapshots_from_trace_archive(
        &trace_root,
        session_id,
        false,
    ) else {
        return;
    };
    for snapshot in snapshots {
        let entry = external_context_snapshot_replay_entry_from_trace(session_id, snapshot);
        let key = context_snapshot_replay_entry_key(&entry);
        if seen.insert(key) {
            entries.push(entry);
        }
    }
}

pub(crate) fn external_context_snapshot_replay_entry_from_trace(
    session_id: &str,
    snapshot: crate::external_agent::AgentContextSnapshot,
) -> serde_json::Value {
    serde_json::to_value(crate::types::OutboundEvent::ContextSnapshot {
        session_id: Some(session_id.to_string()),
        source: snapshot.source,
        label: snapshot.label,
        request_id: snapshot.request_id,
        request_index: snapshot.request_index,
        turn: None,
        format: snapshot.format,
        token_count: snapshot.token_count,
        token_count_kind: snapshot
            .token_count_kind
            .map(|kind| kind.as_str().to_string()),
        context_window: snapshot.context_window,
        hard_context_window: snapshot.hard_context_window,
        item_count: snapshot.item_count,
        raw: snapshot.raw,
    })
    .unwrap_or_else(|_| {
        serde_json::json!({
            "event": "context_snapshot",
            "session_id": session_id,
            "source": "codex",
            "label": "Codex request payload",
            "format": "codex.inference_request_payload.v1",
            "raw": serde_json::json!({}),
        })
    })
}

pub(crate) fn context_snapshot_replay_entry_matches_session(
    entry: &serde_json::Value,
    session_id: &str,
) -> bool {
    entry.get("session_id").and_then(|v| v.as_str()) == Some(session_id)
        || entry
            .pointer("/raw/_intendant_context/thread_id")
            .and_then(|v| v.as_str())
            == Some(session_id)
}

pub(crate) fn context_snapshot_replay_entry_key(entry: &serde_json::Value) -> String {
    if let Some(request_id) = entry.get("request_id").and_then(|v| v.as_str()) {
        return format!("request:{request_id}");
    }
    if let Some(request_index) = entry.get("request_index").and_then(|v| v.as_u64()) {
        let session_id = entry
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        return format!("index:{session_id}:{request_index}");
    }
    serde_json::to_string(entry).unwrap_or_else(|_| format!("{entry:?}"))
}

pub(crate) fn context_snapshot_replay_entry_sort_key(entry: &serde_json::Value) -> (u64, String) {
    (
        entry
            .get("request_index")
            .and_then(|v| v.as_u64())
            .unwrap_or(u64::MAX),
        context_snapshot_replay_entry_key(entry),
    )
}

pub(crate) fn external_attached_session_from_wire(line: &str) -> Option<(String, String)> {
    let parsed = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if parsed.get("event").and_then(|v| v.as_str()) != Some("session_attached") {
        return None;
    }
    let session_id = parsed.get("session_id").and_then(|v| v.as_str())?;
    let source = parsed
        .get("source")
        .and_then(|v| v.as_str())
        .map(crate::session_names::normalize_source)?;
    if session_id.trim().is_empty() || source.is_empty() || source == "intendant" {
        return None;
    }
    Some((session_id.to_string(), source))
}

pub(crate) fn external_identity_session_from_wire(line: &str) -> Option<(String, String)> {
    let parsed = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if parsed.get("event").and_then(|v| v.as_str()) != Some("session_identity") {
        return None;
    }
    let data = parsed.get("data").filter(|value| value.is_object());
    let backend_session_id = parsed
        .get("backend_session_id")
        .or_else(|| data.and_then(|data| data.get("backend_session_id")))
        .and_then(|v| v.as_str())
        .and_then(clean_external_thread_id)?;
    let source = parsed
        .get("source")
        .or_else(|| data.and_then(|data| data.get("source")))
        .and_then(|v| v.as_str())
        .map(crate::session_names::normalize_source)?;
    if source.is_empty() || source == "intendant" {
        return None;
    }
    Some((backend_session_id, source))
}

pub(crate) fn update_external_attached_sessions_from_wire(
    sessions: &mut HashMap<String, String>,
    line: &str,
) {
    if let Some((session_id, source)) = external_attached_session_from_wire(line) {
        sessions.insert(session_id, source);
        return;
    }
    if let Some((session_id, source)) = external_identity_session_from_wire(line) {
        sessions.insert(session_id, source);
        return;
    }
    if let Some(ended_id) = session_ended_id_from_wire(line) {
        sessions.remove(&ended_id);
    }
}

pub(crate) fn session_ended_id_from_wire(line: &str) -> Option<String> {
    let parsed = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if parsed.get("event").and_then(|v| v.as_str()) != Some("session_ended") {
        return None;
    }
    parsed
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}
