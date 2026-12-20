//! Daemon-scoped macOS monitor broker. These monitors share WindowServer with
//! the owner; ownership is never a display grant. No public display registry,
//! streaming, browser workspaces, input or primary-display fallback. Explicit
//! owner-only AX window binding/placement uses the same serialized helper.

#[cfg(any(target_os = "macos", test))]
pub(crate) mod ancestry;
pub mod arrow;
mod capture;
pub mod controls;
#[cfg(any(target_os = "macos", test))]
pub(crate) mod focus;
mod helper;
mod inspection;
pub mod keyboard;
pub mod placement;
pub mod pointer;
mod process;
mod protocol;
pub mod scroll;
mod smoke;
mod window_broker;
pub use window_broker::{WindowAction, WindowBinding, WindowValue};

use crate::autonomy::SharedAutonomy;
pub use inspection::{exact_selector, Capabilities, Inspection, MonitorDescription, Snapshot};
use protocol::{Operation, Outcome};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use tokio::sync::{mpsc, oneshot};

// Shared diagnostic vocabulary; the native producer remains macOS-only.
pub const WINDOW_PERMISSION_REQUIRED: &str = "window binding/placement requires existing Accessibility and Screen Recording permissions; no permission prompt requested";

const QUEUE_SIZE: usize = 8;
// Below the macOS window range (0x40000000); never native/helper IDs.
pub const DISPLAY_ID_MIN: u32 = 0x2000_0000;
pub const DISPLAY_ID_MAX: u32 = 0x3fff_ffff;
pub const UNSUPPORTED: &str = "generic macos_virtual display APIs support only exact take_screenshot, display_readiness and destroy_virtual_display; input, AX trees, browser workspaces, shared views and streaming are unavailable. Explicit owner-only app placement uses bind_macos_window/place_macos_window";

/// Deliberately broad reservation: malformed/case/whitespace variants must
/// never fall through an old parser to :99 or the user's primary display.
pub fn reserved(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    if [
        "macos_virtual",
        "macos_window",
        "macos_candidate",
        "macos_element",
        "macos_pointer",
        "macos_key",
    ]
    .iter()
    .any(|prefix| value.contains(prefix))
    {
        return true;
    }
    let mut digits = value.as_str();
    while let Some(rest) = digits
        .strip_prefix("display_")
        .or_else(|| digits.strip_prefix(':'))
    {
        digits = rest.trim();
    }
    digits.parse::<u32>().ok().is_some_and(reserved_id)
}

pub fn reserved_id(id: u32) -> bool {
    (DISPLAY_ID_MIN..=DISPLAY_ID_MAX).contains(&id)
}

pub fn reject_unsupported(target: Option<&str>, id: Option<u32>) -> Result<(), String> {
    if target.is_some_and(reserved) || id.is_some_and(reserved_id) {
        Err(UNSUPPORTED.into())
    } else {
        Ok(())
    }
}

pub fn intercept_helper() -> Option<Result<(), String>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args
        .first()
        .is_some_and(|s| s == "--private-macos-monitor-smoke-v1")
    {
        return Some(
            if args.len() == 2 && args[1] == "--accept-shared-session-hotplug" {
                smoke::run()
            } else {
                Err("native smoke requires --accept-shared-session-hotplug; it creates only test-owned monitors but may rearrange login-session windows".into())
            },
        );
    }
    if !args.iter().any(|s| s == protocol::HELPER_ARG) {
        return None;
    }
    Some(if args.len() == 1 {
        helper::run()
    } else {
        Err("private monitor helper takes no other arguments".into())
    })
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), String> {
    use intendant_platform::cgvirtual::{MAX_DIMENSION, MIN_DIMENSION};
    if !(MIN_DIMENSION..=MAX_DIMENSION).contains(&width)
        || !(MIN_DIMENSION..=MAX_DIMENSION).contains(&height)
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
    {
        return Err(format!(
            "macOS monitor dimensions must each be even and {MIN_DIMENSION}..={MAX_DIMENSION}"
        ));
    }
    Ok(())
}

#[async_trait::async_trait]
pub trait TaskPermit: std::any::Any + Send + Sync {
    async fn check(&self) -> Result<(), String>;
    fn cleanup_box(&self) -> std::sync::Arc<dyn TaskPermit>;
    fn allows(&self, action: &Action) -> bool;
    fn creates_on(&self, selector: &str) -> bool;
    fn cleans_workspace(&self, id: &str, selector: Option<&str>) -> bool;
}

impl dyn TaskPermit {
    /// Downcast a type-erased task permit back to the concrete caller permit type.
    pub fn downcast_ref<T: TaskPermit>(&self) -> Option<&T> {
        let any: &dyn std::any::Any = self;
        any.downcast_ref::<T>()
    }
}

#[derive(Clone)]
pub struct Authority {
    pub owner_surface: bool,
    pub autonomy: SharedAutonomy,
    pub task: Option<std::sync::Arc<dyn TaskPermit>>,
}

impl Authority {
    pub fn task_as<T: TaskPermit>(&self) -> Option<&T> {
        self.task
            .as_deref()
            .and_then(|task| task.downcast_ref::<T>())
    }
    pub fn cleanup_scope(&self) -> Self {
        Self {
            owner_surface: self.owner_surface,
            autonomy: self.autonomy.clone(),
            task: self.task.as_ref().map(|task| task.cleanup_box()),
        }
    }
    pub fn creates_workspace_on(&self, selector: &str) -> bool {
        self.owner_surface
            || self
                .task
                .as_ref()
                .is_some_and(|task| task.creates_on(selector))
    }
    pub fn cleans_workspace(&self, id: &str, selector: Option<&str>) -> bool {
        self.owner_surface
            || self
                .task
                .as_ref()
                .is_some_and(|task| task.cleans_workspace(id, selector))
    }

    pub async fn check(&self) -> Result<(), String> {
        if let Some(task) = &self.task {
            return task.check().await;
        }
        if self.owner_surface || self.autonomy.read().await.user_display_granted {
            Ok(())
        } else {
            Err("macOS monitors share the user's WindowServer session; an owner surface or an existing explicit user-display grant is required".into())
        }
    }
}

#[derive(Debug, Clone)]
pub struct Monitor {
    pub display_id: u32,
    pub selector: String,
    pub width: u32,
    pub height: u32,
    native_id: u32,
    helper_handle: u32,
}

#[cfg(test)]
impl Monitor {
    pub fn task_fixture(id: u32, width: u32, height: u32) -> Self {
        Self {
            display_id: id,
            selector: format!("macos_virtual:00000000000000000000000000000000:{id}"),
            width,
            height,
            native_id: 7,
            helper_handle: 1,
        }
    }
}

pub struct Screenshot {
    pub path: Option<PathBuf>,
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

pub enum Value {
    Created(Monitor),
    Destroyed,
    Captured(Screenshot),
    Inspected(Snapshot),
    Window(WindowValue),
}

/// The actor holds serialization until the frontend has synchronously built
/// its response. Dropping an uncommitted create receipt rolls creation back,
/// including cancellation *after* the actor has sent the result.
/// Commit means local response construction, not transport delivery or a
/// network/client acknowledgment. Callers must retain committed handles.
pub struct Receipt {
    pub value: Value,
    commit: oneshot::Sender<()>,
}

#[cfg(target_os = "macos")]
pub enum CleanupUnbindReceipt {
    Receipt(Box<Receipt>),
    ExactTokenAbsent,
}

impl Receipt {
    #[cfg(test)]
    pub fn fixture(value: Value) -> (Self, oneshot::Receiver<()>) {
        let (commit, committed) = oneshot::channel();
        (Self { value, commit }, committed)
    }
    /// False means the bounded receipt expired; never publish its handles or
    /// artifact as successful. Placement may already have applied partially.
    pub fn commit(self) -> bool {
        self.commit.send(()).is_ok()
    }
}

/// Closing linearizes expiry against send. A send that won before close may
/// already be buffered even though timeout last polled the receiver as pending.
fn close_and_drain<T>(receive: &mut oneshot::Receiver<T>) -> Option<T> {
    receive.close();
    receive.try_recv().ok()
}

async fn await_commit(mut committed: oneshot::Receiver<()>) -> bool {
    match tokio::time::timeout(std::time::Duration::from_secs(2), &mut committed).await {
        Ok(result) => result.is_ok(),
        Err(_) => close_and_drain(&mut committed).is_some(),
    }
}

pub const KEY_UNCONFIRMED: &str = "keyboard arrow effects unconfirmed";
fn key_unconfirmed(error: &str) -> String {
    format!("{KEY_UNCONFIRMED}; input may already have applied or be in progress; do not replay; {error}")
}

pub const POINTER_UNCONFIRMED: &str = "pointer action effects unconfirmed";
fn pointer_unconfirmed(error: &str) -> String {
    format!("{POINTER_UNCONFIRMED}; paired input may already have applied or still be in progress; do not replay; {error}")
}
pub const ELEMENT_UNCONFIRMED: &str = "element action effects unconfirmed";
fn element_unconfirmed(error: &str) -> String {
    format!("{ELEMENT_UNCONFIRMED}; action may already have applied or still be in progress; do not replay; {error}")
}

pub const PLACEMENT_UNCONFIRMED: &str = "placement effects unconfirmed";
fn placement_unconfirmed(error: &str) -> String {
    format!("{PLACEMENT_UNCONFIRMED}; window movement/resize may already have applied and may still be in progress; {error}")
}

async fn await_reply(
    mut receive: oneshot::Receiver<Result<Receipt, String>>,
    placement: bool,
    budget: std::time::Duration,
) -> Result<Receipt, String> {
    let error = match tokio::time::timeout(budget, &mut receive).await {
        Ok(Ok(result)) => return result,
        Ok(Err(_)) => "macOS monitor broker retired before delivery",
        Err(_) => {
            // Preserve any completed result buffered at the deadline boundary.
            if let Some(result) = close_and_drain(&mut receive) {
                return result;
            }
            "monitor request deadline exceeded; broker retains cleanup ownership"
        }
    };
    Err(if placement {
        placement_unconfirmed(error)
    } else {
        error.into()
    })
}

async fn await_element_reply(
    receive: oneshot::Receiver<Result<Receipt, String>>,
    dispatched: &std::sync::atomic::AtomicBool,
    budget: std::time::Duration,
) -> Result<Receipt, String> {
    await_reply(receive, false, budget).await.map_err(|e| {
        if dispatched.load(std::sync::atomic::Ordering::SeqCst)
            && (e.starts_with("monitor request deadline")
                || e.starts_with("macOS monitor broker retired"))
        {
            element_unconfirmed(&e)
        } else {
            e
        }
    })
}

async fn await_pointer_reply(
    receive: oneshot::Receiver<Result<Receipt, String>>,
    dispatched: &std::sync::atomic::AtomicBool,
    budget: std::time::Duration,
) -> Result<Receipt, String> {
    await_element_reply(receive, dispatched, budget)
        .await
        .map_err(|e| {
            if e.starts_with(ELEMENT_UNCONFIRMED) {
                pointer_unconfirmed(&e)
            } else {
                e
            }
        })
}

pub enum Action {
    Create {
        width: u32,
        height: u32,
    },
    Destroy {
        display_id: u32,
        selector: String,
    },
    Capture {
        selector: String,
        path: Option<PathBuf>,
    },
    Inspect(Inspection),
    Window(WindowAction),
}

impl Action {
    async fn check(&self, authority: &Authority) -> Result<(), String> {
        if let Some(task) = &authority.task {
            task.check().await?;
            if !task.allows(self) {
                return Err("operation is outside this task browser's exact resources".into());
            }
            return match self {
                Self::Window(action) => action.validate(),
                _ => Ok(()),
            };
        }
        match self {
            Self::Inspect(inspection) => inspection.check(authority).await,
            Self::Window(action) => {
                // The keyboard receiver report is a DisplayView observation,
                // but the shared WindowServer still requires an owner surface.
                // Keep the existing display-authority check at admission and
                // dequeue rather than allowing an owner-only broker bypass.
                if matches!(action, WindowAction::ReadKeyboardTarget { .. }) {
                    authority.check().await?;
                }
                if !authority.owner_surface {
                    return Err("macOS window operations require an owner surface; user-display grants do not authorize application window movement or enumeration".into());
                }
                action.validate()
            }
            _ => authority.check().await,
        }
    }
}

struct Request {
    action: Action,
    authority: Authority,
    reply: oneshot::Sender<Result<Receipt, String>>,
    element_dispatch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// Allocated with the EventBus, shared across MCP transports/sessions. Lazy
/// start is one-shot, including failure. No GUI probes in ordinary startup.
#[derive(Default)]
pub struct Broker {
    // Serializes managed browser creation/cleanup with tool-driven monitor
    // destruction. It never runs on, or waits for, the native helper thread.
    pub workspace_lane: std::sync::Arc<tokio::sync::Mutex<()>>,
    sender: OnceLock<Result<mpsc::Sender<Request>, String>>,
}

impl Broker {
    /// Owner cleanup-specific idempotent unbind. `ExactTokenAbsent` is emitted
    /// only after authority validation and only for the broker's pre-dispatch
    /// lookup failure; helper retirement, transport loss, and unknown effects
    /// remain errors and can never be promoted to confirmed cleanup.
    #[cfg(target_os = "macos")]
    pub async fn cleanup_unbind(
        &self,
        binding: String,
        authority: Authority,
    ) -> Result<CleanupUnbindReceipt, String> {
        if !authority.owner_surface
            && !authority.task.as_ref().is_some_and(|p| {
                p.allows(&Action::Window(WindowAction::Unbind {
                    binding: binding.clone(),
                }))
            })
        {
            return Err("macOS browser cleanup requires an owner surface".into());
        }
        match self
            .request(Action::Window(WindowAction::Unbind { binding }), authority)
            .await
        {
            Ok(receipt) => Ok(CleanupUnbindReceipt::Receipt(Box::new(receipt))),
            Err(error) if error == "stale or foreign window binding" => {
                Ok(CleanupUnbindReceipt::ExactTokenAbsent)
            }
            Err(error) => Err(error),
        }
    }

    pub async fn request(&self, action: Action, authority: Authority) -> Result<Receipt, String> {
        action.check(&authority).await?;
        // Inspection must use the non-starting entry point, even internally.
        if matches!(action, Action::Inspect(_)) {
            return Err("use non-starting monitor inspection".into());
        }
        if let Action::Create { width, height } = action {
            validate_dimensions(width, height)?;
        }
        // This read-only slice has no meaningful non-macOS implementation.
        // Name that explicitly before the generic unused-broker refusal while
        // still never allocating a broker/helper on an unsupported host.
        if matches!(
            action,
            Action::Window(WindowAction::ReadKeyboardTarget { .. })
        ) && !cfg!(target_os = "macos")
        {
            return Err("read_macos_window_keyboard_target requires macOS owned monitors".into());
        }
        if matches!(
            action,
            Action::Window(
                WindowAction::PrepareArrow { .. }
                    | WindowAction::PrepareArrowLeft { .. }
                    | WindowAction::PressArrow { .. }
                    | WindowAction::PressArrowLeft { .. }
            )
        ) && !cfg!(target_os = "macos")
        {
            return Err("horizontal-arrow tools require macOS owned monitors".into());
        }
        if matches!(action, Action::Window(_)) && self.sender.get().is_none() {
            return Err("no owned macOS monitor generation".into());
        }
        if !cfg!(target_os = "macos") {
            return Err("macOS owned monitors require macOS".into());
        }
        let sender = self
            .sender
            .get_or_init(|| {
                let (tx, rx) = mpsc::channel(QUEUE_SIZE);
                // A dedicated thread owns the runtime/actor. Request cancellation
                // never aborts it, including inside synchronous SCK start/stop.
                // At most one worker and one helper exist per daemon broker.
                std::thread::Builder::new()
                    .name("macos-monitor-broker".into())
                    .spawn(move || {
                        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            runtime.block_on(run(rx));
                        }
                    })
                    .map_err(|e| e.to_string())?;
                Ok(tx)
            })
            .as_ref()
            .map_err(Clone::clone)?;
        let key_action = matches!(
            action,
            Action::Window(WindowAction::PressArrow { .. } | WindowAction::PressArrowLeft { .. })
        );
        let placement = matches!(action, Action::Window(WindowAction::Place { .. }));
        let pointer_action = matches!(
            action,
            Action::Window(WindowAction::Click { .. } | WindowAction::Scroll { .. })
        );
        let element_dispatch = matches!(
            action,
            Action::Window(
                WindowAction::ActElement { .. }
                    | WindowAction::Click { .. }
                    | WindowAction::Scroll { .. }
                    | WindowAction::PressArrow { .. }
                    | WindowAction::PressArrowLeft { .. }
            )
        )
        .then(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let (reply, receive) = oneshot::channel();
        sender
            .try_send(Request {
                action,
                authority,
                reply,
                element_dispatch: element_dispatch.clone(),
            })
            .map_err(|_| "macOS monitor broker unavailable or busy")?;
        // This deadline only cancels the caller's receipt. The worker retains
        // child/backend ownership through stop/rollback; it is never aborted.
        if let Some(progress) = element_dispatch {
            if key_action {
                await_element_reply(receive, &progress, std::time::Duration::from_secs(20))
                    .await
                    .map_err(|e| {
                        if e.starts_with(ELEMENT_UNCONFIRMED) {
                            key_unconfirmed(&e)
                        } else {
                            e
                        }
                    })
            } else if pointer_action {
                await_pointer_reply(receive, &progress, std::time::Duration::from_secs(20)).await
            } else {
                await_element_reply(receive, &progress, std::time::Duration::from_secs(20)).await
            }
        } else {
            await_reply(receive, placement, std::time::Duration::from_secs(20)).await
        }
    }
}

struct State {
    owner: String,
    last_handle: u32,
    next_display_id: u32,
    monitors: BTreeMap<u32, Monitor>,
    bindings: BTreeMap<String, window_broker::WindowBinding>,
    last_binding: u32,
}

impl State {
    fn new() -> Self {
        Self {
            owner: uuid::Uuid::new_v4().simple().to_string(),
            last_handle: 0,
            next_display_id: DISPLAY_ID_MIN,
            monitors: BTreeMap::new(),
            bindings: BTreeMap::new(),
            last_binding: 0,
        }
    }

    fn selector(&self, id: u32) -> String {
        format!("macos_virtual:{}:{id}", self.owner)
    }

    fn resolve(&self, selector: &str) -> Result<Monitor, String> {
        // Equality with an owned entry is the entire parser. No native-ID,
        // numeric alias, prefix match or normalized malformed form is admitted.
        self.monitors
            .values()
            .find(|m| m.selector == selector)
            .cloned()
            .ok_or_else(|| "stale, foreign or malformed macos_virtual generation".into())
    }
}

#[async_trait::async_trait]
trait Driver: Send {
    fn live(&mut self) -> Result<(), String>;
    async fn exchange(&mut self, operation: Operation) -> Result<Outcome, String>;
    async fn capture(
        &mut self,
        monitor: &Monitor,
        path: Option<&std::path::Path>,
        reply: &mut oneshot::Sender<Result<Receipt, String>>,
    ) -> Result<Screenshot, Failure>;
    async fn close(&mut self) -> Result<(), String>;
}

#[async_trait::async_trait]
impl Driver for process::Process {
    fn live(&mut self) -> Result<(), String> {
        self.live()
    }
    async fn exchange(&mut self, operation: Operation) -> Result<Outcome, String> {
        self.exchange(operation).await
    }
    async fn capture(
        &mut self,
        monitor: &Monitor,
        path: Option<&std::path::Path>,
        reply: &mut oneshot::Sender<Result<Receipt, String>>,
    ) -> Result<Screenshot, Failure> {
        capture::capture(monitor, path, reply).await
    }
    async fn close(&mut self) -> Result<(), String> {
        self.close().await
    }
}

async fn run(requests: mpsc::Receiver<Request>) {
    let _ = run_with_factory(requests, process::Process::spawn).await;
}

async fn run_with_factory<D, F, Fut>(
    mut requests: mpsc::Receiver<Request>,
    factory: F,
) -> Result<(), String>
where
    D: Driver,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<D, String>>,
{
    let mut factory = Some(factory);
    let mut state = State::new();
    let mut process: Option<D> = None;
    let mut retired: Option<String> = None;
    while let Some(mut request) = requests.recv().await {
        if request.reply.is_closed() {
            continue;
        }
        if let Err(e) = request.action.check(&request.authority).await {
            let _ = request.reply.send(Err(e));
            continue;
        }
        if let Action::Inspect(inspection) = &request.action {
            // Serialized behind every outstanding receipt and cleanup. No
            // factory access: reads cannot start or replace the owned helper.
            let mut snapshot = if retired.is_some() {
                Snapshot::empty(inspection::BrokerState::Retired)
            } else if let Some(child) = process.as_mut() {
                match inspection::inspect(&state, child, inspection).await {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        retired = Some(error);
                        let _ = child.close().await;
                        state.monitors.clear();
                        state.bindings.clear();
                        process = None;
                        Snapshot::empty(inspection::BrokerState::Retired)
                    }
                }
            } else {
                Snapshot::empty(inspection::BrokerState::NotStarted)
            };
            if let Err(error) = request.action.check(&request.authority).await {
                let _ = request.reply.send(Err(error));
            } else {
                // Match lifecycle delivery's last synchronous liveness check
                // after the authority await. Failure never releases handles.
                if let Some(child) = process.as_mut() {
                    if let Err(error) = child.live() {
                        retired = Some(error);
                        let _ = child.close().await;
                        state.monitors.clear();
                        state.bindings.clear();
                        process = None;
                        snapshot = Snapshot::empty(inspection::BrokerState::Retired);
                        if let Err(error) = request.action.check(&request.authority).await {
                            let _ = request.reply.send(Err(error));
                            continue;
                        }
                    }
                }
                let (commit, committed) = oneshot::channel();
                let _ = request.reply.send(Ok(Receipt {
                    value: Value::Inspected(snapshot),
                    commit,
                }));
                let _ = await_commit(committed).await;
            }
            continue;
        }
        if let Action::Create { width, height } = request.action {
            if let Err(error) = validate_dimensions(width, height) {
                let _ = request.reply.send(Err(error));
                continue;
            }
        }
        if let Some(reason) = &retired {
            let _ = request.reply.send(Err(reason.clone()));
            continue;
        }
        if process.is_none() {
            // Only creation may start a helper. Foreign selectors cannot even
            // probe the native API, much less cause ID adoption.
            if !matches!(request.action, Action::Create { .. }) {
                let _ = request
                    .reply
                    .send(Err("no owned macOS monitor generation".into()));
                continue;
            }
            match factory.take().expect("helper starts at most once")().await {
                Ok(child) => process = Some(child),
                Err(e) => {
                    retired = Some(e.clone());
                    let _ = request.reply.send(Err(e));
                    continue;
                }
            }
        }
        let child = process.as_mut().expect("owned helper");
        if request.reply.is_closed() {
            continue;
        }
        if let Err(e) = request.action.check(&request.authority).await {
            let _ = request.reply.send(Err(e));
            continue;
        }
        let result = execute(&mut state, child, &mut request).await;
        match result {
            Ok(value) => {
                let created = match &value {
                    Value::Created(m) => Some(m.display_id),
                    _ => None,
                };
                let bound = match &value {
                    Value::Window(WindowValue::Bound(b)) => Some(b.binding.clone()),
                    _ => None,
                };
                let artifact = match &value {
                    Value::Captured(s) => s.path.clone(),
                    _ => None,
                };
                let (commit, committed) = oneshot::channel();
                // A failed send drops the receipt and therefore the commit
                // sender. A dropped frontend future does exactly the same.
                let authorized = request.action.check(&request.authority).await;
                let live = child.live(); // last synchronous check before result delivery
                if let Err(error) = &live {
                    retired = Some(error.clone());
                }
                if let Err(error) = authorized.and(live) {
                    let preserved = match value {
                        Value::Window(WindowValue::Placed(result)) => {
                            Some(WindowValue::PlacementUnconfirmed {
                                result,
                                error: error.clone(),
                            })
                        }
                        Value::Window(WindowValue::Clicked(result)) => {
                            Some(WindowValue::ClickUnconfirmed {
                                result,
                                error: error.clone(),
                            })
                        }
                        Value::Window(WindowValue::Arrowed(result)) => {
                            Some(WindowValue::ArrowUnconfirmed {
                                result,
                                error: error.clone(),
                            })
                        }
                        Value::Window(WindowValue::Scrolled(result)) => {
                            Some(WindowValue::ScrollUnconfirmed {
                                result,
                                error: error.clone(),
                            })
                        }
                        Value::Window(WindowValue::Acted(result)) => {
                            Some(WindowValue::ActionUnconfirmed {
                                result,
                                error: error.clone(),
                            })
                        }
                        _ => None,
                    };
                    if let Some(value) = preserved {
                        let _ = request.reply.send(Ok(Receipt {
                            value: Value::Window(value),
                            commit,
                        }));
                    } else {
                        drop(commit);
                        let _ = request.reply.send(Err(error));
                    }
                } else {
                    let _ = request.reply.send(Ok(Receipt { value, commit }));
                }
                if !await_commit(committed).await {
                    if let Some(binding) = bound.filter(|_| retired.is_none()) {
                        if let Err(e) =
                            window_broker::rollback_binding(&mut state, child, &binding).await
                        {
                            retired = Some(e);
                        }
                    }
                    if let Some(path) = artifact {
                        let _ = std::fs::remove_file(path);
                    }
                    if let Some(id) = created.filter(|_| retired.is_none()) {
                        if let Err(e) = destroy(&mut state, child, id).await {
                            retired = Some(e);
                        }
                    }
                }
            }
            Err(Failure::Request(e)) => {
                let _ = request.reply.send(Err(e));
            }
            Err(Failure::Retire(e)) => {
                retired = Some(e.clone());
                let _ = request.reply.send(Err(e));
            }
        }
        if retired.is_some() {
            // Keep the terminal latch even after exact child reaping succeeds:
            // process exit cannot prove private WindowServer cleanup succeeded.
            let _ = child.close().await;
            state.monitors.clear();
            state.bindings.clear();
            process = None;
        }
    }
    if let Some(mut child) = process {
        child.close().await
    } else if let Some(reason) = retired {
        Err(reason)
    } else {
        Ok(())
    }
}

#[derive(Debug)]
enum Failure {
    Request(String),
    Retire(String),
}
impl From<String> for Failure {
    fn from(value: String) -> Self {
        Self::Retire(value)
    }
}

async fn verify(child: &mut impl Driver, monitor: &Monitor) -> Result<(), String> {
    match child
        .exchange(Operation::Resolve {
            handle: monitor.helper_handle,
        })
        .await?
    {
        Outcome::Monitor {
            handle,
            native_id,
            width,
            height,
        } if handle == monitor.helper_handle
            && native_id == monitor.native_id
            && width == monitor.width
            && height == monitor.height =>
        {
            Ok(())
        }
        _ => Err("helper generation/geometry mismatch; broker retired".into()),
    }
}

async fn destroy(state: &mut State, child: &mut impl Driver, id: u32) -> Result<(), String> {
    let monitor = state
        .monitors
        .remove(&id)
        .ok_or("no owned monitor generation")?;
    state
        .bindings
        .retain(|_, b| b.display_target != monitor.selector);
    // Invalidate the public generation before native teardown; the private
    // pipe only ever receives the helper's retained-object handle.
    match child
        .exchange(Operation::Destroy {
            handle: monitor.helper_handle,
        })
        .await?
    {
        Outcome::Destroyed { handle } if handle == monitor.helper_handle => Ok(()),
        _ => Err("helper teardown unconfirmed; broker retired".into()),
    }
}

async fn execute(
    state: &mut State,
    child: &mut impl Driver,
    request: &mut Request,
) -> Result<Value, Failure> {
    match &request.action {
        Action::Create { width, height } => {
            validate_dimensions(*width, *height).map_err(Failure::Request)?;
            if !reserved_id(state.next_display_id) {
                return Err(Failure::Request(
                    "macOS monitor logical IDs exhausted".into(),
                ));
            }
            if state.monitors.len() >= intendant_platform::cgvirtual::MAX_DISPLAYS {
                return Err(Failure::Request("macOS monitor capacity is two".into()));
            }
            match child
                .exchange(Operation::Create {
                    width: *width,
                    height: *height,
                })
                .await?
            {
                Outcome::Monitor {
                    handle,
                    native_id,
                    width: w,
                    height: h,
                } if handle > state.last_handle
                    && native_id != 0
                    && w == *width
                    && h == *height
                    && !state.monitors.values().any(|m| m.native_id == native_id) =>
                {
                    let display_id = state.next_display_id;
                    let monitor = Monitor {
                        display_id,
                        selector: state.selector(display_id),
                        width: w,
                        height: h,
                        native_id,
                        helper_handle: handle,
                    };
                    state.last_handle = handle;
                    state.next_display_id += 1;
                    state.monitors.insert(display_id, monitor.clone());
                    Ok(Value::Created(monitor))
                }
                _ => Err(Failure::Retire("invalid helper creation result".into())),
            }
        }
        Action::Destroy {
            display_id,
            selector,
        } => {
            let monitor = state.resolve(selector).map_err(Failure::Request)?;
            if *display_id != monitor.display_id {
                return Err(Failure::Request("monitor id/generation mismatch".into()));
            }
            verify(child, &monitor).await?;
            request.authority.check().await.map_err(Failure::Request)?;
            destroy(state, child, *display_id).await?;
            Ok(Value::Destroyed)
        }
        Action::Capture { selector, path } => {
            let monitor = state.resolve(selector).map_err(Failure::Request)?;
            verify(child, &monitor).await?;
            request.authority.check().await.map_err(Failure::Request)?;
            if request.reply.is_closed() {
                return Err(Failure::Request("capture cancelled".into()));
            }
            let image = child
                .capture(&monitor, path.as_deref(), &mut request.reply)
                .await?;
            // Even a successful frame cannot escape a dead/replaced helper or
            // generation. Destroy remains serialized until receipt release.
            if let Err(error) = verify(child, &monitor).await {
                if let Some(path) = &image.path {
                    let _ = std::fs::remove_file(path);
                }
                return Err(Failure::Retire(error));
            }
            Ok(Value::Captured(image))
        }
        Action::Window(_) => window_broker::execute_window(state, child, request).await,
        Action::Inspect(_) => unreachable!("inspection is handled without starting a helper"),
    }
}
