//! Pure BrowserWorkspace wire DTOs carried by `AppEvent` / `OutboundEvent`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrowserWorkspaceProvider {
    Auto,
    Cdp,
    SystemCdp,
    Playwright,
    AgentBrowser,
    Stream,
}

impl BrowserWorkspaceProvider {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("auto")
            .to_ascii_lowercase()
            .as_str()
        {
            "cdp" | "chrome" | "chromium" => Self::Cdp,
            "system_cdp" | "system-cdp" | "system_chrome" | "system-chrome" => Self::SystemCdp,
            "playwright" => Self::Playwright,
            "agent_browser" | "agent-browser" | "agentbrowser" => Self::AgentBrowser,
            "stream" | "streamed" | "remote_stream" | "remote-stream" => Self::Stream,
            _ => Self::Auto,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cdp => "cdp",
            Self::SystemCdp => "system_cdp",
            Self::Playwright => "playwright",
            Self::AgentBrowser => "agent_browser",
            Self::Stream => "stream",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrowserWorkspaceStatus {
    Starting,
    Ready,
    Closed,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrowserWorkspacePreviewMode {
    Semantic,
    Screenshot,
    Stream,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserWorkspacePlacement {
    /// "local" or "peer". Kept stringly on the wire so older clients can
    /// forward unknown future placement kinds.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
}

impl BrowserWorkspacePlacement {
    pub fn local() -> Self {
        Self {
            kind: "local".to_string(),
            peer_id: None,
        }
    }

    pub fn peer(peer_id: String) -> Self {
        Self {
            kind: "peer".to_string(),
            peer_id: Some(peer_id),
        }
    }

    pub fn is_local(&self) -> bool {
        self.kind.eq_ignore_ascii_case("local") && self.peer_id.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserWorkspaceLease {
    pub holder_id: String,
    pub holder_kind: String,
    pub acquired_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserWorkspace {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub provider: BrowserWorkspaceProvider,
    pub requested_provider: BrowserWorkspaceProvider,
    pub placement: BrowserWorkspacePlacement,
    pub status: BrowserWorkspaceStatus,
    pub preview_mode: BrowserWorkspacePreviewMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session_id: Option<String>,
    /// Canonical Intendant virtual-display target (for example,
    /// `display_99`) when this workspace is explicitly display-bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_target: Option<String>,
    /// Durable provenance bit for owner-only native workspace state. This is
    /// independent of cleanup resources such as the optional window binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_only_native: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<BrowserWorkspaceExtension>,
    /// Public byte-identity receipt, without the private template path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_template: Option<Box<BrowserWorkspaceProfileTemplate>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_executable_source: Option<String>,
    /// Exact argv passed by this daemon to its browser child (excluding argv[0]).
    /// Private runtime provenance, not caller input or a parsed process title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_arguments: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debugging_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_http_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_ws_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_target_id: Option<String>,
    /// Exact owner-only macOS window binding when this workspace was launched
    /// onto an owned macOS monitor. This token grants no authority by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_window_binding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<BrowserWorkspaceLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserWorkspaceExtension {
    pub archive_sha256: String,
    pub archive_byte_length: u64,
    pub manifest_version: u32,
    pub version: String,
    /// Policy-selected, manifest-validated entrypoint. Absent only in archived workspace metadata.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub service_worker: String,
    pub load_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserWorkspaceProfileTemplate {
    pub archive_sha256: String,
    pub archive_byte_length: u64,
    pub imported_into_fresh_profile: bool,
}
