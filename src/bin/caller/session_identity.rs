//! Single reader for persisted external-session identity.
//!
//! External-session identity — which backend (`source`) owns a wrapper
//! session and which backend conversation id (`backend_session_id`) resumes
//! it — is recorded as structured `session_identity` events in a session
//! dir's `session.jsonl` (written via `SessionLog::session_identity`; see
//! `emit_external_session_identity` and `persist_native_backend_session_id`
//! in main.rs for the producers). Every resolver that answers "what external
//! identity does this session have?" scans through this module, so the
//! matching and parsing rules cannot diverge per call site again (audit
//! finding 15.1: mcp and the session supervisor grew twin resolvers with
//! different rules).
//!
//! Callers keep their own *policy* on top of the scan: the supervisor's
//! resume authority accepts only the latest wrapper-matching event with a
//! canonically-shaped backend id, while MCP start-target discovery also
//! falls back to an unambiguous sole identity, the launch config, and —
//! last — the legacy scrape below.
//!
//! Session dirs written before 2026-07 may predate the structured event;
//! for those dirs only, the legacy parsers at the bottom recover identity
//! from human log lines. That grammar is frozen — never extend it. New
//! identity facts must be written as `session_identity` events at the
//! moment they become known, not mined from prose later.

use std::path::Path;

/// One persisted identity fact from a `session_identity` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedExternalIdentity {
    /// Wrapper (Intendant) session id recorded on the event, if any.
    pub wrapper_id: Option<String>,
    /// Normalized short backend source ("codex", "claude-code", …).
    pub source: String,
    /// Backend conversation id that resumes the session.
    pub backend_session_id: String,
}

/// Everything one pass over a `session.jsonl` yields about identity.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct IdentityScan {
    /// Every parseable structured identity fact, in log order. Callers that
    /// scan multiple candidate directories must match these exact facts
    /// rather than applying the single-directory fallback policy below.
    pub identities: Vec<PersistedExternalIdentity>,
    /// Latest parseable event whose wrapper id matches the requested
    /// session under [`wrapper_matches`]. Later events supersede earlier
    /// ones — identity upgrades (placeholder → native id) append, never
    /// rewrite.
    pub latest_matching: Option<PersistedExternalIdentity>,
    /// First parseable identity event in the log, regardless of wrapper.
    pub first: Option<PersistedExternalIdentity>,
    /// Count of parseable identity events in the log.
    pub count: usize,
    /// LEGACY: source scraped from pre-2026-07 human log lines.
    pub legacy_source: Option<String>,
    /// LEGACY: resume id scraped from pre-2026-07 human log lines.
    pub legacy_resume_id: Option<String>,
}

impl IdentityScan {
    /// The identity that names the requested wrapper, else the log's sole
    /// identity when there is exactly one (unambiguous even though it names
    /// another id form — e.g. a dir addressed by an alias the events don't
    /// carry). Multiple foreign identities resolve to nothing rather than
    /// guessing.
    pub(crate) fn matching_or_unique(self) -> Option<PersistedExternalIdentity> {
        let count = self.count;
        self.latest_matching
            .or_else(|| (count == 1).then_some(self.first).flatten())
    }
}

/// Scan a session dir: canonical id from `session_meta.json`, then the
/// identity pass over `session.jsonl` (`None` when the log is unreadable).
pub(crate) fn scan_session_dir(log_dir: &Path, requested_id: &str) -> Option<IdentityScan> {
    let canonical_session_id = canonical_session_id_from_meta(log_dir);
    let contents = std::fs::read_to_string(log_dir.join("session.jsonl")).ok()?;
    Some(scan_session_log(
        &contents,
        requested_id,
        canonical_session_id.as_deref(),
    ))
}

/// One pass over `session.jsonl` contents collecting structured identity
/// events and (for pre-event dirs) the legacy prose scrape.
pub(crate) fn scan_session_log(
    contents: &str,
    requested_id: &str,
    canonical_session_id: Option<&str>,
) -> IdentityScan {
    let mut scan = IdentityScan::default();
    for line in contents.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("event").and_then(|v| v.as_str()) == Some("session_identity") {
            if let Some(identity) = identity_from_event(&value) {
                scan.count += 1;
                if wrapper_matches(
                    identity.wrapper_id.as_deref(),
                    requested_id,
                    canonical_session_id,
                ) {
                    scan.latest_matching = Some(identity.clone());
                }
                if scan.first.is_none() {
                    scan.first = Some(identity.clone());
                }
                scan.identities.push(identity);
            }
            continue;
        }
        let message = value.get("message").and_then(|v| v.as_str()).unwrap_or("");
        if scan.legacy_source.is_none() {
            scan.legacy_source = legacy_source_from_log_message(message);
        }
        if scan.legacy_resume_id.is_none() {
            scan.legacy_resume_id = legacy_resume_id_from_log_message(message);
        }
    }
    scan
}

pub(crate) fn identity_from_event(value: &serde_json::Value) -> Option<PersistedExternalIdentity> {
    let data = value.get("data")?;
    let source =
        json_str_field(data, "source").and_then(|source| normalized_external_source(&source))?;
    let backend_session_id =
        json_str_field(data, "backend_session_id").and_then(|id| clean_external_resume_id(&id))?;
    Some(PersistedExternalIdentity {
        wrapper_id: json_str_field(data, "session_id"),
        source,
        backend_session_id,
    })
}

/// Whether an event's session id names THIS session: equal to the session
/// id (or extending it — events carry full ids, dirs are sometimes
/// addressed by a prefix), or equal to the `session_meta.json` canonical
/// id of a renamed dir.
///
/// This is the strict *attribution* predicate — "does this event belong to
/// this session?" — for readers walking a log that can contain other
/// sessions' events (the daemon session's log receives the bus tee's copy
/// of every session's lifecycle events). Contrast [`wrapper_matches`],
/// which answers the looser *addressing* question ("does the requested
/// lookup id name this dir?") and deliberately accepts any event once the
/// requested id is a prefix of the dir's canonical id — using it for
/// attribution let the daemon session's row absorb other sessions'
/// identities and launch configs (the codex-for-claude-code incident,
/// 2026-07-16).
pub(crate) fn event_names_session(
    event_session_id: Option<&str>,
    session_id: &str,
    canonical_session_id: Option<&str>,
) -> bool {
    let Some(event_session_id) = event_session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return false;
    };
    event_session_id == session_id
        || event_session_id.starts_with(session_id)
        || canonical_session_id == Some(event_session_id)
}

/// Whether an identity event's wrapper id names the requested session:
/// equal, an extension of the requested id (dirs are often addressed by a
/// prefix of their full name), or equal to / extending toward the
/// `session_meta.json` canonical id the dir was renamed to.
///
/// NOTE: this is the *addressing* predicate for lookups that already chose
/// a dir — once the requested id is a prefix of the dir's canonical id, it
/// accepts ANY event id. Never use it to decide whether an event belongs
/// to a session; that is [`event_names_session`].
pub(crate) fn wrapper_matches(
    identity_session_id: Option<&str>,
    requested_id: &str,
    canonical_session_id: Option<&str>,
) -> bool {
    let Some(identity_session_id) = identity_session_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return false;
    };
    identity_session_id == requested_id
        || identity_session_id.starts_with(requested_id)
        || canonical_session_id
            .map(|canonical| {
                identity_session_id == canonical || canonical.starts_with(requested_id)
            })
            .unwrap_or(false)
}

/// Normalize a free-form source string to a known backend's short form
/// ("codex", "claude-code", …); `None` for non-external sources.
pub(crate) fn normalized_external_source(source: &str) -> Option<String> {
    let normalized = crate::session_names::normalize_source(source);
    crate::external_agent::AgentBackend::from_str_loose(&normalized)
        .map(|backend| backend.as_short_str().to_string())
}

/// The canonical session id a dir's `session_meta.json` records (dirs get
/// renamed; the meta keeps the id identity events were written under).
pub(crate) fn canonical_session_id_from_meta(log_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(log_dir.join("session_meta.json")).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
    json_str_field(&value, "session_id")
}

fn json_str_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

// ---------------------------------------------------------------------------
// LEGACY prose scrape — pre-2026-07 session dirs only. Sessions from before
// the structured `session_identity` event recorded identity only as human
// log lines; these parsers recover it for those dirs. The grammar is frozen:
// never extend it, never make new code depend on it.
// ---------------------------------------------------------------------------

/// LEGACY: source from a `"Mode: external agent (<source>)"` log line.
fn legacy_source_from_log_message(message: &str) -> Option<String> {
    let mode = message.strip_prefix("Mode: external agent (")?;
    let (source, _) = mode.split_once(')')?;
    normalized_external_source(source)
}

/// LEGACY: resume id from `"External agent thread: <id>"` or a
/// `"Mode: external agent … thread: <id>"` log line.
fn legacy_resume_id_from_log_message(message: &str) -> Option<String> {
    if let Some(thread_id) = message.strip_prefix("External agent thread: ") {
        return clean_external_resume_id(thread_id);
    }
    if message.starts_with("Mode: external agent") {
        if let Some((_, thread_id)) = message.rsplit_once("thread: ") {
            return clean_external_resume_id(thread_id);
        }
    }
    None
}

/// Strip the quoting/punctuation prose lines wrapped ids in.
fn clean_external_resume_id(value: &str) -> Option<String> {
    let value = value
        .trim()
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | ',' | ';'));
    (!value.is_empty()).then(|| value.to_string())
}
