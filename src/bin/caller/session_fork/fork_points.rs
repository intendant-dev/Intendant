//! Fork-point catalog builders for the Codex, Kimi, and native backends.
//!
//! Codex derives from the same rollout scan the managed-context rewind
//! machinery uses (`shared_context_rewind_anchor_scan` — cached, racy-write
//! quiescent) joined with the effective user-turn list; native derives from
//! the persisted `conversation.jsonl` without loading a full
//! `Conversation`. Both are read-only over the parent artifacts.

use super::*;
use crate::managed_context_ops::{
    rollout_user_turns, shared_context_rewind_anchor_scan, ContextRewindAnchorCatalogEntry,
    RolloutUserTurn,
};
use std::io;
use std::path::Path;

/// Fork points for a codex session, derived from its rollout file.
pub(crate) fn codex_fork_points(
    session_id: &str,
    backend_session_id: &str,
    rollout_path: &Path,
    query: &ForkPointQuery,
) -> io::Result<ForkPointCatalog> {
    let scan = shared_context_rewind_anchor_scan(rollout_path)?;
    let turns = rollout_user_turns(rollout_path)?;
    Ok(codex_fork_points_from_parts(
        session_id,
        backend_session_id,
        &scan.catalog,
        &turns,
        query,
    ))
}

/// Pure assembly over an anchor catalog + effective user-turn list
/// (unit-tested without a rollout file).
pub(crate) fn codex_fork_points_from_parts(
    session_id: &str,
    backend_session_id: &str,
    anchors: &[ContextRewindAnchorCatalogEntry],
    turns: &[RolloutUserTurn],
    query: &ForkPointQuery,
) -> ForkPointCatalog {
    // Sort key: file position, descending (newest history first). A
    // turn boundary "after turn i" lives where turn i+1 begins (the last
    // boundary sorts above everything).
    let mut keyed: Vec<(usize, ForkPoint)> = Vec::new();

    for (i, turn) in turns.iter().enumerate() {
        let ordinal = turn.index;
        let sort_key = turns
            .get(i + 1)
            .map(|next| next.line.saturating_sub(1))
            .unwrap_or(usize::MAX);
        keyed.push((
            sort_key,
            ForkPoint {
                id: format!("turn:{ordinal}"),
                kind: "turn-boundary",
                granularity: "turn",
                turn: Some(ordinal),
                seq: None,
                item_id: None,
                position: None,
                message_uuid: None,
                at_message_uuid: None,
                pre_compaction: false,
                preview: fork_point_preview(&turn.text),
                eligible: true,
                eligibility_reasons: Vec::new(),
                effective_cut: None,
            },
        ));
    }

    for entry in anchors {
        let recovery_eligible = entry.recovery_eligible;
        if recovery_eligible == Some(false) && !query.include_non_recovery {
            continue;
        }
        // The whole turn the anchor's first line falls inside; a vanilla
        // fork rounds down to the boundary before that turn.
        let containing_turn = turns
            .iter()
            .take_while(|turn| turn.line <= entry.first_line)
            .last()
            .map(|turn| turn.index)
            .unwrap_or(0);
        let eligible = recovery_eligible.unwrap_or(true);
        let mut reasons = Vec::new();
        if recovery_eligible == Some(false) {
            reasons.push(
                "not recovery-eligible for in-place rewind (forking is still possible)".to_string(),
            );
        }
        keyed.push((
            entry.first_line,
            ForkPoint {
                id: format!("item:{}:{}", entry.item_id, entry.position_hint),
                kind: "item-anchor",
                granularity: "item",
                turn: Some(containing_turn),
                seq: None,
                item_id: Some(entry.item_id.clone()),
                position: Some(entry.position_hint),
                message_uuid: None,
                at_message_uuid: None,
                pre_compaction: false,
                preview: fork_point_preview(&entry.summary),
                eligible,
                eligibility_reasons: reasons,
                effective_cut: Some(format!("turn:{}", containing_turn.saturating_sub(1))),
            },
        ));
    }

    // Descending file order; boundaries above item anchors at the same
    // position (the coarser, always-available choice lists first).
    keyed.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            let rank = |p: &ForkPoint| usize::from(p.kind != "turn-boundary");
            rank(&a.1).cmp(&rank(&b.1))
        })
    });
    let points: Vec<ForkPoint> = keyed.into_iter().map(|(_, point)| point).collect();

    let mut catalog = ForkPointCatalog {
        session_id: session_id.to_string(),
        source: "codex".to_string(),
        backend_session_id: Some(backend_session_id.to_string()),
        supported: true,
        unsupported_reason: None,
        notes: vec![
            "item anchors cut exactly on the managed codex binary; on the vanilla binary a fork rounds down to the annotated effective_cut turn boundary".to_string(),
            "turn-boundary points fork on any binary".to_string(),
        ],
        total: 0,
        offset: 0,
        limit: 0,
        next_offset: None,
        fork_points: Vec::new(),
    };
    page_fork_points(&mut catalog, points, query);
    catalog
}

/// Fork points for a persisted Kimi session.
///
/// Kimi 0.27 exposes a native head fork and an atomic whole-user-turn undo.
/// An anchor fork therefore composes those two source-native operations:
/// fork the current head, then undo `head_active_turns - kept_turns` on the
/// idle child before its first prompt. Only active real-user prompts count;
/// system-trigger prompts and `context.undo`-superseded revisions do not.
pub(crate) fn kimi_fork_points_from_history(
    session_id: &str,
    backend_session_id: &str,
    history: &crate::web_gateway::session_catalog::kimi_history::KimiSessionHistory,
    query: &ForkPointQuery,
) -> ForkPointCatalog {
    if crate::web_gateway::session_catalog::kimi_history::split_kimi_session_id(backend_session_id)
        .is_some_and(|(_, agent_id)| agent_id.is_some())
    {
        return ForkPointCatalog::unsupported(
            session_id,
            "kimi",
            Some(backend_session_id),
            "Kimi 0.27 cannot fork or undo one child agent independently",
        );
    }

    let Some(main) = history.selected_agent(backend_session_id) else {
        return ForkPointCatalog::unsupported(
            session_id,
            "kimi",
            Some(backend_session_id),
            "the persisted Kimi main-agent wire could not be resolved",
        );
    };
    let mut prompts = std::collections::BTreeMap::<u32, String>::new();
    for entry in &main.entries {
        if entry.get("role").and_then(serde_json::Value::as_str) != Some("user")
            || entry.get("kind").and_then(serde_json::Value::as_str) == Some("steer")
            || entry.get("superseded").and_then(serde_json::Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(turn) = entry
            .get("user_turn_index")
            .and_then(serde_json::Value::as_u64)
            .and_then(|turn| u32::try_from(turn).ok())
        else {
            continue;
        };
        let Some(text) = entry
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            continue;
        };
        prompts.insert(turn, text.to_string());
    }
    let active_turns = main.active_real_user_turns;
    let earliest_kept_turn = active_turns.saturating_sub(main.undoable_real_user_turns);
    let head_preview = main
        .entries
        .iter()
        .rev()
        .filter(|entry| entry.get("superseded").and_then(serde_json::Value::as_bool) != Some(true))
        .find_map(|entry| {
            entry
                .get("content")
                .and_then(serde_json::Value::as_str)
                .or_else(|| entry.get("stdout").and_then(serde_json::Value::as_str))
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .or(history.location.last_prompt.as_deref())
        .or(history.location.title.as_deref())
        .unwrap_or("Kimi session head");

    let mut points = vec![ForkPoint {
        id: "head".to_string(),
        kind: "head",
        granularity: "turn",
        turn: Some(active_turns),
        seq: None,
        item_id: None,
        position: None,
        message_uuid: None,
        at_message_uuid: None,
        pre_compaction: false,
        preview: fork_point_preview(head_preview),
        eligible: true,
        eligibility_reasons: Vec::new(),
        effective_cut: None,
    }];
    // A boundary keeping every active turn is the head point above. A
    // boundary keeping zero turns has no useful inherited history.
    for kept_turns in (earliest_kept_turn.max(1)..active_turns).rev() {
        let preview = prompts
            .get(&kept_turns.saturating_add(1))
            .map(String::as_str)
            .unwrap_or("next Kimi user turn");
        points.push(ForkPoint {
            id: format!("turn:{kept_turns}"),
            kind: "turn-boundary",
            granularity: "turn",
            turn: Some(kept_turns),
            seq: None,
            item_id: None,
            position: None,
            message_uuid: None,
            at_message_uuid: None,
            pre_compaction: false,
            preview: fork_point_preview(preview),
            eligible: true,
            eligibility_reasons: Vec::new(),
            effective_cut: None,
        });
    }

    let mut catalog = ForkPointCatalog {
        session_id: session_id.to_string(),
        source: "kimi".to_string(),
        backend_session_id: Some(backend_session_id.to_string()),
        supported: true,
        unsupported_reason: None,
        notes: vec![
            "head and active real-user turn-boundary anchors are exact: Intendant composes a native Kimi head fork with atomic undo on the idle child".to_string(),
            "anchors before the latest compaction/clear boundary are omitted because native undo cannot cross it; item/message and child-agent anchors are unsupported".to_string(),
            "system-trigger prompts and superseded revisions do not count toward rollback depth".to_string(),
        ],
        total: 0,
        offset: 0,
        limit: 0,
        next_offset: None,
        fork_points: Vec::new(),
    };
    page_fork_points(&mut catalog, points, query);
    catalog
}

/// Fork points for a native (intendant) session, derived from the
/// persisted `conversation.jsonl` in its log dir.
pub(crate) fn native_fork_points(
    session_id: &str,
    log_dir: &Path,
    query: &ForkPointQuery,
) -> io::Result<ForkPointCatalog> {
    let conversation_path = log_dir.join("conversation.jsonl");
    let mut catalog = ForkPointCatalog {
        session_id: session_id.to_string(),
        source: "intendant".to_string(),
        backend_session_id: None,
        supported: true,
        unsupported_reason: None,
        notes: vec![
            "round boundaries of the last persisted conversation state; a live session's unsaved tail is not reflected".to_string(),
        ],
        total: 0,
        offset: 0,
        limit: 0,
        next_offset: None,
        fork_points: Vec::new(),
    };
    if !conversation_path.exists() {
        catalog.supported = false;
        catalog.unsupported_reason =
            Some("no persisted conversation.jsonl in this session's log dir".to_string());
        return Ok(catalog);
    }

    // Minimal per-line view; the full Message struct is not needed here.
    struct Line {
        role: String,
        seq: u64,
        preview: String,
    }
    let raw = std::fs::read_to_string(&conversation_path)?;
    let mut lines: Vec<Line> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        lines.push(Line {
            role: value
                .get("role")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string(),
            seq: value
                .get("seq")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            preview: fork_point_preview(
                value
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
            ),
        });
    }

    let user_ordinals: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.role == "user")
        .map(|(i, _)| i)
        .collect();
    let round_count = user_ordinals.len() as u32;
    let mut points: Vec<ForkPoint> = Vec::new();

    if let Some(last) = lines.last() {
        let eligible = last.seq > 0;
        points.push(ForkPoint {
            id: "head".to_string(),
            kind: "head",
            granularity: "round",
            turn: Some(round_count),
            seq: Some(last.seq),
            item_id: None,
            position: None,
            message_uuid: None,
            at_message_uuid: None,
            pre_compaction: false,
            preview: format!("{}: {}", last.role, last.preview),
            eligible,
            eligibility_reasons: if eligible {
                Vec::new()
            } else {
                vec!["legacy message without a seq ordinal".to_string()]
            },
            effective_cut: None,
        });
    }

    // "Before round r" = keep everything up to the message preceding the
    // r-th user message; latest divergence first. Round 1 is skipped (a
    // fork keeping nothing has no value).
    for (round, &msg_index) in user_ordinals.iter().enumerate().skip(1).rev() {
        let round = round as u32 + 1;
        let prev = &lines[msg_index - 1];
        let eligible = prev.seq > 0;
        points.push(ForkPoint {
            id: format!("seq:{}", prev.seq),
            kind: "round",
            granularity: "round",
            turn: Some(round - 1),
            seq: Some(prev.seq),
            item_id: None,
            position: None,
            message_uuid: None,
            at_message_uuid: None,
            pre_compaction: false,
            preview: lines[msg_index].preview.clone(),
            eligible,
            eligibility_reasons: if eligible {
                Vec::new()
            } else {
                vec!["legacy message without a seq ordinal".to_string()]
            },
            effective_cut: None,
        });
    }

    page_fork_points(&mut catalog, points, query);
    Ok(catalog)
}

/// A resolved Claude Code edit target: everything each rung of the
/// pencil's in-place ladder needs (`session_supervisor/claude_edit.rs`).
/// `fork_anchor` cuts at the edited row's PARENT — the fork rung's
/// chain-slice anchor and the surgery rung's kept tail. `None` means the
/// edited row is the session's first message: the wire rung may still
/// serve it (CC's own first-message rewind, feature-gated), the
/// truncation and fork rungs refuse it.
#[derive(Debug, Clone)]
pub(crate) struct ClaudeEditAnchor {
    /// The edited user row itself — the wire rewind's `target_message_uuid`
    /// and the surgery rung's cut row.
    pub(crate) target_user_uuid: String,
    /// Chain-slice anchor at the edited row's parent, for the fork rung.
    /// `None` for a first-message edit.
    pub(crate) fork_anchor: Option<ForkAnchorSpec>,
    /// Real human user rows AFTER the target on the active chain,
    /// newest first. CC's wire rewind only accepts the CURRENT last
    /// human turn per call, so an earlier edit rewinds these first, in
    /// this order, then the target itself.
    pub(crate) later_human_rows: Vec<String>,
}

impl ClaudeEditAnchor {
    /// The wire rung's call order: every later human row newest-first,
    /// then the edited row itself.
    pub(crate) fn rewind_targets_newest_first(&self) -> Vec<String> {
        let mut targets = self.later_human_rows.clone();
        targets.push(self.target_user_uuid.clone());
        targets
    }
}

/// Resolve an edited Claude Code user message to its transcript address
/// by its exact prose: match it against the active chain's user turns,
/// refusing ambiguity or absence rather than guessing (the transcript's
/// inline fork affordance covers those cases exactly). Text stays the
/// address even though resumes now seed the live lane's
/// `user_turn_index` from the transcript
/// (`claude_user_turn_state_from_history`; `--fork-session` resumes
/// seed from the fork source via
/// `claude_user_turn_state_from_fork_source`): the seed is best-effort,
/// while prose matching addresses the chain regardless.
///
/// Only REAL human prompt rows are candidates (no meta, compact-summary,
/// sidechain, tool_result-only, or harness-injected rows): CC's own wire
/// rewind accepts ANY `type:"user"` row as a target — including
/// tool_result rows, observed live splicing mid-turn — so the daemon
/// must never offer those. `later_human_rows` mirrors CC's own
/// walk-back predicate instead (harness-injected prompts ARE real human
/// turns to CC and must be counted), minus the prose filter.
pub(crate) fn claude_edit_branch_anchor(
    transcript_path: &Path,
    original_text: &str,
) -> Result<ClaudeEditAnchor, String> {
    let wanted = original_text.trim();
    if wanted.is_empty() {
        return Err("the edited row carried no original text to locate".to_string());
    }
    let tree = shared_claude_tree_scan(transcript_path)
        .map_err(|err| format!("transcript scan failed: {err}"))?;
    let Some(leaf) = tree.active_leaf.as_deref() else {
        return Err("the transcript has no active message chain".to_string());
    };
    let on_chain: std::collections::HashSet<&str> = tree
        .ancestor_chain(leaf)
        .iter()
        .map(|node| node.uuid.as_str())
        .collect();

    let file = std::fs::File::open(transcript_path)
        .map_err(|err| format!("transcript open failed: {err}"))?;
    let mut matches: Vec<(String, Option<String>)> = Vec::new();
    // Every on-chain human user row in file order, prose-matching or not
    // — the walk-back universe the wire rung counts positions in.
    let mut human_rows: Vec<String> = Vec::new();
    for line in std::io::BufRead::lines(std::io::BufReader::new(file)) {
        let Ok(line) = line else { continue };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if obj.get("type").and_then(serde_json::Value::as_str) != Some("user")
            || obj.get("isMeta").and_then(serde_json::Value::as_bool) == Some(true)
            || obj
                .get("isCompactSummary")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            || obj.get("isSidechain").and_then(serde_json::Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(uuid) = obj.get("uuid").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !on_chain.contains(uuid) {
            continue;
        }
        let content = obj.get("message").and_then(|m| m.get("content"));
        let mut prose = String::new();
        match content {
            Some(serde_json::Value::String(text)) => prose.push_str(text),
            Some(serde_json::Value::Array(blocks)) => {
                for block in blocks {
                    if block.get("type").and_then(serde_json::Value::as_str) == Some("text") {
                        if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                            if !prose.is_empty() {
                                prose.push('\n');
                            }
                            prose.push_str(text);
                        }
                    }
                }
            }
            _ => continue,
        }
        // The rendered row the user edited had the supervision addendum
        // trimmed and injected harness lines filtered — apply the same
        // transforms so prose comparison is apples to apples.
        let prose = prose
            .split(crate::external_agent::claude_code::CLAUDE_CODE_BOOTSTRAP_ADDENDUM_MARKER)
            .next()
            .unwrap_or("")
            .trim();
        if prose.is_empty() {
            // tool_result-only content yields no prose: not a human turn.
            continue;
        }
        human_rows.push(uuid.to_string());
        if crate::external_agent::transcript_text::is_injected_external_user_text(prose) {
            // Harness rows count for the walk-back but are never the
            // edited row itself.
            continue;
        }
        if prose == wanted {
            matches.push((
                uuid.to_string(),
                obj.get("parentUuid")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            ));
        }
    }

    match matches.as_slice() {
        [] => Err(
            "this message was not found on the session's active chain (it may sit on an \
             abandoned branch or behind a compaction) — use the transcript row's fork button"
                .to_string(),
        ),
        [(uuid, parent)] => {
            let later_human_rows: Vec<String> = match human_rows.iter().position(|row| row == uuid)
            {
                Some(target_position) => human_rows[target_position + 1..]
                    .iter()
                    .rev()
                    .cloned()
                    .collect(),
                None => Vec::new(),
            };
            Ok(ClaudeEditAnchor {
                target_user_uuid: uuid.clone(),
                fork_anchor: parent.as_ref().map(|parent| ForkAnchorSpec {
                    kind: "message".to_string(),
                    turn: None,
                    item_id: None,
                    position: None,
                    seq: None,
                    message_uuid: Some(parent.clone()),
                }),
                later_human_rows,
            })
        }
        many => Err(format!(
            "this prompt appears {} times in the session — use the transcript row's fork \
             button to pick the exact occurrence",
            many.len()
        )),
    }
}

/// Fork points for a Claude Code session, derived from its transcript
/// tree: the active head, inactive sibling branch tips, and user-turn
/// boundaries on the active chain. Every anchor is a chain-slice target
/// (the fork keeps the anchor's ancestor chain), so pre-compaction
/// anchors are fully eligible and only flagged informationally.
pub(crate) fn claude_fork_points(
    session_id: &str,
    backend_session_id: &str,
    transcript_path: &Path,
    query: &ForkPointQuery,
) -> io::Result<ForkPointCatalog> {
    let tree = shared_claude_tree_scan(transcript_path)?;
    let mut keyed: Vec<(usize, ForkPoint)> = Vec::new();

    if let Some(leaf_uuid) = tree.active_leaf.as_deref() {
        if let Some(leaf) = tree.node(leaf_uuid) {
            keyed.push((
                leaf.line_no,
                ForkPoint {
                    id: "head".to_string(),
                    kind: "head",
                    granularity: "message",
                    turn: None,
                    seq: None,
                    item_id: None,
                    position: None,
                    message_uuid: Some(leaf.uuid.clone()),
                    at_message_uuid: Some(leaf.uuid.clone()),
                    pre_compaction: false,
                    preview: format!("{}: {}", leaf.kind, leaf.preview),
                    eligible: true,
                    eligibility_reasons: Vec::new(),
                    effective_cut: None,
                },
            ));
        }

        // User-turn boundaries on the active chain: forking "before this
        // user turn" keeps the chain through the turn's parent.
        let chain = tree.ancestor_chain(leaf_uuid);
        let user_turns = chain
            .iter()
            .rev()
            .filter(|node| node.kind == "user")
            .count() as u32;
        let mut ordinal = user_turns;
        for node in &chain {
            if node.kind != "user" {
                continue;
            }
            let turn_ordinal = ordinal;
            ordinal = ordinal.saturating_sub(1);
            let Some(parent_uuid) = node.parent_uuid.as_deref() else {
                continue; // the first turn: keeping nothing has no value
            };
            keyed.push((
                node.line_no,
                ForkPoint {
                    id: format!("msg:{parent_uuid}"),
                    kind: "message",
                    granularity: "message",
                    turn: Some(turn_ordinal.saturating_sub(1)),
                    seq: None,
                    item_id: None,
                    position: None,
                    message_uuid: Some(parent_uuid.to_string()),
                    at_message_uuid: Some(node.uuid.clone()),
                    pre_compaction: tree.anchor_is_pre_compaction(parent_uuid),
                    preview: node.preview.clone(),
                    eligible: true,
                    eligibility_reasons: Vec::new(),
                    effective_cut: None,
                },
            ));
        }
    }

    for tip in tree.message_leaves() {
        if Some(tip.uuid.as_str()) == tree.active_leaf.as_deref() {
            continue;
        }
        keyed.push((
            tip.line_no,
            ForkPoint {
                id: format!("tip:{}", tip.uuid),
                kind: "branch-tip",
                granularity: "message",
                turn: None,
                seq: None,
                item_id: None,
                position: None,
                message_uuid: Some(tip.uuid.clone()),
                at_message_uuid: Some(tip.uuid.clone()),
                pre_compaction: tree.anchor_is_pre_compaction(&tip.uuid),
                preview: format!("{}: {}", tip.kind, tip.preview),
                eligible: true,
                eligibility_reasons: Vec::new(),
                effective_cut: None,
            },
        ));
    }

    keyed.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let points: Vec<ForkPoint> = keyed.into_iter().map(|(_, point)| point).collect();

    let mut catalog = ForkPointCatalog {
        session_id: session_id.to_string(),
        source: "claude-code".to_string(),
        backend_session_id: Some(backend_session_id.to_string()),
        supported: true,
        unsupported_reason: None,
        notes: vec![
            "anchors chain-slice the transcript: a fork keeps the anchor's ancestor chain in a new session file".to_string(),
            "pre_compaction anchors fork with full pre-compaction history (the slice omits the compact boundary)".to_string(),
            "a forked child cannot resume the parent's subagents — their transcripts stay with the parent session".to_string(),
        ],
        total: 0,
        offset: 0,
        limit: 0,
        next_offset: None,
        fork_points: Vec::new(),
    };
    page_fork_points(&mut catalog, points, query);
    Ok(catalog)
}
