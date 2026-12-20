mod extension_policy;
#[cfg(target_os = "macos")]
mod macos;
pub(crate) mod managed_keyboard;
mod navigation;
mod profile_template;
pub(crate) mod task_access;
mod viewport;

pub(crate) mod launch_policy;

pub(crate) fn initialize_testing_notice_policy() -> Result<(), BrowserWorkspaceError> {
    launch_policy::initialize().map_err(|error| BrowserWorkspaceError::Launch(error.into()))
}

pub(crate) fn initialize_extension_policy(
    path: Option<&str>,
    sha256: Option<&str>,
) -> Result<(), BrowserWorkspaceError> {
    extension_policy::initialize(path, sha256)
}

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io::{Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::process::Child;
use tokio::sync::RwLock;

use crate::event::{AppEvent, EventBus};

pub type SharedBrowserWorkspaceRegistry = Arc<RwLock<BrowserWorkspaceRegistry>>;

static GLOBAL_BROWSER_WORKSPACES: OnceLock<SharedBrowserWorkspaceRegistry> = OnceLock::new();

const CDP_STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
const CDP_LIVENESS_TIMEOUT: Duration = Duration::from_secs(2);
const CDP_JSON_MAX_BYTES: usize = 1024 * 1024;
const DEVTOOLS_ACTIVE_PORT_FILE: &str = "DevToolsActivePort";
const DEVTOOLS_ACTIVE_PORT_MAX_BYTES: u64 = 4 * 1024;
const BROWSER_EXECUTABLE_ENV: &str = "INTENDANT_BROWSER_WORKSPACE_EXECUTABLE";
const LEGACY_BROWSER_EXECUTABLE_ENV: &str = "INTENDANT_BROWSER_EXECUTABLE";
// macOS-only system-browser escape hatch; other platforms' discovery path never consults it.
#[cfg(target_os = "macos")]
const ALLOW_SYSTEM_BROWSER_ENV: &str = "INTENDANT_BROWSER_WORKSPACE_ALLOW_SYSTEM_BROWSER";
#[cfg(target_os = "macos")]
const LEGACY_ALLOW_SYSTEM_BROWSER_ENV: &str = "INTENDANT_BROWSER_WORKSPACE_ALLOW_SYSTEM_CHROME";
const CHROME_FOR_TESTING_DOWNLOADS_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";
const BROWSER_EXTENSION_ARCHIVE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const BROWSER_EXTENSION_MAX_FILES: usize = 4_096;
const BROWSER_EXTENSION_MAX_UNPACKED_BYTES: u64 = 256 * 1024 * 1024;
const BROWSER_EXTENSION_MAX_ENTRY_BYTES: u64 = 96 * 1024 * 1024;
const BROWSER_EXTENSION_MANIFEST_MAX_BYTES: u64 = 1024 * 1024;

pub fn global_registry() -> SharedBrowserWorkspaceRegistry {
    GLOBAL_BROWSER_WORKSPACES
        .get_or_init(|| Arc::new(RwLock::new(BrowserWorkspaceRegistry::default())))
        .clone()
}

#[cfg(test)]
pub(crate) async fn insert_test_workspace(workspace: BrowserWorkspace) {
    global_registry().write().await.insert(workspace, None);
}

#[cfg(test)]
pub(crate) async fn remove_test_workspace(id: &str) {
    global_registry().write().await.remove(id);
}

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserProviderStatus {
    pub provider: BrowserWorkspaceProvider,
    pub available: bool,
    pub executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedBrowserStatus {
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub install_root: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ManagedBrowserInstallOptions {
    pub channel: String,
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedBrowserInstallResult {
    pub installed: bool,
    pub channel: String,
    pub version: String,
    pub platform: String,
    pub executable: String,
    pub source: String,
    pub install_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloaded_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateBrowserWorkspaceRequest {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub peer_id: Option<String>,
    #[serde(default)]
    pub owner_session_id: Option<String>,
    /// Explicit daemon-created virtual display (`display_99`, `:99`, or
    /// `99`). User-session, session-local, and foreign X servers are rejected.
    #[serde(default)]
    pub display_target: Option<String>,
    #[serde(default)]
    pub profile_dir: Option<String>,
    /// Optional immutable extension archive. These five fields are an
    /// all-or-none tuple and are accepted only by the managed CDP provider.
    #[serde(default)]
    pub extension_archive_path: Option<String>,
    #[serde(default)]
    pub extension_archive_sha256: Option<String>,
    #[serde(default)]
    pub extension_archive_byte_length: Option<u64>,
    #[serde(default)]
    pub extension_manifest_version: Option<u32>,
    #[serde(default)]
    pub extension_version: Option<String>,
    /// Optional owner-surface-only profile template. All three fields are
    /// required together; imported only into a new Linux extension profile.
    #[serde(default)]
    pub profile_template_archive_path: Option<String>,
    #[serde(default)]
    pub profile_template_archive_sha256: Option<String>,
    #[serde(default)]
    pub profile_template_archive_byte_length: Option<u64>,
    /// Optional exact CSS viewport WIDTHxHEIGHT; Linux display-bound profiles only.
    #[serde(default)]
    pub viewport: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserWorkspaceProfileTemplate {
    pub archive_sha256: String,
    pub archive_byte_length: u64,
    pub imported_into_fresh_profile: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BrowserExtensionArchiveSpec {
    service_worker: String,
    archive_path: PathBuf,
    archive_sha256: String,
    archive_byte_length: u64,
    manifest_version: u32,
    version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcquireBrowserWorkspaceRequest {
    pub workspace_id: String,
    pub holder_id: String,
    #[serde(default)]
    pub holder_kind: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseBrowserWorkspaceRequest {
    pub workspace_id: String,
    #[serde(default)]
    pub holder_id: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug)]
pub enum BrowserWorkspaceError {
    NotFound(String),
    LeaseHeld {
        workspace_id: String,
        holder_id: String,
    },
    Unsupported(String),
    Io(String),
    Launch(String),
    #[cfg(any(target_os = "macos", test))]
    CleanupPending {
        workspace_id: String,
        message: String,
    },
}

impl fmt::Display for BrowserWorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "browser workspace '{id}' not found"),
            Self::LeaseHeld {
                workspace_id,
                holder_id,
            } => write!(
                f,
                "browser workspace '{workspace_id}' is already leased by '{holder_id}'"
            ),
            Self::Unsupported(msg) | Self::Io(msg) | Self::Launch(msg) => f.write_str(msg),
            #[cfg(any(target_os = "macos", test))]
            Self::CleanupPending {
                workspace_id,
                message,
            } => write!(
                f,
                "workspace {workspace_id}: cleanup pending; {message}; inspect before retry"
            ),
        }
    }
}

impl std::error::Error for BrowserWorkspaceError {}

#[derive(Default)]
pub struct BrowserWorkspaceRegistry {
    workspaces: BTreeMap<String, BrowserWorkspace>,
    children: HashMap<String, Child>,
}

struct RetiredBrowserWorkspace {
    workspace: BrowserWorkspace,
    process_id: Option<u32>,
    child: Option<Child>,
}

struct StartingReservationGuard {
    workspace_id: String,
    bus: EventBus,
    armed: bool,
}

struct MacosBindingGuard {
    binding: Option<String>,
    bus: EventBus,
    authority: crate::macos_monitor::Authority,
}

impl MacosBindingGuard {
    #[cfg(target_os = "macos")]
    fn new(binding: String, bus: EventBus, authority: crate::macos_monitor::Authority) -> Self {
        Self {
            binding: Some(binding),
            bus,
            authority,
        }
    }

    fn disarm(&mut self) {
        self.binding = None;
    }
}

impl Drop for MacosBindingGuard {
    fn drop(&mut self) {
        let Some(binding) = self.binding.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let bus = self.bus.clone();
        let authority = self.authority.cleanup_scope();
        runtime.spawn(async move {
            if let Ok(receipt) = bus
                .macos_monitors
                .request(
                    crate::macos_monitor::Action::Window(
                        crate::macos_monitor::WindowAction::Unbind { binding },
                    ),
                    authority,
                )
                .await
            {
                let _ = receipt.commit();
            }
        });
    }
}

#[derive(Debug)]
struct ExtensionFilesystemGuard {
    profile_dir: PathBuf,
    extension_root: PathBuf,
    armed: bool,
}

impl ExtensionFilesystemGuard {
    fn new(profile_dir: PathBuf, extension_root: PathBuf) -> Self {
        Self {
            profile_dir,
            extension_root,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ExtensionFilesystemGuard {
    fn drop(&mut self) {
        if self.armed {
            cleanup_extension_workspace_paths(&self.profile_dir, &self.extension_root);
        }
    }
}

impl StartingReservationGuard {
    fn new(workspace_id: String, bus: EventBus) -> Self {
        Self {
            workspace_id,
            bus,
            armed: true,
        }
    }

    async fn cleanup(&mut self, message: &str) {
        remove_failed_reservation(&self.workspace_id, message, &self.bus).await;
        self.armed = false;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartingReservationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let workspace_id = self.workspace_id.clone();
        let bus = self.bus.clone();
        runtime.spawn(async move {
            remove_failed_reservation(
                &workspace_id,
                "browser workspace creation was cancelled before it became ready",
                &bus,
            )
            .await;
        });
    }
}

impl BrowserWorkspaceRegistry {
    pub fn list(&self) -> Vec<BrowserWorkspace> {
        self.workspaces.values().cloned().collect()
    }

    fn insert(&mut self, workspace: BrowserWorkspace, child: Option<Child>) {
        if let Some(child) = child {
            self.children.insert(workspace.id.clone(), child);
        }
        self.workspaces.insert(workspace.id.clone(), workspace);
    }

    fn remove(&mut self, id: &str) -> Option<(BrowserWorkspace, Option<Child>)> {
        let workspace = self.workspaces.remove(id)?;
        let child = self.children.remove(id);
        Some((workspace, child))
    }

    fn reconcile_display_bindings(&mut self) -> Vec<RetiredBrowserWorkspace> {
        self.reconcile_display_bindings_with(
            crate::virtual_display::process_owns_browser_bindable_display,
        )
    }

    fn reconcile_display_bindings_with(
        &mut self,
        display_is_live: impl Fn(u32) -> bool,
    ) -> Vec<RetiredBrowserWorkspace> {
        let stale: Vec<(String, String)> = self
            .workspaces
            .values()
            .filter(|workspace| {
                matches!(
                    workspace.status,
                    BrowserWorkspaceStatus::Starting | BrowserWorkspaceStatus::Ready
                )
            })
            .filter_map(|workspace| {
                let target = workspace.display_target.as_deref()?;
                let binding = parse_browser_display_binding(target).ok()?;
                let display_id = binding.linux_display_id()?;
                (!display_is_live(display_id))
                    .then(|| (workspace.id.clone(), binding.canonical().to_string()))
            })
            .collect();

        self.retire_display_bindings(stale, |display_target| {
            format!("bound virtual display {display_target} is no longer live; browser stopped")
        })
    }

    fn retire_workspaces_for_display(
        &mut self,
        display_id: u32,
        reason: &str,
    ) -> Vec<RetiredBrowserWorkspace> {
        let stale: Vec<(String, String)> = self
            .workspaces
            .values()
            .filter(|workspace| {
                matches!(
                    workspace.status,
                    BrowserWorkspaceStatus::Starting | BrowserWorkspaceStatus::Ready
                )
            })
            .filter_map(|workspace| {
                let binding =
                    parse_browser_display_binding(workspace.display_target.as_deref()?).ok()?;
                (binding.linux_display_id() == Some(display_id))
                    .then(|| (workspace.id.clone(), binding.canonical().to_string()))
            })
            .collect();

        self.retire_display_bindings(stale, |display_target| {
            format!("bound virtual display {display_target} was retired: {reason}")
        })
    }

    fn retire_display_bindings(
        &mut self,
        stale: Vec<(String, String)>,
        message: impl Fn(&str) -> String,
    ) -> Vec<RetiredBrowserWorkspace> {
        stale
            .into_iter()
            .filter_map(|(workspace_id, display_target)| {
                let workspace = self.workspaces.get_mut(&workspace_id)?;
                workspace.status = BrowserWorkspaceStatus::Error;
                workspace.lease = None;
                workspace.message = Some(message(&display_target));
                workspace.updated_at = now_string();
                workspace.debugging_port = None;
                workspace.cdp_http_url = None;
                workspace.cdp_ws_url = None;
                workspace.active_target_id = None;
                let process_id = workspace.process_id.take();
                let child = self.children.remove(&workspace_id);
                Some(RetiredBrowserWorkspace {
                    workspace: workspace.clone(),
                    process_id,
                    child,
                })
            })
            .collect()
    }

    fn acquire(
        &mut self,
        request: AcquireBrowserWorkspaceRequest,
    ) -> Result<BrowserWorkspace, BrowserWorkspaceError> {
        let workspace = self
            .workspaces
            .get_mut(&request.workspace_id)
            .ok_or_else(|| BrowserWorkspaceError::NotFound(request.workspace_id.clone()))?;
        if workspace.status != BrowserWorkspaceStatus::Ready {
            return Err(BrowserWorkspaceError::Unsupported(format!(
                "browser workspace '{}' is not ready (status: {:?})",
                request.workspace_id, workspace.status
            )));
        }
        if let Some(lease) = workspace.lease.as_ref() {
            if lease.holder_id != request.holder_id && !request.force {
                return Err(BrowserWorkspaceError::LeaseHeld {
                    workspace_id: request.workspace_id,
                    holder_id: lease.holder_id.clone(),
                });
            }
        }
        workspace.lease = Some(BrowserWorkspaceLease {
            holder_id: request.holder_id,
            holder_kind: request
                .holder_kind
                .unwrap_or_else(|| "agent".to_string())
                .trim()
                .to_string(),
            acquired_at: now_string(),
            note: request.note,
        });
        workspace.updated_at = now_string();
        Ok(workspace.clone())
    }

    fn release(
        &mut self,
        request: ReleaseBrowserWorkspaceRequest,
    ) -> Result<BrowserWorkspace, BrowserWorkspaceError> {
        let workspace = self
            .workspaces
            .get_mut(&request.workspace_id)
            .ok_or_else(|| BrowserWorkspaceError::NotFound(request.workspace_id.clone()))?;
        if let (Some(expected), Some(lease)) =
            (request.holder_id.as_deref(), workspace.lease.as_ref())
        {
            if !expected.trim().is_empty() && lease.holder_id != expected {
                return Err(BrowserWorkspaceError::LeaseHeld {
                    workspace_id: request.workspace_id,
                    holder_id: lease.holder_id.clone(),
                });
            }
        }
        workspace.lease = None;
        if let Some(note) = request.note.filter(|s| !s.trim().is_empty()) {
            workspace.message = Some(note);
        }
        workspace.updated_at = now_string();
        Ok(workspace.clone())
    }
}

pub async fn provider_statuses() -> Vec<BrowserProviderStatus> {
    let cdp_exe = resolve_chromium_executable(false, false);
    let system_cdp_exe = resolve_chromium_executable(true, false);
    let playwright_exe = find_executable("playwright").or_else(|| find_executable("npx"));
    let agent_browser_exe = find_executable("agent-browser");
    vec![
        match cdp_exe {
            Ok(exe) => BrowserProviderStatus {
                provider: BrowserWorkspaceProvider::Cdp,
                available: true,
                executable: Some(exe.path.display().to_string()),
                source: Some(exe.source),
                message:
                    "Local managed Chromium-family browser through the Chrome DevTools Protocol."
                        .to_string(),
            },
            Err(err) => BrowserProviderStatus {
                provider: BrowserWorkspaceProvider::Cdp,
                available: false,
                executable: None,
                source: None,
                message: err.to_string(),
            },
        },
        match system_cdp_exe {
            Ok(exe) => BrowserProviderStatus {
                provider: BrowserWorkspaceProvider::SystemCdp,
                available: true,
                executable: Some(exe.path.display().to_string()),
                source: Some(exe.source),
                message:
                    "Explicit opt-in CDP provider for the user's installed Chrome/Chromium browser."
                        .to_string(),
            },
            Err(err) => BrowserProviderStatus {
                provider: BrowserWorkspaceProvider::SystemCdp,
                available: false,
                executable: None,
                source: None,
                message: err.to_string(),
            },
        },
        BrowserProviderStatus {
            provider: BrowserWorkspaceProvider::Playwright,
            available: playwright_exe.is_some(),
            source: playwright_exe.as_ref().map(|_| "PATH".to_string()),
            executable: playwright_exe.map(|p| p.display().to_string()),
            message: "Provider contract reserved for the Playwright sidecar.".to_string(),
        },
        BrowserProviderStatus {
            provider: BrowserWorkspaceProvider::AgentBrowser,
            available: agent_browser_exe.is_some(),
            source: agent_browser_exe.as_ref().map(|_| "PATH".to_string()),
            executable: agent_browser_exe.map(|p| p.display().to_string()),
            message: "Provider contract reserved for Vercel Agent Browser integration.".to_string(),
        },
        BrowserProviderStatus {
            provider: BrowserWorkspaceProvider::Stream,
            available: true,
            executable: None,
            source: None,
            message:
                "Fallback to Intendant display streaming for remote or non-browser workspaces."
                    .to_string(),
        },
    ]
}

pub fn managed_chromium_status() -> ManagedBrowserStatus {
    match find_managed_chromium_executable() {
        Some(path) => ManagedBrowserStatus {
            installed: true,
            executable: Some(path.display().to_string()),
            source: Some("managed-cache".to_string()),
            install_root: managed_browser_install_root().display().to_string(),
            message: "managed Chromium-family browser is available".to_string(),
        },
        None => ManagedBrowserStatus {
            installed: false,
            executable: None,
            source: None,
            install_root: managed_browser_install_root().display().to_string(),
            message: format!(
                "no managed Chromium executable found; run `intendant setup browsers` or set {BROWSER_EXECUTABLE_ENV}"
            ),
        },
    }
}

pub async fn ensure_managed_chromium(
    options: ManagedBrowserInstallOptions,
) -> Result<ManagedBrowserInstallResult, String> {
    if !options.force {
        if let Some(path) = find_managed_chromium_executable() {
            return Ok(ManagedBrowserInstallResult {
                installed: false,
                channel: normalize_cft_channel(&options.channel)?.to_string(),
                version: "existing".to_string(),
                platform: cft_platform()?.to_string(),
                executable: path.display().to_string(),
                source: "managed-cache".to_string(),
                install_dir: path
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .display()
                    .to_string(),
                download_url: None,
                downloaded_bytes: None,
            });
        }
    }

    let channel = normalize_cft_channel(&options.channel)?;
    let platform = cft_platform()?;
    let manifest = fetch_cft_manifest().await?;
    let channel_info = manifest
        .channels
        .get(channel)
        .ok_or_else(|| format!("Chrome for Testing manifest has no {channel} channel"))?;
    let download = channel_info
        .downloads
        .chrome
        .iter()
        .find(|entry| entry.platform == platform)
        .ok_or_else(|| {
            format!(
                "Chrome for Testing channel {channel} has no chrome download for platform {platform}"
            )
        })?;

    let install_root = managed_browser_install_root();
    let install_dir = install_root
        .join("chrome-for-testing")
        .join(channel.to_ascii_lowercase())
        .join(platform)
        .join(&channel_info.version);
    if install_dir.exists() && !options.force {
        if let Some(path) =
            find_executable_under(&install_dir, managed_browser_executable_names(), 8)
        {
            return Ok(ManagedBrowserInstallResult {
                installed: false,
                channel: channel.to_string(),
                version: channel_info.version.clone(),
                platform: platform.to_string(),
                executable: path.display().to_string(),
                source: "managed-cache".to_string(),
                install_dir: install_dir.display().to_string(),
                download_url: None,
                downloaded_bytes: None,
            });
        }
    }

    let downloaded_bytes =
        download_and_extract_cft(&download.url, &install_root, &install_dir, options.force).await?;
    let executable = find_executable_under(&install_dir, managed_browser_executable_names(), 8)
        .ok_or_else(|| {
            format!(
                "Chrome for Testing extracted to {}, but no browser executable was found",
                install_dir.display()
            )
        })?;

    Ok(ManagedBrowserInstallResult {
        installed: true,
        channel: channel.to_string(),
        version: channel_info.version.clone(),
        platform: platform.to_string(),
        executable: executable.display().to_string(),
        source: "chrome-for-testing".to_string(),
        install_dir: install_dir.display().to_string(),
        download_url: Some(download.url.clone()),
        downloaded_bytes: Some(downloaded_bytes),
    })
}

fn create_private_browser_profile(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn create_fresh_macos_profile(path: &Path) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("profile has no parent"))?;
    create_private_browser_profile(parent)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

async fn require_macos_monitor_live(
    bus: &EventBus,
    selector: &str,
    authority: &crate::macos_monitor::Authority,
) -> Result<(), BrowserWorkspaceError> {
    let snapshot = bus
        .macos_monitors
        .inspect(
            crate::macos_monitor::Inspection::Status {
                selector: selector.to_string(),
            },
            authority.clone(),
        )
        .await
        .map_err(BrowserWorkspaceError::Unsupported)?;
    let status = snapshot.status();
    if status["broker_state"] == "live"
        && status["lifecycle_ready"] == true
        && status["monitor"]["display_target"] == selector
    {
        if status["monitor"]["width"].as_u64().unwrap_or(0) < 800
            || status["monitor"]["height"].as_u64().unwrap_or(0) < 600
        {
            return Err(BrowserWorkspaceError::Unsupported(
                "macOS browser workspace requires a monitor of at least 800x600 (including the system-bar inset)".into(),
            ));
        }
        Ok(())
    } else {
        Err(BrowserWorkspaceError::Unsupported(
            "macos_virtual browser workspace target is not the exact live owned monitor generation"
                .into(),
        ))
    }
}

pub async fn create_workspace(
    request: CreateBrowserWorkspaceRequest,
    bus: &EventBus,
    authority: Option<crate::macos_monitor::Authority>,
) -> Result<BrowserWorkspace, BrowserWorkspaceError> {
    if !request
        .display_target
        .as_deref()
        .is_some_and(crate::macos_monitor::exact_selector)
    {
        return create_workspace_inner(request, bus, authority).await;
    }
    if !authority.as_ref().is_some_and(|a| a.owner_surface) {
        return Err(BrowserWorkspaceError::Unsupported(
            "macos_virtual browser workspaces require an owner-surface caller".into(),
        ));
    }
    let bus = bus.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    // Request cancellation must not abandon an NSWorkspace launch or release
    // the display-destruction lane before exact-child cleanup is requested.
    tokio::spawn(async move {
        let _lane = bus.macos_monitors.workspace_lane.clone().lock_owned().await;
        if send.is_closed() {
            return;
        }
        let result = create_workspace_inner(request, &bus, authority.clone()).await;
        let watched = result.as_ref().ok().map(|workspace| {
            (
                workspace.id.clone(),
                workspace.display_target.clone().expect("native target"),
            )
        });
        match send.send(result) {
            Err(Ok(workspace)) => {
                if let Ok(closed) = close_workspace_inner(
                    &workspace.id,
                    Some("creation response was cancelled".into()),
                    &bus,
                    authority,
                )
                .await
                {
                    publish_workspace_event(&bus, "closed", &closed);
                }
            }
            Ok(()) => {
                if let (Some((id, selector)), Some(authority)) = (watched, authority) {
                    watch_macos_workspace(id, selector, bus.clone(), authority);
                }
            }
            Err(Err(_)) => {}
        }
    });
    receive.await.map_err(|_| {
        BrowserWorkspaceError::Launch(
            "macOS browser creation worker ended without a result; inspect workspaces before retry"
                .into(),
        )
    })?
}

/// Monitor-loss cleanup is not continuous desktop isolation. Every bounded
/// observation uses the original exact generation, never creates/rebinds a
/// monitor, and closes only the workspace's retained native application owner.
fn watch_macos_workspace(
    id: String,
    selector: String,
    bus: EventBus,
    authority: crate::macos_monitor::Authority,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let _lane = bus.macos_monitors.workspace_lane.clone().lock_owned().await;
            let child_live = {
                let registry = global_registry();
                let mut registry = registry.write().await;
                let Some(workspace) = registry.workspaces.get(&id) else {
                    return;
                };
                if workspace.status != BrowserWorkspaceStatus::Ready {
                    return;
                }
                registry
                    .children
                    .get_mut(&id)
                    .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
            };
            if child_live
                && require_macos_monitor_live(&bus, &selector, &authority)
                    .await
                    .is_ok()
            {
                continue;
            }
            match close_workspace_inner(
                &id,
                Some("exact monitor or browser supervisor became unavailable".into()),
                &bus,
                Some(authority.clone()),
            )
            .await
            {
                Ok(closed) => publish_workspace_event(&bus, "closed", &closed),
                Err(error) => bus.send(AppEvent::BrowserWorkspaceChanged {
                    kind: "error".into(),
                    workspace: None,
                    workspace_id: Some(id.clone()),
                    message: Some(format!("monitor-loss cleanup: {error}")),
                }),
            }
            return;
        }
    });
}

async fn create_workspace_inner(
    request: CreateBrowserWorkspaceRequest,
    bus: &EventBus,
    macos_authority: Option<crate::macos_monitor::Authority>,
) -> Result<BrowserWorkspace, BrowserWorkspaceError> {
    // Validate navigation before display leases, registry reservations or filesystem effects.
    let launch_url = launch_policy::navigation(request.url.as_deref())
        .map_err(|error| BrowserWorkspaceError::Launch(error.into()))?
        .map(str::to_owned);
    let viewport = viewport::parse(
        request.viewport.as_deref(),
        request.display_target.is_some(),
    )?;
    let requested_provider = BrowserWorkspaceProvider::parse(request.provider.as_deref());
    let placement = match request
        .peer_id
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(peer_id) => BrowserWorkspacePlacement::peer(peer_id.to_string()),
        None => BrowserWorkspacePlacement::local(),
    };
    if !placement.is_local() {
        return Err(BrowserWorkspaceError::Unsupported(
            "remote peer browser workspace placement is modeled but not wired to the federation transport yet"
                .to_string(),
        ));
    }

    let provider = match requested_provider {
        BrowserWorkspaceProvider::Auto => BrowserWorkspaceProvider::Cdp,
        BrowserWorkspaceProvider::Cdp => BrowserWorkspaceProvider::Cdp,
        BrowserWorkspaceProvider::SystemCdp => BrowserWorkspaceProvider::SystemCdp,
        BrowserWorkspaceProvider::Playwright => {
            return Err(BrowserWorkspaceError::Unsupported(
                "Playwright browser workspaces need the sidecar driver; use provider=cdp for the first executable backend"
                    .to_string(),
            ));
        }
        BrowserWorkspaceProvider::AgentBrowser => {
            return Err(BrowserWorkspaceError::Unsupported(
                "Agent Browser workspaces need the Agent Browser provider adapter; use provider=cdp for the first executable backend"
                    .to_string(),
            ));
        }
        BrowserWorkspaceProvider::Stream => {
            return Err(BrowserWorkspaceError::Unsupported(
                "stream workspaces are represented by the existing display/shared-view path; create a display stream instead"
                    .to_string(),
            ));
        }
    };
    let extension_spec = parse_extension_archive_spec(&request, extension_policy::current())?;
    if extension_spec.is_some() && provider != BrowserWorkspaceProvider::Cdp {
        return Err(BrowserWorkspaceError::Unsupported(
            "browser extension archives are accepted only by provider=cdp; system_cdp and sidecar providers are refused"
                .to_string(),
        ));
    }

    let id = format!("bw-{}", uuid::Uuid::new_v4().simple());
    let created_at = now_string();
    let display_binding = request
        .display_target
        .as_deref()
        .map(parse_browser_display_binding)
        .transpose()?;
    if let Some(selector) = display_binding
        .as_ref()
        .and_then(BrowserDisplayBinding::macos_selector)
    {
        if !cfg!(target_os = "macos") {
            return Err(BrowserWorkspaceError::Unsupported(
                "macos_virtual browser workspaces require macOS".into(),
            ));
        }
        if provider != BrowserWorkspaceProvider::Cdp {
            return Err(BrowserWorkspaceError::Unsupported(
                "macos_virtual browser workspaces require the managed cdp provider".into(),
            ));
        }
        if extension_spec.is_some() {
            return Err(BrowserWorkspaceError::Unsupported(
                "macos_virtual browser workspaces do not admit extension archives in this slice"
                    .into(),
            ));
        }
        let authority = macos_authority.as_ref().ok_or_else(|| {
            BrowserWorkspaceError::Unsupported(
                "macos_virtual browser workspaces require an owner-surface caller".into(),
            )
        })?;
        if !authority.creates_workspace_on(selector) {
            return Err(BrowserWorkspaceError::Unsupported(
                "macos_virtual browser workspaces require an owner-surface caller or exact task allocation".into(),
            ));
        }
        if request.profile_dir.is_some() {
            return Err(BrowserWorkspaceError::Unsupported(
                "macos_virtual workspaces require a fresh daemon-managed profile; profile_dir is not accepted".into()));
        }
        let navigation = launch_url.as_deref().unwrap_or("about:blank");
        if navigation != "about:blank"
            && !url::Url::parse(navigation).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
            })
        {
            return Err(BrowserWorkspaceError::Unsupported(
                "macos_virtual workspace URL must be http, https or about:blank; external handlers are refused".into()));
        }
        require_macos_monitor_live(bus, selector, authority).await?;
    }
    let bound_display_id = display_binding
        .as_ref()
        .and_then(BrowserDisplayBinding::linux_display_id);
    let profile_template = profile_template::parse(
        &request,
        extension_spec.is_some()
            && provider == BrowserWorkspaceProvider::Cdp
            && bound_display_id.is_some(),
    )?;
    let bound_display_target = display_binding
        .as_ref()
        .map(|binding| binding.canonical().to_string());
    let _display_access = match bound_display_id {
        Some(display_id) => {
            Some(crate::computer_use::acquire_virtual_display_shared(display_id).await)
        }
        None => None,
    };
    let profile_dir = request
        .profile_dir
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_profile_dir(&id));
    if extension_spec.is_some()
        && (request
            .profile_dir
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
            || !profile_dir.is_absolute())
    {
        return Err(BrowserWorkspaceError::Unsupported(
            "browser extension launch requires an explicit absolute fresh profile_dir".to_string(),
        ));
    }
    let extension_root = extension_spec
        .as_ref()
        .map(|_| browser_extension_workspace_root(&id));
    let mut workspace = BrowserWorkspace {
        label: request
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Browser workspace")
            .to_string(),
        url: launch_url,
        provider,
        requested_provider,
        placement,
        status: BrowserWorkspaceStatus::Starting,
        preview_mode: BrowserWorkspacePreviewMode::Semantic,
        owner_session_id: request
            .owner_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        display_target: display_binding
            .as_ref()
            .map(|binding| binding.canonical().to_string()),
        owner_only_native: Some(
            display_binding
                .as_ref()
                .and_then(BrowserDisplayBinding::macos_selector)
                .is_some(),
        ),
        profile_dir: Some(profile_dir.display().to_string()),
        extension: None,
        profile_template: None,
        browser_executable: None,
        browser_executable_source: None,
        launch_arguments: None,
        process_id: None,
        debugging_port: None,
        cdp_http_url: None,
        cdp_ws_url: None,
        active_target_id: None,
        macos_window_binding: None,
        lease: None,
        message: Some("starting local CDP browser".to_string()),
        created_at: created_at.clone(),
        updated_at: created_at,
        id,
    };

    if let Some(task) = macos_authority
        .as_ref()
        .and_then(|a| a.task_as::<task_access::Permit>())
    {
        task.record_workspace(&workspace)
            .map_err(BrowserWorkspaceError::Unsupported)?;
    }
    // Publish the Starting reservation before filesystem work or browser
    // launch. Display teardown can now retire this exact binding instead of
    // racing past a workspace that exists only on this task's stack.
    {
        let registry = global_registry();
        let mut registry = registry.write().await;
        if let Some(display_id) = bound_display_id {
            if !crate::virtual_display::process_owns_browser_bindable_display(display_id) {
                return Err(BrowserWorkspaceError::Unsupported(format!(
                    "browser workspace display {} is not a live daemon-created virtual display",
                    bound_display_target.as_deref().unwrap_or("unknown")
                )));
            }
        }
        registry.insert(workspace.clone(), None);
    }
    // Async cancellation can happen at every await below. The guard removes
    // the unpublished Starting row (and any child committed just before the
    // cancellation) so request abortion cannot leave a ghost workspace.
    let mut reservation = StartingReservationGuard::new(workspace.id.clone(), bus.clone());
    let mut extension_filesystem = match extension_root.as_ref() {
        Some(extension_root) => {
            match create_extension_workspace_filesystem(&profile_dir, extension_root) {
                Ok(guard) => Some(guard),
                Err(error) => {
                    reservation.cleanup(&error.to_string()).await;
                    return Err(error);
                }
            }
        }
        None => {
            let profile_result = if display_binding
                .as_ref()
                .and_then(BrowserDisplayBinding::macos_selector)
                .is_some()
            {
                create_fresh_macos_profile(&profile_dir)
            } else {
                create_private_browser_profile(&profile_dir)
            };
            if let Err(error) = profile_result {
                let message = format!(
                    "failed to create browser workspace profile {}: {error}",
                    profile_dir.display()
                );
                reservation.cleanup(&message).await;
                return Err(BrowserWorkspaceError::Io(message));
            }
            if let Some(task) = macos_authority
                .as_ref()
                .and_then(|a| a.task_as::<task_access::Permit>())
            {
                task.record_profile(&profile_dir)
                    .map_err(BrowserWorkspaceError::Unsupported)?;
            }
            None
        }
    };

    if let Some(template) = profile_template.as_ref() {
        match template.materialize(&profile_dir) {
            Ok(receipt) => workspace.profile_template = Some(Box::new(receipt)),
            Err(error) => {
                reservation.cleanup(&error.to_string()).await;
                return Err(error);
            }
        }
    }
    if let Some(spec) = extension_spec.as_ref() {
        let extension_root = extension_root.as_ref().expect("presence checked");
        match prepare_browser_extension(spec, extension_root) {
            Ok(extension) => workspace.extension = Some(extension),
            Err(error) => {
                let message = error.to_string();
                reservation.cleanup(&message).await;
                return Err(error);
            }
        }
    }

    let (child, mut cdp) = match launch_cdp_browser(
        &workspace,
        &profile_dir,
        viewport,
        bus,
        macos_authority.as_ref(),
    )
    .await
    {
        Ok(launched) => launched,
        Err(error) => {
            match &error {
                #[cfg(target_os = "macos")]
                BrowserWorkspaceError::CleanupPending { .. } => reservation.disarm(),
                _ => reservation.cleanup(&error.to_string()).await,
            }
            return Err(error);
        }
    };
    if let (Some(extension), Some(runtime_id)) = (
        workspace.extension.as_mut(),
        cdp.extension_runtime_id.clone(),
    ) {
        extension.runtime_id = Some(runtime_id);
    }
    workspace.browser_executable = Some(cdp.executable.path.display().to_string());
    workspace.browser_executable_source = Some(cdp.executable.source.clone());
    workspace.launch_arguments = Some(cdp.launch_arguments.clone());
    workspace.process_id = cdp.process_id;
    workspace.debugging_port = Some(cdp.port);
    workspace.cdp_http_url = Some(format!("http://127.0.0.1:{}", cdp.port));
    workspace.cdp_ws_url = cdp.web_socket_debugger_url.clone();
    workspace.active_target_id = cdp.target_id.clone();
    workspace.macos_window_binding = cdp
        .macos_binding_guard
        .as_ref()
        .and_then(|guard| guard.binding.clone());
    workspace.status = BrowserWorkspaceStatus::Ready;
    workspace.message = Some("ready".to_string());
    workspace.updated_at = now_string();

    let mut child = Some(child);
    let commit = {
        let registry = global_registry();
        let mut registry = registry.write().await;
        let display_is_live = bound_display_id.is_none_or(|display_id| {
            crate::virtual_display::process_owns_browser_bindable_display(display_id)
        });
        let current = registry.workspaces.get_mut(&workspace.id);
        match current {
            None => Err("browser workspace was closed during launch".to_string()),
            Some(current) if current.status != BrowserWorkspaceStatus::Starting => Err(current
                .message
                .clone()
                .unwrap_or_else(|| "browser workspace was retired during launch".to_string())),
            Some(current) if !display_is_live => {
                let message = "bound virtual display was retired during browser launch".to_string();
                current.status = BrowserWorkspaceStatus::Error;
                current.lease = None;
                current.message = Some(message.clone());
                current.updated_at = now_string();
                Err(message)
            }
            Some(current) => {
                if let Some(launched_child) = child.take() {
                    *current = workspace.clone();
                    let committed = current.clone();
                    registry
                        .children
                        .insert(workspace.id.clone(), launched_child);
                    // Publish while the registry write guard still serializes
                    // this Ready transition with display retirement. If the
                    // display is reaped next, its Error event must follow this
                    // creation event; it can never be overtaken by a stale
                    // Ready clone returned to the caller.
                    bus.send(AppEvent::BrowserWorkspaceChanged {
                        kind: "created".to_string(),
                        workspace_id: Some(committed.id.clone()),
                        workspace: Some(committed.clone()),
                        message: None,
                    });
                    Ok(committed)
                } else {
                    Err("browser workspace launch child was unavailable".to_string())
                }
            }
        }
    };
    match commit {
        Ok(committed) => {
            if let Some(guard) = cdp.macos_binding_guard.as_mut() {
                guard.disarm();
            }
            if let Some(filesystem) = extension_filesystem.as_mut() {
                filesystem.disarm();
            }
            reservation.disarm();
            Ok(committed)
        }
        Err(message) => {
            if is_macos_workspace(&workspace) {
                workspace.status = BrowserWorkspaceStatus::Error;
                workspace.message = Some(message.clone());
                if let Some(guard) = cdp.macos_binding_guard.as_mut() {
                    guard.disarm();
                }
                let id = workspace.id.clone();
                global_registry().write().await.insert(workspace, child);
                reservation.disarm();
                close_workspace_inner(&id, Some(message.clone()), bus, macos_authority).await?;
            } else {
                terminate_workspace_process(cdp.process_id, child);
                reservation.cleanup(&message).await;
            }
            Err(BrowserWorkspaceError::Launch(message))
        }
    }
}

pub async fn list_workspaces(bus: &EventBus) -> Vec<BrowserWorkspace> {
    let (workspaces, retired) = {
        let registry = global_registry();
        let mut registry = registry.write().await;
        let retired = registry.reconcile_display_bindings();
        publish_retirements_locked(bus, &retired);
        (registry.list(), retired)
    };
    terminate_retired_processes(retired);
    workspaces
}

/// Prove that the exact local workspace record still names a live child and
/// an extant page target. Stored `Ready` metadata alone is not liveness: a
/// browser may exit or its selected tab may close between bounded proof
/// actions. The registry/child check brackets the CDP probe so a concurrent
/// close or replacement cannot be mistaken for the requested workspace.
pub(crate) async fn verify_live_workspace(workspace: &BrowserWorkspace) -> Result<(), String> {
    verify_registered_child(workspace).await?;

    let pid = workspace
        .process_id
        .ok_or_else(|| "browser workspace has no process id".to_string())?;
    let port = workspace
        .debugging_port
        .ok_or_else(|| "browser workspace has no debugging port".to_string())?;
    let target_id = workspace
        .active_target_id
        .as_deref()
        .ok_or_else(|| "browser workspace has no active target id".to_string())?;
    let profile_dir = workspace
        .profile_dir
        .as_deref()
        .ok_or_else(|| "browser workspace has no profile directory".to_string())?;
    let expected_http = format!("http://127.0.0.1:{port}");
    if workspace.cdp_http_url.as_deref() != Some(expected_http.as_str()) {
        return Err("browser workspace CDP URL is not its exact loopback port".to_string());
    }
    if !crate::platform::process_alive(pid) {
        return Err("browser workspace process is no longer live".to_string());
    }

    let endpoint = read_devtools_active_port(Path::new(profile_dir))
        .map_err(|error| {
            format!("browser workspace profile-bound CDP endpoint could not be read: {error}")
        })?
        .ok_or_else(|| {
            "browser workspace profile-bound CDP endpoint is no longer present".to_string()
        })?;
    if endpoint.port != port {
        return Err("browser workspace profile-bound CDP port changed after launch".to_string());
    }

    let client = local_cdp_client()
        .map_err(|error| format!("browser workspace CDP client failed: {error}"))?;
    let version_url = format!("{expected_http}/json/version");
    let version = fetch_bounded_cdp_json(
        &client,
        &version_url,
        "browser workspace CDP version endpoint",
    )
    .await
    .map_err(|error| format!("browser workspace CDP liveness probe failed: {error}"))?;
    validate_browser_websocket_identity(&version, &endpoint)
        .map_err(|error| format!("browser workspace CDP identity check failed: {error}"))?;

    let list_url = format!("{expected_http}/json/list");
    let targets = fetch_bounded_cdp_json(&client, &list_url, "browser workspace CDP target list")
        .await
        .map_err(|error| format!("browser workspace CDP liveness probe failed: {error}"))?;
    let target = exact_page_target(&targets, target_id)
        .ok_or_else(|| "browser workspace active page target is no longer live".to_string())?;
    let target_ws = target
        .get("webSocketDebuggerUrl")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "browser workspace active page target has no debugger URL".to_string())?;
    let expected_target_path = format!("/devtools/page/{target_id}");
    if !exact_loopback_websocket_url(target_ws, port, &expected_target_path) {
        return Err(
            "browser workspace active page debugger URL is not its exact loopback target"
                .to_string(),
        );
    }
    if workspace.cdp_ws_url.as_deref() != Some(target_ws) {
        return Err("browser workspace active page debugger URL changed".to_string());
    }
    if let Some(extension) = workspace.extension.as_ref() {
        let expected_runtime_id = extension
            .runtime_id
            .as_deref()
            .ok_or_else(|| "browser workspace extension has no runtime id".to_string())?;
        if active_extension_runtime_id(&targets, &extension.service_worker).as_deref()
            != Some(expected_runtime_id)
        {
            return Err(
                "browser workspace approved extension service worker is no longer live".to_string(),
            );
        }
    }

    let endpoint_after = read_devtools_active_port(Path::new(profile_dir))
        .map_err(|error| {
            format!("browser workspace profile-bound CDP endpoint changed during probe: {error}")
        })?
        .ok_or_else(|| {
            "browser workspace profile-bound CDP endpoint disappeared during probe".to_string()
        })?;
    if endpoint_after != endpoint {
        return Err(
            "browser workspace profile-bound CDP endpoint changed during probe".to_string(),
        );
    }
    verify_registered_child(workspace).await?;
    if !crate::platform::process_alive(pid) {
        return Err("browser workspace process exited during its CDP liveness probe".to_string());
    }
    Ok(())
}

async fn verify_registered_child(workspace: &BrowserWorkspace) -> Result<(), String> {
    let registry = global_registry();
    let mut registry = registry.write().await;
    let current = registry
        .workspaces
        .get(&workspace.id)
        .ok_or_else(|| "browser workspace disappeared from the live registry".to_string())?;
    if current != workspace {
        return Err("browser workspace binding changed during the bounded proof task".to_string());
    }
    let child = registry
        .children
        .get_mut(&workspace.id)
        .ok_or_else(|| "browser workspace has no daemon-owned child process".to_string())?;
    match child.try_wait() {
        Ok(None) => Ok(()),
        Ok(Some(status)) => Err(format!("browser workspace child exited with {status}")),
        Err(error) => Err(format!("cannot inspect browser workspace child: {error}")),
    }
}

fn exact_page_target<'a>(
    targets: &'a serde_json::Value,
    target_id: &str,
) -> Option<&'a serde_json::Value> {
    targets.as_array()?.iter().find(|target| {
        target.get("type").and_then(serde_json::Value::as_str) == Some("page")
            && target.get("id").and_then(serde_json::Value::as_str) == Some(target_id)
    })
}

pub async fn close_display_binding(
    display_id: u32,
    reason: &str,
    bus: &EventBus,
) -> Vec<BrowserWorkspace> {
    let retired = {
        let registry = global_registry();
        let mut registry = registry.write().await;
        // Creation reserves its Starting row under this same registry lock
        // after checking the bindable set. Removing the display here before
        // the scan therefore closes the post-scan insertion race.
        crate::virtual_display::unregister_browser_bindable_display(display_id);
        let retired = registry.retire_workspaces_for_display(display_id, reason);
        // Publish each retirement before releasing the registry lock. A
        // concurrent explicit close must therefore publish its newer Closed
        // state after this event, never before a stale Error clone.
        for retired in &retired {
            publish_workspace_event(bus, "display_retired", &retired.workspace);
        }
        retired
    };
    retired
        .into_iter()
        .map(|retired| {
            terminate_workspace_process(retired.process_id, retired.child);
            cleanup_extension_workspace(&retired.workspace);
            retired.workspace
        })
        .collect()
}

async fn remove_failed_reservation(id: &str, message: &str, bus: &EventBus) {
    let removed = {
        let registry = global_registry();
        let mut registry = registry.write().await;
        let removed = registry.remove(id);
        if let Some((workspace, _)) = removed.as_ref() {
            // A display teardown may already have published this reservation
            // as Error. Serialize a terminal event with removal so the
            // dashboard cannot retain that transient row as a ghost.
            let mut closed = workspace.clone();
            closed.status = BrowserWorkspaceStatus::Closed;
            closed.lease = None;
            closed.message = Some(message.to_string());
            closed.updated_at = now_string();
            bus.send(AppEvent::BrowserWorkspaceChanged {
                kind: "closed".to_string(),
                workspace_id: Some(closed.id.clone()),
                message: closed.message.clone(),
                workspace: Some(closed),
            });
        }
        removed
    };
    if let Some((workspace, child)) = removed {
        terminate_workspace_process(workspace.process_id, child);
        cleanup_extension_workspace(&workspace);
    }
}

#[cfg(target_os = "macos")]
async fn unbind_macos_workspace(
    workspace: &BrowserWorkspace,
    bus: &EventBus,
    authority: &crate::macos_monitor::Authority,
) -> Result<(), BrowserWorkspaceError> {
    let Some(binding) = workspace.macos_window_binding.as_ref() else {
        return Ok(());
    };
    if !authority.cleans_workspace(&workspace.id, workspace.display_target.as_deref()) {
        return Err(BrowserWorkspaceError::Unsupported(
            "macOS-bound browser workspace cleanup requires an owner or exact task allocation"
                .into(),
        ));
    }
    let receipt = match bus
        .macos_monitors
        .cleanup_unbind(binding.clone(), authority.clone())
        .await
    {
        Ok(crate::macos_monitor::CleanupUnbindReceipt::Receipt(receipt)) => *receipt,
        Ok(crate::macos_monitor::CleanupUnbindReceipt::ExactTokenAbsent) => return Ok(()),
        Err(error) => return Err(BrowserWorkspaceError::Launch(error)),
    };
    consume_macos_unbind_receipt(receipt)
}

#[cfg(any(target_os = "macos", test))]
fn consume_macos_unbind_receipt(
    receipt: crate::macos_monitor::Receipt,
) -> Result<(), BrowserWorkspaceError> {
    let unbound = matches!(
        &receipt.value,
        crate::macos_monitor::Value::Window(crate::macos_monitor::WindowValue::Unbound)
    );
    let committed = receipt.commit();
    validate_macos_unbind_receipt(unbound, committed)
}

#[cfg(any(target_os = "macos", test))]
fn validate_macos_unbind_receipt(
    unbound: bool,
    committed: bool,
) -> Result<(), BrowserWorkspaceError> {
    if !committed {
        return Err(BrowserWorkspaceError::Launch(
            "macOS browser unbind receipt expired; cleanup may already have applied".into(),
        ));
    }
    unbound.then_some(()).ok_or_else(|| {
        BrowserWorkspaceError::Launch("unexpected macOS browser unbind result".into())
    })
}

pub(crate) fn is_macos_workspace(workspace: &BrowserWorkspace) -> bool {
    workspace_metadata_requires_owner(
        workspace.owner_only_native,
        workspace.display_target.as_deref(),
        workspace.macos_window_binding.is_some(),
    )
}

pub(crate) fn workspace_metadata_requires_owner(
    durable_native: Option<bool>,
    display_target: Option<&str>,
    has_macos_binding: bool,
) -> bool {
    if durable_native == Some(true) || has_macos_binding {
        return true;
    }
    match display_target {
        Some(target) if crate::macos_monitor::reserved(target) => true,
        Some(target) if canonical_x11_workspace_target(target) => false,
        Some(_) => true,
        None => durable_native != Some(false),
    }
}

// Event provenance is a wire-format fact, not a probe of this host's ability
// to create X11 displays. Runtime creation keeps its platform/range checks.
fn canonical_x11_workspace_target(target: &str) -> bool {
    target
        .strip_prefix("display_")
        .and_then(|digits| digits.parse::<u32>().ok())
        .is_some_and(|id| id != 0 && target == format!("display_{id}"))
}

/// Supplemental gate resolution only: caller trust is checked independently.
pub(crate) async fn macos_workspace_request(tool: &str, args: &serde_json::Value) -> bool {
    match tool {
        "execute_browser_workspace_keyboard" => true,
        "create_browser_workspace" => args
            .get("display_target")
            .and_then(serde_json::Value::as_str)
            .is_some_and(crate::macos_monitor::reserved),
        "close_browser_workspace" | "acquire_browser_workspace" | "release_browser_workspace" => {
            let Some(id) = args.get("workspace_id").and_then(serde_json::Value::as_str) else {
                return false;
            };
            global_registry()
                .read()
                .await
                .workspaces
                .get(id)
                .is_some_and(is_macos_workspace)
        }
        _ => false,
    }
}

pub async fn close_workspace(
    id: &str,
    reason: Option<String>,
    bus: &EventBus,
    authority: Option<crate::macos_monitor::Authority>,
) -> Result<BrowserWorkspace, BrowserWorkspaceError> {
    let native = global_registry()
        .read()
        .await
        .workspaces
        .get(id)
        .is_some_and(is_macos_workspace);
    if !native {
        return close_workspace_inner(id, reason, bus, authority).await;
    }
    if !authority.as_ref().is_some_and(|a| a.owner_surface) {
        return Err(BrowserWorkspaceError::Unsupported(
            "closing a macOS-bound browser workspace requires an owner surface".into(),
        ));
    }
    bus.task_browsers.invalidate_workspace(id).await;
    let bus = bus.clone();
    let id = id.to_owned();
    let (send, receive) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _lane = bus.macos_monitors.workspace_lane.clone().lock_owned().await;
        if send.is_closed() {
            return;
        }
        let result = close_workspace_inner(&id, reason, &bus, authority).await;
        let _ = send.send(result);
    });
    receive.await.map_err(|_| {
        BrowserWorkspaceError::Launch(
            "macOS browser cleanup worker ended without a result; inspect before retry".into(),
        )
    })?
}

async fn close_workspace_inner(
    id: &str,
    reason: Option<String>,
    bus: &EventBus,
    macos_authority: Option<crate::macos_monitor::Authority>,
) -> Result<BrowserWorkspace, BrowserWorkspaceError> {
    let macos_authority = macos_authority.map(|a| a.cleanup_scope());
    #[cfg(not(target_os = "macos"))]
    let _ = bus;
    let _display_access = acquire_workspace_display_access(id).await?;
    let (mut workspace, mut child) = {
        let registry = global_registry();
        let mut registry = registry.write().await;
        let needs_macos = registry.workspaces.get(id).is_some_and(is_macos_workspace);
        if needs_macos
            && !macos_authority.as_ref().is_some_and(|authority| {
                registry
                    .workspaces
                    .get(id)
                    .is_some_and(|w| authority.cleans_workspace(id, w.display_target.as_deref()))
            })
        {
            return Err(BrowserWorkspaceError::Unsupported(
                "closing a macOS-bound browser workspace requires an owner surface".into(),
            ));
        }
        registry
            .remove(id)
            .ok_or_else(|| BrowserWorkspaceError::NotFound(id.to_string()))?
    };

    workspace.status = BrowserWorkspaceStatus::Closed;
    workspace.lease = None;
    workspace.message = reason.or_else(|| Some("closed".to_string()));
    workspace.updated_at = now_string();
    if is_macos_workspace(&workspace) {
        #[cfg(target_os = "macos")]
        {
            let mut driver = PlatformNativeCleanup {
                bus,
                authority: macos_authority.as_ref(),
            };
            finish_native_cleanup(&mut workspace, &mut child, bus, &mut driver).await?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = &mut child;
            let message = "native browser cleanup is unavailable on this platform";
            retain_native_cleanup(&mut workspace, child, bus, message).await;
            return Err(BrowserWorkspaceError::Unsupported(message.into()));
        }
    } else {
        terminate_workspace_process(workspace.process_id, child);
        cleanup_extension_workspace(&workspace);
    }
    Ok(workspace)
}

#[cfg(any(target_os = "macos", test))]
fn clear_stopped_workspace_handles(workspace: &mut BrowserWorkspace) {
    workspace.process_id = None;
    workspace.debugging_port = None;
    workspace.cdp_http_url = None;
    workspace.cdp_ws_url = None;
    workspace.active_target_id = None;
}

#[cfg(any(target_os = "macos", test))]
fn workspace_has_process_handles(workspace: &BrowserWorkspace) -> bool {
    workspace.process_id.is_some()
        || workspace.debugging_port.is_some()
        || workspace.cdp_http_url.is_some()
        || workspace.cdp_ws_url.is_some()
        || workspace.active_target_id.is_some()
}

async fn retain_native_cleanup(
    workspace: &mut BrowserWorkspace,
    child: Option<Child>,
    bus: &EventBus,
    message: &str,
) {
    mark_macos_cleanup_pending(workspace, message);
    global_registry()
        .write()
        .await
        .insert(workspace.clone(), child);
    publish_workspace_event(bus, "cleanup_pending", workspace);
}

#[cfg(any(target_os = "macos", test))]
#[async_trait::async_trait]
trait NativeCleanupDriver: Send {
    async fn verify_stop(
        &mut self,
        child: &mut Option<Child>,
        workspace: &BrowserWorkspace,
    ) -> Result<(), BrowserWorkspaceError>;
    async fn unbind(&mut self, workspace: &BrowserWorkspace) -> Result<(), BrowserWorkspaceError>;
    fn remove_profile(&mut self, profile: &Path) -> std::io::Result<()>;
}

#[cfg(any(target_os = "macos", test))]
async fn finish_native_cleanup(
    workspace: &mut BrowserWorkspace,
    child: &mut Option<Child>,
    bus: &EventBus,
    driver: &mut dyn NativeCleanupDriver,
) -> Result<(), BrowserWorkspaceError> {
    if let Err(error) = driver.verify_stop(child, workspace).await {
        let retained_child = child.take();
        retain_native_cleanup(workspace, retained_child, bus, &error.to_string()).await;
        return Err(error);
    }
    *child = None;
    clear_stopped_workspace_handles(workspace);

    if workspace.macos_window_binding.is_some() {
        if let Err(error) = driver.unbind(workspace).await {
            let message = format!("browser stopped; window unbind unconfirmed: {error}");
            retain_native_cleanup(workspace, None, bus, &message).await;
            return Err(BrowserWorkspaceError::CleanupPending {
                workspace_id: workspace.id.clone(),
                message,
            });
        }
    }
    workspace.macos_window_binding = None;
    workspace.owner_only_native = Some(true);

    if let Some(profile) = workspace.profile_dir.as_deref() {
        if let Err(error) = driver.remove_profile(Path::new(profile)) {
            let message = format!("browser stopped; profile cleanup failed: {error}");
            retain_native_cleanup(workspace, None, bus, &message).await;
            return Err(BrowserWorkspaceError::CleanupPending {
                workspace_id: workspace.id.clone(),
                message,
            });
        }
    }
    workspace.profile_dir = None;
    Ok(())
}

#[cfg(target_os = "macos")]
struct PlatformNativeCleanup<'a> {
    bus: &'a EventBus,
    authority: Option<&'a crate::macos_monitor::Authority>,
}

#[cfg(target_os = "macos")]
#[async_trait::async_trait]
impl NativeCleanupDriver for PlatformNativeCleanup<'_> {
    async fn verify_stop(
        &mut self,
        child: &mut Option<Child>,
        workspace: &BrowserWorkspace,
    ) -> Result<(), BrowserWorkspaceError> {
        if let Some(owned) = child.as_mut() {
            macos::stop(owned).await
        } else if workspace_has_process_handles(workspace) {
            Err(BrowserWorkspaceError::Launch(
                "supervisor handle missing; exact browser termination is unconfirmed".into(),
            ))
        } else {
            Ok(())
        }
    }

    async fn unbind(&mut self, workspace: &BrowserWorkspace) -> Result<(), BrowserWorkspaceError> {
        match self.authority {
            Some(authority) => unbind_macos_workspace(workspace, self.bus, authority).await,
            None if workspace.macos_window_binding.is_none() => Ok(()),
            None => Err(BrowserWorkspaceError::Unsupported(
                "macOS-bound browser workspace cleanup requires owner authority".into(),
            )),
        }
    }

    fn remove_profile(&mut self, profile: &Path) -> std::io::Result<()> {
        remove_macos_profile_with(profile, |path| fs::remove_dir_all(path))
    }
}

fn mark_macos_cleanup_pending(workspace: &mut BrowserWorkspace, message: &str) {
    workspace.status = BrowserWorkspaceStatus::Error;
    workspace.lease = None;
    workspace.message = Some(format!("cleanup pending: {message}"));
    workspace.updated_at = now_string();
}

#[cfg(any(target_os = "macos", test))]
fn remove_macos_profile_with(
    profile: &Path,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match remove(profile) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Caller holds the broker workspace lane through validation, cleanup and
/// monitor destruction. A scan before/after destruction is not a transaction.
pub async fn close_macos_workspaces_for_display(
    selector: &str,
    reason: &str,
    bus: &EventBus,
    authority: &crate::macos_monitor::Authority,
) -> Result<Vec<String>, BrowserWorkspaceError> {
    if !crate::macos_monitor::exact_selector(selector) {
        return Err(BrowserWorkspaceError::Unsupported(
            "exact macOS monitor required".into(),
        ));
    }
    authority
        .check()
        .await
        .map_err(BrowserWorkspaceError::Unsupported)?;
    let ids = global_registry()
        .read()
        .await
        .workspaces
        .values()
        .filter(|w| w.display_target.as_deref() == Some(selector))
        .map(|w| w.id.clone())
        .collect::<Vec<_>>();
    if !ids.is_empty() && !authority.owner_surface {
        return Err(BrowserWorkspaceError::Unsupported(
            "monitor has an owner-bound browser workspace; owner cleanup required".into(),
        ));
    }
    let mut closed = Vec::new();
    for id in ids {
        bus.task_browsers.invalidate_workspace(&id).await;
        let workspace =
            close_workspace_inner(&id, Some(reason.into()), bus, Some(authority.clone())).await?;
        publish_workspace_event(bus, "display_retired", &workspace);
        closed.push(id);
    }
    Ok(closed)
}

pub async fn acquire_workspace(
    request: AcquireBrowserWorkspaceRequest,
    bus: &EventBus,
) -> Result<BrowserWorkspace, BrowserWorkspaceError> {
    let _display_access = acquire_workspace_display_access(&request.workspace_id).await?;
    let (result, retired) = {
        let registry = global_registry();
        let mut registry = registry.write().await;
        let retired = registry.reconcile_display_bindings();
        publish_retirements_locked(bus, &retired);
        let result = registry.acquire(request);
        if let Ok(workspace) = result.as_ref() {
            publish_workspace_event(bus, "lease_acquired", workspace);
        }
        (result, retired)
    };
    terminate_retired_processes(retired);
    result
}

pub async fn release_workspace(
    request: ReleaseBrowserWorkspaceRequest,
    bus: &EventBus,
) -> Result<BrowserWorkspace, BrowserWorkspaceError> {
    let _display_access = acquire_workspace_display_access(&request.workspace_id).await?;
    let (result, retired) = {
        let registry = global_registry();
        let mut registry = registry.write().await;
        let retired = registry.reconcile_display_bindings();
        publish_retirements_locked(bus, &retired);
        let result = registry.release(request);
        if let Ok(workspace) = result.as_ref() {
            publish_workspace_event(bus, "lease_released", workspace);
        }
        (result, retired)
    };
    terminate_retired_processes(retired);
    result
}

async fn acquire_workspace_display_access(
    workspace_id: &str,
) -> Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>, BrowserWorkspaceError> {
    let display_target = global_registry()
        .read()
        .await
        .workspaces
        .get(workspace_id)
        .and_then(|workspace| workspace.display_target.clone());
    let Some(display_target) = display_target else {
        return Ok(None);
    };
    let binding = parse_browser_display_binding(&display_target)?;
    let Some(display_id) = binding.linux_display_id() else {
        return Ok(None);
    };
    Ok(Some(
        crate::computer_use::acquire_virtual_display_shared(display_id).await,
    ))
}

fn publish_retirements_locked(bus: &EventBus, retired: &[RetiredBrowserWorkspace]) {
    for retired in retired {
        publish_workspace_event(bus, "display_retired", &retired.workspace);
    }
}

fn terminate_retired_processes(retired: Vec<RetiredBrowserWorkspace>) {
    for retired in retired {
        terminate_workspace_process(retired.process_id, retired.child);
        cleanup_extension_workspace(&retired.workspace);
    }
}

fn publish_workspace_event(bus: &EventBus, kind: &str, workspace: &BrowserWorkspace) {
    bus.send(AppEvent::BrowserWorkspaceChanged {
        kind: kind.to_string(),
        workspace_id: Some(workspace.id.clone()),
        message: workspace.message.clone(),
        workspace: Some(workspace.clone()),
    });
}

fn terminate_workspace_process(process_id: Option<u32>, mut child: Option<Child>) {
    if let Some(pid) = process_id {
        let targets = crate::platform::terminate_process_tree_now(pid);
        let still_alive: Vec<u32> = targets
            .into_iter()
            .filter(|target| crate::platform::process_alive(*target))
            .collect();
        if !still_alive.is_empty() {
            eprintln!(
                "[browser-workspace] failed to terminate workspace process tree rooted at pid {}: still alive {:?}",
                pid, still_alive
            );
        }
    }
    if let Some(child) = child.as_mut() {
        let _ = child.start_kill();
    }
}

struct CdpLaunch {
    executable: ChromiumExecutable,
    launch_arguments: Vec<String>,
    process_id: Option<u32>,
    port: u16,
    web_socket_debugger_url: Option<String>,
    target_id: Option<String>,
    extension_runtime_id: Option<String>,
    macos_binding_guard: Option<MacosBindingGuard>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DevToolsActivePort {
    port: u16,
    browser_websocket_path: String,
}

fn browser_extension_workspace_root(workspace_id: &str) -> PathBuf {
    crate::platform::intendant_home()
        .join("browser-extension-workspaces")
        .join(workspace_id)
}

fn create_extension_workspace_filesystem(
    profile_dir: &Path,
    extension_root: &Path,
) -> Result<ExtensionFilesystemGuard, BrowserWorkspaceError> {
    let profile_parent = profile_dir.parent().ok_or_else(|| {
        BrowserWorkspaceError::Unsupported(
            "browser extension profile_dir must have an absolute parent".to_string(),
        )
    })?;
    fs::create_dir_all(profile_parent).map_err(|error| {
        BrowserWorkspaceError::Io(format!(
            "failed to create browser profile parent {}: {error}",
            profile_parent.display()
        ))
    })?;
    fs::create_dir(profile_dir).map_err(|error| {
        let context = if error.kind() == std::io::ErrorKind::AlreadyExists {
            "browser extension launch requires a fresh profile_dir"
        } else {
            "failed to atomically reserve browser extension profile_dir"
        };
        BrowserWorkspaceError::Io(format!("{context} {}: {error}", profile_dir.display()))
    })?;

    let extension_parent = extension_root.parent().ok_or_else(|| {
        let _ = fs::remove_dir(profile_dir);
        BrowserWorkspaceError::Io(
            "daemon extension workspace path had no parent directory".to_string(),
        )
    })?;
    if let Err(error) = fs::create_dir_all(extension_parent) {
        let _ = fs::remove_dir(profile_dir);
        return Err(BrowserWorkspaceError::Io(format!(
            "failed to create daemon extension workspace parent {}: {error}",
            extension_parent.display()
        )));
    }
    if let Err(error) = fs::create_dir(extension_root) {
        let _ = fs::remove_dir(profile_dir);
        return Err(BrowserWorkspaceError::Io(format!(
            "failed to atomically reserve daemon extension workspace {}: {error}",
            extension_root.display()
        )));
    }

    let guard =
        ExtensionFilesystemGuard::new(profile_dir.to_path_buf(), extension_root.to_path_buf());
    set_private_directory(profile_dir)?;
    set_private_directory(extension_root)?;
    Ok(guard)
}

fn set_private_directory(path: &Path) -> Result<(), BrowserWorkspaceError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
            BrowserWorkspaceError::Io(format!(
                "failed to make browser workspace directory private {}: {error}",
                path.display()
            ))
        })?;
    }
    Ok(())
}

fn parse_extension_archive_spec(
    request: &CreateBrowserWorkspaceRequest,
    policy: &extension_policy::ExtensionPolicy,
) -> Result<Option<BrowserExtensionArchiveSpec>, BrowserWorkspaceError> {
    let presence = [
        request.extension_archive_path.is_some(),
        request.extension_archive_sha256.is_some(),
        request.extension_archive_byte_length.is_some(),
        request.extension_manifest_version.is_some(),
        request.extension_version.is_some(),
    ];
    if presence.iter().all(|present| !present) {
        return Ok(None);
    }
    if !presence.iter().all(|present| *present) {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension_archive_path, extension_archive_sha256, extension_archive_byte_length, extension_manifest_version, and extension_version are an all-or-none tuple"
                .to_string(),
        ));
    }

    let archive_path = PathBuf::from(
        request
            .extension_archive_path
            .as_deref()
            .expect("presence checked"),
    );
    if !extension_policy::absolute_path_valid(&archive_path) {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension_archive_path must be a bounded absolute path without traversal".to_string(),
        ));
    }
    let archive_sha256 = request
        .extension_archive_sha256
        .as_deref()
        .expect("presence checked");
    if !extension_policy::sha256_valid(archive_sha256) {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension_archive_sha256 must be 64 lowercase hexadecimal characters".to_string(),
        ));
    }
    let archive_byte_length = request
        .extension_archive_byte_length
        .expect("presence checked");
    if archive_byte_length == 0 || archive_byte_length > BROWSER_EXTENSION_ARCHIVE_MAX_BYTES {
        return Err(BrowserWorkspaceError::Unsupported(format!(
            "extension archive byte length must be between 1 and {BROWSER_EXTENSION_ARCHIVE_MAX_BYTES}"
        )));
    }
    let manifest_version = request
        .extension_manifest_version
        .expect("presence checked");
    if manifest_version != 3 {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension_manifest_version must be 3".to_string(),
        ));
    }
    let version = request
        .extension_version
        .as_deref()
        .expect("presence checked");
    if !extension_policy::version_valid(version) {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension_version must be a canonical MV3 version (1..4 components, each 0..65535, not all zero)"
                .to_string(),
        ));
    }
    let service_worker = policy
        .approved_worker(
            archive_sha256,
            archive_byte_length,
            manifest_version,
            version,
        )?
        .to_owned();

    Ok(Some(BrowserExtensionArchiveSpec {
        service_worker,
        archive_path,
        archive_sha256: archive_sha256.to_string(),
        archive_byte_length,
        manifest_version,
        version: version.to_string(),
    }))
}

fn prepare_browser_extension(
    spec: &BrowserExtensionArchiveSpec,
    extension_root: &Path,
) -> Result<BrowserWorkspaceExtension, BrowserWorkspaceError> {
    let archive_bytes =
        extension_policy::snapshot_file(&spec.archive_path, spec.archive_byte_length)?;
    let hashed_bytes = u64::try_from(archive_bytes.len()).map_err(|_| {
        BrowserWorkspaceError::Unsupported(
            "extension archive length does not fit the receipt".to_string(),
        )
    })?;
    if hashed_bytes != spec.archive_byte_length {
        return Err(BrowserWorkspaceError::Unsupported(format!(
            "extension archive changed while snapshotting: expected {} bytes, read {hashed_bytes}",
            spec.archive_byte_length
        )));
    }
    let actual_sha256 = Sha256::digest(&archive_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if actual_sha256 != spec.archive_sha256 {
        return Err(BrowserWorkspaceError::Unsupported(format!(
            "extension archive sha256 mismatch: expected {}, opened {actual_sha256}",
            spec.archive_sha256
        )));
    }
    let load_path = extension_root.join("extension");
    fs::create_dir(&load_path).map_err(|error| {
        BrowserWorkspaceError::Io(format!(
            "failed to create isolated extension directory {}: {error}",
            load_path.display()
        ))
    })?;
    let archive_paths = extract_browser_extension_archive(Cursor::new(archive_bytes), &load_path)?;
    // Pin spelling against the archive itself: a case-insensitive filesystem
    // must not silently resolve a differently named manifest or entrypoint.
    if !archive_paths.contains("manifest.json") || !archive_paths.contains(&spec.service_worker) {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension archive lacks the exact manifest or approved service-worker path".into(),
        ));
    }
    let manifest_path = load_path.join("manifest.json");
    let manifest_metadata = fs::symlink_metadata(&manifest_path).map_err(|error| {
        BrowserWorkspaceError::Unsupported(format!(
            "extension archive has no root manifest.json: {error}"
        ))
    })?;
    if manifest_metadata.file_type().is_symlink()
        || !manifest_metadata.is_file()
        || manifest_metadata.len() > BROWSER_EXTENSION_MANIFEST_MAX_BYTES
    {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension root manifest.json must be a bounded regular non-symlink file".to_string(),
        ));
    }
    let manifest_bytes = fs::read(&manifest_path).map_err(|error| {
        BrowserWorkspaceError::Io(format!(
            "failed to read extension manifest {}: {error}",
            manifest_path.display()
        ))
    })?;
    validate_extension_manifest(&manifest_bytes, spec, &load_path)?;
    protect_extension_tree(extension_root)?;

    Ok(BrowserWorkspaceExtension {
        archive_sha256: actual_sha256,
        archive_byte_length: hashed_bytes,
        manifest_version: spec.manifest_version,
        version: spec.version.clone(),
        service_worker: spec.service_worker.clone(),
        load_path: load_path.display().to_string(),
        runtime_id: None,
    })
}

fn validate_extension_manifest(
    bytes: &[u8],
    spec: &BrowserExtensionArchiveSpec,
    load_path: &Path,
) -> Result<(), BrowserWorkspaceError> {
    // Root MV3 fields are extensible. Typed identity/background fields reject
    // duplicates; unknown background execution modes are refused.
    #[derive(Deserialize)]
    struct Manifest {
        manifest_version: u32,
        version: String,
        background: Background,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Background {
        service_worker: String,
        #[serde(rename = "type")]
        kind: Option<String>,
    }
    let manifest: Manifest = serde_json::from_slice(bytes).map_err(|error| {
        BrowserWorkspaceError::Unsupported(format!("invalid MV3 extension manifest: {error}"))
    })?;
    if manifest.manifest_version != 3
        || manifest.manifest_version != spec.manifest_version
        || manifest.version != spec.version
        || manifest.background.service_worker != spec.service_worker
        || !extension_policy::worker_path_valid(&spec.service_worker)
        || !matches!(
            manifest.background.kind.as_deref(),
            None | Some("module") | Some("classic")
        )
    {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension manifest identity or service worker does not match startup approval".into(),
        ));
    }
    let worker = load_path.join(&spec.service_worker);
    let metadata = fs::symlink_metadata(&worker).map_err(|error| {
        BrowserWorkspaceError::Unsupported(format!(
            "extension archive has no expected service worker: {error}"
        ))
    })?;
    if !metadata.is_file()
        || intendant_platform::platform::path_leaf_is_symlink_or_reparse(&worker)
            .map_err(|error| BrowserWorkspaceError::Io(error.to_string()))?
    {
        return Err(BrowserWorkspaceError::Unsupported(
            "extension service worker must be a regular non-symlink, non-reparse file".into(),
        ));
    }
    Ok(())
}

fn extract_browser_extension_archive<R: Read + Seek>(
    archive_file: R,
    destination: &Path,
) -> Result<std::collections::BTreeSet<String>, BrowserWorkspaceError> {
    let mut archive = zip::ZipArchive::new(archive_file).map_err(|error| {
        BrowserWorkspaceError::Unsupported(format!(
            "failed to parse extension zip archive: {error}"
        ))
    })?;
    if archive.is_empty() || archive.len() > BROWSER_EXTENSION_MAX_FILES {
        return Err(BrowserWorkspaceError::Unsupported(format!(
            "extension archive entry count must be between 1 and {BROWSER_EXTENSION_MAX_FILES}"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut seen_folded = std::collections::BTreeSet::new();
    let mut total_unpacked = 0_u64;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| {
            BrowserWorkspaceError::Unsupported(format!(
                "failed to read extension archive entry {index}: {error}"
            ))
        })?;
        if !extension_policy::relative_path_valid(
            entry.name().strip_suffix('/').unwrap_or(entry.name()),
        ) {
            return Err(BrowserWorkspaceError::Unsupported(format!(
                "extension archive entry {index} has an unsafe path"
            )));
        }
        let enclosed = entry.enclosed_name().ok_or_else(|| {
            BrowserWorkspaceError::Unsupported(format!(
                "extension archive entry {index} has an unsafe path"
            ))
        })?;
        let relative = enclosed.to_path_buf();
        let relative_text = relative.to_str().ok_or_else(|| {
            BrowserWorkspaceError::Unsupported(format!(
                "extension archive entry {index} path is not UTF-8"
            ))
        })?;
        if relative_text.is_empty()
            || relative_text.len() > 512
            || relative_text.contains('\\')
            || !seen.insert(relative_text.to_string())
            || !seen_folded.insert(relative_text.to_ascii_lowercase())
        {
            return Err(BrowserWorkspaceError::Unsupported(format!(
                "extension archive entry {index} has an empty, overlong, backslash, duplicate, or case-colliding path"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            let allowed_kind = kind == 0
                || (entry.is_dir() && kind == 0o040_000)
                || (!entry.is_dir() && kind == 0o100_000);
            if !allowed_kind {
                return Err(BrowserWorkspaceError::Unsupported(format!(
                    "extension archive entry {relative_text} is not a regular file or directory"
                )));
            }
        }
        if entry.size() > BROWSER_EXTENSION_MAX_ENTRY_BYTES {
            return Err(BrowserWorkspaceError::Unsupported(format!(
                "extension archive entry {relative_text} exceeds the per-entry unpacked limit"
            )));
        }
        total_unpacked = total_unpacked.checked_add(entry.size()).ok_or_else(|| {
            BrowserWorkspaceError::Unsupported(
                "extension archive unpacked byte count overflowed".to_string(),
            )
        })?;
        if total_unpacked > BROWSER_EXTENSION_MAX_UNPACKED_BYTES {
            return Err(BrowserWorkspaceError::Unsupported(format!(
                "extension archive exceeds the {BROWSER_EXTENSION_MAX_UNPACKED_BYTES}-byte unpacked limit"
            )));
        }

        let output_path = destination.join(&relative);
        if entry.is_dir() {
            create_private_archive_directory(&output_path, false)
                .or_else(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .map_err(|error| {
                    BrowserWorkspaceError::Io(format!(
                        "failed to create extension directory {}: {error}",
                        output_path.display()
                    ))
                })?;
            continue;
        }
        if let Some(parent) = output_path.parent() {
            create_private_archive_directory(parent, true).map_err(|error| {
                BrowserWorkspaceError::Io(format!(
                    "failed to create extension parent {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut output = options.open(&output_path).map_err(|error| {
            BrowserWorkspaceError::Io(format!(
                "failed to create extension file {}: {error}",
                output_path.display()
            ))
        })?;
        let copied = std::io::copy(
            &mut entry.by_ref().take(BROWSER_EXTENSION_MAX_ENTRY_BYTES + 1),
            &mut output,
        )
        .map_err(|error| {
            BrowserWorkspaceError::Io(format!(
                "failed to extract extension file {}: {error}",
                output_path.display()
            ))
        })?;
        output.flush().map_err(|error| {
            BrowserWorkspaceError::Io(format!(
                "failed to flush extension file {}: {error}",
                output_path.display()
            ))
        })?;
        if copied != entry.size() {
            return Err(BrowserWorkspaceError::Unsupported(format!(
                "extension archive entry {relative_text} declared {} bytes but yielded {copied}",
                entry.size()
            )));
        }
    }
    Ok(seen)
}

fn create_private_archive_directory(path: &Path, recursive: bool) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn protect_extension_tree(path: &Path) -> Result<(), BrowserWorkspaceError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        BrowserWorkspaceError::Io(format!(
            "failed to inspect materialized extension path {}: {error}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(BrowserWorkspaceError::Unsupported(format!(
            "materialized extension path must not be a symlink: {}",
            path.display()
        )));
    }
    if metadata.is_dir() {
        let mut entries = fs::read_dir(path)
            .map_err(|error| {
                BrowserWorkspaceError::Io(format!(
                    "failed to enumerate materialized extension directory {}: {error}",
                    path.display()
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                BrowserWorkspaceError::Io(format!(
                    "failed to enumerate materialized extension directory {}: {error}",
                    path.display()
                ))
            })?;
        entries.sort_by_key(std::fs::DirEntry::path);
        for entry in entries {
            protect_extension_tree(&entry.path())?;
        }
    } else if !metadata.is_file() {
        return Err(BrowserWorkspaceError::Unsupported(format!(
            "materialized extension contains a non-file entry: {}",
            path.display()
        )));
    }

    let mut permissions = metadata.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        permissions.set_mode(if metadata.is_dir() { 0o500 } else { 0o400 });
    }
    #[cfg(not(unix))]
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).map_err(|error| {
        BrowserWorkspaceError::Io(format!(
            "failed to protect materialized extension path {}: {error}",
            path.display()
        ))
    })
}

fn make_extension_tree_writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    let mut permissions = metadata.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        permissions.set_mode(if metadata.is_dir() { 0o700 } else { 0o600 });
    }
    #[cfg(not(unix))]
    permissions.set_readonly(false);
    let _ = fs::set_permissions(path, permissions);
    if metadata.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                make_extension_tree_writable(&entry.path());
            }
        }
    }
}

fn cleanup_extension_workspace_paths(profile_dir: &Path, extension_root: &Path) {
    make_extension_tree_writable(extension_root);
    for path in [extension_root, profile_dir] {
        if let Err(error) = fs::remove_dir_all(path) {
            if path.exists() {
                eprintln!(
                    "warning: failed to remove browser extension workspace path {}: {error}",
                    path.display()
                );
            }
        }
    }
}

fn cleanup_extension_workspace(workspace: &BrowserWorkspace) {
    let Some(extension) = workspace.extension.as_ref() else {
        return;
    };
    let Some(profile_dir) = workspace.profile_dir.as_deref().map(Path::new) else {
        return;
    };
    let load_path = Path::new(&extension.load_path);
    let Some(extension_root) = load_path.parent() else {
        return;
    };
    cleanup_extension_workspace_paths(profile_dir, extension_root);
}

// Chromium's Linux setproctitle joins argv with spaces. Consumers must compare
// that title against these original argument boundaries, never split it again.
fn recorded_browser_launch_arguments(
    command: &tokio::process::Command,
) -> Result<Vec<String>, BrowserWorkspaceError> {
    let arguments = command
        .as_std()
        .get_args()
        .map(|arg| {
            arg.to_str().map(str::to_owned).ok_or_else(|| {
                BrowserWorkspaceError::Launch("browser launch arguments must be exact UTF-8".into())
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let total: usize = arguments.iter().map(String::len).sum();
    if arguments.is_empty() || arguments.len() > 64 || total > 16 * 1024 {
        return Err(BrowserWorkspaceError::Launch(
            "browser launch argument bounds exceeded".into(),
        ));
    }
    Ok(arguments)
}

async fn launch_cdp_browser(
    workspace: &BrowserWorkspace,
    profile_dir: &Path,
    viewport: Option<viewport::Viewport>,
    bus: &EventBus,
    macos_authority: Option<&crate::macos_monitor::Authority>,
) -> Result<(Child, CdpLaunch), BrowserWorkspaceError> {
    let display_binding = workspace
        .display_target
        .as_deref()
        .map(parse_browser_display_binding)
        .transpose()?;
    if let Some(selector) = display_binding
        .as_ref()
        .and_then(BrowserDisplayBinding::macos_selector)
    {
        #[cfg(target_os = "macos")]
        {
            if viewport.is_some() {
                return Err(BrowserWorkspaceError::Unsupported(
                    "explicit viewport is unsupported for macos_virtual browser workspaces".into(),
                ));
            }
            let authority = macos_authority.ok_or_else(|| {
                BrowserWorkspaceError::Unsupported(
                    "macos_virtual browser workspace lost owner-surface authority".into(),
                )
            })?;
            return macos::launch(workspace, profile_dir, bus, authority, selector).await;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (selector, bus, macos_authority);
            return Err(BrowserWorkspaceError::Unsupported(
                "macos_virtual browser workspaces require macOS".into(),
            ));
        }
    }
    let navigation = launch_policy::navigation(workspace.url.as_deref())
        .map_err(|error| BrowserWorkspaceError::Launch(error.into()))?;
    let extension_required = workspace.extension.is_some();
    let executable = resolve_chromium_executable(
        matches!(workspace.provider, BrowserWorkspaceProvider::SystemCdp),
        extension_required,
    )?;
    if let Some(binding) = display_binding.as_ref() {
        if let Some(display_id) = binding.linux_display_id() {
            if !crate::virtual_display::process_owns_browser_bindable_display(display_id) {
                return Err(BrowserWorkspaceError::Launch(format!(
                    "browser workspace display {} left the daemon-created lifecycle before browser launch",
                    binding.canonical()
                )));
            }
        }
    }
    clear_stale_devtools_active_port(profile_dir)?;
    let mut command = tokio::process::Command::new(&executable.path);
    // If the async create request is cancelled while CDP readiness is being
    // awaited, dropping its future must also terminate the spawned browser.
    command.kill_on_drop(true);
    launch_policy::apply_testing_notice_policy(
        command.as_std_mut(),
        &executable.source,
        launch_policy::current(),
    );
    if viewport.is_some() {
        command.arg("--force-device-scale-factor=1");
    }
    #[cfg(target_os = "linux")]
    if let Some(binding) = display_binding.as_ref() {
        let display_id = binding.linux_display_id().ok_or_else(|| {
            BrowserWorkspaceError::Launch(
                "macOS monitor binding reached Linux browser launch".into(),
            )
        })?;
        let authorization = crate::vision::virtual_display_x11_authorization(display_id)
            .ok_or_else(|| {
                BrowserWorkspaceError::Launch(format!(
                    "browser workspace display {} has no live private X11 authorization",
                    binding.canonical()
                ))
            })?;
        // A bound workspace must use only its leased X11 display. Ambient
        // Wayland/Xauthority state belongs to the daemon's login session and
        // must not redirect or authorize this isolated browser child.
        command
            .env("DISPLAY", format!(":{display_id}"))
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("WAYLAND_DISPLAY")
            .env("XAUTHORITY", authorization.xauthority_path())
            .arg("--ozone-platform=x11");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg("--remote-debugging-port=0")
        .arg("--remote-debugging-address=127.0.0.1")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-networking")
        .arg("--disable-breakpad")
        .arg("--disable-client-side-phishing-detection")
        .arg("--disable-component-update")
        .arg("--disable-default-apps")
        .arg("--disable-domain-reliability");
    for flag in browser_extension_launch_flags(workspace.extension.as_ref()) {
        command.arg(flag);
    }
    command
        .arg("--disable-features=AutofillServerCommunication,CertificateTransparencyComponentUpdater,MediaRouter,OptimizationHints,OptimizationGuideModelDownloading,Translate")
        .arg("--disable-popup-blocking")
        .arg("--disable-sync")
        .arg("--metrics-recording-only")
        .arg("--password-store=basic");
    #[cfg(target_os = "macos")]
    command.arg("--use-mock-keychain");
    launch_policy::append_navigation(command.as_std_mut(), navigation)
        .map_err(|error| BrowserWorkspaceError::Launch(error.into()))?;
    let launch_arguments = recorded_browser_launch_arguments(&command)?;
    let mut child = command.spawn().map_err(|e| {
        BrowserWorkspaceError::Launch(format!(
            "failed to launch {}: {e}",
            executable.path.display()
        ))
    })?;
    let process_id = child.id();
    match wait_for_cdp_target(
        &mut child,
        profile_dir,
        workspace
            .extension
            .as_ref()
            .map(|e| e.service_worker.as_str()),
    )
    .await
    {
        Ok((port, ws, target_id, extension_runtime_id)) => {
            if let Some(viewport) = viewport {
                let setup = match (ws.as_deref(), target_id.as_deref()) {
                    (Some(ws), Some(target)) => {
                        viewport::configure(port, ws, target, viewport).await
                    }
                    _ => Err(BrowserWorkspaceError::Launch(
                        "browser viewport needs a page endpoint".into(),
                    )),
                };
                if let Err(error) = setup {
                    if let Some(pid) = process_id {
                        let _ = crate::platform::terminate_process_tree_now(pid);
                    }
                    return Err(error);
                }
            }
            Ok((
                child,
                CdpLaunch {
                    executable,
                    launch_arguments,
                    process_id,
                    port,
                    web_socket_debugger_url: ws,
                    target_id,
                    extension_runtime_id,
                    macos_binding_guard: None,
                },
            ))
        }
        Err(err) => {
            if let Some(pid) = process_id {
                let _ = crate::platform::terminate_process_tree_now(pid);
            }
            Err(err)
        }
    }
}

fn browser_extension_launch_flags(extension: Option<&BrowserWorkspaceExtension>) -> Vec<String> {
    match extension {
        Some(extension) => vec![
            "--disable-component-extensions-with-background-pages".to_string(),
            format!("--disable-extensions-except={}", extension.load_path),
            format!("--load-extension={}", extension.load_path),
        ],
        None => vec!["--disable-extensions".to_string()],
    }
}

fn devtools_active_port_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILE)
}

fn clear_stale_devtools_active_port(profile_dir: &Path) -> Result<(), BrowserWorkspaceError> {
    let path = devtools_active_port_path(profile_dir);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.is_dir() {
                return Err(BrowserWorkspaceError::Launch(format!(
                    "stale {DEVTOOLS_ACTIVE_PORT_FILE} path is a directory: {}",
                    path.display()
                )));
            }
            // remove_file removes a symlink/reparse leaf itself rather than its
            // target. The subsequent reader also opens without following links.
            fs::remove_file(&path).map_err(|error| {
                BrowserWorkspaceError::Io(format!(
                    "failed to remove stale {DEVTOOLS_ACTIVE_PORT_FILE} {}: {error}",
                    path.display()
                ))
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(BrowserWorkspaceError::Io(format!(
            "failed to inspect stale {DEVTOOLS_ACTIVE_PORT_FILE} {}: {error}",
            path.display()
        ))),
    }
}

fn parse_devtools_active_port(
    bytes: &[u8],
) -> Result<Option<DevToolsActivePort>, BrowserWorkspaceError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        BrowserWorkspaceError::Launch(format!("{DEVTOOLS_ACTIVE_PORT_FILE} was not valid UTF-8"))
    })?;
    if text
        .bytes()
        .any(|byte| byte == 0 || (byte.is_ascii_control() && !matches!(byte, b'\r' | b'\n')))
    {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} contained control bytes"
        )));
    }
    let lines = text.lines().collect::<Vec<_>>();
    if lines.len() < 2 {
        // Chrome may have created the file before its one small write is fully
        // observable. Let the bounded startup loop retry.
        return Ok(None);
    }
    if lines.len() != 2 {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} must contain exactly a port and browser WebSocket path"
        )));
    }
    let port_line = lines[0];
    if port_line.is_empty() || !port_line.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} contained an invalid port"
        )));
    }
    let port = port_line.parse::<u16>().map_err(|_| {
        BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} contained an out-of-range port"
        ))
    })?;
    if port == 0 {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} contained port zero"
        )));
    }
    let browser_websocket_path = lines[1];
    let token = browser_websocket_path
        .strip_prefix("/devtools/browser/")
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            BrowserWorkspaceError::Launch(format!(
                "{DEVTOOLS_ACTIVE_PORT_FILE} contained an invalid browser WebSocket path"
            ))
        })?;
    if browser_websocket_path.len() > 256
        || token.len() > 128
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} contained an unsafe browser WebSocket path"
        )));
    }
    Ok(Some(DevToolsActivePort {
        port,
        browser_websocket_path: browser_websocket_path.to_string(),
    }))
}

fn read_devtools_active_port(
    profile_dir: &Path,
) -> Result<Option<DevToolsActivePort>, BrowserWorkspaceError> {
    let path = devtools_active_port_path(profile_dir);
    let source_metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(BrowserWorkspaceError::Io(format!(
                "failed to inspect {DEVTOOLS_ACTIVE_PORT_FILE} {}: {error}",
                path.display()
            )))
        }
    };
    let source_is_link_like = intendant_platform::platform::path_leaf_is_symlink_or_reparse(&path)
        .map_err(|error| {
            BrowserWorkspaceError::Io(format!(
                "failed to inspect {DEVTOOLS_ACTIVE_PORT_FILE} leaf {}: {error}",
                path.display()
            ))
        })?;
    if source_is_link_like || !source_metadata.is_file() {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} must be a regular non-symlink, non-reparse file: {}",
            path.display()
        )));
    }
    if source_metadata.len() == 0 {
        return Ok(None);
    }
    if source_metadata.len() > DEVTOOLS_ACTIVE_PORT_MAX_BYTES {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} exceeded the {DEVTOOLS_ACTIVE_PORT_MAX_BYTES}-byte limit"
        )));
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(&path).map_err(|error| {
        BrowserWorkspaceError::Io(format!(
            "failed to open {DEVTOOLS_ACTIVE_PORT_FILE} {} without following links: {error}",
            path.display()
        ))
    })?;
    let opened_metadata = file.metadata().map_err(|error| {
        BrowserWorkspaceError::Io(format!(
            "failed to inspect opened {DEVTOOLS_ACTIVE_PORT_FILE} {}: {error}",
            path.display()
        ))
    })?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if opened_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(BrowserWorkspaceError::Launch(format!(
                "opened {DEVTOOLS_ACTIVE_PORT_FILE} is a Windows reparse point: {}",
                path.display()
            )));
        }
    }
    if !opened_metadata.is_file() || opened_metadata.len() > DEVTOOLS_ACTIVE_PORT_MAX_BYTES {
        return Err(BrowserWorkspaceError::Launch(format!(
            "opened {DEVTOOLS_ACTIVE_PORT_FILE} was not a bounded regular file"
        )));
    }
    let opened_len = opened_metadata.len();
    let mut bytes = Vec::with_capacity(usize::try_from(opened_len).unwrap_or(0));
    std::io::Read::by_ref(&mut file)
        .take(DEVTOOLS_ACTIVE_PORT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            BrowserWorkspaceError::Io(format!(
                "failed to read {DEVTOOLS_ACTIVE_PORT_FILE} {}: {error}",
                path.display()
            ))
        })?;
    let read_len = u64::try_from(bytes.len()).map_err(|_| {
        BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} length did not fit this platform"
        ))
    })?;
    if read_len > DEVTOOLS_ACTIVE_PORT_MAX_BYTES {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{DEVTOOLS_ACTIVE_PORT_FILE} exceeded the {DEVTOOLS_ACTIVE_PORT_MAX_BYTES}-byte limit"
        )));
    }
    let after_len = file
        .metadata()
        .map_err(|error| {
            BrowserWorkspaceError::Io(format!(
                "failed to re-inspect {DEVTOOLS_ACTIVE_PORT_FILE} {}: {error}",
                path.display()
            ))
        })?
        .len();
    if opened_len != after_len || read_len != after_len {
        return Ok(None);
    }
    parse_devtools_active_port(&bytes)
}

fn build_local_cdp_client(
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::Client, BrowserWorkspaceError> {
    builder
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CDP_LIVENESS_TIMEOUT)
        .timeout(CDP_LIVENESS_TIMEOUT)
        .build()
        .map_err(|error| {
            BrowserWorkspaceError::Launch(format!("failed to build local CDP client: {error}"))
        })
}

fn local_cdp_client() -> Result<reqwest::Client, BrowserWorkspaceError> {
    build_local_cdp_client(reqwest::Client::builder())
}

async fn fetch_bounded_cdp_json(
    client: &reqwest::Client,
    url: &str,
    label: &str,
) -> Result<serde_json::Value, BrowserWorkspaceError> {
    let mut response = client.get(url).send().await.map_err(|error| {
        BrowserWorkspaceError::Launch(format!("{label} request failed: {error}"))
    })?;
    if !response.status().is_success() {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{label} returned HTTP {}",
            response.status()
        )));
    }
    if response
        .content_length()
        .is_some_and(|length| length > CDP_JSON_MAX_BYTES as u64)
    {
        return Err(BrowserWorkspaceError::Launch(format!(
            "{label} exceeded the {CDP_JSON_MAX_BYTES}-byte limit"
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| BrowserWorkspaceError::Launch(format!("{label} body failed: {error}")))?
    {
        if bytes.len().saturating_add(chunk.len()) > CDP_JSON_MAX_BYTES {
            return Err(BrowserWorkspaceError::Launch(format!(
                "{label} exceeded the {CDP_JSON_MAX_BYTES}-byte limit"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        BrowserWorkspaceError::Launch(format!("{label} returned invalid JSON: {error}"))
    })
}

async fn fetch_bounded_cdp_json_before(
    client: &reqwest::Client,
    url: &str,
    label: &str,
    deadline: tokio::time::Instant,
) -> Result<serde_json::Value, BrowserWorkspaceError> {
    tokio::time::timeout_at(deadline, fetch_bounded_cdp_json(client, url, label))
        .await
        .map_err(|_| {
            BrowserWorkspaceError::Launch(format!(
                "{label} exceeded the fixed CDP startup deadline"
            ))
        })?
}

fn exact_loopback_websocket_url(raw: &str, port: u16, expected_path: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    url.scheme() == "ws"
        && url.host_str() == Some("127.0.0.1")
        && url.port() == Some(port)
        && url.path() == expected_path
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

fn validate_browser_websocket_identity(
    version: &serde_json::Value,
    endpoint: &DevToolsActivePort,
) -> Result<(), BrowserWorkspaceError> {
    let websocket = version
        .get("webSocketDebuggerUrl")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            BrowserWorkspaceError::Launch(
                "CDP version response omitted its browser WebSocket URL".to_string(),
            )
        })?;
    if !exact_loopback_websocket_url(websocket, endpoint.port, &endpoint.browser_websocket_path) {
        return Err(BrowserWorkspaceError::Launch(
            "CDP version response did not match the profile-bound browser endpoint".to_string(),
        ));
    }
    Ok(())
}

fn validated_page_target(value: &serde_json::Value, port: u16) -> Option<(String, String)> {
    value.as_array()?.iter().find_map(|target| {
        if target.get("type").and_then(serde_json::Value::as_str) != Some("page") {
            return None;
        }
        let id = target.get("id").and_then(serde_json::Value::as_str)?;
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        let websocket = target
            .get("webSocketDebuggerUrl")
            .and_then(serde_json::Value::as_str)?;
        let expected_path = format!("/devtools/page/{id}");
        exact_loopback_websocket_url(websocket, port, &expected_path)
            .then(|| (websocket.to_string(), id.to_string()))
    })
}

// An extension's onboarding page may be first in /json/list. Never bind the
// application's lease or geometry to that internal page. A fresh launch has
// exactly one non-extension page; ambiguous application surfaces fail closed.
fn select_launch_page_target(
    value: &serde_json::Value,
    port: u16,
    extension_required: bool,
) -> Option<(String, String)> {
    if !extension_required {
        return validated_page_target(value, port);
    }
    let pages: Vec<_> = value
        .as_array()?
        .iter()
        .filter(|target| {
            target.get("type").and_then(serde_json::Value::as_str) == Some("page")
                && target
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|url| {
                        url.starts_with("https://")
                            || url.starts_with("http://")
                            || url == "about:blank"
                    })
        })
        .cloned()
        .collect();
    if pages.len() != 1 {
        return None;
    }
    validated_page_target(&serde_json::Value::Array(pages), port)
}

async fn wait_for_cdp_target(
    child: &mut Child,
    profile_dir: &Path,
    service_worker: Option<&str>,
) -> Result<(u16, Option<String>, Option<String>, Option<String>), BrowserWorkspaceError> {
    wait_for_cdp_target_until(
        child,
        profile_dir,
        service_worker,
        tokio::time::Instant::now() + CDP_STARTUP_TIMEOUT,
        Duration::from_millis(100),
    )
    .await
}

async fn wait_for_cdp_target_until(
    child: &mut Child,
    profile_dir: &Path,
    service_worker: Option<&str>,
    deadline: tokio::time::Instant,
    retry_delay: Duration,
) -> Result<(u16, Option<String>, Option<String>, Option<String>), BrowserWorkspaceError> {
    let client = local_cdp_client()?;
    let mut last_error: Option<String> = None;
    loop {
        if tokio::time::Instant::now() >= deadline {
            let detail = last_error
                .as_deref()
                .map(|error| format!("; last observation: {error}"))
                .unwrap_or_default();
            return Err(BrowserWorkspaceError::Launch(format!(
                "timed out waiting for a profile-bound CDP endpoint{detail}"
            )));
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(BrowserWorkspaceError::Launch(format!(
                    "browser exited before its profile-bound CDP endpoint was ready: {status}"
                )))
            }
            Ok(None) => {}
            Err(error) => {
                return Err(BrowserWorkspaceError::Launch(format!(
                    "failed to inspect browser while waiting for CDP: {error}"
                )))
            }
        }
        if let Some(endpoint) = read_devtools_active_port(profile_dir)? {
            let version_url = format!("http://127.0.0.1:{}/json/version", endpoint.port);
            let list_url = format!("http://127.0.0.1:{}/json/list", endpoint.port);
            match fetch_bounded_cdp_json_before(
                &client,
                &version_url,
                "CDP version endpoint",
                deadline,
            )
            .await
            {
                Ok(version) => match validate_browser_websocket_identity(&version, &endpoint) {
                    Ok(()) => {
                        match fetch_bounded_cdp_json_before(
                            &client,
                            &list_url,
                            "CDP target list",
                            deadline,
                        )
                        .await
                        {
                            Ok(targets) => {
                                let extension_runtime_id = service_worker.and_then(|worker| {
                                    active_extension_runtime_id(&targets, worker)
                                });
                                match select_launch_page_target(
                                    &targets,
                                    endpoint.port,
                                    service_worker.is_some(),
                                ) {
                                    Some((ws, id))
                                        if service_worker.is_none()
                                            || extension_runtime_id.is_some() =>
                                    {
                                        let endpoint_after =
                                            read_devtools_active_port(profile_dir)?;
                                        if endpoint_after.as_ref() == Some(&endpoint) {
                                            match child.try_wait() {
                                                Ok(None) => {
                                                    return Ok((
                                                        endpoint.port,
                                                        Some(ws),
                                                        Some(id),
                                                        extension_runtime_id,
                                                    ))
                                                }
                                                Ok(Some(status)) => {
                                                    return Err(BrowserWorkspaceError::Launch(
                                                        format!(
                                                            "browser exited while its CDP endpoint became ready: {status}"
                                                        ),
                                                    ))
                                                }
                                                Err(error) => {
                                                    return Err(BrowserWorkspaceError::Launch(
                                                        format!(
                                                            "failed to inspect browser after CDP readiness: {error}"
                                                        ),
                                                    ))
                                                }
                                            }
                                        } else {
                                            // Endpoint churn is a retry, not an early continue:
                                            // every retry must reach the shared deadline and
                                            // bounded sleep below.
                                            last_error = Some(
                                                "profile-bound CDP endpoint changed during readiness"
                                                    .to_string(),
                                            );
                                        }
                                    }
                                    _ => {
                                        last_error = Some(if let Some(worker) = service_worker {
                                            format!(
                                                "CDP target list had no exact loopback page and approved extension service worker {}",
                                                worker
                                            )
                                        } else {
                                            "CDP target list had no exact loopback page target"
                                                .to_string()
                                        });
                                    }
                                }
                            }
                            Err(error) => last_error = Some(error.to_string()),
                        }
                    }
                    Err(error) => last_error = Some(error.to_string()),
                },
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(retry_delay.min(remaining)).await;
    }
}

/// A single approved worker, with all onboarding/offscreen/other extension
/// targets belonging to that same runtime. A foreign or ambiguous extension
/// never becomes the workspace's identity, irrespective of target ordering.
fn active_extension_runtime_id(value: &serde_json::Value, service_worker: &str) -> Option<String> {
    if !extension_policy::worker_path_valid(service_worker) {
        return None;
    }
    let targets = value.as_array()?;
    let mut runtime = None;
    for target in targets {
        if target.get("type").and_then(serde_json::Value::as_str) != Some("service_worker") {
            continue;
        }
        let url = target.get("url").and_then(serde_json::Value::as_str)?;
        if !url.starts_with("chrome-extension:") {
            continue;
        }
        let (id, _) = url.strip_prefix("chrome-extension://")?.split_once('/')?;
        let mut expected = reqwest::Url::parse(&format!("chrome-extension://{id}/")).ok()?;
        expected.set_path(service_worker);
        if id.len() != 32
            || !id.bytes().all(|b| (b'a'..=b'p').contains(&b))
            || url != expected.as_str()
            || runtime.is_some()
        {
            return None;
        }
        runtime = Some(id.to_owned());
    }
    let runtime = runtime?;
    let prefix = format!("chrome-extension://{runtime}/");
    for target in targets {
        let url = target.get("url").and_then(serde_json::Value::as_str)?;
        if url.starts_with("chrome-extension:") && !url.starts_with(&prefix) {
            return None;
        }
    }
    Some(runtime)
}

#[derive(Debug, Clone)]
struct ChromiumExecutable {
    path: PathBuf,
    source: String,
}

fn resolve_chromium_executable(
    allow_system_for_request: bool,
    require_extension_compatible: bool,
) -> Result<ChromiumExecutable, BrowserWorkspaceError> {
    if require_extension_compatible {
        return find_intendant_managed_chromium_executable()
            .map(|path| ChromiumExecutable {
                path,
                source: "intendant-managed-cache".to_string(),
            })
            .ok_or_else(|| {
                BrowserWorkspaceError::Launch(
                    "browser extension launch requires Intendant-managed Chrome for Testing; run `intendant setup browsers`"
                        .to_string(),
                )
            });
    }
    if let Some((env_name, path)) = configured_browser_executable() {
        if is_regular_file(&path) {
            return Ok(ChromiumExecutable {
                path,
                source: format!("env:{env_name}"),
            });
        }
        return Err(BrowserWorkspaceError::Launch(format!(
            "{env_name} points to a missing or non-file browser executable: {}",
            path.display()
        )));
    }

    if !allow_system_for_request {
        if let Some(executable) = find_managed_chromium_with_source() {
            return Ok(executable);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if allow_system_for_request || allow_system_browser() {
            return find_system_chromium_executable()
                .map(|path| ChromiumExecutable {
                    path,
                    source: if allow_system_for_request {
                        "system-browser-provider".to_string()
                    } else {
                        "system-browser-env-opt-in".to_string()
                    },
                })
                .ok_or_else(|| {
                    let message = if allow_system_for_request {
                        "no system Chrome/Chromium executable found for provider=system_cdp"
                    } else {
                        "no managed Chromium or opted-in system Chrome/Chromium executable found for CDP browser workspace"
                    };
                    BrowserWorkspaceError::Launch(message.to_string())
                });
        }
        Err(BrowserWorkspaceError::Launch(format!(
            "no managed Chromium executable found for CDP browser workspace; install Playwright/Chrome-for-Testing Chromium, set {BROWSER_EXECUTABLE_ENV}, or set {ALLOW_SYSTEM_BROWSER_ENV}=1 to explicitly allow launching the system browser"
        )))
    }

    #[cfg(not(target_os = "macos"))]
    {
        find_system_chromium_executable()
            .map(|path| ChromiumExecutable {
                path,
                source: "system-browser".to_string(),
            })
            .ok_or_else(|| {
                BrowserWorkspaceError::Launch(
                    "no Chrome/Chromium executable found for CDP browser workspace".to_string(),
                )
            })
    }
}

fn configured_browser_executable() -> Option<(&'static str, PathBuf)> {
    for env_name in [BROWSER_EXECUTABLE_ENV, LEGACY_BROWSER_EXECUTABLE_ENV] {
        if let Ok(raw) = std::env::var(env_name) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some((env_name, PathBuf::from(trimmed)));
            }
        }
    }
    None
}

// macOS-only system-browser escape hatch; other platforms' discovery path never consults it.
#[cfg(target_os = "macos")]
fn allow_system_browser() -> bool {
    env_truthy(ALLOW_SYSTEM_BROWSER_ENV) || env_truthy(LEGACY_ALLOW_SYSTEM_BROWSER_ENV)
}

#[cfg(target_os = "macos")]
fn env_truthy(env_name: &str) -> bool {
    std::env::var(env_name)
        .ok()
        .map(|value| env_value_truthy(&value))
        .unwrap_or(false)
}

// Also compiled under `test`: the truthy-vocabulary unit test pins it on every platform.
#[cfg(any(target_os = "macos", test))]
fn env_value_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[derive(Debug, Deserialize)]
struct CftManifest {
    channels: BTreeMap<String, CftChannel>,
}

#[derive(Debug, Deserialize)]
struct CftChannel {
    version: String,
    downloads: CftDownloads,
}

#[derive(Debug, Deserialize)]
struct CftDownloads {
    chrome: Vec<CftDownload>,
}

#[derive(Debug, Deserialize)]
struct CftDownload {
    platform: String,
    url: String,
}

async fn fetch_cft_manifest() -> Result<CftManifest, String> {
    let response = reqwest::Client::new()
        .get(CHROME_FOR_TESTING_DOWNLOADS_URL)
        .send()
        .await
        .map_err(|e| format!("failed to fetch Chrome for Testing manifest: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Chrome for Testing manifest request failed: {e}"))?;
    response
        .json::<CftManifest>()
        .await
        .map_err(|e| format!("failed to parse Chrome for Testing manifest: {e}"))
}

async fn download_and_extract_cft(
    url: &str,
    install_root: &Path,
    install_dir: &Path,
    force: bool,
) -> Result<u64, String> {
    fs::create_dir_all(install_root).map_err(|e| {
        format!(
            "failed to create managed browser root {}: {e}",
            install_root.display()
        )
    })?;
    if let Some(parent) = install_dir.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create managed browser directory {}: {e}",
                parent.display()
            )
        })?;
    }

    let staging_dir = install_root.join(format!(".download-{}", uuid::Uuid::new_v4().simple()));
    let extract_dir = staging_dir.join("extract");
    let zip_path = staging_dir.join("chrome-for-testing.zip");
    fs::create_dir_all(&extract_dir).map_err(|e| {
        format!(
            "failed to create managed browser staging directory {}: {e}",
            extract_dir.display()
        )
    })?;

    let result = async {
        let bytes = download_to_file(url, &zip_path).await?;
        extract_zip(&zip_path, &extract_dir)?;
        if install_dir.exists() {
            if force {
                fs::remove_dir_all(install_dir).map_err(|e| {
                    format!(
                        "failed to replace existing managed browser directory {}: {e}",
                        install_dir.display()
                    )
                })?;
            } else {
                return Err(format!(
                    "managed browser directory already exists: {}",
                    install_dir.display()
                ));
            }
        }
        fs::rename(&extract_dir, install_dir).map_err(|e| {
            format!(
                "failed to install managed browser into {}: {e}",
                install_dir.display()
            )
        })?;
        Ok(bytes)
    }
    .await;

    let cleanup = fs::remove_dir_all(&staging_dir);
    if let Err(err) = cleanup {
        if staging_dir.exists() {
            eprintln!(
                "warning: failed to remove managed browser staging directory {}: {err}",
                staging_dir.display()
            );
        }
    }
    result
}

async fn download_to_file(url: &str, path: &Path) -> Result<u64, String> {
    let mut response = reqwest::Client::new()
        .get(url)
        .send()
        .await
        .map_err(|e| format!("failed to download Chrome for Testing from {url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Chrome for Testing download failed for {url}: {e}"))?;
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("failed to create download file {}: {e}", path.display()))?;
    let mut written = 0_u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("failed while downloading Chrome for Testing: {e}"))?
    {
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .map_err(|e| format!("failed to write download file {}: {e}", path.display()))?;
        written += chunk.len() as u64;
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .map_err(|e| format!("failed to flush download file {}: {e}", path.display()))?;
    Ok(written)
}

fn extract_zip(zip_path: &Path, destination: &Path) -> Result<(), String> {
    let file = fs::File::open(zip_path)
        .map_err(|e| format!("failed to open {}: {e}", zip_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("failed to read zip archive: {e}"))?;
    archive
        .extract_unwrapped_root_dir(destination, zip::read::root_dir_common_filter)
        .map_err(|e| {
            format!(
                "failed to extract Chrome for Testing into {}: {e}",
                destination.display()
            )
        })
}

fn normalize_cft_channel(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "stable" => Ok("Stable"),
        "beta" => Ok("Beta"),
        "dev" => Ok("Dev"),
        "canary" => Ok("Canary"),
        other => Err(format!(
            "unsupported Chrome for Testing channel '{other}'; expected stable, beta, dev, or canary"
        )),
    }
}

fn cft_platform() -> Result<&'static str, String> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Ok("linux64")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Ok("mac-arm64")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Ok("mac-x64")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Ok("win64")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86"))]
    {
        Ok("win32")
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86")
    )))]
    {
        Err(format!(
            "Chrome for Testing does not publish a managed browser for {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ))
    }
}

fn find_managed_chromium_executable() -> Option<PathBuf> {
    find_managed_chromium_with_source().map(|executable| executable.path)
}

fn find_managed_chromium_with_source() -> Option<ChromiumExecutable> {
    for root in managed_browser_roots() {
        if let Some(path) = find_executable_under(&root, managed_browser_executable_names(), 8) {
            return Some(ChromiumExecutable {
                path,
                source: if root == managed_browser_install_root() {
                    "intendant-managed-cache"
                } else {
                    "managed-cache"
                }
                .to_string(),
            });
        }
    }
    None
}

fn find_intendant_managed_chromium_executable() -> Option<PathBuf> {
    find_executable_under(
        &managed_browser_install_root(),
        managed_browser_executable_names(),
        8,
    )
}

fn managed_browser_install_root() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("intendant")
        .join("browser-workspaces")
}

fn managed_browser_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(cache_dir) = dirs::cache_dir() {
        roots.push(cache_dir.join("ms-playwright"));
        roots.push(cache_dir.join("puppeteer"));
        roots.push(cache_dir.join("chrome-for-testing"));
        roots.push(cache_dir.join("intendant").join("browser-workspaces"));
    }
    if let Some(data_dir) = dirs::data_dir() {
        roots.push(data_dir.join("intendant").join("browser-workspaces"));
        roots.push(data_dir.join("intendant").join("browsers"));
    }
    roots
}

fn managed_browser_executable_names() -> &'static [&'static str] {
    #[cfg(target_os = "windows")]
    {
        &["chrome.exe", "msedge.exe", "chromium.exe"]
    }
    #[cfg(target_os = "macos")]
    {
        &["Google Chrome for Testing", "Chromium", "chrome"]
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        &["chrome", "chromium", "chromium-browser", "google-chrome"]
    }
}

fn find_executable_under(root: &Path, names: &[&str], max_depth: usize) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    let mut entries = std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if max_depth > 0 {
                if let Some(found) = find_executable_under(&path, names, max_depth - 1) {
                    return Some(found);
                }
            }
            continue;
        }
        if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
            if names.contains(&file_name) && is_regular_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn find_system_chromium_executable() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        for path in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ] {
            let p = PathBuf::from(path);
            if is_regular_file(&p) {
                return Some(p);
            }
        }
    }
    for name in [
        "google-chrome",
        "chrome",
        "chromium",
        "chromium-browser",
        "msedge",
        "brave-browser",
    ] {
        if let Some(path) = find_executable(name) {
            return Some(path);
        }
    }
    None
}

fn is_regular_file(path: &Path) -> bool {
    path.metadata().map(|m| m.is_file()).unwrap_or(false)
}

fn find_executable(name: &str) -> Option<PathBuf> {
    which::which(name).ok()
}

fn default_profile_dir(id: &str) -> PathBuf {
    let base = dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("intendant")
        .join("browser-workspaces");
    base.join(id).join("profile")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BrowserDisplayBinding {
    Linux { canonical: String, display_id: u32 },
    Macos { canonical: String },
}

impl BrowserDisplayBinding {
    fn canonical(&self) -> &str {
        match self {
            Self::Linux { canonical, .. } | Self::Macos { canonical } => canonical,
        }
    }
    fn linux_display_id(&self) -> Option<u32> {
        match self {
            Self::Linux { display_id, .. } => Some(*display_id),
            Self::Macos { .. } => None,
        }
    }
    fn macos_selector(&self) -> Option<&str> {
        match self {
            Self::Macos { canonical } => Some(canonical),
            Self::Linux { .. } => None,
        }
    }
}

fn parse_browser_display_binding(
    raw: &str,
) -> Result<BrowserDisplayBinding, BrowserWorkspaceError> {
    if crate::macos_monitor::exact_selector(raw) {
        return Ok(BrowserDisplayBinding::Macos {
            canonical: raw.to_string(),
        });
    }
    let value = raw.trim();
    crate::macos_monitor::reject_unsupported(Some(raw), None)
        .map_err(BrowserWorkspaceError::Unsupported)?;
    let digits = value
        .strip_prefix("display_")
        .or_else(|| value.strip_prefix(':'))
        .unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(BrowserWorkspaceError::Unsupported(format!(
            "invalid browser workspace display target '{value}'; expected display_N, :N, N, or an exact macos_virtual generation"
        )));
    }
    let display_id = digits.parse::<u32>().map_err(|_| {
        BrowserWorkspaceError::Unsupported(format!(
            "invalid browser workspace display target '{value}'"
        ))
    })?;
    if display_id == 0 {
        return Err(BrowserWorkspaceError::Unsupported(
            "browser workspaces cannot bind to the user's session display".to_string(),
        ));
    }
    if !crate::vision::managed_virtual_display_id(display_id) {
        return Err(BrowserWorkspaceError::Unsupported(format!(
            "browser workspace display :{display_id} is outside Intendant's managed virtual-display range"
        )));
    }
    Ok(BrowserDisplayBinding::Linux {
        canonical: format!("display_{display_id}"),
        display_id,
    })
}

fn now_string() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
