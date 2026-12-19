//! Keyless virtual displays: the dashboard's "New virtual display" path.
//!
//! A claimed headless box has no display server and no API key, so no agent
//! tool call can ever launch one — yet the flagship story is "watch every
//! fleet display live from the browser". This module lets a frontend create
//! (and destroy) an Xvfb display through the exact machinery agent sessions
//! use: `vision::launch_display` for the process, `activate_user_display`
//! for the capture session, and distinct ready/create-failed events for the
//! outcome.
//!
//! Ownership model: a created display is **daemon-owned** — like an
//! agent-owned display it carries no user privacy, so it is default-visible
//! to every connected dashboard, and input authority stays with the
//! existing per-display holder model. It never touches the
//! `user_display_granted` opt-in (that flag is about the *user's* screen).
//! Lifecycle: the `XvfbGuard` map lives in the user-display listener task
//! (`spawn_user_display_listener`), so a created display dies with the
//! daemon; closing its tile (`RevokeUserDisplay` on its id) or a capture
//! loss reaps it explicitly.

use crate::display;
use crate::display_glue::activate_user_display_with_capture_generation;
use crate::event::{AppEvent, EventBus, VirtualDisplayCreateOutcome, VirtualDisplayDestroyOutcome};
use crate::frames;
use crate::types::LogLevel;
use crate::vision;
use intendant_platform::DisplayTarget;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Xvfb guards for dashboard-created virtual displays, keyed by display
/// number. Owned as plain task-local state by the user-display listener —
/// single consumer, no locking. Async teardown asks the exact child to exit;
/// Drop hard-kills that child without waiting. Ambiguous residual X state is
/// preserved and skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VirtualDisplayOwnership {
    capture_generation: String,
    request_id: Option<String>,
    width: u32,
    height: u32,
}

pub(crate) struct VirtualDisplayGuards {
    processes: HashMap<u32, vision::XvfbGuard>,
    ownership: HashMap<u32, VirtualDisplayOwnership>,
}

fn browser_bindable_displays() -> &'static Mutex<HashMap<u32, String>> {
    static DISPLAYS: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
    DISPLAYS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether this exact daemon-owned display participates in the correlated
/// create/reap lifecycle that also retires browser workspaces. Generic
/// session-local Xvfb guards are intentionally excluded.
pub(crate) fn process_owns_browser_bindable_display(display_id: u32) -> bool {
    let lifecycle_owned = browser_bindable_displays()
        .lock()
        .is_ok_and(|displays| displays.contains_key(&display_id))
        && vision::process_owns_virtual_display(display_id);
    #[cfg(target_os = "linux")]
    {
        lifecycle_owned && vision::virtual_display_x11_authorization(display_id).is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = lifecycle_owned;
        false
    }
}

/// Whether the exact opaque generation returned by `create_virtual_display`
/// still owns this daemon-created, capture-ready display.
pub(crate) fn process_owns_browser_bindable_display_generation(
    display_id: u32,
    capture_generation: &str,
) -> bool {
    browser_bindable_displays().lock().is_ok_and(|displays| {
        displays.get(&display_id).map(String::as_str) == Some(capture_generation)
    }) && process_owns_browser_bindable_display(display_id)
}

fn register_browser_bindable_display(display_id: u32, capture_generation: &str) {
    if let Ok(mut displays) = browser_bindable_displays().lock() {
        displays.insert(display_id, capture_generation.to_string());
    }
}

pub(crate) fn unregister_browser_bindable_display(display_id: u32) {
    if let Ok(mut displays) = browser_bindable_displays().lock() {
        displays.remove(&display_id);
    }
}

impl VirtualDisplayGuards {
    pub(crate) fn new() -> Self {
        Self {
            processes: HashMap::new(),
            ownership: HashMap::new(),
        }
    }

    fn keys(&self) -> impl Iterator<Item = &u32> {
        self.ownership.keys()
    }

    fn get(&self, display_id: &u32) -> Option<&VirtualDisplayOwnership> {
        self.ownership.get(display_id)
    }

    fn get_mut(&mut self, display_id: &u32) -> Option<&mut VirtualDisplayOwnership> {
        self.ownership.get_mut(display_id)
    }

    fn owns_generation(&self, display_id: u32, capture_generation: &str) -> bool {
        self.processes.contains_key(&display_id)
            && self
                .ownership
                .get(&display_id)
                .is_some_and(|ownership| ownership.capture_generation == capture_generation)
    }

    fn insert(
        &mut self,
        display_id: u32,
        guard: vision::XvfbGuard,
        ownership: VirtualDisplayOwnership,
    ) {
        self.processes.insert(display_id, guard);
        self.ownership.insert(display_id, ownership);
    }

    fn remove(&mut self, display_id: &u32) -> Option<vision::XvfbGuard> {
        self.ownership.remove(display_id);
        self.processes.remove(display_id)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.processes.is_empty() && self.ownership.is_empty()
    }
}

impl Drop for VirtualDisplayGuards {
    fn drop(&mut self) {
        for display_id in self.ownership.keys().copied().collect::<Vec<_>>() {
            unregister_browser_bindable_display(display_id);
        }
    }
}

/// Default resolution for a dashboard-created display. Human-facing desktop
/// default — the token-optimized provider resolutions in
/// `vision::display_config_for_provider` are for model screenshot
/// pipelines, not people watching a tile.
const DEFAULT_WIDTH: u32 = 1920;
const DEFAULT_HEIGHT: u32 = 1080;

const MIN_WIDTH: u32 = 320;
const MIN_HEIGHT: u32 = 240;
const MAX_WIDTH: u32 = 3840;
const MAX_HEIGHT: u32 = 2160;
const CAPTURE_READY_TIMEOUT: Duration = Duration::from_secs(5);
const CAPTURE_STABILITY_WINDOW: Duration = Duration::from_millis(100);

/// Resolve requested dimensions: defaults for omitted axes, bounds-checked,
/// rounded down to even (VP8 rejects odd frame dimensions).
pub(crate) fn virtual_display_dimensions(
    width: Option<u32>,
    height: Option<u32>,
) -> Result<(u32, u32), String> {
    let width = width.unwrap_or(DEFAULT_WIDTH);
    let height = height.unwrap_or(DEFAULT_HEIGHT);
    if !(MIN_WIDTH..=MAX_WIDTH).contains(&width) || !(MIN_HEIGHT..=MAX_HEIGHT).contains(&height) {
        return Err(format!(
            "virtual display resolution {width}x{height} out of range \
             ({MIN_WIDTH}x{MIN_HEIGHT} to {MAX_WIDTH}x{MAX_HEIGHT})"
        ));
    }
    Ok((width & !1, height & !1))
}

/// Optional creation policy. Omitted pool bounds preserve the generic allocator.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VirtualDisplayCreateOptions {
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) minimum_display_id: Option<u32>,
    pub(crate) maximum_display_id: Option<u32>,
}

fn constrain_display_pool(
    exclude: &mut Vec<u32>,
    minimum: Option<u32>,
    maximum: Option<u32>,
) -> Result<(), String> {
    match (minimum, maximum) {
        (None, None) => Ok(()),
        (Some(minimum), Some(maximum)) if minimum >= vision::PREFERRED_DISPLAY && maximum < vision::VIRTUAL_DISPLAY_END && minimum <= maximum => {
            // Reuse the allocator's ordinary exclusion semantics. No display is
            // created, reclaimed or touched merely to reserve a lower number.
            exclude.extend((vision::PREFERRED_DISPLAY..vision::VIRTUAL_DISPLAY_END).filter(|id| *id < minimum || *id > maximum));
            exclude.sort_unstable();
            exclude.dedup();
            Ok(())
        }
        _ => Err("virtual display pool requires both inclusive bounds with 99 <= minimum <= maximum <= 199".to_owned()),
    }
}

/// Handle `ControlMsg::CreateVirtualDisplay`: launch an Xvfb at a free
/// display number and register its capture session so every dashboard gets
/// a streaming tile. Pre-activation failures report through
/// `VirtualDisplayCreateFailed`; post-publication failures emit an
/// ID-bearing `DisplayCaptureLost`. No path leaves an unguarded Xvfb behind.
pub(crate) async fn create_virtual_display(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    frame_registry: Option<Arc<tokio::sync::RwLock<frames::FrameRegistry>>>,
    guards: &mut VirtualDisplayGuards,
    options: VirtualDisplayCreateOptions,
    request_id: Option<String>,
) {
    // The lossless intent lane can outlive its synchronous caller. Refuse an
    // already-cancelled correlated request before allocating an X display;
    // uncorrelated dashboard creates keep their legacy lifecycle behavior.
    if let Some(request_id) = request_id.as_deref() {
        if !bus.virtual_display_create_is_pending(request_id) {
            eprintln!("[virtual_display] skipped cancelled create request {request_id}");
            return;
        }
    }

    // Unsupported platforms bail before any display lifecycle exists.
    if !vision::virtual_displays_supported() {
        report_virtual_display_create_failed(
            bus,
            request_id.as_deref(),
            "virtual display create failed: virtual displays are Xvfb-based and Linux-only; \
             use \"Your display\" to stream this machine's desktop instead",
        );
        return;
    }

    // Displays this daemon holds alive must never be orphan-reclaimed by
    // the allocator: our own guards, plus every registered virtual capture
    // session (an agent-launched Xvfb has a session but no guard here).
    // `all_display_ids`: allocation must also avoid ids held by private
    // user views, which the agent-facing enumeration hides.
    let mut exclude: Vec<u32> = guards.keys().copied().collect();
    for id in session_registry.read().await.all_display_ids() {
        if id != 0 && !exclude.contains(&id) {
            exclude.push(id);
        }
    }

    if let Err(reason) = constrain_display_pool(
        &mut exclude,
        options.minimum_display_id,
        options.maximum_display_id,
    ) {
        report_virtual_display_create_failed(bus, request_id.as_deref(), reason);
        return;
    }
    let (width, height) = match virtual_display_dimensions(options.width, options.height) {
        Ok(dims) => dims,
        Err(reason) => {
            report_virtual_display_create_failed(bus, request_id.as_deref(), reason);
            return;
        }
    };

    let Some(config) = vision::virtual_display_config(width, height, &exclude) else {
        report_virtual_display_create_failed(
            bus,
            request_id.as_deref(),
            "virtual display create failed: no unoccupied X display is available",
        );
        return;
    };
    let Some(display_id) = virtual_target_id(&config) else {
        report_virtual_display_create_failed(
            bus,
            request_id.as_deref(),
            "virtual display create failed: allocator returned a non-virtual target",
        );
        return;
    };

    match vision::launch_private_display(&config).await {
        Ok(guard) => {
            let capture_generation = format!("vdcg-{}", uuid::Uuid::new_v4().simple());
            guards.insert(
                display_id,
                guard,
                VirtualDisplayOwnership {
                    capture_generation: capture_generation.clone(),
                    request_id,
                    width,
                    height,
                },
            );
            bus.send(AppEvent::PresenceLog {
                message: format!(
                    "[virtual_display] created :{display_id} ({width}x{height}) from the dashboard"
                ),
                level: Some(LogLevel::Info),
                turn: None,
            });
            // Dashboard-created virtual displays are agent workspaces:
            // always agent-visible.
            let capture_ready_after = Instant::now();
            activate_user_display_with_capture_generation(
                bus,
                session_registry,
                frame_registry,
                display_id,
                true,
                capture_generation.clone(),
            )
            .await;
            if let Some(session) = session_registry.read().await.get_any(display_id) {
                let bus = bus.clone();
                tokio::spawn(async move {
                    let readiness = await_capture_readiness(
                        &session,
                        capture_ready_after,
                        CAPTURE_READY_TIMEOUT,
                        CAPTURE_STABILITY_WINDOW,
                    )
                    .await;
                    let (ready, reason) = match readiness {
                        Ok(()) => (true, None),
                        Err(reason) => (false, Some(reason)),
                    };
                    bus.send(AppEvent::VirtualDisplayCaptureReadiness {
                        display_id,
                        capture_generation,
                        ready,
                        reason,
                    });
                });
            } else {
                // Activation normally emits its own generation-bound loss.
                // Send a redundant correlated failure so a future backend
                // cannot strand the Xvfb by returning without a registry row
                // or lifecycle event. Duplicate generations are idempotent.
                bus.send(AppEvent::VirtualDisplayCaptureLost {
                    display_id,
                    capture_generation,
                    reason: "display activation did not publish a capture session".to_string(),
                });
            }
        }
        Err(e) => {
            report_virtual_display_create_failed(
                bus,
                request_id.as_deref(),
                create_failure_reason(&e),
            );
        }
    }
}

pub(crate) async fn handle_virtual_display_capture_readiness(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    guards: &mut VirtualDisplayGuards,
    display_id: u32,
    capture_generation: &str,
    ready: bool,
    reason: Option<String>,
) {
    let Some(ownership) = guards.get(&display_id) else {
        return;
    };
    if ownership.capture_generation != capture_generation {
        eprintln!(
            "[virtual_display] ignored stale readiness generation {capture_generation} for :{display_id}"
        );
        return;
    }
    if !ready {
        retire_virtual_display_generation(
            bus,
            session_registry,
            guards,
            display_id,
            capture_generation,
            reason.as_deref().unwrap_or("capture readiness failed"),
        )
        .await;
        return;
    }

    // A browser may bind only after capture has stayed live through the
    // readiness window. Before this point the X server exists but is not a
    // usable, evidence-producing workspace.
    register_browser_bindable_display(display_id, capture_generation);

    let request_id = ownership.request_id.clone();
    let width = ownership.width;
    let height = ownership.height;
    let Some(request_id) = request_id else {
        return;
    };
    if bus.complete_virtual_display_create(
        &request_id,
        VirtualDisplayCreateOutcome::Created {
            display_id,
            width,
            height,
            capture_generation: capture_generation.to_string(),
        },
    ) {
        if let Some(ownership) = guards.get_mut(&display_id) {
            if ownership.capture_generation == capture_generation {
                ownership.request_id = None;
            }
        }
    } else {
        retire_virtual_display_generation(
            bus,
            session_registry,
            guards,
            display_id,
            capture_generation,
            "create caller cancelled before capture became ready",
        )
        .await;
    }
}

/// Destroy one exact daemon-owned virtual-display generation. The serial
/// display owner calls this only after the MCP surface registered a waiter.
/// Both facts matter: a cancelled caller must not leave a delayed destructive
/// intent behind, and a reused numeric X display id must never let an old job
/// tear down a replacement.
pub(crate) async fn destroy_virtual_display(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    guards: &mut VirtualDisplayGuards,
    request_id: &str,
    display_id: u32,
    capture_generation: &str,
    note: Option<&str>,
) {
    if !bus.virtual_display_destroy_is_pending(request_id) {
        eprintln!("[virtual_display] skipped cancelled destroy request {request_id}");
        return;
    }

    // Refuse a stale exact-generation request before waiting on a replacement
    // proof fence. Validate again after the wait so a future caller that does
    // not hold the serial ownership loop cannot turn this fast check into a
    // check-then-teardown race.
    if let Some(reason) =
        virtual_display_destroy_target_error(guards, display_id, capture_generation)
    {
        refuse_virtual_display_destroy(bus, request_id, reason);
        return;
    }

    // A bounded proof task owns the exclusive side of this gate from its
    // first resource check through its final receipt. Teardown therefore
    // cannot invalidate the generation between a check and injected input.
    let _display_access = crate::computer_use::acquire_virtual_display_shared(display_id).await;
    // The proof task may hold the exclusive side for minutes. A caller that
    // disconnected while this destroy waited must not leave a delayed
    // destructive intent behind.
    if !bus.virtual_display_destroy_is_pending(request_id) {
        eprintln!("[virtual_display] skipped cancelled destroy request {request_id}");
        return;
    }
    if let Some(reason) =
        virtual_display_destroy_target_error(guards, display_id, capture_generation)
    {
        refuse_virtual_display_destroy(bus, request_id, reason);
        return;
    }
    let Some(guard) = guards.remove(&display_id) else {
        refuse_virtual_display_destroy(
            bus,
            request_id,
            format!("display :{display_id} ownership changed before teardown"),
        );
        return;
    };

    let context = note
        .map(str::trim)
        .filter(|note| !note.is_empty())
        .unwrap_or("generation-bound destroy requested");
    let context = crate::types::truncate_str(context, 280);

    // Retire every browser binding before touching capture or Xvfb. The
    // registry lock also removes bindability, so a new workspace cannot race
    // into this display after the scan.
    let closed_browser_workspace_ids =
        crate::browser_workspace::close_display_binding(display_id, context, bus)
            .await
            .into_iter()
            .map(|workspace| workspace.id)
            .collect::<Vec<_>>();

    // Publish the old generation's terminal lifecycle before freeing the id.
    // Its later intent-lane copy carries the generation and is therefore
    // barred from touching any replacement that reuses the number.
    bus.send(AppEvent::DisplayCaptureLost {
        display_id,
        capture_generation: Some(capture_generation.to_string()),
        reason: context.to_string(),
    });

    if let Some(session) = session_registry.write().await.remove(display_id) {
        // Exact destroy is a receipt-bearing automation primitive, unlike
        // the latency-sensitive dashboard revoke path. Do not report success
        // while the old generation still has capture, input, tile, or peer
        // tasks alive; a subsequent create may reuse the numeric id.
        session.stop().await;
    }
    if !guard.shutdown().await {
        let reason = format!(
            "display :{display_id} generation {capture_generation} shutdown could not be confirmed"
        );
        bus.send(AppEvent::PresenceLog {
            message: format!("[virtual_display] {reason}"),
            level: Some(LogLevel::Error),
            turn: None,
        });
        refuse_virtual_display_destroy(bus, request_id, reason);
        return;
    }

    bus.send(AppEvent::PresenceLog {
        message: format!(
            "[virtual_display] destroyed :{display_id} generation {capture_generation} ({context})"
        ),
        level: Some(LogLevel::Info),
        turn: None,
    });
    let _ = bus.complete_virtual_display_destroy(
        request_id,
        VirtualDisplayDestroyOutcome::Destroyed {
            display_id,
            capture_generation: capture_generation.to_string(),
            closed_browser_workspace_ids,
        },
    );
}

fn virtual_display_destroy_target_error(
    guards: &VirtualDisplayGuards,
    display_id: u32,
    capture_generation: &str,
) -> Option<String> {
    let Some(ownership) = guards.get(&display_id) else {
        return Some(format!(
            "display :{display_id} is not a daemon-owned virtual display"
        ));
    };
    if ownership.capture_generation != capture_generation {
        return Some(format!(
            "capture generation does not match the live daemon-owned display :{display_id}"
        ));
    }
    if !guards.owns_generation(display_id, capture_generation) {
        return Some(format!(
            "display :{display_id} has incomplete daemon ownership state"
        ));
    }
    None
}

fn refuse_virtual_display_destroy(bus: &EventBus, request_id: &str, reason: String) {
    let _ = bus.complete_virtual_display_destroy(
        request_id,
        VirtualDisplayDestroyOutcome::Refused { reason },
    );
}

pub(crate) async fn handle_virtual_display_capture_lost(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    guards: &mut VirtualDisplayGuards,
    display_id: u32,
    capture_generation: &str,
    reason: &str,
) {
    retire_virtual_display_generation(
        bus,
        session_registry,
        guards,
        display_id,
        capture_generation,
        reason,
    )
    .await;
}

async fn retire_virtual_display_generation(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    guards: &mut VirtualDisplayGuards,
    display_id: u32,
    capture_generation: &str,
    reason: &str,
) {
    // Reject a delayed loss event before waiting on a potentially long-lived
    // proof fence held by a replacement generation that reused this numeric
    // display id. Recheck after acquiring the gate to close the race with a
    // same-generation teardown or replacement during the await.
    match guards.get(&display_id) {
        None => return,
        Some(ownership) if ownership.capture_generation != capture_generation => {
            eprintln!(
                "[virtual_display] ignored stale capture generation {capture_generation} for :{display_id}"
            );
            return;
        }
        Some(_) => {}
    }

    // Capture loss is a lifecycle mutation too. Acquire before removing the
    // session so a bounded proof cannot pass its final binding check against
    // a session whose teardown has already begun.
    let _display_access = crate::computer_use::acquire_virtual_display_shared(display_id).await;
    let Some(ownership) = guards.get(&display_id) else {
        return;
    };
    if ownership.capture_generation != capture_generation {
        eprintln!(
            "[virtual_display] ignored stale capture generation {capture_generation} for :{display_id}"
        );
        return;
    }
    let request_id = ownership.request_id.clone();

    // Publish the ID-bearing retirement before freeing the id. Its intent-lane
    // copy carries the old generation, so it cannot tear down a replacement.
    bus.send(AppEvent::DisplayCaptureLost {
        display_id,
        capture_generation: Some(capture_generation.to_string()),
        reason: reason.to_string(),
    });
    if let Some(session) = session_registry.write().await.remove(display_id) {
        session.stop().await;
    }
    reap_virtual_display_with_access(bus, guards, display_id, "capture unavailable").await;
    if let Some(request_id) = request_id {
        let _ = bus.complete_virtual_display_create(
            &request_id,
            VirtualDisplayCreateOutcome::Failed {
                reason: format!("virtual display create failed: {reason}"),
            },
        );
    }
}

pub(crate) fn fail_pending_virtual_display_create(
    bus: &EventBus,
    guards: &mut VirtualDisplayGuards,
    display_id: u32,
    reason: &str,
) {
    let request_id = guards
        .get_mut(&display_id)
        .and_then(|ownership| ownership.request_id.take());
    if let Some(request_id) = request_id {
        let _ = bus.complete_virtual_display_create(
            &request_id,
            VirtualDisplayCreateOutcome::Failed {
                reason: reason.to_string(),
            },
        );
    }
}

async fn await_capture_readiness(
    session: &display::DisplaySession,
    capture_ready_after: Instant,
    timeout: Duration,
    stability_window: Duration,
) -> Result<(), String> {
    session
        .fresh_frame(capture_ready_after, timeout)
        .await
        .map_err(|error| format!("capture did not produce a fresh frame: {error}"))?;
    // Give an immediately closed producer a bounded window to drive the
    // bridge to completion before the liveness observation. A source that
    // produced one terminal frame and then died is not a ready display.
    tokio::time::sleep(stability_window).await;
    if !session.capture_bridge_running().await {
        return Err("capture bridge stopped during activation".to_string());
    }
    Ok(())
}

fn report_virtual_display_create_failed(
    bus: &EventBus,
    request_id: Option<&str>,
    reason: impl Into<String>,
) {
    let reason = reason.into();
    eprintln!("[virtual_display] {reason}");
    bus.send(AppEvent::VirtualDisplayCreateFailed {
        reason: reason.clone(),
    });
    if let Some(request_id) = request_id {
        if !bus.complete_virtual_display_create(
            request_id,
            VirtualDisplayCreateOutcome::Failed { reason },
        ) {
            eprintln!("[virtual_display] create caller no longer waiting for request {request_id}");
        }
    }
}

/// Drop the guard for a dashboard-created display, stopping its exact Xvfb
/// child while preserving any ambiguous residual X state. Returns whether
/// this display was ours.
/// Reaped on tile close (`UserDisplayRevoked`) and on capture loss (the
/// Xvfb died, or activation never produced a session).
pub(crate) async fn reap_virtual_display(
    bus: &EventBus,
    guards: &mut VirtualDisplayGuards,
    display_id: u32,
    context: &str,
) -> bool {
    let _display_access = crate::computer_use::acquire_virtual_display_shared(display_id).await;
    reap_virtual_display_with_access(bus, guards, display_id, context).await
}

async fn reap_virtual_display_with_access(
    bus: &EventBus,
    guards: &mut VirtualDisplayGuards,
    display_id: u32,
    context: &str,
) -> bool {
    let guard = guards.remove(&display_id);
    // The browser registry lock serializes both sides of this transition:
    // creation checks bindability and reserves Starting under the same lock,
    // while teardown removes bindability before scanning every reservation.
    // No creator can appear after the scan, and read-time reconciliation
    // cannot consume the transition before its push events are collected.
    crate::browser_workspace::close_display_binding(display_id, context, bus).await;
    if let Some(guard) = guard {
        eprintln!("[virtual_display] destroyed :{display_id} ({context})");
        guard.shutdown().await;
        true
    } else {
        false
    }
}

fn virtual_target_id(config: &vision::DisplayConfig) -> Option<u32> {
    match config.target {
        DisplayTarget::Virtual { id } => Some(id),
        // `virtual_display_config` promises a virtual target. Fail closed if
        // that invariant ever changes: display 0 may be a real user session.
        DisplayTarget::UserSession => None,
    }
}

/// Platform-honest failure text. `vision::launch_display` already explains
/// the Linux mechanics (missing Xvfb binary, unresponsive display); off
/// Linux we add what to do instead, since the affordance is visible on
/// every platform.
fn create_failure_reason(e: &crate::error::CallerError) -> String {
    if cfg!(target_os = "linux") {
        format!("virtual display create failed: {e}")
    } else {
        format!(
            "virtual display create failed: {e}. Virtual displays are Xvfb-based and \
             Linux-only; use \"Your display\" to stream this machine's desktop instead."
        )
    }
}
