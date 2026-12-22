use crate::event::{AppEvent, ControlMsg, EventBus};
use crate::presence::{self, AgentStateSnapshot};
use crate::types::{LogLevel, SessionGoal};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
// Phase 5a.1: the display input authority map is read from a synchronous
// `Fn() -> bool` closure on the WebRTC data-channel input hot path, so
// it can't live behind a `tokio::sync::RwLock` (no `.read().await` from
// sync code).  `StdRwLock` is the local alias to keep that map's type
// distinct at every callsite from the unrelated `tokio::sync::RwLock`
// uses in this file.  All access goes through `unwrap_or_else(|e| e.into_inner())`
// to remain poison-tolerant, matching the rest of the file's std-lock idiom.
use std::sync::RwLock as StdRwLock;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;

pub(crate) mod static_assets;
pub(crate) use static_assets::*;

mod http;
pub(crate) use http::*;

mod keep_alive;
pub(crate) use keep_alive::*;

mod api_core;
pub(crate) use api_core::*;

pub(crate) mod session_catalog;
pub(crate) use session_catalog::*;

mod media_store;
pub(crate) use media_store::*;

mod routes_files;
pub(crate) use routes_files::*;

mod routes_transfers;
pub(crate) use routes_transfers::*;

mod routes_agenda;
pub(crate) use routes_agenda::*;
mod routes_handover;
pub(crate) use routes_handover::*;
mod routes_plugins;
pub(crate) use routes_plugins::*;
mod routes_github;
pub(crate) use routes_github::*;
mod routes_memory;
pub(crate) use routes_memory::*;

mod routes_fork_points;
pub(crate) use routes_fork_points::*;

mod routes_background_tasks;
pub(crate) use routes_background_tasks::*;

mod routes_sessions;
pub(crate) use routes_sessions::*;

mod routes_peers;
pub(crate) use routes_peers::*;

mod routes_access;
pub(crate) use routes_access::*;
mod phone_introductions;
mod phone_pairing;
mod routes_hosted_control;
pub(crate) use routes_hosted_control::*;
mod routes_agy_auth;
pub(crate) use routes_agy_auth::*;
mod account_action;
pub(crate) use account_action::account_action_response;
mod account_import;
pub(crate) use account_import::import_agent_account;
mod routes_claude_auth;
pub(crate) use routes_claude_auth::*;
mod routes_codex_auth;
pub(crate) use routes_codex_auth::*;
mod routes_kimi_auth;
pub(crate) use routes_kimi_auth::*;

mod mcp_gate;
pub(crate) use mcp_gate::*;
mod listener;
pub(crate) use listener::*;
mod dashboard_presence;
pub(crate) use dashboard_presence::*;
mod input_authority;
pub(crate) use input_authority::*;
mod dashboard_tabs;
pub(crate) use dashboard_tabs::*;
mod connect_bootstrap;
pub(crate) use connect_bootstrap::*;
mod settings;
pub(crate) use settings::*;
mod peer_requests;
pub(crate) use peer_requests::*;
mod access_gates;
pub(crate) use access_gates::*;
mod agent_card;
pub(crate) use agent_card::*;
mod peer_stream;
mod ws_session;
pub(crate) use ws_session::*;
mod http_dispatch;
pub(crate) use http_dispatch::*;

static SESSION_LIST_LIMITED_RESPONSE_CACHE: OnceLock<
    Mutex<HashMap<usize, SessionListResponseCacheEntry>>,
> = OnceLock::new();
static SESSION_LIST_ROW_CACHE: OnceLock<Mutex<HashMap<String, SessionListRowCacheEntry>>> =
    OnceLock::new();
static CODEX_SESSION_LIST_CACHE: OnceLock<Mutex<HashMap<String, CodexSessionListCacheEntry>>> =
    OnceLock::new();
static CODEX_PARENT_USAGE_BASELINE_CACHE: OnceLock<
    Mutex<HashMap<String, CodexParentUsageBaselineCacheEntry>>,
> = OnceLock::new();
static INTENDANT_SESSION_LIST_CACHE: OnceLock<
    Mutex<HashMap<String, IntendantSessionListCacheEntry>>,
> = OnceLock::new();

pub use intendant_core::net::DEFAULT_GATEWAY_PORT as DEFAULT_PORT;

/// Session-specific state that changes when a new agent session starts.
/// Wrapped in `Arc<tokio::sync::RwLock<...>>` so the web gateway can observe
/// session changes without restarting.
pub struct ActiveSessionState {
    /// Stable identity for the long-lived Intendant process. This is distinct
    /// from `session_log`, which may point at a currently active worker session
    /// and may be cleared while the dashboard waits for new tasks.
    pub daemon_session_id: Option<String>,
    pub query_ctx: Option<WebQueryCtx>,
    pub frame_registry: Option<Arc<tokio::sync::RwLock<crate::frames::FrameRegistry>>>,
    pub session_log: Option<Arc<Mutex<crate::session_log::SessionLog>>>,
    pub recording_registry: Option<Arc<tokio::sync::RwLock<crate::recording::RecordingRegistry>>>,
    pub session_registry: Option<crate::display::SharedSessionRegistry>,
    pub snapshot_dir: Option<PathBuf>,
    pub project_root_for_changes: Option<PathBuf>,
    /// Runtime-only daemon settings that may differ from persisted
    /// `intendant.toml` because of CLI flags such as `--agent` or
    /// `--no-presence`.
    pub runtime_settings: RuntimeSettingsState,
    /// Shared handle to the live `FileWatcher`, used to serve the per-round
    /// history endpoints (GET history, POST rollback/redo/prune). The same
    /// mutex guards snapshot creation so concurrent rollback from the web
    /// gateway and snapshot-on-round-complete can't race.
    pub file_watcher: Option<crate::file_watcher::SharedFileWatcher>,
}

impl ActiveSessionState {
    #[allow(dead_code)]
    pub fn empty() -> SharedActiveSession {
        Arc::new(tokio::sync::RwLock::new(Self {
            daemon_session_id: None,
            query_ctx: None,
            frame_registry: None,
            session_log: None,
            recording_registry: None,
            session_registry: None,
            snapshot_dir: None,
            project_root_for_changes: None,
            runtime_settings: RuntimeSettingsState::default(),
            file_watcher: None,
        }))
    }
}

pub type SharedActiveSession = Arc<tokio::sync::RwLock<ActiveSessionState>>;

#[derive(Clone, Default)]
pub struct RuntimeSettingsState {
    pub external_agent:
        Option<Arc<tokio::sync::RwLock<Option<crate::external_agent::AgentBackend>>>>,
    pub presence_enabled: Option<bool>,
    /// Durable config root for the Settings surface. This is the served
    /// project root on rooted daemons and the daemon state root when
    /// projectless; it is intentionally independent of
    /// `project_root_for_changes` so settings never mint file/sandbox scope.
    pub settings_root: Option<PathBuf>,
    /// Codex home whose account-scoped model cache should drive pickers.
    /// Resolved once at gateway startup so tests can inject/omit it without
    /// settings helpers consulting the machine's live home.
    pub codex_home: Option<PathBuf>,
}

/// Context for answering presence tool queries from browser-side live models.
/// Shared across all WebSocket connections (read-only for query tools).
#[derive(Clone)]
pub struct WebQueryCtx {
    pub agent_state: Arc<Mutex<AgentStateSnapshot>>,
    pub project_root: PathBuf,
    pub log_dir: PathBuf,
    /// Server-authoritative presence session (event window + checkpoint state).
    pub presence_session: Option<Arc<Mutex<crate::presence::PresenceSession>>>,
    /// Shared context injection queue for mid-task interjections.
    pub context_injection: Option<crate::event::ContextInjectionQueue>,
}

/// Debug state for the voice model, tracked server-side from WebSocket messages.
#[derive(Clone, Debug, Default, Serialize)]
pub struct VoiceDebugState {
    pub connected: bool,
    pub voice_log_count: u32,
    pub last_voice_log: String,
}

/// Voice + WebRTC runtime config sent to the web frontend via `/config`.
///
/// Scoped to *runtime config only* — the voice provider, the active
/// model, audio sample rates, and WebRTC ICE servers. Identity-shaped
/// fields (host label, version, git sha) moved out of `/config` and
/// into the Agent Card served at `/.well-known/agent-card.json`: see
/// [`crate::peer::AgentCard`] and [`crate::peer::AgentCard::local_intendant`].
/// That's the single source of truth for who this daemon is and what
/// it can do, and keeping `/config` narrow makes it less likely that
/// future runtime config additions re-blur the boundary.
#[derive(Clone, Debug, Serialize)]
pub struct WebGatewayConfig {
    /// Browser live-audio **voice** provider (Gemini Live by default) — NOT
    /// the chat/agent provider. `PROVIDER=mock` and chat provider selection
    /// deliberately do not affect this pair, and nothing should render it
    /// as the daemon's chat provider (that once made keyless daemons claim
    /// to run gemini). Kept as the bare `provider`/`model` wire keys for
    /// compatibility with hosted pages older or newer than this daemon.
    pub provider: String,
    /// Browser live-audio **voice** model. See `provider` above.
    pub model: String,
    /// Effective server-side presence state for this running daemon. This is
    /// intentionally runtime-scoped, because `--no-presence` can override the
    /// persisted `[presence] enabled` setting.
    #[serde(default)]
    pub presence_enabled: bool,
    /// Effective external-agent backend selected for this daemon at startup.
    /// The voice provider/model above remain scoped to browser live audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_agent: Option<String>,
    pub input_sample_rate: u32,
    pub output_sample_rate: u32,
    /// Whether server-side transcription is enabled (browser should send user_audio).
    #[serde(default)]
    pub transcription_enabled: bool,
    /// ICE servers for WebRTC peer connections (STUN/TURN).
    /// Empty by default (local-only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ice_servers: Vec<crate::display::IceServer>,
    /// Whether the *federated* (peer-to-peer) display path may negotiate
    /// H.264. Default false ⇒ the browser pins VP8 for federation (the
    /// safe default for lossy TURN-relayed paths). When true the browser
    /// prefers H.264, allowing the peer's federated H.264 layer
    /// (quarter-resolution, capped bitrate, periodic IDRs, same-SSRC NACK,
    /// small slices) to be selected. Does NOT affect the *local* DisplaySlot
    /// path, which already defaults codec order. Sourced from
    /// `[webrtc].federation_allow_h264` in intendant.toml.
    #[serde(default)]
    pub federation_allow_h264: bool,
    /// Build stamp of the dashboard bundle this daemon serves, extracted at
    /// startup from the embedded app.html (minted there by
    /// app-html-assembler). The SPA compares it against its own stamped
    /// constant and nudges stale tabs to reload after a daemon upgrade.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app_build: String,
    /// This daemon process's boot id (the handover runtime identity),
    /// set at wiring. Every config lane carries it so a tab that hears
    /// a NEW process answering on the same origin — a handover
    /// successor or a plain restart — can offer "daemon updated —
    /// reload" (HS6), one level up from the bundle stamp above.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub boot_id: String,
    /// Public peer access-request hardening. This is gateway runtime state,
    /// not browser config, so `/config` intentionally omits it.
    #[serde(skip)]
    pub peer_access_requests: crate::project::PeerAccessRequestConfig,
    /// Experimental Connect rendezvous client config. This is daemon runtime
    /// state, not browser config, so `/config` intentionally omits it.
    #[serde(skip)]
    pub connect: crate::project::ConnectConfig,
    /// Hermetic injection point for hosted-control signing tests. Production
    /// leaves this unset and uses the daemon identity store. Tests that turn
    /// the hosted lane on must provide a path under their own temp directory.
    #[serde(skip)]
    pub hosted_control_identity_path: Option<std::path::PathBuf>,
    /// Hermetic injection point paired with `hosted_control_identity_path`.
    /// Production resolves the ordinary daemon label only when the hosted
    /// lane is enabled; tests provide a fixed label instead of probing the
    /// machine's access stores or hostname.
    #[serde(skip)]
    pub hosted_control_daemon_label: Option<String>,
    /// Key path for the daemon identity that signs the agent card's
    /// `identity_attestation` block (RC-B2). Production wires the daemon
    /// identity store's key path at startup; tests inject a temp path or
    /// leave it unset, which serves the card without an attestation (and
    /// identity-paired dialers then fail closed on public-name
    /// candidates). Same hermetic-injection pattern as
    /// `hosted_control_identity_path`.
    #[serde(skip)]
    pub attestation_identity_path: Option<std::path::PathBuf>,
}

impl Default for WebGatewayConfig {
    fn default() -> Self {
        Self {
            provider: "gemini".to_string(),
            model: "gemini-2.5-flash-native-audio-preview-12-2025".to_string(),
            presence_enabled: false,
            external_agent: None,
            input_sample_rate: 16000,
            output_sample_rate: 24000,
            transcription_enabled: false,
            ice_servers: Vec::new(),
            federation_allow_h264: false,
            app_build: String::new(),
            boot_id: String::new(),
            peer_access_requests: crate::project::PeerAccessRequestConfig::default(),
            connect: crate::project::ConnectConfig::default(),
            hosted_control_identity_path: None,
            hosted_control_daemon_label: None,
            attestation_identity_path: None,
        }
    }
}

// Deliberately no Access-Control-Allow-Origin here: API responses are
// same-origin by default. Cross-origin readability is opt-in — the fleet
// Access APIs echo allowlisted origins (`HttpResponse::fleet_cors`) and the
// public bootstrap surfaces use `with_public_cors`. A blanket wildcard would let
// any website read cert-authenticated responses through a visitor's
// browser (see docs/src/trust-architecture.md).

// ── Persistent session-list index ──
// The per-session caches below already carry exact invalidation
// (len/mtime/ctime/dev/ino fingerprints); persisting the entries makes
// that validity survive daemon restarts, so a cold start re-parses only
// sessions that actually changed instead of every log in every store
// (~tens of seconds on a real corpus). One small JSON file per entry,
// written atomically via tempfile+rename: daemons sharing a HOME can only
// race toward equivalent content, never corrupt an entry. External
// stores (~/.codex, ~/.claude, ~/.kimi-code, ~/.pi/agent, ~/.gemini) are never written — the index
// mirrors them under ~/.intendant/cache/session_index/.
//
// Entries carry a per-namespace schema stamp: when the value shape changes
// in a way serde would accept silently (a removed or defaulted field),
// bumping the namespace schema turns every old entry into a cache miss so
// it is rebuilt in place under the same slot filename. Entries whose
// source path no longer exists are pruned during the preload sweep —
// deleted sessions otherwise accumulate dead index files forever.

// Stale-while-revalidate: within the TTL a cached list is fresh; past it
// (up to the stale ceiling) the cached body is served IMMEDIATELY and one
// background refresh is kicked, so an interactive dashboard never blocks
// on a rescan. Only a very stale (or absent) entry rebuilds inline.

// ---------------------------------------------------------------------------
// Per-round file snapshot history endpoints
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// File upload endpoints
// ---------------------------------------------------------------------------

// Same-origin by default (the canonical json tail carries no CORS header).

/// Check whether it is safe to mutate the project tree (rollback/redo) right
/// now. Returns `Ok(())` if idle, or an `(status_code, body_json)` pair to
/// send back as-is.
fn ensure_idle(
    agent_state: Option<&Arc<Mutex<AgentStateSnapshot>>>,
) -> Result<(), (&'static str, String)> {
    if let Some(state) = agent_state {
        let phase = state.lock().map(|g| g.phase.clone()).unwrap_or_default();
        if !presence::is_agent_idle(&phase) {
            let body = serde_json::json!({
                "error": "agent is busy, stop the turn before rolling back",
                "phase": phase,
            })
            .to_string();
            return Err(("409 Conflict", body));
        }
    }
    Ok(())
}

/// Transport-neutral core of the displays body, given an
/// already-enumerated display set: the OS enumeration resolves at the
/// production edge (`displays_api_response`), so tests inject a fixture
/// set — a real enumeration is machine state (tests-are-hermetic
/// convention), and on a session-less CI account macOS's
/// SCShareableContent call never completes at all.
pub(crate) async fn displays_response_body_from(
    displays: Vec<crate::display::DisplayInfo>,
    session_registry: &Option<crate::display::SharedSessionRegistry>,
    include_private: bool,
) -> String {
    // Annotate live capture state through the caller's visibility boundary.
    // Generic display.view callers see agent-visible capture sessions only;
    // an authenticated owner dashboard may additionally see private views.
    let mut displays: Vec<serde_json::Value> = displays
        .iter()
        .map(|d| serde_json::to_value(d).unwrap_or_else(|_| serde_json::json!({})))
        .collect();
    if let Some(sr) = session_registry.as_ref() {
        let reg = sr.read().await;
        for entry in displays.iter_mut() {
            let Some(id) = entry.get("id").and_then(|v| v.as_u64()) else {
                continue;
            };
            let session = if include_private {
                reg.get_any(id as u32)
            } else {
                reg.get(id as u32)
            };
            if let Some(session) = session {
                entry["capture_active"] = serde_json::json!(true);
                entry["agent_visible"] = serde_json::json!(session.agent_visible());
            }
        }
    }
    // Object form (normalizeDisplaysPayload accepts both): the displays
    // surface also advertises display capabilities, so dashboards derive
    // affordances like "New virtual display" instead of mirroring the
    // platform matrix.
    serde_json::to_string(&serde_json::json!({
        "displays": displays,
        "virtual_displays_available": crate::vision::virtual_displays_supported(),
    }))
    .unwrap_or_else(|_| "{\"displays\":[]}".to_string())
}

/// POST /api/diagnostics/visual-freshness + the tunnel's
/// `api_diagnostics_visual_freshness` (transport-unification design
/// §2.1, S5): the **Phase 0 visual-freshness transcript sink**
/// (task #83). `body` is browser-emitted NDJSON (one JSON record per
/// `\n`-terminated line), appended verbatim to
/// `<state_dir>/diagnostics/visual-freshness/<session>.ndjson` —
/// `state_dir` arrives from each transport edge (dispatch and the
/// tunnel arm resolve `platform::intendant_home()`), so tests inject a
/// tempdir instead of writing the live store. No parsing or schema
/// validation here — that's browser-side or post-hoc analysis on the
/// transcript. The session id is sanitized aggressively (alnum + `-` +
/// `_` only) and anything that collapses empty is rejected (400), so a
/// missing id can't accidentally produce a bare-`.ndjson` write. Each
/// transport keeps its own param decode: HTTP reads `?session_id=` +
/// the raw body; the tunnel reads session_id/body params with its
/// stricter missing-param rejections.
pub(crate) fn diagnostics_visual_freshness_api_response(
    state_dir: &Path,
    session_id_raw: &str,
    body: &[u8],
) -> ApiResponse {
    let (status, body) = match crate::diagnostics::append_visual_freshness_record_in(
        state_dir,
        session_id_raw,
        body,
    ) {
        Ok(written) => (
            200,
            serde_json::json!({"ok": true, "written": written}).to_string(),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            (400, serde_json::json!({"error": e.to_string()}).to_string())
        }
        Err(e) => (500, serde_json::json!({"error": e.to_string()}).to_string()),
    };
    bare_json_response(status, body)
}

async fn handle_diagnostics_visual_freshness(
    stream: DemuxStream,
    body_text: String,
    request_line: &str,
    state_dir: PathBuf,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // Transport-owned param decode: the session id rides the query
    // string on the HTTP lane.
    let session_id_raw: String = request_line
        .split('?')
        .nth(1)
        .and_then(|qs| qs.split_whitespace().next())
        .map(|qs| {
            qs.split('&')
                .find_map(|kv| {
                    let (k, v) = kv.split_once('=')?;
                    if k == "session_id" {
                        Some(v.to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let response = diagnostics_visual_freshness_api_response(
        &state_dir,
        &session_id_raw,
        body_text.as_bytes(),
    );
    write_api_response(stream, response, cors, fleet_origin).await;
}
