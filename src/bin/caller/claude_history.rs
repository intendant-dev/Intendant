//! Resume seeding for supervised Claude Code sessions: derive the live
//! loop's `UserTurnRevisionState` from the resumed thread's own
//! transcript.
//!
//! The transcript's prompt ordinal is the turn authority for external
//! sessions: the dashboard's replay/hydration lane
//! (`session_catalog::transcripts::parse_claude_session_entries`) counts
//! non-injected, non-steer user prompts positionally over the WHOLE
//! resumed JSONL, and the reload annotator
//! (`annotate_replay_user_turns_from_external_transcript`) overwrites
//! persisted rows with those ordinals. A resumed live lane that restarts
//! counting at turn 1 therefore disagrees with every hydrated row — the
//! same prompt renders twice under different turn badges, and edits are
//! rejected as "no longer active context" because the daemon validates
//! the transcript-numbered index against its own restarted state.
//!
//! Seeding reuses the catalog's own parser + mid-turn steer ledger via
//! `external_session_entries_from_home_arc` (derive, don't mirror), so
//! the live lane continues at exactly the ordinal the transcript lane
//! will serve for the resumed history.

use std::path::Path;

use crate::codex_history::UserTurnRevisionState;

/// User-turn state for a resumed Claude Code thread, counted from the
/// same parsed transcript snapshot the session catalog serves (warming
/// the catalog's shared cache as a side effect). `None` when no
/// transcript resolves for `session_id` under `home`.
pub(crate) fn claude_user_turn_state_from_history(
    home: &Path,
    session_id: &str,
) -> Option<UserTurnRevisionState> {
    let entries = crate::web_gateway::external_session_entries_from_home_arc(
        home,
        crate::external_agent::AgentBackend::ClaudeCode.as_short_str(),
        session_id,
    )?;
    Some(user_turn_state_from_transcript_entries(entries.iter()))
}

/// User-turn state for a `--fork-session` resume, counted at spawn from
/// the FORK SOURCE's transcript. A fork starts on the placeholder id —
/// the forked child announces its own id only mid-turn, after the first
/// prompt has already been numbered and emitted — so the canonical-id
/// seed arm can never see the child's transcript in time. The child
/// copies the source's history, so the source transcript IS the copied
/// span, and spawn is the one race-free seed point.
///
/// Parsed with an EMPTY steer ledger, deliberately unlike the source's
/// own seed: steer-ledger discovery is wrapper-index-keyed by session id
/// (there is no fork-lineage join), so the CHILD's replay lane can never
/// prove the source's mid-turn steers and numbers those copied rows as
/// full prompt ordinals — the seed must count them identically to agree
/// with the lane that will hydrate this session once the child id is
/// announced. Bypasses the catalog cache on purpose: the cached parse
/// under the source id carries the source's own ledger view.
pub(crate) fn claude_user_turn_state_from_fork_source(
    home: &Path,
    fork_source_session_id: &str,
) -> Option<UserTurnRevisionState> {
    let path = crate::web_gateway::find_claude_session_file(home, fork_source_session_id)?;
    let entries = crate::web_gateway::parse_claude_session_entries(
        &path,
        &crate::web_gateway::ExternalSteerLedger::default(),
    )?;
    Some(user_turn_state_from_transcript_entries(entries.iter()))
}

/// Seed a fresh state to the highest `user_turn_index` any transcript
/// entry carries. Max — not row count — so turnless user rows (mid-turn
/// steers) and non-user rows can never skew the seed off the transcript
/// lane's numbering.
pub(crate) fn user_turn_state_from_transcript_entries<'a>(
    entries: impl IntoIterator<Item = &'a serde_json::Value>,
) -> UserTurnRevisionState {
    let max_user_turn = entries
        .into_iter()
        .filter_map(|entry| entry.get("user_turn_index").and_then(|v| v.as_u64()))
        .max()
        .unwrap_or(0)
        .min(u64::from(u32::MAX)) as u32;
    let mut state = UserTurnRevisionState::default();
    state.seed_active_turns_to(max_user_turn);
    state
}
