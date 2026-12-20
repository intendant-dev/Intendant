//! Session-owned browser resources. A permit is minted only by the daemon's
//! task service, never parsed from a tool argument and never an owner role.
//! The public task API chooses no session, native handle, profile or endpoint.
use super::*;
use crate::access::actor::{ActorBinding, ActorKind};
use crate::macos_monitor::{Action as MonitorAction, Inspection, WindowAction};
use crate::peer::access_policy::PeerOperation;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex as StdMutex,
};
use tokio::sync::{Mutex, OwnedMutexGuard};

mod lifecycle;
pub(crate) use lifecycle::{execute, Request, Response};

const MAX_TASK_BROWSERS: usize = 2;
const WIDTH: u32 = 1024;
const HEIGHT: u32 = 768;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionKey {
    principal: String,
    session: String,
    epoch: String,
    incarnation: u64,
}

#[async_trait::async_trait]
trait SessionProbe: Send + Sync {
    async fn resolve(
        &self,
        actor: &ActorBinding,
        epoch: &str,
        input: bool,
    ) -> Result<SessionKey, String>;
}

struct DaemonProbe {
    cert_dir: PathBuf,
    configuration_conflict: Arc<AtomicBool>,
}
#[async_trait::async_trait]
impl SessionProbe for DaemonProbe {
    async fn resolve(
        &self,
        actor: &ActorBinding,
        epoch: &str,
        input: bool,
    ) -> Result<SessionKey, String> {
        if self.configuration_conflict.load(Ordering::SeqCst) {
            return Err("task browser gateway policy context changed".into());
        }
        let (session, principal) = actor_identity(actor, epoch)?;
        let live = crate::session_supervisor::published_live_session_registry()
            .ok_or("task browser needs a live supervised session")?;
        let incarnation = live
            .live_incarnation(session)
            .await
            .ok_or("task browser session ended or is unavailable")?;
        if crate::web_gateway::supervised_mcp_registration_epoch(session).as_deref() != Some(epoch)
        {
            return Err("task browser session credential was replaced".into());
        }
        // Resolve the SAME local IAM rule as ingress, at use time. An expired
        // or revoked binding must not fall back to a transport-default role.
        let access =
            crate::web_gateway::mcp_agent_session_context(&self.cert_dir, session, "http", true)
                .map_err(|(_, error)| error)?;
        if access.principal.id != principal {
            return Err("task browser IAM principal changed".into());
        }
        for op in [PeerOperation::RuntimeControl, PeerOperation::DisplayView]
            .into_iter()
            .chain(input.then_some(PeerOperation::DisplayInput))
        {
            if !access.decision(op).allowed {
                return Err(format!(
                    "task browser requires current {} permission",
                    crate::access::iam::operation_permission_id(op)
                ));
            }
        }
        Ok(SessionKey {
            principal: principal.into(),
            session: session.into(),
            epoch: epoch.into(),
            incarnation,
        })
    }
}

fn actor_identity<'a>(actor: &'a ActorBinding, epoch: &str) -> Result<(&'a str, &'a str), String> {
    if actor.kind != ActorKind::AgentSession || epoch.is_empty() {
        return Err("task browser requires the authenticated supervised-session credential".into());
    }
    let session = actor
        .session_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or("task browser requires a gate-bound session")?;
    let principal = actor
        .principal_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or("task browser requires a gate-bound IAM principal")?;
    Ok((session, principal))
}

/// Allocated per EventBus, not process-global. Gateway supplies its actual IAM
/// directory; tests inject a probe and never consult the machine's real store.
#[derive(Default)]
pub(crate) struct Registry {
    probe: OnceLock<Arc<dyn SessionProbe>>,
    configured_path: StdMutex<Option<PathBuf>>,
    configuration_conflict: Arc<AtomicBool>,
    entries: Mutex<BTreeMap<String, Arc<Allocation>>>,
}
impl Registry {
    pub(crate) fn configure(&self, cert_dir: PathBuf) {
        let Ok(mut configured) = self.configured_path.lock() else {
            self.configuration_conflict.store(true, Ordering::SeqCst);
            return;
        };
        if configured.as_ref().is_some_and(|old| old != &cert_dir) {
            self.configuration_conflict.store(true, Ordering::SeqCst);
            return;
        }
        *configured = Some(cert_dir.clone());
        let _ = self.probe.set(Arc::new(DaemonProbe {
            cert_dir,
            configuration_conflict: self.configuration_conflict.clone(),
        }));
    }
    async fn identity(
        &self,
        actor: &ActorBinding,
        epoch: Option<&str>,
        input: bool,
    ) -> Result<(SessionKey, Arc<dyn SessionProbe>), String> {
        if self.configuration_conflict.load(Ordering::SeqCst) {
            return Err("task browser gateway policy context is inconsistent".into());
        }
        let epoch = epoch.ok_or("task browser requires a registered session credential")?;
        actor_identity(actor, epoch)?;
        let probe = self
            .probe
            .get()
            .ok_or("task browser gateway is not configured")?
            .clone();
        let key = probe.resolve(actor, epoch, input).await?;
        Ok((key, probe))
    }
    async fn existing(&self, key: &SessionKey) -> Result<Arc<Allocation>, String> {
        let entry = self
            .entries
            .lock()
            .await
            .get(&key.session)
            .cloned()
            .ok_or("no task browser; call open first")?;
        if entry.key != *key {
            return Err("task browser belongs to a replaced session; cleanup is pending".into());
        }
        Ok(entry)
    }
    pub(crate) async fn invalidate_workspace(&self, id: &str) {
        for entry in self.entries.lock().await.values() {
            if entry
                .resources
                .lock()
                .is_ok_and(|r| r.workspace.as_deref() == Some(id))
            {
                entry.revoked.store(true, Ordering::SeqCst);
            }
        }
    }
    async fn forget(&self, entry: &Arc<Allocation>) {
        let mut entries = self.entries.lock().await;
        if entries
            .get(&entry.key.session)
            .is_some_and(|e| Arc::ptr_eq(e, entry))
        {
            entries.remove(&entry.key.session);
        }
    }
}

#[derive(Clone, Default)]
struct Resources {
    monitor: Option<crate::macos_monitor::Monitor>,
    workspace: Option<String>,
    profile: Option<PathBuf>,
    // Pinned by the trusted reservation; cleanup ownership begins only after
    // create_fresh_macos_profile succeeds and record_profile acknowledges it.
    expected_profile: Option<PathBuf>,
    stage: &'static str,
    process: Option<(u32, (u64, u32))>,
    binding: Option<String>,
    page: Option<String>,
    window: Option<crate::macos_monitor::placement::Observation>,
    ready: bool,
}
struct Allocation {
    key: SessionKey,
    actor: ActorBinding,
    probe: Arc<dyn SessionProbe>,
    autonomy: crate::autonomy::SharedAutonomy,
    resources: StdMutex<Resources>,
    lane: Arc<Mutex<()>>,
    revoked: AtomicBool,
    quarantined: AtomicBool,
    requests: StdMutex<std::collections::BTreeSet<String>>,
}
impl Allocation {
    fn new(
        key: SessionKey,
        actor: ActorBinding,
        probe: Arc<dyn SessionProbe>,
        autonomy: crate::autonomy::SharedAutonomy,
    ) -> Self {
        Self {
            key,
            actor,
            probe,
            autonomy,
            resources: StdMutex::new(Resources::default()),
            lane: Arc::new(Mutex::new(())),
            revoked: AtomicBool::new(false),
            quarantined: AtomicBool::new(false),
            requests: StdMutex::new(Default::default()),
        }
    }
    async fn check(&self, input: bool) -> Result<(), String> {
        if self.revoked.load(Ordering::SeqCst) {
            return Err("task browser has been stopped or revoked".into());
        }
        let key = self
            .probe
            .resolve(&self.actor, &self.key.epoch, input)
            .await?;
        if key != self.key || self.revoked.load(Ordering::SeqCst) {
            return Err("task browser session identity changed".into());
        }
        if input && self.quarantined.load(Ordering::SeqCst) {
            return Err(
                "task browser input is uncertain; inspect and close before further input".into(),
            );
        }
        Ok(())
    }
    async fn admit(self: &Arc<Self>, input: bool) -> Result<OwnedMutexGuard<()>, String> {
        self.check(input).await?;
        let guard = self
            .lane
            .clone()
            .try_lock_owned()
            .map_err(|_| "task browser is busy; no action queued")?;
        // A cloned handle is not sufficient after revocation/reassignment.
        self.check(input).await?;
        Ok(guard)
    }
    fn check_workspace_id(&self, id: &str) -> Result<(), String> {
        let resources = self
            .resources
            .lock()
            .map_err(|_| "task resource tracking unavailable")?;
        if resources.workspace.as_deref() != Some(id) {
            return Err("task workspace generation changed".into());
        }
        Ok(())
    }
    fn claim(&self, id: &str) -> Result<(), String> {
        let uuid = uuid::Uuid::parse_str(id).map_err(|_| "request_id must be a canonical UUID")?;
        if uuid.to_string() != id {
            return Err("request_id must be a canonical UUID".into());
        }
        let mut requests = self
            .requests
            .lock()
            .map_err(|_| "request ledger unavailable")?;
        if requests.contains(id) {
            return Err("duplicate request; input will not be replayed".into());
        }
        if requests.len() >= 8192 {
            return Err("task browser request ledger is full".into());
        }
        requests.insert(id.into());
        Ok(())
    }
    fn authority(self: &Arc<Self>, mode: Mode) -> crate::macos_monitor::Authority {
        crate::macos_monitor::Authority {
            owner_surface: false,
            autonomy: self.autonomy.clone(),
            task: Some(Arc::new(Permit {
                allocation: self.clone(),
                mode,
                cancelled: None,
            })),
        }
    }
}

#[async_trait::async_trait]
impl crate::macos_monitor::TaskPermit for Permit {
    async fn check(&self) -> Result<(), String> {
        Permit::check(self).await
    }
    fn cleanup_box(&self) -> Arc<dyn crate::macos_monitor::TaskPermit> {
        Arc::new(self.cleanup())
    }
    fn allows(&self, action: &MonitorAction) -> bool {
        Permit::allows(self, action)
    }
    fn creates_on(&self, selector: &str) -> bool {
        Permit::creates_on(self, selector)
    }
    fn cleans_workspace(&self, id: &str, selector: Option<&str>) -> bool {
        Permit::cleans_workspace(self, id, selector)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Provision,
    Observe,
    Input,
    Cleanup,
}

/// Sealed exact-resource authority. No Deserialize, no public constructor or
/// mutable fields. Only the task service can create it after authenticated IAM
/// admission. Cleanup can retire only resources that this allocation created.
#[derive(Clone)]
pub(crate) struct Permit {
    allocation: Arc<Allocation>,
    mode: Mode,
    cancelled: Option<Arc<AtomicBool>>,
}
impl Permit {
    pub(crate) async fn check(&self) -> Result<(), String> {
        if self.mode == Mode::Cleanup {
            return Ok(());
        }
        if self
            .cancelled
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
        {
            return Err("task browser request cancelled before dispatch".into());
        }
        self.allocation
            .check(matches!(self.mode, Mode::Provision | Mode::Input))
            .await?;
        if self
            .cancelled
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
        {
            return Err("task browser request cancelled before dispatch".into());
        }
        Ok(())
    }
    pub(crate) fn cleanup(&self) -> Self {
        Self {
            allocation: self.allocation.clone(),
            mode: Mode::Cleanup,
            cancelled: None,
        }
    }
    pub(crate) fn allows(&self, action: &MonitorAction) -> bool {
        let Ok(r) = self.allocation.resources.lock() else {
            return false;
        };
        let selector_is = |s: &str| r.monitor.as_ref().is_some_and(|m| m.selector == s);
        let binding_is = |s: &str| r.binding.as_deref() == Some(s);
        match action {
            MonitorAction::Create { width, height } => {
                self.mode == Mode::Provision
                    && r.monitor.is_none()
                    && *width == WIDTH
                    && *height == HEIGHT
            }
            MonitorAction::Inspect(Inspection::Status { selector }) => selector_is(selector),
            MonitorAction::Capture { selector, path } => {
                matches!(self.mode, Mode::Observe | Mode::Input)
                    && r.ready
                    && path.is_none()
                    && selector_is(selector)
            }
            MonitorAction::Destroy {
                display_id,
                selector,
            } => {
                self.mode == Mode::Cleanup
                    && r.monitor
                        .as_ref()
                        .is_some_and(|m| m.display_id == *display_id && m.selector == *selector)
            }
            MonitorAction::Window(window) => match window {
                WindowAction::List { pid } => {
                    self.mode == Mode::Provision
                        && !r.ready
                        && r.process.is_some_and(|(p, _)| p == *pid as u32)
                }
                WindowAction::Bind {
                    selector, identity, ..
                } => {
                    self.mode == Mode::Provision
                        && !r.ready
                        && r.binding.is_none()
                        && selector_is(selector)
                        && r.process
                            == Some((
                                identity.pid as u32,
                                (identity.start_seconds, identity.start_micros),
                            ))
                }
                WindowAction::Place { binding, .. } => {
                    self.mode == Mode::Provision && !r.ready && binding_is(binding)
                }
                WindowAction::Unbind { binding } => {
                    self.mode == Mode::Cleanup && binding_is(binding)
                }
                #[cfg(any(target_os = "macos", test))]
                WindowAction::ValidatePageWindow { binding } => {
                    matches!(self.mode, Mode::Observe | Mode::Input)
                        && r.ready
                        && binding_is(binding)
                }
                WindowAction::PrepareClick { binding, .. }
                | WindowAction::Click { binding, .. }
                | WindowAction::PrepareScroll { binding, .. }
                | WindowAction::Scroll { binding, .. } => {
                    self.mode == Mode::Input && r.ready && binding_is(binding)
                }
                _ => false,
            },
            _ => false,
        }
    }
    pub(crate) fn creates_on(&self, selector: &str) -> bool {
        self.mode == Mode::Provision
            && self.allocation.resources.lock().is_ok_and(|r| {
                !r.ready && r.monitor.as_ref().is_some_and(|m| m.selector == selector)
            })
    }
    pub(crate) fn cleans_workspace(&self, id: &str, selector: Option<&str>) -> bool {
        self.mode == Mode::Cleanup
            && self.allocation.resources.lock().is_ok_and(|r| {
                r.workspace.as_deref() == Some(id)
                    && r.monitor
                        .as_ref()
                        .is_some_and(|m| Some(m.selector.as_str()) == selector)
            })
    }
    #[cfg(target_os = "macos")]
    pub(crate) fn allows_page_input(&self, workspace: &BrowserWorkspace) -> bool {
        self.mode == Mode::Input && self.uses_workspace(workspace)
    }
    pub(crate) fn uses_workspace(&self, workspace: &BrowserWorkspace) -> bool {
        matches!(self.mode, Mode::Observe | Mode::Input)
            && self.allocation.resources.lock().is_ok_and(|r| {
                r.ready
                    && (workspace.status == BrowserWorkspaceStatus::Ready
                        || (self.mode == Mode::Observe
                            && workspace.status == BrowserWorkspaceStatus::Error))
                    && r.workspace.as_deref() == Some(workspace.id.as_str())
                    && r.monitor.as_ref().is_some_and(|m| {
                        workspace.display_target.as_deref() == Some(m.selector.as_str())
                    })
                    && r.binding.is_some()
                    && workspace.macos_window_binding == r.binding
                    && r.page.is_some()
                    && workspace.active_target_id == r.page
                    && r.process
                        .is_some_and(|(pid, _)| workspace.process_id == Some(pid))
            })
    }
    pub(super) fn record_workspace(&self, workspace: &BrowserWorkspace) -> Result<(), String> {
        let mut r = self
            .allocation
            .resources
            .lock()
            .map_err(|_| "resource tracking unavailable")?;
        if self.mode != Mode::Provision
            || r.ready
            || r.monitor
                .as_ref()
                .is_none_or(|m| workspace.display_target.as_deref() != Some(m.selector.as_str()))
            || r.workspace.is_some()
        {
            return Err("unexpected task browser reservation".into());
        }
        let profile = workspace
            .profile_dir
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("task reservation has no absolute managed profile")?;
        r.workspace = Some(workspace.id.clone());
        r.expected_profile = Some(profile);
        r.stage = "workspace_reserved";
        Ok(())
    }
    pub(super) fn record_profile(&self, profile: &Path) -> Result<(), String> {
        let mut r = self
            .allocation
            .resources
            .lock()
            .map_err(|_| "resource tracking unavailable")?;
        if self.mode != Mode::Provision
            || r.ready
            || r.profile.is_some()
            || !profile.is_absolute()
            || r.workspace.is_none()
            || r.expected_profile.as_deref() != Some(profile)
        {
            return Err("unexpected task-owned profile".into());
        }
        r.profile = Some(profile.to_path_buf());
        r.stage = "profile_created";
        Ok(())
    }
    #[cfg(target_os = "macos")]
    pub(super) fn record_placement(
        &self,
        result: &crate::macos_monitor::placement::PlacementResult,
    ) -> Result<(), String> {
        let mut r = self
            .allocation
            .resources
            .lock()
            .map_err(|_| "resource tracking unavailable")?;
        if self.mode != Mode::Provision || r.ready || !result.verified() || r.window.is_some() {
            return Err("unexpected task browser placement".into());
        }
        r.stage = "window_placed";
        r.window = Some(
            result
                .after
                .ok_or("task browser placement observation missing")?,
        );
        Ok(())
    }
    pub(crate) fn checks_window(
        &self,
        window: crate::macos_monitor::placement::Observation,
    ) -> bool {
        self.allocation.resources.lock().is_ok_and(|r| {
            r.window
                .is_some_and(|expected| expected.ax == window.ax && expected.cg == window.cg)
        })
    }
    #[cfg(target_os = "macos")]
    pub(super) fn record_process(&self, pid: u32, birth: (u64, u32)) -> Result<(), String> {
        let mut r = self
            .allocation
            .resources
            .lock()
            .map_err(|_| "resource tracking unavailable")?;
        if self.mode != Mode::Provision || r.ready || r.process.is_some() || r.workspace.is_none() {
            return Err("unexpected task browser process".into());
        }
        r.process = Some((pid, birth));
        r.stage = "native_process_identified";
        Ok(())
    }
    #[cfg(target_os = "macos")]
    pub(super) fn record_binding(&self, binding: &str) -> Result<(), String> {
        let mut r = self
            .allocation
            .resources
            .lock()
            .map_err(|_| "resource tracking unavailable")?;
        if self.mode != Mode::Provision || r.ready || r.binding.is_some() || r.process.is_none() {
            return Err("unexpected task browser binding".into());
        }
        r.binding = Some(binding.into());
        r.stage = "window_bound";
        Ok(())
    }
}
