//! Durable resume-lineage resolution: the ONE walker behind every
//! "which session carries this conversation now?" question. A wrapper
//! session's work survives it — owner Restart supersedes the wrapper on
//! the same backend conversation, an edit branch retires the
//! conversation to a successor conversation, and each successor can
//! chain again — so any consumer that classifies or delivers against a
//! session id must resolve the whole chain, from durable state only
//! (session-dir identity facts + the wrapper index): in-memory alias
//! maps die with the daemon and cap out under churn.
//!
//! Consumers today: the agenda-answer delivery arm
//! (`resolve_ask_delivery_entry`, probing candidates against live
//! supervisor state) and the agenda scheduler's occurrence terminal
//! classification (following an ended session to its successor before
//! journaling a terminal). They deliberately share this walk — two
//! independent walkers WILL drift; add consumers here, never a private
//! re-implementation.

use super::launch::{
    recorded_backend_conversations_in_home, recorded_backend_conversations_in_home_with_dir,
};
use crate::external_wrapper_index::{
    lineage_tombstones, wrapper_preference, wrappers_for, ExternalWrapperRecord, WrapperState,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Walk bounds: a lineage is a restart chain (human-gesture scale), so
/// real chains are short; the caps only defend against a corrupted or
/// adversarial index (e.g. a `retired_successor` cycle) spinning the
/// walk.
const MAX_LINEAGE_SESSIONS: usize = 64;
const MAX_LINEAGE_CONVERSATIONS: usize = 64;

/// The transitive resume lineage of a seed session, resolved from
/// durable state. Empty collections mean the seeds have no recorded
/// external-wrapper history at all (a native session, or a wrapper that
/// died before any identity fact landed).
pub(crate) struct ResumeLineage {
    /// Ordered delivery-probe candidates: each conversation id first
    /// (a live successor is aliased or keyed under it once it
    /// announces), then that conversation's indexed wrappers, newest
    /// first — the seed's own conversations lead, transitive hops
    /// follow. `(source, id)` pairs; ids may name conversations or
    /// wrapper sessions, which is exactly what a live-session probe
    /// wants to try.
    pub(crate) candidates: Vec<(String, String)>,
    /// Every wrapper record in the closure, preference-ordered (active
    /// first, then newest).
    pub(crate) wrapper_records: Vec<ExternalWrapperRecord>,
    /// An owner-stop tombstone anywhere in the chain: the owner
    /// declared this lineage done (`record_user_stop`); only a
    /// deliberate revival gesture clears it.
    pub(crate) stopped_by_user: bool,
}

impl ResumeLineage {
    /// True when the walk found any durable wrapper trace — the
    /// external-lineage discriminator: without one there is no
    /// successor chain to wait on.
    pub(crate) fn has_wrapper_history(&self) -> bool {
        !self.wrapper_records.is_empty()
    }

    /// The lineage tip a consumer should follow PAST the given ended
    /// sessions: the preferred (active, newest) wrapper record whose
    /// session is not excluded. `None` means the lineage is quiet — no
    /// admitted successor is visible in durable state (yet). Only
    /// `Active` rows qualify: a superseded row is a dead incarnation,
    /// never a successor to re-attach to.
    pub(crate) fn successor_tip(&self, exclude: &[&str]) -> Option<&ExternalWrapperRecord> {
        self.wrapper_records.iter().find(|record| {
            record.state == WrapperState::Active
                && !exclude.contains(&record.intendant_session_id.as_str())
        })
    }
}

/// Resolve the transitive resume lineage of `seeds` (typically one
/// session id plus its known aliases). Breadth-first over two durable
/// edge kinds, deduplicated and bounded:
///
/// - session → the backend conversations its OWN records tie it to
///   ([`recorded_backend_conversations_in_home`]: id-form, its session
///   dir's identity facts, wrapper-index rows), then conversation → its
///   indexed wrapper sessions (a resume registers the successor under
///   the resumed conversation via the eager identity, which is the edge
///   that chains wrapper generations);
/// - conversation → its `retired_successor` conversation (an edit
///   branch replaces the conversation itself, so no shared wrapper row
///   exists to follow).
///
/// Never an unrelated session: every hop derives from the seed's own
/// recorded identity or from wrapper-index rows of a conversation
/// already in the closure.
pub(crate) fn resolve_resume_lineage(home: &Path, seeds: &[&str]) -> ResumeLineage {
    resolve_resume_lineage_with_dir_hints(home, seeds, &[])
}

/// [`resolve_resume_lineage`] with log dirs the caller already knows
/// (`(session id, dir)` pairs — e.g. the catalog row's own dir behind a
/// serve-time lineage join). Hints are an I/O shortcut, never new
/// authority: an id resolves to the same dir the probe would find (a
/// wrapper dir is named by its id), and ids without a hint still resolve
/// through [`session_log_dir_for_id_in_home`] — but each closure record
/// contributes its `log_path` as a further hint, so a hinted walk never
/// pays the probe's O(store) directory-scan fallback per hop.
pub(crate) fn resolve_resume_lineage_with_dir_hints(
    home: &Path,
    seeds: &[&str],
    dir_hints: &[(&str, &Path)],
) -> ResumeLineage {
    let mut lineage = ResumeLineage {
        candidates: Vec::new(),
        wrapper_records: Vec::new(),
        stopped_by_user: false,
    };
    let mut known_dirs: HashMap<String, PathBuf> = dir_hints
        .iter()
        .filter(|(id, _)| !id.trim().is_empty())
        .map(|(id, dir)| (id.trim().to_string(), dir.to_path_buf()))
        .collect();
    let mut seen_sessions: HashSet<String> = HashSet::new();
    let mut seen_conversations: HashSet<(String, String)> = HashSet::new();
    let mut session_frontier: Vec<String> = seeds
        .iter()
        .map(|seed| seed.trim().to_string())
        .filter(|seed| !seed.is_empty())
        .collect();

    let mut cursor = 0;
    while cursor < session_frontier.len() {
        let session_id = session_frontier[cursor].clone();
        cursor += 1;
        if !seen_sessions.insert(session_id.clone()) {
            continue;
        }
        if seen_sessions.len() > MAX_LINEAGE_SESSIONS {
            break;
        }
        // A known dir (hint or closure record) skips the id→dir probe;
        // hintless ids take the probing composition unchanged.
        let conversations = match known_dirs.get(&session_id) {
            Some(dir) => {
                recorded_backend_conversations_in_home_with_dir(home, &session_id, Some(dir))
            }
            None => recorded_backend_conversations_in_home(home, &session_id),
        };
        for (source, conversation_id) in conversations {
            // Conversation frontier, itself chained by retirement edges.
            let mut conversation_frontier = vec![conversation_id];
            while let Some(conversation_id) = conversation_frontier.pop() {
                if !seen_conversations.insert((source.clone(), conversation_id.clone())) {
                    continue;
                }
                if seen_conversations.len() > MAX_LINEAGE_CONVERSATIONS {
                    break;
                }
                lineage
                    .candidates
                    .push((source.clone(), conversation_id.clone()));
                for record in wrappers_for(home, &source, &conversation_id) {
                    known_dirs
                        .entry(record.intendant_session_id.clone())
                        .or_insert_with(|| PathBuf::from(&record.log_path));
                    lineage
                        .candidates
                        .push((source.clone(), record.intendant_session_id.clone()));
                    if session_frontier.len() < MAX_LINEAGE_SESSIONS {
                        session_frontier.push(record.intendant_session_id.clone());
                    }
                    lineage.wrapper_records.push(record);
                }
                let (stopped_at, successor) = lineage_tombstones(home, &source, &conversation_id);
                if stopped_at.is_some() {
                    lineage.stopped_by_user = true;
                }
                if let Some(successor) = successor {
                    conversation_frontier.push(successor);
                }
            }
        }
    }

    lineage.wrapper_records.sort_by(wrapper_preference);
    lineage
}
