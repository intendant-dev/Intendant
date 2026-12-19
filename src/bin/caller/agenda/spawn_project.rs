//! Project-root resolution for agenda-spawned sessions.
//!
//! The scheduled lane never launches a session project-less: a spawn on a
//! daemon without a default project used to die instantly with the
//! structured `no_project` create failure (live QA, 2026-07-21). Every
//! spawn now resolves a concrete project root *before* dispatch, in the
//! ratified order:
//!
//! 1. the manifest's explicit `project_root` (the confirm sheet's pick,
//!    validated at mint time and re-checked at fire time),
//! 2. the **parking session's** recorded project root (item provenance →
//!    session record → `session_meta.json`, with the external-wrapper
//!    index as the fallback for pruned wrapper log dirs),
//! 3. the daemon's default project root,
//! 4. otherwise: a named refusal — never a dead session.
//!
//! Everything here takes its roots as parameters (`home`, the context
//! struct) so tests stay hermetic; the wiring edge resolves the real
//! environment once at daemon startup.

use std::path::{Path, PathBuf};

/// Daemon-level facts the agenda needs to resolve spawn projects and
/// executors: the state home (session records live under it), the
/// daemon's default project root, and the daemon's default agent
/// backend. Constructed once at wiring (boot-captured, like the default
/// project — a later settings edit shows up after restart); tests inject
/// temp dirs. The default context ([`AgendaHandle::new`] without
/// `with_spawn_context`) resolves nothing — it never reads the real home.
#[derive(Debug, Clone)]
pub(crate) struct SessionSpawnContext {
    /// The user home the daemon's session records resolve under (the
    /// `intendant_home_in` base), NOT the intendant state dir itself.
    pub(crate) home: PathBuf,
    /// The daemon's default project root (`None` on a projectless daemon).
    pub(crate) default_project_root: Option<PathBuf>,
    /// The daemon's effective default agent backend (`--agent` flag →
    /// `[agent] default_backend`), as its short wire string; `None` =
    /// the internal native agent. The propose lane records this onto
    /// executor-less manifests so the approval names WHO runs.
    pub(crate) default_agent: Option<String>,
}

/// Where a resolved spawn project came from — surfaced in refusals, item
/// write-backs, and the confirm sheet's honesty line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnProjectSource {
    /// Explicit pick (the sheet's confirmed parameter / `--project`).
    Explicit,
    /// Inherited from the parking session's recorded project root.
    Provenance,
    /// The daemon's default project root.
    DaemonDefault,
}

/// The recorded project root of one session id (native log dir or external
/// wrapper), or `None` when nothing on this daemon resolves it. Reads the
/// session's own `session_meta.json` first; a pruned wrapper log dir falls
/// back to the external-wrapper index record. Purely a lookup — existence
/// of the returned directory is the caller's check.
pub(crate) fn recorded_session_project_root(home: &Path, session_id: &str) -> Option<PathBuf> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return None;
    }
    let meta_path = crate::platform::intendant_home_in(home)
        .join("logs")
        .join(session_id)
        .join("session_meta.json");
    if let Ok(raw) = std::fs::read_to_string(&meta_path) {
        if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(root) = meta
                .get("project_root")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|root| !root.is_empty())
            {
                return Some(PathBuf::from(root));
            }
        }
    }
    // Wrapper whose own log dir is gone (superseded incarnation, pruned
    // logs): the raw index still carries the project root the wrapper
    // recorded — deliberately not dir-filtered, like the conversation
    // resolution provenance rides on.
    crate::external_wrapper_index::recorded_project_root_for_wrapper(home, session_id)
        .map(PathBuf::from)
}

fn usable_project_dir(path: &Path) -> bool {
    path.is_absolute() && path.is_dir()
}

/// Resolve the project a spawned session runs under, in the ratified
/// order (explicit → provenance → daemon default), or refuse with a
/// message naming exactly what is missing. An explicit pick must be an
/// absolute existing directory — it is the reviewed statement and never
/// silently substituted; the fallback lanes skip roots that no longer
/// exist (a deleted worktree checkout) instead of dying on them.
pub(crate) fn resolve_spawn_project(
    explicit: Option<&str>,
    provenance_session_id: Option<&str>,
    ctx: &SessionSpawnContext,
) -> Result<(PathBuf, SpawnProjectSource), String> {
    if let Some(raw) = explicit.map(str::trim).filter(|raw| !raw.is_empty()) {
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(format!(
                "project_root must be an absolute path (got {raw:?})"
            ));
        }
        if !path.is_dir() {
            return Err(format!(
                "project_root {raw:?} is not an existing directory on this daemon"
            ));
        }
        return Ok((path, SpawnProjectSource::Explicit));
    }
    if let Some(root) = provenance_session_id
        .and_then(|sid| recorded_session_project_root(&ctx.home, sid))
        .filter(|root| usable_project_dir(root))
    {
        return Ok((root, SpawnProjectSource::Provenance));
    }
    if let Some(root) = ctx
        .default_project_root
        .as_deref()
        .filter(|root| usable_project_dir(root))
    {
        return Ok((root.to_path_buf(), SpawnProjectSource::DaemonDefault));
    }
    Err(no_spawn_project_reason(provenance_session_id.is_some()))
}

/// The named refusal for an unresolvable spawn project. States exactly
/// what is missing so the fix is obvious from any surface.
pub(crate) fn no_spawn_project_reason(had_provenance: bool) -> String {
    let provenance = if had_provenance {
        "the parking session recorded no usable project root"
    } else {
        "the item has no parking-session provenance"
    };
    format!(
        "no project for the session: {provenance} and this daemon runs without a \
         default project — pick a project directory (the Start-now sheet's Project \
         field, or `--project` on ctl)"
    )
}
