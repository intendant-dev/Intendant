//! The settings surface: payload (de)serialization + normalization,
//! runtime overrides, POST application + control-msg dispatch, API-key
//! set/status, and the thin per-route stream handlers.

use super::*;
use std::io::Read;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct CodexModelChoice {
    pub id: String,
    pub display_name: String,
    pub default_reasoning_effort: String,
    pub reasoning_efforts: Vec<String>,
}

const MAX_CODEX_MODELS_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CODEX_AUTH_METADATA_BYTES: usize = 64 * 1024;

#[derive(serde::Deserialize)]
struct CodexModelsCache {
    #[serde(default)]
    models: Vec<CachedCodexModel>,
}

#[derive(serde::Deserialize)]
struct CachedCodexModel {
    slug: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Vec<CachedCodexReasoningLevel>,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    supported_in_api: Option<bool>,
}

#[derive(serde::Deserialize)]
struct CachedCodexReasoningLevel {
    effort: String,
}

#[derive(serde::Deserialize)]
struct CodexAuthMetadata {
    #[serde(default)]
    auth_mode: Option<String>,
}

fn read_bounded_file(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= max_bytes).then_some(bytes)
}

/// Match Codex's picker filter: ChatGPT and agent-identity auth use the
/// Codex backend and can expose subscription-only models; API-key (or
/// unknown) auth only gets entries marked `supported_in_api`.
fn codex_auth_uses_codex_backend(codex_home: &Path) -> bool {
    let bytes =
        match read_bounded_file(&codex_home.join("auth.json"), MAX_CODEX_AUTH_METADATA_BYTES) {
            Some(bytes) => bytes,
            None => return false,
        };
    let auth: CodexAuthMetadata = match serde_json::from_slice(&bytes) {
        Ok(auth) => auth,
        Err(_) => return false,
    };
    matches!(
        auth.auth_mode
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("chatgpt" | "chatgptauthtokens" | "agentidentity")
    )
}

/// Read the model vocabulary Codex cached for its currently signed-in
/// account. The cache is advisory UI data only: Codex remains the launch-time
/// authority, malformed/oversized files fall back to the conservative daemon
/// catalog, and custom ids remain available in the picker.
fn codex_model_choices_from_cache(codex_home: &Path) -> Option<Vec<CodexModelChoice>> {
    let bytes = read_bounded_file(
        &codex_home.join("models_cache.json"),
        MAX_CODEX_MODELS_CACHE_BYTES,
    )?;
    let cache: CodexModelsCache = serde_json::from_slice(&bytes).ok()?;
    let uses_codex_backend = codex_auth_uses_codex_backend(codex_home);
    let mut seen = std::collections::HashSet::new();
    let mut choices = Vec::new();
    for cached in cache.models {
        if cached
            .visibility
            .as_deref()
            .is_some_and(|visibility| !visibility.eq_ignore_ascii_case("list"))
            || (!uses_codex_backend && cached.supported_in_api == Some(false))
        {
            continue;
        }
        let id = cached.slug.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let static_entry = crate::project::codex_model_catalog_entry(id);
        let mut reasoning_efforts = Vec::new();
        for level in cached.supported_reasoning_levels {
            let effort = level.effort.trim();
            if !effort.is_empty()
                && !reasoning_efforts
                    .iter()
                    .any(|existing: &String| existing == effort)
            {
                reasoning_efforts.push(effort.to_string());
            }
        }
        if reasoning_efforts.is_empty() {
            if let Some(entry) = static_entry {
                reasoning_efforts = entry
                    .reasoning_efforts
                    .iter()
                    .map(|effort| (*effort).to_string())
                    .collect();
            }
        }
        let mut default_reasoning_effort = cached
            .default_reasoning_level
            .as_deref()
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .map(str::to_string)
            .or_else(|| static_entry.map(|entry| entry.default_reasoning_effort.to_string()))
            .or_else(|| {
                reasoning_efforts
                    .iter()
                    .find(|effort| effort.as_str() == "medium")
                    .cloned()
            })
            .or_else(|| reasoning_efforts.first().cloned())
            .unwrap_or_default();
        if !default_reasoning_effort.is_empty()
            && !reasoning_efforts.contains(&default_reasoning_effort)
        {
            reasoning_efforts.push(default_reasoning_effort.clone());
        }
        if default_reasoning_effort.is_empty() && !reasoning_efforts.is_empty() {
            default_reasoning_effort = reasoning_efforts[0].clone();
        }
        let display_name = cached.display_name.trim();
        choices.push(CodexModelChoice {
            id: id.to_string(),
            display_name: if display_name.is_empty() {
                id.to_string()
            } else {
                display_name.to_string()
            },
            default_reasoning_effort,
            reasoning_efforts,
        });
    }
    (!choices.is_empty()).then_some(choices)
}

/// Settings payload for GET/POST /api/settings.
/// Flattened view of intendant.toml sections relevant to the web dashboard.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SettingsPayload {
    // Computer Use
    pub cu_provider: Option<String>,
    pub cu_model: Option<String>,
    pub cu_backend: String,
    /// Read-only: `[experimental] cu_first_routing` from intendant.toml.
    /// The dashboard shows the CU provider/model rows only when the
    /// vaulted routing is enabled; the flag itself is file-only.
    #[serde(default)]
    pub cu_first_routing: bool,
    // Presence
    pub presence_enabled: bool,
    pub presence_provider: Option<String>,
    pub presence_model: Option<String>,
    pub presence_live_provider: Option<String>,
    pub presence_live_model: Option<String>,
    // Transcription
    pub transcription_enabled: bool,
    pub transcription_provider: String,
    pub transcription_model: String,
    pub transcription_endpoint: Option<String>,
    pub transcription_language: Option<String>,
    // Recording
    pub recording_enabled: bool,
    pub recording_framerate: u32,
    pub recording_quality: String,
    // Live Audio
    pub live_audio_enabled: bool,
    pub live_audio_timeout_secs: u64,
    // Runtime write sandbox (the native agent's shell/file-tool write
    // confinement, persisted to `[sandbox]` — distinct from the
    // Codex-specific `codex_sandbox` below). Live state is resolved at
    // the transport edge ([`SandboxSettingsView`]).
    /// GET: the effective live state. POST: `Some` persists intent to
    /// `[sandbox] enabled` and — unless a CLI flag pins the state —
    /// live-applies via `crate::sandbox::apply_sandbox_state`.
    #[serde(default)]
    pub sandbox_enabled: Option<bool>,
    /// Read-only: `--sandbox`/`--no-sandbox` pinned the live state for
    /// this daemon run; saves then only persist intent for the next start.
    #[serde(default)]
    pub sandbox_locked_by_flag: bool,
    /// Read-only: the effective write-grant set the next spawn sees.
    #[serde(default)]
    pub sandbox_write_paths: Vec<String>,
    /// GET: the configured `[sandbox] extra_write_paths`. POST: `Some`
    /// replaces the config list (entries trimmed, empties dropped).
    #[serde(default)]
    pub sandbox_extra_write_paths: Option<Vec<String>>,
    // External agent default (persisted to `[agent] default_backend`).
    // Values: "codex" | "claude-code" | "kimi" | "pi" | "agy" | None (internal agent).
    #[serde(default)]
    pub external_agent: Option<String>,
    // Codex runtime config (persisted to `[agent.codex]`). Mirrored here so
    // the Activity → Control sub-tab can load in one fetch.
    #[serde(default)]
    pub codex_command: Option<String>,
    /// Managed-capable (Intendant-aware fork) codex binary; managed
    /// sessions spawn it instead of `codex_command`. Empty string clears.
    #[serde(default)]
    pub codex_managed_command: Option<String>,
    #[serde(default)]
    pub codex_sandbox: Option<String>,
    #[serde(default)]
    pub codex_approval_policy: Option<String>,
    #[serde(default)]
    pub codex_model: Option<String>,
    #[serde(default)]
    pub codex_reasoning_effort: Option<String>,
    /// Read-only picker catalog. POST callers may omit it; GET derives it
    /// from the daemon's canonical Codex model snapshot.
    #[serde(default)]
    pub codex_models: Vec<CodexModelChoice>,
    /// Read-only union accepted by the daemon, used for custom model ids.
    #[serde(default)]
    pub codex_reasoning_efforts: Vec<String>,
    // Empty / omitted = inherit Codex config; "standard" sends an explicit
    // normal/clear override for Intendant-managed Codex sessions.
    #[serde(default)]
    pub codex_service_tier: Option<String>,
    #[serde(default)]
    pub codex_web_search: Option<bool>,
    #[serde(default)]
    pub codex_network_access: Option<bool>,
    #[serde(default)]
    pub codex_writable_roots: Option<Vec<String>>,
    #[serde(default, alias = "codex_context_recovery")]
    pub codex_managed_context: Option<String>,
    #[serde(default)]
    pub codex_context_archive: Option<String>,
    // Other external-agent executable commands. The Settings pane does not
    // edit these today, but the New Session pane uses them as per-launch
    // command/path defaults.
    #[serde(default)]
    pub claude_command: Option<String>,
    // Claude Code runtime config (persisted to `[agent.claude_code]`).
    // Mirrors the Codex/Gemini fields for the Activity → Control sub-tab.
    #[serde(default)]
    pub claude_model: Option<String>,
    /// Daemon-default reasoning effort (`--effort`). Empty string is an
    /// explicit clear; omission leaves the existing value untouched.
    #[serde(default)]
    pub claude_effort: Option<String>,
    /// Read-only vocabulary accepted by the daemon
    /// (`crate::project::CLAUDE_EFFORTS`); POST callers may omit it.
    #[serde(default)]
    pub claude_efforts: Vec<String>,
    /// Read-only daemon default. Sessions select their own billing mode.
    #[serde(default, skip_deserializing)]
    pub claude_auth_mode: Option<String>,
    /// Derived from the billing enum; never accepted as a mutation.
    #[serde(default, skip_deserializing)]
    pub claude_auth_modes: Vec<String>,
    #[serde(default)]
    pub claude_permission_mode: Option<String>,
    #[serde(default)]
    pub claude_allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub kimi_command: Option<String>,
    #[serde(default)]
    pub kimi_model: Option<String>,
    #[serde(default)]
    pub kimi_thinking: Option<String>,
    #[serde(default)]
    pub kimi_permission_mode: Option<String>,
    #[serde(default)]
    pub kimi_plan_mode: Option<bool>,
    #[serde(default)]
    pub kimi_swarm_mode: Option<bool>,
    /// Kimi's exact active-tool override. `Some([])` means no optional tools;
    /// `None` is only a mutation when `kimi_allowed_tools_cleared` is true.
    #[serde(default)]
    pub kimi_allowed_tools: Option<Vec<String>>,
    /// Explicitly remove the override and restore Kimi's native profile
    /// defaults. Needed because an omitted or JSON-null `Option` otherwise
    /// means "leave this Settings field unchanged" on PATCH-like POSTs.
    #[serde(default)]
    pub kimi_allowed_tools_cleared: Option<bool>,
    // Antigravity launch defaults. Existing ACP sessions keep their settings.
    #[serde(default)]
    pub agy_command: Option<String>,
    #[serde(default)]
    pub agy_model: Option<String>,
    #[serde(default)]
    pub agy_sandbox: Option<bool>,
    // Pi launch defaults persist directly to `[agent.pi]`. Unlike Codex and
    // Kimi, Pi deliberately has no daemon-wide mirrored runtime-config
    // object: new sessions load the project config, reattached sessions use it
    // as a base beneath their persisted overlay, and active sessions use their
    // per-session model/thinking actions.
    #[serde(default)]
    pub pi_command: Option<String>,
    #[serde(default)]
    pub pi_model: Option<String>,
    #[serde(default)]
    pub pi_thinking: Option<String>,
    /// Pi's exact active-tool override. `Some([])` disables all tools;
    /// `None` mutates only when `pi_allowed_tools_cleared` is true.
    #[serde(default)]
    pub pi_allowed_tools: Option<Vec<String>>,
    /// Explicitly remove the active-tool override and restore Pi's profile
    /// defaults. JSON null/omission otherwise means "leave unchanged".
    #[serde(default)]
    pub pi_allowed_tools_cleared: Option<bool>,
    // Per-category approval rules (persisted to `[approval]`). Exposed here
    // for the dashboard's "Approval rules" controls to populate the selects.
    // Live edits flow through the `set_approval_rule` ControlMsg, not through
    // `apply_settings_payload`, so these are display/read-only in the payload.
    // Values: "auto" | "ask" | "deny".
    #[serde(default = "default_settings_approval_auto")]
    pub approval_file_read: String,
    #[serde(default = "default_settings_approval_ask")]
    pub approval_file_write: String,
    #[serde(default = "default_settings_approval_ask")]
    pub approval_file_delete: String,
    #[serde(default = "default_settings_approval_auto")]
    pub approval_command_exec: String,
    #[serde(default = "default_settings_approval_auto")]
    pub approval_network: String,
    #[serde(default = "default_settings_approval_ask")]
    pub approval_destructive: String,
    #[serde(default = "default_settings_approval_ask")]
    pub approval_display_control: String,
    #[serde(default = "default_settings_approval_auto")]
    pub approval_tool_call: String,
    // Env var overrides (read-only, shown in UI)
    #[serde(default)]
    pub env_overrides: std::collections::HashMap<String, String>,
}

pub(crate) fn default_settings_approval_auto() -> String {
    crate::autonomy::ApprovalRule::Auto.as_str().to_string()
}

pub(crate) fn default_settings_approval_ask() -> String {
    crate::autonomy::ApprovalRule::Ask.as_str().to_string()
}

pub(crate) fn normalize_settings_codex_command(input: Option<&str>) -> String {
    normalize_settings_agent_command(input, "codex")
}

pub(crate) fn normalize_settings_agent_command(input: Option<&str>, fallback: &str) -> String {
    let trimmed = input.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn settings_payload_from_config(
    config: &crate::project::ProjectConfig,
) -> SettingsPayload {
    let mut env_overrides = std::collections::HashMap::new();
    for (key, var) in [
        ("CU_PROVIDER", "CU_PROVIDER"),
        ("CU_MODEL", "CU_MODEL"),
        ("PRESENCE_PROVIDER", "PRESENCE_PROVIDER"),
        ("PRESENCE_MODEL", "PRESENCE_MODEL"),
        ("PROVIDER", "PROVIDER"),
        ("MODEL_NAME", "MODEL_NAME"),
    ] {
        if let Ok(val) = std::env::var(var) {
            env_overrides.insert(key.to_string(), val);
        }
    }
    SettingsPayload {
        cu_provider: config.computer_use.provider.clone(),
        cu_model: config.computer_use.model.clone(),
        cu_backend: config.computer_use.backend.clone(),
        cu_first_routing: config.experimental.cu_first_routing,
        presence_enabled: config.presence.enabled,
        presence_provider: config.presence.provider.clone(),
        presence_model: config.presence.model.clone(),
        presence_live_provider: config.presence.live_provider.clone(),
        presence_live_model: config.presence.live_model.clone(),
        transcription_enabled: config.transcription.enabled,
        transcription_provider: config.transcription.provider.clone(),
        transcription_model: config.transcription.model.clone(),
        transcription_endpoint: config.transcription.endpoint.clone(),
        transcription_language: config.transcription.language.clone(),
        recording_enabled: config.recording.enabled,
        recording_framerate: config.recording.framerate,
        recording_quality: config.recording.quality.clone(),
        live_audio_enabled: config.live_audio.enabled,
        live_audio_timeout_secs: config.live_audio.default_timeout_secs,
        // Live sandbox state is overlaid at the transport edge; the pure
        // config view carries only the persisted extras.
        sandbox_enabled: None,
        sandbox_locked_by_flag: false,
        sandbox_write_paths: Vec::new(),
        sandbox_extra_write_paths: Some(config.sandbox.extra_write_paths.clone()),
        external_agent: config.agent.default_backend.clone(),
        codex_command: Some(config.agent.codex.command.clone()),
        codex_managed_command: config.agent.codex.managed_command.clone(),
        codex_sandbox: Some(crate::project::normalize_sandbox_mode(
            &config.agent.codex.sandbox,
        )),
        codex_approval_policy: Some(crate::project::normalize_approval_policy(
            &config.agent.codex.approval_policy,
        )),
        codex_model: config.agent.codex.model.clone(),
        codex_reasoning_effort: crate::project::normalize_reasoning_effort(
            config.agent.codex.reasoning_effort.as_deref(),
        ),
        codex_models: crate::project::CODEX_MODEL_CATALOG
            .iter()
            .map(|entry| CodexModelChoice {
                id: entry.id.to_string(),
                display_name: entry.display_name.to_string(),
                default_reasoning_effort: entry.default_reasoning_effort.to_string(),
                reasoning_efforts: entry
                    .reasoning_efforts
                    .iter()
                    .map(|effort| (*effort).to_string())
                    .collect(),
            })
            .collect(),
        codex_reasoning_efforts: crate::project::CODEX_REASONING_EFFORTS
            .iter()
            .filter(|effort| !effort.is_empty())
            .map(|effort| (*effort).to_string())
            .collect(),
        codex_service_tier: crate::project::normalize_codex_service_tier(
            config.agent.codex.service_tier.as_deref(),
        ),
        codex_web_search: Some(config.agent.codex.web_search),
        codex_network_access: Some(config.agent.codex.network_access),
        codex_writable_roots: Some(config.agent.codex.writable_roots.clone()),
        codex_managed_context: Some(crate::project::normalize_codex_managed_context(
            &config.agent.codex.managed_context,
        )),
        codex_context_archive: Some(crate::project::normalize_codex_context_archive(
            &config.agent.codex.context_archive,
        )),
        claude_command: Some(config.agent.claude_code.command.clone()),
        claude_auth_mode: Some(config.agent.claude_code.auth_mode.as_str().to_string()),
        claude_auth_modes: crate::project::ClaudeAuthMode::ALL
            .iter()
            .map(|mode| mode.as_str().to_string())
            .collect(),
        claude_model: config.agent.claude_code.model.clone(),
        claude_effort: crate::project::normalize_claude_effort(
            config.agent.claude_code.effort.as_deref(),
        ),
        claude_efforts: crate::project::CLAUDE_EFFORTS
            .iter()
            .map(|effort| (*effort).to_string())
            .collect(),
        claude_permission_mode: Some(crate::project::normalize_claude_permission_mode(
            &config.agent.claude_code.permission_mode,
        )),
        claude_allowed_tools: Some(config.agent.claude_code.allowed_tools.clone()),
        kimi_command: Some(config.agent.kimi.command.clone()),
        kimi_model: config.agent.kimi.model.clone(),
        kimi_thinking: crate::project::normalize_kimi_thinking(
            config.agent.kimi.thinking.as_deref(),
        ),
        kimi_permission_mode: Some(crate::project::normalize_kimi_permission_mode(
            &config.agent.kimi.permission_mode,
        )),
        kimi_plan_mode: Some(config.agent.kimi.plan_mode),
        kimi_swarm_mode: Some(config.agent.kimi.swarm_mode),
        kimi_allowed_tools: config.agent.kimi.allowed_tools.clone(),
        kimi_allowed_tools_cleared: Some(config.agent.kimi.allowed_tools.is_none()),
        agy_command: Some(config.agent.agy.command.clone()),
        agy_model: config.agent.agy.model.clone(),
        agy_sandbox: Some(config.agent.agy.sandbox),
        pi_command: Some(config.agent.pi.command.clone()),
        pi_model: config.agent.pi.model.clone(),
        pi_thinking: crate::project::normalize_pi_thinking(config.agent.pi.thinking.as_deref()),
        pi_allowed_tools: config.agent.pi.allowed_tools.clone(),
        pi_allowed_tools_cleared: Some(config.agent.pi.allowed_tools.is_none()),
        approval_file_read: config.approval.file_read.as_str().to_string(),
        approval_file_write: config.approval.file_write.as_str().to_string(),
        approval_file_delete: config.approval.file_delete.as_str().to_string(),
        approval_command_exec: config.approval.command_exec.as_str().to_string(),
        approval_network: config.approval.network.as_str().to_string(),
        approval_destructive: config.approval.destructive.as_str().to_string(),
        approval_display_control: config.approval.display_control.as_str().to_string(),
        approval_tool_call: config.approval.tool_call.as_str().to_string(),
        env_overrides,
    }
}

pub(crate) async fn settings_payload_with_runtime_overrides(
    config: &crate::project::ProjectConfig,
    runtime: &RuntimeSettingsState,
) -> SettingsPayload {
    let mut payload = settings_payload_from_config(config);
    if let Some(presence_enabled) = runtime.presence_enabled {
        payload.presence_enabled = presence_enabled;
    }
    if let Some(shared_external_agent) = &runtime.external_agent {
        payload.external_agent = shared_external_agent
            .read()
            .await
            .as_ref()
            .map(|backend| backend.as_short_str().to_string());
    }
    if let Some(codex_home) = runtime.codex_home.as_deref() {
        if let Some(models) = codex_model_choices_from_cache(codex_home) {
            // Preserve the daemon's canonical custom-id vocabulary, then
            // append any account-advertised effort that is newer than this
            // build so the picker remains forward-compatible.
            for effort in models
                .iter()
                .flat_map(|model| model.reasoning_efforts.iter())
            {
                if !payload.codex_reasoning_efforts.contains(effort) {
                    payload.codex_reasoning_efforts.push(effort.clone());
                }
            }
            payload.codex_models = models;
        }
    }
    payload
}

/// Live runtime-write-sandbox state as the settings GET reports it. The
/// transport edge resolves it from the process ([`Self::live`]); the
/// response core takes it as a parameter so tests inject a fixed view
/// instead of reading process state (the hermeticity convention).
#[derive(Debug, Clone, Default)]
pub(crate) struct SandboxSettingsView {
    pub(crate) enabled: bool,
    pub(crate) locked_by_flag: bool,
    pub(crate) write_paths: Vec<String>,
}

impl SandboxSettingsView {
    pub(crate) fn live() -> Self {
        Self {
            enabled: crate::sandbox::sandbox_active(),
            locked_by_flag: crate::sandbox::sandbox_flag_lock().is_some(),
            write_paths: crate::sandbox::effective_write_paths()
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
        }
    }
}

pub(crate) async fn settings_get_response_body(
    project_root: Option<&Path>,
    runtime_settings: &RuntimeSettingsState,
) -> String {
    settings_get_response_body_with_sandbox(
        project_root,
        runtime_settings,
        SandboxSettingsView::live(),
    )
    .await
}

pub(crate) async fn settings_get_response_body_with_sandbox(
    project_root: Option<&Path>,
    runtime_settings: &RuntimeSettingsState,
    sandbox: SandboxSettingsView,
) -> String {
    let settings_root = runtime_settings.settings_root.as_deref().or(project_root);
    match settings_root {
        Some(root) => match crate::project::Project::from_root(root.to_path_buf()) {
            Ok(proj) => {
                let mut payload =
                    settings_payload_with_runtime_overrides(&proj.config, runtime_settings).await;
                payload.sandbox_enabled = Some(sandbox.enabled);
                payload.sandbox_locked_by_flag = sandbox.locked_by_flag;
                payload.sandbox_write_paths = sandbox.write_paths;
                serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
            }
            Err(e) => serde_json::json!({"error": e.to_string()}).to_string(),
        },
        None => serde_json::json!({"error": "No project root"}).to_string(),
    }
}

pub(crate) fn apply_settings_payload(
    config: &mut crate::project::ProjectConfig,
    payload: &SettingsPayload,
) {
    config.computer_use.provider = payload.cu_provider.clone();
    config.computer_use.model = payload.cu_model.clone();
    config.computer_use.backend = payload.cu_backend.clone();
    config.presence.enabled = payload.presence_enabled;
    config.presence.provider = payload.presence_provider.clone();
    config.presence.model = payload.presence_model.clone();
    config.presence.live_provider = payload.presence_live_provider.clone();
    config.presence.live_model = payload.presence_live_model.clone();
    config.transcription.enabled = payload.transcription_enabled;
    config.transcription.provider = payload.transcription_provider.clone();
    config.transcription.model = payload.transcription_model.clone();
    config.transcription.endpoint = payload.transcription_endpoint.clone();
    config.transcription.language = payload.transcription_language.clone();
    config.recording.enabled = payload.recording_enabled;
    config.recording.framerate = payload.recording_framerate;
    config.recording.quality = payload.recording_quality.clone();
    config.live_audio.enabled = payload.live_audio_enabled;
    config.live_audio.default_timeout_secs = payload.live_audio_timeout_secs;
    if let Some(enabled) = payload.sandbox_enabled {
        // Persist intent even when a CLI flag pins the live state — the
        // flag lock only skips the live apply (settings_post_result).
        config.sandbox.enabled = Some(enabled);
    }
    if let Some(paths) = payload.sandbox_extra_write_paths.as_ref() {
        config.sandbox.extra_write_paths = paths
            .iter()
            .map(|path| path.trim().to_string())
            .filter(|path| !path.is_empty())
            .collect();
    }
    // Normalize empty strings to None so the TOML doesn't end up with
    // `default_backend = ""` — the loader treats "" as a valid override
    // and would try to resolve it to a backend.
    config.agent.default_backend =
        payload
            .external_agent
            .as_ref()
            .and_then(|s| if s.is_empty() { None } else { Some(s.clone()) });
    if payload.codex_command.is_some() {
        config.agent.codex.command =
            normalize_settings_codex_command(payload.codex_command.as_deref());
    }
    if payload.codex_managed_command.is_some() {
        // Empty clears the override (managed sessions fall back to
        // `command`); anything else is the fork binary path.
        config.agent.codex.managed_command = payload
            .codex_managed_command
            .as_deref()
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty())
            .map(str::to_string);
    }
    if let Some(mode) = payload.codex_sandbox.as_deref() {
        config.agent.codex.sandbox = crate::project::normalize_sandbox_mode(mode);
    }
    if let Some(policy) = payload.codex_approval_policy.as_deref() {
        config.agent.codex.approval_policy = crate::project::normalize_approval_policy(policy);
    }
    if payload.codex_model.is_some() {
        // Empty clears the override (Codex chooses its account/config
        // default). Omission leaves the existing value untouched for older
        // partial API clients.
        config.agent.codex.model = payload
            .codex_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_string);
    }
    if payload.codex_reasoning_effort.is_some() {
        config.agent.codex.reasoning_effort =
            crate::project::normalize_reasoning_effort(payload.codex_reasoning_effort.as_deref());
    }
    if payload.codex_service_tier.is_some() {
        config.agent.codex.service_tier =
            crate::project::normalize_codex_service_tier(payload.codex_service_tier.as_deref());
    }
    if let Some(enabled) = payload.codex_web_search {
        config.agent.codex.web_search = enabled;
    }
    if let Some(enabled) = payload.codex_network_access {
        config.agent.codex.network_access = enabled;
    }
    if let Some(roots) = payload.codex_writable_roots.as_ref() {
        config.agent.codex.writable_roots = roots
            .iter()
            .map(|root| root.trim().to_string())
            .filter(|root| !root.is_empty())
            .collect();
    }
    if let Some(mode) = payload.codex_managed_context.as_deref() {
        config.agent.codex.managed_context = crate::project::normalize_codex_managed_context(mode);
    }
    if let Some(mode) = payload.codex_context_archive.as_deref() {
        config.agent.codex.context_archive = crate::project::normalize_codex_context_archive(mode);
    }
    if payload.claude_command.is_some() {
        config.agent.claude_code.command =
            normalize_settings_agent_command(payload.claude_command.as_deref(), "claude");
    }
    if payload.claude_model.is_some() {
        // Empty clears the override (claude picks its configured default);
        // values canonicalize (dropped-prefix repair) like claude_effort.
        config.agent.claude_code.model =
            crate::project::normalize_claude_model(payload.claude_model.as_deref());
    }
    if payload.claude_effort.is_some() {
        // Empty clears the daemon default (the CLI picks per model), like
        // codex_reasoning_effort above.
        config.agent.claude_code.effort =
            crate::project::normalize_claude_effort(payload.claude_effort.as_deref());
    }
    if let Some(mode) = payload.claude_permission_mode.as_deref() {
        config.agent.claude_code.permission_mode =
            crate::project::normalize_claude_permission_mode(mode);
    }
    if let Some(tools) = payload.claude_allowed_tools.as_ref() {
        config.agent.claude_code.allowed_tools = tools
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
    }
    if payload.kimi_command.is_some() {
        config.agent.kimi.command =
            normalize_settings_agent_command(payload.kimi_command.as_deref(), "kimi");
    }
    if payload.kimi_model.is_some() {
        config.agent.kimi.model = payload
            .kimi_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(ToString::to_string);
    }
    if payload.kimi_thinking.is_some() {
        config.agent.kimi.thinking =
            crate::project::normalize_kimi_thinking(payload.kimi_thinking.as_deref());
    }
    if let Some(mode) = payload.kimi_permission_mode.as_deref() {
        config.agent.kimi.permission_mode = crate::project::normalize_kimi_permission_mode(mode);
    }
    if let Some(enabled) = payload.kimi_plan_mode {
        config.agent.kimi.plan_mode = enabled;
    }
    if let Some(enabled) = payload.kimi_swarm_mode {
        config.agent.kimi.swarm_mode = enabled;
    }
    if payload.kimi_allowed_tools_cleared == Some(true) {
        config.agent.kimi.allowed_tools = None;
    } else if let Some(tools) = payload.kimi_allowed_tools.as_deref() {
        config.agent.kimi.allowed_tools = Some(normalize_kimi_allowed_tools(tools));
    }
    if payload.agy_command.is_some() {
        config.agent.agy.command =
            normalize_settings_agent_command(payload.agy_command.as_deref(), "agy");
    }
    if let Some(model) = payload.agy_model.as_deref() {
        config.agent.agy.model = Some(model.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
    }
    if let Some(enabled) = payload.agy_sandbox {
        config.agent.agy.sandbox = enabled;
    }
    if payload.pi_command.is_some() {
        config.agent.pi.command =
            normalize_settings_agent_command(payload.pi_command.as_deref(), "pi");
    }
    if payload.pi_model.is_some() {
        config.agent.pi.model = payload
            .pi_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(ToString::to_string);
    }
    if payload.pi_thinking.is_some() {
        config.agent.pi.thinking =
            crate::project::normalize_pi_thinking(payload.pi_thinking.as_deref());
    }
    if payload.pi_allowed_tools_cleared == Some(true) {
        config.agent.pi.allowed_tools = None;
    } else if let Some(tools) = payload.pi_allowed_tools.as_deref() {
        config.agent.pi.allowed_tools = Some(crate::project::normalize_pi_allowed_tools(tools));
    }
}

pub(crate) fn settings_post_result(
    body_text: &str,
    project_root: Option<&Path>,
    bus: &EventBus,
    caller_may_manage_credentials: bool,
) -> (u16, String) {
    settings_post_result_with_sandbox_apply(
        body_text,
        project_root,
        bus,
        caller_may_manage_credentials,
        live_apply_sandbox_settings,
    )
}

/// Protect changes to executables and the Antigravity terminal sandbox.
/// Only a normalized change needs credentials.manage. Dashboard saves
/// echo unrelated fields, including unchanged launch settings.
fn protected_launch_changes(
    payload: &SettingsPayload,
    config: &crate::project::ProjectConfig,
) -> Vec<&'static str> {
    let mut denied = Vec::new();
    if payload.codex_command.is_some() {
        let next = normalize_settings_codex_command(payload.codex_command.as_deref());
        if next != config.agent.codex.command {
            denied.push("codex_command");
        }
    }
    if payload.codex_managed_command.is_some() {
        let next = payload
            .codex_managed_command
            .as_deref()
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty())
            .map(str::to_string);
        if next != config.agent.codex.managed_command {
            denied.push("codex_managed_command");
        }
    }
    if payload.claude_command.is_some() {
        let next = normalize_settings_agent_command(payload.claude_command.as_deref(), "claude");
        if next != config.agent.claude_code.command {
            denied.push("claude_command");
        }
    }
    if payload.kimi_command.is_some() {
        let next = normalize_settings_agent_command(payload.kimi_command.as_deref(), "kimi");
        if next != config.agent.kimi.command {
            denied.push("kimi_command");
        }
    }
    if payload.pi_command.is_some() {
        let next = normalize_settings_agent_command(payload.pi_command.as_deref(), "pi");
        if next != config.agent.pi.command {
            denied.push("pi_command");
        }
    }
    if payload.agy_command.is_some() {
        let next = normalize_settings_agent_command(payload.agy_command.as_deref(), "agy");
        if next != config.agent.agy.command {
            denied.push("agy_command");
        }
    }
    if payload
        .agy_sandbox
        .is_some_and(|enabled| enabled != config.agent.agy.sandbox)
    {
        denied.push("agy_sandbox");
    }
    denied
}

/// The write-sandbox live-apply seam `settings_post_result` runs after a
/// successful save: recompute + apply the grant environment so the next
/// runtime spawn picks the change up, unless a CLI flag pins the state
/// (then the save only persisted intent for the next start). Standalone
/// so the POST core's tests inject a recorder instead of mutating
/// process env (hermeticity convention); this seam itself is covered by
/// the sandbox e2e.
fn live_apply_sandbox_settings(
    sandbox: &crate::project::SandboxProjectConfig,
) -> Result<(), String> {
    if crate::sandbox::sandbox_flag_lock().is_some() {
        return Ok(());
    }
    // Unset means the default applies: the write sandbox is ON (the
    // startup resolution in `sandbox_enabled`, minus the CLI flags).
    crate::sandbox::apply_sandbox_state(sandbox.enabled.unwrap_or(true), &sandbox.extra_write_paths)
        .map(|_| ())
}

pub(crate) fn settings_post_result_with_sandbox_apply(
    body_text: &str,
    project_root: Option<&Path>,
    bus: &EventBus,
    caller_may_manage_credentials: bool,
    sandbox_live_apply: impl FnOnce(&crate::project::SandboxProjectConfig) -> Result<(), String>,
) -> (u16, String) {
    let Some(root) = project_root else {
        return (
            400,
            serde_json::json!({"error": "No project root"}).to_string(),
        );
    };
    let payload = match serde_json::from_str::<SettingsPayload>(body_text) {
        Ok(payload) => payload,
        Err(e) => {
            return (
                400,
                serde_json::json!({"error": format!("Invalid settings: {}", e)}).to_string(),
            );
        }
    };
    let mut proj = match crate::project::Project::from_root(root.to_path_buf()) {
        Ok(proj) => proj,
        Err(e) => {
            return (500, serde_json::json!({"error": e.to_string()}).to_string());
        }
    };
    if !caller_may_manage_credentials {
        let denied = protected_launch_changes(&payload, &proj.config);
        if !denied.is_empty() {
            return (
                403,
                serde_json::json!({
                    "error": format!(
                        "Changing {} requires credential-management authority (credentials.manage). \
                         These settings control which executable runs with your credentials and \
                         whether its commands run in a sandbox. Save from an owner surface.",
                        denied.join(", ")
                    ),
                    "denied_fields": denied,
                })
                .to_string(),
            );
        }
    }
    apply_settings_payload(&mut proj.config, &payload);
    match proj.save_config() {
        Ok(()) => {
            dispatch_agent_settings_control_msgs(bus, &payload);
            // Live-apply the write sandbox only when the payload touched
            // it — an older client's partial save must not re-apply (or
            // clear) grant state it never mentioned. A failed apply after
            // a successful save still answers 200: the save happened, and
            // the body reports the apply verdict.
            let applied = if payload.sandbox_enabled.is_some()
                || payload.sandbox_extra_write_paths.is_some()
            {
                sandbox_live_apply(&proj.config.sandbox)
            } else {
                Ok(())
            };
            let body = match applied {
                Ok(()) => serde_json::json!({"ok": true, "applied": true}),
                Err(e) => serde_json::json!({"ok": true, "applied": false, "apply_error": e}),
            };
            (200, body.to_string())
        }
        Err(e) => (500, serde_json::json!({"error": e.to_string()}).to_string()),
    }
}

/// Mirror just-persisted external-agent settings into the live control plane.
///
/// `apply_settings_payload` + `save_config` update the TOML, but session
/// launches read the live `CodexRuntimeConfig`, which OVERLAYS the TOML
/// (`project_with_runtime_config`). Without this, an API client that POSTs
/// `codex_managed_context: "managed"` sees /api/settings echo the new value
/// while sessions keep launching with the stale live value until a daemon
/// restart. Frontends stay display-only, so we don't write shared state here:
/// we emit the same `ControlMsg`s a dashboard would, and the control plane
/// (the single writer) updates shared state, broadcasts `CodexConfigChanged`,
/// and re-persists the normalized value. That second persist is intentional
/// and idempotent — both paths run the same normalizers, and the gateway's
/// own synchronous TOML write (kept above) is what makes an immediate
/// GET /api/settings read back the saved values.
///
/// Optional fields dispatch only when present, mirroring
/// `apply_settings_payload`'s partial-client compatibility. The dashboard's
/// full payload includes the bool and list fields, while older partial API
/// clients can omit them without clearing live state.
///
/// Pi and Antigravity have no daemon-wide runtime-config overlay.
/// Their global defaults live only in the project config; new sessions load that source,
/// reattached sessions use it beneath their persisted overlay, and active-session
/// changes travel through thread actions. Keeping that boundary thin avoids
/// adding a Pi-shaped state mirror throughout the agent OS merely to configure
/// the replaceable engine below.
pub(crate) fn dispatch_agent_settings_control_msgs(bus: &EventBus, payload: &SettingsPayload) {
    bus.send(AppEvent::ControlCommand(ControlMsg::SetExternalAgent {
        agent: payload.external_agent.clone(),
    }));
    if payload.codex_command.is_some() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetCodexCommand {
            command: payload.codex_command.clone(),
        }));
    }
    if payload.codex_managed_command.is_some() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetCodexManagedCommand {
                command: payload.codex_managed_command.clone(),
            },
        ));
    }
    if let Some(mode) = payload.codex_sandbox.clone() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetCodexSandbox {
            mode,
        }));
    }
    if let Some(policy) = payload.codex_approval_policy.clone() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetCodexApprovalPolicy { policy },
        ));
    }
    if payload.codex_model.is_some() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetCodexModel {
            model: payload.codex_model.clone(),
        }));
    }
    if payload.codex_reasoning_effort.is_some() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetCodexReasoningEffort {
                effort: payload.codex_reasoning_effort.clone(),
            },
        ));
    }
    if payload.codex_service_tier.is_some() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetCodexServiceTier {
            service_tier: payload.codex_service_tier.clone(),
        }));
    }
    if let Some(enabled) = payload.codex_web_search {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetCodexWebSearch {
            enabled,
        }));
    }
    if let Some(enabled) = payload.codex_network_access {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetCodexNetworkAccess { enabled },
        ));
    }
    if let Some(roots) = payload.codex_writable_roots.clone() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetCodexWritableRoots { roots },
        ));
    }
    if let Some(mode) = payload.codex_managed_context.clone() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetCodexManagedContext { mode },
        ));
    }
    if let Some(mode) = payload.codex_context_archive.clone() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetCodexContextArchive { mode },
        ));
    }
    if payload.claude_model.is_some() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetClaudeModel {
            model: payload.claude_model.clone(),
        }));
    }
    if payload.claude_effort.is_some() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetClaudeEffort {
            effort: payload.claude_effort.clone(),
        }));
    }
    if let Some(mode) = payload.claude_permission_mode.clone() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetClaudePermissionMode { mode },
        ));
    }
    if let Some(tools) = payload.claude_allowed_tools.clone() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetClaudeAllowedTools { tools },
        ));
    }
    if let Some(command) = payload.kimi_command.clone() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetKimiCommand {
            command,
        }));
    }
    if payload.kimi_model.is_some() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetKimiModel {
            model: payload.kimi_model.clone(),
        }));
    }
    if payload.kimi_thinking.is_some() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetKimiThinking {
            thinking: payload.kimi_thinking.clone(),
        }));
    }
    if let Some(mode) = payload.kimi_permission_mode.clone() {
        bus.send(AppEvent::ControlCommand(
            ControlMsg::SetKimiPermissionMode { mode },
        ));
    }
    if let Some(enabled) = payload.kimi_plan_mode {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetKimiPlanMode {
            enabled,
        }));
    }
    if let Some(enabled) = payload.kimi_swarm_mode {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetKimiSwarmMode {
            enabled,
        }));
    }
    if payload.kimi_allowed_tools_cleared == Some(true) {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetKimiAllowedTools {
            tools: None,
        }));
    } else if let Some(tools) = payload.kimi_allowed_tools.clone() {
        bus.send(AppEvent::ControlCommand(ControlMsg::SetKimiAllowedTools {
            tools: Some(tools),
        }));
    }
}

fn normalize_kimi_allowed_tools(tools: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for tool in tools {
        let tool = tool.trim();
        if !tool.is_empty() && !normalized.iter().any(|candidate| candidate == tool) {
            normalized.push(tool.to_string());
        }
    }
    normalized
}

/// Return JSON with boolean flags indicating which API keys are usable —
/// an active credential lease counts the same as a configured .env key.
/// Field names derive from [`crate::provider::PROVIDER_KEY_ENV_VARS`]
/// (`OPENAI_API_KEY` → `openai`), the single authoritative key list.
pub(crate) fn get_api_key_status_json() -> String {
    let mut map = serde_json::Map::new();
    for name in crate::provider::PROVIDER_KEY_ENV_VARS {
        let short = name.trim_end_matches("_API_KEY").to_ascii_lowercase();
        map.insert(
            short,
            serde_json::Value::Bool(crate::credential_leases::provider_key_available(name)),
        );
    }
    serde_json::Value::Object(map).to_string()
}

pub(crate) fn api_key_status_response_body() -> String {
    get_api_key_status_json()
}

/// Whether any provider credential is usable at all — the aggregate of
/// [`get_api_key_status_json`], safe to expose at presence level.
pub(crate) fn any_provider_credential_usable() -> bool {
    crate::provider::PROVIDER_KEY_ENV_VARS
        .iter()
        .any(|name| crate::credential_leases::provider_key_available(name))
}

pub(crate) fn project_root_response_body(project_root: Option<&Path>) -> String {
    serde_json::json!({
        "project_root": project_root.map(|root| root.to_string_lossy().to_string())
    })
    .to_string()
}

/// Availability of the external-agent backends (Codex, Claude Code, Kimi, Pi, Antigravity):
/// the configured command, whether it resolves to an executable, when this
/// daemon last ran a session with it, and passive protocol-compatibility
/// evidence for that exact artifact. The status path remains stat/read-only
/// and never launches any CLI. Deliberately independent
/// of provider fueling — external agents bring their own credentials, so
/// the dashboard pairs this with the `fueled` flag instead of letting the
/// first-run nudge claim an unfueled daemon can't do anything. `home`
/// arrives from the transport edge (last-run recency and local-login
/// probes read under it), so tests inject a tempdir instead of reading
/// the live account (the CLAUDE.md tests-are-hermetic convention);
/// `state_root` arrives the same way for the daemon-learned model
/// catalogs.
fn external_agents_probe(
    project_root: Option<&Path>,
    home: &Path,
    state_root: &Path,
) -> serde_json::Value {
    let agent_config = project_root
        .and_then(|root| crate::project::Project::from_root(root.to_path_buf()).ok())
        .map(|project| project.config.agent)
        .unwrap_or_default();
    let mut agents = crate::external_agent::backend_availability_json(&agent_config, home);
    // The approval-gated install lane rides each row: availability + the
    // exact command derive from the install-command matrix, the state
    // from the daemon's install registry (backend_install.rs). The
    // dashboard's Install buttons and the approval-wall copy both consume
    // THIS payload — the matrix is declared once. Stamped at row birth so
    // the TTL-cached body and the change-broadcast rows carry the same
    // install objects; the dashboard's install lanes fetch through the
    // explicit `refresh` lane, so a live install's state transitions
    // never wait out the passive cache.
    if let Some(rows) = agents.as_array_mut() {
        let registry = crate::backend_install::global_registry();
        for row in rows {
            let Some(id) = row.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(backend) = crate::external_agent::AgentBackend::from_str_loose(id) else {
                continue;
            };
            let install = crate::backend_install::install_status_json(&registry, &backend);
            let id = id.to_string();
            let Some(obj) = row.as_object_mut() else {
                continue;
            };
            obj.insert("install".to_string(), install);
            // The daemon-learned model catalog rides the same row (card
            // 01KZR0QP9A): present when a live run reported one, honest
            // null + reason when not — never a fabricated list. Only
            // catalog-capable backends carry the fields at all; every SPA
            // model picker derives from THIS payload.
            if crate::backend_model_catalog::CATALOG_CAPABLE_BACKEND_IDS.contains(&id.as_str()) {
                let installed = obj
                    .get("installed")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let (models, reason) =
                    crate::backend_model_catalog::row_models_json(state_root, &id, installed);
                obj.insert("models".to_string(), models);
                if let Some(reason) = reason {
                    obj.insert(
                        "models_reason".to_string(),
                        serde_json::Value::String(reason.to_string()),
                    );
                }
                // The compiled-baseline suggestions ride beside the learned
                // catalog (card 01KZR67RHT), already minus every learned id
                // — a fresh install's picker gets real, clearly-suggestion-
                // labeled choices while compiled entries never masquerade
                // as observed truth inside `models`.
                if let Some(suggestions) =
                    crate::backend_model_catalog::row_compiled_suggestions_json(state_root, &id)
                {
                    obj.insert("compiled_suggestions".to_string(), suggestions);
                }
            }
        }
    }
    agents
}

/// How long a served availability probe stays authoritative before a
/// request re-runs it. The probe is stat-only (never executes a CLI), so
/// this is a chatter bound, not a cost shield — a deliberate constant,
/// not a knob: 30s keeps every passive surface at most half a minute
/// stale while the explicit `refresh` lane (picker open, Vault tab open)
/// stays exact at the moment of user intent.
const EXTERNAL_AGENTS_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// One cached availability probe for a `(project_root, home)` serving
/// identity (a real daemon has exactly one; tests inject tempdirs and get
/// their own entries — the hermeticity convention).
struct ExternalAgentsProbeEntry {
    probed_at: std::time::Instant,
    body: String,
    /// `(backend id, installed, model-catalog capture stamp)` fingerprint
    /// of the served rows — the change signal the repaint event keys on.
    /// Deliberately only the flips that make an open picker WRONG: the
    /// `installed` grey-out and the model-catalog vocabulary (card
    /// 01KZR0QP9A). Last-used stamps and compatibility digests churn
    /// without either meaning.
    fingerprint: Vec<(String, bool, Option<u64>)>,
}

type ExternalAgentsProbeCache =
    Mutex<HashMap<(Option<PathBuf>, PathBuf, PathBuf), ExternalAgentsProbeEntry>>;

fn external_agents_probe_cache() -> &'static ExternalAgentsProbeCache {
    static CACHE: OnceLock<ExternalAgentsProbeCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// A served availability response plus the change it observed, if any.
struct ExternalAgentsServed {
    body: String,
    /// `Some(fresh row array)` when this call ran the probe and a
    /// backend's `installed` differs from the previously served rows —
    /// the caller broadcasts it so every open dashboard repaints. `None`
    /// on cache hits, on the first probe (nothing served yet to differ
    /// from), and on no-change re-probes.
    changed: Option<serde_json::Value>,
}

/// Bounded-TTL serving core for `/api/external-agents` + its tunnel twin.
///
/// The boot-time probe going stale was a real owner incident: a backend
/// CLI installed mid-run stayed greyed out in every open dashboard until
/// a full daemon restart. Serving is request-driven and cache-bounded:
/// a result younger than [`EXTERNAL_AGENTS_PROBE_TTL`] serves from cache,
/// an older one re-probes, and `refresh` (the explicit user-intent lane)
/// always re-probes. The cache and clock are injected so tests drive the
/// TTL without wall-time sleeps.
fn external_agents_serve_in(
    cache: &ExternalAgentsProbeCache,
    project_root: Option<&Path>,
    home: &Path,
    state_root: &Path,
    refresh: bool,
    now: std::time::Instant,
) -> ExternalAgentsServed {
    let key = (
        project_root.map(Path::to_path_buf),
        home.to_path_buf(),
        state_root.to_path_buf(),
    );
    // Held across the probe on purpose: concurrent stale requests would
    // all stat the same artifacts, so serializing them costs nothing and
    // keeps exactly one change event per observed flip.
    let mut cache = cache.lock().expect("external-agents probe cache poisoned");
    if !refresh {
        if let Some(entry) = cache.get(&key) {
            if now.saturating_duration_since(entry.probed_at) < EXTERNAL_AGENTS_PROBE_TTL {
                return ExternalAgentsServed {
                    body: entry.body.clone(),
                    changed: None,
                };
            }
        }
    }
    let agents = external_agents_probe(project_root, home, state_root);
    let fingerprint: Vec<(String, bool, Option<u64>)> = agents
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    let id = row
                        .get("id")
                        .and_then(|id| id.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let catalog_stamp =
                        crate::backend_model_catalog::catalog_fingerprint(state_root, &id);
                    (
                        id,
                        row.get("installed")
                            .and_then(|i| i.as_bool())
                            .unwrap_or(false),
                        catalog_stamp,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let body = serde_json::json!({
        "external_agents": agents,
        "install_platform": crate::backend_install::InstallPlatform::current()
            .map(|platform| platform.as_str()),
    })
    .to_string();
    let changed = match cache.get(&key) {
        Some(previous) if previous.fingerprint != fingerprint => Some(agents),
        _ => None,
    };
    cache.insert(
        key,
        ExternalAgentsProbeEntry {
            probed_at: now,
            body: body.clone(),
            fingerprint,
        },
    );
    ExternalAgentsServed { body, changed }
}

/// Payload for POST /api/external-agents/install.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstallProposalPayload {
    backend: String,
    destination: Option<account_import::Destination>,
    #[serde(default)]
    status_only: bool,
}

pub(crate) enum InstallAccess<'a> {
    Owner(Option<&'a crate::peer::PeerRegistry>),
    DirectFullControl,
    IndividualOnly,
}

fn batch_status(registry: &crate::backend_install::InstallRegistry) -> ApiResponse {
    let rows = crate::external_agent::AgentBackend::ALL.map(|agent| {
        let status=crate::backend_install::install_status_json(registry, &agent);
        serde_json::json!({"backend":agent.as_short_str(),"label":agent.to_string(),"state":status["state"]})
    });
    ApiResponse::json(200, JsonBody::Value(serde_json::json!({"installs":rows})))
}

async fn install_on_peer(
    registry: Option<&crate::peer::PeerRegistry>,
    target: account_import::Destination,
    status_only: bool,
) -> Result<ApiResponse, &'static str> {
    const FAILED: &str = "Check the destination’s connection, version and Full control grant.";
    let handle = target.handle(registry).ok_or(FAILED)?;
    let mut response = target
        .post(&handle, "/api/external-agents/install")?
        .json(&serde_json::json!({"backend":"all","status_only":status_only}))
        .send()
        .await
        .map_err(|_| FAILED)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(FAILED);
    }
    // The remote endpoint has no say in what appears as an installer or a
    // link on the sending dashboard. Accept only a bounded status vector.
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| FAILED)? {
        if data.len() + chunk.len() > 4096 {
            return Err(FAILED);
        }
        data.extend_from_slice(&chunk);
    }
    let payload: serde_json::Value = serde_json::from_slice(&data).map_err(|_| FAILED)?;
    let rows = payload["installs"].as_array().ok_or(FAILED)?;
    let agents = crate::external_agent::AgentBackend::ALL;
    if rows.len() != agents.len() {
        return Err(FAILED);
    }
    let mut result = Vec::new();
    for (row, agent) in rows.iter().zip(agents) {
        let state = row["state"].as_str().ok_or(FAILED)?;
        if row["backend"] != agent.as_short_str()
            || !matches!(
                state,
                "idle"
                    | "waiting_approval"
                    | "running"
                    | "succeeded"
                    | "refused"
                    | "declined"
                    | "failed"
            )
        {
            return Err(FAILED);
        }
        result.push(serde_json::json!({"backend":agent.as_short_str(),"label":agent.to_string(),"state":state}));
    }
    Ok(ApiResponse::json(
        200,
        JsonBody::Value(serde_json::json!({"installs":result})),
    ))
}

/// POST /api/external-agents/install + the tunnel's
/// `api_external_agent_install`: propose one CLI or the full set and
/// report progress. Never executes in-request — see `backend_install.rs`.
/// `state_root` arrives from the transport edge (hermeticity convention).
pub(crate) async fn external_agent_install_api_response(
    access: InstallAccess<'_>,
    body_text: &str,
    bus: EventBus,
    state_root: PathBuf,
) -> ApiResponse {
    let Ok(payload) = serde_json::from_str::<InstallProposalPayload>(body_text) else {
        return ApiResponse::json(
            400,
            JsonBody::Value(
                serde_json::json!({ "error": "expected a JSON body with a `backend` field" }),
            ),
        );
    };
    let registry = crate::backend_install::global_registry();
    let batch = payload.backend == "all";
    if batch {
        if let Some(destination) = payload.destination {
            let InstallAccess::Owner(peers) = access else {
                return ApiResponse::json_error(403, "Only the owner can choose a destination.");
            };
            return install_on_peer(peers, destination, payload.status_only)
                .await
                .unwrap_or_else(|e| ApiResponse::json_error(409, e));
        }
        if matches!(access, InstallAccess::IndividualOnly) {
            return ApiResponse::json_error(
                403,
                "Use the owner dashboard or a direct Full control connection.",
            );
        }
        if payload.status_only {
            return batch_status(&registry);
        }
    } else if payload.destination.is_some() || payload.status_only {
        return ApiResponse::json_error(400, "Choose all agents for a batch install.");
    }
    match crate::backend_install::propose_install(
        bus,
        registry.clone(),
        state_root,
        &payload.backend,
    )
    .await
    {
        Ok(_) if batch => batch_status(&registry),
        Ok(_) => {
            let backend = crate::external_agent::AgentBackend::from_str_loose(&payload.backend)
                .expect("propose_install accepted the backend");
            ApiResponse::json(
                200,
                JsonBody::Value(serde_json::json!({
                    "backend": backend.as_short_str(),
                    "install": crate::backend_install::install_status_json(&registry, &backend),
                })),
            )
        }
        Err(crate::backend_install::ProposeRefusal::UnknownBackend(name)) => ApiResponse::json(
            404,
            JsonBody::Value(serde_json::json!({
                "error": format!("unknown backend `{name}`"),
            })),
        ),
        Err(crate::backend_install::ProposeRefusal::NoLane { backend, platform }) => {
            ApiResponse::json(
                409,
                JsonBody::Value(serde_json::json!({
                    "error": format!(
                        "no supported install lane for `{backend}` on {platform} — install it \
                         manually on the daemon machine"
                    ),
                })),
            )
        }
    }
}

/// Payload for POST /api/api-keys.
#[derive(serde::Deserialize)]
pub(crate) struct SetApiKeysPayload {
    keys: std::collections::HashMap<String, String>,
}

/// The `.env` file POST /api/api-keys persists provider keys to
/// (`<config_dir>/intendant/.env`). Resolved here — at the transport
/// edges — so the persist core takes the path as a parameter and stays
/// hermetically testable (tests inject a tempdir path; the CLAUDE.md
/// tests-are-hermetic convention). `None` when the platform reports no
/// config directory.
pub(crate) fn api_keys_env_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("intendant").join(".env"))
}

/// POST /api/api-keys persist core: validate the payload against the
/// authoritative provider key list, persist to `env_path`, and set the
/// keys in the current process so future provider instantiations pick
/// them up without a restart. Failures report in the body — the
/// endpoint's historical contract answers 200 either way. A successful
/// write lands in the custody-audit trail (key names only) attributed to
/// `audit_actor`/`audit_origin`, which the transport edge derives from
/// the gate-bound principal.
pub(crate) fn set_api_keys_result(
    env_path: Option<&Path>,
    body: &str,
    audit_actor: &str,
    audit_origin: &str,
) -> String {
    let payload: SetApiKeysPayload = match serde_json::from_str(body) {
        Ok(p) => p,
        Err(e) => {
            return serde_json::json!({"error": format!("Invalid payload: {}", e)}).to_string();
        }
    };

    // Only allow known key names (the authoritative provider key list).
    for key in payload.keys.keys() {
        if !crate::provider::PROVIDER_KEY_ENV_VARS.contains(&key.as_str()) {
            return serde_json::json!({"error": format!("Unknown key: {}", key)}).to_string();
        }
    }

    let Some(env_path) = env_path else {
        return serde_json::json!({"error": "Cannot determine config directory"}).to_string();
    };

    // Custody-held keys are refreshed in custody — a save must never
    // regress a migrated key back into the `.env`. The rest take the
    // `.env` path below, exactly as before migration.
    let mut env_keys = std::collections::BTreeMap::new();
    for (key, val) in &payload.keys {
        if crate::key_custody::provider_key_in_custody(key) {
            if let Err(e) = crate::key_custody::store_provider_key(key, val) {
                return serde_json::json!({"error": format!("custody save failed: {}", e)})
                    .to_string();
            }
        } else {
            env_keys.insert(key.clone(), val.clone());
        }
    }

    // Ensure the directory exists.
    if let Some(config_dir) = env_path.parent() {
        if let Err(e) = std::fs::create_dir_all(config_dir) {
            return serde_json::json!({"error": format!("Cannot create config dir: {}", e)})
                .to_string();
        }
    }

    // Read existing content (may not exist yet).
    let existing = std::fs::read_to_string(env_path).unwrap_or_default();

    // Build updated content: replace existing lines, append new ones.
    // Only non-custody keys touch the file.
    let mut lines: Vec<String> = existing.lines().map(|l| l.to_string()).collect();
    let mut written_keys = std::collections::HashSet::new();

    for line in &mut lines {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(eq_pos) = trimmed.find('=') {
            let var_name = trimmed[..eq_pos].trim().to_string();
            if let Some(new_val) = env_keys.get(&var_name) {
                *line = format!("{}={}", var_name, new_val);
                written_keys.insert(var_name);
            }
        }
    }

    // Append keys that weren't already in the file.
    for (key, val) in &env_keys {
        if !written_keys.contains(key.as_str()) {
            lines.push(format!("{}={}", key, val));
        }
    }

    let new_content = lines.join("\n") + "\n";
    if let Err(e) = crate::file_watcher::atomic_write(env_path, new_content.as_bytes()) {
        return serde_json::json!({"error": format!("Write failed: {}", e)}).to_string();
    }

    // Set env vars in the current process so future provider instantiations
    // pick them up without requiring a restart.
    for (key, val) in &payload.keys {
        std::env::set_var(key, val);
    }

    if !payload.keys.is_empty() {
        let mut names: Vec<&str> = payload.keys.keys().map(String::as_str).collect();
        names.sort_unstable();
        let custody_count = payload.keys.len() - env_keys.len();
        let detail = if custody_count == 0 {
            format!(
                "{} provider key(s) replaced in the daemon .env",
                payload.keys.len()
            )
        } else {
            format!(
                "{} provider key(s) replaced ({custody_count} in custody, {} in the daemon .env)",
                payload.keys.len(),
                env_keys.len()
            )
        };
        crate::credential_audit::record_with_origin(
            crate::credential_audit::EVENT_PROVIDER_KEYS_WRITTEN,
            "provider_env",
            &names.join(", "),
            audit_actor,
            audit_origin,
            detail,
        );
    }

    serde_json::json!({"ok": true}).to_string()
}

// ── Transport-neutral cores (transport-unification design §2.1, S5):
//    the settings/keys family. Each fn is the single response builder
//    both lanes render — the HTTP shims below hand them to
//    `write_api_response`; the tunnel twins frame them through the
//    dispatch adapters.

/// JSON under the bare tail (`Connection: close` only, NO
/// `Cache-Control`) — the historical framing of the api-keys POST and
/// the diagnostics sink, minus the wildcard ACAO those shapes once
/// baked in (CORS is the row posture's decision, not a response's).
pub(crate) fn bare_json_response(status: u16, body: String) -> ApiResponse {
    ApiResponse::Json {
        status,
        body: JsonBody::PreSerialized(body),
        headers: vec![("Connection", "close".to_string())],
    }
}

/// GET /api/settings + the tunnel's `api_settings`: the flattened
/// settings payload — or the historical error body, still under 200.
pub(crate) async fn settings_get_api_response(
    project_root: Option<&Path>,
    runtime_settings: &RuntimeSettingsState,
) -> ApiResponse {
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(settings_get_response_body(project_root, runtime_settings).await),
    )
}

/// POST /api/settings + the tunnel's `api_settings_save`.
pub(crate) fn settings_post_api_response(
    body_text: &str,
    project_root: Option<&Path>,
    bus: &EventBus,
    caller_may_manage_credentials: bool,
) -> ApiResponse {
    let (status, body) =
        settings_post_result(body_text, project_root, bus, caller_may_manage_credentials);
    ApiResponse::json(status, JsonBody::PreSerialized(body))
}

/// POST /api/api-keys + the tunnel's `api_api_keys_save`: always 200 —
/// the historical lane reports failures in the body — under the bare
/// tail. `env_path` arrives from the transport edge
/// ([`api_keys_env_path`]).
pub(crate) fn api_keys_save_api_response(
    env_path: Option<&Path>,
    body_text: &str,
    audit_actor: &str,
    audit_origin: &str,
) -> ApiResponse {
    bare_json_response(
        200,
        set_api_keys_result(env_path, body_text, audit_actor, audit_origin),
    )
}

/// GET /api/api-key-status + the tunnel's `api_key_status`.
pub(crate) fn api_key_status_api_response() -> ApiResponse {
    ApiResponse::json(200, JsonBody::PreSerialized(api_key_status_response_body()))
}

/// GET /api/project-root + the tunnel's `api_project_root`.
pub(crate) fn project_root_api_response(project_root: Option<&Path>) -> ApiResponse {
    ApiResponse::json(
        200,
        JsonBody::PreSerialized(project_root_response_body(project_root)),
    )
}

/// GET /api/external-agents + the tunnel's `api_external_agents`, on the
/// bounded-TTL serving cache. `refresh` is the request's explicit
/// re-probe flag (`?refresh=1` / the tunnel param — the picker-open and
/// Vault-tab-open lanes); `bus` broadcasts the repaint event when a probe
/// observes an `installed` or model-catalog flip (`None` only in bus-less
/// tests). `home` and `state_root` arrive from the transport edge
/// (hermeticity convention).
pub(crate) fn external_agents_api_response(
    project_root: Option<&Path>,
    home: &Path,
    state_root: &Path,
    refresh: bool,
    bus: Option<&EventBus>,
) -> ApiResponse {
    let served = external_agents_serve_in(
        external_agents_probe_cache(),
        project_root,
        home,
        state_root,
        refresh,
        std::time::Instant::now(),
    );
    if let (Some(bus), Some(agents)) = (bus, served.changed) {
        bus.send(AppEvent::ExternalAgentsChanged { agents });
    }
    ApiResponse::json(200, JsonBody::PreSerialized(served.body))
}

// ---------------------------------------------------------------------------
// MCP-over-HTTP (Streamable HTTP) types
// ---------------------------------------------------------------------------
//
// rmcp's Streamable HTTP transport expects:
//   - Requests (with `id`):   200 OK + application/json body
//   - Notifications (no `id`): 202 Accepted + empty body
//
// Returning 200+JSON for notifications causes rmcp to try deserializing the
// body as ServerJsonRpcMessage, which fails because there's no valid `id`.

pub(crate) async fn handle_project_root(
    stream: DemuxStream,
    project_root: Option<PathBuf>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = project_root_api_response(project_root.as_deref());
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_settings_post(
    stream: DemuxStream,
    body_text: String,
    bus: EventBus,
    project_root: Option<PathBuf>,
    caller_may_manage_credentials: bool,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = settings_post_api_response(
        &body_text,
        project_root.as_deref(),
        &bus,
        caller_may_manage_credentials,
    );
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_settings_get(
    stream: DemuxStream,
    project_root: Option<PathBuf>,
    runtime_settings: RuntimeSettingsState,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = settings_get_api_response(project_root.as_deref(), &runtime_settings).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_api_keys_post(
    stream: DemuxStream,
    body_text: String,
    audit_actor: String,
    audit_origin: &'static str,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    // The transport edge resolves the ambient env path; the neutral core
    // below it is path-parameterized (hermeticity convention).
    let response = api_keys_save_api_response(
        api_keys_env_path().as_deref(),
        &body_text,
        &audit_actor,
        audit_origin,
    );
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_api_key_status(
    stream: DemuxStream,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    write_api_response(stream, api_key_status_api_response(), cors, fleet_origin).await;
}

// Transport-edge handler: every param is one injected edge resolution
// (stream/cors framing, the hermeticity roots, the explicit-refresh flag,
// the broadcast bus) — distinct dependencies, not a bundle.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_external_agents(
    stream: DemuxStream,
    project_root: Option<PathBuf>,
    home: PathBuf,
    state_root: PathBuf,
    refresh: bool,
    bus: EventBus,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = external_agents_api_response(
        project_root.as_deref(),
        &home,
        &state_root,
        refresh,
        Some(&bus),
    );
    write_api_response(stream, response, cors, fleet_origin).await;
}
