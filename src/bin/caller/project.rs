use crate::autonomy::ApprovalConfig;
use crate::error::CallerError;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Serialize, Deserialize, Default)]
#[allow(dead_code)]
pub struct ModelConfig {
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct OrchestratorConfig {
    /// Cap on concurrently running sub-agent children per parent session
    /// (spawn_sub_agent refuses beyond it). Unset = 4.
    pub max_parallel_agents: Option<usize>,
}

/// Configuration for an external MCP server to connect to as a client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
}

/// WebRTC configuration: ICE servers for STUN/TURN.
/// Configured via `[webrtc]` in intendant.toml.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebRtcConfig {
    /// ICE servers (STUN/TURN) for WebRTC peer connections.
    /// Empty by default (local-only, no STUN/TURN).
    #[serde(default)]
    pub ice_servers: Vec<WebRtcIceServerConfig>,
    /// Whether the federated (peer-to-peer) display path may negotiate
    /// H.264. Default false ⇒ federation pins VP8 in the browser (the safe
    /// default for lossy TURN-relayed paths). Set true to let federation
    /// prefer the peer's loss-resilient H.264 layer: quarter resolution,
    /// capped bitrate, periodic IDRs, same-SSRC NACK, and small slices.
    /// Threaded into the `/config` payload alongside `ice_servers`; the
    /// local (same-machine) display path is unaffected.
    #[serde(default)]
    pub federation_allow_h264: bool,
}

/// A single ICE server entry in intendant.toml `[webrtc]` configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRtcIceServerConfig {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl WebRtcConfig {
    /// Convert to the display module's `IceConfig`.
    pub fn to_ice_config(&self) -> crate::display::IceConfig {
        crate::display::IceConfig {
            ice_servers: self
                .ice_servers
                .iter()
                .map(|s| crate::display::IceServer {
                    urls: s.urls.clone(),
                    username: s.username.clone(),
                    credential: s.credential.clone(),
                })
                .collect(),
        }
    }
}

/// `[experimental]` in intendant.toml: vaulted features, all off by
/// default. A vaulted feature's code stays in the tree and runnable so it
/// can be picked back up, but production behavior must not depend on it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExperimentalConfig {
    /// CU-first routing (vaulted 2026-07-04): intercept every dispatched
    /// task with a fast vision model that either completes it on the
    /// display or escalates to the main agent. Vaulted because the extra
    /// hop adds latency to every task, and under subscription-based
    /// external agents it drags in an API-key model
    /// the deployment otherwise doesn't need. Frame-grounded dashboard
    /// dispatches (the user points at a display and issues a task) are
    /// NOT behind this flag — they are an explicit CU request, and the
    /// CU task path is the only machinery that can act on frames.
    #[serde(default)]
    pub cu_first_routing: bool,
}

/// `[readopt]` in intendant.toml: the boot auto-readopt pass — at
/// daemon boot, the dead boot's mid-work sessions (started-without-
/// terminal agenda occurrences, mid-turn interruptions, limit-parked
/// wrappers with pending work) are resume-attached under fresh wrappers
/// with a continuation nudge. See `boot_readopt`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadoptConfig {
    /// Default ON — crash recovery is the daemon's job. `enabled =
    /// false` (or `INTENDANT_BOOT_READOPT=0`) leaves dead-boot sessions
    /// down for the owner to resume by hand.
    #[serde(default = "default_readopt_enabled")]
    pub enabled: bool,
}

impl Default for ReadoptConfig {
    fn default() -> Self {
        Self {
            enabled: default_readopt_enabled(),
        }
    }
}

fn default_readopt_enabled() -> bool {
    true
}

/// `[capacity]` in intendant.toml: box-wide memory-headroom staging and
/// the resident-session admission bound. See `capacity`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapacityConfig {
    /// Default ON — resource awareness is the daemon's job. `enabled =
    /// false` disables the capacity controller entirely (no probe, no
    /// staging, no admission bound): pre-slice behavior.
    #[serde(default = "default_capacity_enabled")]
    pub enabled: bool,
    /// Resident-session bound override. Default derives one session per
    /// GiB of physical memory (clamped 8..=64; 32 when the box's memory
    /// size is unreadable). The `INTENDANT_CAPACITY_MAX_RESIDENT` env
    /// var overrides the derivation but not this key.
    #[serde(default)]
    pub max_resident_sessions: Option<usize>,
    /// Staging aggressiveness — one coarse knob, deliberately not
    /// per-threshold tuning: `"normal"` (default; defer and park per the
    /// watermarks), `"defer-only"` (pressure signals cap at defer —
    /// admissions queue, nothing parks), `"off"` (pressure staging
    /// disabled; the resident-session bound still gates). Unrecognized
    /// values read as `normal`. The `INTENDANT_CAPACITY_STAGING` env var
    /// fills in when this key is unset.
    #[serde(default)]
    pub staging: Option<String>,
}

impl Default for CapacityConfig {
    fn default() -> Self {
        Self {
            enabled: default_capacity_enabled(),
            max_resident_sessions: None,
            staging: None,
        }
    }
}

fn default_capacity_enabled() -> bool {
    true
}

/// `[landing_shepherd]` in intendant.toml: the daemon-side closed-loop
/// watch over the fleet's open PRs (armed-DIRTY conflicts, queue
/// ejections, auto-merge disarms, armed-but-never-queued stalls) that
/// wakes the owning session or parks a needs-you agenda item. See
/// `landing_shepherd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandingShepherdConfig {
    /// Default ON — the shepherd is the fleet-wide backstop for armed
    /// landings nobody is watching; it degrades silently when `gh` is
    /// absent. `enabled = false` (or `INTENDANT_LANDING_SHEPHERD=0`)
    /// turns the watch off.
    #[serde(default = "default_landing_shepherd_enabled")]
    pub enabled: bool,
    /// Poll cadence override in seconds (default 60, floor 5).
    #[serde(default)]
    pub poll_secs: Option<u64>,
    /// Armed-but-never-queued stall grace override in seconds
    /// (default 300, floor 30).
    #[serde(default)]
    pub stall_secs: Option<u64>,
}

impl Default for LandingShepherdConfig {
    fn default() -> Self {
        Self {
            enabled: default_landing_shepherd_enabled(),
            poll_secs: None,
            stall_secs: None,
        }
    }
}

fn default_landing_shepherd_enabled() -> bool {
    true
}

/// `[integrations]` in intendant.toml — non-secret configuration for
/// external service integrations. Credentials never live here: the
/// GitHub App key and ids are sealed in OS-keystore custody
/// (`key_custody::GITHUB_APP_ENTRY`); this section carries only what an
/// operator could state aloud — which repos to watch, how often to poll.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IntegrationsConfig {
    #[serde(default)]
    pub github: GithubIntegrationConfig,
}

/// `[integrations.github]`: the GitHub App integration's watch set.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GithubIntegrationConfig {
    /// Repositories to watch, as `"owner/repo"` strings. The effective
    /// watch set is this list ∩ the App installation's repos; the status
    /// surface shows both sides rather than silently skipping.
    #[serde(default)]
    pub repos: Vec<String>,
    /// Poll cadence override in minutes (default 5, floor 1) — consumed
    /// by the PR scanner slice.
    #[serde(default)]
    pub poll_minutes: Option<u64>,
}

/// Computer use configuration: provider/model overrides for tasks that involve
/// visual grounding (reference frames). Configured via `[computer_use]` in
/// intendant.toml or `CU_PROVIDER`/`CU_MODEL` env vars.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComputerUseConfig {
    /// Provider name (e.g. "anthropic", "gemini").
    #[serde(default)]
    pub provider: Option<String>,
    /// Model name (e.g. "claude-haiku-4-5-20251001", "gemini-2.5-flash").
    #[serde(default)]
    pub model: Option<String>,
    /// Display backend for input/screenshot. Default: "auto" (detect from env).
    /// Values: "x11", "wayland", "macos", "windows", "auto".
    #[serde(default = "default_backend")]
    pub backend: String,
}

fn default_backend() -> String {
    "auto".to_string()
}

/// Configuration for external agent backends.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExternalAgentConfig {
    /// Default backend when --agent is not specified. None means use native agent.
    #[serde(default)]
    pub default_backend: Option<String>,
    /// Codex app-server settings.
    #[serde(default)]
    pub codex: CodexConfig,
    /// Claude Code settings.
    #[serde(default)]
    pub claude_code: ClaudeCodeConfig,
    /// Kimi Code settings.
    #[serde(default)]
    pub kimi: KimiConfig,
    /// Pi coding-agent settings.
    #[serde(default)]
    pub pi: PiConfig,
    /// Google Antigravity CLI settings.
    #[serde(default)]
    pub agy: AgyConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexConfig {
    /// Path or command name for the codex binary.
    #[serde(default = "default_codex_command")]
    pub command: String,
    /// Path or command name for the *managed-capable* codex binary (the
    /// Intendant-aware Codex fork). `managed_context = "managed"` only
    /// works against that fork, so when this is set, managed sessions
    /// spawn it instead of `command`; vanilla sessions always use
    /// `command`. Unset: managed sessions fall back to `command` (legacy
    /// setups that point `command` itself at the fork keep working), but
    /// the dashboard flags the ambiguity.
    #[serde(default)]
    pub managed_command: Option<String>,
    /// Model to use (e.g. "o4-mini", "codex-mini-latest").
    #[serde(default)]
    pub model: Option<String>,
    /// Approval policy: "untrusted", "on-request", or "never".
    #[serde(default = "default_codex_approval_policy")]
    pub approval_policy: String,
    /// Sandbox mode within Codex.
    #[serde(default = "default_codex_sandbox")]
    pub sandbox: String,
    /// Reasoning effort passed to Codex for reasoning-capable models.
    /// Codex's `-c model_reasoning_effort=...` — accepted values:
    /// `"none" | "minimal" | "low" | "medium" | "high" | "xhigh" |
    /// "max" | "ultra"`. Empty = Codex default.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Optional Codex service-tier default for Intendant-managed Codex
    /// sessions. Empty / omitted inherits Codex's own config and account
    /// defaults. `"priority"` enables Fast, `"flex"` requests Flex, and
    /// `"standard"` sends an explicit `serviceTier: null` to opt out of Fast
    /// for managed sessions.
    #[serde(default)]
    pub service_tier: Option<String>,
    /// Whether to enable the Responses API `web_search` tool for this
    /// session. Maps to `codex --search` / `-c tool_suggest.web_search=true`.
    #[serde(default)]
    pub web_search: bool,
    /// Allow outbound network inside the `workspace-write` sandbox. Maps to
    /// `-c sandbox_workspace_write.network_access=true`. Ignored when
    /// sandbox is `read-only` or `danger-full-access`.
    #[serde(default)]
    pub network_access: bool,
    /// Extra writable roots beyond the project root. Each entry is passed
    /// as `--add-dir <PATH>` to Codex. Absolute paths only; relative paths
    /// are resolved against the project root at dispatch time.
    #[serde(default)]
    pub writable_roots: Vec<String>,
    /// Managed Codex context capability. `vanilla` is vanilla/fork-safe:
    /// Codex keeps its normal compaction behavior and Intendant does not
    /// advertise or enforce same-thread context rewinds. `managed` enables
    /// Intendant's managed Codex protocol: proactive rewinds/fissions,
    /// disabled auto-compaction, item-anchor rollback, developer-primer
    /// injection, and same-thread restore/backout. This currently requires
    /// the Intendant-aware Codex fork.
    #[serde(default = "default_codex_managed_context", alias = "context_recovery")]
    pub managed_context: String,
    /// Context snapshot archive mode for the Activity -> Context tab.
    /// `summary` records compact per-request visualization data and uses
    /// temporary provider traces while the session is live. `exact` persists
    /// full provider request payloads for exact raw replay. `off` disables
    /// context snapshot capture.
    #[serde(default = "default_codex_context_archive")]
    pub context_archive: String,
}

fn default_codex_command() -> String {
    "codex".to_string()
}

impl CodexConfig {
    /// The binary a session with the given managed-context setting should
    /// spawn: managed sessions prefer `managed_command` (the
    /// Intendant-aware fork), everything else — including managed
    /// sessions on legacy configs without a dedicated fork entry — uses
    /// `command`.
    pub fn effective_command(&self, managed_context_enabled: bool) -> String {
        if managed_context_enabled {
            if let Some(managed) = self
                .managed_command
                .as_deref()
                .map(str::trim)
                .filter(|cmd| !cmd.is_empty())
            {
                return managed.to_string();
            }
        }
        self.command.clone()
    }
}

fn default_codex_approval_policy() -> String {
    "on-request".to_string()
}

fn default_codex_sandbox() -> String {
    "workspace-write".to_string()
}

fn default_codex_managed_context() -> String {
    "vanilla".to_string()
}

fn default_codex_context_archive() -> String {
    "summary".to_string()
}

/// Valid Codex sandbox modes, in the order we present them in the UI.
/// Matches `codex --sandbox <MODE>` exactly — the string flows through the
/// stack unchanged and is sent verbatim to `thread/start`.
pub const CODEX_SANDBOX_MODES: &[&str] = &["read-only", "workspace-write", "danger-full-access"];

/// Valid Codex approval policies, in the order we present them.
/// Matches `codex --ask-for-approval <POLICY>`.
/// `"on-failure"` is deprecated upstream so we leave it out of the UI set.
pub const CODEX_APPROVAL_POLICIES: &[&str] = &["untrusted", "on-request", "never"];

/// Valid Codex reasoning-effort values, in the order we present them.
/// `""` is a sentinel for "use the model's default" so the UI can offer
/// "default" as a menu choice without introducing a separate Option<String>
/// juggling layer. All other values map straight to
/// `-c model_reasoning_effort=...`.
pub const CODEX_REASONING_EFFORTS: &[&str] = &[
    "", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// One entry in the Codex model picker catalog exposed to dashboard clients.
///
/// Codex itself remains the final authority (and the custom-id escape keeps
/// staged/account-specific models usable), but keeping this compatibility
/// snapshot on the daemon means every frontend derives the same model and
/// effort vocabulary instead of carrying its own copy.
#[derive(Debug, Clone, Copy)]
pub struct CodexModelCatalogEntry {
    pub id: &'static str,
    pub display_name: &'static str,
    pub default_reasoning_effort: &'static str,
    pub reasoning_efforts: &'static [&'static str],
}

const CODEX_EFFORTS_THROUGH_XHIGH: &[&str] = &["low", "medium", "high", "xhigh"];
const CODEX_EFFORTS_THROUGH_MAX: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const CODEX_EFFORTS_THROUGH_ULTRA: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

/// Conservative offline Codex picker fallback. The dashboard replaces this
/// with Codex's signed-in-account catalog whenever `models_cache.json` is
/// available. Keep only actual Codex CLI model ids here; account/API aliases
/// belong in the live catalog (or the picker's custom-id escape), not this
/// fallback.
pub const CODEX_MODEL_CATALOG: &[CodexModelCatalogEntry] = &[
    CodexModelCatalogEntry {
        id: "gpt-5.6-sol",
        display_name: "GPT-5.6-Sol",
        default_reasoning_effort: "medium",
        reasoning_efforts: CODEX_EFFORTS_THROUGH_ULTRA,
    },
    CodexModelCatalogEntry {
        id: "gpt-5.6-terra",
        display_name: "GPT-5.6-Terra",
        default_reasoning_effort: "medium",
        reasoning_efforts: CODEX_EFFORTS_THROUGH_ULTRA,
    },
    CodexModelCatalogEntry {
        id: "gpt-5.6-luna",
        display_name: "GPT-5.6-Luna",
        default_reasoning_effort: "medium",
        reasoning_efforts: CODEX_EFFORTS_THROUGH_MAX,
    },
    CodexModelCatalogEntry {
        id: "gpt-5.5",
        display_name: "GPT-5.5",
        default_reasoning_effort: "medium",
        reasoning_efforts: CODEX_EFFORTS_THROUGH_XHIGH,
    },
    CodexModelCatalogEntry {
        id: "gpt-5.3-codex-spark",
        display_name: "GPT-5.3-Codex-Spark",
        default_reasoning_effort: "high",
        reasoning_efforts: CODEX_EFFORTS_THROUGH_XHIGH,
    },
    CodexModelCatalogEntry {
        id: "gpt-5.4",
        display_name: "GPT-5.4",
        default_reasoning_effort: "medium",
        reasoning_efforts: CODEX_EFFORTS_THROUGH_XHIGH,
    },
    CodexModelCatalogEntry {
        id: "gpt-5.4-mini",
        display_name: "GPT-5.4-Mini",
        default_reasoning_effort: "medium",
        reasoning_efforts: CODEX_EFFORTS_THROUGH_XHIGH,
    },
];

/// Resolve exact or version-suffixed Codex model ids to the most specific
/// catalog entry (`gpt-5.6-luna-preview` must beat the shorter `gpt-5.6`
/// alias prefix).
pub fn codex_model_catalog_entry(model: &str) -> Option<&'static CodexModelCatalogEntry> {
    CODEX_MODEL_CATALOG
        .iter()
        .filter(|entry| {
            model
                .strip_prefix(entry.id)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
        })
        .max_by_key(|entry| entry.id.len())
}
pub const CODEX_STANDARD_SERVICE_TIER: &str = "standard";

/// Normalize a user-supplied sandbox value to one of `CODEX_SANDBOX_MODES`.
/// Unknown or empty values fall back to the safest real policy
/// (`workspace-write`) so a config typo can't silently escalate privileges.
pub fn normalize_sandbox_mode(input: &str) -> String {
    let trimmed = input.trim();
    if CODEX_SANDBOX_MODES.contains(&trimmed) {
        trimmed.to_string()
    } else {
        default_codex_sandbox()
    }
}

/// Normalize a user-supplied approval policy to one of
/// `CODEX_APPROVAL_POLICIES`. Unknown values fall back to `on-request`
/// (the project default) rather than silently disabling approvals.
pub fn normalize_approval_policy(input: &str) -> String {
    let trimmed = input.trim();
    if CODEX_APPROVAL_POLICIES.contains(&trimmed) {
        trimmed.to_string()
    } else {
        default_codex_approval_policy()
    }
}

/// Normalize a user-supplied reasoning effort. Empty / unknown values map
/// to `None` (use the model default). Known values map to `Some(value)`
/// so the caller can drop the key entirely when Codex should pick.
pub fn normalize_reasoning_effort(input: Option<&str>) -> Option<String> {
    let s = input.map(|v| v.trim()).unwrap_or("");
    if s.is_empty() {
        return None;
    }
    if CODEX_REASONING_EFFORTS
        .iter()
        .any(|e| !e.is_empty() && *e == s)
    {
        Some(s.to_string())
    } else {
        None
    }
}

pub fn normalize_codex_service_tier(input: Option<&str>) -> Option<String> {
    let s = input.map(str::trim).unwrap_or("");
    if s.is_empty() {
        return None;
    }
    match s.to_ascii_lowercase().as_str() {
        "inherit" | "default" | "auto" | "codex" => None,
        "fast" | "priority" => Some("priority".to_string()),
        "standard" | "normal" | "none" | "off" | "clear" | "disabled" | "false" | "0" => {
            Some(CODEX_STANDARD_SERVICE_TIER.to_string())
        }
        "flex" => Some("flex".to_string()),
        _ => Some(s.to_string()),
    }
}

pub fn codex_service_tier_is_standard_clear(tier: &str) -> bool {
    normalize_codex_service_tier(Some(tier)).as_deref() == Some(CODEX_STANDARD_SERVICE_TIER)
}

pub fn normalize_codex_managed_context(input: &str) -> String {
    match input.trim().to_ascii_lowercase().as_str() {
        "managed" | "patched" | "intendant" | "on" | "true" | "enabled" | "1" => {
            "managed".to_string()
        }
        // Everything else maps to the fork-safe default — both the
        // deliberate vanilla aliases ("vanilla"/"off"/"false"/"disabled"/"0")
        // and unrecognized typos. Config ingestion points use
        // `codex_managed_context_is_recognized` to tell them apart and warn.
        _ => "vanilla".to_string(),
    }
}

/// Whether `input` is a deliberate managed-context value (any managed or
/// vanilla alias accepted by [`normalize_codex_managed_context`], or empty =
/// "use the default"). Unrecognized values still normalize to `"vanilla"`,
/// silently disabling the feature on a typo like `"managd"` — callers that
/// ingest config (TOML load, control-plane setters) should check this and
/// warn. Kept separate so the normalizer itself stays pure.
pub fn codex_managed_context_is_recognized(input: &str) -> bool {
    matches!(
        input.trim().to_ascii_lowercase().as_str(),
        // managed aliases
        "managed" | "patched" | "intendant" | "on" | "true" | "enabled" | "1"
        // vanilla aliases (explicitly recognized rather than typo-fallback)
        | "vanilla" | "off" | "false" | "disabled" | "0"
        // empty = "use the default"
        | ""
    )
}

pub fn codex_managed_context_enabled(mode: &str) -> bool {
    normalize_codex_managed_context(mode) == "managed"
}

pub fn normalize_codex_context_archive(input: &str) -> String {
    match input.trim().to_ascii_lowercase().as_str() {
        "exact" | "full" | "raw" | "on" | "true" | "1" => "exact".to_string(),
        "off" | "none" | "disabled" | "false" | "0" => "off".to_string(),
        _ => "summary".to_string(),
    }
}

/// Companion of [`codex_managed_context_is_recognized`] for the context
/// archive mode: unrecognized values normalize to `"summary"`; warn at the
/// config ingestion points instead of silently absorbing typos.
pub fn codex_context_archive_is_recognized(input: &str) -> bool {
    matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "summary"
            | "exact"
            | "full"
            | "raw"
            | "on"
            | "true"
            | "1"
            | "off"
            | "none"
            | "disabled"
            | "false"
            | "0"
            | ""
    )
}

pub fn codex_context_archive_exact(mode: &str) -> bool {
    normalize_codex_context_archive(mode) == "exact"
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            command: default_codex_command(),
            managed_command: None,
            model: None,
            approval_policy: default_codex_approval_policy(),
            sandbox: default_codex_sandbox(),
            reasoning_effort: None,
            service_tier: None,
            web_search: false,
            network_access: false,
            writable_roots: Vec::new(),
            managed_context: default_codex_managed_context(),
            context_archive: default_codex_context_archive(),
        }
    }
}

/// Billing authority for one supervised Claude Code process. Never selects
/// another authority implicitly when the chosen one is unavailable.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum ClaudeAuthMode {
    #[default]
    Subscription,
    ApiKey,
}

impl ClaudeAuthMode {
    pub const ALL: [Self; 2] = [Self::Subscription, Self::ApiKey];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::ApiKey => "api-key",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "subscription" => Ok(Self::Subscription),
            "api-key" => Ok(Self::ApiKey),
            _ => Err("Claude Code billing must be subscription or api-key".to_string()),
        }
    }
}

/// Public wire values are optional but, when present, must name a billing
/// source exactly. Session overlays retain raw values so corrupted persisted
/// settings are rejected when applied instead of being discarded on read.
pub fn deserialize_optional_claude_auth_mode<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|value| ClaudeAuthMode::parse(&value).map(|mode| mode.as_str().to_string()))
        .transpose()
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeCodeConfig {
    /// Path or command name for the claude binary.
    #[serde(default = "default_claude_code_command")]
    pub command: String,
    /// Explicit billing authority, latched at process spawn.
    #[serde(default)]
    pub auth_mode: ClaudeAuthMode,
    /// Model to use.
    #[serde(default)]
    pub model: Option<String>,
    /// Permission mode: "default", "acceptEdits", "plan", "auto",
    /// "dontAsk", or "bypassPermissions" ("manual" is the CLI's alias for
    /// "default"). "auto" (classifier-based approvals) became a real CLI
    /// mode in 2.1.x — configs that predate Intendant 2026-07-04 and still
    /// carry the old shipped default "auto" now get that documented mode
    /// instead of the historical coercion to "default".
    #[serde(default = "default_claude_code_permission_mode")]
    pub permission_mode: String,
    /// Allowed tools list (empty = all).
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Reasoning-effort level passed as `--effort`: "low", "medium",
    /// "high", "xhigh", "max", or "ultracode" (2.1.203+: xhigh with the
    /// ultracode meta-mode on). `None` omits the flag (CLI default).
    #[serde(default)]
    pub effort: Option<String>,
    /// Hard per-session dollar backstop passed as `--max-budget-usd`
    /// (print mode; CLI-enforced, cumulative across the process AND its
    /// resumes). On exceed the CLI ends every further turn with a
    /// `result` of subtype `error_max_budget_usd` (probed on 2.1.206),
    /// surfaced as a backend error with a recovery hint. `None` omits the
    /// flag. Complements goal budgets: goals measure fresh tokens and
    /// steer the model; this is the CLI's own hard stop.
    #[serde(default)]
    pub max_budget_usd: Option<f64>,
}

fn default_claude_code_command() -> String {
    "claude".to_string()
}

fn default_claude_code_permission_mode() -> String {
    "default".to_string()
}

/// Canonical Claude Code reasoning-effort vocabulary (the CLI's `--effort`
/// levels, 2.1.203+), in escalation order. Single source of truth: the
/// settings payload's `claude_efforts` list, the daemon-default "Claude
/// reasoning" rows, the New Session pane's effort select, and the
/// session-config dialog all derive from or are pinned to this list by
/// `claude_effort_mirrors_carry_the_canonical_vocabulary` — extend the list
/// and every mirror in the same change.
pub const CLAUDE_EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultracode"];

/// Canonicalize a Claude Code reasoning-effort level. The CLI accepts the
/// [`CLAUDE_EFFORTS`] vocabulary; empty and "default" mean "don't pass the
/// flag". Unknown values pass through trimmed for forward compatibility
/// with newer CLIs.
pub fn normalize_claude_effort(effort: Option<&str>) -> Option<String> {
    let trimmed = effort.map(str::trim).filter(|s| !s.is_empty())?;
    let lowered = trimmed.to_ascii_lowercase();
    match lowered.as_str() {
        "default" | "inherit" => None,
        level if CLAUDE_EFFORTS.contains(&level) => Some(lowered),
        _ => Some(trimmed.to_string()),
    }
}

/// The Claude Code CLI's model-alias vocabulary: the four family words its
/// `--model` help documents ("Model alias (e.g. 'fable', 'opus', 'sonnet',
/// 'haiku') or full model ID (e.g. 'claude-fable-5')"). Verified firsthand
/// against CC 2.1.220 (2026-07-26): the binary's alias map resolves
/// {fable→claude-fable-5, opus→claude-opus-5, sonnet→claude-sonnet-5,
/// haiku→claude-haiku-4-5}, and live `--model` probes accept each alias and
/// full id while refusing bare family-version forms ("fable-5", "opus-5").
pub const CLAUDE_MODEL_ALIASES: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

/// True when a model string is in the CLI's accepted shape: one of the
/// [`CLAUDE_MODEL_ALIASES`] or a full `claude-*` id (the namespace every
/// registry id carries; unknown `claude-*` ids stay recognized for forward
/// compatibility with newer models).
pub fn claude_model_is_recognized(model: &str) -> bool {
    CLAUDE_MODEL_ALIASES.contains(&model) || model.starts_with("claude-")
}

/// Canonicalize a Claude Code model selection. Empty, "default", and
/// "inherit" mean "no pin" (the CLI picks its configured default — neither
/// is ever a model id or alias, so both are safe clear sentinels). Aliases
/// and full `claude-*` ids pass through untouched. A bare family-version
/// form — an alias word plus a dashed version tail, "fable-5" — is the
/// dropped-prefix mistake the CLI refuses at spawn ("There's an issue with
/// the selected model", proven live 2026-07-26 against CC 2.1.220), so it
/// canonicalizes to the `claude-` full id the CLI does accept. Anything
/// else passes through trimmed for forward compatibility.
pub fn normalize_claude_model(model: Option<&str>) -> Option<String> {
    let trimmed = model.map(str::trim).filter(|s| !s.is_empty())?;
    if matches!(trimmed, "default" | "inherit") {
        return None;
    }
    if !claude_model_is_recognized(trimmed) {
        if let Some((family, version)) = trimmed.split_once('-') {
            if CLAUDE_MODEL_ALIASES.contains(&family)
                && !version.is_empty()
                && version.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            {
                return Some(format!("claude-{trimmed}"));
            }
        }
    }
    Some(trimmed.to_string())
}

/// Canonicalize a Claude Code permission mode. The CLI's modes on 2.1.206
/// are `default` (alias `manual`), `acceptEdits`, `plan`, `auto`
/// (classifier-based approvals), `dontAsk` (auto-deny anything that would
/// prompt), and `bypassPermissions` — all probed accepted. `auto` was once
/// coerced to `default` here (pre-2.1.83 CLIs silently coerced it); now
/// that it is a documented mode it passes through. Unknown values pass
/// through trimmed for forward compatibility with newer CLIs.
/// Canonical Claude Code permission-mode vocabulary — the normalizer's
/// output set, in display order. The frontend mirrors (the dashboard
/// selects in `static/app/20-shell.html` and `static/app/21-access-dialogs.html`,
/// the Station pane mode gate in `static/app/34-station-panes.js`, and the
/// station-web pill row in `crates/station-web/src/hud/panels.rs`) are
/// pinned to this list by
/// `claude_permission_mode_mirrors_carry_the_canonical_vocabulary` — extend
/// the list and every mirror in the same change.
pub const CLAUDE_PERMISSION_MODES: [&str; 6] = [
    "default",
    "acceptEdits",
    "plan",
    "auto",
    "dontAsk",
    "bypassPermissions",
];

pub fn normalize_claude_permission_mode(mode: &str) -> String {
    let trimmed = mode.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "" | "default" | "manual" => "default".to_string(),
        "acceptedits" | "accept-edits" | "accept_edits" => "acceptEdits".to_string(),
        "plan" => "plan".to_string(),
        "auto" => "auto".to_string(),
        "dontask" | "dont-ask" | "dont_ask" => "dontAsk".to_string(),
        "bypasspermissions" | "bypass-permissions" | "bypass_permissions" => {
            "bypassPermissions".to_string()
        }
        _ => trimmed.to_string(),
    }
}

impl Default for ClaudeCodeConfig {
    fn default() -> Self {
        Self {
            command: default_claude_code_command(),
            auth_mode: ClaudeAuthMode::default(),
            model: None,
            permission_mode: default_claude_code_permission_mode(),
            effort: None,
            allowed_tools: Vec::new(),
            max_budget_usd: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KimiConfig {
    /// Path or command name for the Kimi Code binary.
    #[serde(default = "default_kimi_command")]
    pub command: String,
    /// Model to use. Unset delegates to Kimi's configured default.
    #[serde(default)]
    pub model: Option<String>,
    /// Thinking-effort override. Unset delegates to Kimi's model default.
    #[serde(default)]
    pub thinking: Option<String>,
    /// Permission mode: `manual`, `auto`, or `yolo`.
    #[serde(default = "default_kimi_permission_mode")]
    pub permission_mode: String,
    /// Optional exact active-tool override. `None` delegates to Kimi's
    /// native profile defaults, `Some([])` disables all optional tools, and
    /// a non-empty list enables exactly those named tools.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// Start the session in Kimi's plan mode.
    #[serde(default)]
    pub plan_mode: bool,
    /// Enable Kimi's native swarm/sub-agent mode.
    #[serde(default)]
    pub swarm_mode: bool,
    /// One-shot anchor-fork trim carried through an in-memory project clone.
    /// Never accepted from or persisted to `intendant.toml`.
    #[serde(skip)]
    pub kimi_fork_rollback_turns: Option<u32>,
    /// Serialized internal expected-head horizon for an anchor fork. Like
    /// the rollback count, this only rides an in-memory project clone.
    #[serde(skip)]
    pub kimi_fork_expected_horizon: Option<String>,
}

fn default_kimi_command() -> String {
    "kimi".to_string()
}

fn default_kimi_permission_mode() -> String {
    "manual".to_string()
}

/// Canonicalize Kimi's permission policy. `default` names Kimi's
/// interactive/manual policy; unknown authority-bearing values fail closed
/// to `manual` instead of reaching the adapter or widening permissions.
pub fn normalize_kimi_permission_mode(mode: &str) -> String {
    match mode.trim().to_ascii_lowercase().as_str() {
        "" | "default" | "manual" => "manual".to_string(),
        "auto" => "auto".to_string(),
        "yolo" | "bypass" | "bypasspermissions" | "bypass-permissions" | "bypass_permissions" => {
            "yolo".to_string()
        }
        _ => "manual".to_string(),
    }
}

/// Canonicalize a Kimi thinking override. Empty and explicit inherit
/// sentinels leave Kimi's configured model default in control.
pub fn normalize_kimi_thinking(thinking: Option<&str>) -> Option<String> {
    let trimmed = thinking.map(str::trim).filter(|value| !value.is_empty())?;
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "default" | "inherit" | "global"
    ) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Canonicalize a Kimi active-tool override without collapsing an explicit
/// empty list into the inherited/default state.
pub fn normalize_kimi_allowed_tools(tools: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for tool in tools {
        let tool = tool.trim();
        if !tool.is_empty() && !normalized.iter().any(|candidate| candidate == tool) {
            normalized.push(tool.to_string());
        }
    }
    normalized
}

impl Default for KimiConfig {
    fn default() -> Self {
        Self {
            command: default_kimi_command(),
            model: None,
            thinking: None,
            permission_mode: default_kimi_permission_mode(),
            allowed_tools: None,
            plan_mode: false,
            swarm_mode: false,
            kimi_fork_rollback_turns: None,
            kimi_fork_expected_horizon: None,
        }
    }
}

/// Configuration for Antigravity's Agent Client Protocol server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgyConfig {
    /// Executable name or path, without the `acp` subcommand.
    pub command: String,
    /// ACP model ID. Unset delegates to Antigravity.
    pub model: Option<String>,
    /// Request Antigravity's terminal sandbox with `agy acp --sandbox`.
    pub sandbox: bool,
}

impl Default for AgyConfig {
    fn default() -> Self {
        Self {
            command: "agy".to_string(),
            model: None,
            sandbox: false,
        }
    }
}

impl AgyConfig {
    pub fn model_id(&self) -> Option<&str> {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }
}

/// Configuration for the supervised Pi RPC harness.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PiConfig {
    /// Path or command name for the Pi binary.
    #[serde(default = "default_pi_command")]
    pub command: String,
    /// Model pattern or provider/model identifier. Unset delegates to Pi.
    #[serde(default)]
    pub model: Option<String>,
    /// Pi thinking level. Unset delegates to the selected model's default.
    #[serde(default)]
    pub thinking: Option<String>,
    /// Optional exact active-tool override. `None` keeps Pi's defaults,
    /// `Some([])` disables tools, and a non-empty list enables exactly those
    /// names. Intendant's approval extension still gates every mutating or
    /// unknown tool.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
}

fn default_pi_command() -> String {
    "pi".to_string()
}

impl Default for PiConfig {
    fn default() -> Self {
        Self {
            command: default_pi_command(),
            model: None,
            thinking: None,
            allowed_tools: None,
        }
    }
}

/// Canonicalize Pi's documented thinking vocabulary. Empty and explicit
/// inherit sentinels leave Pi's selected model in control; unknown values are
/// retained for forward compatibility and rejected visibly by Pi if needed.
pub fn normalize_pi_thinking(thinking: Option<&str>) -> Option<String> {
    let trimmed = thinking.map(str::trim).filter(|value| !value.is_empty())?;
    let lowered = trimmed.to_ascii_lowercase();
    match lowered.as_str() {
        "default" | "inherit" | "global" => None,
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" => Some(lowered),
        _ => Some(trimmed.to_string()),
    }
}

pub fn normalize_pi_allowed_tools(tools: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for tool in tools
        .iter()
        .map(|tool| tool.trim())
        .filter(|tool| !tool.is_empty())
    {
        if !normalized.iter().any(|candidate| candidate == tool) {
            normalized.push(tool.to_string());
        }
    }
    normalized
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct ProjectConfig {
    #[serde(default)]
    #[allow(dead_code)]
    pub model: ModelConfig,
    #[serde(default)]
    pub orchestrator: OrchestratorConfig,
    #[serde(default)]
    pub approval: ApprovalConfig,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    #[allow(dead_code)]
    pub sandbox: SandboxProjectConfig,
    #[serde(default)]
    pub presence: crate::presence::PresenceConfig,
    #[serde(default)]
    pub transcription: crate::transcription::TranscriptionConfig,
    #[serde(default)]
    pub recording: RecordingConfig,
    #[serde(default)]
    pub computer_use: ComputerUseConfig,
    #[serde(default)]
    pub agent: ExternalAgentConfig,
    #[serde(default)]
    pub live_audio: LiveAudioConfig,
    #[serde(default)]
    pub webrtc: WebRtcConfig,
    /// Experimental public-origin dashboard bootstrap/rendezvous client.
    /// Disabled by default; see [`ConnectConfig`].
    #[serde(default)]
    pub connect: ConnectConfig,
    /// `[experimental]` section — vaulted features that stay runnable
    /// but must not shape production behavior. See [`ExperimentalConfig`].
    #[serde(default)]
    pub experimental: ExperimentalConfig,
    /// `[integrations]` section — non-secret external-integration
    /// configuration (watch lists, cadences). See [`IntegrationsConfig`].
    #[serde(default)]
    pub integrations: IntegrationsConfig,
    /// `[capacity]` section — memory-headroom staging + the resident-
    /// session admission bound (default ON). See [`CapacityConfig`].
    #[serde(default)]
    pub capacity: CapacityConfig,
    /// `[landing_shepherd]` section — the closed-loop watch over the
    /// fleet's open PRs (default ON). See [`LandingShepherdConfig`].
    #[serde(default)]
    pub landing_shepherd: LandingShepherdConfig,
    /// `[readopt]` section — the boot auto-readopt pass (default ON).
    /// See [`ReadoptConfig`].
    #[serde(default)]
    pub readopt: ReadoptConfig,
    /// `[server]` section in intendant.toml — daemon-level settings
    /// for what this Intendant advertises to peers. See [`ServerConfig`].
    #[serde(default)]
    pub server: ServerConfig,
    /// Federated peer daemons to auto-register at startup.
    ///
    /// Each `[[peer]]` section in `intendant.toml` becomes one
    /// [`PeerConfig`] entry; the daemon hydrates them into the
    /// [`crate::peer::PeerRegistry`] after the web gateway comes up,
    /// so the dashboard shows them as known peers from first load
    /// without the user having to add each one through the UI.
    /// Peers added via the dashboard at runtime live only in the
    /// registry (and the browser's localStorage mirror) — they're
    /// not written back to `intendant.toml` automatically.
    #[serde(default, rename = "peer")]
    pub peers: Vec<PeerConfig>,
}

/// Experimental Intendant Connect rendezvous client configuration.
///
/// This does not replace mTLS dashboard access. When enabled, the daemon opens
/// outbound HTTP(S) requests to a rendezvous service that brokers WebRTC
/// dashboard-control signaling. The browser still has to verify the
/// daemon-signed WebRTC binding before using the DataChannel.
///
/// Example:
/// ```toml
/// [connect]
/// enabled = true
/// rendezvous_url = "https://connect.intendant.dev"
/// daemon_id = "my-laptop"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CustomDomainConfig {
    /// Master switch for the user-owned-name lane. There is deliberately no
    /// environment override: a checked-in/default config cannot turn this on.
    #[serde(default)]
    pub enabled: bool,
    /// Exact user-owned DNS name served by this daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// WebAuthn relying-party id. When omitted it is the exact `name`; when
    /// present it must still equal `name` so credentials cannot widen to a
    /// parent domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rp_id: Option<String>,
    /// Separate issuance ceremony. Leave false while the daemon creates its
    /// ACME account and exposes the account URI; enable only after publishing
    /// the accounturi + dns-01 CAA policy.
    #[serde(default)]
    pub acme_issuance_enabled: bool,
    /// DNS-01 provider. Credentials are supplied by the daemon's credential
    /// lease store or the named environment variable, never inline here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns: Option<CustomDomainDnsConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum CustomDomainDnsConfig {
    Cloudflare {
        zone_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_env: Option<String>,
        #[serde(default = "default_cloudflare_propagation_delay_secs")]
        propagation_delay_secs: u64,
    },
    Rfc2136 {
        /// Authoritative update endpoint (`host:port`; TCP).
        server: String,
        /// Zone apex that accepts the update.
        zone: String,
        /// TSIG key name.
        key_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret_env: Option<String>,
        #[serde(default = "default_custom_dns_ttl_secs")]
        ttl_secs: u32,
        #[serde(default = "default_rfc2136_propagation_delay_secs")]
        propagation_delay_secs: u64,
    },
}

fn default_cloudflare_propagation_delay_secs() -> u64 {
    10
}

fn default_rfc2136_propagation_delay_secs() -> u64 {
    2
}

fn default_custom_dns_ttl_secs() -> u32 {
    60
}

const MAX_CUSTOM_DNS_PROPAGATION_DELAY_SECS: u64 = 60 * 60;

fn validate_custom_dns_propagation_delay(delay_secs: u64) -> Result<(), String> {
    if delay_secs > MAX_CUSTOM_DNS_PROPAGATION_DELAY_SECS {
        return Err(format!(
            "custom_domain.dns.propagation_delay_secs must be at most {MAX_CUSTOM_DNS_PROPAGATION_DELAY_SECS} seconds"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCustomDomain {
    pub name: String,
    pub rp_id: String,
    pub origin: String,
}

fn normalize_custom_domain_name(value: &str) -> Result<String, String> {
    let normalized = value.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty()
        || normalized.len() > 253
        || !normalized.is_ascii()
        || normalized.contains('*')
    {
        return Err("custom domain must be one exact ASCII DNS name".to_string());
    }
    let labels: Vec<&str> = normalized.split('.').collect();
    if labels.len() < 2
        || normalized.parse::<std::net::IpAddr>().is_ok()
        || labels.first().is_some_and(|label| {
            label.strip_prefix("d-").is_some_and(|digest| {
                digest.len() == 20 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        })
        || labels
            .last()
            .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_digit()))
        || labels.iter().any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err(
            "custom domain must contain valid DNS labels (use the ASCII/punycode form)".to_string(),
        );
    }
    let parsed = url::Url::parse(&format!("https://{normalized}"))
        .map_err(|_| "custom domain is not a canonical ASCII/punycode DNS name".to_string())?;
    if parsed.host_str() != Some(normalized.as_str()) {
        return Err("custom domain is not a canonical ASCII/punycode DNS name".to_string());
    }
    Ok(normalized)
}

impl CustomDomainConfig {
    pub fn validated(&self) -> Result<Option<ValidatedCustomDomain>, String> {
        if !self.enabled {
            return Ok(None);
        }
        let name = self
            .name
            .as_deref()
            .ok_or_else(|| "custom_domain.name is required when enabled".to_string())
            .and_then(normalize_custom_domain_name)?;
        let rp_id = self
            .rp_id
            .as_deref()
            .map(normalize_custom_domain_name)
            .transpose()?
            .unwrap_or_else(|| name.clone());
        if rp_id != name {
            return Err("custom_domain.rp_id must equal the exact custom domain name".to_string());
        }
        if let Some(dns) = &self.dns {
            match dns {
                CustomDomainDnsConfig::Cloudflare {
                    token_env,
                    propagation_delay_secs,
                    ..
                } => {
                    validate_custom_dns_propagation_delay(*propagation_delay_secs)?;
                    crate::credential_leases::dns_credential_env_name(
                        token_env.as_deref(),
                        "CLOUDFLARE_API_TOKEN",
                        "_API_TOKEN",
                    )?;
                }
                CustomDomainDnsConfig::Rfc2136 {
                    secret_env,
                    propagation_delay_secs,
                    ..
                } => {
                    validate_custom_dns_propagation_delay(*propagation_delay_secs)?;
                    crate::credential_leases::dns_credential_env_name(
                        secret_env.as_deref(),
                        "INTENDANT_RFC2136_TSIG_SECRET",
                        "_TSIG_SECRET",
                    )?;
                }
            }
        }
        Ok(Some(ValidatedCustomDomain {
            origin: format!("https://{name}"),
            name,
            rp_id,
        }))
    }

    pub(crate) fn validated_dns_credential_fallback(
        &self,
    ) -> Result<Option<(&'static str, String)>, String> {
        if self.validated()?.is_none() {
            return Ok(None);
        }
        match &self.dns {
            Some(CustomDomainDnsConfig::Cloudflare { token_env, .. }) => {
                crate::credential_leases::dns_credential_env_name(
                    token_env.as_deref(),
                    "CLOUDFLARE_API_TOKEN",
                    "_API_TOKEN",
                )
                .map(|name| Some(("dns:cloudflare", name)))
            }
            Some(CustomDomainDnsConfig::Rfc2136 { secret_env, .. }) => {
                crate::credential_leases::dns_credential_env_name(
                    secret_env.as_deref(),
                    "INTENDANT_RFC2136_TSIG_SECRET",
                    "_TSIG_SECRET",
                )
                .map(|name| Some(("dns:rfc2136", name)))
            }
            None => Ok(None),
        }
    }

    /// Environment entry to remove from supervised child processes. This is
    /// intentionally derived without validating the domain name: a malformed
    /// lane must fail closed instead of handing its configured DNS credential
    /// to a coding-agent child.
    pub(crate) fn dns_credential_env_for_child_scrub(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let (configured, default) = match &self.dns {
            Some(CustomDomainDnsConfig::Cloudflare { token_env, .. }) => {
                (token_env.as_deref(), "CLOUDFLARE_API_TOKEN")
            }
            Some(CustomDomainDnsConfig::Rfc2136 { secret_env, .. }) => {
                (secret_env.as_deref(), "INTENDANT_RFC2136_TSIG_SECRET")
            }
            None => return None,
        };
        Some(
            configured
                .map(str::trim)
                .filter(|name| !name.is_empty() && !name.contains('=') && !name.contains('\0'))
                .unwrap_or(default)
                .to_string(),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectConfig {
    /// Master switch. Environment variable
    /// `INTENDANT_CONNECT_RENDEZVOUS_URL` also enables the client for local
    /// E2E runs without editing `intendant.toml`.
    #[serde(default)]
    pub enabled: bool,
    /// Base URL for the rendezvous service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendezvous_url: Option<String>,
    /// Public, path/query-safe daemon id at the rendezvous service. When unset,
    /// the daemon identity public key is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
    /// Optional bearer token for the rendezvous service. This is only a service
    /// authentication hook; it is not dashboard authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    /// Long-poll timeout per `/next` request.
    #[serde(default = "default_connect_poll_timeout_ms")]
    pub poll_timeout_ms: u64,
    /// Delay after transient rendezvous errors.
    #[serde(default = "default_connect_retry_delay_ms")]
    pub retry_delay_ms: u64,
    /// Reachability relay: hold a persistent control channel to Connect so the
    /// daemon's NAT'd fleet name is reachable through the relay's SNI
    /// passthrough. Opt-in and requires `relay_endpoint`; the relay never
    /// terminates TLS or gains authority (docs/src/self-hosted-rendezvous.md).
    #[serde(default)]
    pub relay_enabled: bool,
    /// `host:port` of the relay's raw passthrough port, where this daemon dials
    /// back browser connections (e.g. `relay.example.com:443`). Configure this
    /// explicitly here or with `INTENDANT_CONNECT_RELAY_ENDPOINT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_endpoint: Option<String>,
    /// Optional daemon-local hosted-control lane. This switch is deliberately
    /// independent from Connect discovery and the reachability relay: when
    /// false, fleet/relay ingress retains the discovery-only `role:none`
    /// behavior. There is intentionally no environment-variable override.
    #[serde(default)]
    pub hosted_control_enabled: bool,
    /// Optional relay peer admission: admit this daemon's paired peer
    /// daemons — TLS client certificates that resolve to an Approved,
    /// unexpired peer identity record, a daemon-side credential class
    /// minted by this daemon's own access CA that no browser keystore can
    /// hold — through fleet-name/relay ingress into the ordinary peer
    /// transport-auth ladder (peer profiles remain the sole control-depth
    /// authority). Deliberately independent from `hosted_control_enabled`
    /// in both directions, and default-off: when false, fleet/relay
    /// ingress keeps the discovery-only `role:none` refusal for every
    /// credential class, byte-identical to today. Boot-pinned: read once
    /// at gateway spawn; restart to apply. There is intentionally no
    /// environment-variable override.
    #[serde(default)]
    pub relay_peer_admission: bool,
    /// Opt-in user-owned-name control lane.
    #[serde(default)]
    pub custom_domain: CustomDomainConfig,
}

/// Rendezvous applied when `[connect] enabled = true` names no
/// `rendezvous_url` — the default hosted instance. The dashboard's
/// Connect toggle writes exactly that minimal shape.
pub const DEFAULT_CONNECT_RENDEZVOUS_URL: &str = "https://connect.intendant.dev";

impl ConnectConfig {
    pub fn effective_with_env(mut self) -> Self {
        if let Ok(url) = std::env::var("INTENDANT_CONNECT_RENDEZVOUS_URL") {
            let url = url.trim().to_string();
            if !url.is_empty() {
                self.enabled = true;
                self.rendezvous_url = Some(url);
            }
        }
        if let Ok(id) = std::env::var("INTENDANT_CONNECT_DAEMON_ID") {
            let id = id.trim().to_string();
            if !id.is_empty() {
                self.daemon_id = Some(id);
            }
        }
        if let Ok(token) = std::env::var("INTENDANT_CONNECT_TOKEN") {
            let token = token.trim().to_string();
            if !token.is_empty() {
                self.auth_token = Some(token);
            }
        }
        if let Ok(endpoint) = std::env::var("INTENDANT_CONNECT_RELAY_ENDPOINT") {
            let endpoint = endpoint.trim().to_string();
            if !endpoint.is_empty() {
                self.relay_enabled = true;
                self.relay_endpoint = Some(endpoint);
            }
        }
        if self.enabled
            && self
                .rendezvous_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .is_none()
        {
            self.rendezvous_url = Some(DEFAULT_CONNECT_RENDEZVOUS_URL.to_string());
        }
        self
    }

    /// Whether enablement is forced by `INTENDANT_CONNECT_RENDEZVOUS_URL`
    /// — the dashboard toggle can write `intendant.toml` but cannot win
    /// against the environment, so it surfaces this instead of pretending.
    pub fn env_forced() -> bool {
        std::env::var("INTENDANT_CONNECT_RENDEZVOUS_URL")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    }
}

impl Default for ConnectConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            rendezvous_url: None,
            daemon_id: None,
            auth_token: None,
            poll_timeout_ms: default_connect_poll_timeout_ms(),
            retry_delay_ms: default_connect_retry_delay_ms(),
            relay_enabled: false,
            relay_endpoint: None,
            hosted_control_enabled: false,
            relay_peer_admission: false,
            custom_domain: CustomDomainConfig::default(),
        }
    }
}

fn default_connect_poll_timeout_ms() -> u64 {
    15_000
}

fn default_connect_retry_delay_ms() -> u64 {
    1_000
}

/// On-disk shape of the daemon-scoped Connect config file: the same
/// `[connect]` table `intendant.toml` carries, alone in its own file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct DaemonConnectFile {
    #[serde(default)]
    connect: ConnectConfig,
}

/// Root carrying durable, daemon-wide settings when no project is attached.
///
/// A projectless daemon must not pretend this is a session project (doing so
/// would widen sandbox and file-watcher scope), but it still needs a durable
/// place for dashboard defaults. Its `intendant.toml` lives directly under
/// this state root.
pub fn daemon_settings_config_root() -> PathBuf {
    crate::platform::intendant_home()
}

/// The root whose `intendant.toml` a daemon-scope write targets: the
/// daemon's project root when it has one, else
/// [`daemon_settings_config_root`] — the bundled app's normal projectless
/// shape. Boot config substitution, the settings-save surface, and the
/// Connect store already resolve this way; daemon-wide mutation surfaces
/// (peer pairing, peer persistence) route through here so a projectless
/// daemon never refuses a daemon-scope write with "project root not
/// available".
pub fn daemon_config_root(project_root: Option<&Path>) -> PathBuf {
    project_root
        .map(Path::to_path_buf)
        .unwrap_or_else(daemon_settings_config_root)
}

/// Where a projectless daemon persists its Connect client config. Rooted
/// daemons keep `[connect]` in the project's `intendant.toml`; a daemon
/// with no project (the bundled app's normal shape) keeps Connect's
/// credential-bearing table in its existing owner-only file beside the
/// general daemon settings file.
pub fn daemon_connect_config_path() -> PathBuf {
    daemon_settings_config_root().join("connect.toml")
}

/// Load the daemon-scoped Connect config. An absent file is the normal
/// never-enabled state, not an error.
pub fn load_daemon_connect_config_in(path: &Path) -> Result<ConnectConfig, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ConnectConfig::default()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let file: DaemonConnectFile =
        toml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(file.connect)
}

/// Daemon-scoped Connect config at the live state-root path.
pub fn load_daemon_connect_config() -> Result<ConnectConfig, String> {
    load_daemon_connect_config_in(&daemon_connect_config_path())
}

/// Persist the daemon-scoped Connect config (atomic tmp+rename; the file
/// may carry `auth_token`, so it gets owner-only permissions like the
/// vault blob).
pub fn save_daemon_connect_config_in(path: &Path, config: &ConnectConfig) -> Result<(), String> {
    let file = DaemonConnectFile {
        connect: config.clone(),
    };
    let text =
        toml::to_string_pretty(&file).map_err(|e| format!("serialize connect config: {e}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("toml.tmp");
    write_owner_only(&tmp, &text).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("finalize {}: {e}", path.display()))
}

/// Write `contents` to `path` with owner-only permissions from the first
/// byte: the file is *created* 0600 on Unix, so there is no window where a
/// default-umask file briefly exposes the secret before a follow-up chmod
/// (the old write-then-chmod shape). A leftover file at `path` is removed
/// first — `OpenOptions::mode` only applies at creation, so truncating an
/// existing wider-mode leftover would keep its old permissions. On Windows
/// the file inherits the profile directory's default ACLs, which are
/// already private to the user.
fn write_owner_only(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let _ = std::fs::remove_file(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents.as_bytes())
}

/// Which store a Connect config round-trips through — resolved once from
/// the daemon's project root so every surface (HTTP route, dashboard
/// tunnel, boot) agrees on where the config lives.
pub(crate) enum ConnectConfigStore {
    /// Rooted daemon: `[connect]` in the project's `intendant.toml`.
    Project(PathBuf),
    /// Projectless daemon: the daemon-scoped `connect.toml` (path is
    /// explicit so tests can point it at a scratch directory — the
    /// default-path constructor hits the live state root).
    DaemonFile(PathBuf),
}

impl ConnectConfigStore {
    pub(crate) fn for_project_root(project_root: Option<&Path>) -> Self {
        match project_root {
            Some(root) => Self::Project(root.to_path_buf()),
            None => Self::DaemonFile(daemon_connect_config_path()),
        }
    }

    pub(crate) fn load(&self) -> Result<ConnectConfig, String> {
        match self {
            Self::Project(root) => Ok(Project::from_root(root.clone())
                .map_err(|e| format!("load project config: {e}"))?
                .config
                .connect),
            Self::DaemonFile(path) => load_daemon_connect_config_in(path),
        }
    }

    pub(crate) fn save(&self, config: &ConnectConfig) -> Result<(), String> {
        match self {
            Self::Project(root) => {
                let mut project = Project::from_root(root.clone())
                    .map_err(|e| format!("load project config: {e}"))?;
                project.config.connect = config.clone();
                project
                    .save_config()
                    .map_err(|e| format!("write intendant.toml: {e}"))
            }
            Self::DaemonFile(path) => save_daemon_connect_config_in(path, config),
        }
    }
}

/// Daemon-level settings for what this Intendant advertises to peers
/// and what it requires of inbound peer connections.
/// Lives under `[server]` in intendant.toml.
///
/// The CLI flag `--advertise-url` (repeatable) replaces the `advertise`
/// field when present. The selected operator list is then passed to
/// `web_gateway::resolve_advertise_urls`, where auto-detected interface
/// URLs append behind it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerConfig {
    /// IP address the web dashboard listens on. Empty/default means the
    /// current wildcard behavior: bind dual-stack `[::]` when available
    /// (accepting IPv4 too), then fall back to `0.0.0.0`.
    ///
    /// Operators should set this to `127.0.0.1` or another specific
    /// interface when using plaintext `--no-tls` for local automation.
    ///
    /// Example:
    /// ```toml
    /// [server]
    /// bind = "127.0.0.1"
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<std::net::IpAddr>,

    /// WebSocket URLs to advertise in this daemon's Agent Card,
    /// in preference order (most-preferred first). Each becomes
    /// an `IntendantWs` transport entry. Empty (the default) means
    /// "rely entirely on auto-detection" — the daemon enumerates
    /// its routable interfaces and emits one URL each.
    ///
    /// Use this when the daemon's local view of its own address
    /// doesn't match how peers reach it: NAT'd VMs reachable via
    /// a host port-forward, Tailscale tailnet URLs, named tunnels,
    /// mTLS proxy URLs, dual-stack IPv4+IPv6, etc.
    ///
    /// Example:
    /// ```toml
    /// [server]
    /// advertise = [
    ///   "wss://192.168.1.42:8765/ws",           # LAN with access certs
    ///   "wss://laptop.tail-abcd.ts.net:8443/ws" # Tailscale fallback
    /// ]
    /// ```
    #[serde(default)]
    pub advertise: Vec<String>,

    /// Inbound auth requirements for federation peers connecting to
    /// this daemon. See [`ServerAuthConfig`].
    #[serde(default)]
    pub auth: ServerAuthConfig,

    /// Native TLS-only mode for the `--web` dashboard. See
    /// [`ServerTlsConfig`]. Off by default because the gateway defaults to
    /// mTLS; enable this to serve HTTPS/WSS without client certificates.
    #[serde(default)]
    pub tls: ServerTlsConfig,

    /// Native client-certificate auth for the `--web` dashboard. See
    /// [`ServerMutualTlsConfig`].
    #[serde(default)]
    pub mtls: ServerMutualTlsConfig,

    /// Public peer access-request doorbell hardening. See
    /// [`PeerAccessRequestConfig`].
    #[serde(default)]
    pub peer_access_requests: PeerAccessRequestConfig,
}

/// Public peer access-request hardening, lives under
/// `[server.peer_access_requests]` in intendant.toml.
///
/// This controls only the unauthenticated doorbell endpoint:
/// `POST /api/peer-pairing/requests`. Approval, certificate issuance, peer
/// listing, revocation, and all normal federation traffic remain on the
/// authenticated dashboard/peer paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerAccessRequestConfig {
    /// Whether unauthenticated callers may create bounded pending access
    /// requests. The `INTENDANT_PEER_ACCESS_REQUESTS=0` environment variable
    /// still disables this at runtime even when the config is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Maximum request body size accepted by the public doorbell endpoint.
    #[serde(default = "default_peer_access_request_body_limit_bytes")]
    pub body_limit_bytes: usize,
    /// Pending request lifetime in seconds.
    #[serde(default = "default_peer_access_request_ttl_secs")]
    pub ttl_secs: i64,
    /// Global cap on simultaneously pending requests.
    #[serde(default = "default_peer_access_request_max_pending")]
    pub max_pending: usize,
    /// Cap on simultaneously pending requests from one source hint/IP.
    #[serde(default = "default_peer_access_request_max_pending_per_source")]
    pub max_pending_per_source: usize,
    /// Sliding-window duration for create-rate limits, in seconds.
    #[serde(default = "default_peer_access_request_rate_limit_window_secs")]
    pub rate_limit_window_secs: i64,
    /// Global creates allowed per rate-limit window.
    #[serde(default = "default_peer_access_request_max_creates_per_window")]
    pub max_creates_per_window: usize,
    /// Creates allowed from one source hint/IP per rate-limit window.
    #[serde(default = "default_peer_access_request_max_creates_per_source_per_window")]
    pub max_creates_per_source_per_window: usize,
}

impl Default for PeerAccessRequestConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            body_limit_bytes: default_peer_access_request_body_limit_bytes(),
            ttl_secs: default_peer_access_request_ttl_secs(),
            max_pending: default_peer_access_request_max_pending(),
            max_pending_per_source: default_peer_access_request_max_pending_per_source(),
            rate_limit_window_secs: default_peer_access_request_rate_limit_window_secs(),
            max_creates_per_window: default_peer_access_request_max_creates_per_window(),
            max_creates_per_source_per_window:
                default_peer_access_request_max_creates_per_source_per_window(),
        }
    }
}

fn default_peer_access_request_body_limit_bytes() -> usize {
    4096
}

fn default_peer_access_request_ttl_secs() -> i64 {
    10 * 60
}

fn default_peer_access_request_max_pending() -> usize {
    32
}

fn default_peer_access_request_max_pending_per_source() -> usize {
    5
}

fn default_peer_access_request_rate_limit_window_secs() -> i64 {
    60
}

fn default_peer_access_request_max_creates_per_window() -> usize {
    64
}

fn default_peer_access_request_max_creates_per_source_per_window() -> usize {
    8
}

/// Native TLS-only HTTPS/WSS for the `--web` dashboard, lives under
/// `[server.tls]` in intendant.toml. The dashboard defaults to mTLS; enabling
/// this section intentionally disables browser client-certificate auth while
/// keeping HTTPS/WSS.
///
/// When enabled, the gateway's per-connection demux gains a TLS branch:
/// an accepted connection whose first bytes are a TLS ClientHello
/// (record type `0x16`) is wrapped in a `tokio_rustls::TlsAcceptor`, and
/// the decrypted stream then flows through the existing HTTP/WebSocket
/// handling. Raw ICE-TCP (STUN-framed, RFC 4571 length-prefixed) and UDP
/// media are untouched — the first-byte check distinguishes `0x16` (TLS)
/// from the STUN length-prefix/magic-cookie pattern.
///
/// This is the pure-Rust (`rustls` + `rcgen`) path to encrypted serving,
/// available on every platform including Windows — no nginx or OpenSSL
/// dependency. It is independent of
/// [`ServerAuthConfig::advertised_transport`]'s mTLS pinning, which
/// concerns federation peer auth at a proxy layer.
///
/// Example:
/// ```toml
/// [server.tls]
/// enabled = true
/// # optional explicit cert/key (PEM); omit for installed access certs or self-signed fallback
/// # cert = "/etc/intendant/server.crt"
/// # key  = "/etc/intendant/server.key"
/// # extra SAN hostname beyond the bind IP + localhost
/// # hostname = "intendant.local"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerTlsConfig {
    /// Master switch for TLS-only mode. `false` leaves the default mTLS
    /// behavior in place. The CLI `--tls` flag ORs into this at runtime.
    #[serde(default)]
    pub enabled: bool,

    /// Optional path to a PEM-encoded certificate (chain) overriding the
    /// default cert selection. Must be paired with `key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert: Option<String>,

    /// Optional path to the PEM-encoded private key matching `cert`.
    /// PKCS#8, PKCS#1 (RSA), or SEC1 (EC) are all accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,

    /// Optional extra hostname to add to the self-signed cert's SAN list
    /// (in addition to the bind IP and `localhost`). Ignored when an
    /// explicit `cert`/`key` pair is supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
}

/// Native browser/client certificate verification for the `--web` dashboard,
/// lives under `[server.mtls]` in intendant.toml. This is the default dashboard
/// transport; the config section remains useful when an operator wants the
/// intent written explicitly or wants to configure a custom CA.
///
/// This is intentionally separate from [`ServerTlsConfig`]: TLS controls
/// encryption and browser secure-context behavior, while mTLS controls client
/// authentication. Enabling this section implies native TLS. When `ca` is not
/// configured, Intendant uses the installed access CA from the platform-specific
/// `intendant access` cert directory.
///
/// Example:
/// ```toml
/// [server.mtls]
/// enabled = true
/// # optional CA override; omit to use the installed Intendant access CA
/// # ca = "~/.intendant/access-certs/ca.crt"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerMutualTlsConfig {
    /// Explicitly require clients to present a certificate signed by the
    /// configured client CA. The CLI `--mtls` flag ORs into this at runtime.
    #[serde(default)]
    pub enabled: bool,

    /// Optional PEM CA bundle for verifying client certificates. When absent,
    /// native mTLS uses the installed Intendant access CA (`ca.crt`) if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<String>,
}

/// Advanced compatibility auth this daemon enforces on inbound peer connections.
/// Lives under `[server.auth]` in intendant.toml.
///
/// What this configures: what *peers* must present when connecting
/// to *this* daemon. The advertised counterpart is
/// [`crate::peer::AgentCard.auth`], which tells connecting peers what
/// to send. The two are normally kept consistent by the operator — if
/// `[server.auth] bearer_token` is set, the daemon's Agent Card should
/// advertise `application: Some(Bearer)` so peers know to send it.
/// Prefer dashboard/server mTLS for normal operator-facing access; bearer
/// tokens remain here for legacy deployments and non-browser clients that
/// cannot present a client certificate yet.
///
/// What it does NOT configure: outbound legacy credentials this daemon
/// sends to other peers. Those live on each `[[peer]]` block as
/// `bearer_token = "..."`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerAuthConfig {
    /// When set, inbound HTTP and WebSocket requests must carry
    /// `Authorization: Bearer <token>` matching this exact value.
    /// Missing or wrong token returns 401.
    ///
    /// `None` (the default) means no application-layer requirement.
    /// Prefer mTLS/keycard access for the dashboard and federation. This
    /// field is intentionally kept as an advanced compatibility escape
    /// hatch rather than a first-class UX path.
    ///
    /// Example:
    /// ```toml
    /// [server.auth]
    /// bearer_token = "legacy-advanced-only"
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token: Option<String>,
    /// What this daemon advertises in its Agent Card's
    /// `auth.transport` field — tells connecting peers what wire-
    /// layer auth to expect. Distinct from `bearer_token` which
    /// covers application-layer auth.
    ///
    /// Accepted values:
    ///
    /// - `"none"` (default) — advertise no transport-layer
    ///   requirement. Right for trusted-LAN federation behind a
    ///   firewall.
    /// - `"mutual-tls"` — advertise plain mTLS. Operator must enable
    ///   native `--mtls` / `[server.mtls]` so the dashboard gateway
    ///   actually enforces client certificates. The card just announces
    ///   the requirement.
    /// - `"pin-self-cert"` — advertise mTLS PLUS pin this daemon's
    ///   server cert by SHA-256 fingerprint. Daemon reads its own
    ///   `server.crt` from the access cert dir at startup, computes
    ///   the fingerprint, and embeds it in the local card's
    ///   `auth.transport = PinnedMutualTls` so connecting peers can
    ///   verify against it without the operator having to compute
    ///   and paste the fingerprint by hand. Fails startup if no
    ///   `server.crt` exists (run `intendant access setup` first).
    ///
    /// Example:
    /// ```toml
    /// [server.auth]
    /// advertised_transport = "pin-self-cert"
    /// ```
    #[serde(default = "default_advertised_transport")]
    pub advertised_transport: String,
}

/// Default value for [`ServerAuthConfig::advertised_transport`] —
/// the no-transport-requirement advertise.
fn default_advertised_transport() -> String {
    "none".to_string()
}

impl Default for ServerAuthConfig {
    /// Manual `Default` impl because the derived one would produce
    /// `advertised_transport = ""` (via `String::default()`), which
    /// `build_local_advertised_auth` rejects as invalid. The serde
    /// `default = "default_advertised_transport"` attribute only
    /// covers deserialization; programmatic construction (in tests
    /// and elsewhere) uses this impl.
    fn default() -> Self {
        Self {
            bearer_token: None,
            advertised_transport: default_advertised_transport(),
        }
    }
}

/// A federated peer daemon advertised via `intendant.toml [[peer]]`.
///
/// Two entry shapes share the block, selected by `transport`:
///
/// - **Card-driven (default, `transport` absent):** `card_url` is the
///   only required field — the registry fetches the peer's Agent Card
///   from that URL at startup, picks a supported transport, and spawns
///   the actor.
/// - **`transport = "openclaw-ws"`:** `url` (the gateway's WebSocket
///   endpoint, default port 18789) is the only required field — an
///   OpenClaw Gateway serves no Agent Card, so the daemon synthesizes
///   one locally with a single [`crate::peer::TransportSpec::OpenClawWs`]
///   entry (`role` defaults to `operator`). Bootstrap auth for the
///   pairing handshake comes from `bearer_token_env` /
///   `bearer_token_file` — never inline plaintext.
///
/// `label` is an optional display override; when absent the card's own
/// `label` field is used (for openclaw entries, the gateway host).
/// `bearer_token` is an advanced compatibility credential this daemon
/// sends when connecting out to legacy peers that still require
/// `[server.auth] bearer_token`; prefer the `_env` / `_file` reference
/// forms, which keep the secret out of the config file.
/// `via_urls` are optional connecting-side transport overrides. When
/// non-empty, the registry uses these WebSocket URLs instead of the peer's
/// advertised transports.
/// `client_cert` / `client_key` are the normal explicit mTLS path for
/// daemon-to-daemon peers when the peer issued this daemon a client identity.
///
/// Per-kind validation (which fields are required / rejected for each
/// `transport` value) happens at boot in
/// `startup::peer_boot::classify_peer_config`, not at parse time, so an
/// invalid entry degrades to a clear startup diagnostic for that one
/// peer instead of failing the whole config load.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerConfig {
    /// Transport-kind selector. Absent (the default) = card-driven
    /// Intendant federation via `card_url`. `"openclaw-ws"` = direct
    /// OpenClaw Gateway entry via `url` / `role`. Unrecognized values
    /// fail that entry loudly at boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// URL of the peer's Agent Card. Typically
    /// `https://<host>:<port>/.well-known/agent-card.json` or
    /// `http://<host>:<port>/.well-known/agent-card.json` for
    /// non-TLS local testing. Required for card-driven entries;
    /// rejected for `transport = "openclaw-ws"` entries (a gateway
    /// serves no card).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_url: Option<String>,
    /// OpenClaw Gateway WebSocket URL (`ws://host:18789` or
    /// `wss://…`). Required for `transport = "openclaw-ws"` entries;
    /// rejected otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Role this daemon takes on the OpenClaw Gateway: `"operator"`
    /// (default — drive sessions, relay messages) or `"node"` (lend
    /// capabilities back to the gateway; future slice). Only
    /// meaningful with `transport = "openclaw-ws"`; unrecognized
    /// values fail that entry loudly at boot rather than hydrating a
    /// forward-compat `Unknown` role from local config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Optional display label override. Rendered in the dashboard
    /// Daemons panel instead of `card.label` when set. Does not
    /// affect routing — the registry still keys on `card.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Outbound bearer token sent to this peer in the
    /// `Authorization: Bearer <token>` header on every HTTP and
    /// WebSocket request. The peer enforces it via its own
    /// `[server.auth] bearer_token`.
    ///
    /// Only set this when the peer's Agent Card advertises
    /// `auth.application = Some(Bearer)`. Normal dashboard and
    /// federation access should use TLS/mTLS client certificates.
    /// Prefer `bearer_token_env` / `bearer_token_file` over this
    /// inline form — they keep the secret out of the config file.
    ///
    /// Example:
    /// ```toml
    /// [[peer]]
    /// card_url = "https://wan-peer.example.com/.well-known/agent-card.json"
    /// bearer_token = "legacy-token-from-the-peer-side"
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token: Option<String>,
    /// Name of an environment variable holding the outbound bearer
    /// token — the secret-reference form of `bearer_token` (same
    /// pattern as `[custom_domain.dns] token_env`): the config names
    /// where the credential lives, never the credential itself.
    /// Resolved once at peer registration. For
    /// `transport = "openclaw-ws"` entries this is the gateway's
    /// shared bootstrap token used for the pairing handshake
    /// (`auth.token` in the `connect` frame); once the gateway host
    /// approves the pairing request, the transport persists the
    /// granted device token and the bootstrap token stops being
    /// load-bearing. At most one of `bearer_token`,
    /// `bearer_token_env`, `bearer_token_file` may be set.
    ///
    /// Example:
    /// ```toml
    /// [[peer]]
    /// transport = "openclaw-ws"
    /// url = "ws://gateway-host:18789"
    /// bearer_token_env = "OPENCLAW_GATEWAY_TOKEN"
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token_env: Option<String>,
    /// Path to a file whose (trimmed) contents are the outbound bearer
    /// token — the file-reference form of `bearer_token`, for
    /// operators who keep secrets in mode-0600 files instead of the
    /// environment. Resolved once at peer registration. Mutually
    /// exclusive with the other two token fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token_file: Option<String>,
    /// Connecting-side transport URL overrides. When non-empty, these
    /// replace the transports advertised by the peer's Agent Card.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via_urls: Vec<String>,
    /// Peer-issued mTLS client certificate PEM presented when connecting to
    /// this peer over HTTPS/WSS. Must be paired with `client_key`.
    ///
    /// The certificate must chain to the CA the peer configured for
    /// `[server.mtls]` / `--mtls-ca`; a local daemon's own access client cert
    /// only works when the peer trusts that issuing CA. When absent, TLS peer
    /// connections fall back to the installed access `client.crt` / `client.key`
    /// if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,
    /// Private key PEM for `client_cert`. Must be supplied together with
    /// `client_cert`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<String>,
    /// Operator-supplied pinned SHA-256 cert fingerprints. When
    /// non-empty, REPLACES whatever the peer's own card declares for
    /// `auth.transport` — eliminates the TOFU window for operators
    /// who got the fingerprint out-of-band (a side channel they
    /// trust more than the card itself, e.g. printed on the peer
    /// machine, sent over Signal, distributed via configuration
    /// management).
    ///
    /// Empty (the default) means "trust whatever the card claims" —
    /// follow-up B's auto-advertise feature on the peer side then
    /// pre-populates the card with the right fingerprint, which
    /// covers most cases. Override here is the explicit "I don't
    /// trust the card's claim, pin against this exact set instead."
    ///
    /// Format: same as the card's wire form — lowercase hex with
    /// optional `:` separators (OpenSSL-style). Parse failures
    /// surface as a `PeerError::Auth` at peer-registration time.
    ///
    /// Example:
    /// ```toml
    /// [[peer]]
    /// card_url = "https://wan-peer.example.com/.well-known/agent-card.json"
    /// pinned_fingerprints = [
    ///   "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899",
    /// ]
    /// ```
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_fingerprints: Vec<String>,
    /// The peer daemon's Ed25519 daemon-identity public key (base64url,
    /// unpadded), persisted at pairing (v2 invites and doorbell approval
    /// results carry it under exactly the trust class the
    /// `pinned_fingerprints` ceremony pin rides — the out-of-band invite
    /// or the fingerprint-pinned approval channel; B0 ruling P2).
    ///
    /// When set, candidates whose host is a DNS name verify the
    /// presented server certificate through the peer's identity-bound
    /// leaf attestation instead of the raw pin — the attestation binds
    /// the peer's *current* access and fleet leaves, so fleet-name and
    /// relayed dials survive certificate rotation. Absent (legacy
    /// pairings), every candidate keeps today's raw-pin behavior.
    /// Direct-IP candidates use the raw pin either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_public_key: Option<String>,
    /// Explicit URL the **browser** uses to reach this peer's HTTP
    /// port for WebRTC ICE-TCP — decoupled from the via URL the
    /// primary uses for federation.
    ///
    /// Slice 3a.2 wired `advertise_tcp_via_url` from `d.ws_url` (the
    /// primary-side via URL). That works when the browser shares
    /// the primary's network position, but breaks when the primary
    /// reaches the peer via a tunnel endpoint the browser can't use
    /// — most commonly, a `localhost:NNNN` tunnel that's bound on
    /// the primary VM's loopback and invisible to the browser's
    /// machine, or that resolves to `[::1]` on the peer and hits
    /// WKWebView's anti-rebinding filter. This field is the escape
    /// hatch: when set, it replaces `d.ws_url` as the
    /// `advertise_tcp_via_url` sent in the federated WebRTC offer.
    ///
    /// Example (browser on the operator's Mac, primary on a
    /// hypervisor VM, peer reachable from the Mac via a non-loopback
    /// tunnel endpoint):
    /// ```toml
    /// [[peer]]
    /// card_url = "http://localhost:8766/.well-known/agent-card.json"
    /// # Primary reaches the peer via this (loopback on the primary VM):
    /// via_urls = ["ws://localhost:8766/ws"]
    /// # Browser reaches the peer through this non-loopback endpoint:
    /// browser_tcp_via_url = "ws://192.168.1.42:8766/ws"
    /// ```
    ///
    /// `None` (the default) means "use the primary-side via URL" —
    /// identical behavior to slice 3a.2 before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_tcp_via_url: Option<String>,
    /// Operator-declared network relationship from this daemon to the peer
    /// for certificate witnessing. Public destination addresses alone are
    /// not evidence that the observer is outside the peer's LAN, so the
    /// default is `unknown`. Set `remote` only when this daemon is
    /// independently operated from another network; `same_lan` is always a
    /// weak witness.
    #[serde(default)]
    pub certificate_witness_vantage: crate::peer::PeerWitnessVantage,
}

/// Recording configuration in intendant.toml.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_framerate")]
    pub framerate: u32,
    #[serde(default = "default_segment_duration")]
    pub segment_duration_secs: u32,
    #[serde(default = "default_quality")]
    pub quality: String,
    #[serde(default)]
    pub max_retention_hours: Option<u32>,
}

fn default_framerate() -> u32 {
    15
}
fn default_segment_duration() -> u32 {
    60
}
fn default_quality() -> String {
    "medium".to_string()
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            framerate: default_framerate(),
            segment_duration_secs: default_segment_duration(),
            quality: default_quality(),
            max_retention_hours: None,
        }
    }
}

impl RecordingConfig {
    /// Map quality name to ffmpeg CRF value (lower = higher quality).
    pub fn crf(&self) -> u32 {
        match self.quality.as_str() {
            "low" => 35,
            "high" => 20,
            _ => 28, // medium
        }
    }
}

/// Live audio sub-agent configuration in intendant.toml.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveAudioConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_live_timeout")]
    pub default_timeout_secs: u64,
    #[serde(default)]
    pub gemini_model: Option<String>,
    #[serde(default)]
    pub openai_model: Option<String>,
    #[serde(default = "default_sample_rate")]
    pub sample_rate: u32,
}

fn default_live_timeout() -> u64 {
    300
}
fn default_sample_rate() -> u32 {
    24000
}

impl Default for LiveAudioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_timeout_secs: default_live_timeout(),
            gemini_model: None,
            openai_model: None,
            sample_rate: default_sample_rate(),
        }
    }
}

/// Sandbox configuration in intendant.toml.
#[derive(Debug, Default, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct SandboxProjectConfig {
    /// Explicit write-sandbox opt-in/opt-out. Unset (`None`) means the
    /// platform default applies: ON for macOS/Linux, OFF for Windows. The
    /// effective resolution (CLI flags override this value) lives in
    /// `configure_sandbox_env` / `sandbox_enabled` in the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub extra_write_paths: Vec<String>,
}

#[derive(Debug)]
pub struct Project {
    pub root: PathBuf,
    pub config: ProjectConfig,
}

impl Project {
    pub fn detect() -> Result<Self, CallerError> {
        let root = detect_project_root()?;
        Self::from_root(root)
    }

    /// Build a Project from an explicit root path, loading intendant.toml if present.
    pub fn from_root(root: PathBuf) -> Result<Self, CallerError> {
        let config_path = root.join("intendant.toml");
        let config: ProjectConfig = if config_path.exists() {
            let content = std::fs::read_to_string(&config_path).map_err(|e| {
                CallerError::Config(format!("Failed to read intendant.toml: {}", e))
            })?;
            let config: ProjectConfig = toml::from_str(&content)
                .map_err(|e| CallerError::Toml(format!("Failed to parse intendant.toml: {}", e)))?;
            // Unrecognized values normalize to the safe default downstream,
            // which silently disables the feature on a typo like
            // `managed_context = "managd"` — surface that here, at the one
            // place every load funnels through.
            if !codex_managed_context_is_recognized(&config.agent.codex.managed_context) {
                eprintln!(
                    "[project] intendant.toml [agent.codex] managed_context = {:?} is not recognized; treating it as \"vanilla\" (expected \"managed\" or \"vanilla\")",
                    config.agent.codex.managed_context
                );
            }
            if !codex_context_archive_is_recognized(&config.agent.codex.context_archive) {
                eprintln!(
                    "[project] intendant.toml [agent.codex] context_archive = {:?} is not recognized; treating it as \"summary\" (expected \"summary\", \"exact\", or \"off\")",
                    config.agent.codex.context_archive
                );
            }
            // "auto" changed meaning when Claude Code 2.1.206 made it a real
            // CLI mode: older Intendant coerced it to "default" (prompt for
            // everything), so a pre-existing config now silently escalates
            // to classifier auto-approval without this notice.
            if config
                .agent
                .claude_code
                .permission_mode
                .trim()
                .eq_ignore_ascii_case("auto")
            {
                eprintln!(
                    "[project] intendant.toml [agent.claude_code] permission_mode = \"auto\" now selects the claude CLI's auto-approval mode (2.1.206+); older Intendant treated it as \"default\" (prompt for everything) — set \"default\" explicitly if you want prompting"
                );
            }
            if let Some(budget) = config.agent.claude_code.max_budget_usd {
                if !(budget.is_finite() && budget > 0.0) {
                    eprintln!(
                        "[project] intendant.toml [agent.claude_code] max_budget_usd = {budget} is not a positive dollar amount; Claude Code sessions will refuse to spawn until it is fixed or unset"
                    );
                }
            }
            config
        } else {
            ProjectConfig::default()
        };
        Ok(Self { root, config })
    }

    /// Write the current config back to intendant.toml.
    /// Creates the file if it doesn't exist.
    ///
    /// The write must be atomic (tempfile + rename): readers — dashboard GETs
    /// re-reading from disk, the post-save control-plane persist passes,
    /// external watchers — must never observe a truncated or empty
    /// intendant.toml. 2026-07-16 CI caught a zero-byte read mid-rewrite under
    /// the previous truncate-then-write `std::fs::write`.
    pub fn save_config(&self) -> Result<(), CallerError> {
        let config_path = self.root.join("intendant.toml");
        let content = toml::to_string_pretty(&self.config)
            .map_err(|e| CallerError::Config(format!("Failed to serialize config: {}", e)))?;
        crate::file_watcher::atomic_write(&config_path, content.as_bytes())
            .map_err(|e| CallerError::Config(format!("Failed to write intendant.toml: {}", e)))?;
        Ok(())
    }

    /// Append one grant to `[sandbox] extra_write_paths` in this
    /// project's intendant.toml — the consent flow's "always allow"
    /// persistence. Reloads from disk first so a concurrent settings save
    /// is not clobbered wholesale; duplicate entries no-op.
    pub fn append_sandbox_extra_write_path(root: &Path, entry: &str) -> Result<(), CallerError> {
        let mut proj = Self::from_root(root.to_path_buf())?;
        if proj
            .config
            .sandbox
            .extra_write_paths
            .iter()
            .any(|p| p == entry)
        {
            return Ok(());
        }
        proj.config
            .sandbox
            .extra_write_paths
            .push(entry.to_string());
        proj.save_config()
    }

    #[allow(dead_code)]
    pub fn agent_dir(&self) -> PathBuf {
        self.root.join(".intendant")
    }
}

fn detect_project_root() -> Result<PathBuf, CallerError> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output();

    if let Ok(output) = output {
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
        }
    }

    std::env::current_dir()
        .map_err(|e| CallerError::Config(format!("Failed to get current directory: {}", e)))
}

/// Whether `root` is a *real* project root — it carries a project marker:
/// a `.git` (directory, or file for git worktrees) or an `intendant.toml`.
///
/// This is the single definition of "has a project" (the boot-scan gate in
/// `file_watcher::root_is_snapshot_worthy` delegates here). When
/// `detect_project_root()` fell back to cwd and that cwd has no marker, a
/// daemon must run projectless rather than adopt the launch directory as an
/// implicit project (sandbox write scope, watcher root, default session
/// project). CLI (non-daemon) invocations keep cwd-as-project.
pub fn root_has_project_marker(root: &Path) -> bool {
    // A git worktree's `.git` is a file, not a directory — exists()
    // covers both shapes.
    root.join(".git").exists() || root.join("intendant.toml").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_auth_mode_defaults_to_subscription_and_rejects_unknown_authorities() {
        assert_eq!(
            ClaudeCodeConfig::default().auth_mode,
            ClaudeAuthMode::Subscription
        );
        let legacy: ProjectConfig =
            toml::from_str("[agent.claude_code]\nmodel = \"sonnet\"\n").unwrap();
        assert_eq!(
            legacy.agent.claude_code.auth_mode,
            ClaudeAuthMode::Subscription
        );
        for mode in ClaudeAuthMode::ALL {
            assert_eq!(ClaudeAuthMode::parse(mode.as_str()).unwrap(), mode);
            assert_eq!(serde_json::to_value(mode).unwrap(), mode.as_str());
            let config: ProjectConfig = toml::from_str(&format!(
                "[agent.claude_code]\nauth_mode = \"{}\"\n",
                mode.as_str()
            ))
            .unwrap();
            assert_eq!(config.agent.claude_code.auth_mode, mode);
        }
        for invalid in [
            "",
            "inherit",
            "default",
            "global",
            "API-KEY",
            "api_key",
            " subscription ",
            "auto",
        ] {
            assert!(
                ClaudeAuthMode::parse(invalid).is_err(),
                "accepted {invalid:?}"
            );
            let encoded = serde_json::to_string(invalid).unwrap();
            assert!(serde_json::from_str::<ClaudeAuthMode>(&encoded).is_err());
        }
    }

    /// The relay-peer-admission opt-in is default-off, parses from the
    /// `[connect]` table, and — mirroring `hosted_control_enabled` —
    /// deliberately has no environment-variable override: an env name
    /// shaped like the other Connect overrides must not flip it. The
    /// gateway boot-pins the value at spawn, so this key changing at
    /// runtime is a restart, never a live mutation.
    #[test]
    fn relay_peer_admission_defaults_off_with_no_env_override() {
        assert!(!ConnectConfig::default().relay_peer_admission);
        let empty: ProjectConfig = toml::from_str("[connect]\nenabled = true\n").unwrap();
        assert!(!empty.connect.relay_peer_admission);
        let on: ProjectConfig = toml::from_str("[connect]\nrelay_peer_admission = true\n").unwrap();
        assert!(on.connect.relay_peer_admission);

        let _env = crate::test_support::TEST_ENV_LOCK.blocking_lock();
        let guard = crate::web_gateway::tests::EnvVarGuard::set(
            "INTENDANT_CONNECT_RELAY_PEER_ADMISSION",
            "1",
        );
        assert!(
            !ConnectConfig::default()
                .effective_with_env()
                .relay_peer_admission,
            "relay peer admission is owner-file opt-in only — no env override exists"
        );
        drop(guard);
    }

    #[test]
    fn daemon_config_root_prefers_project_root_then_settings_root() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(daemon_config_root(Some(dir.path())), dir.path());
        // intendant_home() is OnceLock-cached, so both sides observe the
        // same resolution — no env coordination needed.
        assert_eq!(daemon_config_root(None), daemon_settings_config_root());
    }

    #[test]
    fn codex_effective_command_prefers_the_fork_only_for_managed_sessions() {
        let mut cfg = CodexConfig::default();
        // No fork configured: both modes use the vanilla command.
        assert_eq!(cfg.effective_command(false), "codex");
        assert_eq!(cfg.effective_command(true), "codex");
        // Fork configured: only managed sessions spawn it.
        cfg.managed_command = Some("/opt/codex-fork/codex".to_string());
        assert_eq!(cfg.effective_command(false), "codex");
        assert_eq!(cfg.effective_command(true), "/opt/codex-fork/codex");
        // Whitespace-only entries behave like unset.
        cfg.managed_command = Some("   ".to_string());
        assert_eq!(cfg.effective_command(true), "codex");
    }

    /// The Claude Code model canonicalizer: aliases and `claude-*` ids
    /// survive untouched, dropped-prefix family-version forms repair to
    /// the full id (the fleet's "fable-5" landmine — the CLI refuses the
    /// bare form at spawn, probed live on CC 2.1.220), sentinels clear,
    /// and everything else passes through for forward compatibility.
    #[test]
    fn claude_model_canonicalizes_dropped_prefix_forms_only() {
        for alias in CLAUDE_MODEL_ALIASES {
            assert_eq!(normalize_claude_model(Some(alias)).as_deref(), Some(alias));
            assert!(claude_model_is_recognized(alias));
        }
        for id in [
            "claude-fable-5",
            "claude-haiku-4-5",
            "claude-opus-4-8",
            "claude-future-model-9",
        ] {
            assert_eq!(normalize_claude_model(Some(id)).as_deref(), Some(id));
            assert!(claude_model_is_recognized(id));
        }
        for (bare, repaired) in [
            ("fable-5", "claude-fable-5"),
            (" opus-5 ", "claude-opus-5"),
            ("sonnet-4-6", "claude-sonnet-4-6"),
            ("haiku-4-5", "claude-haiku-4-5"),
        ] {
            assert_eq!(
                normalize_claude_model(Some(bare)).as_deref(),
                Some(repaired),
                "bare form {bare:?} must repair to the full id"
            );
        }
        for cleared in [
            None,
            Some(""),
            Some("   "),
            Some("default"),
            Some("inherit"),
        ] {
            assert_eq!(normalize_claude_model(cleared), None);
        }
        // Never invent a repair: non-family heads, non-numeric tails, and
        // unfamiliar casing pass through as typed.
        for other in ["gpt-x", "fable-x", "opus-", "Fable-5", "kimi-k2"] {
            assert_eq!(normalize_claude_model(Some(other)).as_deref(), Some(other));
            assert!(!claude_model_is_recognized(other));
        }
    }

    #[test]
    fn claude_permission_mode_mirrors_carry_the_canonical_vocabulary() {
        // The canonical list is the normalizer's own output set…
        for mode in CLAUDE_PERMISSION_MODES {
            assert_eq!(
                normalize_claude_permission_mode(mode),
                mode,
                "canonical mode {mode} must survive normalization"
            );
        }
        // …and every static frontend mirror must carry all of it, so a mode
        // added to the vocabulary without extending a mirror fails here
        // instead of shipping as silent frontend drift.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| {
            std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
        };
        let shell = read("static/app/20-shell.html");
        let dialogs = read("static/app/21-access-dialogs.html");
        let panes = read("static/app/34-station-panes.js");
        let pills = read("crates/station-web/src/hud/panels.rs");
        for mode in CLAUDE_PERMISSION_MODES {
            for (name, hay, needle) in [
                (
                    "static/app/20-shell.html",
                    &shell,
                    format!("value=\"{mode}\""),
                ),
                (
                    "static/app/21-access-dialogs.html",
                    &dialogs,
                    format!("value=\"{mode}\""),
                ),
                (
                    "static/app/34-station-panes.js",
                    &panes,
                    format!("'{mode}'"),
                ),
                (
                    "crates/station-web/src/hud/panels.rs",
                    &pills,
                    format!("\"{mode}\""),
                ),
            ] {
                assert!(
                    hay.contains(&needle),
                    "{name} is missing permission mode {mode} (looked for {needle}); \
                     extend the mirror alongside CLAUDE_PERMISSION_MODES"
                );
            }
        }
    }

    #[test]
    fn claude_effort_mirrors_carry_the_canonical_vocabulary() {
        // The canonical list is the normalizer's own output set…
        for effort in CLAUDE_EFFORTS {
            assert_eq!(
                normalize_claude_effort(Some(effort)).as_deref(),
                Some(effort),
                "canonical effort {effort} must survive normalization"
            );
        }
        // …and every static frontend mirror must carry all of it: the New
        // Session pane select, the session-config dialog select, and the
        // Settings "Claude reasoning" row. An effort added to the
        // vocabulary without extending a mirror fails here instead of
        // shipping as silent frontend drift. (Dynamic consumers — the
        // settings payload's `claude_efforts`, the agenda start sheet —
        // derive from the served vocabulary and need no pin.)
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| {
            std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
        };
        let shell = read("static/app/20-shell.html");
        let dialogs = read("static/app/21-access-dialogs.html");
        let new_session = section(
            &shell,
            "id=\"new-session-claude-effort\"",
            "</select>",
            "static/app/20-shell.html new-session-claude-effort",
        );
        let control_row = section(
            &shell,
            "id=\"control-claude-effort\"",
            "</select>",
            "static/app/20-shell.html control-claude-effort",
        );
        let session_config = section(
            &dialogs,
            "id=\"session-config-claude-effort\"",
            "</select>",
            "static/app/21-access-dialogs.html session-config-claude-effort",
        );
        let settings_row = section(
            &dialogs,
            "id=\"set-claude-effort\"",
            "</select>",
            "static/app/21-access-dialogs.html set-claude-effort",
        );
        for effort in CLAUDE_EFFORTS {
            for (name, hay) in [
                ("new-session-claude-effort", new_session),
                ("control-claude-effort", control_row),
                ("session-config-claude-effort", session_config),
                ("set-claude-effort", settings_row),
            ] {
                assert!(
                    hay.contains(&format!("value=\"{effort}\"")),
                    "the {name} select is missing effort {effort}; \
                     extend the mirror alongside CLAUDE_EFFORTS"
                );
            }
        }
    }

    /// Slice `hay` to the region between `start` and `end` (exclusive), so
    /// per-select option assertions can't be satisfied by another control's
    /// markup (kimi thinking shares most of the effort words).
    fn section<'a>(hay: &'a str, start: &str, end: &str, what: &str) -> &'a str {
        hay.split_once(start)
            .and_then(|(_, rest)| rest.split_once(end).map(|(body, _)| body))
            .unwrap_or_else(|| panic!("missing markup section {what} ({start:?} .. {end:?})"))
    }

    #[test]
    fn default_project_config() {
        let config = ProjectConfig::default();
        assert!(config.model.context_window.is_none());
        assert!(config.model.max_output_tokens.is_none());
        assert!(config.orchestrator.max_parallel_agents.is_none());
        assert!(config.server.bind.is_none());
        assert!(config.peers.is_empty());
    }

    #[test]
    fn parse_server_bind_ip() {
        let toml_str = r#"
[server]
bind = "127.0.0.1"
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.server.bind, Some("127.0.0.1".parse().unwrap()));
    }

    /// `[[peer]]` sections parse into `ProjectConfig.peers` via the
    /// `#[serde(rename = "peer")]` attribute on the field. A config
    /// with no peer sections leaves the vec empty (covered by
    /// default_project_config).
    #[test]
    fn parse_peer_sections() {
        let toml_str = r#"
[[peer]]
card_url = "https://nicks-mac.local:8443/.well-known/agent-card.json"
label = "Nick's Mac"

[[peer]]
card_url = "http://127.0.0.1:9000/.well-known/agent-card.json"
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.peers.len(), 2);
        assert_eq!(
            config.peers[0].card_url.as_deref(),
            Some("https://nicks-mac.local:8443/.well-known/agent-card.json")
        );
        assert_eq!(config.peers[0].label.as_deref(), Some("Nick's Mac"));
        // Entries predating the transport-kind selector parse with it
        // (and the openclaw fields) absent.
        assert!(config.peers[0].transport.is_none());
        assert!(config.peers[0].url.is_none());
        assert!(config.peers[0].role.is_none());
        assert!(config.peers[0].bearer_token_env.is_none());
        assert!(config.peers[0].bearer_token_file.is_none());
        assert_eq!(
            config.peers[1].card_url.as_deref(),
            Some("http://127.0.0.1:9000/.well-known/agent-card.json")
        );
        assert!(config.peers[1].label.is_none());
    }

    /// An `[[peer]]` entry with `transport = "openclaw-ws"` parses: the
    /// gateway url, role, and the secret-reference token fields land,
    /// and `card_url` stays absent. (Which fields are *required* per
    /// kind is boot-time validation in `startup::peer_boot`; parsing
    /// itself must accept the shape.)
    #[test]
    fn parse_openclaw_peer_entry() {
        let toml_str = r#"
[[peer]]
transport = "openclaw-ws"
url = "ws://gateway-host:18789"
role = "operator"
label = "home-gateway"
bearer_token_env = "OPENCLAW_GATEWAY_TOKEN"
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.peers.len(), 1);
        let peer = &config.peers[0];
        assert_eq!(peer.transport.as_deref(), Some("openclaw-ws"));
        assert_eq!(peer.url.as_deref(), Some("ws://gateway-host:18789"));
        assert_eq!(peer.role.as_deref(), Some("operator"));
        assert_eq!(peer.label.as_deref(), Some("home-gateway"));
        assert_eq!(
            peer.bearer_token_env.as_deref(),
            Some("OPENCLAW_GATEWAY_TOKEN")
        );
        assert!(peer.card_url.is_none());
        assert!(peer.bearer_token.is_none());
        assert!(peer.bearer_token_file.is_none());
    }

    /// Round-trip: serializing a config with peer entries back to
    /// TOML produces a string that parses to the same values.
    /// Guards against a future rename or field change breaking the
    /// save path that's used by `Project::save_config`.
    #[test]
    fn peer_config_round_trip_through_toml() {
        let original = ProjectConfig {
            peers: vec![
                PeerConfig {
                    card_url: Some("http://a.local/.well-known/agent-card.json".into()),
                    label: Some("A".into()),
                    ..Default::default()
                },
                PeerConfig {
                    card_url: Some("http://b.local/.well-known/agent-card.json".into()),
                    bearer_token: Some("secret-for-b".into()),
                    via_urls: vec!["ws://b-tunnel.local:19000/ws".into()],
                    client_cert: Some("/secrets/b-client.crt".into()),
                    client_key: Some("/secrets/b-client.key".into()),
                    pinned_fingerprints: vec![
                        "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899".into(),
                    ],
                    browser_tcp_via_url: Some("ws://192.168.1.42:8766/ws".into()),
                    certificate_witness_vantage: crate::peer::PeerWitnessVantage::Remote,
                    ..Default::default()
                },
                PeerConfig {
                    transport: Some("openclaw-ws".into()),
                    url: Some("ws://gateway-host:18789".into()),
                    role: Some("operator".into()),
                    label: Some("home-gateway".into()),
                    bearer_token_env: Some("OPENCLAW_GATEWAY_TOKEN".into()),
                    ..Default::default()
                },
            ],
            ..ProjectConfig::default()
        };
        let serialized = toml::to_string(&original).unwrap();
        let parsed: ProjectConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.peers.len(), 3);
        assert_eq!(parsed.peers[0].card_url, original.peers[0].card_url);
        assert_eq!(parsed.peers[0].label, original.peers[0].label);
        assert_eq!(parsed.peers[0].bearer_token, original.peers[0].bearer_token);
        assert_eq!(parsed.peers[1].card_url, original.peers[1].card_url);
        assert!(parsed.peers[1].label.is_none());
        assert_eq!(parsed.peers[1].bearer_token, original.peers[1].bearer_token);
        assert_eq!(parsed.peers[1].via_urls, original.peers[1].via_urls);
        assert_eq!(parsed.peers[1].client_cert, original.peers[1].client_cert);
        assert_eq!(parsed.peers[1].client_key, original.peers[1].client_key);
        assert_eq!(
            parsed.peers[1].pinned_fingerprints,
            original.peers[1].pinned_fingerprints
        );
        assert!(
            parsed.peers[0].pinned_fingerprints.is_empty(),
            "empty pinning preserved across round-trip"
        );
        // Slice 3a.4: browser_tcp_via_url round-trips verbatim.
        assert_eq!(
            parsed.peers[0].browser_tcp_via_url,
            original.peers[0].browser_tcp_via_url
        );
        assert_eq!(
            parsed.peers[1].browser_tcp_via_url,
            original.peers[1].browser_tcp_via_url,
        );
        assert!(
            parsed.peers[0].browser_tcp_via_url.is_none(),
            "None is serialized-then-deserialized as None"
        );
        assert_eq!(
            parsed.peers[1].browser_tcp_via_url.as_deref(),
            Some("ws://192.168.1.42:8766/ws"),
        );
        assert_eq!(
            parsed.peers[0].certificate_witness_vantage,
            crate::peer::PeerWitnessVantage::Unknown
        );
        assert_eq!(
            parsed.peers[1].certificate_witness_vantage,
            crate::peer::PeerWitnessVantage::Remote
        );
        // The openclaw-ws entry round-trips: kind selector, gateway
        // url, role, and the env-name token reference all survive, and
        // the absent card-driven fields stay absent (elided by
        // skip_serializing_if, reparsed as None).
        assert_eq!(parsed.peers[2].transport.as_deref(), Some("openclaw-ws"));
        assert_eq!(parsed.peers[2].url, original.peers[2].url);
        assert_eq!(parsed.peers[2].role.as_deref(), Some("operator"));
        assert_eq!(
            parsed.peers[2].bearer_token_env.as_deref(),
            Some("OPENCLAW_GATEWAY_TOKEN")
        );
        assert!(parsed.peers[2].card_url.is_none());
        assert!(parsed.peers[2].bearer_token.is_none());
        assert!(parsed.peers[2].bearer_token_file.is_none());
        assert!(
            !serialized.contains("card_url = \"\""),
            "absent card_url must be elided, not serialized empty: {serialized}"
        );
    }

    #[test]
    fn parse_full_config() {
        let toml_str = r#"
[model]
context_window = 200000
max_output_tokens = 16384

[orchestrator]
max_parallel_agents = 4
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.model.context_window, Some(200_000));
        assert_eq!(config.model.max_output_tokens, Some(16_384));
        assert_eq!(config.orchestrator.max_parallel_agents, Some(4));
    }

    #[test]
    fn parse_empty_config() {
        let config: ProjectConfig = toml::from_str("").unwrap();
        assert!(config.model.context_window.is_none());
    }

    #[test]
    fn parse_model_config_only() {
        let toml_str = r#"
[model]
context_window = 128000
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.model.context_window, Some(128_000));
        assert!(config.model.max_output_tokens.is_none());
    }

    #[test]
    fn project_paths() {
        let project = Project {
            root: PathBuf::from("/tmp/myproject"),
            config: ProjectConfig::default(),
        };
        assert_eq!(
            project.agent_dir(),
            PathBuf::from("/tmp/myproject/.intendant")
        );
    }

    #[test]
    fn parse_orchestrator_config() {
        let toml_str = r#"
[orchestrator]
max_parallel_agents = 8
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.orchestrator.max_parallel_agents, Some(8));
    }

    #[test]
    fn parse_approval_config() {
        let toml_str = r#"
[approval]
file_read = "auto"
file_write = "ask"
file_delete = "deny"
command_exec = "auto"
network = "ask"
destructive = "deny"
tool_call = "ask"
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(
            config.approval.file_read,
            crate::autonomy::ApprovalRule::Auto
        );
        assert_eq!(
            config.approval.file_write,
            crate::autonomy::ApprovalRule::Ask
        );
        assert_eq!(
            config.approval.file_delete,
            crate::autonomy::ApprovalRule::Deny
        );
        assert_eq!(
            config.approval.destructive,
            crate::autonomy::ApprovalRule::Deny
        );
        assert_eq!(
            config.approval.tool_call,
            crate::autonomy::ApprovalRule::Ask
        );
    }

    #[test]
    fn parse_mcp_servers_empty() {
        let config: ProjectConfig = toml::from_str("").unwrap();
        assert!(config.mcp_servers.is_empty());
    }

    #[test]
    fn parse_mcp_servers_single() {
        let toml_str = r#"
[[mcp_servers]]
name = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.mcp_servers.len(), 1);
        assert_eq!(config.mcp_servers[0].name, "filesystem");
        assert_eq!(config.mcp_servers[0].command, "npx");
        assert_eq!(config.mcp_servers[0].args.len(), 3);
        assert!(config.mcp_servers[0].env.is_empty());
    }

    #[test]
    fn parse_mcp_servers_multiple_with_env() {
        let toml_str = r#"
[[mcp_servers]]
name = "github"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]

[mcp_servers.env]
GITHUB_TOKEN = "ghp_test123"

[[mcp_servers]]
name = "sqlite"
command = "uvx"
args = ["mcp-server-sqlite", "--db-path", "/tmp/test.db"]
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.mcp_servers.len(), 2);
        assert_eq!(config.mcp_servers[0].name, "github");
        assert_eq!(
            config.mcp_servers[0].env.get("GITHUB_TOKEN").unwrap(),
            "ghp_test123"
        );
        assert_eq!(config.mcp_servers[1].name, "sqlite");
    }

    #[test]
    fn parse_approval_config_defaults() {
        let config: ProjectConfig = toml::from_str("").unwrap();
        assert_eq!(
            config.approval.file_read,
            crate::autonomy::ApprovalRule::Auto
        );
        assert_eq!(
            config.approval.file_write,
            crate::autonomy::ApprovalRule::Ask
        );
        assert_eq!(
            config.approval.command_exec,
            crate::autonomy::ApprovalRule::Auto
        );
        assert_eq!(
            config.approval.tool_call,
            crate::autonomy::ApprovalRule::Ask
        );
    }

    #[test]
    fn parse_presence_config_defaults() {
        let config: ProjectConfig = toml::from_str("").unwrap();
        assert!(config.presence.enabled);
        assert!(config.presence.provider.is_none());
        assert!(config.presence.model.is_none());
        assert!(config.presence.live_provider.is_none());
        assert!(config.presence.live_model.is_none());
        assert_eq!(config.presence.context_window, 1_048_576);
        assert_eq!(config.presence.live_context_window, 32_768);
    }

    #[test]
    fn parse_transcription_config_defaults() {
        let config: ProjectConfig = toml::from_str("").unwrap();
        assert!(
            !config.transcription.enabled,
            "transcription must be opt-in"
        );
        assert_eq!(config.transcription.provider, "openai");
        assert_eq!(config.transcription.model, "whisper-1");
        assert!(config.transcription.endpoint.is_none());
        assert!(config.transcription.language.is_none());
    }

    #[test]
    fn parse_transcription_config_full() {
        let toml_str = r#"
[transcription]
enabled = true
provider = "openai"
model = "whisper-1"
endpoint = "http://localhost:8080/v1/audio/transcriptions"
language = "en"
buffer_secs = 5.0
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert!(config.transcription.enabled);
        assert_eq!(config.transcription.model, "whisper-1");
        assert_eq!(
            config.transcription.endpoint.as_deref(),
            Some("http://localhost:8080/v1/audio/transcriptions")
        );
        assert_eq!(config.transcription.language.as_deref(), Some("en"));
    }

    #[test]
    fn parse_presence_config_full() {
        let toml_str = r#"
[presence]
enabled = false
provider = "gemini"
model = "gemini-3-flash-preview"
context_window = 1048576
live_provider = "openai"
live_model = "gpt-4o-realtime-preview"
live_context_window = 65536
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert!(!config.presence.enabled);
        assert_eq!(config.presence.provider.as_deref(), Some("gemini"));
        assert_eq!(
            config.presence.model.as_deref(),
            Some("gemini-3-flash-preview")
        );
        assert_eq!(config.presence.context_window, 1_048_576);
        assert_eq!(config.presence.live_provider.as_deref(), Some("openai"));
        assert_eq!(
            config.presence.live_model.as_deref(),
            Some("gpt-4o-realtime-preview")
        );
        assert_eq!(config.presence.live_context_window, 65_536);
    }

    #[test]
    fn parse_recording_config_defaults() {
        let config: ProjectConfig = toml::from_str("").unwrap();
        assert!(!config.recording.enabled);
        assert_eq!(config.recording.framerate, 15);
        assert_eq!(config.recording.segment_duration_secs, 60);
        assert_eq!(config.recording.quality, "medium");
        assert!(config.recording.max_retention_hours.is_none());
    }

    #[test]
    fn parse_recording_config_full() {
        let toml_str = r#"
[recording]
enabled = true
framerate = 15
segment_duration_secs = 120
quality = "high"
max_retention_hours = 48
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert!(config.recording.enabled);
        assert_eq!(config.recording.framerate, 15);
        assert_eq!(config.recording.segment_duration_secs, 120);
        assert_eq!(config.recording.quality, "high");
        assert_eq!(config.recording.max_retention_hours, Some(48));
        assert_eq!(config.recording.crf(), 20);
    }

    #[test]
    fn parse_webrtc_config_defaults() {
        let config: ProjectConfig = toml::from_str("").unwrap();
        assert!(config.webrtc.ice_servers.is_empty());
    }

    #[test]
    fn parse_webrtc_config_stun_only() {
        let toml_str = r#"
[webrtc]
ice_servers = [
    { urls = ["stun:stun.l.google.com:19302"] },
]
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.webrtc.ice_servers.len(), 1);
        assert_eq!(
            config.webrtc.ice_servers[0].urls,
            vec!["stun:stun.l.google.com:19302"]
        );
        assert!(config.webrtc.ice_servers[0].username.is_none());
        assert!(config.webrtc.ice_servers[0].credential.is_none());
    }

    #[test]
    fn parse_webrtc_config_stun_and_turn() {
        let toml_str = r#"
[webrtc]
ice_servers = [
    { urls = ["stun:stun.l.google.com:19302"] },
    { urls = ["turn:turn.example.com:3478"], username = "user", credential = "pass" },
]
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.webrtc.ice_servers.len(), 2);
        assert_eq!(
            config.webrtc.ice_servers[0].urls,
            vec!["stun:stun.l.google.com:19302"]
        );
        assert_eq!(
            config.webrtc.ice_servers[1].urls,
            vec!["turn:turn.example.com:3478"]
        );
        assert_eq!(
            config.webrtc.ice_servers[1].username.as_deref(),
            Some("user")
        );
        assert_eq!(
            config.webrtc.ice_servers[1].credential.as_deref(),
            Some("pass")
        );
    }

    #[test]
    fn webrtc_config_to_ice_config() {
        let toml_str = r#"
[webrtc]
ice_servers = [
    { urls = ["stun:stun.l.google.com:19302"] },
    { urls = ["turn:turn.example.com:3478"], username = "u", credential = "p" },
]
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        let ice = config.webrtc.to_ice_config();
        assert_eq!(ice.ice_servers.len(), 2);
        assert_eq!(
            ice.ice_servers[0].urls,
            vec!["stun:stun.l.google.com:19302"]
        );
        assert!(ice.ice_servers[0].username.is_none());
        assert_eq!(ice.ice_servers[1].username.as_deref(), Some("u"));
        assert_eq!(ice.ice_servers[1].credential.as_deref(), Some("p"));
    }

    #[test]
    fn parse_agent_config_backward_compat() {
        let toml_str = r#"
[model]
context_window = 200000
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert!(config.agent.default_backend.is_none());
        assert_eq!(config.agent.codex.command, "codex");
        assert_eq!(config.agent.codex.approval_policy, "on-request");
        assert_eq!(config.agent.codex.sandbox, "workspace-write");
        assert!(config.agent.codex.model.is_none());
        assert_eq!(config.agent.claude_code.command, "claude");
        assert_eq!(config.agent.claude_code.permission_mode, "default");
        assert!(config.agent.claude_code.model.is_none());
        assert!(config.agent.claude_code.allowed_tools.is_empty());
        assert_eq!(config.agent.kimi.command, "kimi");
        assert_eq!(config.agent.kimi.permission_mode, "manual");
        assert!(config.agent.kimi.model.is_none());
        assert!(config.agent.kimi.thinking.is_none());
        assert!(config.agent.kimi.allowed_tools.is_none());
        assert!(!config.agent.kimi.plan_mode);
        assert!(!config.agent.kimi.swarm_mode);
        assert_eq!(config.agent.pi.command, "pi");
        assert!(config.agent.pi.model.is_none());
        assert!(config.agent.pi.thinking.is_none());
        assert!(config.agent.pi.allowed_tools.is_none());
        assert_eq!(config.agent.agy.command, "agy");
        assert!(config.agent.agy.model.is_none());
        assert!(!config.agent.agy.sandbox);
    }

    #[test]
    fn parse_agent_config_full() {
        let toml_str = r#"
[agent]
default_backend = "codex"

[agent.codex]
command = "/usr/local/bin/codex"
model = "o4-mini"
approval_policy = "never"
sandbox = "workspace-write"

[agent.claude_code]
command = "/usr/local/bin/claude"
model = "claude-sonnet-4-20250514"
permission_mode = "acceptEdits"
allowed_tools = ["Read", "Edit", "Bash"]

[agent.kimi]
command = "/usr/local/bin/kimi"
model = "k2.7-coding"
thinking = "high"
permission_mode = "auto"
allowed_tools = ["Read", " Write ", "Read"]
plan_mode = true
swarm_mode = true

[agent.pi]
command = "/usr/local/bin/pi"
model = "openai-codex/gpt-5.6-codex"
thinking = "HIGH"
allowed_tools = ["read", "bash", "read"]

[agent.agy]
command = "/usr/local/bin/agy"
model = "  acp-model  "
sandbox = true
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.agent.default_backend.as_deref(), Some("codex"));
        assert_eq!(config.agent.codex.command, "/usr/local/bin/codex");
        assert_eq!(config.agent.codex.model.as_deref(), Some("o4-mini"));
        assert_eq!(config.agent.codex.approval_policy, "never");
        assert_eq!(config.agent.codex.sandbox, "workspace-write");
        assert!(config.agent.codex.service_tier.is_none());
        assert_eq!(config.agent.claude_code.command, "/usr/local/bin/claude");
        assert_eq!(
            config.agent.claude_code.model.as_deref(),
            Some("claude-sonnet-4-20250514")
        );
        assert_eq!(config.agent.claude_code.permission_mode, "acceptEdits");
        assert_eq!(
            config.agent.claude_code.allowed_tools,
            vec!["Read", "Edit", "Bash"]
        );
        assert_eq!(config.agent.kimi.command, "/usr/local/bin/kimi");
        assert_eq!(config.agent.kimi.model.as_deref(), Some("k2.7-coding"));
        assert_eq!(config.agent.kimi.thinking.as_deref(), Some("high"));
        assert_eq!(config.agent.kimi.permission_mode, "auto");
        assert_eq!(
            normalize_kimi_allowed_tools(
                config
                    .agent
                    .kimi
                    .allowed_tools
                    .as_deref()
                    .unwrap_or_default()
            ),
            vec!["Read", "Write"]
        );
        assert!(config.agent.kimi.plan_mode);
        assert!(config.agent.kimi.swarm_mode);
        assert_eq!(config.agent.agy.command, "/usr/local/bin/agy");
        assert_eq!(config.agent.agy.model_id(), Some("acp-model"));
        assert!(config.agent.agy.sandbox);
        assert_eq!(config.agent.pi.command, "/usr/local/bin/pi");
        assert_eq!(
            config.agent.pi.model.as_deref(),
            Some("openai-codex/gpt-5.6-codex")
        );
        assert_eq!(
            normalize_pi_thinking(config.agent.pi.thinking.as_deref()),
            Some("high".to_string())
        );
        assert_eq!(
            normalize_pi_allowed_tools(config.agent.pi.allowed_tools.as_deref().unwrap()),
            vec!["read", "bash"]
        );
    }

    #[test]
    fn parse_agent_config_minimal_defaults() {
        let toml_str = r#"
[agent]
default_backend = "codex"
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.agent.default_backend.as_deref(), Some("codex"));
        assert_eq!(config.agent.codex.command, "codex");
        assert!(config.agent.codex.model.is_none());
        assert_eq!(config.agent.codex.approval_policy, "on-request");
        assert_eq!(config.agent.codex.sandbox, "workspace-write");
        assert_eq!(config.agent.codex.context_archive, "summary");
        assert_eq!(config.agent.claude_code.command, "claude");
        assert!(config.agent.claude_code.model.is_none());
        assert_eq!(config.agent.claude_code.permission_mode, "default");
        assert!(config.agent.claude_code.allowed_tools.is_empty());
        assert_eq!(config.agent.kimi.command, "kimi");
        assert!(config.agent.kimi.model.is_none());
        assert!(config.agent.kimi.thinking.is_none());
        assert_eq!(config.agent.kimi.permission_mode, "manual");
        assert!(config.agent.kimi.allowed_tools.is_none());
        assert!(!config.agent.kimi.plan_mode);
        assert!(!config.agent.kimi.swarm_mode);
        assert_eq!(config.agent.pi.command, "pi");
        assert!(config.agent.pi.model.is_none());
        assert!(config.agent.pi.thinking.is_none());
        assert!(config.agent.pi.allowed_tools.is_none());
        assert_eq!(config.agent.agy.command, "agy");
        assert!(config.agent.agy.model.is_none());
        assert!(!config.agent.agy.sandbox);
    }

    #[test]
    fn pi_thinking_normalizer_is_forward_compatible() {
        assert_eq!(
            normalize_pi_thinking(Some(" HIGH ")),
            Some("high".to_string())
        );
        assert_eq!(normalize_pi_thinking(Some("inherit")), None);
        assert_eq!(
            normalize_pi_thinking(Some("future-effort")),
            Some("future-effort".to_string())
        );
    }

    #[test]
    fn kimi_config_normalizers_preserve_policy_and_inherit_semantics() {
        assert_eq!(normalize_kimi_permission_mode("default"), "manual");
        assert_eq!(normalize_kimi_permission_mode("AUTO"), "auto");
        assert_eq!(normalize_kimi_permission_mode("bypassPermissions"), "yolo");
        assert_eq!(normalize_kimi_permission_mode("future-policy"), "manual");
        assert_eq!(
            normalize_kimi_thinking(Some(" HIGH ")).as_deref(),
            Some("high")
        );
        assert_eq!(normalize_kimi_thinking(Some("inherit")), None);
        assert_eq!(normalize_kimi_thinking(Some("  ")), None);
        assert_eq!(
            normalize_kimi_allowed_tools(&[
                " Read ".to_string(),
                String::new(),
                "Write".to_string(),
                "Read".to_string(),
            ]),
            vec!["Read", "Write"]
        );

        let default = toml::to_string(&KimiConfig::default()).unwrap();
        assert!(!default.contains("allowed_tools"));
        let explicit_none = KimiConfig {
            allowed_tools: Some(Vec::new()),
            ..KimiConfig::default()
        };
        let round_trip: KimiConfig =
            toml::from_str(&toml::to_string(&explicit_none).unwrap()).unwrap();
        assert_eq!(round_trip.allowed_tools, Some(Vec::new()));
    }

    #[test]
    fn codex_config_defaults() {
        let config = CodexConfig::default();
        assert_eq!(config.command, "codex");
        assert!(config.model.is_none());
        assert_eq!(config.approval_policy, "on-request");
        assert_eq!(config.sandbox, "workspace-write");
        assert_eq!(config.context_archive, "summary");
        assert!(config.service_tier.is_none());
        assert_eq!(normalize_codex_context_archive("raw"), "exact");
        assert_eq!(normalize_codex_context_archive("disabled"), "off");
        assert_eq!(
            normalize_codex_service_tier(Some("fast")).as_deref(),
            Some("priority")
        );
        assert_eq!(
            normalize_codex_service_tier(Some("normal")).as_deref(),
            Some(CODEX_STANDARD_SERVICE_TIER)
        );
        assert_eq!(normalize_codex_service_tier(Some("inherit")), None);
    }

    /// "1" is a managed alias (matching "on"/"true"), and the recognizer
    /// accepts every deliberate alias on both sides while rejecting typos —
    /// the normalizer itself stays pure and still maps typos to "vanilla".
    #[test]
    fn codex_managed_context_alias_one_and_recognizer() {
        assert_eq!(normalize_codex_managed_context("1"), "managed");
        assert_eq!(normalize_codex_managed_context(" ON "), "managed");
        assert_eq!(normalize_codex_managed_context("0"), "vanilla");
        assert_eq!(normalize_codex_managed_context("off"), "vanilla");
        assert_eq!(normalize_codex_managed_context("managd"), "vanilla");

        for value in [
            "managed",
            "patched",
            "intendant",
            "on",
            "true",
            "enabled",
            "1",
            "vanilla",
            "off",
            "false",
            "disabled",
            "0",
            "",
            "  Vanilla  ",
        ] {
            assert!(
                codex_managed_context_is_recognized(value),
                "{value:?} should be recognized"
            );
        }
        for value in ["managd", "vanila", "yes", "default-ish"] {
            assert!(
                !codex_managed_context_is_recognized(value),
                "{value:?} should NOT be recognized"
            );
        }
    }

    #[test]
    fn codex_context_archive_recognizer() {
        for value in [
            "summary", "exact", "full", "raw", "on", "true", "1", "off", "none", "disabled",
            "false", "0", "", " EXACT ",
        ] {
            assert!(
                codex_context_archive_is_recognized(value),
                "{value:?} should be recognized"
            );
        }
        for value in ["summry", "exactt", "archive"] {
            assert!(
                !codex_context_archive_is_recognized(value),
                "{value:?} should NOT be recognized"
            );
        }
        // Typos still normalize to the safe default.
        assert_eq!(normalize_codex_context_archive("summry"), "summary");
    }

    #[test]
    fn codex_reasoning_effort_accepts_current_full_vocabulary() {
        for effort in [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ] {
            assert_eq!(
                normalize_reasoning_effort(Some(effort)).as_deref(),
                Some(effort)
            );
        }
        assert_eq!(
            normalize_reasoning_effort(Some(" ultra ")).as_deref(),
            Some("ultra")
        );
        assert!(normalize_reasoning_effort(Some("extreme")).is_none());
        assert!(normalize_reasoning_effort(None).is_none());
    }

    #[test]
    fn codex_catalog_prefers_the_most_specific_version_prefix() {
        assert_eq!(
            codex_model_catalog_entry("gpt-5.6-luna-preview").map(|entry| entry.id),
            Some("gpt-5.6-luna")
        );
        assert_eq!(
            codex_model_catalog_entry("gpt-5.6-sol").map(|entry| entry.id),
            Some("gpt-5.6-sol")
        );
        assert!(codex_model_catalog_entry("account-private-model").is_none());
    }

    #[test]
    fn codex_catalog_ids_defaults_and_efforts_are_consistent() {
        let ids: std::collections::BTreeSet<_> =
            CODEX_MODEL_CATALOG.iter().map(|entry| entry.id).collect();
        assert_eq!(ids.len(), CODEX_MODEL_CATALOG.len(), "duplicate model id");
        assert!(
            !ids.contains("gpt-5.6"),
            "the bare alias Codex does not advertise must not be in the offline fallback"
        );
        for entry in CODEX_MODEL_CATALOG {
            assert!(
                entry
                    .reasoning_efforts
                    .contains(&entry.default_reasoning_effort),
                "{} default is not supported",
                entry.id
            );
            for effort in entry.reasoning_efforts {
                assert!(
                    CODEX_REASONING_EFFORTS.contains(effort),
                    "{} advertises unknown effort {effort}",
                    entry.id
                );
            }
        }
    }

    /// `managed_context` defaults to "vanilla" when absent and is also
    /// readable through its legacy `context_recovery` TOML alias.
    #[test]
    fn parse_codex_managed_context_default_and_context_recovery_alias() {
        let config: ProjectConfig = toml::from_str("").unwrap();
        assert_eq!(config.agent.codex.managed_context, "vanilla");

        let toml_str = r#"
[agent.codex]
managed_context = "managed"
"#;
        let config: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.agent.codex.managed_context, "managed");

        let alias_toml = r#"
[agent.codex]
context_recovery = "managed"
"#;
        let config: ProjectConfig = toml::from_str(alias_toml).unwrap();
        assert_eq!(config.agent.codex.managed_context, "managed");
    }

    #[test]
    fn daemon_connect_config_round_trips_and_defaults_when_absent() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("connect.toml");

        // Absent file = never enabled, not an error.
        let absent = load_daemon_connect_config_in(&path).unwrap();
        assert!(!absent.enabled);
        assert!(absent.rendezvous_url.is_none());

        let mut config = ConnectConfig::default();
        config.enabled = true;
        config.rendezvous_url = Some("https://rendezvous.example".to_string());
        save_daemon_connect_config_in(&path, &config).unwrap();

        let loaded = load_daemon_connect_config_in(&path).unwrap();
        assert!(loaded.enabled);
        assert_eq!(
            loaded.rendezvous_url.as_deref(),
            Some("https://rendezvous.example")
        );

        // The file is the same [connect] table intendant.toml carries.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[connect]"), "{text}");

        // Disable round-trips too (the toggle's off path).
        config.enabled = false;
        save_daemon_connect_config_in(&path, &config).unwrap();
        assert!(!load_daemon_connect_config_in(&path).unwrap().enabled);
    }

    /// The connect config can carry `auth_token`; it must be created with
    /// owner-only permissions from the first byte — including when it
    /// replaces a leftover wider-mode file (the chmod-after-write shape
    /// this guards against).
    #[cfg(unix)]
    #[test]
    fn daemon_connect_config_is_owner_only_from_creation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("connect.toml");

        // A stale world-readable tmp leftover must not donate its mode.
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, "leftover").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();

        let mut config = ConnectConfig::default();
        config.auth_token = Some("secret-token".to_string());
        save_daemon_connect_config_in(&path, &config).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "connect.toml mode {mode:o}");
    }

    #[test]
    fn custom_domain_is_dark_and_exact_by_default() {
        let config = ConnectConfig::default();
        assert!(!config.custom_domain.enabled);
        assert!(!config.custom_domain.acme_issuance_enabled);
        assert_eq!(config.custom_domain.validated().unwrap(), None);

        let enabled = CustomDomainConfig {
            enabled: true,
            name: Some("Box.Example.COM.".to_string()),
            ..Default::default()
        };
        assert_eq!(
            enabled.validated().unwrap(),
            Some(ValidatedCustomDomain {
                name: "box.example.com".to_string(),
                rp_id: "box.example.com".to_string(),
                origin: "https://box.example.com".to_string(),
            })
        );

        let widened = CustomDomainConfig {
            rp_id: Some("example.com".to_string()),
            ..enabled.clone()
        };
        assert!(widened.validated().unwrap_err().contains("must equal"));
        let wildcard = CustomDomainConfig {
            name: Some("*.example.com".to_string()),
            ..enabled
        };
        assert!(wildcard.validated().is_err());
        let ip_literal = CustomDomainConfig {
            enabled: true,
            name: Some("127.0.0.1".to_string()),
            ..Default::default()
        };
        assert!(ip_literal.validated().is_err());
        let fleet_shaped = CustomDomainConfig {
            enabled: true,
            name: Some("d-30a08371a38c1b447038.example.com".to_string()),
            ..Default::default()
        };
        assert!(fleet_shaped.validated().is_err());
    }

    #[test]
    fn custom_domain_provider_config_round_trips_without_inline_secrets() {
        let text = r#"
[connect]
enabled = true
relay_enabled = true
relay_endpoint = "relay.example.com:443"

[connect.custom_domain]
enabled = true
name = "box.example.com"
acme_issuance_enabled = true

[connect.custom_domain.dns]
provider = "cloudflare"
zone_id = "zone-id"
        token_env = "CLOUDFLARE_API_TOKEN"
"#;
        let parsed: ProjectConfig = toml::from_str(text).unwrap();
        let custom = &parsed.connect.custom_domain;
        assert_eq!(
            custom.validated().unwrap().unwrap().rp_id,
            "box.example.com"
        );
        assert!(custom.acme_issuance_enabled);
        assert!(matches!(
            &custom.dns,
            Some(CustomDomainDnsConfig::Cloudflare { zone_id, .. }) if zone_id == "zone-id"
        ));
        assert_eq!(
            custom.validated_dns_credential_fallback().unwrap(),
            Some(("dns:cloudflare", "CLOUDFLARE_API_TOKEN".to_string()))
        );
        let serialized = toml::to_string(&parsed.connect).unwrap();
        assert!(!serialized.to_ascii_lowercase().contains("secret ="));
        assert!(!serialized.to_ascii_lowercase().contains("token ="));

        let mut invalid = (*custom).clone();
        invalid.dns = Some(CustomDomainDnsConfig::Cloudflare {
            zone_id: "zone-id".to_string(),
            token_env: Some("INTENDANT_UNSCRUBBED_TOKEN".to_string()),
            propagation_delay_secs: 10,
        });
        assert!(invalid.validated().is_err());
        assert!(invalid.validated_dns_credential_fallback().is_err());
        assert_eq!(
            invalid.dns_credential_env_for_child_scrub().as_deref(),
            Some("INTENDANT_UNSCRUBBED_TOKEN")
        );

        let malformed_domain = CustomDomainConfig {
            enabled: true,
            name: Some("*.example.com".to_string()),
            dns: Some(CustomDomainDnsConfig::Cloudflare {
                zone_id: "zone-id".to_string(),
                token_env: Some("OWNER_DNS_API_TOKEN".to_string()),
                propagation_delay_secs: 10,
            }),
            ..Default::default()
        };
        assert!(malformed_domain.validated().is_err());
        assert_eq!(
            malformed_domain
                .dns_credential_env_for_child_scrub()
                .as_deref(),
            Some("OWNER_DNS_API_TOKEN")
        );
    }

    #[test]
    fn custom_domain_propagation_delay_is_bounded_for_each_provider() {
        let base = CustomDomainConfig {
            enabled: true,
            name: Some("box.example.com".to_string()),
            ..Default::default()
        };
        for (delay_secs, should_pass) in [
            (0, true),
            (MAX_CUSTOM_DNS_PROPAGATION_DELAY_SECS, true),
            (u64::MAX, false),
        ] {
            for dns in [
                CustomDomainDnsConfig::Cloudflare {
                    zone_id: "zone-id".to_string(),
                    token_env: None,
                    propagation_delay_secs: delay_secs,
                },
                CustomDomainDnsConfig::Rfc2136 {
                    server: "ns1.example.com:53".to_string(),
                    zone: "example.com".to_string(),
                    key_name: "intendant-acme.".to_string(),
                    secret_env: None,
                    ttl_secs: 60,
                    propagation_delay_secs: delay_secs,
                },
            ] {
                let config = CustomDomainConfig {
                    dns: Some(dns),
                    ..base.clone()
                };
                let result = config.validated();
                assert_eq!(
                    result.is_ok(),
                    should_pass,
                    "delay {delay_secs} validation result: {result:?}"
                );
                if !should_pass {
                    assert!(result
                        .unwrap_err()
                        .contains("propagation_delay_secs must be at most 3600 seconds"));
                }
            }
        }
    }

    #[test]
    fn connect_config_store_uses_daemon_file_when_projectless() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("connect.toml");
        let store = ConnectConfigStore::DaemonFile(path.clone());

        let mut config = store.load().unwrap();
        assert!(!config.enabled);
        config.enabled = true;
        store.save(&config).unwrap();
        assert!(path.exists());
        assert!(store.load().unwrap().enabled);

        // Rooted daemons keep resolving to the project store.
        match ConnectConfigStore::for_project_root(Some(std::path::Path::new("/tmp/p"))) {
            ConnectConfigStore::Project(root) => {
                assert_eq!(root, std::path::PathBuf::from("/tmp/p"))
            }
            ConnectConfigStore::DaemonFile(_) => panic!("rooted daemon must use the project store"),
        }
    }
}
