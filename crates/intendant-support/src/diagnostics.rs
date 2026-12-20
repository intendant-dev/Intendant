//! Tiny diagnostics-side helpers for the Phase 0 visual-freshness scaffold
//! (task #83).
//!
//! Sized for one job: take a session-scoped NDJSON blob from the browser
//! sampler and append it to a per-session file under
//! `~/.intendant/diagnostics/visual-freshness/<session_id>.ndjson`. The
//! browser is responsible for emitting valid NDJSON (one JSON object per
//! `\n`-terminated line); the server is just an authenticated append
//! point. No parsing, no schema validation, no aggregation — that's all
//! browser-side or post-hoc analysis on the transcript file.
//!
//! Lives at module scope so it can grow into a small diagnostics subsystem
//! when Phase 0 Level 2 lands (clock-sync round-trip endpoint) and Phase 1
//! starts (tcpdump trigger endpoints, coturn counter scrapes). For now,
//! one helper trio + boundary tests.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Sanitize a session id from query-string input down to a filesystem-
/// safe slug. Accepts ASCII alphanumerics, `-`, and `_`; everything else
/// is dropped. Returns `None` if the result is empty (which protects the
/// caller from accidentally writing to a bare-`.ndjson` file when the
/// browser forgot the query param).
///
/// Sanitization is conservative on purpose. Real session ids in this
/// codebase are UUIDs (`9c71d8e1-85aa-4b3e-9c6b-209cd9ecc322`) which
/// already pass the filter; pinning the rule means an operator can't
/// silently land traversal sequences (`../`, absolute paths, NUL) in
/// the diagnostic transcript path even if the dashboard were
/// compromised.
pub fn sanitize_session_id(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Resolve the visual-freshness transcript path for `session_id`.
/// Returns `None` when the session id sanitizes to empty (caller should
/// reject the request before reaching the disk).
///
/// Path shape: `<intendant_state_dir>/diagnostics/visual-freshness/<session_id>.ndjson`.
/// `intendant_state_dir` is `platform::intendant_home()` — `~/.intendant`
/// unless `$INTENDANT_HOME` overrides it, matching the session-log writer.
///
/// Production-dormant but kept: the ambient twin of
/// `append_visual_freshness_record` (itself dormant since the S5
/// transport seams moved state-dir resolution to the transport edges),
/// pinned by tests; the explicit `_in` variant is what live callers
/// use today.
#[cfg_attr(not(test), allow(dead_code))]
pub fn visual_freshness_path(session_id: &str) -> Option<PathBuf> {
    visual_freshness_path_in(&intendant_state_dir(), session_id)
}

/// Explicit-state-dir variant of [`visual_freshness_path`] — the seam
/// convention: tests (and any caller with a non-process home) pass the
/// state dir instead of relying on ambient resolution. `cfg(test)`
/// does not cross crates, so the platform crate's unit-test scratch
/// default does NOT protect this binary's tests; explicit injection is
/// what keeps them out of the live `~/.intendant`.
pub fn visual_freshness_path_in(state_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let slug = sanitize_session_id(session_id)?;
    Some(
        state_dir
            .join("diagnostics")
            .join("visual-freshness")
            .join(format!("{slug}.ndjson")),
    )
}

/// Append `body` verbatim to the visual-freshness transcript file for
/// `session_id`. Creates parent directories on first call. The browser
/// sampler is responsible for emitting `\n`-terminated NDJSON records;
/// this function does not add framing. Returns the number of bytes
/// written (== `body.len()` on success).
///
/// Concurrent appends from multiple browsers viewing the same session are
/// serialized by the OS append-mode `O_APPEND` semantics — each `write`
/// call is atomic up to the per-platform pipe-write boundary (PIPE_BUF
/// on POSIX, typically 4 KB). The browser sampler batches its records
/// into single ~5s POSTs of much less than 4 KB so concurrent
/// interleaving is not a practical concern at the smoke-run scale.
///
/// Production-dormant since the S5 transport seams: both the HTTP
/// dispatch arm and the tunnel arm resolve the state dir at the edge
/// and call [`append_visual_freshness_record_in`]; the ambient form
/// stays for its tests and any future caller with a process-ambient
/// home.
#[cfg_attr(not(test), allow(dead_code))]
pub fn append_visual_freshness_record(session_id: &str, body: &[u8]) -> std::io::Result<usize> {
    append_visual_freshness_record_in(&intendant_state_dir(), session_id, body)
}

/// Explicit-state-dir variant of [`append_visual_freshness_record`]; see
/// [`visual_freshness_path_in`] for why tests must use this.
pub fn append_visual_freshness_record_in(
    state_dir: &Path,
    session_id: &str,
    body: &[u8],
) -> std::io::Result<usize> {
    let path = visual_freshness_path_in(state_dir, session_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "session_id sanitizes to empty",
        )
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    f.write_all(body)?;
    Ok(body.len())
}

/// Resolve the Intendant state directory via the shared
/// `platform::intendant_home()` seam (`~/.intendant` by default,
/// `$INTENDANT_HOME` when set). NOTE: the platform crate's unit-test
/// scratch default does NOT apply to this binary's tests — `cfg(test)`
/// does not cross crates — so tests must use the `_in` variants with an
/// explicit tempdir instead of this ambient resolution.
fn intendant_state_dir() -> PathBuf {
    crate::platform::intendant_home()
}
