//! The context-rewind anchor catalog: rollout user turns and managed-context
//! edit records, anchor list/inspect/scan over the session rollout, compact
//! catalog serialization, outcome keys, usage extraction from rollout entries,
//! anchor matching/summaries, primer-fact pruning, and pressure bands.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RolloutUserTurn {
    pub(crate) index: u32,
    pub(crate) line: usize,
    pub(crate) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManagedContextEditBranchTarget {
    pub(crate) record_id: String,
    pub(crate) parent_thread_id: String,
    pub(crate) recovery_rollout_path: PathBuf,
    pub(crate) source_turn_count: u32,
    pub(crate) target_turn_text: String,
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

pub(crate) fn push_rollout_user_turn(turns: &mut Vec<RolloutUserTurn>, line: usize, text: String) {
    turns.push(RolloutUserTurn {
        index: turns.len().saturating_add(1) as u32,
        line,
        text,
    });
}

pub(crate) fn truncate_rollout_user_turns(turns: &mut Vec<RolloutUserTurn>, turns_to_drop: u32) {
    if turns_to_drop == 0 || turns.is_empty() {
        return;
    }
    let keep = turns.len().saturating_sub(turns_to_drop as usize);
    turns.truncate(keep);
}

pub(crate) fn managed_context_edit_record_dirs(
    log_dir: &Path,
    thread_id: &str,
    session_id: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    let mut push_dir = |path: PathBuf| {
        if !path.is_dir() {
            return;
        }
        let key = std::fs::canonicalize(&path)
            .unwrap_or_else(|_| path.clone())
            .to_string_lossy()
            .to_string();
        if seen.insert(key) {
            dirs.push(path);
        }
    };

    push_dir(log_dir.to_path_buf());
    let Some(home) = external_wrapper_index::home_from_log_dir(log_dir) else {
        return dirs;
    };

    let ids = [Some(thread_id), session_id];
    for id in ids
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        push_dir(
            crate::platform::intendant_home_in(&home)
                .join("logs")
                .join(id),
        );
        for record in external_wrapper_index::wrappers_for(&home, "codex", id) {
            push_dir(PathBuf::from(record.log_path));
        }
    }

    let logs_dir = crate::platform::intendant_home_in(&home).join("logs");
    if let Ok(entries) = std::fs::read_dir(logs_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && context_rewind::records_dir(&path).is_dir() {
                push_dir(path);
            }
        }
    }

    dirs
}

/// Rewind-record summaries for the message-edit flow, deduped across every
/// candidate dir. Listed skinny (`ContextRewindRecordSummary`): the branch
/// resolver only reads identity/linkage fields, and full records embed
/// complete fission/lineage ledger copies — deserializing those for every
/// record in ~500 candidate dirs dominated the edit action's latency.
pub(crate) fn managed_context_edit_records(
    log_dir: &Path,
    thread_id: &str,
    session_id: Option<&str>,
) -> Result<Vec<context_rewind::ContextRewindRecordSummary>, String> {
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    for dir in managed_context_edit_record_dirs(log_dir, thread_id, session_id) {
        let mut from_dir = context_rewind::list_record_summaries(&dir).map_err(|err| {
            format!(
                "failed to list managed-context rewind records in {}: {err}",
                dir.display()
            )
        })?;
        from_dir.retain(|record| {
            record.thread_id == thread_id
                || session_id
                    .is_some_and(|session_id| record.session_id.as_deref() == Some(session_id))
        });
        for record in from_dir {
            let key = format!(
                "{}\0{}\0{}",
                record.record_id,
                record.thread_id,
                record
                    .recovery_rollout_path
                    .as_ref()
                    .map(|path| path.to_string_lossy().to_string())
                    .unwrap_or_default()
            );
            if seen.insert(key) {
                records.push(record);
            }
        }
    }
    records.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(records)
}

pub(crate) fn managed_context_edit_text_matches(recorded: &str, original: Option<&str>) -> bool {
    let Some(original) = original.map(str::trim).filter(|text| !text.is_empty()) else {
        return true;
    };
    recorded.trim() == original
}

pub(crate) fn resolve_managed_context_edit_branch_target(
    log_dir: &Path,
    thread_id: &str,
    session_id: Option<&str>,
    user_turn_index: u32,
    original_text: Option<&str>,
) -> Result<Option<ManagedContextEditBranchTarget>, String> {
    if user_turn_index == 0 {
        return Ok(None);
    }
    let records = managed_context_edit_records(log_dir, thread_id, session_id)?;
    let mut text_mismatches = Vec::new();

    for record in records {
        let matches_thread = record.thread_id == thread_id
            || session_id
                .is_some_and(|session_id| record.session_id.as_deref() == Some(session_id));
        if !matches_thread {
            continue;
        }
        let Some(recovery_rollout_path) = record.recovery_rollout_path.as_deref() else {
            continue;
        };
        let turns = rollout_user_turns(recovery_rollout_path).map_err(|err| {
            format!(
                "failed to inspect archived rollout for rewind record {}: {err}",
                record.record_id
            )
        })?;
        let Some(turn) = turns.get(user_turn_index.saturating_sub(1) as usize) else {
            continue;
        };
        if !managed_context_edit_text_matches(&turn.text, original_text) {
            text_mismatches.push(record.record_id.clone());
            continue;
        }
        return Ok(Some(ManagedContextEditBranchTarget {
            record_id: record.record_id,
            parent_thread_id: record.thread_id,
            recovery_rollout_path: recovery_rollout_path.to_path_buf(),
            source_turn_count: turns.len() as u32,
            target_turn_text: turn.text.clone(),
        }));
    }

    if !text_mismatches.is_empty() {
        return Err(format!(
            "found archived managed-context rollout(s) containing user turn {}, but none matched the clicked message text; refusing to branch from an ambiguous stale edit",
            user_turn_index
        ));
    }
    Ok(None)
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ContextRewindAnchorCatalogEntry {
    pub(crate) ordinal: usize,
    pub(crate) item_id: String,
    pub(crate) first_line: usize,
    pub(crate) last_line: usize,
    pub(crate) first_item_type: String,
    pub(crate) last_item_type: String,
    /// Whether the anchor's last item was emitted by the model (assistant
    /// message, reasoning, tool *call*) rather than appended by the runtime
    /// (tool *output*, user/developer message). Model-emitted items are
    /// covered by their own response's token report; runtime-appended items
    /// are only covered by a report from a *later* model response.
    #[serde(skip_serializing)]
    pub(crate) last_item_is_model: bool,
    pub(crate) positions: Vec<&'static str>,
    pub(crate) position_hint: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) names: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) roles: Vec<String>,
    pub(crate) summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) backend_usage_at_or_after_anchor: Option<u64>,
    /// Last backend report that measured a strict prefix of this anchor
    /// (its response began at or before the anchor's first line). Real
    /// lower bound for what any cut keeping this anchor's prefix retains;
    /// char-based prefix estimates understate because they cannot see
    /// instructions or tool specs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) backend_usage_before_anchor: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rewind_only_limit_at_or_after_anchor: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recommended_rewind_limit_at_or_after_anchor: Option<u64>,
    #[serde(skip_serializing)]
    pub(crate) prefix_estimated_tokens_before_anchor: Option<u64>,
    #[serde(skip_serializing)]
    pub(crate) prefix_estimated_tokens_after_anchor: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) approx_pruned_tokens_before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) approx_pruned_tokens_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prefix_tokens_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) latest_rewind_usage_after_anchor: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) latest_rewind_limit_after_anchor: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recovery_eligible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recovery_eligible_positions: Option<Vec<&'static str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) density_eligible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) density_eligible_positions: Option<Vec<&'static str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) managed_context_recovery_start_line: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ContextRewindAnchorCompactEntry {
    ordinal: usize,
    item_id: String,
    item_type: String,
    positions: Vec<&'static str>,
    position_hint: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    names: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    roles: Vec<String>,
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    density_eligible_positions: Option<Vec<&'static str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approx_pruned_tokens_before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approx_pruned_tokens_after: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ContextRewindAnchorCatalog {
    total: usize,
    filtered_total: usize,
    offset: usize,
    limit: usize,
    next_offset: Option<usize>,
    query: Option<String>,
    include_management_tools: bool,
    include_non_recovery: bool,
    recovery_candidates_only: bool,
    density_candidates_only: bool,
    pruning_estimates_included: bool,
    anchors: Vec<ContextRewindAnchorCatalogEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ContextRewindAnchorCompactCatalog {
    catalog_format: &'static str,
    total: usize,
    filtered_total: usize,
    offset: usize,
    limit: usize,
    next_offset: Option<usize>,
    output_cap_bytes: usize,
    output_truncated: bool,
    query: Option<String>,
    include_management_tools: bool,
    include_non_recovery: bool,
    recovery_candidates_only: bool,
    density_candidates_only: bool,
    pruning_estimates_included: bool,
    /// True when this is a re-listing of the default page inside one
    /// managed-context stall: the rows are unchanged, so the model should
    /// commit instead of listing again.
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat_listing: Option<bool>,
    /// True when the eligible catalog itself is empty: no anchor remains
    /// that a rewind could legally target.
    #[serde(skip_serializing_if = "Option::is_none")]
    no_eligible_anchors: Option<bool>,
    /// Set with an empty page to say why it is empty
    /// (`no_eligible_anchors`, `query_unmatched`, `offset_past_end`).
    #[serde(skip_serializing_if = "Option::is_none")]
    empty_page_reason: Option<&'static str>,
    /// Plain-language direction for the repeat/empty cases above.
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<String>,
    anchors: Vec<ContextRewindAnchorCompactEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ContextRewindAnchorInspectItem {
    line: usize,
    item_type: String,
    item_ids: Vec<String>,
    names: Vec<String>,
    roles: Vec<String>,
    summary: String,
    anchor_span: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct ContextRewindAnchorInspection {
    rollout_path: String,
    anchor: ContextRewindAnchorCatalogEntry,
    radius: usize,
    context: Vec<ContextRewindAnchorInspectItem>,
    usage: &'static str,
}

pub(crate) const CONTEXT_REWIND_ANCHOR_LIST_DEFAULT_LIMIT: usize = 5;
pub(crate) const CONTEXT_REWIND_ANCHOR_LIST_MAX_LIMIT: usize = 10;
pub(crate) const CONTEXT_REWIND_ANCHOR_INSPECT_DEFAULT_RADIUS: usize = 2;
pub(crate) const CONTEXT_REWIND_ANCHOR_INSPECT_MAX_RADIUS: usize = 5;
pub(crate) const CONTEXT_REWIND_ANCHOR_COMPACT_SUMMARY_LIMIT: usize = 96;
pub(crate) const CONTEXT_REWIND_ANCHOR_COMPACT_TEXT_LIST_LIMIT: usize = 4;
pub(crate) const CONTEXT_REWIND_ANCHOR_COMPACT_TEXT_ITEM_LIMIT: usize = 48;
pub(crate) const CONTEXT_REWIND_ANCHOR_COMPACT_OUTPUT_MAX_BYTES: usize = 6_000;
pub(crate) const CONTEXT_REWIND_ANCHOR_SUMMARY_LIMIT: usize = 120;
pub(crate) const CONTEXT_REWIND_ANCHOR_MERGED_SUMMARY_LIMIT: usize = 160;
pub(crate) const CONTEXT_REWIND_RECOVERY_MIN_RESUME_HEADROOM_TOKENS: u64 = 8_000;
pub(crate) const CONTEXT_REWIND_PRIOR_PRIMER_FACT_LIMIT: usize = 12_000;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ContextRewindBackendUsageAtLine {
    pub(crate) line: usize,
    pub(crate) used_tokens: u64,
    pub(crate) rewind_only_limit: u64,
    /// First rollout line of the model response this report measured. The
    /// report's request input only covered items *strictly before* this
    /// line; anything at or after it (e.g. a `function_call_output` that is
    /// appended before the response's `token_count` is persisted) was not in
    /// the measured context. Defaults to `line` (covers everything before
    /// itself) when the response boundary is unknown.
    ///
    /// Consecutive model responses with no interleaved runtime item merge
    /// into one run, so this is an *under*-approximation: safe for "did this
    /// report consume item X" checks, unsafe as a prefix floor on its own.
    pub(crate) response_start_line: usize,
    /// True only for the first report after a model run began: that report
    /// measured exactly the context preceding `response_start_line`. Later
    /// reports in a merged run measured more than the run-start prefix.
    pub(crate) measures_prefix_exactly: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingContextRewindOutcome {
    key: String,
    prior_usage: Option<ContextRewindBackendUsageAtLine>,
}

pub(crate) fn context_rewind_anchor_outcome_key(
    item_id: &str,
    position: external_agent::RollbackAnchorPosition,
) -> String {
    format!("{}\0{}", position.as_str(), item_id)
}

pub(crate) fn list_context_rewind_anchors_from_rollout(
    source_rollout_path: &Path,
    params: &serde_json::Value,
) -> Result<String, String> {
    let offset = params
        .get("offset")
        .or_else(|| params.get("start_index"))
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0);
    let limit = params
        .get("limit")
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(CONTEXT_REWIND_ANCHOR_LIST_DEFAULT_LIMIT)
        .clamp(1, CONTEXT_REWIND_ANCHOR_LIST_MAX_LIMIT);
    let query = params
        .get("query")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let include_management_tools = params
        .get("include_management_tools")
        .or_else(|| params.get("includeManagementTools"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let include_non_recovery = params
        .get("include_non_recovery")
        .or_else(|| params.get("includeNonRecovery"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let recovery_candidates_only = !include_non_recovery;
    let density_candidates_only = params
        .get("density_candidates_only")
        .or_else(|| params.get("densityCandidatesOnly"))
        .or_else(|| params.get("density_mode"))
        .or_else(|| params.get("densityMode"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let reverse = params
        .get("reverse")
        .and_then(|value| value.as_bool())
        .unwrap_or_else(|| {
            params
                .get("direction")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .is_some_and(|direction| direction.eq_ignore_ascii_case("backward"))
        });
    let include_pruning_estimates = params
        .get("include_pruning_estimates")
        .or_else(|| params.get("includePruningEstimates"))
        .and_then(|value| value.as_bool())
        .unwrap_or(reverse || query.is_some());
    let compact_catalog = context_rewind_anchor_use_compact_catalog(params, include_non_recovery);

    let mut anchors = scan_context_rewind_anchor_catalog(source_rollout_path).map_err(|err| {
        format!(
            "failed to inspect rewind anchors in {}: {err}",
            source_rollout_path.display()
        )
    })?;
    let scanned_total = anchors.len();
    let trailing_listing_calls = context_rewind_trailing_listing_calls(&anchors);
    if !include_management_tools {
        anchors.retain(|anchor| !context_rewind_anchor_is_management_tool(anchor));
    }
    // Model-visible accounting must be idempotent across listing-only growth:
    // when management calls are hidden from rows they are excluded from
    // `total` too, so a recovery stall (where listings/status polls are the
    // only thread growth) re-lists with stable counts instead of a catalog
    // that grows by one per listing call.
    let total = if include_management_tools {
        scanned_total
    } else {
        anchors.len()
    };
    if recovery_candidates_only {
        anchors.retain(|anchor| anchor.recovery_eligible != Some(false));
        for anchor in &mut anchors {
            if let Some(positions) = anchor
                .recovery_eligible_positions
                .as_ref()
                .filter(|positions| !positions.is_empty())
            {
                anchor.positions = positions.clone();
                if !anchor.positions.contains(&anchor.position_hint) {
                    anchor.position_hint = anchor.positions[0];
                }
                anchor.recovery_eligible_positions = None;
            }
        }
    }
    if density_candidates_only {
        anchors.retain(|anchor| {
            anchor
                .density_eligible_positions
                .as_ref()
                .is_some_and(|positions| !positions.is_empty())
        });
        for anchor in &mut anchors {
            if let Some(positions) = anchor
                .density_eligible_positions
                .as_ref()
                .filter(|positions| !positions.is_empty())
            {
                anchor.positions = positions.clone();
                if !anchor.positions.contains(&anchor.position_hint) {
                    anchor.position_hint = anchor.positions[0];
                }
            }
        }
    }
    if reverse {
        anchors.reverse();
    }
    if let Some(query) = query.as_deref() {
        let needle = query.to_ascii_lowercase();
        anchors.retain(|anchor| context_rewind_anchor_matches_query(anchor, &needle));
    }
    let filtered_total = anchors.len();
    if compact_catalog {
        let page = anchors
            .iter()
            .skip(offset)
            .take(limit)
            .map(|anchor| context_rewind_anchor_compact_entry(anchor, include_pruning_estimates))
            .collect::<Vec<_>>();
        let next_offset = (offset.saturating_add(page.len()) < filtered_total)
            .then_some(offset.saturating_add(page.len()));
        let mut compact = ContextRewindAnchorCompactCatalog {
            catalog_format: "compact_page",
            total,
            filtered_total,
            offset,
            limit,
            next_offset,
            output_cap_bytes: CONTEXT_REWIND_ANCHOR_COMPACT_OUTPUT_MAX_BYTES,
            output_truncated: false,
            query,
            include_management_tools,
            include_non_recovery,
            recovery_candidates_only,
            density_candidates_only,
            pruning_estimates_included: include_pruning_estimates,
            repeat_listing: None,
            no_eligible_anchors: None,
            empty_page_reason: None,
            notice: None,
            anchors: page,
        };
        annotate_compact_catalog_repeats_and_dead_ends(
            &mut compact,
            trailing_listing_calls,
            reverse,
        );
        return serialize_context_rewind_anchor_compact_catalog(compact, filtered_total);
    }
    let mut page = anchors
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();
    if !include_pruning_estimates {
        for anchor in &mut page {
            anchor.approx_pruned_tokens_before = None;
            anchor.approx_pruned_tokens_after = None;
        }
    }
    let next_offset =
        (offset.saturating_add(limit) < filtered_total).then_some(offset.saturating_add(limit));
    let catalog = ContextRewindAnchorCatalog {
        total,
        filtered_total,
        offset,
        limit,
        next_offset,
        query,
        include_management_tools,
        include_non_recovery,
        recovery_candidates_only,
        density_candidates_only,
        pruning_estimates_included: include_pruning_estimates,
        anchors: page,
    };
    serde_json::to_string(&catalog).map_err(|err| err.to_string())
}

pub(crate) fn context_rewind_anchor_use_compact_catalog(
    params: &serde_json::Value,
    include_non_recovery: bool,
) -> bool {
    if include_non_recovery {
        return false;
    }
    if params
        .get("detail")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        return false;
    }
    if params
        .get("compact_catalog")
        .or_else(|| params.get("compactCatalog"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        return true;
    }
    true
}

/// Annotates a compact catalog page with anti-stall guidance, addressing the
/// two protocol dead-ends measured in the 2026-06-12 w40 bench (7 of 20
/// managed misses ended re-listing offset 0 until the recovery step limit;
/// 1 ended on a page with nothing valid to rewind to):
/// - `repeat_listing`: the default page was re-requested inside one
///   management-only stall, so the rows are unchanged and the model should
///   commit to `rewind_context` instead of listing again.
/// - empty pages say *why* they are empty and what to do instead of leaving
///   a bare page that invites another listing: an exhausted eligible catalog
///   fails loudly toward the supervisor's manual recovery path (or, for a
///   density-only listing, says to skip maintenance and continue the task).
pub(crate) fn annotate_compact_catalog_repeats_and_dead_ends(
    compact: &mut ContextRewindAnchorCompactCatalog,
    trailing_listing_calls: usize,
    reverse: bool,
) {
    let default_page_view = compact.offset == 0 && compact.query.is_none() && !reverse;
    // The scan normally already contains the in-flight listing call, so two
    // or more trailing listings mean at least one completed prior listing.
    let prior_listings = trailing_listing_calls.saturating_sub(1);
    if default_page_view && prior_listings >= 1 && !compact.anchors.is_empty() {
        compact.repeat_listing = Some(true);
        compact.notice = Some(format!(
            "repeat listing: this default page was already returned {prior_listings} time(s) in the current managed-context stall and is unchanged (management/status calls are excluded from rows and counts, so re-listing cannot surface new anchors). Do not call list_rewind_anchors again: choose one exact item_id from the rows above and call rewind_context now, or page exactly once with offset=next_offset if every visible row is unusable."
        ));
    }
    if !compact.anchors.is_empty() {
        return;
    }
    if compact.filtered_total == 0 {
        if compact.query.is_some() {
            compact.empty_page_reason = Some("query_unmatched");
            compact.notice = Some(
                "no eligible anchors match this query. Do not repeat the query: re-list once without a query to see the eligible catalog (an empty unqueried page means nothing is left to rewind to)."
                    .to_string(),
            );
        } else {
            compact.no_eligible_anchors = Some(true);
            compact.empty_page_reason = Some("no_eligible_anchors");
            compact.notice = Some(if compact.density_candidates_only {
                "no eligible density anchors remain: every remaining thread item is managed-context management/status activity or has no density-valid position. There is nothing to prune — do not call list_rewind_anchors again and do not end the session over this; skip density maintenance and continue the task normally."
                    .to_string()
            } else {
                "no eligible rewind anchors remain: every remaining thread item is managed-context management/status activity or is known to leave backend pressure at/above the rewind-only limit. Re-listing cannot surface new anchors — do not call list_rewind_anchors again. State plainly that managed-context recovery has no valid anchor and end the turn with a brief status message so the supervisor can take a manual recovery path (rewind_backout, thread restore, or operator intervention). include_non_recovery=true remains available for read-only diagnostics only."
                    .to_string()
            });
        }
    } else {
        compact.empty_page_reason = Some("offset_past_end");
        compact.notice = Some(format!(
            "offset {} is past the end of the eligible catalog ({} anchors). Every eligible row has already been returned. Do not keep paging: choose an item_id from rows already in view and call rewind_context, or re-list from offset 0 only if those rows are no longer visible.",
            compact.offset, compact.filtered_total
        ));
    }
}

pub(crate) fn serialize_context_rewind_anchor_compact_catalog(
    mut compact: ContextRewindAnchorCompactCatalog,
    filtered_total: usize,
) -> Result<String, String> {
    loop {
        let serialized = serde_json::to_string(&compact).map_err(|err| err.to_string())?;
        if serialized.len() <= CONTEXT_REWIND_ANCHOR_COMPACT_OUTPUT_MAX_BYTES
            || compact.anchors.len() <= 1
        {
            return Ok(serialized);
        }
        compact.anchors.pop();
        compact.output_truncated = true;
        compact.next_offset = (compact.offset.saturating_add(compact.anchors.len())
            < filtered_total)
            .then_some(compact.offset.saturating_add(compact.anchors.len()));
    }
}

pub(crate) fn context_rewind_anchor_compact_entry(
    anchor: &ContextRewindAnchorCatalogEntry,
    include_pruning_estimates: bool,
) -> ContextRewindAnchorCompactEntry {
    let item_type = if anchor.first_item_type == anchor.last_item_type {
        anchor.first_item_type.clone()
    } else {
        format!("{}..{}", anchor.first_item_type, anchor.last_item_type)
    };
    let mut summary = anchor.summary.clone();
    truncate_string(&mut summary, CONTEXT_REWIND_ANCHOR_COMPACT_SUMMARY_LIMIT);
    ContextRewindAnchorCompactEntry {
        ordinal: anchor.ordinal,
        item_id: anchor.item_id.clone(),
        item_type,
        positions: anchor.positions.clone(),
        position_hint: anchor.position_hint,
        names: context_rewind_anchor_compact_strings(&anchor.names),
        roles: context_rewind_anchor_compact_strings(&anchor.roles),
        summary,
        density_eligible_positions: anchor.density_eligible_positions.clone(),
        approx_pruned_tokens_before: include_pruning_estimates
            .then_some(anchor.approx_pruned_tokens_before)
            .flatten(),
        approx_pruned_tokens_after: include_pruning_estimates
            .then_some(anchor.approx_pruned_tokens_after)
            .flatten(),
    }
}

pub(crate) fn context_rewind_anchor_compact_strings(values: &[String]) -> Vec<String> {
    values
        .iter()
        .take(CONTEXT_REWIND_ANCHOR_COMPACT_TEXT_LIST_LIMIT)
        .map(|value| truncate_string_copy(value, CONTEXT_REWIND_ANCHOR_COMPACT_TEXT_ITEM_LIMIT))
        .collect()
}

pub(crate) fn inspect_context_rewind_anchor_from_rollout(
    source_rollout_path: &Path,
    params: &serde_json::Value,
) -> Result<String, String> {
    let item_id = context_rewind_anchor_item_id(params)
        .ok_or_else(|| "inspect_rewind_anchor requires anchor.item_id or item_id".to_string())?;
    let radius = params
        .get("radius")
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(CONTEXT_REWIND_ANCHOR_INSPECT_DEFAULT_RADIUS)
        .min(CONTEXT_REWIND_ANCHOR_INSPECT_MAX_RADIUS);
    let anchors = scan_context_rewind_anchor_catalog(source_rollout_path).map_err(|err| {
        format!(
            "failed to inspect rewind anchors in {}: {err}",
            source_rollout_path.display()
        )
    })?;
    let anchor = anchors
        .into_iter()
        .find(|anchor| anchor.item_id == item_id)
        .ok_or_else(|| {
            format!(
                "rollback anchor item_id `{item_id}` was not found in {}; call list_rewind_anchors to inspect valid exact anchors before retrying",
                source_rollout_path.display()
            )
        })?;
    let first_line = anchor.first_line.saturating_sub(radius).max(1);
    let last_line = anchor.last_line.saturating_add(radius);
    let file = std::fs::File::open(source_rollout_path).map_err(|err| {
        format!(
            "failed to inspect rewind anchor context in {}: {err}",
            source_rollout_path.display()
        )
    })?;
    let reader = io::BufReader::new(file);
    let mut context = Vec::new();

    for (line_index, line) in reader.lines().enumerate() {
        let line_number = line_index.saturating_add(1);
        if line_number < first_line || line_number > last_line {
            continue;
        }
        let line = line.map_err(|err| {
            format!(
                "failed to read rewind anchor context in {}: {err}",
                source_rollout_path.display()
            )
        })?;
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if entry.get("type").and_then(|value| value.as_str()) != Some("response_item") {
            continue;
        }
        let Some(payload) = entry.get("payload") else {
            continue;
        };
        let item_type = payload
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown")
            .to_string();
        let item_ids = response_item_anchor_ids(payload);
        let anchor_span = (line_number >= anchor.first_line && line_number <= anchor.last_line)
            || item_ids
                .iter()
                .any(|candidate| candidate == &anchor.item_id);
        context.push(ContextRewindAnchorInspectItem {
            line: line_number,
            item_type,
            item_ids,
            names: context_rewind_anchor_names(payload),
            roles: context_rewind_anchor_roles(payload),
            summary: context_rewind_anchor_summary(payload),
            anchor_span,
        });
    }

    let inspection = ContextRewindAnchorInspection {
        rollout_path: source_rollout_path.display().to_string(),
        anchor,
        radius,
        context,
        usage: "Use this context to decide whether the selected item_id is the intended rewind point. If so, pass only the exact item_id and position to rewind_context; otherwise inspect another anchor.",
    };
    serde_json::to_string(&inspection).map_err(|err| err.to_string())
}

/// One full pass over a rollout: the anchor catalog plus the per-anchor
/// latest-rewind-outcome map the same pass derives.
pub(crate) struct ContextRewindAnchorScan {
    pub(crate) catalog: Vec<ContextRewindAnchorCatalogEntry>,
    /// Latest observed post-rewind usage per anchor outcome key (see
    /// `context_rewind_anchor_outcome_key`) — what
    /// `latest_context_rewind_outcome_for_anchor` answers from.
    pub(crate) latest_rewind_outcomes: HashMap<String, ContextRewindBackendUsageAtLine>,
    /// Last backend `token_count` report in file order (the loop's EOF
    /// value) — what `latest_context_rewind_backend_usage_in_rollout`
    /// answers from. Carries the scan's run-tracking enrichment
    /// (`response_start_line`/`measures_prefix_exactly`); consumers read
    /// `used_tokens`/`rewind_only_limit`.
    pub(crate) latest_backend_usage: Option<ContextRewindBackendUsageAtLine>,
}

/// Cached scans keyed by the rollout's (path, len, change stamp). One
/// rewind/stall step re-derives the catalog up to ~9-14 times — resolve,
/// headroom validation (plus its outcome probes), the density variant, then
/// apply repeats all of it plus primer-facts and fission-detach prep — each
/// pass JSON-parsing every line of a multi-MB rollout.
///
/// Rollouts are NOT strictly append-only: a Codex same-thread restore
/// REWRITES the rollout in place (see `message_search/extract_codex.rs`,
/// whose cursor layer detects exactly that as `Rewritten`), so a
/// (len, mtime) fingerprint can alias a same-length rewrite inside one
/// mtime granule and serve a stale catalog into rewind anchor selection.
/// The key is therefore [`crate::platform::file_change_stamp`] — ctime /
/// ChangeTime plus dev/ino identity, the same signal the file watcher's
/// fingerprint cache uses — which the platform bumps on every in-place
/// write and which replace-by-rename cannot alias. A file with no stamp
/// (exotic filesystems) is UNCACHEABLE: every call rescans.
///
/// Slots are LRU'd so a couple of sessions rewinding concurrently don't
/// thrash each other.
const ANCHOR_SCAN_CACHE_SLOTS: usize = 4;

/// Racy-write distrust window, the file watcher's established pattern
/// (`FINGERPRINT_RACY_WINDOW_NANOS`): change stamps carry nanosecond
/// FIELDS but come from the kernel's coarse file-timestamp clock (Linux
/// jiffies ~4-10 ms, NTFS ~15 ms, FAT up to 2 s), so a same-length rewrite
/// landing in the same granule as the cached stamp is metadata-invisible —
/// proven live by the Linux CI leg, where write → scan → rewrite →
/// mtime-restore all fit in one jiffy and the cache served the old
/// catalog. A stamp younger than this window is therefore treated as no
/// signal: the scan is neither cached nor served from cache until the file
/// has been quiescent past the coarsest real granule, after which any
/// later write is guaranteed a distinct stamp.
const ANCHOR_SCAN_RACY_WINDOW_NANOS: i128 = 2_000_000_000;

/// Test hook mirroring the file watcher's `set_racy_window_for_tests`:
/// negative = use the production window. The cache is process-global, so
/// tests that override this serialize on their own lock.
#[cfg(test)]
static ANCHOR_SCAN_RACY_WINDOW_OVERRIDE_NANOS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(-1);

fn anchor_scan_racy_window_nanos() -> i128 {
    #[cfg(test)]
    {
        let override_nanos =
            ANCHOR_SCAN_RACY_WINDOW_OVERRIDE_NANOS.load(std::sync::atomic::Ordering::Relaxed);
        if override_nanos >= 0 {
            return i128::from(override_nanos);
        }
    }
    ANCHOR_SCAN_RACY_WINDOW_NANOS
}

/// Whether the stamp is old enough to trust for caching: the file's last
/// change predates now by at least the racy window, so any subsequent
/// write must land in a later clock granule and produce a distinct stamp.
/// A pre-epoch clock reads as 0 → nothing is quiescent → rescan, the safe
/// direction. The change signal (unlike mtime) cannot be backdated by
/// writers, so it is the honest quiescence referent.
fn anchor_scan_stamp_is_quiescent(stamp: &crate::platform::FileChangeStamp) -> bool {
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    stamp
        .change_signal_unix_nanos()
        .saturating_add(anchor_scan_racy_window_nanos())
        <= now_nanos
}

struct CachedAnchorScan {
    path: PathBuf,
    len: u64,
    stamp: crate::platform::FileChangeStamp,
    scan: std::sync::Arc<ContextRewindAnchorScan>,
}

static ANCHOR_SCAN_CACHE: std::sync::Mutex<Vec<CachedAnchorScan>> =
    std::sync::Mutex::new(Vec::new());

/// (len, change stamp) of the rollout; `None` stamp means no usable change
/// signal — treat as uncacheable, never as unchanged.
fn anchor_scan_fingerprint(
    path: &Path,
) -> io::Result<(u64, Option<crate::platform::FileChangeStamp>)> {
    let meta = std::fs::metadata(path)?;
    let stamp = crate::platform::file_change_stamp(path, &meta);
    Ok((meta.len(), stamp))
}

/// The shared (possibly cached) scan of `source_rollout_path`. The scan is
/// cached only when the file's (len, change-stamp) fingerprint is available
/// and identical before and after the read, so a mid-scan write can never
/// pin stale content under the newer fingerprint.
pub(crate) fn shared_context_rewind_anchor_scan(
    source_rollout_path: &Path,
) -> io::Result<std::sync::Arc<ContextRewindAnchorScan>> {
    let (len, stamp) = anchor_scan_fingerprint(source_rollout_path)?;
    // A stamp inside the racy window is no signal (see the window's doc):
    // neither served from cache nor cached.
    let stamp = stamp.filter(anchor_scan_stamp_is_quiescent);
    if let Some(stamp) = stamp {
        let mut cache = ANCHOR_SCAN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = cache.iter().position(|entry| {
            entry.len == len && entry.stamp == stamp && entry.path == source_rollout_path
        }) {
            let hit = cache.remove(index);
            let scan = std::sync::Arc::clone(&hit.scan);
            cache.insert(0, hit);
            return Ok(scan);
        }
    }
    let scan = std::sync::Arc::new(scan_context_rewind_anchor_catalog_uncached(
        source_rollout_path,
    )?);
    if let Some(stamp) = stamp {
        let unchanged = anchor_scan_fingerprint(source_rollout_path)
            .is_ok_and(|after| after == (len, Some(stamp)));
        if unchanged {
            let mut cache = ANCHOR_SCAN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|entry| entry.path != source_rollout_path);
            cache.insert(
                0,
                CachedAnchorScan {
                    path: source_rollout_path.to_path_buf(),
                    len,
                    stamp,
                    scan: std::sync::Arc::clone(&scan),
                },
            );
            cache.truncate(ANCHOR_SCAN_CACHE_SLOTS);
        }
    }
    Ok(scan)
}

pub(crate) fn scan_context_rewind_anchor_catalog(
    source_rollout_path: &Path,
) -> io::Result<Vec<ContextRewindAnchorCatalogEntry>> {
    Ok(shared_context_rewind_anchor_scan(source_rollout_path)?
        .catalog
        .clone())
}

fn scan_context_rewind_anchor_catalog_uncached(
    source_rollout_path: &Path,
) -> io::Result<ContextRewindAnchorScan> {
    let file = std::fs::File::open(source_rollout_path)?;
    let reader = io::BufReader::new(file);
    let mut anchors = Vec::<ContextRewindAnchorCatalogEntry>::new();
    let mut by_item_id = HashMap::<String, usize>::new();
    let mut backend_usage = Vec::<ContextRewindBackendUsageAtLine>::new();
    let mut pending_rewind_outcome: Option<PendingContextRewindOutcome> = None;
    let mut latest_rewind_outcomes = HashMap::<String, ContextRewindBackendUsageAtLine>::new();
    let mut latest_backend_usage = None::<ContextRewindBackendUsageAtLine>;
    let mut prefix_estimated_tokens = 0_u64;
    // Where the latest model response began (first model-emitted item of the
    // current model-item run). Token reports cover input strictly before this
    // line; see `context_rewind_usage_covers_anchor`.
    let mut current_model_response_start = None::<usize>;
    let mut previous_response_item_was_model = false;
    let mut reports_in_current_run = 0usize;
    // Effective-history replay of `thread_rolled_back` markers. Rollouts are
    // append-only, so items dropped by a prior anchored rollback remain in
    // the file; offering them as anchors would make the fork's rollback
    // (which resolves against *effective* history) fail with "anchor not
    // found in thread history". Track every response_item line, per-id
    // occurrence lines, and per-line token estimates; replay each rollback
    // marker into a dead line span; post-filter the catalog to live lines.
    // Anchor-less markers (plain N-turn `/undo` rollbacks) and
    // `thread/restore` checkpoints are not replayed — both are conservative
    // (the catalog stays as permissive as before for those paths).
    let mut dead_line_spans: Vec<(usize, usize)> = Vec::new();
    let mut id_occurrence_lines = HashMap::<String, Vec<usize>>::new();
    let mut item_tokens_by_line: Vec<(usize, u64)> = Vec::new();
    let mut managed_context_recovery_kickstart_lines: Vec<usize> = Vec::new();

    for (line_index, line) in reader.lines().enumerate() {
        let line = line?;
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let line_number = line_index.saturating_add(1);
        if let Some(mut usage) =
            context_rewind_backend_usage_from_rollout_entry(line_number, &entry)
        {
            usage.response_start_line = current_model_response_start.unwrap_or(line_number);
            usage.measures_prefix_exactly =
                current_model_response_start.is_some() && reports_in_current_run == 0;
            reports_in_current_run = reports_in_current_run.saturating_add(1);
            if let Some(pending) = pending_rewind_outcome.take() {
                latest_rewind_outcomes.insert(
                    pending.key,
                    context_rewind_worse_usage(pending.prior_usage, usage),
                );
            }
            latest_backend_usage = Some(usage);
            backend_usage.push(usage);
        }
        if let Some(key) = context_rewind_rollback_anchor_outcome_key_from_rollout_entry(&entry) {
            if let Some(pending) = pending_rewind_outcome.take() {
                if let Some(prior_usage) = pending.prior_usage {
                    latest_rewind_outcomes.insert(pending.key, prior_usage);
                }
            }
            pending_rewind_outcome = Some(PendingContextRewindOutcome {
                key,
                prior_usage: latest_backend_usage
                    .filter(|usage| line_number.saturating_sub(usage.line) <= 3),
            });
        }
        if let Some((anchor_id, position)) = context_rewind_rollback_cut_from_rollout_entry(&entry)
        {
            // Resolve the cut against the occurrences that are still live at
            // this marker (chained rollbacks accumulate spans in order).
            let live_lines: Vec<usize> = id_occurrence_lines
                .get(&anchor_id)
                .map(|lines| {
                    lines
                        .iter()
                        .copied()
                        .filter(|line| !context_rewind_line_is_dead(*line, &dead_line_spans))
                        .collect()
                })
                .unwrap_or_default();
            if let (Some(&group_first), Some(&group_last)) = (live_lines.first(), live_lines.last())
            {
                let cut_start = match position {
                    external_agent::RollbackAnchorPosition::Before => group_first,
                    external_agent::RollbackAnchorPosition::After => group_last.saturating_add(1),
                };
                if cut_start <= line_number {
                    dead_line_spans.push((cut_start, line_number));
                }
            }
        }
        if entry.get("type").and_then(|value| value.as_str()) != Some("response_item") {
            continue;
        }
        let Some(payload) = entry.get("payload") else {
            continue;
        };
        if response_item_is_managed_context_recovery_kickstart(payload) {
            managed_context_recovery_kickstart_lines.push(line_number);
        }
        let item_is_model_emitted = response_item_is_model_emitted(payload);
        if item_is_model_emitted && !previous_response_item_was_model {
            current_model_response_start = Some(line_number);
            reports_in_current_run = 0;
        }
        previous_response_item_was_model = item_is_model_emitted;
        let item_estimated_tokens = context_rewind_estimated_tokens(payload);
        let prefix_before_item = prefix_estimated_tokens;
        prefix_estimated_tokens = prefix_estimated_tokens.saturating_add(item_estimated_tokens);
        let prefix_after_item = prefix_estimated_tokens;
        item_tokens_by_line.push((line_number, item_estimated_tokens));
        let item_type = payload
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown")
            .to_string();
        let names = context_rewind_anchor_names(payload);
        let roles = context_rewind_anchor_roles(payload);
        let summary = context_rewind_anchor_summary(payload);
        for item_id in response_item_anchor_ids(payload) {
            id_occurrence_lines
                .entry(item_id.clone())
                .or_default()
                .push(line_number);
            if let Some(index) = by_item_id.get(&item_id).copied() {
                let anchor = &mut anchors[index];
                anchor.last_line = line_number;
                anchor.last_item_type = item_type.clone();
                anchor.last_item_is_model = item_is_model_emitted;
                anchor.prefix_estimated_tokens_after_anchor = Some(prefix_after_item);
                merge_string_set(&mut anchor.names, names.iter().cloned());
                merge_string_set(&mut anchor.roles, roles.iter().cloned());
                if !summary.is_empty() && !anchor.summary.contains(&summary) {
                    if !anchor.summary.is_empty() {
                        anchor.summary.push_str(" | ");
                    }
                    anchor.summary.push_str(&summary);
                    truncate_string(
                        &mut anchor.summary,
                        CONTEXT_REWIND_ANCHOR_MERGED_SUMMARY_LIMIT,
                    );
                }
                continue;
            }
            let index = anchors.len();
            by_item_id.insert(item_id.clone(), index);
            anchors.push(ContextRewindAnchorCatalogEntry {
                ordinal: index,
                item_id,
                first_line: line_number,
                last_line: line_number,
                first_item_type: item_type.clone(),
                last_item_type: item_type.clone(),
                last_item_is_model: item_is_model_emitted,
                positions: vec!["before", "after"],
                position_hint: "after",
                names: names.clone(),
                roles: roles.clone(),
                summary: summary.clone(),
                backend_usage_at_or_after_anchor: None,
                backend_usage_before_anchor: None,
                rewind_only_limit_at_or_after_anchor: None,
                recommended_rewind_limit_at_or_after_anchor: None,
                prefix_estimated_tokens_before_anchor: Some(prefix_before_item),
                prefix_estimated_tokens_after_anchor: Some(prefix_after_item),
                approx_pruned_tokens_before: None,
                approx_pruned_tokens_after: None,
                prefix_tokens_after: None,
                latest_rewind_usage_after_anchor: None,
                latest_rewind_limit_after_anchor: None,
                recovery_eligible: None,
                recovery_eligible_positions: None,
                density_eligible: None,
                density_eligible_positions: None,
                managed_context_recovery_start_line: None,
            });
        }
    }
    if let Some(pending) = pending_rewind_outcome {
        if let Some(prior_usage) = pending.prior_usage {
            latest_rewind_outcomes.insert(pending.key, prior_usage);
        }
    }

    if !dead_line_spans.is_empty() {
        // Drop anchors whose every occurrence was cut by a prior rollback —
        // they no longer exist in effective history and the fork would
        // reject them. Anchors that re-appear after the cut stay, rebased to
        // their live occurrence lines.
        anchors.retain(|anchor| {
            id_occurrence_lines
                .get(&anchor.item_id)
                .is_some_and(|lines| {
                    lines
                        .iter()
                        .any(|line| !context_rewind_line_is_dead(*line, &dead_line_spans))
                })
        });
        for (ordinal, anchor) in anchors.iter_mut().enumerate() {
            anchor.ordinal = ordinal;
            if let Some(lines) = id_occurrence_lines.get(&anchor.item_id) {
                let mut live = lines
                    .iter()
                    .copied()
                    .filter(|line| !context_rewind_line_is_dead(*line, &dead_line_spans));
                if let Some(first) = live.next() {
                    anchor.first_line = first;
                    anchor.last_line = live.next_back().unwrap_or(first);
                }
            }
        }
        // A usage report is poisoned only if its measured prefix contained
        // an item that a *later* rollback dropped: some dead item line sits
        // before the report while the marker that killed it sits at/after
        // the report. Reports measuring a purely-live prefix (e.g. taken
        // between the cut point and the marker with no dead items in
        // between, or after the rollback applied) stay valid.
        let mut dead_item_lines: Vec<(usize, usize)> = Vec::new(); // (item_line, marker_line)
        for (line, _tokens) in &item_tokens_by_line {
            if let Some((_, marker_line)) = dead_line_spans
                .iter()
                .find(|(start, end)| line >= start && line <= end)
            {
                dead_item_lines.push((*line, *marker_line));
            }
        }
        backend_usage.retain(|usage| {
            !dead_item_lines.iter().any(|(item_line, marker_line)| {
                *item_line < usage.line && *marker_line >= usage.line
            })
        });
    }
    // Recompute prefix estimates over the live item sequence so pruning
    // estimates do not count items a prior rollback already dropped.
    let mut live_running_total = 0_u64;
    let mut live_prefix_before_by_line = HashMap::<usize, u64>::new();
    let mut live_prefix_after_by_line = HashMap::<usize, u64>::new();
    for (line, tokens) in &item_tokens_by_line {
        if context_rewind_line_is_dead(*line, &dead_line_spans) {
            continue;
        }
        live_prefix_before_by_line.insert(*line, live_running_total);
        live_running_total = live_running_total.saturating_add(*tokens);
        live_prefix_after_by_line.insert(*line, live_running_total);
    }
    for anchor in &mut anchors {
        if let Some(prefix) = live_prefix_before_by_line.get(&anchor.first_line) {
            anchor.prefix_estimated_tokens_before_anchor = Some(*prefix);
        }
        if let Some(prefix) = live_prefix_after_by_line.get(&anchor.last_line) {
            anchor.prefix_estimated_tokens_after_anchor = Some(*prefix);
        }
    }
    let managed_context_recovery_start_line = managed_context_recovery_kickstart_lines
        .iter()
        .copied()
        .find(|line| !context_rewind_line_is_dead(*line, &dead_line_spans));

    let total_prefix_estimated_tokens = live_running_total;
    for anchor in &mut anchors {
        anchor.approx_pruned_tokens_before = anchor
            .prefix_estimated_tokens_before_anchor
            .map(|prefix_tokens| total_prefix_estimated_tokens.saturating_sub(prefix_tokens));
        anchor.approx_pruned_tokens_after = anchor
            .prefix_estimated_tokens_after_anchor
            .map(|prefix_tokens| total_prefix_estimated_tokens.saturating_sub(prefix_tokens));
        let in_managed_recovery_span = managed_context_recovery_start_line
            .filter(|start_line| anchor.last_line >= *start_line);
        if let Some(start_line) = in_managed_recovery_span {
            anchor.managed_context_recovery_start_line = Some(start_line);
            anchor.recovery_eligible = Some(false);
            anchor.recovery_eligible_positions = None;
        }
        // Latest report that measured a strict prefix of this anchor: either
        // it physically precedes the anchor item, or it is the exact first
        // report of a model run that began at/before the anchor. Reports
        // deeper in a merged run measured more than the run-start prefix and
        // must not be used as a prefix floor.
        anchor.backend_usage_before_anchor =
            latest_prefix_usage_before(&backend_usage, anchor.first_line)
                .map(|usage| usage.used_tokens);
        let Some(usage) = first_usage_covering_anchor(&backend_usage, anchor).copied() else {
            continue;
        };
        anchor.backend_usage_at_or_after_anchor = Some(usage.used_tokens);
        anchor.rewind_only_limit_at_or_after_anchor = Some(usage.rewind_only_limit);
        anchor.recommended_rewind_limit_at_or_after_anchor = Some(
            managed_context_density_recommended_limit(usage.rewind_only_limit),
        );
        if in_managed_recovery_span.is_some() {
            anchor.density_eligible = Some(false);
            anchor.density_eligible_positions = None;
            continue;
        }
        let backend_has_headroom =
            context_rewind_anchor_has_recovery_headroom(usage.used_tokens, usage.rewind_only_limit);
        let restore_prefix_after_has_headroom = anchor
            .prefix_estimated_tokens_after_anchor
            .is_some_and(|prefix_tokens| {
                context_rewind_anchor_has_recovery_headroom(prefix_tokens, usage.rewind_only_limit)
            });
        if !backend_has_headroom && !restore_prefix_after_has_headroom {
            anchor.prefix_tokens_after = anchor.prefix_estimated_tokens_after_anchor;
        }
        let latest_rewind_after_outcome = latest_rewind_outcomes
            .get(&context_rewind_anchor_outcome_key(
                &anchor.item_id,
                external_agent::RollbackAnchorPosition::After,
            ))
            .copied();
        let latest_rewind_after_has_headroom = latest_rewind_after_outcome.is_none_or(|outcome| {
            context_rewind_anchor_has_recovery_headroom(
                outcome.used_tokens,
                outcome.rewind_only_limit,
            )
        });
        if let Some(outcome) =
            latest_rewind_after_outcome.filter(|_| !latest_rewind_after_has_headroom)
        {
            anchor.latest_rewind_usage_after_anchor = Some(outcome.used_tokens);
            anchor.latest_rewind_limit_after_anchor = Some(outcome.rewind_only_limit);
        }
        let latest_rewind_before_outcome = latest_rewind_outcomes
            .get(&context_rewind_anchor_outcome_key(
                &anchor.item_id,
                external_agent::RollbackAnchorPosition::Before,
            ))
            .copied();
        // An anchor that already proved insufficient is not re-offered for
        // recovery — the veto is anchor-level (managed.md), not per-position:
        // recovery should move to a different anchor instead of retrying the
        // same cut point one notch harder.
        let anchor_rewind_outcome =
            match (latest_rewind_before_outcome, latest_rewind_after_outcome) {
                (Some(before), Some(after)) => {
                    Some(context_rewind_worse_usage(Some(before), after))
                }
                (before, after) => before.or(after),
            };
        let after_density_eligible = context_rewind_anchor_position_density_eligible(
            anchor,
            external_agent::RollbackAnchorPosition::After,
            latest_rewind_after_outcome,
        )
        .unwrap_or(false);
        let before_density_eligible = context_rewind_anchor_position_density_eligible(
            anchor,
            external_agent::RollbackAnchorPosition::Before,
            latest_rewind_before_outcome,
        )
        .unwrap_or(false);
        anchor.density_eligible = Some(after_density_eligible || before_density_eligible);
        let mut density_eligible_positions = Vec::new();
        if before_density_eligible {
            density_eligible_positions.push("before");
        }
        if after_density_eligible {
            density_eligible_positions.push("after");
        }
        anchor.density_eligible_positions =
            (!density_eligible_positions.is_empty()).then_some(density_eligible_positions);
        let after_recovery_eligible = context_rewind_anchor_position_recovery_eligible(
            anchor,
            external_agent::RollbackAnchorPosition::After,
            anchor_rewind_outcome,
        )
        .unwrap_or(false);
        // Offer `before` whenever `after` is not eligible by the best
        // available source. `context_rewind_anchor_position_recovery_eligible`
        // already prefers the backend-reported usage and falls back to the
        // prefix estimate, so re-checking the raw `after` estimate here would
        // let an optimistic estimate (estimates can't see instructions/tool
        // specs) overrule a backend report that says the `after` cut keeps
        // too much — suppressing the only position that can actually recover.
        let before_recovery_eligible = context_rewind_anchor_position_recovery_eligible(
            anchor,
            external_agent::RollbackAnchorPosition::Before,
            anchor_rewind_outcome,
        )
        .unwrap_or(false)
            && !after_recovery_eligible;
        anchor.position_hint = if after_recovery_eligible {
            "after"
        } else if before_recovery_eligible {
            "before"
        } else {
            "after"
        };
        anchor.recovery_eligible = Some(after_recovery_eligible || before_recovery_eligible);
        let mut recovery_eligible_positions = Vec::new();
        if before_recovery_eligible {
            recovery_eligible_positions.push("before");
        }
        if after_recovery_eligible {
            recovery_eligible_positions.push("after");
        }
        anchor.recovery_eligible_positions =
            (!recovery_eligible_positions.is_empty()).then_some(recovery_eligible_positions);
    }

    Ok(ContextRewindAnchorScan {
        catalog: anchors,
        latest_rewind_outcomes,
        latest_backend_usage,
    })
}

/// Latest post-rewind outcome for one anchor/position, from the shared scan.
/// The catalog pass already folds every `thread_rolled_back` marker into
/// `latest_rewind_outcomes`; this used to re-derive the answer with its own
/// dedicated full-file pass (two of which ran per headroom validation).
pub(crate) fn latest_context_rewind_outcome_for_anchor(
    source_rollout_path: &Path,
    requested_item_id: &str,
    position: external_agent::RollbackAnchorPosition,
) -> io::Result<Option<ContextRewindBackendUsageAtLine>> {
    let key = context_rewind_anchor_outcome_key(requested_item_id, position);
    Ok(shared_context_rewind_anchor_scan(source_rollout_path)?
        .latest_rewind_outcomes
        .get(&key)
        .copied())
}

/// Byte-counting sink: serializes into nothing, keeping only the length.
struct SerializedByteCount(usize);

impl std::io::Write for SerializedByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// chars/4 estimate of a payload's serialized size. Counts through a sink
/// writer — this runs once per response item in the catalog scan, and
/// materializing every payload with `to_vec` just to read `.len()`
/// re-allocated the entire rollout's content per scan.
pub(crate) fn context_rewind_estimated_tokens(value: &serde_json::Value) -> u64 {
    let mut counter = SerializedByteCount(0);
    let chars = match serde_json::to_writer(&mut counter, value) {
        Ok(()) => counter.0,
        Err(_) => value.to_string().len(),
    };
    std::cmp::max(1, chars.div_ceil(4) as u64)
}

pub(crate) fn context_rewind_anchor_has_recovery_headroom(
    used_tokens: u64,
    rewind_only_limit: u64,
) -> bool {
    used_tokens < rewind_only_limit
        && rewind_only_limit.saturating_sub(used_tokens)
            >= CONTEXT_REWIND_RECOVERY_MIN_RESUME_HEADROOM_TOKENS
}

pub(crate) fn context_rewind_worse_usage(
    prior_usage: Option<ContextRewindBackendUsageAtLine>,
    next_usage: ContextRewindBackendUsageAtLine,
) -> ContextRewindBackendUsageAtLine {
    let Some(prior_usage) = prior_usage else {
        return next_usage;
    };
    let prior_has_headroom = context_rewind_anchor_has_recovery_headroom(
        prior_usage.used_tokens,
        prior_usage.rewind_only_limit,
    );
    let next_has_headroom = context_rewind_anchor_has_recovery_headroom(
        next_usage.used_tokens,
        next_usage.rewind_only_limit,
    );
    match (prior_has_headroom, next_has_headroom) {
        (false, true) => prior_usage,
        (true, false) => next_usage,
        _ => {
            let prior_remaining = prior_usage
                .rewind_only_limit
                .saturating_sub(prior_usage.used_tokens);
            let next_remaining = next_usage
                .rewind_only_limit
                .saturating_sub(next_usage.used_tokens);
            if prior_remaining <= next_remaining {
                prior_usage
            } else {
                next_usage
            }
        }
    }
}

pub(crate) fn context_rewind_backend_usage_from_rollout_entry(
    line: usize,
    entry: &serde_json::Value,
) -> Option<ContextRewindBackendUsageAtLine> {
    if entry.get("type").and_then(|value| value.as_str()) != Some("event_msg") {
        return None;
    }
    let payload = entry.get("payload")?;
    if payload.get("type").and_then(|value| value.as_str()) != Some("token_count") {
        return None;
    }
    let info = payload.get("info")?;
    let rewind_only_limit = info
        .get("model_context_window")
        .or_else(|| info.get("modelContextWindow"))?
        .as_u64()?;
    if rewind_only_limit == 0 {
        return None;
    }
    let last = info
        .get("last_token_usage")
        .or_else(|| info.get("lastTokenUsage"))?;
    let used_tokens = last
        .get("total_tokens")
        .or_else(|| last.get("totalTokens"))?
        .as_u64()?;
    Some(ContextRewindBackendUsageAtLine {
        line,
        used_tokens,
        rewind_only_limit,
        response_start_line: line,
        measures_prefix_exactly: false,
    })
}

/// Whether a rollout line sits inside a span that a prior `thread_rolled_back`
/// marker removed from effective history.
pub(crate) fn context_rewind_line_is_dead(line: usize, dead_line_spans: &[(usize, usize)]) -> bool {
    dead_line_spans
        .iter()
        .any(|(start, end)| line >= *start && line <= *end)
}

/// Parse a `thread_rolled_back` marker into the anchored cut it applied:
/// the anchor item id plus the cut position. Markers without an anchor
/// (plain N-turn rollbacks) return `None` — the catalog replay treats those
/// conservatively (no dead span).
pub(crate) fn context_rewind_rollback_cut_from_rollout_entry(
    entry: &serde_json::Value,
) -> Option<(String, external_agent::RollbackAnchorPosition)> {
    if entry.get("type").and_then(|value| value.as_str()) != Some("event_msg") {
        return None;
    }
    let payload = entry.get("payload")?;
    if payload.get("type").and_then(|value| value.as_str()) != Some("thread_rolled_back") {
        return None;
    }
    let anchor = payload.get("anchor")?;
    let item_id = anchor
        .get("itemId")
        .or_else(|| anchor.get("item_id"))?
        .as_str()?
        .trim();
    if item_id.is_empty() {
        return None;
    }
    let position = anchor
        .get("position")
        .and_then(|value| value.as_str())
        .and_then(external_agent::RollbackAnchorPosition::from_str)
        .unwrap_or(external_agent::RollbackAnchorPosition::After);
    Some((item_id.to_string(), position))
}

pub(crate) fn context_rewind_rollback_anchor_outcome_key_from_rollout_entry(
    entry: &serde_json::Value,
) -> Option<String> {
    if entry.get("type").and_then(|value| value.as_str()) != Some("event_msg") {
        return None;
    }
    let payload = entry.get("payload")?;
    if payload.get("type").and_then(|value| value.as_str()) != Some("thread_rolled_back") {
        return None;
    }
    let anchor = payload.get("anchor")?;
    let item_id = anchor
        .get("itemId")
        .or_else(|| anchor.get("item_id"))?
        .as_str()?
        .trim();
    if item_id.is_empty() {
        return None;
    }
    let position = anchor
        .get("position")
        .and_then(|value| value.as_str())
        .and_then(external_agent::RollbackAnchorPosition::from_str)
        .unwrap_or(external_agent::RollbackAnchorPosition::After);
    Some(context_rewind_anchor_outcome_key(item_id, position))
}

pub(crate) fn context_rewind_anchor_matches_query(
    anchor: &ContextRewindAnchorCatalogEntry,
    needle: &str,
) -> bool {
    anchor.item_id.to_ascii_lowercase().contains(needle)
        || anchor.first_item_type.to_ascii_lowercase().contains(needle)
        || anchor.last_item_type.to_ascii_lowercase().contains(needle)
        || anchor
            .names
            .iter()
            .any(|name| name.to_ascii_lowercase().contains(needle))
        || anchor
            .roles
            .iter()
            .any(|role| role.to_ascii_lowercase().contains(needle))
        || anchor.summary.to_ascii_lowercase().contains(needle)
        || anchor.first_line.to_string() == needle
        || anchor.last_line.to_string() == needle
}

/// Managed-context machinery and supervisor status/observability calls.
/// These thread items are protocol churn, not substantive task milestones:
/// they are hidden from the default anchor catalog and excluded from its
/// accounting so a recovery stall (whose only thread growth is these calls)
/// re-lists byte-identically instead of presenting a "growing" catalog, and
/// so a status poll can never be the last "eligible" rewind candidate (the
/// 2026-06-12 bench dead-end: a density handoff whose only returned row was a
/// `get_status` anchor the handoff itself disallowed).
pub(crate) fn context_rewind_anchor_is_management_tool(
    anchor: &ContextRewindAnchorCatalogEntry,
) -> bool {
    anchor.names.iter().any(|name| {
        matches!(
            name.as_str(),
            "list_rewind_anchors"
                | "inspect_rewind_anchor"
                | "rewind_context"
                | "rewind_backout"
                | "context_rewind_anchors"
                | "context_rewind_anchor_inspect"
                | "context_rewind"
                | "context_rewind_backout"
                | "get_status"
                | "get_logs"
                | "get_pending_approval"
                | "get_pending_input"
                | "get_restart_status"
        )
    })
}

/// True when `anchor` is a `list_rewind_anchors` (or legacy alias) call.
pub(crate) fn context_rewind_anchor_is_listing_call(
    anchor: &ContextRewindAnchorCatalogEntry,
) -> bool {
    anchor.names.iter().any(|name| {
        matches!(
            name.as_str(),
            "list_rewind_anchors" | "context_rewind_anchors"
        )
    })
}

/// Number of `list_rewind_anchors` calls in the trailing management-only run
/// of the catalog scan — i.e. in the current managed-context stall, since
/// under rewind-only/density gating management tools are the only items the
/// model can append. Includes the in-flight listing call when the backend has
/// already persisted it.
pub(crate) fn context_rewind_trailing_listing_calls(
    anchors: &[ContextRewindAnchorCatalogEntry],
) -> usize {
    anchors
        .iter()
        .rev()
        .take_while(|anchor| context_rewind_anchor_is_management_tool(anchor))
        .filter(|anchor| context_rewind_anchor_is_listing_call(anchor))
        .count()
}

pub(crate) fn response_item_is_managed_context_recovery_kickstart(
    item: &serde_json::Value,
) -> bool {
    if item.get("type").and_then(|value| value.as_str()) != Some("message") {
        return false;
    }
    if item.get("role").and_then(|value| value.as_str()) != Some("user") {
        return false;
    }
    response_item_content_text(item).any(|text| text.contains("<managed_context_recovery>"))
}

/// Whether a rollout `response_item` was emitted by the model (assistant
/// message, reasoning, tool *calls*) as opposed to appended by the runtime
/// afterwards (tool *outputs*, user/developer messages). Used to track where
/// each model response begins inside the rollout line stream.
pub(crate) fn response_item_is_model_emitted(item: &serde_json::Value) -> bool {
    match item.get("type").and_then(|value| value.as_str()) {
        Some("message") => item
            .get("role")
            .and_then(|value| value.as_str())
            .is_some_and(|role| role.eq_ignore_ascii_case("assistant")),
        Some("reasoning")
        | Some("function_call")
        | Some("local_shell_call")
        | Some("custom_tool_call")
        | Some("tool_search_call")
        | Some("web_search_call")
        | Some("image_generation_call") => true,
        _ => false,
    }
}

/// Whether a backend token report actually measured the anchor's content.
///
/// A `token_count` event reports the request that produced the latest model
/// response: its input covered items strictly before that response's first
/// item, plus the response's own output (the model-emitted items). Codex
/// persists a tool's `function_call_output` *before* the corresponding
/// `token_count` line, so the report that lands right after an output never
/// measured it. Attributing such a report to the call/output group made
/// `position="after"` rewinds look like they pruned the very output they
/// keep, and suppressed the `before` position that would actually recover
/// (observed live in the context-stress harness, 2026-06-11).
pub(crate) fn context_rewind_usage_covers_anchor(
    usage: &ContextRewindBackendUsageAtLine,
    anchor: &ContextRewindAnchorCatalogEntry,
) -> bool {
    if anchor.last_item_is_model {
        // The item was part of a model response; the report for that very
        // response (the first one at/after the item) includes it.
        usage.line >= anchor.last_line
    } else {
        // Runtime-appended item (tool output, user message): only a report
        // for a *later* model response consumed it as input.
        usage.response_start_line > anchor.last_line
    }
}

/// First report satisfying [`context_rewind_usage_covers_anchor`], by binary
/// search. `backend_usage` is in file order, so `line` is strictly
/// increasing and `response_start_line` non-decreasing — both branch
/// predicates are monotone over the slice, and the catalog post-pass ran
/// this linear probe once per anchor (anchors × reports predicate
/// evaluations per scan).
fn first_usage_covering_anchor<'a>(
    backend_usage: &'a [ContextRewindBackendUsageAtLine],
    anchor: &ContextRewindAnchorCatalogEntry,
) -> Option<&'a ContextRewindBackendUsageAtLine> {
    let index = if anchor.last_item_is_model {
        backend_usage.partition_point(|usage| usage.line < anchor.last_line)
    } else {
        backend_usage.partition_point(|usage| usage.response_start_line <= anchor.last_line)
    };
    // The boundary element always satisfies the predicate when the slice is
    // ordered as documented; the filter re-checks it so a future de-sync of
    // the partition predicates degrades to "no report" instead of a wrong
    // attribution.
    backend_usage
        .get(index)
        .filter(|usage| context_rewind_usage_covers_anchor(usage, anchor))
}

/// Last report that measured a strict prefix of an anchor at `first_line`:
/// the latest with `line <= first_line`, or — later in the file — the
/// latest exact run-start report of a model run that began at/before the
/// anchor. Binary-search equivalent of the old
/// `rev().find(line <= first || (measures_prefix_exactly && response_start
/// <= first))`: matches past the run boundary are impossible (a report's
/// `line` never precedes its `response_start_line`), matches between the
/// two boundaries need the exact-run-start flag, and everything at or
/// before the line boundary matches outright — so the last overall match is
/// the last flagged report in the window, else the boundary report.
fn latest_prefix_usage_before(
    backend_usage: &[ContextRewindBackendUsageAtLine],
    first_line: usize,
) -> Option<ContextRewindBackendUsageAtLine> {
    let line_boundary = backend_usage.partition_point(|usage| usage.line <= first_line);
    let run_boundary =
        backend_usage.partition_point(|usage| usage.response_start_line <= first_line);
    backend_usage[line_boundary..run_boundary.max(line_boundary)]
        .iter()
        .rev()
        .find(|usage| usage.measures_prefix_exactly)
        .or_else(|| line_boundary.checked_sub(1).map(|i| &backend_usage[i]))
        .copied()
}

pub(crate) fn context_rewind_anchor_names(item: &serde_json::Value) -> Vec<String> {
    item.get("name")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| vec![value.to_string()])
        .unwrap_or_default()
}

pub(crate) fn context_rewind_anchor_roles(item: &serde_json::Value) -> Vec<String> {
    item.get("role")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| vec![value.to_string()])
        .unwrap_or_default()
}

pub(crate) fn context_rewind_anchor_summary(item: &serde_json::Value) -> String {
    let item_type = item
        .get("type")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");
    let mut summary = match item_type {
        "message" => response_item_content_text(item)
            .collect::<Vec<_>>()
            .join(" "),
        "function_call" | "custom_tool_call" | "local_shell_call" | "tool_search_call" => {
            let name = item
                .get("name")
                .and_then(|value| value.as_str())
                .unwrap_or("tool");
            let arguments = item
                .get("arguments")
                .or_else(|| item.get("input"))
                .and_then(|value| value.as_str())
                .unwrap_or("");
            format!("{name} {arguments}")
        }
        "function_call_output" | "custom_tool_call_output" | "tool_search_output" => item
            .get("output")
            .or_else(|| item.get("result"))
            .and_then(|value| value.as_str())
            .unwrap_or("tool output")
            .to_string(),
        _ => item_type.to_string(),
    };
    summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_string(&mut summary, CONTEXT_REWIND_ANCHOR_SUMMARY_LIMIT);
    summary
}

pub(crate) fn merge_string_set(target: &mut Vec<String>, values: impl Iterator<Item = String>) {
    for value in values {
        if !target.iter().any(|existing| existing == &value) {
            target.push(value);
        }
    }
}

pub(crate) fn truncate_string(value: &mut String, max_chars: usize) {
    if value.chars().count() <= max_chars {
        return;
    }
    *value = value.chars().take(max_chars).collect::<String>();
    value.push_str("...");
}

pub(crate) fn truncate_string_copy(value: &str, max_chars: usize) -> String {
    let mut value = value.to_string();
    truncate_string(&mut value, max_chars);
    value
}

pub(crate) fn response_item_content_text(item: &serde_json::Value) -> impl Iterator<Item = &str> {
    item.get("content")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|content| {
            content
                .get("text")
                .or_else(|| content.get("input_text"))
                .or_else(|| content.get("output_text"))
                .and_then(|value| value.as_str())
        })
}

pub(crate) fn response_item_managed_context_rewind_primer_text(
    item: &serde_json::Value,
) -> Option<String> {
    if item.get("type").and_then(|value| value.as_str()) != Some("message") {
        return None;
    }
    let text = response_item_content_text(item)
        .collect::<Vec<_>>()
        .join("\n");
    text.contains("<model_context_rewind_primer>")
        .then_some(text)
}

pub(crate) fn context_rewind_pruned_prior_primer_facts(
    source_rollout_path: &Path,
    anchor_item_id: &str,
    position: external_agent::RollbackAnchorPosition,
    request: &ExternalContextRewindRequest,
) -> io::Result<Option<String>> {
    let Some(current_primer) = request.rendered_primer(None, None) else {
        return Ok(None);
    };
    let Some(anchor) = find_context_rewind_anchor_entry(source_rollout_path, anchor_item_id)?
    else {
        return Ok(None);
    };

    let file = std::fs::File::open(source_rollout_path)?;
    let reader = io::BufReader::new(file);
    let mut prior_primers = Vec::new();
    for (line_index, line) in reader.lines().enumerate() {
        let line_number = line_index.saturating_add(1);
        let pruned_by_rewind = match position {
            external_agent::RollbackAnchorPosition::After => line_number > anchor.last_line,
            external_agent::RollbackAnchorPosition::Before => line_number >= anchor.first_line,
        };
        if !pruned_by_rewind {
            continue;
        }
        let line = line?;
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if entry.get("type").and_then(|value| value.as_str()) != Some("response_item") {
            continue;
        }
        let Some(payload) = entry.get("payload") else {
            continue;
        };
        if let Some(primer) = response_item_managed_context_rewind_primer_text(payload) {
            prior_primers.push(primer);
        }
    }

    Ok(context_rewind_unrepeated_prior_primer_facts(
        &prior_primers,
        &current_primer,
    ))
}

pub(crate) fn context_rewind_unrepeated_prior_primer_facts(
    prior_primers: &[String],
    current_primer: &str,
) -> Option<String> {
    if prior_primers.is_empty() {
        return None;
    }
    let current_normalized =
        normalize_context_rewind_fact_for_compare(current_primer).to_ascii_lowercase();
    let mut seen = HashSet::new();
    let mut out = String::new();

    for primer in prior_primers.iter().rev() {
        for line in context_rewind_prior_primer_fact_lines(primer) {
            let normalized = normalize_context_rewind_fact_for_compare(&line);
            if normalized.is_empty() {
                continue;
            }
            let normalized_lower = normalized.to_ascii_lowercase();
            if current_normalized.contains(&normalized_lower) || !seen.insert(normalized_lower) {
                continue;
            }
            let additional = line.len().saturating_add(1);
            if out.len().saturating_add(additional) > CONTEXT_REWIND_PRIOR_PRIMER_FACT_LIMIT {
                if !out.is_empty() {
                    out.push_str("...\n");
                }
                return (!out.trim().is_empty()).then(|| out.trim().to_string());
            }
            out.push_str(&line);
            out.push('\n');
        }
    }

    (!out.trim().is_empty()).then(|| out.trim().to_string())
}

pub(crate) fn context_rewind_prior_primer_fact_lines(primer: &str) -> Vec<String> {
    primer
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| !context_rewind_prior_primer_admin_line(line))
        .map(str::to_string)
        .collect()
}

pub(crate) fn context_rewind_prior_primer_admin_line(line: &str) -> bool {
    matches!(
        line,
        "<model_context_rewind_primer>"
            | "</model_context_rewind_primer>"
            | "Reason:"
            | "Record id:"
            | "Primer:"
            | "Preserve:"
            | "Discard:"
            | "Artifacts:"
            | "Next steps:"
            | "Previous managed-context primer facts not repeated above:"
    ) || line.starts_with("History after the rewind target was pruned")
        || (line.starts_with("rewind-") && line.split_whitespace().count() == 1)
}

pub(crate) fn normalize_context_rewind_fact_for_compare(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn response_item_anchor_ids(item: &serde_json::Value) -> Vec<String> {
    let mut ids = Vec::new();
    match item.get("type").and_then(|value| value.as_str()) {
        Some("message")
        | Some("reasoning")
        | Some("web_search_call")
        | Some("image_generation_call") => {
            push_json_string_id(item, &mut ids, "id");
        }
        Some("local_shell_call")
        | Some("function_call")
        | Some("tool_search_call")
        | Some("custom_tool_call") => {
            push_json_string_id(item, &mut ids, "id");
            push_json_string_id(item, &mut ids, "call_id");
            push_json_string_id(item, &mut ids, "callId");
        }
        Some("function_call_output")
        | Some("tool_search_output")
        | Some("custom_tool_call_output") => {
            push_json_string_id(item, &mut ids, "call_id");
            push_json_string_id(item, &mut ids, "callId");
        }
        _ => {}
    }
    ids
}

pub(crate) fn push_json_string_id(item: &serde_json::Value, ids: &mut Vec<String>, key: &str) {
    if let Some(id) = item
        .get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        ids.push(id.to_string());
    }
}

/// Latest backend `token_count` report in a rollout, in file order — the
/// backend's freshest usage measurement at read time. It can still be
/// stale: when no model turn ran since an immediately preceding rollback it
/// measured the pre-rollback context — recorded as-is, because nothing
/// fresher exists locally and querying the backend would add an RPC to the
/// rewind path.
///
/// Served from the shared anchor scan rather than its own file pass: the
/// only production caller is the rewind-record writer, which runs right
/// after the validate/apply chain has populated the scan cache for this
/// exact rollout, so this is a map read — no additional I/O — while a
/// dedicated pass (streaming or not) would re-read the multi-MB file the
/// burst just parsed. One pass also means one definition of "last report".
pub(crate) fn latest_context_rewind_backend_usage_in_rollout(
    source_rollout_path: &Path,
) -> io::Result<Option<ContextRewindBackendUsageAtLine>> {
    Ok(shared_context_rewind_anchor_scan(source_rollout_path)?.latest_backend_usage)
}

/// Pressure band for a usage measurement against the effective context
/// window, mirroring the live managed-context gates: `watch` starts at the
/// `MANAGED_CONTEXT_DENSITY_THRESHOLD_PCT` share of the window (via
/// [`managed_context_density_recommended_limit`], the density-handoff gate),
/// `high` at the window (the rewind-only/recovery gate), and `critical` at
/// the hard window when the snapshot knew it.
pub(crate) fn context_rewind_pressure_band(
    used_tokens: u64,
    context_window: u64,
    hard_context_window: Option<u64>,
) -> &'static str {
    if hard_context_window.is_some_and(|hard| hard > 0 && used_tokens >= hard) {
        return "critical";
    }
    if used_tokens >= context_window {
        return "high";
    }
    if used_tokens >= managed_context_density_recommended_limit(context_window) {
        return "watch";
    }
    "ok"
}

/// Context pressure observed at context-rewind record creation, derived
/// without any new backend RPC: the chronologically last backend
/// `token_count` report in the pre-rewind rollout, falling back to the
/// latest persisted session-log context snapshot (the same source the
/// managed-context preflight falls back to). Returns `(used_tokens,
/// context_window, pressure_band)`; each is `None` when that piece is
/// unavailable — e.g. all three for a rollout without usage reports and no
/// logged snapshot, or the band when the log snapshot lacks either number.
pub(crate) fn context_rewind_pressure_at_record_creation(
    source_rollout_path: &Path,
    config: &DrainConfig<'_>,
) -> (Option<u64>, Option<u64>, Option<String>) {
    match latest_context_rewind_backend_usage_in_rollout(source_rollout_path) {
        Ok(Some(usage)) => {
            let band =
                context_rewind_pressure_band(usage.used_tokens, usage.rewind_only_limit, None);
            return (
                Some(usage.used_tokens),
                Some(usage.rewind_only_limit),
                Some(band.to_string()),
            );
        }
        Ok(None) => {}
        Err(err) => slog(config.session_log, |log| {
            log.warn(&format!(
                "Could not read rollout usage for context-rewind pressure instrumentation: {err}"
            ))
        }),
    }
    let Some(snapshot) = latest_external_context_snapshot_from_log(config) else {
        return (None, None, None);
    };
    let used_tokens = external_context_snapshot_backend_token_count(&snapshot);
    let context_window = snapshot.context_window.filter(|window| *window > 0);
    let band = match (used_tokens, context_window) {
        (Some(used), Some(window)) => Some(
            context_rewind_pressure_band(used, window, snapshot.hard_context_window).to_string(),
        ),
        _ => None,
    };
    (used_tokens, context_window, band)
}
