//! Managed-context support: request/context payload snapshots read from the
//! codex trace archive, trace-bundle discovery and fingerprinting, context
//! summaries, and token-usage extraction from traced inference payloads.

use super::*;

pub(crate) struct CodexRequestPayloadSnapshot {
    pub(crate) label: String,
    pub(crate) request_id: String,
    pub(crate) request_index: u64,
    pub(crate) format: String,
    pub(crate) payload: serde_json::Value,
}

#[derive(Clone)]
pub(crate) struct CodexRequestPayloadRef {
    pub(crate) bundle_dir: PathBuf,
    pub(crate) relative_path: String,
    pub(crate) inference_call_id: String,
    pub(crate) thread_id: Option<String>,
    pub(crate) provider_name: Option<String>,
    pub(crate) order: (i64, u64),
}

#[derive(Clone)]
pub(crate) struct CodexResponsePayloadRef {
    pub(crate) bundle_dir: PathBuf,
    pub(crate) relative_path: String,
    pub(crate) inference_call_id: String,
    pub(crate) response_id: String,
}

#[derive(Default)]
pub(crate) struct CodexTraceIndex {
    pub(crate) requests: Vec<CodexRequestPayloadRef>,
    pub(crate) requests_by_call: HashMap<String, CodexRequestPayloadRef>,
    pub(crate) responses_by_id: HashMap<String, CodexResponsePayloadRef>,
}

#[allow(dead_code)]
pub(crate) async fn read_latest_codex_request_payload(
    root: &Path,
) -> Result<CodexRequestPayloadSnapshot, CallerError> {
    read_latest_codex_context_payload(root, None).await
}

pub(crate) fn codex_context_snapshot_not_ready(err: &CallerError) -> bool {
    matches!(
        err,
        CallerError::ExternalAgent(message)
            if message.starts_with("no Codex inference request payload found in ")
    )
}

/// One-shot form of [`CodexTraceIndexCache::latest_snapshot`] for callers
/// without a live cache (tests, ad-hoc reads). Builds the index fresh and
/// resolves ONLY the newest request — never every historical request.
pub(crate) async fn read_latest_codex_context_payload(
    root: &Path,
    thread_id: Option<&str>,
) -> Result<CodexRequestPayloadSnapshot, CallerError> {
    let mut cache = CodexTraceIndexCache::default();
    cache.latest_snapshot(root, thread_id).await
}

/// One-shot read of every request snapshot in order — test surface for the
/// full-archive behavior the cache exposes through
/// [`CodexTraceIndexCache::snapshots_excluding`].
#[cfg(test)]
pub(crate) async fn read_codex_context_payloads(
    root: &Path,
    thread_id: Option<&str>,
) -> Result<Vec<CodexRequestPayloadSnapshot>, CallerError> {
    let mut cache = CodexTraceIndexCache::default();
    cache
        .snapshots_excluding(root, thread_id, &HashSet::new())
        .await
}

pub(crate) fn context_snapshots_from_trace_archive(
    root: &Path,
    thread_id: &str,
    exact_archive: bool,
) -> Result<Vec<AgentContextSnapshot>, CallerError> {
    let traces = read_codex_context_payloads_sync(root, Some(thread_id))?;
    Ok(traces
        .into_iter()
        .map(|trace| {
            let item_count = codex_request_item_count(&trace.payload);
            let raw = codex_context_archive_payload(
                trace.payload,
                &trace.request_id,
                trace.request_index,
                &trace.format,
                exact_archive,
            );
            AgentContextSnapshot {
                source: "codex".to_string(),
                label: trace.label,
                request_id: Some(trace.request_id),
                request_index: Some(trace.request_index),
                rollout_path: None,
                format: trace.format,
                token_count: None,
                token_count_kind: None,
                context_window: None,
                hard_context_window: None,
                item_count,
                raw,
            }
        })
        .collect())
}

pub(crate) fn read_codex_context_payloads_sync(
    root: &Path,
    thread_id: Option<&str>,
) -> Result<Vec<CodexRequestPayloadSnapshot>, CallerError> {
    let index = read_codex_trace_index_sync(root, thread_id)?;
    let mut requests = index.requests.clone();
    requests.sort_by(codex_request_order_cmp);

    let mut snapshots = Vec::with_capacity(requests.len());
    for (idx, request_ref) in requests.iter().enumerate() {
        snapshots.push(codex_context_payload_snapshot_sync(
            &index,
            request_ref,
            idx as u64 + 1,
        )?);
    }
    Ok(snapshots)
}

pub(crate) async fn codex_context_payload_snapshot(
    index: &CodexTraceIndex,
    request_ref: &CodexRequestPayloadRef,
    request_index: u64,
    resolved_chain: &mut Option<CodexResolvedChain>,
    index_generation: u64,
) -> Result<CodexRequestPayloadSnapshot, CallerError> {
    let payload =
        read_codex_json_payload(&request_ref.bundle_dir, &request_ref.relative_path).await?;
    let format = codex_request_format(request_ref.provider_name.as_deref());
    let request_id = codex_request_id(request_ref);
    if format == "openai.responses.request.v1" {
        let resolved = resolve_openai_responses_context_payload(
            index,
            request_ref,
            request_index,
            payload,
            resolved_chain,
            index_generation,
        )
        .await?;
        return Ok(CodexRequestPayloadSnapshot {
            label: "Codex resolved request payload".to_string(),
            request_id,
            request_index,
            format: "openai.responses.resolved_request.v1".to_string(),
            payload: resolved,
        });
    }

    Ok(CodexRequestPayloadSnapshot {
        label: "Codex request payload".to_string(),
        request_id,
        request_index,
        format,
        payload,
    })
}

pub(crate) fn codex_context_payload_snapshot_sync(
    index: &CodexTraceIndex,
    request_ref: &CodexRequestPayloadRef,
    request_index: u64,
) -> Result<CodexRequestPayloadSnapshot, CallerError> {
    let payload =
        read_codex_json_payload_sync(&request_ref.bundle_dir, &request_ref.relative_path)?;
    let format = codex_request_format(request_ref.provider_name.as_deref());
    let request_id = codex_request_id(request_ref);
    if format == "openai.responses.request.v1" {
        let resolved = resolve_openai_responses_context_payload_sync(
            index,
            request_ref,
            request_index,
            payload,
        )?;
        return Ok(CodexRequestPayloadSnapshot {
            label: "Codex resolved request payload".to_string(),
            request_id,
            request_index,
            format: "openai.responses.resolved_request.v1".to_string(),
            payload: resolved,
        });
    }

    Ok(CodexRequestPayloadSnapshot {
        label: "Codex request payload".to_string(),
        request_id,
        request_index,
        format,
        payload,
    })
}

/// Total order over request refs: trace timestamp, then line index, with the
/// stable path/call-id tie-breaks. Comparator form (no per-comparison String
/// allocations — the old tuple sort key allocated three per call). Note
/// `Path::cmp` compares component-wise, which can order exotic paths
/// differently than the old lossy-string byte-wise key; the tie-break only
/// needs a deterministic total order, which both provide. Line indices from
/// incremental folds match a from-scratch enumerate except for a bounded +1
/// drift when a `\r\n` writer's final line was consumed before its line
/// ending arrived.
pub(crate) fn codex_request_order_cmp(
    a: &CodexRequestPayloadRef,
    b: &CodexRequestPayloadRef,
) -> std::cmp::Ordering {
    a.order
        .cmp(&b.order)
        .then_with(|| a.bundle_dir.cmp(&b.bundle_dir))
        .then_with(|| a.relative_path.cmp(&b.relative_path))
        .then_with(|| a.inference_call_id.cmp(&b.inference_call_id))
}

pub(crate) fn codex_request_id(request: &CodexRequestPayloadRef) -> String {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;

    fn feed(hash: &mut u64, part: &str) {
        for byte in part.as_bytes() {
            *hash ^= u64::from(*byte);
            *hash = hash.wrapping_mul(FNV_PRIME);
        }
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(FNV_PRIME);
    }

    let bundle_dir = request.bundle_dir.to_string_lossy();
    let thread_id = request.thread_id.as_deref().unwrap_or_default();
    let mut hash = FNV_OFFSET;
    feed(&mut hash, &bundle_dir);
    feed(&mut hash, &request.relative_path);
    feed(&mut hash, &request.inference_call_id);
    feed(&mut hash, thread_id);
    format!("codex-request-{hash:016x}")
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

/// Extend a running FNV-1a hash with more bytes — the resumable form of
/// [`stable_context_hash`], used by the trace cursor's head-window hash.
fn fnv_extend(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

pub(crate) fn stable_context_hash(bytes: &[u8]) -> u64 {
    fnv_extend(FNV_OFFSET, bytes)
}

pub(crate) fn compact_context_text(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit {
        return text;
    }
    let mut out = text
        .chars()
        .take(limit.saturating_sub(3))
        .collect::<String>();
    out.push_str("...");
    out
}

pub(crate) fn context_json_len(value: &serde_json::Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or_else(|_| value.to_string().len())
}

pub(crate) fn context_estimated_tokens(value: &serde_json::Value) -> u64 {
    let chars = context_json_len(value);
    std::cmp::max(1, chars.div_ceil(4) as u64)
}

pub(crate) fn context_first_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(context_first_text)
            .find(|text| !text.trim().is_empty())
            .unwrap_or_default(),
        serde_json::Value::Object(map) => {
            for key in [
                "text",
                "input_text",
                "output_text",
                "summary",
                "content",
                "output",
                "arguments",
            ] {
                if let Some(serde_json::Value::String(text)) = map.get(key) {
                    if !text.trim().is_empty() {
                        return text.clone();
                    }
                }
            }
            for key in ["parts", "content"] {
                if let Some(value) = map.get(key) {
                    let found = context_first_text(value);
                    if !found.trim().is_empty() {
                        return found;
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

pub(crate) fn context_has_media(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items.iter().any(context_has_media),
        serde_json::Value::Object(map) => {
            let type_text = map
                .get("type")
                .or_else(|| map.get("mime_type"))
                .or_else(|| map.get("mimeType"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if ["image", "audio", "video", "file"]
                .iter()
                .any(|needle| type_text.contains(needle))
            {
                return true;
            }
            if [
                "image_url",
                "input_image",
                "inline_data",
                "inlineData",
                "media",
            ]
            .iter()
            .any(|key| map.contains_key(*key))
            {
                return true;
            }
            map.values().any(context_has_media)
        }
        _ => false,
    }
}

pub(crate) fn context_message_category(item: &serde_json::Value) -> &'static str {
    let role = item
        .get("role")
        .or_else(|| item.get("speaker"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let item_type = item
        .get("type")
        .or_else(|| item.get("kind"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if item_type.contains("reasoning") || item_type.contains("thinking") {
        return "reasoning";
    }
    if item_type.contains("function_call_output")
        || item_type == "tool_result"
        || item_type == "functionresponse"
    {
        return "tool_output";
    }
    if item_type.contains("function_call") || item_type == "tool_use" || item_type == "functioncall"
    {
        return "tool_call";
    }
    match role.as_str() {
        "system" | "developer" => "instructions",
        "user" | "human" => {
            if context_has_media(item) {
                "media"
            } else {
                "user"
            }
        }
        "assistant" | "model" => {
            if context_has_media(item) {
                "media"
            } else {
                "assistant"
            }
        }
        "tool" => "tool_output",
        _ if context_has_media(item) => "media",
        _ => "other",
    }
}

pub(crate) fn context_message_title(item: &serde_json::Value, index: usize) -> String {
    if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
        return name.to_string();
    }
    if let Some(name) = item
        .pointer("/function/name")
        .and_then(|v| v.as_str())
        .or_else(|| item.pointer("/tool/name").and_then(|v| v.as_str()))
    {
        return name.to_string();
    }
    let role = item
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let item_type = item
        .get("type")
        .or_else(|| item.get("kind"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    match (role.is_empty(), item_type.is_empty()) {
        (false, false) => format!("{role} {item_type}"),
        (false, true) => format!("{role} message"),
        (true, false) => item_type.replace('_', " "),
        (true, true) => format!("item {}", index + 1),
    }
}

pub(crate) fn context_tool_name(tool: &serde_json::Value, fallback_index: usize) -> String {
    tool.pointer("/function/name")
        .and_then(|v| v.as_str())
        .or_else(|| tool.get("name").and_then(|v| v.as_str()))
        .or_else(|| tool.pointer("/tool/name").and_then(|v| v.as_str()))
        .map(str::to_string)
        .unwrap_or_else(|| format!("tool {}", fallback_index + 1))
}

pub(crate) fn push_context_summary_part(
    parts: &mut Vec<serde_json::Value>,
    category: &str,
    title: impl Into<String>,
    value: &serde_json::Value,
    path: impl Into<String>,
) {
    let first_text = context_first_text(value);
    let preview = if first_text.trim().is_empty() {
        compact_context_text(&value.to_string(), 360)
    } else {
        compact_context_text(&first_text, 360)
    };
    parts.push(serde_json::json!({
        "category": category,
        "title": title.into(),
        "subtitle": compact_context_text(&first_text, 180),
        "path": path.into(),
        "preview": preview,
        "estimated_tokens": context_estimated_tokens(value),
        "chars": context_json_len(value),
    }));
}

pub(crate) fn codex_context_summary_parts(payload: &serde_json::Value) -> Vec<serde_json::Value> {
    let mut parts = Vec::new();
    let mut consumed = HashSet::new();
    if let Some(map) = payload.as_object() {
        for key in [
            "instructions",
            "system",
            "system_instruction",
            "developer",
            "developer_message",
        ] {
            if let Some(value) = map.get(key) {
                consumed.insert(key);
                push_context_summary_part(
                    &mut parts,
                    "instructions",
                    key.replace('_', " "),
                    value,
                    format!("$.{key}"),
                );
            }
        }
        if let Some(tools) = map.get("tools").and_then(|v| v.as_array()) {
            consumed.insert("tools");
            for (index, tool) in tools.iter().enumerate() {
                push_context_summary_part(
                    &mut parts,
                    "schema",
                    format!("tool schema: {}", context_tool_name(tool, index)),
                    tool,
                    format!("$.tools[{index}]"),
                );
            }
        }
        for key in ["input", "messages", "contents", "history", "output_items"] {
            if let Some(items) = map.get(key).and_then(|v| v.as_array()) {
                consumed.insert(key);
                for (index, item) in items.iter().enumerate() {
                    push_context_summary_part(
                        &mut parts,
                        context_message_category(item),
                        context_message_title(item, index),
                        item,
                        format!("$.{key}[{index}]"),
                    );
                }
            }
        }
        let mut config = serde_json::Map::new();
        for (key, value) in map {
            if consumed.contains(key.as_str()) || value.is_null() {
                continue;
            }
            if value.is_string()
                || value.is_number()
                || value.is_boolean()
                || matches!(
                    key.as_str(),
                    "reasoning" | "metadata" | "include" | "tool_choice"
                )
            {
                config.insert(key.clone(), value.clone());
            }
        }
        if !config.is_empty() {
            push_context_summary_part(
                &mut parts,
                "config",
                "request configuration",
                &serde_json::Value::Object(config),
                "$.config",
            );
        }
    } else if let Some(items) = payload.as_array() {
        for (index, item) in items.iter().enumerate() {
            push_context_summary_part(
                &mut parts,
                context_message_category(item),
                context_message_title(item, index),
                item,
                format!("$[{index}]"),
            );
        }
    }
    if parts.is_empty() {
        push_context_summary_part(&mut parts, "other", "raw context payload", payload, "$");
    }
    parts
}

pub(crate) fn codex_context_archive_payload(
    payload: serde_json::Value,
    request_id: &str,
    request_index: u64,
    format: &str,
    exact: bool,
) -> serde_json::Value {
    let raw_bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| payload.to_string().into());
    if exact {
        let raw_len = raw_bytes.len();
        let raw_hash = format!("{:016x}", stable_context_hash(&raw_bytes));
        let mut payload = payload;
        if let serde_json::Value::Object(map) = &mut payload {
            let context = map
                .entry("_intendant_context".to_string())
                .or_insert_with(|| serde_json::json!({}));
            if let serde_json::Value::Object(context_map) = context {
                context_map.insert("archive_mode".to_string(), serde_json::json!("exact"));
                context_map.insert("raw_archived".to_string(), serde_json::json!(true));
                context_map.insert("raw_bytes".to_string(), serde_json::json!(raw_len));
                context_map.insert("raw_hash".to_string(), serde_json::json!(raw_hash));
                context_map.insert("request_id".to_string(), serde_json::json!(request_id));
                context_map.insert(
                    "request_index".to_string(),
                    serde_json::json!(request_index),
                );
            }
        }
        return payload;
    }
    codex_context_archive_summary(&payload, &raw_bytes, request_id, request_index, format)
}

/// Summary-mode archive entry that only borrows the payload. The by-value
/// [`codex_context_archive_payload`] delegates here for summary mode;
/// callers that already hold the serialized bytes (the outbound
/// context-snapshot compactor) call this directly, avoiding both a full
/// deep clone of the payload tree and a second whole-tree serialization
/// for the len/hash fields.
pub(crate) fn codex_context_archive_summary(
    payload: &serde_json::Value,
    raw_bytes: &[u8],
    request_id: &str,
    request_index: u64,
    format: &str,
) -> serde_json::Value {
    let raw_len = raw_bytes.len();
    let raw_hash = format!("{:016x}", stable_context_hash(raw_bytes));
    let summary_parts = codex_context_summary_parts(payload);
    serde_json::json!({
        "_intendant_context": {
            "archive_mode": "summary",
            "raw_archived": false,
            "raw_bytes": raw_len,
            "raw_hash": raw_hash,
            "request_id": request_id,
            "request_index": request_index,
            "format": format,
        },
        "summary": {
            "kind": "compact_context_snapshot",
            "raw_bytes": raw_len,
            "part_count": summary_parts.len(),
            "exact_replay_available": false,
        },
        "summary_parts": summary_parts,
    })
}

// ---------------------------------------------------------------------------
// Incremental trace-index cache
// ---------------------------------------------------------------------------

/// Bytes of already-consumed content re-read and verified on every append
/// read ([`read_trace_tail`]): a file that was recreated shorter and regrew
/// past the cursor between polls presents as pure growth to (len, mtime),
/// but its bytes at the cursor no longer match.
const TRACE_CURSOR_TAIL_WINDOW: usize = 32;

/// Bytes of the file HEAD hashed into the cursor and re-verified on every
/// append read. The suffix window alone cannot prove consumed-prefix
/// identity (trace lines end in the timestamp field, which an equal-length
/// regrow can preserve); the head hash pins the leading content the same
/// way the windowed-prefix-hash discipline does elsewhere in the repo. One
/// extra ≤ 4 KiB read per changed-file refresh.
const TRACE_CURSOR_HEAD_WINDOW: u64 = 4096;

/// Byte/line cursor into one `trace.jsonl`: how much of the file has already
/// been folded into the cached index, plus the evidence used to detect
/// rewrites. The contract:
/// - `bytes` only ever advances past consumable content
///   ([`consumable_jsonl_prefix`] — complete lines, or a valid-JSON
///   unterminated final line); a partially flushed tail is left for the next
///   refresh.
/// - A rewrite is detected (and triggers a full rebuild) when the file
///   shrinks below `bytes`, when its length equals `bytes` but its mtime is
///   not `modified`, or when — on an append read — either the
///   [`TRACE_CURSOR_TAIL_WINDOW`] bytes before the cursor no longer equal
///   `tail` or the first [`TRACE_CURSOR_HEAD_WINDOW`]-capped bytes no longer
///   hash to `head_hash`. The residual blind spot shrinks to a rewrite that
///   preserves length + mtime + the first 4 KiB + the last 32 bytes before
///   the cursor — best-effort hardening for a writer that is append-only by
///   contract.
#[derive(Debug, Clone)]
struct CodexTraceFileCursor {
    bytes: u64,
    lines: u64,
    /// File mtime paired with `bytes` at the last fold (reads are clamped to
    /// the stat snapshot, so the pair is consistent).
    modified: Option<SystemTime>,
    /// The last ≤ [`TRACE_CURSOR_TAIL_WINDOW`] consumed bytes.
    tail: Vec<u8>,
    /// Running FNV hash of the first `head_len` consumed bytes.
    head_hash: u64,
    /// How many leading bytes `head_hash` covers:
    /// `min(bytes, TRACE_CURSOR_HEAD_WINDOW)`. Grows with the cursor until
    /// the window is full, then stays fixed.
    head_len: u64,
    /// True when the consumed region ended without a newline (a valid
    /// unterminated JSON tail was folded as one line). The next read then
    /// swallows exactly one leading newline without counting a line, keeping
    /// line indices identical to a from-scratch enumerate.
    mid_line: bool,
}

impl Default for CodexTraceFileCursor {
    fn default() -> Self {
        Self {
            bytes: 0,
            lines: 0,
            modified: None,
            tail: Vec::new(),
            head_hash: FNV_OFFSET,
            head_len: 0,
            mid_line: false,
        }
    }
}

/// One other-session trace root in the auxiliary sweep: its directory mtime
/// at the last enumeration (`None` = absent) and the thread-matching bundle
/// dirs found inside. Re-validated with one stat per collect and
/// re-enumerated only when the mtime moves — so a `model-request-traces`
/// dir (or a bundle inside one) created after the sweep is still discovered
/// without re-walking the whole logs root.
struct CodexAuxTraceRoot {
    trace_root: PathBuf,
    modified: Option<SystemTime>,
    bundle_dirs: Vec<PathBuf>,
}

/// How often the known auxiliary roots are stat-probed for change. One stat
/// per historical session dir per probe is cheap, but at the 1 Hz
/// fingerprint cadence a large history still meant hundreds of stats per
/// second — so probes run on this coarser cadence, with an immediate probe
/// whenever the logs root's mtime moves (new session dirs stay promptly
/// discovered). Aux bundle discovery latency is bounded by this interval;
/// aux roots are PAST sessions, so nothing on the live path waits on it.
const AUX_ROOT_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Cross-session auxiliary trace roots (other sessions' dirs under the logs
/// root), cached so the exact-archive fingerprint tick doesn't re-enumerate
/// every historical session directory at 1 Hz. The ROOT LIST re-sweeps when
/// the logs root's mtime moves (session dirs are created/removed directly
/// under it); each known root is then stat-probed on the
/// [`AUX_ROOT_PROBE_INTERVAL`] cadence (immediately after a root-list
/// re-sweep) and re-enumerated only on change ([`CodexAuxTraceRoot`]).
/// Bundles for the LIVE session land under the primary root, which is
/// always enumerated fresh.
struct CodexAuxBundleDirs {
    logs_root: PathBuf,
    modified: Option<SystemTime>,
    roots: Vec<CodexAuxTraceRoot>,
    /// Monotonic instant of the last per-root probe pass.
    last_probe: Option<std::time::Instant>,
}

/// Whether the per-root stat probe pass is due.
fn aux_probe_due(
    last_probe: Option<std::time::Instant>,
    root_list_rebuilt: bool,
    now: std::time::Instant,
) -> bool {
    if root_list_rebuilt {
        return true;
    }
    match last_probe {
        None => true,
        Some(last) => now.duration_since(last) >= AUX_ROOT_PROBE_INTERVAL,
    }
}

/// Resolved `previous_response_id` chain for the most recently resolved
/// `openai.responses` request. Chains are append-only: the next request's
/// resolution extends this one by the new hops only, reading just the new
/// payload files instead of re-walking (and re-reading) the whole history
/// on every snapshot.
pub(crate) struct CodexResolvedChain {
    /// [`codex_trace_call_key`] of the request whose resolution is cached.
    call_key: String,
    /// The fully resolved conversation: every previous (input, output_items)
    /// pair plus the cached request's own input items.
    resolved_input: Vec<serde_json::Value>,
    /// Unresolved-tail marker inherited by any resolution built on this
    /// prefix. A cached entry with an unresolved tail is only served while
    /// that tail is STILL unresolvable ([`codex_resolved_chain_current`]).
    unresolved_previous_response_id: Option<String>,
    /// Index generation this resolution was built against; when the index
    /// has not changed since, even an unresolved tail cannot have become
    /// resolvable — a cycle-truncated chain (whose repeated id is resolvable
    /// by construction) is then served instead of re-walked per snapshot.
    generation: u64,
}

/// Incrementally maintained view of a Codex trace archive for one
/// `(trace root, thread)`: parsed request/response refs plus the resolved
/// chain of the newest request. A refresh stats the known `trace.jsonl`
/// files and parses only appended lines; any detected rewrite (see
/// [`CodexTraceFileCursor`]) or vanished file (temporary-root cleanup)
/// triggers a full rebuild — the safe fallback.
#[derive(Default)]
pub(crate) struct CodexTraceIndexCache {
    key: Option<(PathBuf, Option<String>)>,
    cursors: HashMap<PathBuf, CodexTraceFileCursor>,
    index: CodexTraceIndex,
    /// Bumped whenever the index content changes (fold or rebuild); gates
    /// [`CodexResolvedChain`] currency for unresolved tails.
    generation: u64,
    aux_bundles: Option<CodexAuxBundleDirs>,
    resolved_chain: Option<CodexResolvedChain>,
}

impl CodexTraceIndexCache {
    /// The current request refs, sorted by [`codex_request_order_cmp`]. Only
    /// meaningful after a [`Self::refresh`].
    pub(crate) fn requests(&self) -> &[CodexRequestPayloadRef] {
        &self.index.requests
    }

    fn reset_for_key(&mut self, root: &Path, thread_id: Option<&str>) {
        let key_matches = self
            .key
            .as_ref()
            .is_some_and(|(cached_root, cached_thread)| {
                cached_root == root && cached_thread.as_deref() == thread_id
            });
        if !key_matches {
            *self = Self {
                key: Some((root.to_path_buf(), thread_id.map(str::to_string))),
                ..Self::default()
            };
        }
    }

    /// Stat-guarded fingerprint over the archive's `trace.jsonl` files —
    /// same shape and semantics as the historical full-scan fingerprint,
    /// minus the per-call re-enumeration of every session directory (see
    /// [`CodexAuxBundleDirs`]).
    pub(crate) async fn fingerprint(
        &mut self,
        root: &Path,
        thread_id: Option<&str>,
    ) -> Result<CodexTraceFingerprint, CallerError> {
        self.reset_for_key(root, thread_id);
        let bundle_dirs = self.collect_bundle_dirs(root, thread_id).await?;
        let mut files = Vec::new();
        for bundle_dir in bundle_dirs {
            let path = bundle_dir.join("trace.jsonl");
            let metadata = match tokio::fs::metadata(&path).await {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            files.push(CodexTraceFileFingerprint {
                path,
                len: metadata.len(),
                modified: metadata.modified().ok(),
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(CodexTraceFingerprint { files })
    }

    fn clear_folded_state(&mut self) {
        self.cursors.clear();
        self.index = CodexTraceIndex::default();
        self.generation = self.generation.wrapping_add(1);
        self.aux_bundles = None;
        self.resolved_chain = None;
    }

    /// Bring the cached index up to date with the archive: stat every
    /// bundle's `trace.jsonl`, tail-read files that grew, and rebuild from
    /// scratch on any detected rewrite ([`CodexTraceFileCursor`]) or
    /// vanished file.
    pub(crate) async fn refresh(
        &mut self,
        root: &Path,
        thread_id: Option<&str>,
    ) -> Result<(), CallerError> {
        self.reset_for_key(root, thread_id);
        // At most two passes: the first may detect a rewrite and clear the
        // folded state; the second folds everything from zero (empty cursors
        // cannot be stale or overlap-mismatch again).
        for _attempt in 0..2 {
            let files = self.stat_trace_files(root, thread_id).await?;

            // Rewrite/vanish detection against the stat snapshot: content
            // already folded into the index can no longer be attributed.
            let stats: HashMap<&Path, (u64, Option<SystemTime>)> = files
                .iter()
                .map(|(_, path, len, modified)| (path.as_path(), (*len, *modified)))
                .collect();
            let stale = self.cursors.iter().any(|(path, cursor)| {
                if cursor.bytes == 0 {
                    return false;
                }
                match stats.get(path.as_path()) {
                    None => true,
                    Some((len, modified)) => {
                        *len < cursor.bytes
                            || (*len == cursor.bytes && *modified != cursor.modified)
                    }
                }
            });
            drop(stats);
            if stale {
                self.clear_folded_state();
                continue;
            }

            let mut appended = false;
            let mut rewritten = false;
            for (bundle_dir, path, len, modified) in files {
                let start = self.cursors.get(&path).cloned().unwrap_or_default();
                if len <= start.bytes {
                    continue;
                }
                match read_trace_tail(&path, &start, len).await {
                    TraceTailRead::Appended {
                        text,
                        consumed,
                        tail,
                        head_extension,
                        ends_mid_line,
                    } => {
                        let next_line = fold_codex_trace_lines(
                            &mut self.index,
                            &bundle_dir,
                            thread_id,
                            &text,
                            start.lines,
                        );
                        let head_hash = fnv_extend(start.head_hash, &head_extension);
                        self.cursors.insert(
                            path,
                            CodexTraceFileCursor {
                                bytes: start.bytes + consumed,
                                lines: next_line,
                                modified,
                                tail,
                                head_hash,
                                head_len: start.head_len + head_extension.len() as u64,
                                mid_line: ends_mid_line,
                            },
                        );
                        appended = true;
                    }
                    TraceTailRead::Pending => {
                        // No consumable new content yet (partial flush) or
                        // unreadable — keep the cursor and retry next poll.
                    }
                    TraceTailRead::Rewritten => {
                        rewritten = true;
                        break;
                    }
                }
            }
            if rewritten {
                self.clear_folded_state();
                continue;
            }
            if appended {
                self.index.requests.sort_by(codex_request_order_cmp);
                self.generation = self.generation.wrapping_add(1);
            }
            return Ok(());
        }
        // Both passes bailed — only possible under an actively concurrent
        // rewriter; the folded state is cleared and the next poll settles.
        Ok(())
    }

    async fn stat_trace_files(
        &mut self,
        root: &Path,
        thread_id: Option<&str>,
    ) -> Result<Vec<(PathBuf, PathBuf, u64, Option<SystemTime>)>, CallerError> {
        let bundle_dirs = self.collect_bundle_dirs(root, thread_id).await?;
        let mut files = Vec::with_capacity(bundle_dirs.len());
        for bundle_dir in bundle_dirs {
            let path = bundle_dir.join("trace.jsonl");
            let Ok(metadata) = tokio::fs::metadata(&path).await else {
                continue;
            };
            let modified = metadata.modified().ok();
            files.push((bundle_dir, path, metadata.len(), modified));
        }
        Ok(files)
    }

    /// Enumerate the archive's bundle dirs: the primary root fresh every
    /// call (the live session's bundles land there); auxiliary roots from
    /// the cached sweep, each re-validated with one stat and re-enumerated
    /// only when its own mtime moved ([`CodexAuxBundleDirs`]).
    async fn collect_bundle_dirs(
        &mut self,
        root: &Path,
        thread_id: Option<&str>,
    ) -> Result<Vec<PathBuf>, CallerError> {
        let mut bundle_dirs = Vec::new();
        let mut seen = HashSet::new();
        collect_codex_bundle_dirs_in(root, thread_id, true, &mut bundle_dirs, &mut seen).await?;
        let Some(thread_id_present) = thread_id else {
            return Ok(bundle_dirs);
        };
        let Some(logs_root) = codex_logs_root_for_trace_root(root) else {
            return Ok(bundle_dirs);
        };

        let logs_modified = tokio::fs::metadata(&logs_root)
            .await
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        let root_list_current = self
            .aux_bundles
            .as_ref()
            .is_some_and(|aux| aux.logs_root == logs_root && aux.modified == logs_modified);
        if !root_list_current {
            // Session dirs changed (or first sweep): rebuild the ROOT LIST,
            // carrying over per-root state so unchanged roots keep their
            // enumeration.
            let mut previous: HashMap<PathBuf, CodexAuxTraceRoot> = self
                .aux_bundles
                .take()
                .map(|aux| {
                    aux.roots
                        .into_iter()
                        .map(|root| (root.trace_root.clone(), root))
                        .collect()
                })
                .unwrap_or_default();
            let mut roots = Vec::new();
            if let Ok(mut sessions) = tokio::fs::read_dir(&logs_root).await {
                while let Ok(Some(entry)) = sessions.next_entry().await {
                    let file_type = match entry.file_type().await {
                        Ok(file_type) => file_type,
                        Err(_) => continue,
                    };
                    if !file_type.is_dir() {
                        continue;
                    }
                    let trace_root = entry.path().join("model-request-traces");
                    if trace_root == root {
                        continue;
                    }
                    roots.push(previous.remove(&trace_root).unwrap_or(CodexAuxTraceRoot {
                        trace_root,
                        modified: None,
                        bundle_dirs: Vec::new(),
                    }));
                }
            }
            self.aux_bundles = Some(CodexAuxBundleDirs {
                logs_root,
                modified: logs_modified,
                roots,
                last_probe: None,
            });
        }

        if let Some(aux) = self.aux_bundles.as_mut() {
            let now = std::time::Instant::now();
            if aux_probe_due(aux.last_probe, !root_list_current, now) {
                for aux_root in aux.roots.iter_mut() {
                    // One stat per known root: absent stays absent cheaply;
                    // a trace root (or bundle inside it) created after the
                    // sweep moves the mtime and re-enumerates just that
                    // root.
                    let modified = tokio::fs::metadata(&aux_root.trace_root)
                        .await
                        .ok()
                        .and_then(|metadata| metadata.modified().ok());
                    if modified != aux_root.modified {
                        aux_root.bundle_dirs.clear();
                        let mut root_seen = HashSet::new();
                        collect_codex_bundle_dirs_in(
                            &aux_root.trace_root,
                            Some(thread_id_present),
                            false,
                            &mut aux_root.bundle_dirs,
                            &mut root_seen,
                        )
                        .await?;
                        aux_root.modified = modified;
                    }
                }
                aux.last_probe = Some(now);
            }
            for aux_root in &aux.roots {
                for bundle_dir in &aux_root.bundle_dirs {
                    if seen.insert(bundle_dir.clone()) {
                        bundle_dirs.push(bundle_dir.clone());
                    }
                }
            }
        }
        Ok(bundle_dirs)
    }

    /// Refresh, then snapshot ONLY the newest request (one chain resolution
    /// instead of the historical resolve-all-R-then-`.last()`, which was
    /// O(R²) file reads per call).
    pub(crate) async fn latest_snapshot(
        &mut self,
        root: &Path,
        thread_id: Option<&str>,
    ) -> Result<CodexRequestPayloadSnapshot, CallerError> {
        self.refresh(root, thread_id).await?;
        let request_index = self.index.requests.len() as u64;
        let Self {
            index,
            resolved_chain,
            generation,
            ..
        } = self;
        let Some(request_ref) = index.requests.last() else {
            return Err(CallerError::ExternalAgent(format!(
                "no Codex inference request payload found in {}",
                root.display()
            )));
        };
        codex_context_payload_snapshot(
            index,
            request_ref,
            request_index,
            resolved_chain,
            *generation,
        )
        .await
    }

    /// Refresh, then snapshot every request not in `seen_request_ids`, in
    /// request order. Resolving in ascending order lets each new request
    /// extend the previous one's cached chain, so a poll that finds k new
    /// requests reads O(k) payload files instead of O(k · chain length).
    pub(crate) async fn snapshots_excluding(
        &mut self,
        root: &Path,
        thread_id: Option<&str>,
        seen_request_ids: &HashSet<String>,
    ) -> Result<Vec<CodexRequestPayloadSnapshot>, CallerError> {
        self.refresh(root, thread_id).await?;
        let Self {
            index,
            resolved_chain,
            generation,
            ..
        } = self;
        let mut snapshots = Vec::new();
        for (idx, request_ref) in index.requests.iter().enumerate() {
            if seen_request_ids.contains(&codex_request_id(request_ref)) {
                continue;
            }
            snapshots.push(
                codex_context_payload_snapshot(
                    index,
                    request_ref,
                    idx as u64 + 1,
                    resolved_chain,
                    *generation,
                )
                .await?,
            );
        }
        Ok(snapshots)
    }
}

/// Outcome of one append read against a cursor.
enum TraceTailRead {
    /// New consumable content: the text to fold, the bytes consumed past the
    /// cursor, the new trailing verification window, the consumed bytes that
    /// extend the head-window hash, and whether the region ended without a
    /// newline.
    Appended {
        text: String,
        consumed: u64,
        tail: Vec<u8>,
        head_extension: Vec<u8>,
        ends_mid_line: bool,
    },
    /// Nothing consumable yet (partial flush, unreadable, or a non-UTF-8
    /// tail): keep the cursor and retry next poll. The historical full scan
    /// skipped a non-UTF-8 file wholesale; not advancing lands in the same
    /// place.
    Pending,
    /// The bytes already consumed no longer match the cursor's evidence
    /// (head-window hash or pre-cursor tail window) — the file was rewritten
    /// (e.g. recreated shorter and regrown past the cursor between polls).
    Rewritten,
}

/// Read the consumable content appended to `path` past `cursor`, verifying
/// the cursor's head-window hash and trailing window first, and clamping
/// the read to the caller's stat snapshot (`stat_len`) so the recorded
/// mtime stays paired with the consumed length.
async fn read_trace_tail(
    path: &Path,
    cursor: &CodexTraceFileCursor,
    stat_len: u64,
) -> TraceTailRead {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let overlap = cursor.tail.len();
    let seek_to = cursor.bytes - overlap as u64;
    let Ok(file) = tokio::fs::File::open(path).await else {
        return TraceTailRead::Pending;
    };
    let mut file = file;

    // Head window: the first `head_len` bytes must still hash to the
    // cursor's value — the suffix window alone cannot prove prefix identity
    // (trace lines end in the timestamp field, which an equal-length regrow
    // can preserve).
    if cursor.head_len > 0 {
        let mut head = Vec::with_capacity(cursor.head_len as usize);
        if (&mut file)
            .take(cursor.head_len)
            .read_to_end(&mut head)
            .await
            .is_err()
        {
            return TraceTailRead::Pending;
        }
        if (head.len() as u64) < cursor.head_len {
            return TraceTailRead::Rewritten;
        }
        if fnv_extend(FNV_OFFSET, &head) != cursor.head_hash {
            return TraceTailRead::Rewritten;
        }
    }

    if file.seek(std::io::SeekFrom::Start(seek_to)).await.is_err() {
        return TraceTailRead::Pending;
    }
    let mut buf = Vec::new();
    if (&mut file)
        .take(stat_len - seek_to)
        .read_to_end(&mut buf)
        .await
        .is_err()
    {
        return TraceTailRead::Pending;
    }
    if buf.len() < overlap {
        return TraceTailRead::Rewritten;
    }
    if buf[..overlap] != cursor.tail[..] {
        return TraceTailRead::Rewritten;
    }

    let mut new = &buf[overlap..];
    // A previously consumed unterminated JSON tail was folded as one
    // complete line; when its newline finally lands, swallow it without
    // counting a line so order indices match a from-scratch enumerate.
    let mut skipped_newline = 0usize;
    if cursor.mid_line {
        if let Some((b'\n', rest)) = new.split_first() {
            new = rest;
            skipped_newline = 1;
        }
    }
    let consumed_new = consumable_jsonl_prefix(new).unwrap_or(0);
    if consumed_new == 0 && skipped_newline == 0 {
        return TraceTailRead::Pending;
    }
    let region = &new[..consumed_new];
    let ends_mid_line = consumed_new > 0 && region.last() != Some(&b'\n');
    let Ok(text) = std::str::from_utf8(region) else {
        return TraceTailRead::Pending;
    };
    let consumed_in_buf = overlap + skipped_newline + consumed_new;
    let window_start = consumed_in_buf.saturating_sub(TRACE_CURSOR_TAIL_WINDOW);
    // Consumed bytes that extend the head-window hash: contiguous from the
    // cursor while coverage is below TRACE_CURSOR_HEAD_WINDOW, empty once
    // the window is full.
    let head_room = TRACE_CURSOR_HEAD_WINDOW.saturating_sub(cursor.head_len) as usize;
    let extension_bytes = &buf[overlap..consumed_in_buf];
    let head_extension = extension_bytes[..extension_bytes.len().min(head_room)].to_vec();
    TraceTailRead::Appended {
        text: text.to_string(),
        consumed: (skipped_newline + consumed_new) as u64,
        tail: buf[window_start..consumed_in_buf].to_vec(),
        head_extension,
        ends_mid_line,
    }
}

/// The byte length of the foldable JSONL prefix of `buf`: every complete
/// (newline-terminated) line, plus an unterminated final line iff it already
/// parses as a complete JSON value. Event lines are JSON objects and no
/// strict prefix of a JSON object parses, so a parsing tail is a whole event
/// whose newline just hasn't landed — or a writer that never terminates its
/// final line, which the historical full re-scan accepted. `None` when
/// nothing is consumable yet. (A sync twin lives in `lineage_ledger.rs` for
/// the session-log fold.)
fn consumable_jsonl_prefix(buf: &[u8]) -> Option<usize> {
    let complete = buf
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|pos| pos + 1)
        .unwrap_or(0);
    let tail = &buf[complete..];
    let consumed = if !tail.is_empty() && serde_json::from_slice::<serde_json::Value>(tail).is_ok()
    {
        buf.len()
    } else {
        complete
    };
    (consumed > 0).then_some(consumed)
}

/// Fold trace lines into the index — the one parse loop shared by full
/// rebuilds (cursor at zero) and incremental tail reads. `first_line_idx`
/// keeps `order.1` identical to what a from-scratch enumerate would assign.
/// Returns the next line index.
fn fold_codex_trace_lines(
    index: &mut CodexTraceIndex,
    bundle_dir: &Path,
    thread_id: Option<&str>,
    text: &str,
    first_line_idx: u64,
) -> u64 {
    let mut line_idx = first_line_idx;
    for line in text.lines() {
        let this_idx = line_idx;
        line_idx += 1;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(candidate) = codex_inference_request_ref(bundle_dir, &event, this_idx) {
            if thread_id
                .zip(candidate.thread_id.as_deref())
                .map(|(expected, actual)| expected != actual)
                .unwrap_or(false)
            {
                continue;
            }
            index
                .requests_by_call
                .insert(codex_trace_call_key(&candidate), candidate.clone());
            index.requests.push(candidate);
            continue;
        }
        if let Some(response) = codex_inference_response_ref(bundle_dir, &event) {
            index
                .responses_by_id
                .insert(response.response_id.clone(), response);
        }
    }
    line_idx
}

/// Enumerate the bundle dirs directly under one trace root, honoring the
/// thread-name filter. The `primary` root must be readable (its failure is
/// the caller's error); auxiliary roots that fail to read are skipped,
/// matching the historical full-scan behavior.
async fn collect_codex_bundle_dirs_in(
    trace_root: &Path,
    thread_id: Option<&str>,
    primary: bool,
    bundle_dirs: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), CallerError> {
    let mut dirs = match tokio::fs::read_dir(trace_root).await {
        Ok(dirs) => dirs,
        Err(e) if primary => {
            return Err(CallerError::ExternalAgent(format!(
                "read Codex request trace root {}: {e}",
                trace_root.display()
            )));
        }
        Err(_) => return Ok(()),
    };
    while let Some(entry) = dirs
        .next_entry()
        .await
        .map_err(|e| CallerError::ExternalAgent(format!("read Codex request trace entry: {e}")))?
    {
        let file_type = match entry.file_type().await {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if !file_type.is_dir() {
            continue;
        }
        let bundle_dir = entry.path();
        if let Some(thread_id) = thread_id {
            let name = bundle_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !name.contains(thread_id) {
                continue;
            }
        }
        if seen.insert(bundle_dir.clone()) {
            bundle_dirs.push(bundle_dir);
        }
    }
    Ok(())
}

/// True when the cached resolved chain may serve resolutions against the
/// current index: it is complete; or the index has not changed since it was
/// built (nothing new could have resolved its tail — which also keeps a
/// cycle-truncated chain, whose repeated id is resolvable by construction,
/// from re-walking on every snapshot); or its unresolved tail is STILL
/// unresolvable. A tail that became resolvable (the response/request events
/// arrived after the cache was built) must not be served — the caller
/// re-walks so the newly available history is included.
fn codex_resolved_chain_current(
    index: &CodexTraceIndex,
    cached: &CodexResolvedChain,
    generation: u64,
) -> bool {
    if cached.generation == generation {
        return true;
    }
    match cached.unresolved_previous_response_id.as_deref() {
        None => true,
        Some(response_id) => match index.responses_by_id.get(response_id) {
            None => true,
            Some(response_ref) => {
                !index
                    .requests_by_call
                    .contains_key(&codex_trace_call_key_parts(
                        &response_ref.bundle_dir,
                        &response_ref.inference_call_id,
                    ))
            }
        },
    }
}

pub(crate) fn read_codex_trace_index_sync(
    root: &Path,
    thread_id: Option<&str>,
) -> Result<CodexTraceIndex, CallerError> {
    let bundle_dirs = collect_codex_trace_bundle_dirs_sync(root, thread_id)?;
    let mut requests = Vec::new();
    let mut requests_by_call = HashMap::new();
    let mut responses_by_id = HashMap::new();

    for bundle_dir in bundle_dirs {
        let trace_path = bundle_dir.join("trace.jsonl");
        let contents = match std::fs::read_to_string(&trace_path) {
            Ok(contents) => contents,
            Err(_) => continue,
        };

        for (line_idx, line) in contents.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let Some(candidate) =
                codex_inference_request_ref(&bundle_dir, &event, line_idx as u64)
            {
                if thread_id
                    .zip(candidate.thread_id.as_deref())
                    .map(|(expected, actual)| expected != actual)
                    .unwrap_or(false)
                {
                    continue;
                }
                requests_by_call.insert(codex_trace_call_key(&candidate), candidate.clone());
                requests.push(candidate);
                continue;
            }
            if let Some(response) = codex_inference_response_ref(&bundle_dir, &event) {
                responses_by_id.insert(response.response_id.clone(), response);
            }
        }
    }

    Ok(CodexTraceIndex {
        requests,
        requests_by_call,
        responses_by_id,
    })
}

pub(crate) fn collect_codex_trace_bundle_dirs_sync(
    root: &Path,
    thread_id: Option<&str>,
) -> Result<Vec<PathBuf>, CallerError> {
    let entries = std::fs::read_dir(root).map_err(|e| {
        CallerError::ExternalAgent(format!(
            "read Codex request trace root {}: {e}",
            root.display()
        ))
    })?;
    let mut bundle_dirs = Vec::new();
    let mut seen_bundles = HashSet::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let bundle_dir = entry.path();
        if let Some(thread_id) = thread_id {
            let name = bundle_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !name.contains(thread_id) {
                continue;
            }
        }
        if seen_bundles.insert(bundle_dir.clone()) {
            bundle_dirs.push(bundle_dir);
        }
    }

    Ok(bundle_dirs)
}

pub(crate) fn codex_logs_root_for_trace_root(root: &Path) -> Option<PathBuf> {
    if root.file_name().and_then(|name| name.to_str()) != Some("model-request-traces") {
        return None;
    }
    root.parent()?.parent().map(Path::to_path_buf)
}

pub(crate) async fn read_codex_json_payload(
    bundle_dir: &Path,
    relative_path: &str,
) -> Result<serde_json::Value, CallerError> {
    let payload_path = bundle_dir.join(relative_path);
    let contents = tokio::fs::read_to_string(&payload_path)
        .await
        .map_err(|e| {
            CallerError::ExternalAgent(format!(
                "read Codex request payload {}: {e}",
                payload_path.display()
            ))
        })?;
    serde_json::from_str::<serde_json::Value>(&contents).map_err(CallerError::Json)
}

pub(crate) fn read_codex_json_payload_sync(
    bundle_dir: &Path,
    relative_path: &str,
) -> Result<serde_json::Value, CallerError> {
    let payload_path = bundle_dir.join(relative_path);
    let contents = std::fs::read_to_string(&payload_path).map_err(|e| {
        CallerError::ExternalAgent(format!(
            "read Codex request payload {}: {e}",
            payload_path.display()
        ))
    })?;
    serde_json::from_str::<serde_json::Value>(&contents).map_err(CallerError::Json)
}

/// Resolve the full conversation behind an `openai.responses` request by
/// walking its `previous_response_id` chain — incrementally when
/// `chain_cache` holds a previously resolved prefix (the chain is
/// append-only, so only the new hops' payload files are read), from scratch
/// otherwise. The cache is updated to this request's resolution.
///
/// NOTE: [`resolve_openai_responses_context_payload_sync`] below is the
/// uncached twin for one-shot sync callers (session-catalog rehydration);
/// changes to the chain-walk or payload-stamp semantics must land in both.
pub(crate) async fn resolve_openai_responses_context_payload(
    index: &CodexTraceIndex,
    latest_ref: &CodexRequestPayloadRef,
    request_index: u64,
    latest_payload: serde_json::Value,
    chain_cache: &mut Option<CodexResolvedChain>,
    index_generation: u64,
) -> Result<serde_json::Value, CallerError> {
    let latest_call_key = codex_trace_call_key(latest_ref);
    let cache_hit = chain_cache.as_ref().is_some_and(|cached| {
        cached.call_key == latest_call_key
            && codex_resolved_chain_current(index, cached, index_generation)
    });

    let (resolved_input, unresolved_previous_response_id) = if cache_hit {
        // Unchanged latest request: reuse the cached resolution outright —
        // no chain walk, no payload reads beyond the request itself.
        let cached = chain_cache.as_ref().expect("cache hit just checked");
        (
            cached.resolved_input.clone(),
            cached.unresolved_previous_response_id.clone(),
        )
    } else {
        let mut previous_pairs = Vec::new();
        let mut cached_prefix: Option<(Vec<serde_json::Value>, Option<String>)> = None;
        let mut walk_unresolved = None;
        let mut seen_response_ids = HashSet::new();
        let mut previous_response_id =
            codex_previous_response_id(&latest_payload).map(str::to_string);

        while let Some(response_id) = previous_response_id {
            if !seen_response_ids.insert(response_id.clone()) {
                walk_unresolved = Some(response_id);
                break;
            }
            let Some(response_ref) = index.responses_by_id.get(&response_id) else {
                walk_unresolved = Some(response_id);
                break;
            };
            let request_key = codex_trace_call_key_parts(
                &response_ref.bundle_dir,
                &response_ref.inference_call_id,
            );
            if !index.requests_by_call.contains_key(&request_key) {
                walk_unresolved = Some(response_id);
                break;
            }
            if let Some(cached) = chain_cache.as_ref().filter(|cached| {
                cached.call_key == request_key
                    && codex_resolved_chain_current(index, cached, index_generation)
            }) {
                // Append-only chain: the cached resolution already contains
                // everything up to and including this request's own input;
                // only its response payload is new to this walk.
                let response_payload =
                    read_codex_json_payload(&response_ref.bundle_dir, &response_ref.relative_path)
                        .await?;
                let mut prefix = cached.resolved_input.clone();
                codex_extend_array_field(&mut prefix, &response_payload, "output_items");
                cached_prefix = Some((prefix, cached.unresolved_previous_response_id.clone()));
                break;
            }
            let request_ref = index
                .requests_by_call
                .get(&request_key)
                .expect("request ref presence just checked");
            let request_payload =
                read_codex_json_payload(&request_ref.bundle_dir, &request_ref.relative_path)
                    .await?;
            let response_payload =
                read_codex_json_payload(&response_ref.bundle_dir, &response_ref.relative_path)
                    .await?;
            previous_response_id = codex_previous_response_id(&request_payload).map(str::to_string);
            previous_pairs.push((request_payload, response_payload));
        }

        previous_pairs.reverse();
        let (mut resolved_input, unresolved) = match cached_prefix {
            Some((prefix, inherited_unresolved)) => (prefix, inherited_unresolved),
            None => (Vec::new(), walk_unresolved),
        };
        for (request_payload, response_payload) in previous_pairs {
            codex_extend_array_field(&mut resolved_input, &request_payload, "input");
            codex_extend_array_field(&mut resolved_input, &response_payload, "output_items");
        }
        codex_extend_array_field(&mut resolved_input, &latest_payload, "input");

        *chain_cache = Some(CodexResolvedChain {
            call_key: latest_call_key,
            resolved_input: resolved_input.clone(),
            unresolved_previous_response_id: unresolved.clone(),
            generation: index_generation,
        });
        (resolved_input, unresolved)
    };

    let latest_request_input_count = latest_payload
        .get("input")
        .and_then(|input| input.as_array())
        .map(Vec::len)
        .unwrap_or(0);
    let resolved_input_count = resolved_input.len();
    let mut resolved_payload = latest_payload;
    if let serde_json::Value::Object(map) = &mut resolved_payload {
        map.insert(
            "input".to_string(),
            serde_json::Value::Array(resolved_input),
        );
        map.insert(
            "_intendant_context".to_string(),
            serde_json::json!({
                "source": "codex_rollout_trace_payloads",
                "thread_id": latest_ref.thread_id.clone(),
                "request_id": codex_request_id(latest_ref),
                "request_index": request_index,
                "inference_call_id": latest_ref.inference_call_id.clone(),
                "latest_request_input_count": latest_request_input_count,
                "resolved_input_count": resolved_input_count,
                "unresolved_previous_response_id": unresolved_previous_response_id,
            }),
        );
    }

    Ok(resolved_payload)
}

/// Uncached sync twin of [`resolve_openai_responses_context_payload`], for
/// one-shot callers (session-catalog trace rehydration). Chain-walk and
/// payload-stamp changes must land in both.
pub(crate) fn resolve_openai_responses_context_payload_sync(
    index: &CodexTraceIndex,
    latest_ref: &CodexRequestPayloadRef,
    request_index: u64,
    latest_payload: serde_json::Value,
) -> Result<serde_json::Value, CallerError> {
    let mut previous_pairs = Vec::new();
    let mut unresolved_previous_response_id = None;
    let mut seen_response_ids = HashSet::new();
    let mut previous_response_id = codex_previous_response_id(&latest_payload).map(str::to_string);

    while let Some(response_id) = previous_response_id {
        if !seen_response_ids.insert(response_id.clone()) {
            unresolved_previous_response_id = Some(response_id);
            break;
        }
        let Some(response_ref) = index.responses_by_id.get(&response_id).cloned() else {
            unresolved_previous_response_id = Some(response_id);
            break;
        };
        let request_key =
            codex_trace_call_key_parts(&response_ref.bundle_dir, &response_ref.inference_call_id);
        let Some(request_ref) = index.requests_by_call.get(&request_key).cloned() else {
            unresolved_previous_response_id = Some(response_id);
            break;
        };
        let request_payload =
            read_codex_json_payload_sync(&request_ref.bundle_dir, &request_ref.relative_path)?;
        let response_payload =
            read_codex_json_payload_sync(&response_ref.bundle_dir, &response_ref.relative_path)?;
        previous_response_id = codex_previous_response_id(&request_payload).map(str::to_string);
        previous_pairs.push((request_payload, response_payload));
    }

    previous_pairs.reverse();

    let mut resolved_input = Vec::new();
    for (request_payload, response_payload) in previous_pairs {
        codex_extend_array_field(&mut resolved_input, &request_payload, "input");
        codex_extend_array_field(&mut resolved_input, &response_payload, "output_items");
    }
    codex_extend_array_field(&mut resolved_input, &latest_payload, "input");

    let latest_request_input_count = latest_payload
        .get("input")
        .and_then(|input| input.as_array())
        .map(Vec::len)
        .unwrap_or(0);
    let resolved_input_count = resolved_input.len();
    let mut resolved_payload = latest_payload;
    if let serde_json::Value::Object(map) = &mut resolved_payload {
        map.insert(
            "input".to_string(),
            serde_json::Value::Array(resolved_input),
        );
        map.insert(
            "_intendant_context".to_string(),
            serde_json::json!({
                "source": "codex_rollout_trace_payloads",
                "thread_id": latest_ref.thread_id.clone(),
                "request_id": codex_request_id(latest_ref),
                "request_index": request_index,
                "inference_call_id": latest_ref.inference_call_id.clone(),
                "latest_request_input_count": latest_request_input_count,
                "resolved_input_count": resolved_input_count,
                "unresolved_previous_response_id": unresolved_previous_response_id,
            }),
        );
    }

    Ok(resolved_payload)
}

pub(crate) fn codex_previous_response_id(payload: &serde_json::Value) -> Option<&str> {
    payload
        .get("previous_response_id")
        .and_then(|value| value.as_str())
}

pub(crate) fn codex_extend_array_field(
    target: &mut Vec<serde_json::Value>,
    payload: &serde_json::Value,
    field: &str,
) {
    if let Some(items) = payload.get(field).and_then(|value| value.as_array()) {
        target.extend(items.iter().cloned());
    }
}

pub(crate) fn codex_trace_call_key(request: &CodexRequestPayloadRef) -> String {
    codex_trace_call_key_parts(&request.bundle_dir, &request.inference_call_id)
}

pub(crate) fn codex_trace_call_key_parts(bundle_dir: &Path, inference_call_id: &str) -> String {
    format!("{}::{inference_call_id}", bundle_dir.display())
}

pub(crate) fn codex_inference_request_ref(
    bundle_dir: &Path,
    event: &serde_json::Value,
    line_idx: u64,
) -> Option<CodexRequestPayloadRef> {
    // Codex trace schema v1 writes the event kind under `payload.type`.
    // Older traces wrapped the same payload in `{ type: "event_msg", ... }`;
    // both shapes are intentionally accepted here.
    let payload = event.get("payload")?;
    if payload.get("type").and_then(|v| v.as_str()) != Some("inference_started") {
        return None;
    }
    let request_payload = payload.get("request_payload")?;
    if request_payload
        .get("kind")?
        .get("type")
        .and_then(|v| v.as_str())?
        != "inference_request"
    {
        return None;
    }
    let relative_path = request_payload.get("path")?.as_str()?.to_string();
    Some(CodexRequestPayloadRef {
        bundle_dir: bundle_dir.to_path_buf(),
        relative_path,
        inference_call_id: payload.get("inference_call_id")?.as_str()?.to_string(),
        thread_id: payload
            .get("thread_id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        provider_name: payload
            .get("provider_name")
            .and_then(|v| v.as_str())
            .or_else(|| {
                request_payload
                    .get("provider_name")
                    .and_then(|v| v.as_str())
            })
            .map(ToString::to_string),
        order: (
            event
                .get("wall_time_unix_ms")
                .and_then(|v| v.as_i64())
                .or_else(|| event.get("ts").and_then(|v| v.as_i64()))
                .unwrap_or(0),
            line_idx,
        ),
    })
}

pub(crate) fn codex_inference_response_ref(
    bundle_dir: &Path,
    event: &serde_json::Value,
) -> Option<CodexResponsePayloadRef> {
    let payload = event.get("payload")?;
    if payload.get("type").and_then(|v| v.as_str()) != Some("inference_completed") {
        return None;
    }
    let response_payload = payload.get("response_payload")?;
    if response_payload
        .get("kind")?
        .get("type")
        .and_then(|v| v.as_str())?
        != "inference_response"
    {
        return None;
    }
    Some(CodexResponsePayloadRef {
        bundle_dir: bundle_dir.to_path_buf(),
        relative_path: response_payload.get("path")?.as_str()?.to_string(),
        inference_call_id: payload.get("inference_call_id")?.as_str()?.to_string(),
        response_id: payload.get("response_id")?.as_str()?.to_string(),
    })
}

pub(crate) fn codex_request_format(provider_name: Option<&str>) -> String {
    let normalized = provider_name.map(|provider| provider.to_ascii_lowercase());
    match normalized.as_deref() {
        Some("openai") => "openai.responses.request.v1".to_string(),
        Some("anthropic") => "anthropic.messages.request.v1".to_string(),
        Some("gemini") => "gemini.generate-content.request.v1".to_string(),
        Some(provider) => format!("codex.{}.inference_request_payload.v1", provider),
        None => "codex.inference_request_payload.v1".to_string(),
    }
}

pub(crate) fn first_u64_at(value: &serde_json::Value, paths: &[&str]) -> Option<u64> {
    paths
        .iter()
        .find_map(|path| value.pointer(path).and_then(|v| v.as_u64()))
}

pub(crate) fn codex_usage_bucket<'a>(
    value: &'a serde_json::Value,
    names: &[&str],
) -> Option<&'a serde_json::Value> {
    for name in names {
        if let Some(v) = value.get(*name) {
            return Some(v);
        }
        if let Some(info) = value.get("info") {
            if let Some(v) = info.get(*name) {
                return Some(v);
            }
        }
    }
    None
}

pub(crate) fn codex_usage_total_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(
        value,
        &[
            "/last/totalTokens",
            "/last/total_tokens",
            "/last_token_usage/totalTokens",
            "/last_token_usage/total_tokens",
            "/total/totalTokens",
            "/total/total_tokens",
            "/total_token_usage/totalTokens",
            "/total_token_usage/total_tokens",
            "/info/last/totalTokens",
            "/info/last/total_tokens",
            "/info/last_token_usage/totalTokens",
            "/info/last_token_usage/total_tokens",
            "/info/total/totalTokens",
            "/info/total/total_tokens",
            "/info/total_token_usage/totalTokens",
            "/info/total_token_usage/total_tokens",
            "/totalTokens",
            "/total_tokens",
        ],
    )
}

pub(crate) fn codex_usage_component_tokens(value: &serde_json::Value) -> u64 {
    first_u64_at(value, &["/inputTokens", "/input_tokens"])
        .unwrap_or(0)
        .saturating_add(
            first_u64_at(value, &["/cachedInputTokens", "/cached_input_tokens"]).unwrap_or(0),
        )
        .saturating_add(first_u64_at(value, &["/outputTokens", "/output_tokens"]).unwrap_or(0))
        .saturating_add(
            first_u64_at(
                value,
                &["/reasoningOutputTokens", "/reasoning_output_tokens"],
            )
            .unwrap_or(0),
        )
}

pub(crate) fn codex_usage_token_count_kind(
    value: &serde_json::Value,
) -> Option<AgentContextTokenCountKind> {
    if let Some(last) = codex_usage_bucket(value, &["last", "last_token_usage"]) {
        let total = first_u64_at(last, &["/totalTokens", "/total_tokens"])?;
        return Some(if total > 0 && codex_usage_component_tokens(last) > 0 {
            AgentContextTokenCountKind::BackendReported
        } else {
            AgentContextTokenCountKind::LocalEstimate
        });
    }

    let total = first_u64_at(value, &["/totalTokens", "/total_tokens"])?;
    Some(if total > 0 && codex_usage_component_tokens(value) > 0 {
        AgentContextTokenCountKind::BackendReported
    } else {
        AgentContextTokenCountKind::Unknown
    })
}

pub(crate) fn codex_usage_context_window(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(
        value,
        &[
            "/modelContextWindow",
            "/model_context_window",
            "/contextWindow",
            "/context_window",
            "/info/modelContextWindow",
            "/info/model_context_window",
            "/info/contextWindow",
            "/info/context_window",
        ],
    )
}

pub(crate) fn codex_usage_hard_context_window(value: &serde_json::Value) -> Option<u64> {
    let hard_context_window = first_u64_at(
        value,
        &[
            "/modelHardContextWindow",
            "/model_hard_context_window",
            "/hardContextWindow",
            "/hard_context_window",
            "/info/modelHardContextWindow",
            "/info/model_hard_context_window",
            "/info/hardContextWindow",
            "/info/hard_context_window",
        ],
    )?;
    let context_window = codex_usage_context_window(value);
    Some(normalize_codex_hard_context_window(
        context_window,
        hard_context_window,
    ))
}

pub(crate) fn normalize_codex_hard_context_window(
    context_window: Option<u64>,
    hard_context_window: u64,
) -> u64 {
    const GPT_5_4_CODEX_SOFT_CONTEXT_WINDOW: u64 = 258_400;
    const GPT_5_4_CODEX_HARD_CONTEXT_WINDOW: u64 = 272_000;

    if context_window == Some(GPT_5_4_CODEX_SOFT_CONTEXT_WINDOW)
        && hard_context_window <= GPT_5_4_CODEX_SOFT_CONTEXT_WINDOW
    {
        GPT_5_4_CODEX_HARD_CONTEXT_WINDOW
    } else {
        hard_context_window
    }
}

pub(crate) fn codex_usage_preserving_hard_context_window(
    mut usage: serde_json::Value,
    previous: Option<&serde_json::Value>,
) -> serde_json::Value {
    let Some(previous_hard) = previous.and_then(codex_usage_hard_context_window) else {
        return usage;
    };
    if previous_hard == 0 {
        return usage;
    }

    let context_window = codex_usage_context_window(&usage);
    let should_preserve = match codex_usage_hard_context_window(&usage) {
        Some(current_hard) if current_hard > 0 => context_window.is_some_and(|context_window| {
            current_hard <= context_window && previous_hard > current_hard
        }),
        _ => true,
    };
    if !should_preserve {
        return usage;
    }

    if let Some(object) = usage.as_object_mut() {
        object.insert(
            "model_hard_context_window".to_string(),
            serde_json::Value::from(previous_hard),
        );
    }
    usage
}

pub(crate) fn codex_context_pressure_floor_from_usage(
    usage: &serde_json::Value,
) -> Option<CodexContextPressureFloor> {
    if codex_usage_token_count_kind(usage) != Some(AgentContextTokenCountKind::BackendReported) {
        return None;
    }
    let token_count = codex_usage_total_tokens(usage)?;
    let context_window = codex_usage_context_window(usage)?;
    if context_window == 0 || token_count < context_window {
        return None;
    }
    Some(CodexContextPressureFloor {
        token_count,
        context_window,
        hard_context_window: codex_usage_hard_context_window(usage),
    })
}

pub(crate) fn codex_pressure_floor_applies(
    usage: Option<&serde_json::Value>,
    floor: CodexContextPressureFloor,
) -> bool {
    usage
        .and_then(codex_usage_context_window)
        .is_none_or(|context_window| context_window == floor.context_window)
}

pub(crate) fn codex_pressure_aware_usage_fields(
    usage: Option<&serde_json::Value>,
    pressure_floor: Option<CodexContextPressureFloor>,
) -> (
    Option<u64>,
    Option<AgentContextTokenCountKind>,
    Option<u64>,
    Option<u64>,
) {
    let mut token_count = usage.and_then(codex_usage_total_tokens);
    let mut token_count_kind = usage.and_then(codex_usage_token_count_kind);
    let mut context_window = usage.and_then(codex_usage_context_window);
    let mut hard_context_window = usage.and_then(codex_usage_hard_context_window);

    let Some(floor) = pressure_floor else {
        return (
            token_count,
            token_count_kind,
            context_window,
            hard_context_window,
        );
    };
    if !codex_pressure_floor_applies(usage, floor) {
        return (
            token_count,
            token_count_kind,
            context_window,
            hard_context_window,
        );
    }

    if context_window.is_none() {
        context_window = Some(floor.context_window);
    }
    if hard_context_window.is_none() {
        hard_context_window = floor.hard_context_window;
    }
    let should_use_floor = match (token_count, token_count_kind) {
        (Some(tokens), Some(AgentContextTokenCountKind::BackendReported)) => {
            tokens < floor.token_count
        }
        _ => true,
    };
    if should_use_floor {
        token_count = Some(floor.token_count);
        token_count_kind = Some(AgentContextTokenCountKind::BackendReported);
    }

    (
        token_count,
        token_count_kind,
        context_window,
        hard_context_window,
    )
}

pub(crate) async fn update_codex_context_pressure_floor(
    context_pressure_floor: &Arc<Mutex<Option<CodexContextPressureFloor>>>,
    usage: &serde_json::Value,
) {
    let Some(new_floor) = codex_context_pressure_floor_from_usage(usage) else {
        return;
    };
    let mut floor = context_pressure_floor.lock().await;
    match *floor {
        Some(existing)
            if existing.context_window == new_floor.context_window
                && existing.token_count >= new_floor.token_count => {}
        _ => *floor = Some(new_floor),
    }
}

pub(crate) fn codex_response_cwd(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/cwd")
        .or_else(|| value.pointer("/thread/cwd"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn codex_thread_settings_cwd(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/threadSettings/cwd")
        .or_else(|| value.pointer("/thread_settings/cwd"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn codex_paths_match(requested: &Path, actual: &str) -> bool {
    codex_path_compare_key(requested) == codex_path_compare_key(Path::new(actual))
}

pub(crate) fn codex_path_compare_key(path: &Path) -> String {
    let normalized = codex_lexically_normalize_path(path);
    let mut key = normalized.to_string_lossy().replace('\\', "/");
    while key.len() > 1 && key.ends_with('/') && !key.ends_with(":/") {
        key.pop();
    }
    key
}

pub(crate) fn codex_lexically_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn codex_usage_input_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(value, &["/inputTokens", "/input_tokens"])
}

pub(crate) fn codex_usage_output_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(value, &["/outputTokens", "/output_tokens"])
}

pub(crate) fn codex_usage_cached_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(
        value,
        &[
            "/cachedInputTokens",
            "/cached_input_tokens",
            "/cachedTokens",
            "/cached_tokens",
        ],
    )
}

pub(crate) fn codex_usage_cache_write_tokens(value: &serde_json::Value) -> Option<u64> {
    first_u64_at(
        value,
        &[
            "/cacheWriteTokens",
            "/cache_write_tokens",
            "/cacheCreationTokens",
            "/cache_creation_tokens",
            "/inputTokensDetails/cacheWriteTokens",
            "/input_tokens_details/cache_write_tokens",
        ],
    )
}

pub(crate) fn codex_usage_snapshot(
    value: &serde_json::Value,
    model: &str,
) -> Option<AgentUsageSnapshot> {
    if codex_usage_token_count_kind(value) != Some(AgentContextTokenCountKind::BackendReported) {
        return None;
    }

    let total = codex_usage_bucket(value, &["total", "total_token_usage"]).unwrap_or(value);
    let last = codex_usage_bucket(value, &["last", "last_token_usage"]);

    let prompt_tokens = codex_usage_input_tokens(total)?;
    let completion_tokens = codex_usage_output_tokens(total).unwrap_or(0);
    let cached_tokens = codex_usage_cached_tokens(total).unwrap_or(0);
    let cache_creation_tokens = codex_usage_cache_write_tokens(total).unwrap_or(0);
    let total_tokens = first_u64_at(total, &["/totalTokens", "/total_tokens"])
        .unwrap_or_else(|| prompt_tokens + completion_tokens);
    let tokens_used = last
        .and_then(|u| first_u64_at(u, &["/totalTokens", "/total_tokens"]))
        .unwrap_or(total_tokens);
    let context_window = codex_usage_context_window(value).unwrap_or(0);
    let hard_context_window = codex_usage_hard_context_window(value);
    let usage_pct = if context_window > 0 {
        tokens_used as f64 / context_window as f64 * 100.0
    } else {
        0.0
    };

    // Latest-request cache sample from the `last` bucket, for the vitals
    // hit receipt. GPT-5.6+ may report cache writes as a separate billed
    // subset of input tokens.
    let last_cache_read_tokens = last.and_then(codex_usage_cached_tokens).unwrap_or(0);
    let last_cache_creation_tokens = last.and_then(codex_usage_cache_write_tokens).unwrap_or(0);
    let last_uncached_input_tokens = last
        .and_then(codex_usage_input_tokens)
        .unwrap_or(0)
        .saturating_sub(last_cache_read_tokens.saturating_add(last_cache_creation_tokens));

    Some(AgentUsageSnapshot {
        provider: "openai".to_string(),
        model: model.to_string(),
        tokens_used,
        context_window,
        hard_context_window,
        usage_pct,
        prompt_tokens,
        completion_tokens,
        cached_tokens,
        cache_creation_tokens,
        last_cache_read_tokens,
        last_cache_creation_tokens,
        last_uncached_input_tokens,
        cache_ttl_seconds: (last_cache_creation_tokens > 0).then_some(30 * 60),
        // Attached by the notification pump from its rate-limit state.
        limits: Vec::new(),
    })
}

pub(crate) fn codex_request_item_count(payload: &serde_json::Value) -> Option<usize> {
    payload
        .get("input")
        .and_then(|v| v.as_array())
        .map(Vec::len)
}

// ---------------------------------------------------------------------------
// Reader task
// ---------------------------------------------------------------------------
