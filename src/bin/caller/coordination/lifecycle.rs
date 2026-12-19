//! Declaration lifecycle glue (Track C, C1): the supervised-session
//! writer for the `sessions/` liveness lane.
//!
//! One guard per live supervised session, owned by the session's loop:
//! the loop declares at session start, heartbeats at its natural
//! boundaries (native glue: turn boundaries; wrapper glue: event-drain
//! ticks — ruled §1.5 cadence, no new timers), and the guard removes
//! the declaration on Drop (any orderly loop exit). A crash that skips
//! Drop is exactly the abandoned-declaration case the TTL sweep exists
//! for. Every operation is advisory liveness DATA for the radar —
//! declare errors are surfaced to the caller's session log and the
//! session proceeds undeclared; heartbeat trouble is swallowed (the
//! next beat retries, staleness stays honest by mtime).
//!
//! The guard is also where the writer-identity mapping lives:
//! [`writer_id_for_session`] is the single session-id → bus-writer-id
//! rule, shared by every kind so the C3 message lane cannot drift from
//! the declaration filename.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::declarations::{DeclarationInput, DeclarationSpace};
use super::{sanitize_key, scan, CoordinationError};

/// Minimum interval between heartbeat writes (§1.5): refreshes ride
/// natural boundaries, which for a busy wrapper can tick sub-second —
/// the throttle keeps the cost at one `utimes` a minute, plenty to
/// resolve the 45-minute staleness threshold.
pub(crate) const HEARTBEAT_MIN_INTERVAL_MS: u64 = 60 * 1000;

/// Intent truncation bound: §1.5 wants "one short paragraph" (advisory
/// body ≤ 8 KiB); a session goal is often a full task prompt, so the
/// glue keeps the head and marks the cut.
pub(crate) const MAX_INTENT_BYTES: usize = 1024;

/// Written when a session has no stated task text (attached externals,
/// resumed shells) — `write_own` refuses empty intent, and an honest
/// placeholder beats an invented one.
pub(crate) const FALLBACK_INTENT: &str = "(session started without a stated task)";

/// The one session-id → writer-id mapping for the bus (declaration
/// filename stem today; the C3 `messages/<writer>/` dir must reuse it).
/// `s-` marks supervised sessions apart from `guest-<ulid>` writers and
/// keeps the stem clear of the reserved `daemon` name by construction;
/// sanitizing the composed string keeps the result inside the §1.3
/// grammar (and its 64-char clamp) for any session id.
pub(crate) fn writer_id_for_session(session_id: &str) -> String {
    sanitize_key(&format!("s-{session_id}"))
}

/// Collapse a session goal into the declaration's `## intent` paragraph:
/// whitespace runs (newlines included) become single spaces — the body
/// section markers are line-anchored, so a one-line paragraph can never
/// open a `## dirty` section — then truncate at a char boundary with an
/// ellipsis. Empty input gets the honest fallback.
pub(crate) fn declaration_intent(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len().min(MAX_INTENT_BYTES + 8));
    let mut gap_pending = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            gap_pending = !collapsed.is_empty();
            continue;
        }
        if gap_pending {
            collapsed.push(' ');
            gap_pending = false;
        }
        collapsed.push(c);
        if collapsed.len() > MAX_INTENT_BYTES {
            break;
        }
    }
    if collapsed.is_empty() {
        return FALLBACK_INTENT.to_string();
    }
    if collapsed.len() > MAX_INTENT_BYTES {
        let mut cut = MAX_INTENT_BYTES;
        while !collapsed.is_char_boundary(cut) {
            cut -= 1;
        }
        collapsed.truncate(cut);
        collapsed.push('…');
    }
    collapsed
}

/// Everything a session loop knows at declare time. Paths and the space
/// key arrive RESOLVED (see `paths::resolve_space_dir`) — the guard
/// never reads env or a home dir, so tests inject tempdir spaces.
pub(crate) struct DeclareParams<'a> {
    pub space_dir: &'a Path,
    pub space_key: &'a str,
    /// The supervised session's id, verbatim (mapped through
    /// [`writer_id_for_session`] for the filename; recorded sanitized in
    /// the `session:` field).
    pub session_id: &'a str,
    /// One of the closed §1.5 backend set (`native`, `codex`,
    /// `claude-code`, `kimi`, `pi`).
    pub backend: &'a str,
    /// The session's checkout root; recorded as `root:` when it passes
    /// the absolute-path grammar, silently omitted otherwise (optional
    /// hint fields never sink the whole declaration).
    pub project_root: &'a Path,
    /// Checked-out branch when known; same optional-hint treatment.
    pub branch: Option<String>,
    /// Raw session goal/title; normalized via [`declaration_intent`].
    pub intent: &'a str,
}

/// RAII holder for one session's own declaration. Heartbeats take
/// `&self` (interior-mutable throttle clock) so shared drain contexts
/// can tick without a `&mut` thread through their call stacks.
pub(crate) struct SessionDeclarationGuard {
    space: DeclarationSpace,
    id: String,
    session_id: String,
    backend: String,
    root: Option<String>,
    branch: Option<String>,
    intent: String,
    last_beat_ms: AtomicU64,
}

impl SessionDeclarationGuard {
    /// Open the space's `sessions/` store and write this session's
    /// declaration. Errors are the caller's to log — the session runs
    /// undeclared rather than failing over bus trouble.
    pub(crate) fn declare(
        params: DeclareParams<'_>,
        now_ms: u64,
    ) -> Result<Self, CoordinationError> {
        let root_str = params.project_root.to_string_lossy();
        let guard = SessionDeclarationGuard {
            space: DeclarationSpace::open(params.space_dir, params.space_key)?,
            id: writer_id_for_session(params.session_id),
            session_id: params.session_id.to_string(),
            backend: params.backend.to_string(),
            root: scan::valid_abs_path(&root_str).then(|| root_str.into_owned()),
            branch: params
                .branch
                .filter(|b| super::declarations::valid_branch(b)),
            intent: declaration_intent(params.intent),
            last_beat_ms: AtomicU64::new(now_ms),
        };
        guard.space.write_own(&guard.input())?;
        Ok(guard)
    }

    /// Piggybacked liveness beat: an mtime touch, at most once per
    /// [`HEARTBEAT_MIN_INTERVAL_MS`]. A declaration that vanished under
    /// the guard (GC'd past TTL, tidied by hand) is re-declared — the
    /// session is demonstrably still live. Failures are swallowed: the
    /// beat window is claimed first, so trouble retries a minute later
    /// instead of on every tick.
    pub(crate) fn heartbeat(&self, now_ms: u64) {
        let last = self.last_beat_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last) < HEARTBEAT_MIN_INTERVAL_MS {
            return;
        }
        self.last_beat_ms.store(now_ms, Ordering::Relaxed);
        match self.space.touch_own(&self.id) {
            Ok(true) => {}
            Ok(false) => {
                let _ = self.space.write_own(&self.input());
            }
            Err(_) => {}
        }
    }

    /// [`Self::heartbeat`] on the process clock (the loop edges' form).
    pub(crate) fn heartbeat_now(&self) {
        self.heartbeat(super::now_ms());
    }

    /// The parsed view of what this guard last wrote (re-declare input).
    fn input(&self) -> DeclarationInput<'_> {
        DeclarationInput {
            id: &self.id,
            session: Some(&self.session_id),
            backend: Some(&self.backend),
            root: self.root.as_deref(),
            branch: self.branch.as_deref(),
            intent: &self.intent,
            dirty: &[],
        }
    }

    /// Read back the own declaration (tests + diagnostics).
    #[cfg(test)]
    pub(crate) fn read_back(&self) -> Option<super::declarations::SessionDeclaration> {
        self.space.read_own(&self.id).ok().flatten()
    }
}

impl Drop for SessionDeclarationGuard {
    fn drop(&mut self) {
        // Clean-end removal (§1.5). Best-effort: a failure here leaves
        // an abandoned declaration for the TTL sweep, never a panic in
        // an unwinding session.
        let _ = self.space.remove_own(&self.id);
    }
}
